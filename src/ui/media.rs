//! Reading clips with Media Foundation: length of clips that have no info
//! file, keyframe times, lossless trimming (copies the compressed samples,
//! no re-encode) and remixing the main audio track from the separate ones.
//! Playback and thumbnails are done by WebView2.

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
        label(dst, crate::mp4meta::audio_sample_sizes(src).ok().as_deref());
        Ok((last - s0) as f64 / HNS)
    }
}

/// Puts the audio tracks in order (as in `reference`, by sample sizes), marks
/// the mix as the track to play and names them (mp4meta.rs).
pub fn label(path: &Path, reference: Option<&[Vec<u32>]>) {
    if let Err(e) = crate::mp4meta::label_audio(path, &crate::tracks::NAMES, reference) {
        crate::ui::paths::log(&format!("Couldn't label the audio tracks of {}: {e}", path.display()));
    }
}

/// Audio stream indexes of the reader, in file order.
fn audio_streams(r: &IMFSourceReader) -> Vec<u32> {
    let mut out = Vec::new();
    let mut i = 0u32;
    unsafe {
        while let Ok(t) = r.GetNativeMediaType(i, 0) {
            if t.GetGUID(&MF_MT_MAJOR_TYPE).ok() == Some(MFMediaType_Audio) {
                out.push(i);
            }
            i += 1;
        }
    }
    out
}

/// Audio streams of `r` in the order their tracks sit in the file. Media
/// Foundation can list them in another order (seen reversed), so each
/// stream's compressed sample sizes are matched against the file's.
pub fn file_audio_streams(src: &Path, r: &IMFSourceReader) -> Vec<u32> {
    let aud = audio_streams(r);
    let Ok(file) = crate::mp4meta::audio_sample_sizes(src) else { return aud };
    if aud.len() < 2 || file.len() != aud.len() {
        return aud;
    }
    let Ok(got) = (unsafe { compressed_sizes(src, &aud) }) else { return aud };
    let order = crate::mp4meta::same_order(&got, &file);
    if order.len() != aud.len() {
        return aud;
    }
    let out: Vec<u32> = order.iter().map(|&k| aud[k]).collect();
    if out != aud {
        crate::log!("Audio streams read as {:?}, file order {:?}", aud, out);
    }
    out
}

unsafe fn compressed_sizes(src: &Path, aud: &[u32]) -> Result<Vec<Vec<u32>>> {
    let r = reader(src)?;
    r.SetStreamSelection(ALL_STREAMS, false)?;
    for &i in aud {
        r.SetStreamSelection(i, true)?;
    }
    let mut sizes = vec![Vec::new(); aud.len()];
    let mut ended = 0;
    while ended < aud.len() {
        let mut stream = 0u32;
        let mut flags = 0u32;
        let mut sample: Option<IMFSample> = None;
        r.ReadSample(ANY_STREAM, 0, Some(&mut stream), Some(&mut flags), None, Some(&mut sample))?;
        if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
            ended += 1;
        }
        if flags & MF_SOURCE_READERF_ERROR.0 as u32 != 0 {
            return Err(windows::core::Error::from(E_FAIL));
        }
        let (Some(k), Some(s)) = (aud.iter().position(|&a| a == stream), sample) else { continue };
        sizes[k].push(s.GetTotalLength()?);
    }
    Ok(sizes)
}

