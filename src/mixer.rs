//! Mixes system audio and mic into one stream for the first audio track.
//! Both audio threads hand over PCM (continuous on the shared clock) tagged with an
//! absolute frame index. A range is emitted once both sources reached it; a source
//! that is missing or >500 ms behind counts as silence.
//!
//! Each source gets its volume from Settings (0-400%). The mix stays in f32,
//! so a boost doesn't clip here; the clip's limiter deals with peaks on save.

use std::collections::VecDeque;

use crate::config::{AUDIO_CHANNELS, AUDIO_RATE};

const CH: usize = AUDIO_CHANNELS as usize;
const MAX_WAIT: i64 = AUDIO_RATE as i64 / 2; // 500 ms

#[derive(Default)]
struct Source { start: i64, samples: VecDeque<i16>, seen: bool }

impl Source {
    fn end(&self) -> i64 { self.start + (self.samples.len() / CH) as i64 }
    fn frame(&self, idx: i64, ch: usize) -> i32 {
        if idx < self.start || idx >= self.end() { return 0; }
        self.samples[((idx - self.start) as usize) * CH + ch] as i32
    }
    fn drop_before(&mut self, idx: i64) {
        if idx <= self.start { return; }
        let n = (((idx - self.start) as usize) * CH).min(self.samples.len());
        self.samples.drain(..n);
        self.start += (n / CH) as i64;
    }
}

pub struct Mixer { sources: [Source; 2], next: Option<i64> }

impl Mixer {
    pub fn new() -> Self { Self { sources: [Source::default(), Source::default()], next: None } }

    /// src: 0 = system, 1 = mic. Returns (first frame index, mixed f32 PCM, 1.0 = full scale).
    pub fn push(&mut self, src: usize, start: i64, pcm: &[u8]) -> Option<(i64, Vec<f32>)> {
        let s = &mut self.sources[src];
        if !s.seen || s.samples.is_empty() { s.start = start; s.seen = true; }
        else if start != s.end() { s.samples.clear(); s.start = start; }
        s.samples.extend(pcm.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])));

        let next = *self.next.get_or_insert(start);
        let ends: Vec<i64> = self.sources.iter().filter(|s| s.seen).map(|s| s.end()).collect();
        let lo = *ends.iter().min()?;
        let hi = *ends.iter().max()?;
        let seen = self.sources.iter().filter(|s| s.seen).count();
        let until = if seen < 2 || hi - lo > MAX_WAIT { hi - MAX_WAIT } else { lo };
        if until <= next { return None; }
        let frames = (until - next) as usize;
        let mut out = Vec::with_capacity(frames * CH);
        let g = [crate::user_settings::gain(0) / 32768.0, crate::user_settings::gain(1) / 32768.0];
        for f in 0..frames as i64 {
            let idx = next + f;
            for ch in 0..CH {
                out.push(self.sources[0].frame(idx, ch) as f32 * g[0] + self.sources[1].frame(idx, ch) as f32 * g[1]);
            }
        }
        self.next = Some(until);
        for s in self.sources.iter_mut() { s.drop_before(until); }
        Some((next, out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn pcm(frames: usize, v: i16) -> Vec<u8> { std::iter::repeat(v.to_le_bytes()).take(frames * CH).flatten().collect() }
    fn first(out: &[f32]) -> i16 { (out[0] * 32768.0).round() as i16 }
    #[test]
    fn mixes_overlapping_ranges() {
        let mut m = Mixer::new();
        assert!(m.push(0, 1000, &pcm(1000, 100)).is_none());
        let (start, out) = m.push(1, 1000, &pcm(1000, 50)).unwrap();
        assert_eq!(start, 1000);
        assert_eq!(out.len(), 1000 * CH);
        assert_eq!(first(&out), 150);
    }
    #[test]
    fn keeps_headroom_instead_of_clipping() {
        let mut m = Mixer::new();
        m.push(0, 0, &pcm(100, 30000));
        let (_, out) = m.push(1, 0, &pcm(100, 30000)).unwrap();
        assert!((out[0] - 60000.0 / 32768.0).abs() < 1e-6);
    }
    #[test]
    fn keeps_going_when_one_source_is_missing() {
        let mut m = Mixer::new();
        let mut total = 0usize;
        for i in 0..200 {
            if let Some((_, out)) = m.push(0, i * 480, &pcm(480, 7)) { assert_eq!(first(&out), 7); total += out.len() / CH; }
        }
        assert_eq!(total as i64, 200 * 480 - MAX_WAIT);
    }
}
