//! H.264 encoder through Media Foundation. Normally the GPU's own hardware
//! encoder (NVENC, AMF, Quick Sync) on the same GPU as the capture device:
//! input is an NV12 D3D11 texture (zero copy); output is Annex-B H.264
//! packets in system memory.
//!
//! Without a hardware encoder, Windows' own software H.264 encoder is used:
//! each NV12 frame is copied to system memory first. That costs CPU time, so
//! the tray warns about it.

use std::sync::atomic::{AtomicBool, Ordering};

use windows::core::{Interface, Result, PWSTR};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::VARIANT;

/// The recorder fell back to the CPU encoder (for the tray warning).
pub static SOFTWARE: AtomicBool = AtomicBool::new(false);

use crate::mf::{self, pack, Output};

pub struct VideoEncoder {
    mft: IMFTransform,
    /// Hardware (async) MFTs only.
    events: Option<IMFMediaEventGenerator>,
    soft: Option<Soft>,
    pub need_input: u32,
    pub name: String,
}

/// Software encoder state: a staging texture to read frames back, and packets
/// waiting for the next poll.
struct Soft {
    context: ID3D11DeviceContext,
    staging: ID3D11Texture2D,
    width: u32,
    height: u32,
    ready: Vec<EncodedFrame>,
}

/// A hardware encoder: activation, friendly name, vendor ("VEN_10DE"), adapter LUID (0 if unknown).
pub type EncoderEntry = (IMFActivate, String, String, u64);

/// The entry for the GPU with this LUID, else one from the same vendor, else the first.
pub fn pick(list: &[EncoderEntry], luid: u64, vendor: u32) -> Option<usize> {
    let ven = format!("VEN_{vendor:04X}");
    list.iter()
        .position(|e| e.3 != 0 && e.3 == luid)
        .or_else(|| list.iter().position(|e| e.2.to_ascii_uppercase().contains(&ven)))
        .or(if list.is_empty() { None } else { Some(0) })
}

pub struct EncodedFrame {
    pub data: std::sync::Arc<[u8]>,
    pub pts: i64,
    pub dur: i64,
    pub key: bool,
}

fn enum_hardware_h264() -> Result<Vec<EncoderEntry>> {
    enum_encoders(&MFVideoFormat_H264, MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER)
}

/// Video encoders from NV12 to `subtype` with these flags.
pub fn enum_encoders(subtype: &windows::core::GUID, flags: MFT_ENUM_FLAG) -> Result<Vec<EncoderEntry>> {
    unsafe {
        let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_NV12 };
        let output = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: *subtype };
        let mut arr: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER, flags, Some(&input), Some(&output), &mut arr, &mut count)?;
        let mut v = Vec::new();
        for i in 0..count as usize {
            if let Some(a) = (*arr.add(i)).take() {
                let name = get_string(&a, &MFT_FRIENDLY_NAME_Attribute).unwrap_or_default();
                let vendor = get_string(&a, &MFT_ENUM_HARDWARE_VENDOR_ID_Attribute).unwrap_or_default();
                let luid = a.GetUINT64(&MFT_ENUM_ADAPTER_LUID).unwrap_or(0);
                v.push((a, name, vendor, luid));
            }
        }
        if !arr.is_null() {
            CoTaskMemFree(Some(arr as *const _));
        }
        Ok(v)
    }
}

fn get_string(a: &IMFActivate, key: &windows::core::GUID) -> Option<String> {
    unsafe {
        let mut p = PWSTR::null();
        let mut len = 0u32;
        a.GetAllocatedString(key, &mut p, &mut len).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s
    }
}

impl VideoEncoder {
    pub fn new(manager: &IMFDXGIDeviceManager, dev: &crate::d3d::Device, width: u32, height: u32, fps: u32, bitrate: u32) -> Result<Self> {
        let hw = if crate::shrink_cpu::forced() {
            Err(windows::core::Error::new(MF_E_TOPO_CODEC_NOT_FOUND, "AFTERLIGHT_FORCE_CPU=1"))
        } else {
            Self::new_hardware(manager, dev, width, height, fps, bitrate)
        };
        match hw {
            Ok(e) => Ok(e),
            Err(e) => {
                crate::log!("No usable hardware H.264 encoder ({e}); recording on the CPU");
                let enc = Self::new_software(dev, width, height, fps, bitrate)?;
                SOFTWARE.store(true, Ordering::Relaxed);
                Ok(enc)
            }
        }
    }