/// Decodes the given audio tracks (0 = first audio track) to interleaved
/// stereo f32, all the same length, starting at time 0.
fn decode_audio(src: &Path, which: &[usize]) -> Result<Vec<Vec<f32>>> {
    const CH: usize = 2;
    let rate = crate::config::AUDIO_RATE as f64;
    unsafe {
        let r = reader(src)?;
        let aud = file_audio_streams(src, &r);
        if which.iter().any(|&w| w >= aud.len()) {
            return Err(windows::core::Error::new(E_FAIL, "This clip has no separate audio tracks"));
        }
        let streams: Vec<u32> = which.iter().map(|&w| aud[w]).collect();
        r.SetStreamSelection(ALL_STREAMS, false)?;
        for &i in &streams {
            r.SetStreamSelection(i, true)?;
            let pcm = MFCreateMediaType()?;
            pcm.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            pcm.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
            pcm.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            pcm.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, crate::config::AUDIO_RATE)?;
            pcm.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, CH as u32)?;
            pcm.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, (CH * 2) as u32)?;
            pcm.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, crate::config::AUDIO_RATE * (CH * 2) as u32)?;
            r.SetCurrentMediaType(i, None, &pcm)?;
        }
        let mut parts: Vec<Vec<f32>> = vec![Vec::new(); streams.len()];
        let mut next = vec![0usize; streams.len()]; // next frame per part, to place untimed samples
        let mut ended = 0;
        while ended < streams.len() {
            let mut stream = 0u32;
            let mut flags = 0u32;
            let mut ts = 0i64;
            let mut sample: Option<IMFSample> = None;
            r.ReadSample(ANY_STREAM, 0, Some(&mut stream), Some(&mut flags), Some(&mut ts), Some(&mut sample))?;
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                ended += 1;
            }
            let Some(k) = streams.iter().position(|&a| a == stream) else { continue };
            let Some(s) = sample else { continue };
            let data = crate::mf::sample_bytes(&s)?;
            let at = if ts > 0 || next[k] == 0 { (ts.max(0) as f64 * rate / HNS).round() as usize } else { next[k] };
            let frames = data.len() / (CH * 2);
            let p = &mut parts[k];
            if p.len() < (at + frames) * CH {
                p.resize((at + frames) * CH, 0.0);
            }
            for (j, b) in data.chunks_exact(2).enumerate() {
                p[at * CH + j] = i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0;
            }
            next[k] = at + frames;
        }
        let n = parts.iter().map(Vec::len).max().unwrap_or(0);
        for p in parts.iter_mut() {
            p.resize(n, 0.0);
        }
        Ok(parts)
    }
}

/// `--audio-test <clip> [mic voice]` (0/1 each, default 1 1): remixes the
/// clip into AppData\audio-test.mp4 and writes a report to audio-test.txt.
pub fn test_cli(args: &[String]) {
    let out = |msg: String| {
        crate::ui::paths::log(&msg);
        let _ = std::fs::write(crate::brand::app_data_dir().join("audio-test.txt"), &msg);
    };
    let Some(clip) = args.first().map(std::path::PathBuf::from) else {
        out("usage: --audio-test <clip> [mic voice]".into());
        return;
    };
    let flag = |i: usize| args.get(i).map(|v| v != "0").unwrap_or(true);
    let (mic, voice) = (flag(1), flag(2));
    let dst = crate::brand::app_data_dir().join("audio-test.mp4");
    let r = with_mf(move || -> Result<String> {
        let t0 = std::time::Instant::now();
        let secs = remix(&clip, &dst, mic, voice)?;
        let took = t0.elapsed().as_millis();
        let a = decode_audio(&clip, &[0, 1, 2, 3])?;
        let b = decode_audio(&dst, &[0])?;
        let rms = |v: &[f32]| (v.iter().map(|x| (x * x) as f64).sum::<f64>() / v.len().max(1) as f64).sqrt();
        let db = |v: &[f32]| format!("{:.1} dB", 20.0 * rms(v).max(1e-9).log10());
        // Lag of the new mix against the old one, on 2 s from the middle.
        let mono = |v: &[f32]| v.chunks(2).map(|f| f[0] + f[1]).collect::<Vec<f32>>();
        let (x, y) = (mono(&a[0]), mono(&b[0]));
        let mid = x.len().min(y.len()) / 2;
        let lag = (-2400i64..=2400)
            .map(|l| {
                let c: f64 = (mid..mid + 96_000).filter_map(|i| Some(x.get(i)? * y.get((i as i64 + l) as usize)?)).map(|v| v as f64).sum();
                (l, c)
            })
            .max_by(|p, q| p.1.partial_cmp(&q.1).unwrap())
            .map(|p| p.0)
            .unwrap_or(0);
        Ok(format!(
            "Audio test OK: {secs:.2} s in {took} ms, mic {mic} voice {voice}. Old tracks: mix {}, system {}, mic {}, voice {}. New mix {}, lag {lag} samples ({:.1} ms)",
            db(&a[0]), db(&a[1]), db(&a[2]), db(&a[3]), db(&b[0]), lag as f64 / 48.0
        ))
    });
    out(r.unwrap_or_else(|e| format!("Audio test failed: {e}")));
}

