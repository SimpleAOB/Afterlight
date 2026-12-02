//! Mic noise removal (RNNoise, via the pure Rust nnnoiseless crate). Runs on
//! a saved clip's mic track, not live: about 0.15 s of one core per 30 s of
//! audio. The caller runs it at background priority; `pace` is called every
//! half second of audio so it can also yield to a running game.

use nnnoiseless::DenoiseState;

const CH: usize = 2;
const FRAME: usize = DenoiseState::FRAME_SIZE; // 480 = 10 ms at 48 kHz
/// RNNoise hands back each frame one frame late.
const DELAY: usize = FRAME;

/// Interleaved stereo f32 (1.0 = full scale), in place. The mic is mono in
/// practice, so both channels get the cleaned-up mid signal.
pub fn run(pcm: &mut [f32], mut pace: impl FnMut()) {
    let frames = pcm.len() / CH;
    if frames == 0 {
        return;
    }
    let mut st = DenoiseState::new();
    let mut inp = [0.0f32; FRAME];
    let mut out = [0.0f32; FRAME];
    let mut cleaned: Vec<f32> = Vec::with_capacity(frames + DELAY + FRAME);
    let total = frames + DELAY;
    let mut pos = 0;
    let mut n = 0usize;
    while pos < total {
        for (i, x) in inp.iter_mut().enumerate() {
            let f = pos + i;
            *x = if f < frames { (pcm[f * CH] + pcm[f * CH + 1]) * 0.5 * 32768.0 } else { 0.0 };
        }
        st.process_frame(&mut out, &inp);
        cleaned.extend(out.iter().map(|x| x / 32768.0));
        pos += FRAME;
        n += 1;
        if n % 50 == 0 {
            pace();
        }
    }
    for f in 0..frames {
        let y = cleaned[f + DELAY];
        pcm[f * CH] = y;
        pcm[f * CH + 1] = y;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chirp(n: usize, from: usize) -> Vec<f32> {
        (0..n)
            .flat_map(|i| {
                let t = (i as f32 - from as f32) / 48_000.0;
                let x = if i >= from { (2.0 * std::f32::consts::PI * (200.0 * t + 800.0 * t * t)).sin() * 0.3 } else { 0.0 };
                [x, x]
            })
            .collect()
    }

    #[test]
    fn keeps_timing() {
        let src = chirp(48_000, 20_000);
        let mut out = src.clone();
        run(&mut out, || {});
        assert_eq!(out.len(), src.len());
        // Best lag between input and output should be ~0 frames.
        let corr = |lag: i64| -> f64 {
            (24_000..40_000).map(|i| src[i * CH] as f64 * out[((i as i64 + lag) as usize) * CH] as f64).sum()
        };
        let best = (-600..600).max_by(|a, b| corr(*a).partial_cmp(&corr(*b)).unwrap()).unwrap();
        assert!(best.abs() <= 2, "lag {best}");
    }

    #[test]
    fn quiets_noise() {
        // Steady fan-like rumble with nothing else: should come out much quieter.
        let mut seed = 1u32;
        let mut lp = 0.0f32;
        let mut noise: Vec<f32> = (0..48_000 * 3)
            .flat_map(|_| {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                lp = lp * 0.9 + ((seed >> 8) as f32 / 16_777_216.0 - 0.5) * 0.1;
                let x = lp * 0.03;
                [x, x]
            })
            .collect();
        // Skip the first second, while it learns the noise.
        let energy = |v: &[f32]| v[48_000 * CH..].iter().map(|x| x * x).sum::<f32>();
        let before = energy(&noise);
        run(&mut noise, || {});
        let after = energy(&noise);
        assert!(after < before * 0.1, "before {before} after {after}");
    }
}
