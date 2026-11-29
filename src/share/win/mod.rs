//! Windows capture and encoding for the stream. These files started as copies
//! of the recorder's (capture, d3d, mf, clock) so the two programs share
//! nothing and either can change or be deleted without touching the other.

pub mod audio;
pub mod capture;
pub mod clock;
pub mod d3d;
pub mod encoder;
pub mod mf;
pub mod snapshot;
pub mod video;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;

use crate::share::media::{Controls, MediaSink};
use crate::share::settings::Settings;

/// The running capture + encoders.
pub struct Stream {
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl Stream {
    pub fn start(s: &Settings, controls: Arc<Controls>, sink: MediaSink) -> Stream {
        let stop = Arc::new(AtomicBool::new(false));
        let mut threads = Vec::new();
        *controls.error.lock().unwrap() = None;
        controls.bitrate_kbps.store(s.bitrate_kbps, Ordering::Relaxed);
        let vp = video::VideoParams { monitor: s.monitor, height: s.height, fps: s.fps, quality: s.quality, keyframe_secs: s.keyframe_secs };
        {
            let (c, k, st) = (controls.clone(), sink.clone(), stop.clone());
            threads.push(std::thread::Builder::new().name("video".into()).spawn(move || video::run(vp, c, k, st)).unwrap());
        }
        if s.audio {
            let (kbps, exclude) = (s.audio_kbps, s.exclude_apps.clone());
            let (c, k, st) = (controls.clone(), sink.clone(), stop.clone());
            threads.push(std::thread::Builder::new().name("audio".into()).spawn(move || audio::run(kbps, exclude, c, k, st)).unwrap());
        }
        Stream { stop, threads }
    }

    /// A stream with nothing running (placeholder while restarting).
    pub fn idle() -> Stream {
        Stream { stop: Arc::new(AtomicBool::new(true)), threads: Vec::new() }
    }

    pub fn stop(self) {
        self.stop.store(true, Ordering::Relaxed);
        for t in self.threads {
            let _ = t.join();
        }
    }
}