/// Writes `src` to `dst` with a new main audio track mixed from the separate
/// ones (with or without the mic and voice chat). Video and the separate
/// tracks are copied as they are. Returns the length in seconds.
pub fn remix(src: &Path, dst: &Path, mic: bool, voice: bool) -> Result<f64> {
    use crate::replay::{Packet, Track};
    let mut parts = decode_audio(src, &[1, 2, 3])?.into_iter();
    let (system, mic_pcm, voice_pcm) = (parts.next().unwrap_or_default(), parts.next().unwrap_or_default(), parts.next().unwrap_or_default());
    let mut mix = crate::tracks::mix(&system, &mic_pcm, &voice_pcm, mic, voice);
    drop((system, mic_pcm, voice_pcm));
    let st = crate::user_settings::UserSettings::load();
    if st.normalize {
        crate::loudness::normalize(&mut mix, st.target_lufs as f64);
    }
    let (packets, fmt): (Vec<Packet>, _) = crate::clip_writer::encode_tracks(&[(Track::Mix, &mix)], 0)?;
    drop(mix);
    unsafe {
        let r = reader(src)?;
        let aud = file_audio_streams(src, &r);
        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 2)?;
        let attrs = attrs.ok_or_else(|| windows::core::Error::from(E_FAIL))?;
        attrs.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4)?;
        let _ = attrs.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1);
        let w = MFCreateSinkWriterFromURL(&HSTRING::from(dst.as_os_str()), None, &attrs)?;

        // Writer streams in the same order: video, new mix, the rest copied.
        let mut map: Vec<Option<u32>> = Vec::new();
        let mut mix_idx = None;
        let mut i = 0u32;
        while let Ok(t) = r.GetNativeMediaType(i, 0) {
            let major = t.GetGUID(&MF_MT_MAJOR_TYPE)?;
            if aud.first() == Some(&i) {
                let at = crate::clip_writer::audio_type(&fmt)?;
                let idx = w.AddStream(&at)?;
                w.SetInputMediaType(idx, &at, None)?;
                mix_idx = Some(idx);
                map.push(None);
            } else if major == MFMediaType_Video || major == MFMediaType_Audio {
                let idx = w.AddStream(&t)?;
                w.SetInputMediaType(idx, &t, None)?;
                map.push(Some(idx));
            } else {
                map.push(None);
            }
            i += 1;
        }
        let mix_idx = mix_idx.ok_or_else(|| windows::core::Error::from(E_FAIL))?;
        r.SetStreamSelection(ALL_STREAMS, false)?;
        for (i, m) in map.iter().enumerate() {
            if m.is_some() {
                r.SetStreamSelection(i as u32, true)?;
            }
        }
        let active = map.iter().filter(|m| m.is_some()).count();
        w.BeginWriting()?;

        let mut pending = packets.iter().peekable();
        let mut write_mix_until = |t: i64| -> Result<()> {
            while let Some(p) = pending.next_if(|p| p.pts <= t) {
                let s = crate::mf::sample_from_bytes(&p.data, p.pts, p.dur)?;
                s.SetUINT32(&MFSampleExtension_CleanPoint, 1)?;
                w.WriteSample(mix_idx, &s)?;
            }
            Ok(())
        };
        let mut ended = 0usize;
        let mut last = 0i64;
        while ended < active {
            let mut stream = 0u32;
            let mut flags = 0u32;
            let mut ts = 0i64;
            let mut sample: Option<IMFSample> = None;
            r.ReadSample(ANY_STREAM, 0, Some(&mut stream), Some(&mut flags), Some(&mut ts), Some(&mut sample))?;
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                ended += 1;
            }
            let (Some(s), Some(Some(idx))) = (sample, map.get(stream as usize)) else { continue };
            write_mix_until(ts)?;
            last = last.max(ts + s.GetSampleDuration().unwrap_or(0));
            w.WriteSample(*idx, &s)?;
        }
        write_mix_until(i64::MAX)?;
        w.Finalize()?;
        let mut reference = vec![packets.iter().map(|p| p.data.len() as u32).collect::<Vec<u32>>()];
        if let Ok(src_sizes) = crate::mp4meta::audio_sample_sizes(src) {
            reference.extend(src_sizes.into_iter().skip(1));
        }
        label(dst, Some(&reference));
        Ok(last as f64 / HNS)
    }
}
