//! The replay buffer: compressed packets for every track, kept in RAM for the
//! last clip_seconds() (+ a little slack so a clip can start on a keyframe).
//! Saving a clip copies the Arc'd packets out under the lock (cheap) and muxes
//! them to MP4 on a separate thread with no re-encoding.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use crate::clock::HNS_PER_SEC;
use crate::config;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Track {
    Video,
    Mix,
    SystemAudio,
    Mic,
}

#[derive(Clone)]
pub struct Packet {
    pub track: Track,
    pub data: Arc<[u8]>,
    pub pts: i64,
    pub dur: i64,
    pub key: bool,
}

#[derive(Clone, Debug)]
pub struct VideoFormat {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate: u32,
    /// Annex-B SPS + PPS, needed by the MP4 sink.
    pub seq_header: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct AudioFormat {
    pub sample_rate: u32,
    pub channels: u32,
    pub avg_bytes_per_sec: u32,
    /// MF_MT_USER_DATA from the AAC encoder's output type (HEAACWAVEINFO tail + AudioSpecificConfig).
    pub user_data: Vec<u8>,
}

#[derive(Default)]
struct Inner {
    packets: VecDeque<Packet>,
    video: Option<VideoFormat>,
    mix: Option<AudioFormat>,
    sys_audio: Option<AudioFormat>,
    mic: Option<AudioFormat>,
    bytes: usize,
    /// The mixed track as f32 stereo PCM (about 12 MB), so a saved clip can be
    /// loudness-normalized without decoding AAC. First frame index = pcm_start.
    pcm: VecDeque<f32>,
    pcm_start: i64,
}

#[derive(Default)]
pub struct ReplayBuffer {
    inner: Mutex<Inner>,
}

pub struct Snapshot {
    pub packets: Vec<Packet>,
    /// Mixed PCM (interleaved stereo f32) starting at absolute frame `pcm_start`.
    pub pcm: Vec<f32>,
    pub pcm_start: i64,
    pub video: Option<VideoFormat>,
    pub mix: Option<AudioFormat>,
    pub sys_audio: Option<AudioFormat>,
    pub mic: Option<AudioFormat>,
}

impl ReplayBuffer {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn set_video_format(&self, f: VideoFormat) {
        self.inner.lock().unwrap().video = Some(f);
    }

    pub fn set_audio_format(&self, track: Track, f: AudioFormat) {
        let mut g = self.inner.lock().unwrap();
        match track {
            Track::Mix => g.mix = Some(f),
            Track::SystemAudio => g.sys_audio = Some(f),
            Track::Mic => g.mic = Some(f),
            Track::Video => {}
        }
    }

    pub fn push(&self, p: Packet) {
        let mut g = self.inner.lock().unwrap();
        g.bytes += p.data.len();
        let newest = p.pts;
        let is_video = p.track == Track::Video;
        g.packets.push_back(p);
        if is_video {
            // Keep clip_seconds() plus 3 s of slack so the clip can begin on the
            // keyframe at or before the cut point (GOP is 1 s).
            let cutoff = newest - (crate::user_settings::clip_seconds() + 3) * HNS_PER_SEC;
            while let Some(front) = g.packets.front() {
                if front.pts >= cutoff {
                    break;
                }
                let len = front.data.len();
                g.packets.pop_front();
                g.bytes -= len;
            }
        }
    }

    /// Append mixed PCM that starts at absolute frame `first`.
    pub fn push_pcm(&self, first: i64, pcm: &[f32]) {
        const CH: usize = config::AUDIO_CHANNELS as usize;
        let mut g = self.inner.lock().unwrap();
        let end = g.pcm_start + (g.pcm.len() / CH) as i64;
        if g.pcm.is_empty() || first != end {
            g.pcm.clear();
            g.pcm_start = first;
        }
        g.pcm.extend(pcm.iter().copied());
        let keep = (crate::user_settings::clip_seconds() + 3) as usize * config::AUDIO_RATE as usize * CH;
        if g.pcm.len() > keep {
            let drop = (g.pcm.len() - keep) / CH * CH;
            g.pcm.drain(..drop);
            g.pcm_start += (drop / CH) as i64;
        }
    }

    pub fn memory_bytes(&self) -> usize {
        self.inner.lock().unwrap().bytes
    }

