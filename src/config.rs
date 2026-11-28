//! Settings. Hard-coded for now; a settings file can come later.

// Clip length is a user setting now: user_settings::clip_seconds().
/// Output frame rate. Capture is throttled to this, so a 144/240 Hz monitor
/// doesn't make us process frames we would throw away.
pub const FPS: u32 = 60;
/// Bits per pixel per frame for CBR. 0.12 gives ~26 Mbps at 1440p60, ~15 Mbps at 1080p60.
pub const BITS_PER_PIXEL: f64 = 0.12;
pub const MIN_BITRATE: u32 = 8_000_000;
pub const MAX_BITRATE: u32 = 60_000_000;
/// AAC bitrate in bytes per second (MF AAC encoder accepts 12000, 16000, 20000, 24000).
pub const AAC_BYTES_PER_SEC: u32 = 24_000; // 192 kbps
pub const AUDIO_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u16 = 2;

// The save hotkey, volumes and loudness target are user settings now: see user_settings.rs.

/// Also write system audio and mic as separate extra tracks after the mix.
/// Off by default: some players pick one of the extra tracks instead of the
/// mix, so clips get a single audio track that every player plays.
pub const SEPARATE_AUDIO_TRACKS: bool = false;
