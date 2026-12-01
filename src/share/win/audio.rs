//! System audio to Opus.
//!
//! Normally a WASAPI loopback of the default output device, following it when
//! it changes, like the recorder does. With apps left out (Settings::
//! exclude_apps) it uses process loopback instead (Windows 10 2004+):
//! - one left-out app running: everything except that app's process tree;
//! - several: each other app with an audio session, captured on its own and
//!   mixed (process loopback can only leave out one tree per stream).
//! Left-out apps starting or quitting switch between these on the fly.
//! The per-app parts live in proc_loopback.rs, shared with the recorder.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows::core::Result;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Threading::{AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW};

use crate::proc_loopback::{self, include_pids, plan, Plan, Procs};

use crate::share::media::{Controls, Media, MediaSink};
use crate::share::opus_enc::{Opus, RATE};

const CHANNELS: u16 = 2;
const FRAME_BYTES: usize = 4; // 16-bit stereo

/// Keeps the Opus stream continuous in real time: loopback delivers nothing
/// while the PC is silent, so silence is filled in once we fall this far behind.
const MAX_BEHIND: Duration = Duration::from_millis(60);
/// When mixing several apps: how far behind real time the mix runs, so each
/// app's next packet has arrived by the time it's needed.
const MIX_DELAY: Duration = Duration::from_millis(30);
/// ...and how much one app may queue before its oldest audio is dropped.
const MIX_MAX_QUEUE: Duration = Duration::from_millis(200);
/// How often to look for device changes and left-out apps starting/quitting.
const CHECK_EVERY: Duration = Duration::from_millis(1000);

struct Clocked {
    opus: Opus,
    start: Instant,
    /// Samples handed to Opus so far.
    pos: u64,
}

impl Clocked {
    fn push(&mut self, pcm: &[f32], sink: &MediaSink) {
        let start = self.start;
        self.opus.push(pcm, |data, samples| {
            let captured = start + Duration::from_micros(samples * 1_000_000 / RATE as u64);
            sink.send(Media::Audio { data, captured, samples });
        });
        self.pos += (pcm.len() / CHANNELS as usize) as u64;
    }

    /// Samples real time is at.
    fn real(&self) -> u64 {
        (self.start.elapsed().as_micros() as u64) * RATE as u64 / 1_000_000
    }

    fn fill_silence(&mut self, sink: &MediaSink) {
        let real = self.real();
        let behind = frames(MAX_BEHIND) as u64;
        if real > self.pos + behind {
            let n = (real - self.pos) as usize;
            self.push(&vec![0.0f32; n * CHANNELS as usize], sink);
        }
    }
}

fn frames(d: Duration) -> usize {
    (d.as_micros() as u64 * RATE as u64 / 1_000_000) as usize
}

pub fn run(kbps: u32, exclude: Vec<String>, controls: Arc<Controls>, sink: MediaSink, stop: Arc<AtomicBool>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let mut task_idx = 0u32;
    let mmcss = unsafe { AvSetMmThreadCharacteristicsW(windows::core::w!("Audio"), &mut task_idx).ok() };
    let opus = match Opus::new(kbps) {
        Ok(o) => o,
        Err(e) => {
            controls.set_error(format!("Opus encoder failed: {e}"));
            return;
        }
    };
    let exclude: Vec<String> = exclude.iter().map(|a| a.to_ascii_lowercase()).collect();
    if !exclude.is_empty() {
        crate::log!("System audio: leaving out {}", exclude.join(", "));
    }
    let mut clk = Clocked { opus, start: Instant::now(), pos: 0 };
    while !stop.load(Ordering::Relaxed) {
        match session(&mut clk, &sink, &stop, &exclude, &controls) {
            Ok(true) => continue,
            Ok(false) => {}
            Err(e) => crate::log!("System audio: capture stopped ({e}); retrying in 2 s"),
        }
        for _ in 0..20 {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
            clk.fill_silence(&sink);
        }
    }
    if let Some(h) = mmcss {
        unsafe {
            let _ = AvRevertMmThreadCharacteristics(h);
        }
    }
}

fn endpoint_id(d: &IMMDevice) -> String {
    unsafe {
        match d.GetId() {
            Ok(p) => {
                let s = p.to_string().unwrap_or_default();
                CoTaskMemFree(Some(p.0 as *const _));
                s
            }
            Err(_) => String::new(),
        }
    }
}

// ------------------------------------------------------------ capture

/// One loopback stream: a whole device or a process tree.
struct Source {
    client: IAudioClient,
    cap: IAudioCaptureClient,
    /// Process loopback: owns the stream's event.
    _proc: Option<proc_loopback::ProcStream>,
    /// Mixing only: samples not yet mixed.
    queue: VecDeque<f32>,
}

impl Drop for Source {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

fn format() -> WAVEFORMATEX {
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: CHANNELS,
        nSamplesPerSec: RATE,
        nAvgBytesPerSec: RATE * FRAME_BYTES as u32,
        nBlockAlign: FRAME_BYTES as u16,
        wBitsPerSample: 16,
        cbSize: 0,
    }
}

