//! 48 kHz stereo float PCM in, 20 ms Opus packets out.

use opus_pure::{Application, OpusEncoder, MAX_PACKET_BYTES};
use std::sync::Arc;

pub const RATE: u32 = 48_000;
pub const FRAME: usize = 960; // 20 ms per channel

pub struct Opus {
    enc: OpusEncoder,
    pending: Vec<f32>,
    out: Vec<u8>,
    /// Sample position of pending[0].
    pos: u64,
}

impl Opus {
    pub fn new(kbps: u32) -> Result<Opus, String> {
        let mut enc = OpusEncoder::new(RATE as i32, 2, Application::Audio).map_err(|e| e.to_string())?;
        enc.bitrate_bps = (kbps * 1000) as i32;
        Ok(Opus { enc, pending: Vec::with_capacity(FRAME * 4), out: vec![0; MAX_PACKET_BYTES], pos: 0 })
    }

    /// Feed interleaved stereo samples; calls `emit(packet, sample_pos)` per 20 ms.
    pub fn push(&mut self, pcm: &[f32], mut emit: impl FnMut(Arc<[u8]>, u64)) {
        self.pending.extend_from_slice(pcm);
        let mut off = 0;
        while self.pending.len() - off >= FRAME * 2 {
            match self.enc.encode(&self.pending[off..off + FRAME * 2], FRAME, &mut self.out) {
                Ok(n) => emit(Arc::from(&self.out[..n]), self.pos),
                Err(e) => crate::log!("Opus encode failed: {e}"),
            }
            off += FRAME * 2;
            self.pos += FRAME as u64;
        }
        self.pending.drain(..off);
    }
}