    pub fn snapshot(&self) -> Snapshot {
        let g = self.inner.lock().unwrap();
        Snapshot {
            packets: g.packets.iter().cloned().collect(),
            pcm: g.pcm.iter().copied().collect(),
            pcm_start: g.pcm_start,
            video: g.video.clone(),
            mix: g.mix.clone(),
            sys_audio: g.sys_audio.clone(),
            mic: g.mic.clone(),
        }
    }
}

impl Snapshot {
    /// Pick the clip start: the last video keyframe at or before (newest - clip_seconds()).
    /// Falls back to the oldest keyframe when less than clip_seconds() is buffered.
    pub fn clip_start(&self) -> Option<i64> {
        let newest = self.packets.iter().rev().find(|p| p.track == Track::Video)?.pts;
        let target = newest - crate::user_settings::clip_seconds() * HNS_PER_SEC;
        let mut best: Option<i64> = None;
        for p in self.packets.iter().filter(|p| p.track == Track::Video && p.key) {
            if p.pts <= target || best.is_none() {
                best = Some(p.pts);
            } else {
                break;
            }
        }
        best
    }
}

/// Pull SPS and PPS out of an Annex-B keyframe and return them as an Annex-B
/// sequence header (00 00 00 01 SPS 00 00 00 01 PPS).
pub fn extract_seq_header(annexb: &[u8]) -> Option<Vec<u8>> {
    let mut nals: Vec<&[u8]> = Vec::new();
    let mut i = 0;
    let mut start: Option<usize> = None;
    while i + 3 <= annexb.len() {
        let sc3 = annexb[i] == 0 && annexb[i + 1] == 0 && annexb[i + 2] == 1;
        if sc3 {
            if let Some(s) = start {
                let mut end = i;
                // trailing zero of a 4-byte start code belongs to the next code
                while end > s && annexb[end - 1] == 0 {
                    end -= 1;
                }
                nals.push(&annexb[s..end]);
            }
            i += 3;
            start = Some(i);
        } else {
            i += 1;
        }
    }
    if let Some(s) = start {
        if s < annexb.len() {
            nals.push(&annexb[s..]);
        }
    }
    let sps = nals.iter().find(|n| !n.is_empty() && n[0] & 0x1f == 7)?;
    let pps = nals.iter().find(|n| !n.is_empty() && n[0] & 0x1f == 8)?;
    let mut out = Vec::with_capacity(sps.len() + pps.len() + 8);
    out.extend_from_slice(&[0, 0, 0, 1]);
    out.extend_from_slice(sps);
    out.extend_from_slice(&[0, 0, 0, 1]);
    out.extend_from_slice(pps);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seq_header_from_annexb() {
        let frame = [
            0, 0, 0, 1, 0x67, 0xAA, 0xBB, // SPS
            0, 0, 0, 1, 0x68, 0xCC, // PPS
            0, 0, 1, 0x65, 0x11, 0x22, // IDR slice
        ];
        let h = extract_seq_header(&frame).unwrap();
        assert_eq!(h, vec![0, 0, 0, 1, 0x67, 0xAA, 0xBB, 0, 0, 0, 1, 0x68, 0xCC]);
    }

    fn pkt(track: Track, pts_s: f64, key: bool) -> Packet {
        Packet { track, data: Arc::from(vec![0u8; 10]), pts: (pts_s * 1e7) as i64, dur: 0, key }
    }

    #[test]
    fn trims_and_picks_keyframe() {
        let buf = ReplayBuffer::new();
        for i in 0..(60 * 60) {
            let t = i as f64 / 60.0;
            buf.push(pkt(Track::Video, t, i % 60 == 0));
            if i % 2 == 0 {
                buf.push(pkt(Track::SystemAudio, t, true));
            }
        }
        let s = buf.snapshot();
        let oldest = s.packets.first().unwrap().pts as f64 / 1e7;
        assert!(oldest >= 59.98 - 33.0 - 0.1, "oldest {oldest}");
        let start = s.clip_start().unwrap() as f64 / 1e7;
        // newest is ~59.98 s, target ~29.98 s, last keyframe at or before = 29 s
        assert!((start - 29.0).abs() < 1e-6, "start {start}");
    }
}