impl Source {
    fn device(device: &IMMDevice) -> Result<Source> {
        unsafe {
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            let flags = AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            // 100 ms device buffer, polled every 5 ms for low latency.
            client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 1_000_000, 0, &format(), None)?;
            let cap: IAudioCaptureClient = client.GetService()?;
            client.Start()?;
            Ok(Source { client, cap, _proc: None, queue: VecDeque::new() })
        }
    }

    /// Process loopback: just `pid`'s tree (include) or everything but it.
    fn process(pid: u32, include: bool) -> Result<Source> {
        let p = proc_loopback::open(pid, include, &format(), 1_000_000)?;
        Ok(Source { client: p.client.clone(), cap: p.cap.clone(), _proc: Some(p), queue: VecDeque::new() })
    }

    /// Appends everything captured so far.
    fn read(&mut self, out: &mut Vec<f32>) -> Result<()> {
        unsafe {
            loop {
                let n = self.cap.GetNextPacketSize()?;
                if n == 0 {
                    return Ok(());
                }
                let mut data = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut bflags = 0u32;
                self.cap.GetBuffer(&mut data, &mut frames, &mut bflags, None, None)?;
                let samples = frames as usize * CHANNELS as usize;
                if bflags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                    out.resize(out.len() + samples, 0.0);
                } else {
                    let s = std::slice::from_raw_parts(data as *const i16, samples);
                    out.extend(s.iter().map(|&x| x as f32 / 32768.0));
                }
                self.cap.ReleaseBuffer(frames)?;
            }
        }
    }
}

// ------------------------------------------------------------ session

/// Ok(true) = something changed (default device, a left-out app started or
/// quit): start again.
fn session(clk: &mut Clocked, sink: &MediaSink, stop: &AtomicBool, exclude: &[String], controls: &Controls) -> Result<bool> {
    unsafe {
        let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let procs = Procs::snapshot();
        let plan = plan(exclude, &procs);
        let mut device_id = String::new();
        let mut sources: HashMap<u32, Source> = HashMap::new();
        let mut failed: HashSet<u32> = HashSet::new();
        match plan {
            Plan::Device => {
                let device = devices.GetDefaultAudioEndpoint(eRender, eConsole)?;
                device_id = endpoint_id(&device);
                sources.insert(0, Source::device(&device)?);
                crate::log!("System audio: capturing {device_id}");
            }
            Plan::Exclude(pid) => {
                let src = Source::process(pid, false).map_err(|e| {
                    // Say so rather than quietly sending the app after all.
                    controls.set_error(format!("Couldn't leave out app audio ({e}). No system audio is sent."));
                    e
                })?;
                sources.insert(pid, src);
                crate::log!("System audio: everything except {} (pid {pid})", procs.name(pid).unwrap_or("?"));
            }
            Plan::Include => {
                crate::log!("System audio: several left-out apps running, mixing the others");
                sync_includes(&devices, &procs, exclude, &mut sources, &mut failed);
            }
        }
        drop(procs);

        let mut last_check = Instant::now();
        let mut pcm: Vec<f32> = Vec::with_capacity(4096);
        while !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(5));
            if last_check.elapsed() > CHECK_EVERY {
                last_check = Instant::now();
                if plan == Plan::Device {
                    let current = devices.GetDefaultAudioEndpoint(eRender, eConsole).ok().map(|d| endpoint_id(&d));
                    if current.is_some() && current.as_deref() != Some(device_id.as_str()) {
                        crate::log!("System audio: default device changed, switching");
                        return Ok(true);
                    }
                }
                if !exclude.is_empty() {
                    let procs = Procs::snapshot();
                    if self::plan(exclude, &procs) != plan {
                        crate::log!("System audio: left-out apps started or quit, switching");
                        return Ok(true);
                    }
                    if plan == Plan::Include {
                        sync_includes(&devices, &procs, exclude, &mut sources, &mut failed);
                    }
                }
            }

            if plan != Plan::Include {
                for s in sources.values_mut() {
                    pcm.clear();
                    s.read(&mut pcm)?;
                    if !pcm.is_empty() {
                        clk.push(&pcm, sink);
                    }
                }
                clk.fill_silence(sink);
                continue;
            }

            // Several apps: queue each, then mix up to (real time - MIX_DELAY).
            let max = frames(MIX_MAX_QUEUE) * CHANNELS as usize;
            sources.retain(|_, s| {
                pcm.clear();
                if s.read(&mut pcm).is_err() {
                    return false; // app quit; sync_includes picks it up again if not
                }
                s.queue.extend(pcm.iter().copied());
                if s.queue.len() > max {
                    let extra = s.queue.len() - max;
                    s.queue.drain(..extra);
                }
                true
            });
            let target = clk.real().saturating_sub(frames(MIX_DELAY) as u64);
            if target > clk.pos {
                let n = (target - clk.pos) as usize * CHANNELS as usize;
                pcm.clear();
                pcm.resize(n, 0.0);
                for s in sources.values_mut() {
                    let take = n.min(s.queue.len());
                    for (o, x) in pcm.iter_mut().zip(s.queue.drain(..take)) {
                        *o += x;
                    }
                }
                for o in pcm.iter_mut() {
                    *o = o.clamp(-1.0, 1.0);
                }
                clk.push(&pcm, sink);
            }
        }
        Ok(false)
    }
}

/// Mixing mode: open apps that started playing, drop ones that are gone.
fn sync_includes(devices: &IMMDeviceEnumerator, procs: &Procs, exclude: &[String], sources: &mut HashMap<u32, Source>, failed: &mut HashSet<u32>) {
    let want = include_pids(devices, procs, exclude);
    sources.retain(|pid, _| want.contains(pid));
    for pid in want {
        if sources.contains_key(&pid) || failed.contains(&pid) {
            continue;
        }
        let name = procs.name(pid).unwrap_or("?");
        match Source::process(pid, true) {
            Ok(s) => {
                crate::log!("System audio: adding {name} (pid {pid})");
                sources.insert(pid, s);
            }
            Err(e) => {
                crate::log!("System audio: couldn't capture {name} (pid {pid}): {e}");
                failed.insert(pid);
            }
        }
    }
}

/// Exe names of apps that have played audio, for the Share page's picker.
pub fn audio_apps() -> Vec<String> {
    proc_loopback::audio_apps()
}
