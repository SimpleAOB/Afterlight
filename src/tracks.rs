//! A clip's audio tracks, built on save from the PCM the replay buffer keeps
//! for each source (system, mic, voice chat):
//!
//! 1. Mix: system + mic + voice chat (mic and voice chat can be left out in
//!    Settings, or per clip in the player). Players play this one.
//! 2. System: everything on the output except voice chat apps (games,
//!    browser, music...).
//! 3. Mic.
//! 4. Voice chat: the apps in VOICE_APPS.
//!
//! Only the mix is enabled in the MP4, so players that would otherwise pick
//! (or play together) the other tracks stick to it (see mp4meta.rs).
//!
//! Pure Rust with no Windows calls, so it is unit-tested on any platform.

pub const CH: usize = 2;

/// Track names in file order, as shown by players and editors.
pub const NAMES: [&str; 4] = ["Mix", "System", "Mic", "Voice chat"];
/// The same, as stored in clips.json.
pub const KEYS: [&str; 4] = ["mix", "system", "mic", "voice"];

/// Communication apps whose sound goes to the voice chat track instead of
/// the system track. Lowercase exe names.
pub const VOICE_APPS: &[&str] = &[
    "discord.exe",
    "discordptb.exe",
    "discordcanary.exe",
    "vesktop.exe",
    "teamspeak.exe",
    "ts3client_win64.exe",
    "ts3client_win32.exe",
    "mumble.exe",
    "ms-teams.exe",
    "teams.exe",
    "zoom.exe",
    "skype.exe",
    "slack.exe",
];

/// Interleaved stereo i16 PCM starting at absolute frame `start`.
#[derive(Clone, Default)]
pub struct Pcm {
    pub start: i64,
    pub samples: Vec<i16>,
}

impl Pcm {
    /// Frames [first, first + n) as f32 (1.0 = full scale) times `gain`.
    /// Anything the source doesn't cover is silence.
    pub fn slice(&self, first: i64, n: usize, gain: f32) -> Vec<f32> {
        let mut out = vec![0.0f32; n * CH];
        let have = (self.samples.len() / CH) as i64;
        let from = (self.start - first).max(0);
        let to = (self.start + have - first).min(n as i64);
        let g = gain / 32768.0;
        for f in from..to.max(from) {
            let src = ((first + f - self.start) as usize) * CH;
            for c in 0..CH {
                out[f as usize * CH + c] = self.samples[src + c] as f32 * g;
            }
        }
        out
    }
}

/// The mix of the separate tracks (all the same length).
pub fn mix(system: &[f32], mic: &[f32], voice: &[f32], with_mic: bool, with_voice: bool) -> Vec<f32> {
    let mut out = system.to_vec();
    for (on, t) in [(with_mic, mic), (with_voice, voice)] {
        if on {
            for (o, x) in out.iter_mut().zip(t) {
                *o += *x;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slice_pads_with_silence() {
        let p = Pcm { start: 10, samples: vec![16384; 4 * CH] }; // frames 10..14
        let s = p.slice(8, 8, 1.0); // frames 8..16
        let l: Vec<f32> = s.chunks(CH).map(|f| f[0]).collect();
        assert_eq!(l, vec![0.0, 0.0, 0.5, 0.5, 0.5, 0.5, 0.0, 0.0]);
        assert_eq!(p.slice(100, 3, 1.0), vec![0.0; 3 * CH]);
        assert_eq!(p.slice(0, 3, 1.0), vec![0.0; 3 * CH]);
        assert_eq!(p.slice(11, 2, 2.0), vec![1.0; 2 * CH]);
    }

    #[test]
    fn mix_leaves_out_what_is_off() {
        let (g, m, v) = (vec![0.1f32; 4], vec![0.2f32; 4], vec![0.4f32; 4]);
        assert!((mix(&g, &m, &v, true, true)[0] - 0.7).abs() < 1e-6);
        assert!((mix(&g, &m, &v, false, true)[0] - 0.5).abs() < 1e-6);
        assert!((mix(&g, &m, &v, true, false)[0] - 0.3).abs() < 1e-6);
        assert!((mix(&g, &m, &v, false, false)[0] - 0.1).abs() < 1e-6);
    }
}