    fn new_hardware(manager: &IMFDXGIDeviceManager, dev: &crate::d3d::Device, width: u32, height: u32, fps: u32, bitrate: u32) -> Result<Self> {
        unsafe {
            let list = enum_hardware_h264()?;
            for (_, name, vendor, _) in &list {
                crate::log!("Hardware H.264 encoder found: {name} ({vendor})");
            }
            // The encoder on the capture device's GPU.
            let Some(idx) = pick(&list, dev.luid, dev.vendor) else {
                return Err(windows::core::Error::new(
                    MF_E_TOPO_CODEC_NOT_FOUND,
                    "No hardware H.264 encoder found. Is the graphics driver installed?",
                ));
            };
            let (act, name, _, _) = &list[idx];
            let mft: IMFTransform = act.ActivateObject()?;

            let attrs = mft.GetAttributes()?;
            attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
            let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);

            mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;

            // Encoder settings: CBR, 1 s GOP so clips can start within 1 s of
            // the cut, no B-frames, low-latency mode (keeps the queue short).
            if let Ok(codec) = mft.cast::<ICodecAPI>() {
                let set = |k: &windows::core::GUID, v: VARIANT, what: &str| {
                    if let Err(e) = codec.SetValue(k, &v) {
                        crate::log!("Encoder setting {what} not accepted: {e}");
                    }
                };
                set(&CODECAPI_AVEncCommonRateControlMode, VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32), "CBR");
                set(&CODECAPI_AVEncCommonMeanBitRate, VARIANT::from(bitrate), "bitrate");
                set(&CODECAPI_AVEncMPVGOPSize, VARIANT::from(fps), "GOP");
                set(&CODECAPI_AVEncMPVDefaultBPictureCount, VARIANT::from(0u32), "B-frames");
                set(&CODECAPI_AVLowLatencyMode, VARIANT::from(true), "low latency");
            }

