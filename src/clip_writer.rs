//! Writes a snapshot of the replay buffer to MP4. Video packets are already
//! compressed, so the Sink Writer just remuxes them (no re-encode): saving a
//! 30 s clip takes well under a second and costs nothing on the GPU.
//!
//! Audio is kept as PCM per source; on save it is turned into the clip's four
//! AAC tracks (mix, system, mic, voice chat: see tracks.rs), with the optional
//! mic noise removal first. That part runs at background priority.

use std::path::{Path, PathBuf};

use windows::core::{Result, HSTRING};
use windows::Win32::Media::MediaFoundation::*;

use crate::mf::{self, pack};
use crate::replay::{AudioFormat, Packet, Snapshot, Src, Track, VideoFormat};

pub fn clips_dir() -> PathBuf {
    crate::brand::clips_dir()
}

pub fn new_clip_path() -> PathBuf {
    let st = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    let name = format!(
        "Clip_{:04}-{:02}-{:02}_{:02}-{:02}-{:02}.mp4",
        st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond
    );
    clips_dir().join(name)
}

fn video_type(v: &VideoFormat) -> Result<IMFMediaType> {
    unsafe {
        let t = mf::new_type(&MFMediaType_Video, &MFVideoFormat_H264)?;
        t.SetUINT64(&MF_MT_FRAME_SIZE, pack(v.width, v.height))?;
        t.SetUINT64(&MF_MT_FRAME_RATE, pack(v.fps, 1))?;
        t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        t.SetUINT32(&MF_MT_AVG_BITRATE, v.bitrate)?;
        t.SetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &v.seq_header)?;
        Ok(t)
    }
}

pub fn audio_type(a: &AudioFormat) -> Result<IMFMediaType> {
    unsafe {
        let t = mf::new_type(&MFMediaType_Audio, &MFAudioFormat_AAC)?;
        t.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
        t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, a.sample_rate)?;
        t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, a.channels)?;
        t.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, a.avg_bytes_per_sec)?;
        t.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
        if !a.user_data.is_empty() {
            t.SetBlob(&MF_MT_USER_DATA, &a.user_data)?;
        }
        Ok(t)
    }
}

/// Returns the clip duration in seconds.
pub fn write_clip(snap: &Snapshot, path: &Path) -> std::result::Result<f64, String> {
    let video = snap.video.as_ref().ok_or("No video yet (encoder hasn't produced a keyframe)")?;
    let start = snap.clip_start().ok_or("Replay buffer is empty")?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("Can't create {}: {e}", dir.display()))?;
    }
    let end = snap.packets.iter().filter(|p| p.track == Track::Video).map(|p| p.pts + p.dur).max().unwrap_or(start);
    let settings = crate::user_settings::current();
    let (audio, fmt) = background(|| build_audio(snap, start, end, &settings)).unwrap_or_default();
    let mut packets: Vec<Packet> = snap.packets.iter().filter(|p| p.track == Track::Video).cloned().collect();
    packets.extend(audio);
    packets.sort_by_key(|p| p.pts);
    let secs = write_inner(&packets, fmt.as_ref(), video, start, path).map_err(|e| format!("{e}"))?;
    if fmt.is_some() {
        // What each audio track holds, by packet sizes, so the tracks can be put in order.
        let sizes = |t: Track| packets.iter().filter(|p| p.track == t && p.pts >= start).map(|p| p.data.len() as u32).collect::<Vec<u32>>();
        let reference = [sizes(Track::Mix), sizes(Track::System), sizes(Track::Mic), sizes(Track::Voice)];
        if let Err(e) = crate::mp4meta::label_audio(path, &crate::tracks::NAMES, Some(&reference)) {
            crate::log!("Couldn't label the audio tracks of {}: {e}", path.display());
        }
    }
    Ok(secs)
}

/// Runs `f` at background priority (low CPU, I/O and memory priority), so a
/// game running at the same time hardly notices.
pub fn background<T>(f: impl FnOnce() -> T) -> T {
    use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN, THREAD_MODE_BACKGROUND_END};
    let on = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN).is_ok() };
    let r = f();
    if on {
        unsafe {
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_END);
        }
    }
    r
}

/// Gives a running game the CPU back now and then during long audio work.
pub fn pace() {
    std::thread::sleep(std::time::Duration::from_millis(2));
}

