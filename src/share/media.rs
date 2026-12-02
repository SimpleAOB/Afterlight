//! What the capture/encode side hands to the network side.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// One encoded video frame (H.264 Annex B access unit) or one Opus packet.
pub enum Media {
    Video { data: Arc<[u8]>, captured: Instant, keyframe: bool },
    /// `samples` is the 48 kHz sample position of the packet's first sample.
    Audio { data: Arc<[u8]>, captured: Instant, samples: u64 },
}

/// Knobs the network side turns on the encoders while live.
#[derive(Default)]
pub struct Controls {
    /// A viewer joined or lost packets: the next video frame should be a keyframe.
    pub want_keyframe: AtomicBool,
    /// Current video bitrate target; the encoder applies changes on the fly.
    pub bitrate_kbps: AtomicU32,
    /// Auto quality: how high the per-viewer bandwidth estimators should probe
    /// (0 = Auto off).
    pub bwe_desired_kbps: AtomicU32,
    /// Encoder stats for the UI.
    pub frames_encoded: AtomicU64,
    pub frames_dropped: AtomicU64,
    pub video_bytes: AtomicU64,
    /// Output size, packed (w << 16 | h).
    pub out_size: AtomicU32,
    /// Encoder/capture failure message, if any (the UI shows it).
    pub error: std::sync::Mutex<Option<String>>,
    /// Send stills for link previews (Settings::link_preview).
    pub link_preview: AtomicBool,
    /// When the next still is due. Lives here, not in the video thread, so a
    /// picture-settings restart doesn't reset the schedule.
    pub next_snapshot: Mutex<Option<Instant>>,
}

/// First still this long after going live, then one every SNAPSHOT_EVERY.
pub const SNAPSHOT_FIRST: Duration = Duration::from_secs(30);
pub const SNAPSHOT_EVERY: Duration = Duration::from_secs(5 * 60);

impl Controls {
    pub fn request_keyframe(&self) {
        self.want_keyframe.store(true, Ordering::Release);
    }
    pub fn take_keyframe_request(&self) -> bool {
        self.want_keyframe.swap(false, Ordering::AcqRel)
    }
    pub fn set_error(&self, e: impl Into<String>) {
        *self.error.lock().unwrap() = Some(e.into());
    }
    /// True once per due still (and schedules the next one).
    pub fn snapshot_due(&self) -> bool {
        if !self.link_preview.load(Ordering::Relaxed) {
            return false;
        }
        let mut next = self.next_snapshot.lock().unwrap();
        match *next {
            Some(t) if Instant::now() >= t => {
                *next = Some(Instant::now() + SNAPSHOT_EVERY);
                true
            }
            _ => false,
        }
    }
}

/// Where encoders send their output. Cheap to clone.
#[derive(Clone)]
pub struct MediaSink {
    pub(crate) tx: Sender<crate::share::live::Ev>,
}

impl MediaSink {
    pub fn send(&self, m: Media) -> bool {
        self.tx.send(crate::share::live::Ev::Media(m)).is_ok()
    }
    /// A JPEG still for link previews, or None to take the current one down.
    pub fn snapshot(&self, jpeg: Option<Vec<u8>>) -> bool {
        self.tx.send(crate::share::live::Ev::Snapshot(jpeg)).is_ok()
    }
}
