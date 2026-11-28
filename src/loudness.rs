//! Loudness normalisation for saved clips: measure integrated loudness
//! (ITU-R BS.1770-4, the LUFS that YouTube/Spotify/Discord-style targets use),
//! apply one gain for the whole clip, then a look-ahead peak limiter so a
//! boost never clips. Runs once per saved clip on ~30 s of audio, so it costs
//! a few milliseconds and nothing while recording.
//!
//! Pure Rust with no Windows calls, so it is unit-tested on any platform.

/// Interleaved stereo f32 samples at 48 kHz, nominal range -1..1.
pub const RATE: usize = 48_000;
const CH: usize = 2;

struct Biquad {
    b: [f64; 3],
    a: [f64; 3],
    z: [f64; 2],
}

impl Biquad {
    fn new(b: [f64; 3], a: [f64; 3]) -> Self {
        Self { b, a, z: [0.0; 2] }
    }
    fn run(&mut self, x: f64) -> f64 {
        // Transposed direct form II.
        let y = self.b[0] * x + self.z[0];
        self.z[0] = self.b[1] * x - self.a[1] * y + self.z[1];
        self.z[1] = self.b[2] * x - self.a[2] * y;
        y
    }
}

/// K-weighting filters from BS.1770 (coefficients for 48 kHz).
fn k_filters() -> (Biquad, Biquad) {
    (
        Biquad::new([1.53512485958697, -2.69169618940638, 1.19839281085285], [1.0, -1.69065929318241, 0.73248077421585]),
        Biquad::new([1.0, -2.0, 1.0], [1.0, -1.99004745483398, 0.99007225036621]),
    )
}

/// Integrated loudness in LUFS, or None when there's under 400 ms of audio
/// or it is all below the -70 LUFS gate (silence).
pub fn integrated_lufs(pcm: &[f32]) -> Option<f64> {
    let frames = pcm.len() / CH;
    let block = RATE * 400 / 1000; // 400 ms
    let step = RATE * 100 / 1000; // 75% overlap
    if frames < block {
        return None;
    }
    // K-weighted squares per 100 ms step, summed over channels.
    let steps = frames / step;
    let mut step_power = vec![0.0f64; steps];
    for ch in 0..CH {
        let (mut f1, mut f2) = k_filters();
        for i in 0..steps * step {
            let y = f2.run(f1.run(pcm[i * CH + ch] as f64));
            step_power[i / step] += y * y;
        }
    }
    let per_block = step_power.windows(4).map(|w| w.iter().sum::<f64>() / block as f64);
    let blocks: Vec<f64> = per_block.collect();
    let lufs = |p: f64| -0.691 + 10.0 * p.log10();
    let abs: Vec<f64> = blocks.iter().copied().filter(|&p| p > 0.0 && lufs(p) > -70.0).collect();
    if abs.is_empty() {
        return None;
    }
    let rel_gate = lufs(abs.iter().sum::<f64>() / abs.len() as f64) - 10.0;
    let gated: Vec<f64> = abs.into_iter().filter(|&p| lufs(p) > rel_gate).collect();
    if gated.is_empty() {
        return None;
    }
    Some(lufs(gated.iter().sum::<f64>() / gated.len() as f64))
}

/// Look-ahead peak limiter, done offline in two passes so the gain ramps
/// down smoothly *before* each peak (no clicks) and recovers over `release`.
/// Returns the largest gain reduction applied, in dB (0 = untouched).
pub fn limit(pcm: &mut [f32], ceiling: f32) -> f64 {
    let frames = pcm.len() / CH;
    if frames == 0 {
        return 0.0;
    }
    let look = RATE * 5 / 1000; // 5 ms attack/look-ahead
    let release = RATE * 150 / 1000;
    let mut g: Vec<f32> = (0..frames)
        .map(|i| {
            let peak = pcm[i * CH].abs().max(pcm[i * CH + 1].abs());
            if peak > ceiling { ceiling / peak } else { 1.0 }
        })
        .collect();
    // Backward pass: start lowering the gain `look` samples before a peak.
    let down = 1.0 / look as f32;
    for i in (0..frames - 1).rev() {
        g[i] = g[i].min(g[i + 1] + down);
    }
    // Forward pass: recover slowly after it.
    let up = 1.0 / release as f32;
    for i in 1..frames {
        g[i] = g[i].min(g[i - 1] + up);
    }
    let mut min_g = 1.0f32;
    for (i, gi) in g.iter().enumerate() {
        min_g = min_g.min(*gi);
        pcm[i * CH] *= gi;
        pcm[i * CH + 1] *= gi;
    }
    -20.0 * (min_g as f64).log10()
}

