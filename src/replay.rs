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
    System,
    Mic,
    Voice,
}

/// An audio source kept as PCM in the buffer (see tracks.rs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Src {
    System = 0,
    Mic = 1,
    Voice = 2,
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

/// One source's PCM (interleaved stereo i16), first frame index = start.
#[derive(Default)]
struct Ring {
    start: i64,
    samples: VecDeque<i16>,
}

#[derive(Default)]
struct Inner {
    /// Video packets only: audio is kept as PCM and encoded when a clip is saved.
    packets: VecDeque<Packet>,
    video: Option<VideoFormat>,
    bytes: usize,
    /// System audio, mic and voice chat as 16-bit stereo PCM (192 KB/s each), so a
    /// saved clip can get its tracks mixed, cleaned up and normalized.
    pcm: [Ring; 3],
}

#[derive(Default)]
pub struct ReplayBuffer {
    inner: Mutex<Inner>,
}

pub struct Snapshot {
    pub packets: Vec<Packet>,
    /// Each source's PCM, in Src order.
    pub pcm: [crate::tracks::Pcm; 3],
    pub video: Option<VideoFormat>,
}

impl ReplayBuffer {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn set_video_format(&self, f: VideoFormat) {
        self.inner.lock().unwrap().video = Some(f);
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

    /// Append a source's PCM (interleaved stereo i16) that starts at absolute frame `first`.
    pub fn push_pcm(&self, src: Src, first: i64, pcm: &[i16]) {
        const CH: usize = config::AUDIO_CHANNELS as usize;
        let mut g = self.inner.lock().unwrap();
        let r = &mut g.pcm[src as usize];
        let end = r.start + (r.samples.len() / CH) as i64;
        if r.samples.is_empty() || first != end {
            r.samples.clear();
            r.start = first;
        }
        r.samples.extend(pcm.iter().copied());
        let keep = (crate::user_settings::clip_seconds() + 3) as usize * config::AUDIO_RATE as usize * CH;
        if r.samples.len() > keep {
            let drop = (r.samples.len() - keep) / CH * CH;
            r.samples.drain(..drop);
            r.start += (drop / CH) as i64;
        }
    }

    pub fn memory_bytes(&self) -> usize {
        let g = self.inner.lock().unwrap();
        g.bytes + g.pcm.iter().map(|r| r.samples.len() * 2).sum::<usize>()
    }

    pub fn snapshot(&self) -> Snapshot {
        let g = self.inner.lock().unwrap();
        let pcm = |i: usize| crate::tracks::Pcm { start: g.pcm[i].start, samples: g.pcm[i].samples.iter().copied().collect() };
        Snapshot { packets: g.packets.iter().cloned().collect(), pcm: [pcm(0), pcm(1), pcm(2)], video: g.video.clone() }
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
                buf.push(pkt(Track::System, t, true));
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
