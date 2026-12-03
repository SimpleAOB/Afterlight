//! The stream's video thread: paces at the chosen FPS, scales the captured
//! monitor to the chosen resolution while converting to NV12 (one pass on the
//! GPU's video engine), and feeds NVENC. If the encoder is busy the frame is
//! dropped, never queued, so latency can't build up and games never wait.

use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows::core::{Interface, Result, BOOL};
use windows::Win32::Foundation::{CloseHandle, RECT};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Threading::*;

use super::capture::Capture;
use super::clock::{now_hns, HNS_PER_SEC};
use super::d3d;
use super::snapshot::{self, Snapshot};
use super::encoder::{EncodedFrame, Encoder, EncoderParams};
use crate::share::media::{Controls, Media, MediaSink};

const POOL: usize = 6;

#[derive(Clone)]
pub struct VideoParams {
    pub monitor: u32,
    /// 0 = native.
    pub height: u32,
    pub fps: u32,
    pub quality: u32,
    pub keyframe_secs: u32,
}

/// Output size for a capture of `cw`x`ch` scaled to `target_h` lines (keeps
/// aspect, even numbers, never upscales, at most 4096 wide for H.264).
pub fn output_size(cw: u32, ch: u32, target_h: u32) -> (u32, u32) {
    let mut h = if target_h == 0 || target_h >= ch { ch } else { target_h };
    let mut w = ((cw as u64 * h as u64 + ch as u64 / 2) / ch.max(1) as u64) as u32;
    if w > 4096 {
        h = (h as u64 * 4096 / w as u64) as u32;
        w = 4096;
    }
    (w & !1, h & !1)
}

pub fn run(p: VideoParams, controls: Arc<Controls>, sink: MediaSink, stop: Arc<AtomicBool>) {
    unsafe {
        let _ = windows::Win32::System::WinRT::RoInitialize(windows::Win32::System::WinRT::RO_INIT_MULTITHREADED);
        let _ = MFStartup(MF_VERSION, MFSTARTUP_FULL);
    }
    if let Err(e) = run_inner(&p, &controls, &sink, &stop) {
        crate::log!("Video error: {e}");
        controls.set_error(format!("Video stopped: {}", e.message()));
    }
}