/// The clip's audio tracks (mix, system, mic, voice chat) as AAC packets, from
/// the kept PCM: mic noise removal, volumes, mix, loudness for the mix.
fn build_audio(snap: &Snapshot, start: i64, end: i64, settings: &crate::user_settings::UserSettings) -> Option<(Vec<Packet>, Option<AudioFormat>)> {
    use crate::config::AUDIO_RATE;
    let hns = crate::clock::HNS_PER_SEC;
    let rate = AUDIO_RATE as i64;
    let first = (start * rate + hns - 1) / hns;
    let last = end * rate / hns;
    if last <= first {
        return None;
    }
    let n = (last - first) as usize;
    let t0 = std::time::Instant::now();
    let gain = crate::user_settings::gain;
    let system = snap.pcm[Src::System as usize].slice(first, n, gain(Src::System));
    let mut mic = snap.pcm[Src::Mic as usize].slice(first, n, 1.0);
    if settings.mic_denoise {
        crate::denoise::run(&mut mic, pace);
    }
    let g = gain(Src::Mic);
    if (g - 1.0).abs() > 1e-4 {
        mic.iter_mut().for_each(|x| *x *= g);
    }
    let voice = snap.pcm[Src::Voice as usize].slice(first, n, gain(Src::Voice));
    let mut mix = crate::tracks::mix(&system, &mic, &voice, settings.mic_in_mix, settings.voice_in_mix);
    let rep = settings.normalize.then(|| crate::loudness::normalize(&mut mix, settings.target_lufs as f64));
    let (packets, fmt) = match encode_tracks(&[(Track::Mix, &mix), (Track::System, &system), (Track::Mic, &mic), (Track::Voice, &voice)], first) {
        Ok(v) => v,
        Err(e) => {
            crate::log!("Audio: AAC encoding failed ({e}); saving the clip without sound");
            return None;
        }
    };
    let mut note = String::new();
    if let Some(rep) = rep {
        note = format!(
            ", loudness {} gain {:+.1} dB limiter {:.1} dB",
            rep.measured.map(|l| format!("{l:.1} LUFS")).unwrap_or_else(|| "silence".into()),
            rep.gain_db,
            rep.limited_db
        );
    }
    crate::log!(
        "Audio: 4 tracks{}{}{}{note} ({} ms)",
        if settings.mic_in_mix { "" } else { ", mic left out of the mix" },
        if settings.voice_in_mix { "" } else { ", voice chat left out of the mix" },
        if settings.mic_denoise { ", mic noise removed" } else { "" },
        t0.elapsed().as_millis()
    );
    Some((packets, Some(fmt)))
}

/// AAC-encodes interleaved stereo f32 tracks starting at absolute frame `first`.
pub fn encode_tracks(tracks: &[(Track, &[f32])], first: i64) -> windows::core::Result<(Vec<Packet>, AudioFormat)> {
    use crate::config::AUDIO_RATE;
    const CH: usize = crate::config::AUDIO_CHANNELS as usize;
    const FRAME: usize = 1024;
    let hns = crate::clock::HNS_PER_SEC;
    unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
    }
    let mut packets = Vec::new();
    let mut format = None;
    for &(track, pcm) in tracks {
        let (mut enc, fmt) = crate::audio::AacEncoder::new()?;
        format.get_or_insert(fmt);
        let mut out = Vec::new();
        for (i, chunk) in pcm.chunks(FRAME * CH).enumerate() {
            let bytes: Vec<u8> = chunk.iter().flat_map(|&x| crate::loudness::soft_clip_i16(x).to_le_bytes()).collect();
            let pts = (first + (i * FRAME) as i64) * hns / AUDIO_RATE as i64;
            enc.encode(&bytes, pts, &mut out)?;
            if i % 64 == 63 {
                pace();
            }
        }
        let _ = enc.drain(&mut out);
        packets.extend(out.into_iter().map(|(data, pts, dur)| Packet { track, data, pts, dur, key: true }));
    }
    Ok((packets, format.expect("at least one track")))
}

fn write_inner(packets: &[Packet], audio: Option<&AudioFormat>, video: &VideoFormat, start: i64, path: &Path) -> Result<f64> {
    unsafe {
        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 2)?;
        let attrs = attrs.unwrap();
        attrs.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4)?;
        let _ = attrs.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1);

        let url = HSTRING::from(path.as_os_str());
        let writer = MFCreateSinkWriterFromURL(&url, None, &attrs)?;

        // Same type in and out = passthrough (remux only).
        let vt = video_type(video)?;
        let v_idx = writer.AddStream(&vt)?;
        writer.SetInputMediaType(v_idx, &vt, None)?;

        // Track order: video, mix, system, mic, voice chat (tracks::NAMES).
        let mut audio_idx = [None; 4];
        if let Some(a) = audio {
            let at = audio_type(a)?;
            for slot in audio_idx.iter_mut() {
                let idx = writer.AddStream(&at)?;
                writer.SetInputMediaType(idx, &at, None)?;
                *slot = Some(idx);
            }
        }

        writer.BeginWriting()?;
        let mut last = start;
        for p in packets.iter().filter(|p| p.pts >= start) {
            let idx = match p.track {
                Track::Video => Some(v_idx),
                Track::Mix => audio_idx[0],
                Track::System => audio_idx[1],
                Track::Mic => audio_idx[2],
                Track::Voice => audio_idx[3],
            };
            let Some(idx) = idx else { continue };
            let s = mf::sample_from_bytes(&p.data, p.pts - start, p.dur)?;
            if p.key {
                s.SetUINT32(&MFSampleExtension_CleanPoint, 1)?;
            }
            writer.WriteSample(idx, &s)?;
            if p.track == Track::Video {
                last = last.max(p.pts + p.dur);
            }
        }
        writer.Finalize()?;
        Ok((last - start) as f64 / 1e7)
    }
}
