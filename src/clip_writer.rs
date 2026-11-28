//! Writes a snapshot of the replay buffer to MP4. Packets are already
//! compressed, so the Sink Writer just remuxes them (no re-encode): saving a
//! 30 s clip takes well under a second and costs nothing on the GPU.

use std::path::{Path, PathBuf};

use windows::core::{Result, HSTRING};
use windows::Win32::Media::MediaFoundation::*;

use crate::mf::{self, pack};
use crate::replay::{AudioFormat, Packet, Snapshot, Track, VideoFormat};

pub fn clips_dir() -> PathBuf {
    let base = std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("Videos").join("ScreenClips")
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

fn audio_type(a: &AudioFormat) -> Result<IMFMediaType> {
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
    let settings = crate::user_settings::current();
    let normalized = if settings.normalize { normalized_mix(snap, start, settings.target_lufs) } else { None };
    let (packets, mix) = match normalized {
        Some((new_mix, fmt)) => {
            let mut p: Vec<Packet> = snap.packets.iter().filter(|p| p.track != Track::Mix).cloned().collect();
            p.extend(new_mix);
            p.sort_by_key(|p| p.pts);
            (p, Some(fmt))
        }
        None => (snap.packets.clone(), snap.mix.clone()),
    };
    write_inner(snap, &packets, &mix, video, start, path).map_err(|e| format!("{e}"))
}

/// Re-encodes the mixed track from the kept PCM at the target loudness
/// (one gain for the clip, plus a peak limiter). ~30 s of AAC takes a few ms.
fn normalized_mix(snap: &Snapshot, start: i64, target: f32) -> Option<(Vec<Packet>, AudioFormat)> {
    use crate::config::AUDIO_RATE;
    const CH: usize = crate::config::AUDIO_CHANNELS as usize;
    const FRAME: usize = 1024;
    snap.mix.as_ref()?;
    let hns = crate::clock::HNS_PER_SEC;
    let rate = AUDIO_RATE as i64;
    let first = (start * rate + hns - 1) / hns;
    let skip = (first - snap.pcm_start).max(0) as usize * CH;
    if skip >= snap.pcm.len() {
        return None;
    }
    let f0 = snap.pcm_start + (skip / CH) as i64;
    let mut pcm = snap.pcm[skip..].to_vec();
    pcm.truncate(pcm.len() / (FRAME * CH) * (FRAME * CH));
    let t0 = std::time::Instant::now();
    let rep = crate::loudness::normalize(&mut pcm, target as f64);
    unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
    }
    let (mut enc, fmt) = match crate::audio::AacEncoder::new() {
        Ok(v) => v,
        Err(e) => {
            crate::log!("Loudness: AAC encoder unavailable ({e}); saving the mix as recorded");
            return None;
        }
    };
    let mut out = Vec::new();
    for (i, chunk) in pcm.chunks(FRAME * CH).enumerate() {
        let bytes: Vec<u8> = chunk.iter().flat_map(|&x| ((x.clamp(-1.0, 1.0) * 32767.0).round() as i16).to_le_bytes()).collect();
        let pts = (f0 + (i * FRAME) as i64) * hns / rate;
        if let Err(e) = enc.encode(&bytes, pts, &mut out) {
            crate::log!("Loudness: encode failed ({e}); saving the mix as recorded");
            return None;
        }
    }
    let _ = enc.drain(&mut out);
    crate::log!(
        "Loudness: measured {}, gain {:+.1} dB, limiter {:.1} dB, target {target} LUFS ({} ms)",
        rep.measured.map(|l| format!("{l:.1} LUFS")).unwrap_or_else(|| "silence".into()),
        rep.gain_db,
        rep.limited_db,
        t0.elapsed().as_millis()
    );
    let packets = out.into_iter().map(|(data, pts, dur)| Packet { track: Track::Mix, data, pts, dur, key: true }).collect();
    Some((packets, fmt))
}

fn write_inner(snap: &Snapshot, packets: &[Packet], mix: &Option<AudioFormat>, video: &VideoFormat, start: i64, path: &Path) -> Result<f64> {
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

        let add_audio = |a: &Option<AudioFormat>| -> Result<Option<u32>> {
            match a {
                Some(a) => {
                    let at = audio_type(a)?;
                    let idx = writer.AddStream(&at)?;
                    writer.SetInputMediaType(idx, &at, None)?;
                    Ok(Some(idx))
                }
                None => Ok(None),
            }
        };
        // Track order: video, mix (system + mic), system audio, mic.
        let mix_idx = add_audio(mix)?;
        let (sys_idx, mic_idx) = if crate::config::SEPARATE_AUDIO_TRACKS || mix.is_none() {
            (add_audio(&snap.sys_audio)?, add_audio(&snap.mic)?)
        } else {
            (None, None)
        };

        writer.BeginWriting()?;
        let mut last = start;
        for p in packets.iter().filter(|p| p.pts >= start) {
            let idx = match p.track {
                Track::Video => Some(v_idx),
                Track::Mix => mix_idx,
                Track::SystemAudio => sys_idx,
                Track::Mic => mic_idx,
            };
            let Some(idx) = idx else { continue };
            let s = mf::sample_from_bytes(&p.data, p.pts - start, p.dur)?;
            if p.key {
                s.SetUINT32(&MFSampleExtension_CleanPoint, 1)?;
            }
            writer.WriteSample(idx, &s)?;
            last = last.max(p.pts + p.dur);
        }
        writer.Finalize()?;
        Ok((last - start) as f64 / 1e7)
    }
}
