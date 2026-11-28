//! Reading clips with Media Foundation: length of clips that have no info
//! file, keyframe times, and lossless trimming (copies the compressed
//! samples, no re-encode). Playback and thumbnails are done by WebView2.

use std::path::Path;

use windows::core::{Result, HSTRING};
use windows::Win32::Foundation::E_FAIL;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

const HNS: f64 = 10_000_000.0;
const FIRST_VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
const ALL_STREAMS: u32 = MF_SOURCE_READER_ALL_STREAMS.0 as u32;
const ANY_STREAM: u32 = MF_SOURCE_READER_ANY_STREAM.0 as u32;
const MEDIASOURCE: u32 = MF_SOURCE_READER_MEDIASOURCE.0 as u32;

/// Runs `f` on a fresh thread with COM and Media Foundation started.
pub fn with_mf<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::spawn(move || unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let started = MFStartup(MF_VERSION, MFSTARTUP_LITE).is_ok();
        let r = f();
        if started {
            let _ = MFShutdown();
        }
        CoUninitialize();
        r
    })
    .join()
    .expect("media thread panicked")
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Probe {
    pub duration: f64,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
}

fn reader(path: &Path) -> Result<IMFSourceReader> {
    unsafe {
        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 1)?;
        let attrs = attrs.ok_or_else(|| windows::core::Error::from(E_FAIL))?;
        MFCreateSourceReaderFromURL(&HSTRING::from(path.as_os_str()), &attrs)
    }
}

fn unpack(v: u64) -> (u32, u32) {
    ((v >> 32) as u32, v as u32)
}

pub fn probe(path: &Path) -> Result<Probe> {
    unsafe {
        let r = reader(path)?;
        let dur = r.GetPresentationAttribute(MEDIASOURCE, &MF_PD_DURATION)?;
        let duration = u64::try_from(&dur).unwrap_or(0) as f64 / HNS;
        let t = r.GetNativeMediaType(FIRST_VIDEO, 0)?;
        let (width, height) = unpack(t.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0));
        let (num, den) = unpack(t.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or(0));
        let fps = if den > 0 { (num as f64 / den as f64).round() as u32 } else { 0 };
        Ok(Probe { duration, width, height, fps })
    }
}

/// Times (seconds) of the video keyframes. Reads compressed samples only.
pub fn keyframes(path: &Path) -> Result<Vec<f64>> {
    unsafe {
        let r = reader(path)?;
        r.SetStreamSelection(ALL_STREAMS, false)?;
        r.SetStreamSelection(FIRST_VIDEO, true)?;
        let mut out = Vec::new();
        loop {
            let mut flags = 0u32;
            let mut ts = 0i64;
            let mut sample = None;
            r.ReadSample(FIRST_VIDEO, 0, None, Some(&mut flags), Some(&mut ts), Some(&mut sample))?;
            if let Some(s) = sample {
                if s.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0 {
                    out.push(ts as f64 / HNS);
                }
            }
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                break;
            }
        }
        Ok(out)
    }
}

/// Copy [start, end) of `src` into a new MP4 at `dst` without re-encoding.
/// `start` should be a keyframe time (see `keyframes`). Returns the new length.
pub fn trim(src: &Path, dst: &Path, start: f64, end: f64) -> Result<f64> {
    unsafe {
        let r = reader(src)?;
        r.SetStreamSelection(ALL_STREAMS, true)?;
        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 2)?;
        let attrs = attrs.ok_or_else(|| windows::core::Error::from(E_FAIL))?;
        attrs.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4)?;
        let _ = attrs.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1);
        let w = MFCreateSinkWriterFromURL(&HSTRING::from(dst.as_os_str()), None, &attrs)?;

        // Map each source stream to a writer stream with the same (compressed) type.
        let mut map: Vec<Option<(u32, bool)>> = Vec::new();
        let mut i = 0u32;
        while let Ok(t) = r.GetNativeMediaType(i, 0) {
            let major = t.GetGUID(&MF_MT_MAJOR_TYPE)?;
            if major == MFMediaType_Video || major == MFMediaType_Audio {
                let idx = w.AddStream(&t)?;
                w.SetInputMediaType(idx, &t, None)?;
                map.push(Some((idx, major == MFMediaType_Video)));
            } else {
                r.SetStreamSelection(i, false)?;
                map.push(None);
            }
            i += 1;
        }
        let active = map.iter().filter(|m| m.is_some()).count();
        w.BeginWriting()?;

        let (s0, s1) = ((start * HNS) as i64, (end * HNS) as i64);
        let mut ended = 0usize;
        let mut video_started = false;
        let mut last = s0;
        while ended < active {
            let mut stream = 0u32;
            let mut flags = 0u32;
            let mut ts = 0i64;
            let mut sample: Option<IMFSample> = None;
            r.ReadSample(ANY_STREAM, 0, Some(&mut stream), Some(&mut flags), Some(&mut ts), Some(&mut sample))?;
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                ended += 1;
            }
            let (Some(s), Some(Some((idx, is_video)))) = (sample, map.get(stream as usize)) else { continue };
            if ts < s0 - 1000 || ts >= s1 {
                continue;
            }
            if *is_video && !video_started {
                // The cut must begin on a keyframe.
                if s.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) == 0 {
                    continue;
                }
                video_started = true;
            }
            let t = (ts - s0).max(0);
            s.SetSampleTime(t)?;
            let dur = s.GetSampleDuration().unwrap_or(0);
            last = last.max(ts + dur);
            w.WriteSample(*idx, &s)?;
        }
        w.Finalize()?;
        Ok((last - s0) as f64 / HNS)
    }
}
