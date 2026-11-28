//! Small Media Foundation helpers shared by the video and audio encoders.

use std::mem::ManuallyDrop;
use std::sync::Arc;

use windows::core::{Result, GUID};
use windows::Win32::Media::MediaFoundation::*;

pub fn pack(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | lo as u64
}

pub fn new_type(major: &GUID, sub: &GUID) -> Result<IMFMediaType> {
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, major)?;
        t.SetGUID(&MF_MT_SUBTYPE, sub)?;
        Ok(t)
    }
}

/// Copy a sample's bytes out into an owned buffer.
pub fn sample_bytes(sample: &IMFSample) -> Result<Arc<[u8]>> {
    unsafe {
        let buf = sample.ConvertToContiguousBuffer()?;
        let mut ptr = std::ptr::null_mut();
        let mut len = 0u32;
        buf.Lock(&mut ptr, None, Some(&mut len))?;
        let data: Arc<[u8]> = Arc::from(std::slice::from_raw_parts(ptr, len as usize));
        buf.Unlock()?;
        Ok(data)
    }
}

/// Build a memory-backed sample holding `data`.
pub fn sample_from_bytes(data: &[u8], time: i64, dur: i64) -> Result<IMFSample> {
    unsafe {
        let buf = MFCreateMemoryBuffer(data.len() as u32)?;
        let mut ptr = std::ptr::null_mut();
        buf.Lock(&mut ptr, None, None)?;
        std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
        buf.Unlock()?;
        buf.SetCurrentLength(data.len() as u32)?;
        let s = MFCreateSample()?;
        s.AddBuffer(&buf)?;
        s.SetSampleTime(time)?;
        s.SetSampleDuration(dur)?;
        Ok(s)
    }
}

pub enum Output {
    Sample(IMFSample),
    NeedMoreInput,
    StreamChange,
}

/// One ProcessOutput call. Handles both MFTs that allocate their own samples
/// (hardware encoders) and ones that need us to supply a buffer (AAC encoder).
pub fn process_output(mft: &IMFTransform) -> Result<Output> {
    unsafe {
        let info = mft.GetOutputStreamInfo(0)?;
        let provides = (info.dwFlags
            & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32))
            != 0;
        let supplied = if provides {
            None
        } else {
            let s = MFCreateSample()?;
            let b = MFCreateMemoryBuffer(info.cbSize.max(64 * 1024))?;
            s.AddBuffer(&b)?;
            Some(s)
        };
        let mut out = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: ManuallyDrop::new(supplied),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        }];
        let mut status = 0u32;
        let r = mft.ProcessOutput(0, &mut out, &mut status);
        let sample = ManuallyDrop::take(&mut out[0].pSample);
        let _events = ManuallyDrop::take(&mut out[0].pEvents);
        match r {
            Ok(()) => match sample {
                Some(s) => Ok(Output::Sample(s)),
                None => Ok(Output::NeedMoreInput),
            },
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(Output::NeedMoreInput),
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => Ok(Output::StreamChange),
            Err(e) => Err(e),
        }
    }
}
