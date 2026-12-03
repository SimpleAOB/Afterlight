//! The video thread: paces output at a fixed FPS, converts the newest captured
//! frame to NV12 on the GPU's video engine, and feeds it to the hardware
//! encoder. If the encoder isn't ready, the frame is dropped (never queued),
//! so a busy GPU can never make the game wait on us.

use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use windows::core::{Interface, Result, BOOL};
use windows::Win32::Foundation::{CloseHandle, RECT};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Threading::*;

use crate::capture::Capture;
use crate::clock::{now_hns, HNS_PER_SEC};
use crate::replay::{extract_seq_header, Packet, ReplayBuffer, Track, VideoFormat};
use crate::video_encoder::{EncodedFrame, VideoEncoder};
use crate::{config, d3d};

const POOL: usize = 8;

#[derive(Default)]
pub struct VideoStats {
    pub encoded: AtomicU64,
    pub dropped: AtomicU64,
}

pub fn run(buf: Arc<ReplayBuffer>, stop: Arc<AtomicBool>, stats: Arc<VideoStats>, ready: std::sync::mpsc::Sender<std::result::Result<String, String>>) {
    unsafe {
        let _ = windows::Win32::System::WinRT::RoInitialize(windows::Win32::System::WinRT::RO_INIT_MULTITHREADED);
    }
    let mut ready = Some(ready);
    if let Err(e) = run_inner(&buf, &stop, &stats, &mut ready) {
        crate::log!("Video thread error: {e}");
        if let Some(r) = ready.take() {
            let _ = r.send(Err(e.message().to_string()));
        }
    }
}

fn run_inner(
    buf: &ReplayBuffer,
    stop: &AtomicBool,
    stats: &VideoStats,
    ready: &mut Option<std::sync::mpsc::Sender<std::result::Result<String, String>>>,
) -> Result<()> {
    unsafe {
        // Let the Multimedia Class Scheduler treat us like a capture thread.
        let mut task_idx = 0u32;
        let mmcss = AvSetMmThreadCharacteristicsW(windows::core::w!("Capture"), &mut task_idx).ok();

        let dev = d3d::create_device()?;
        let device = dev.device.clone();
        let context = dev.context.clone();

        let cap = Capture::start_primary_monitor(&device)?;
        let (w, h) = (cap.width & !1, cap.height & !1);
        let fps = config::FPS;
        let bitrate = ((w as f64 * h as f64 * fps as f64 * config::BITS_PER_PIXEL) as u32)
            .clamp(config::MIN_BITRATE, config::MAX_BITRATE);

        // --- Colour conversion BGRA -> NV12 on the GPU video engine ---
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
        let src = RECT { left: 0, top: 0, right: w as i32, bottom: h as i32 };
        vctx.VideoProcessorSetStreamSourceRect(&vp, 0, true, Some(&src));
        vctx.VideoProcessorSetStreamDestRect(&vp, 0, true, Some(&src));

        let in_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 },
            },
        };
        let mut in_view = None;
        vdev.CreateVideoProcessorInputView(&cap.latest, &vp_enum, &in_desc, Some(&mut in_view))?;
        let in_view = in_view.unwrap();

        // Pool of NV12 textures reused round-robin: no per-frame allocations.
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

        // --- Hardware encoder sharing our D3D11 device ---
        let mut reset_token = 0u32;
        let mut manager = None;
        MFCreateDXGIDeviceManager(&mut reset_token, &mut manager)?;
        let manager = manager.unwrap();
        manager.ResetDevice(&device, reset_token)?;
        let mut enc = VideoEncoder::new(&manager, &dev, w, h, fps, bitrate)?;

        crate::encoders::set_record(if enc.is_software() { None } else { Some(&dev.adapter_name) });
        if let Some(r) = ready.take() {
            let on = if enc.is_software() { "the CPU" } else { &dev.adapter_name };
            let _ = r.send(Ok(format!("{} on {on}", enc.name)));
        }

        // --- Pacing loop ---
        let timer = CreateWaitableTimerExW(None, None, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS.0)?;
        let interval = HNS_PER_SEC / fps as i64;
        let mut next = now_hns() + interval;
        let mut slot = 0usize;
        let mut outputs: Vec<EncodedFrame> = Vec::new();
        let mut have_header = false;
        let mut last_frame_count = 0u64;
        let mut last_log = now_hns();

        while !stop.load(Ordering::Relaxed) {
            // Sleep until the next tick.
            let wait = next - now_hns();
            if wait > 0 {
                let due = -wait;
                if SetWaitableTimer(timer, &due, 0, None, None, false).is_ok() {
                    WaitForSingleObject(timer, 1000);
                }
            }
            let tick_time = now_hns();
            next += interval;
            if tick_time - next > 4 * interval {
                // We fell far behind (system stall). Resync instead of bursting.
                next = tick_time + interval;
            }

            enc.poll(&mut outputs)?;
            store(&mut outputs, buf, &mut have_header, w, h, fps, bitrate);

            let frames = cap.frames.load(Ordering::Acquire);
            if frames == 0 {
                continue; // nothing captured yet
            }
            if frames != last_frame_count {
                last_frame_count = frames;
            }
            if enc.need_input == 0 {
                stats.dropped.fetch_add(1, Ordering::Relaxed);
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

            let mbuf = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, tex, 0, false)?;
            if let Ok(len) = mbuf.GetMaxLength() {
                let _ = mbuf.SetCurrentLength(len);
            }
            let sample = MFCreateSample()?;
            sample.AddBuffer(&mbuf)?;
            sample.SetSampleTime(tick_time)?;
            sample.SetSampleDuration(interval)?;
            enc.feed(&sample)?;
            stats.encoded.fetch_add(1, Ordering::Relaxed);

            enc.poll(&mut outputs)?;
            store(&mut outputs, buf, &mut have_header, w, h, fps, bitrate);

            if tick_time - last_log > 60 * HNS_PER_SEC {
                last_log = tick_time;
                crate::log!(
                    "video: encoded {} dropped {} captured {} buffer {:.1} MB",
                    stats.encoded.load(Ordering::Relaxed),
                    stats.dropped.load(Ordering::Relaxed),
                    frames,
                    buf.memory_bytes() as f64 / 1e6
                );
            }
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

fn store(out: &mut Vec<EncodedFrame>, buf: &ReplayBuffer, have_header: &mut bool, w: u32, h: u32, fps: u32, bitrate: u32) {
    for f in out.drain(..) {
        if f.key && !*have_header {
            if let Some(seq) = extract_seq_header(&f.data) {
                buf.set_video_format(VideoFormat { width: w, height: h, fps, bitrate, seq_header: seq });
                *have_header = true;
                crate::log!("Got H.264 sequence header from first keyframe");
            }
        }
        buf.push(Packet { track: Track::Video, data: f.data, pts: f.pts, dur: f.dur, key: f.key });
    }
}