pub struct Report {
    pub measured: Option<f64>,
    pub gain_db: f64,
    pub limited_db: f64,
}

/// Bring a clip's audio to `target` LUFS with peaks kept under about -1 dBTP.
/// Gain is capped at +24 dB so near-silent clips aren't blown up into noise.
pub fn normalize(pcm: &mut [f32], target: f64) -> Report {
    let measured = integrated_lufs(pcm);
    let gain_db = match measured {
        Some(l) => (target - l).clamp(-30.0, 24.0),
        None => 0.0,
    };
    let g = 10f64.powf(gain_db / 20.0) as f32;
    if (g - 1.0).abs() > 1e-4 {
        for s in pcm.iter_mut() {
            *s *= g;
        }
    }
    // -1.5 dBFS sample ceiling leaves room for inter-sample peaks (~-1 dBTP).
    let limited_db = limit(pcm, 10f32.powf(-1.5 / 20.0));
    Report { measured, gain_db, limited_db }
}

/// f32 -> 16-bit PCM with a gentle knee above 0.9, used for the live mix so a
/// boosted source rounds off instead of hard clipping.
pub fn soft_clip_i16(x: f32) -> i16 {
    let a = x.abs();
    let y = if a <= 0.9 { a } else { 0.9 + 0.1 * ((a - 0.9) / 0.1).tanh() };
    (y.copysign(x) * 32767.0).round() as i16
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(freq: f64, amp: f32, secs: f64) -> Vec<f32> {
        let n = (RATE as f64 * secs) as usize;
        let mut v = Vec::with_capacity(n * 2);
        for i in 0..n {
            let s = amp * (2.0 * std::f64::consts::PI * freq * i as f64 / RATE as f64).sin() as f32;
            v.push(s);
            v.push(s);
        }
        v
    }

    #[test]
    fn measures_reference_tone() {
        // A 1 kHz stereo sine at -20 dBFS reads about -20 LUFS (K-weighting is ~+0.7 dB at 1 kHz,
        // cancelled by the -0.691 offset).
        let l = integrated_lufs(&sine(1000.0, 0.1, 5.0)).unwrap();
        assert!((l - -20.0).abs() < 0.2, "{l}");
        // One channel only reads 3 dB lower.
        let mut mono = sine(1000.0, 0.1, 5.0);
        for i in 0..mono.len() / 2 {
            mono[i * 2 + 1] = 0.0;
        }
        let m = integrated_lufs(&mono).unwrap();
        assert!((m - -23.0).abs() < 0.2, "{m}");
    }

    #[test]
    fn silence_is_left_alone() {
        let mut s = vec![0.0f32; RATE * 2 * 3];
        let r = normalize(&mut s, -14.0);
        assert!(r.measured.is_none());
        assert_eq!(r.gain_db, 0.0);
        assert!(s.iter().all(|&x| x == 0.0));
    }

    #[test]
    fn normalizes_quiet_audio_up() {
        let mut s = sine(440.0, 0.02, 6.0);
        let r = normalize(&mut s, -14.0);
        assert!(r.gain_db > 10.0);
        let after = integrated_lufs(&s).unwrap();
        assert!((after - -14.0).abs() < 0.5, "{after}");
        let ceiling = 10f32.powf(-1.5 / 20.0) + 1e-4;
        assert!(s.iter().all(|x| x.abs() <= ceiling));
    }

    #[test]
    fn limiter_catches_peaks() {
        let mut s = sine(200.0, 2.0, 1.0); // 6 dB over full scale
        let red = limit(&mut s, 0.9);
        assert!(red > 6.0);
        assert!(s.iter().all(|x| x.abs() <= 0.9001));
    }

    #[test]
    fn soft_clip_is_bounded() {
        assert_eq!(soft_clip_i16(0.5), (0.5f32 * 32767.0).round() as i16);
        assert!(soft_clip_i16(5.0) <= i16::MAX);
        assert!(soft_clip_i16(-5.0) >= -i16::MAX);
        assert!(soft_clip_i16(1.0) < i16::MAX);
    }
}
