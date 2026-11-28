//! Hardware H.264 encoder through Media Foundation. On an NVIDIA card the
//! hardware MFT is NVIDIA's own, which drives NVENC. Input is an NV12 D3D11
//! texture (zero copy); output is Annex-B H.264 packets in system memory.

use windows::core::{Interface, Result, PWSTR};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::VARIANT;

use crate::mf::{self, pack, Output};

pub struct VideoEncoder {
    mft: IMFTransform,
    events: IMFMediaEventGenerator,
    pub need_input: u32,
    pub name: String,
}

pub struct EncodedFrame {
    pub data: std::sync::Arc<[u8]>,
    pub pts: i64,
    pub dur: i64,
    pub key: bool,
}

fn enum_hardware_h264() -> Result<Vec<(IMFActivate, String, String)>> {
    unsafe {
        let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_NV12 };
        let output = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_H264 };
        let mut arr: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input),
            Some(&output),
            &mut arr,
            &mut count,
        )?;
        let mut v = Vec::new();
        for i in 0..count as usize {
            if let Some(a) = (*arr.add(i)).take() {
                let name = get_string(&a, &MFT_FRIENDLY_NAME_Attribute).unwrap_or_default();
                let vendor = get_string(&a, &MFT_ENUM_HARDWARE_VENDOR_ID_Attribute).unwrap_or_default();
                v.push((a, name, vendor));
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
    pub fn new(manager: &IMFDXGIDeviceManager, width: u32, height: u32, fps: u32, bitrate: u32) -> Result<Self> {
        unsafe {
            let list = enum_hardware_h264()?;
            for (_, name, vendor) in &list {
                crate::log!("Hardware H.264 encoder found: {name} ({vendor})");
            }
            // Prefer NVIDIA (VEN_10DE), else the first hardware encoder.
            let pick = list
                .iter()
                .position(|(_, _, v)| v.to_ascii_uppercase().contains("VEN_10DE"))
                .or(if list.is_empty() { None } else { Some(0) });
            let Some(idx) = pick else {
                return Err(windows::core::Error::new(
                    MF_E_TOPO_CODEC_NOT_FOUND,
                    "No hardware H.264 encoder found. Is the NVIDIA driver installed?",
                ));
            };
            let (act, name, _) = &list[idx];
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
            Ok(Self { mft, events, need_input: 0, name: name.clone() })
        }
    }

    /// Drain pending async events without blocking. Collects encoded frames and
    /// counts how many inputs the encoder is ready to accept.
    pub fn poll(&mut self, out: &mut Vec<EncodedFrame>) -> Result<()> {
        unsafe {
            loop {
                let ev = match self.events.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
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
        unsafe { self.mft.ProcessInput(0, sample, 0)?; }
        self.need_input = self.need_input.saturating_sub(1);
        Ok(())
    }

    pub fn shutdown(&self) {
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            if let Ok(s) = self.events.cast::<IMFShutdown>() {
                let _ = s.Shutdown();
            }
        }
    }
}