            // Output type must be set before input type on encoders.
            let out = mf::new_type(&MFMediaType_Video, &MFVideoFormat_H264)?;
            out.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
            out.SetUINT64(&MF_MT_FRAME_SIZE, pack(width, height))?;
            out.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1))?;
            out.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
            out.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            out.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
            mft.SetOutputType(0, &out, 0)?;

            let inp = mf::new_type(&MFMediaType_Video, &MFVideoFormat_NV12)?;
            inp.SetUINT64(&MF_MT_FRAME_SIZE, pack(width, height))?;
            inp.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1))?;
            inp.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
            inp.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            mft.SetInputType(0, &inp, 0)?;

            mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;

            let events: IMFMediaEventGenerator = mft.cast()?;
            crate::log!("Video encoder: {name}, {width}x{height}@{fps}, {} Mbps CBR", bitrate / 1_000_000);
            Ok(Self { mft, events: Some(events), soft: None, need_input: 0, name: name.clone() })
        }
    }

    /// Windows' software H.264 encoder (synchronous, system-memory input).
    fn new_software(dev: &crate::d3d::Device, width: u32, height: u32, fps: u32, bitrate: u32) -> Result<Self> {
        unsafe {
            let list = enum_encoders(&MFVideoFormat_H264, MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER)?;
            let Some((act, name, _, _)) = list.first() else {
                return Err(windows::core::Error::new(MF_E_TOPO_CODEC_NOT_FOUND, "No H.264 encoder found, not even Windows' own."));
            };
            let name = if name.is_empty() { "Windows H.264 (CPU)".to_string() } else { name.clone() };
            let mft: IMFTransform = act.ActivateObject()?;
            if let Ok(codec) = mft.cast::<ICodecAPI>() {
                let set = |k: &windows::core::GUID, v: VARIANT, what: &str| {
                    if let Err(e) = codec.SetValue(k, &v) {
                        crate::log!("Encoder setting {what} not accepted: {e}");
                    }
                };
                set(&CODECAPI_AVEncCommonRateControlMode, VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32), "CBR");
                set(&CODECAPI_AVEncCommonMeanBitRate, VARIANT::from(bitrate), "bitrate");
                set(&CODECAPI_AVEncMPVGOPSize, VARIANT::from(fps), "GOP");
                set(&CODECAPI_AVEncMPVDefaultBPictureCount, VARIANT::from(0u32), "B-frames");
                set(&CODECAPI_AVLowLatencyMode, VARIANT::from(true), "low latency");
                // Fastest setting: this runs on the CPU while a game plays.
                set(&CODECAPI_AVEncCommonQualityVsSpeed, VARIANT::from(0u32), "speed");
            }
            let out = mf::new_type(&MFMediaType_Video, &MFVideoFormat_H264)?;
            out.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
            out.SetUINT64(&MF_MT_FRAME_SIZE, pack(width, height))?;
            out.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1))?;
            out.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
            out.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            out.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
            mft.SetOutputType(0, &out, 0)?;
            let inp = mf::new_type(&MFMediaType_Video, &MFVideoFormat_NV12)?;
            inp.SetUINT64(&MF_MT_FRAME_SIZE, pack(width, height))?;
            inp.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1))?;
            inp.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
            inp.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            mft.SetInputType(0, &inp, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;

            let desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut staging = None;
            dev.device.CreateTexture2D(&desc, None, Some(&mut staging))?;
            let staging = staging.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;
            crate::log!("Video encoder: {name} (CPU), {width}x{height}@{fps}, {} Mbps CBR", bitrate / 1_000_000);
            let soft = Soft { context: dev.context.clone(), staging, width, height, ready: Vec::new() };
            Ok(Self { mft, events: None, soft: Some(soft), need_input: 1, name })
        }
    }

    pub fn is_software(&self) -> bool {
        self.soft.is_some()
    }

    /// Drain pending async events without blocking. Collects encoded frames and
    /// counts how many inputs the encoder is ready to accept.
    pub fn poll(&mut self, out: &mut Vec<EncodedFrame>) -> Result<()> {
        if let Some(soft) = &mut self.soft {
            out.append(&mut soft.ready);
            self.need_input = 1;
            return Ok(());
        }
        let Some(events) = self.events.clone() else { return Ok(()) };
        unsafe {
            loop {
                let ev = match events.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
                    Ok(e) => e,
                    Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(()),
                    Err(e) => return Err(e),
                };
                let t = ev.GetType()?;
                if t == METransformNeedInput.0 as u32 {
                    self.need_input += 1;
                } else if t == METransformHaveOutput.0 as u32 {
                    self.pull(out)?;
                }
            }
        }
    }

    fn pull(&mut self, out: &mut Vec<EncodedFrame>) -> Result<()> {
        unsafe {
            match mf::process_output(&self.mft)? {
                Output::Sample(s) => {
                    let data = mf::sample_bytes(&s)?;
                    let pts = s.GetSampleTime().unwrap_or(0);
                    let dur = s.GetSampleDuration().unwrap_or(0);
                    let key = s.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
                    out.push(EncodedFrame { data, pts, dur, key });
                }
                Output::StreamChange => {
                    let t = self.mft.GetOutputAvailableType(0, 0)?;
                    self.mft.SetOutputType(0, &t, 0)?;
                }
                Output::NeedMoreInput => {}
            }
            Ok(())
        }
    }

    pub fn feed(&mut self, sample: &IMFSample) -> Result<()> {
        if self.soft.is_some() {
            return self.feed_software(sample);
        }
        unsafe { self.mft.ProcessInput(0, sample, 0)?; }
        self.need_input = self.need_input.saturating_sub(1);
        Ok(())
    }

    /// Copies the NV12 texture to memory, encodes it and keeps what comes out.
    fn feed_software(&mut self, sample: &IMFSample) -> Result<()> {
        unsafe {
            let soft = self.soft.as_mut().unwrap();
            let buf = sample.GetBufferByIndex(0)?;
            let dxgi: IMFDXGIBuffer = buf.cast()?;
            let mut tex: Option<ID3D11Texture2D> = None;
            dxgi.GetResource(&ID3D11Texture2D::IID, &mut tex as *mut _ as *mut _)?;
            let tex = tex.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;
            soft.context.CopyResource(&soft.staging, &tex);
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            soft.context.Map(&soft.staging, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
            let (w, h) = (soft.width as usize, soft.height as usize);
            let pitch = map.RowPitch as usize;
            let size = w * h * 3 / 2;
            let mbuf = MFCreateMemoryBuffer(size as u32);
            let copied = mbuf.and_then(|mbuf| {
                let mut ptr = std::ptr::null_mut();
                mbuf.Lock(&mut ptr, None, None)?;
                let src = map.pData as *const u8;
                for row in 0..h {
                    std::ptr::copy_nonoverlapping(src.add(row * pitch), ptr.add(row * w), w);
                }
                // UV rows follow the Y plane at Height * RowPitch.
                for row in 0..h / 2 {
                    std::ptr::copy_nonoverlapping(src.add((h + row) * pitch), ptr.add(w * h + row * w), w);
                }
                mbuf.Unlock()?;
                mbuf.SetCurrentLength(size as u32)?;
                Ok(mbuf)
            });
            soft.context.Unmap(&soft.staging, 0);
            let mbuf = copied?;
            let input = MFCreateSample()?;
            input.AddBuffer(&mbuf)?;
            input.SetSampleTime(sample.GetSampleTime()?)?;
            input.SetSampleDuration(sample.GetSampleDuration()?)?;
            self.mft.ProcessInput(0, &input, 0)?;
            loop {
                match mf::process_output(&self.mft)? {
                    Output::Sample(s) => {
                        let data = mf::sample_bytes(&s)?;
                        let pts = s.GetSampleTime().unwrap_or(0);
                        let dur = s.GetSampleDuration().unwrap_or(0);
                        let key = s.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
                        soft.ready.push(EncodedFrame { data, pts, dur, key });
                    }
                    Output::StreamChange => {
                        let t = self.mft.GetOutputAvailableType(0, 0)?;
                        self.mft.SetOutputType(0, &t, 0)?;
                    }
                    Output::NeedMoreInput => break,
                }
            }
        }
        Ok(())
    }

    pub fn shutdown(&self) {
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            if let Some(s) = self.events.as_ref().and_then(|e| e.cast::<IMFShutdown>().ok()) {
                let _ = s.Shutdown();
            }
        }
    }
}