fn run_inner(p: &VideoParams, controls: &Controls, sink: &MediaSink, stop: &AtomicBool) -> Result<()> {
    unsafe {
        let mut task_idx = 0u32;
        let mmcss = AvSetMmThreadCharacteristicsW(windows::core::w!("Capture"), &mut task_idx).ok();

        let dev = d3d::create_device()?;
        let device = dev.device.clone();
        let context = dev.context.clone();
        let fps = p.fps.max(1);
        let cap = Capture::start(&device, p.monitor as usize, fps)?;
        let (w, h) = output_size(cap.width, cap.height, p.height);
        controls.out_size.store((w << 16) | h, Ordering::Relaxed);

        // --- Scale + BGRA -> NV12 on the GPU video engine ---
        let vdev: ID3D11VideoDevice = device.cast()?;
        let vctx: ID3D11VideoContext = context.cast()?;
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL { Numerator: fps, Denominator: 1 },
            InputWidth: cap.width,
            InputHeight: cap.height,
            OutputFrameRate: DXGI_RATIONAL { Numerator: fps, Denominator: 1 },
            OutputWidth: w,
            OutputHeight: h,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        let vp_enum = vdev.CreateVideoProcessorEnumerator(&content)?;
        let vp = vdev.CreateVideoProcessor(&vp_enum, 0)?;
        if let Ok(vctx1) = vctx.cast::<ID3D11VideoContext1>() {
            vctx1.VideoProcessorSetStreamColorSpace1(&vp, 0, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709);
            vctx1.VideoProcessorSetOutputColorSpace1(&vp, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709);
        }
        vctx.VideoProcessorSetStreamAutoProcessingMode(&vp, 0, false);
        vctx.VideoProcessorSetStreamFrameFormat(&vp, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
        let src = RECT { left: 0, top: 0, right: cap.width as i32, bottom: cap.height as i32 };
        let dst = RECT { left: 0, top: 0, right: w as i32, bottom: h as i32 };
        vctx.VideoProcessorSetStreamSourceRect(&vp, 0, true, Some(&src));
        vctx.VideoProcessorSetStreamDestRect(&vp, 0, true, Some(&dst));
        vctx.VideoProcessorSetOutputTargetRect(&vp, true, Some(&dst));

        let in_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 } },
        };
        let mut in_view = None;
        vdev.CreateVideoProcessorInputView(&cap.latest, &vp_enum, &in_desc, Some(&mut in_view))?;
        let in_view = in_view.unwrap();

        let nv12_desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let out_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 } },
        };
        let mut pool: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)> = Vec::with_capacity(POOL);
        for _ in 0..POOL {
            let mut t = None;
            device.CreateTexture2D(&nv12_desc, None, Some(&mut t))?;
            let t = t.unwrap();
            let mut v = None;
            vdev.CreateVideoProcessorOutputView(&t, &vp_enum, &out_desc, Some(&mut v))?;
            pool.push((t, v.unwrap()));
        }

        // --- NVENC on the same device ---
        let mut reset_token = 0u32;
        let mut manager = None;
        MFCreateDXGIDeviceManager(&mut reset_token, &mut manager)?;
        let manager = manager.unwrap();
        manager.ResetDevice(&device, reset_token)?;
        let mut bitrate = controls.bitrate_kbps.load(Ordering::Relaxed).max(500) * 1000;
        // "Auto" keyframes: only on request, plus a safety one every 10 s.
        let gop_secs = if p.keyframe_secs == 0 { 10 } else { p.keyframe_secs };
        let mut enc = Encoder::new(
            &manager,
            (dev.luid, dev.vendor),
            &EncoderParams { width: w, height: h, fps, bitrate, quality: p.quality, gop_frames: gop_secs * fps },
        )?;
        crate::log!("Streaming {}x{} -> {w}x{h} with {} on {}", cap.width, cap.height, enc.name, dev.adapter_name);

        // Map encoder timestamps (100 ns clock) to Instants for RTP.
        let base_hns = now_hns();
        let base = Instant::now();
        let to_instant = |pts: i64| base + Duration::from_nanos(((pts - base_hns).max(0) as u64) * 100);

        let timer = CreateWaitableTimerExW(None, None, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS.0)?;
        let interval = HNS_PER_SEC / fps as i64;
        let mut next = now_hns() + interval;
        let mut slot = 0usize;
        let mut outputs: Vec<EncodedFrame> = Vec::new();
        let mut param_sets: Option<Vec<u8>> = None;
        // Link-preview stills, made the first time one is due.
        let mut snap: Option<Snapshot> = None;
        let send = |outs: &mut Vec<EncodedFrame>, param_sets: &mut Option<Vec<u8>>| {
            for f in outs.drain(..) {
                let mut data = f.data;
                if f.key {
                    if let Some(ps) = sps_pps(&data) {
                        *param_sets = Some(ps);
                    } else if let Some(ps) = param_sets.as_ref() {
                        // A keyframe without SPS/PPS can't start a new viewer's decoder.
                        let mut v = ps.clone();
                        v.extend_from_slice(&data);
                        data = Arc::from(v);
                    }
                }
                controls.video_bytes.fetch_add(data.len() as u64, Ordering::Relaxed);
                sink.send(Media::Video { data, captured: to_instant(f.pts), keyframe: f.key });
            }
        };

        while !stop.load(Ordering::Relaxed) {
            let wait = next - now_hns();
            if wait > 0 {
                let due = -wait;
                if SetWaitableTimer(timer, &due, 0, None, None, false).is_ok() {
                    WaitForSingleObject(timer, 1000);
                }
            }
            let tick = now_hns();
            next += interval;
            if tick - next > 4 * interval {
                next = tick + interval;
            }

            let want = controls.bitrate_kbps.load(Ordering::Relaxed).max(500) * 1000;
            if want != bitrate {
                bitrate = want;
                enc.set_bitrate(bitrate);
            }

            enc.poll(&mut outputs)?;
            send(&mut outputs, &mut param_sets);

            // A still grabbed last tick is in CPU memory by now: JPEG it off this thread.
            if let Some(s) = snap.as_mut() {
                match s.read(&context) {
                    Ok(Some(px)) => {
                        let (sw, sh, sink) = (s.width, s.height, sink.clone());
                        let _ = std::thread::Builder::new().name("snapshot".into()).spawn(move || {
                            match snapshot::encode_jpeg(&px, sw, sh) {
                                Ok(jpeg) => {
                                    crate::log!("Link preview still: {sw}x{sh}, {} KB", jpeg.len() / 1024);
                                    sink.snapshot(Some(jpeg));
                                }
                                Err(e) => crate::log!("Link preview still failed: {e}"),
                            }
                        });
                    }
                    Ok(None) => {}
                    Err(e) => crate::log!("Link preview still failed: {e}"),
                }
            }

            if cap.frames.load(Ordering::Acquire) == 0 {
                continue;
            }

            if controls.snapshot_due() {
                if snap.is_none() {
                    match Snapshot::new(&device, &cap.latest, cap.width, cap.height) {
                        Ok(s) => snap = Some(s),
                        Err(e) => crate::log!("Link preview stills unavailable: {e}"),
                    }
                }
                if let Some(s) = snap.as_mut() {
                    if let Err(e) = s.grab(&context) {
                        crate::log!("Link preview still failed: {e}");
                    }
                }
            }
            if enc.need_input == 0 {
                controls.frames_dropped.fetch_add(1, Ordering::Relaxed);
                continue;
            }

            let (tex, out_view) = &pool[slot];
            slot = (slot + 1) % POOL;
            let stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: BOOL(1),
                OutputIndex: 0,
                InputFrameOrField: 0,
                PastFrames: 0,
                FutureFrames: 0,
                ppPastSurfaces: std::ptr::null_mut(),
                pInputSurface: ManuallyDrop::new(Some(in_view.clone())),
                ppFutureSurfaces: std::ptr::null_mut(),
                ppPastSurfacesRight: std::ptr::null_mut(),
                pInputSurfaceRight: ManuallyDrop::new(None),
                ppFutureSurfacesRight: std::ptr::null_mut(),
            };
            let mut streams = [stream];
            let r = vctx.VideoProcessorBlt(&vp, out_view, 0, &streams);
            ManuallyDrop::drop(&mut streams[0].pInputSurface);
            r?;

            if controls.take_keyframe_request() {
                enc.force_keyframe();
            }
            let mbuf = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, tex, 0, false)?;
            if let Ok(len) = mbuf.GetMaxLength() {
                let _ = mbuf.SetCurrentLength(len);
            }
            let sample = MFCreateSample()?;
            sample.AddBuffer(&mbuf)?;
            sample.SetSampleTime(tick)?;
            sample.SetSampleDuration(interval)?;
            enc.feed(&sample)?;
            controls.frames_encoded.fetch_add(1, Ordering::Relaxed);

            enc.poll(&mut outputs)?;
            send(&mut outputs, &mut param_sets);
        }

        cap.stop();
        enc.shutdown();
        let _ = CloseHandle(timer);
        if let Some(h) = mmcss {
            let _ = AvRevertMmThreadCharacteristics(h);
        }
        Ok(())
    }
}

/// The SPS and PPS NAL units (with start codes) from an Annex B frame, if present.
fn sps_pps(data: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    for (k, &s) in starts.iter().enumerate() {
        let typ = data.get(s).map(|b| b & 0x1f).unwrap_or(0);
        if typ == 7 || typ == 8 {
            let mut e = starts.get(k + 1).map(|n| n - 3).unwrap_or(data.len());
            while e > s && data[e - 1] == 0 {
                e -= 1; // trailing zero of a 4-byte start code
            }
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(&data[s..e]);
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(output_size(3840, 2160, 1080), (1920, 1080));
        assert_eq!(output_size(3840, 2160, 0), (3840, 2160));
        assert_eq!(output_size(2560, 1440, 2160), (2560, 1440));
        assert_eq!(output_size(3440, 1440, 1080), (2580, 1080));
        assert_eq!(output_size(5120, 1440, 0), (4096, 1152));
    }
}
