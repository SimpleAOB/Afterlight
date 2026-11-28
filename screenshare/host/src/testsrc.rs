//! Headless test mode for non-Windows machines: streams a pre-encoded H.264
//! file plus a test tone through the same network code the real app uses.
//!
//!   AfterlightShare --server http://127.0.0.1:8080 --token T --room test --key pass --h264 clip.h264 [--fps 30]
//!
//! The file must be Annex B with access unit delimiters
//! (ffmpeg ... -c:v libx264 -x264-params aud=1 -bsf:v h264_mp4toannexb out.h264).

use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::live::Live;
use crate::media::{Controls, Media};
use crate::opus_enc::{Opus, FRAME};
use crate::settings::Settings;

fn arg(name: &str) -> Option<String> {
    let mut it = std::env::args();
    while let Some(a) = it.next() {
        if a == name {
            return it.next();
        }
    }
    None
}

/// Split Annex B into access units at AUD NALs (type 9).
fn access_units(data: &[u8]) -> Vec<(Arc<[u8]>, bool)> {
    let mut starts = vec![];
    let mut i = 0;
    while i + 3 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 && (data[i + 2] == 1 || (data[i + 2] == 0 && data[i + 3] == 1)) {
            let sc = if data[i + 2] == 1 { 3 } else { 4 };
            let nal = data.get(i + sc).copied().unwrap_or(0) & 0x1f;
            starts.push((i, nal));
            i += sc;
        } else {
            i += 1;
        }
    }
    let mut out = vec![];
    let aud: Vec<usize> = starts.iter().filter(|(_, n)| *n == 9).map(|(p, _)| *p).collect();
    for (k, &s) in aud.iter().enumerate() {
        let e = aud.get(k + 1).copied().unwrap_or(data.len());
        let key = starts.iter().any(|(p, n)| *p >= s && *p < e && *n == 5);
        out.push((Arc::from(&data[s..e]), key));
    }
    out
}

pub fn run() {
    let mut s = Settings::default();
    s.server = arg("--server").unwrap_or_else(|| "http://127.0.0.1:8080".into());
    s.host_token = arg("--token").unwrap_or_default();
    s.room = arg("--room").unwrap_or_else(|| "test".into());
    s.password = arg("--key").unwrap_or_else(|| "testpass".into());
    if let Some(p) = arg("--udp-port") {
        s.udp_port = p.parse().unwrap_or(0);
    }
    let fps: u64 = arg("--fps").and_then(|f| f.parse().ok()).unwrap_or(30);
    let file = arg("--h264").expect("--h264 file");
    let units = access_units(&std::fs::read(&file).expect("read h264"));
    assert!(!units.is_empty(), "no access units found (encode with aud=1)");
    eprintln!("{} access units, link: {}", units.len(), s.share_link());

    let controls = Arc::new(Controls::default());
    let live = Arc::new(Live::start(&s, controls.clone()).expect("start"));
    let sink = live.sink();

    // Type "kick <id>" on stdin to remove a viewer.
    let l2 = live.clone();
    std::thread::spawn(move || {
        for line in std::io::stdin().lines().map_while(Result::ok) {
            if let Some(id) = line.trim().strip_prefix("kick ") {
                l2.kick(id);
            }
        }
    });

    // Test tone: 440 Hz, quiet.
    let audio_sink = sink.clone();
    std::thread::spawn(move || {
        let mut opus = Opus::new(128).unwrap();
        let t0 = Instant::now();
        let mut n: u64 = 0;
        loop {
            let mut pcm = Vec::with_capacity(FRAME * 2);
            for k in 0..FRAME as u64 {
                let v = ((n + k) as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.1;
                pcm.push(v);
                pcm.push(v);
            }
            let captured = t0 + Duration::from_micros(n * 1_000_000 / 48_000);
            opus.push(&pcm, |data, samples| {
                audio_sink.send(Media::Audio { data, captured, samples });
            });
            n += FRAME as u64;
            let due = t0 + Duration::from_micros(n * 1_000_000 / 48_000);
            std::thread::sleep(due.saturating_duration_since(Instant::now()));
        }
    });

    let t0 = Instant::now();
    let mut k = 0u64;
    let mut last_print = Instant::now();
    loop {
        let (data, key) = units[(k as usize) % units.len()].clone();
        controls.take_keyframe_request(); // the file has frequent keyframes
        sink.send(Media::Video { data, captured: Instant::now(), keyframe: key });
        k += 1;
        let due = t0 + Duration::from_micros(k * 1_000_000 / fps);
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
        if last_print.elapsed() > Duration::from_secs(2) {
            last_print = Instant::now();
            eprintln!("STATUS {}", serde_json::to_string(&live.status()).unwrap());
        }
    }
}
