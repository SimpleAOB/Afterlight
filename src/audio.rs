//! Audio capture: one thread per source (system loopback, mic, voice
//! chat). WASAPI shared mode, with Windows converting to 48 kHz stereo 16-bit
//! for us. The PCM goes into the replay buffer as is; a clip's AAC tracks are
//! made when it is saved (clip_writer.rs, tracks.rs).
//!
//! Timing: every packet is placed on the shared QPC clock. Gaps (loopback
//! sends nothing while the PC is silent, or the device was unplugged) are
//! filled with silence, so audio stays locked to video over long sessions.
//!
//! System audio can leave apps out (UserSettings::exclude_apps): then it uses
//! process loopback (proc_loopback.rs), switching plans on the fly as left-out
//! apps start or quit. With nothing left out it's a plain device loopback.
//! Voice chat apps (tracks::VOICE_APPS) are always left out of the system
//! source and captured on their own (process loopback, include mode) as the
//! voice chat source.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use windows::core::Result;
use windows::Win32::Media::Audio::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Threading::{AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW};

use crate::clock::{now_hns, HNS_PER_SEC};
use crate::config::{AAC_BYTES_PER_SEC, AUDIO_CHANNELS, AUDIO_RATE};
use crate::mf::{self, Output};
use crate::proc_loopback::{self, Plan, Procs};
use crate::replay::{AudioFormat, ReplayBuffer, Src};

const FRAME_BYTES: usize = AUDIO_CHANNELS as usize * 2;
const AAC_FRAME: usize = 1024; // samples per channel per AAC frame

pub struct AacEncoder {
    mft: IMFTransform,
}

impl AacEncoder {
    pub fn new() -> Result<(Self, AudioFormat)> {
        unsafe {
            let mft: IMFTransform = CoCreateInstance(&AACMFTEncoder, None, CLSCTX_INPROC_SERVER)?;
            let out = mf::new_type(&MFMediaType_Audio, &MFAudioFormat_AAC)?;
            out.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            out.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, AUDIO_RATE)?;
            out.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, AUDIO_CHANNELS as u32)?;
            out.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, AAC_BYTES_PER_SEC)?;
            out.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
            mft.SetOutputType(0, &out, 0)?;

            let inp = mf::new_type(&MFMediaType_Audio, &MFAudioFormat_PCM)?;
            inp.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            inp.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, AUDIO_RATE)?;
            inp.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, AUDIO_CHANNELS as u32)?;
            inp.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, FRAME_BYTES as u32)?;
            inp.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, AUDIO_RATE * FRAME_BYTES as u32)?;
            mft.SetInputType(0, &inp, 0)?;

            let cur = mft.GetOutputCurrentType(0)?;
            let user_data = blob(&cur, &MF_MT_USER_DATA).unwrap_or_default();
            let fmt = AudioFormat {
                sample_rate: AUDIO_RATE,
                channels: AUDIO_CHANNELS as u32,
                avg_bytes_per_sec: AAC_BYTES_PER_SEC,
                user_data,
            };
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok((Self { mft }, fmt))
        }
    }

    pub fn encode(&mut self, pcm: &[u8], pts: i64, out: &mut Vec<(Arc<[u8]>, i64, i64)>) -> Result<()> {
        unsafe {
            let frames = (pcm.len() / FRAME_BYTES) as i64;
            let s = mf::sample_from_bytes(pcm, pts, frames * HNS_PER_SEC / AUDIO_RATE as i64)?;
            self.mft.ProcessInput(0, &s, 0)?;
            loop {
                match mf::process_output(&self.mft)? {
                    Output::Sample(o) => {
                        let data = mf::sample_bytes(&o)?;
                        if data.is_empty() {
                            continue;
                        }
                        let t = o.GetSampleTime().unwrap_or(pts);
                        let d = o.GetSampleDuration().unwrap_or(AAC_FRAME as i64 * HNS_PER_SEC / AUDIO_RATE as i64);
                        out.push((data, t, d));
                    }
                    Output::NeedMoreInput => break,
                    Output::StreamChange => break,
                }
            }
            Ok(())
        }
    }
}

impl AacEncoder {
    /// Flush the encoder's last frames (used when encoding a whole clip at once).
    pub fn drain(&mut self, out: &mut Vec<(Arc<[u8]>, i64, i64)>) -> Result<()> {
        unsafe {
            self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)?;
            for _ in 0..64 {
                match mf::process_output(&self.mft)? {
                    Output::Sample(o) => {
                        let data = mf::sample_bytes(&o)?;
                        if data.is_empty() {
                            continue;
                        }
                        let t = o.GetSampleTime().unwrap_or(0);
                        let d = o.GetSampleDuration().unwrap_or(AAC_FRAME as i64 * HNS_PER_SEC / AUDIO_RATE as i64);
                        out.push((data, t, d));
                    }
                    _ => break,
                }
            }
            Ok(())
        }
    }
}

fn blob(t: &IMFMediaType, key: &windows::core::GUID) -> Option<Vec<u8>> {
    unsafe {
        let size = t.GetBlobSize(key).ok()?;
        let mut v = vec![0u8; size as usize];
        t.GetBlob(key, &mut v, None).ok()?;
        Some(v)
    }
}

/// Keeps the PCM stream continuous on the shared clock and cuts it into
/// AAC-sized chunks.
struct Timeline {
    origin_frame: i64,
    origin: i64,      // clock time of sample 0
    written: i64,     // frames handed to the encoder (incl. silence)
    pending: Vec<u8>, // PCM not yet a full AAC frame
}

impl Timeline {
    fn starting_now() -> Self {
        let origin_frame = now_hns() * AUDIO_RATE as i64 / HNS_PER_SEC;
        Timeline { origin_frame, origin: origin_frame * HNS_PER_SEC / AUDIO_RATE as i64, written: 0, pending: Vec::new() }
    }
    fn next_pts(&self) -> i64 {
        self.origin + (self.written + (self.pending.len() / FRAME_BYTES) as i64) * HNS_PER_SEC / AUDIO_RATE as i64
    }
    fn frames_for(hns: i64) -> i64 {
        hns * AUDIO_RATE as i64 / HNS_PER_SEC
    }
    fn push_silence(&mut self, frames: i64) {
        let n = (frames.max(0) as usize) * FRAME_BYTES;
        self.pending.resize(self.pending.len() + n, 0);
    }
    /// Add PCM that started at clock time `t`, filling a gap or trimming an overlap.
    fn push_at(&mut self, t: i64, pcm: &[u8]) {
        let tol = HNS_PER_SEC / 100; // 10 ms
        let expected = self.next_pts();
        if t > expected + tol {
            self.push_silence(Self::frames_for(t - expected));
            self.pending.extend_from_slice(pcm);
        } else if t < expected - tol {
            let skip = (Self::frames_for(expected - t) as usize * FRAME_BYTES).min(pcm.len());
            self.pending.extend_from_slice(&pcm[skip..]);
        } else {
            self.pending.extend_from_slice(pcm);
        }
    }
    /// Hand the PCM so far to the replay buffer.
    fn drain(&mut self, src: Src, buf: &ReplayBuffer) {
        let full = self.pending.len() / FRAME_BYTES * FRAME_BYTES;
        if full == 0 {
            return;
        }
        let samples: Vec<i16> = self.pending[..full].chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
        buf.push_pcm(src, self.origin_frame + self.written, &samples);
        self.written += (full / FRAME_BYTES) as i64;
        self.pending.drain(..full);
    }
}

pub fn run(src: Src, buf: Arc<ReplayBuffer>, stop: Arc<AtomicBool>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let mut task_idx = 0u32;
    let mmcss = unsafe { AvSetMmThreadCharacteristicsW(windows::core::w!("Audio"), &mut task_idx).ok() };
    let mut tl = Timeline::starting_now();
    if src == Src::Voice {
        voice_loop(&buf, &stop, &mut tl);
    } else {
        device_loop(src, &buf, &stop, &mut tl);
    }
    if let Some(h) = mmcss {
        unsafe { let _ = AvRevertMmThreadCharacteristics(h); }
    }
}

fn device_loop(src: Src, buf: &ReplayBuffer, stop: &AtomicBool, tl: &mut Timeline) {
    let mut said: Option<Vec<String>> = None;
    while !stop.load(Ordering::Relaxed) {
        // Apps left out of system audio; read again on every (re)start, so a
        // settings change only needs the session to end.
        let exclude = if src == Src::System { system_exclude() } else { Vec::new() };
        if src == Src::System && said.as_ref() != Some(&exclude) {
            let user = user_exclude();
            if !user.is_empty() {
                crate::log!("{src:?}: leaving out {}", user.join(", "));
            } else if said.is_some() {
                crate::log!("{src:?}: no apps left out");
            }
            said = Some(exclude.clone());
        }
        match capture_session(src, buf, stop, tl, &exclude) {
            // Default device changed: switch to the new one right away.
            Ok(true) => continue,
            Ok(false) => {}
            Err(e) => crate::log!("{src:?}: capture stopped ({e}); retrying in 2 s"),
        }
        // Device missing or changed: keep the source alive with silence and retry.
        for _ in 0..20 {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
            pad_and_flush(src, buf, tl);
        }
    }
}

fn endpoint_id(d: &IMMDevice) -> String {
    unsafe {
        match d.GetId() {
            Ok(p) => { let s = p.to_string().unwrap_or_default(); CoTaskMemFree(Some(p.0 as *const _)); s }
            Err(_) => String::new(),
        }
    }
}

fn friendly_name(d: &IMMDevice) -> String {
    use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
    unsafe {
        let Ok(store) = d.OpenPropertyStore(STGM_READ) else { return String::from("?") };
        match store.GetValue(&PKEY_Device_FriendlyName) { Ok(v) => v.to_string(), Err(_) => String::from("?") }
    }
}

fn capture_session(src: Src, buf: &ReplayBuffer, stop: &AtomicBool, tl: &mut Timeline, exclude: &[String]) -> Result<bool> {
    unsafe {
        let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        if !exclude.is_empty() {
            let procs = Procs::snapshot();
            let plan = proc_loopback::plan(exclude, &procs);
            if plan != Plan::Device {
                return app_session(&devices, procs, plan, exclude, buf, stop, tl);
            }
        }
        let (flow, loopback) = match src {
            Src::System => (eRender, true),
            _ => (eCapture, false),
        };
        let device = devices.GetDefaultAudioEndpoint(flow, eConsole)?;
        let device_id = endpoint_id(&device);
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;

        let wf = wave_format();
        let mut flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        if loopback {
            flags |= AUDCLNT_STREAMFLAGS_LOOPBACK;
        }
        // 200 ms device buffer; we poll every 10 ms.
        client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 2_000_000, 0, &wf, None)?;
        let cap: IAudioCaptureClient = client.GetService()?;
        client.Start()?;
        crate::log!("{src:?}: capture started on {}", friendly_name(&device));

        let mut last_check = now_hns();
        let result = (|| -> Result<bool> {
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(10));
                if now_hns() - last_check > HNS_PER_SEC / 2 {
                    last_check = now_hns();
                    let current = devices.GetDefaultAudioEndpoint(flow, eConsole).ok().map(|d| endpoint_id(&d));
                    if current.is_some() && current != Some(device_id.clone()) {
                        crate::log!("{src:?}: default device changed, switching");
                        return Ok(true);
                    }
                    if src == Src::System {
                        if system_exclude() != exclude {
                            return Ok(true);
                        }
                        if !exclude.is_empty() && proc_loopback::plan(exclude, &Procs::snapshot()) != Plan::Device {
                            crate::log!("{src:?}: a left-out or voice chat app started, switching");
                            return Ok(true);
                        }
                    }
                }
                read_packets(&cap, |t, pcm| {
                    let t = t.unwrap_or_else(|| tl.next_pts());
                    tl.push_at(t, pcm)
                })?;
                pad_and_flush(src, buf, tl);
            }
            Ok(false)
        })();
        let _ = client.Stop();
        result
    }
}

/// Apps the user left out of clips, lowercase.
fn user_exclude() -> Vec<String> {
    crate::user_settings::current().exclude_apps.iter().map(|a| a.to_ascii_lowercase()).collect()
}

/// Everything the system source leaves out: the user's list plus voice chat apps.
fn system_exclude() -> Vec<String> {
    let mut v = user_exclude();
    for a in crate::tracks::VOICE_APPS {
        if !v.iter().any(|x| x == a) {
            v.push(a.to_string());
        }
    }
    v
}

/// Hands every captured packet to `f`, with its QPC time when WASAPI gave one.
fn read_packets(cap: &IAudioCaptureClient, mut f: impl FnMut(Option<i64>, &[u8])) -> Result<()> {
    unsafe {
        loop {
            let n = cap.GetNextPacketSize()?;
            if n == 0 {
                return Ok(());
            }
            let mut data = std::ptr::null_mut();
            let mut frames = 0u32;
            let mut bflags = 0u32;
            let mut qpc = 0u64;
            cap.GetBuffer(&mut data, &mut frames, &mut bflags, None, Some(&mut qpc))?;
            let bytes = frames as usize * FRAME_BYTES;
            let silent = bflags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0;
            let t = (qpc != 0).then_some(qpc as i64);
            if silent || data.is_null() {
                f(t, &vec![0u8; bytes]);
            } else {
                f(t, std::slice::from_raw_parts(data, bytes));
            }
            cap.ReleaseBuffer(frames)?;
        }
    }
}

/// Loopback delivers nothing while the PC is silent: pad with silence,
/// staying 100 ms behind real time so late packets still fit. Then hand the
/// PCM to the buffer.
fn pad_and_flush(src: Src, buf: &ReplayBuffer, tl: &mut Timeline) {
    let behind = now_hns() - HNS_PER_SEC / 10 - tl.next_pts();
    if behind > 0 {
        tl.push_silence(Timeline::frames_for(behind));
    }
    tl.drain(src, buf);
}

fn wave_format() -> WAVEFORMATEX {
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: AUDIO_CHANNELS,
        nSamplesPerSec: AUDIO_RATE,
        nAvgBytesPerSec: AUDIO_RATE * FRAME_BYTES as u32,
        nBlockAlign: FRAME_BYTES as u16,
        wBitsPerSample: 16,
        cbSize: 0,
    }
}

/// How often to look for left-out apps starting/quitting and settings changes.
const APP_CHECK_HNS: i64 = HNS_PER_SEC;
/// Several apps mixed: how far behind real time the mix runs, so each app's
/// next packet has arrived by the time it's needed...
const MIX_DELAY_HNS: i64 = HNS_PER_SEC * 3 / 100;
/// ...and how much one app may queue (frames) before its oldest audio is dropped.
const MIX_MAX_FRAMES: usize = AUDIO_RATE as usize / 5;

/// One app captured on its own (mixing mode).
struct AppSource {
    stream: proc_loopback::ProcStream,
    queue: VecDeque<i16>,
}

/// Several apps captured one by one and mixed onto a timeline.
#[derive(Default)]
struct AppMix {
    sources: HashMap<u32, AppSource>,
    failed: HashSet<u32>,
    pcm: Vec<u8>,
}

impl AppMix {
    /// Open apps in `want` that aren't open yet, drop ones that are gone.
    fn sync(&mut self, want: &[u32], procs: &Procs, src: Src) {
        self.sources.retain(|pid, _| want.contains(pid));
        self.failed.retain(|pid| want.contains(pid));
        for &pid in want {
            if self.sources.contains_key(&pid) || self.failed.contains(&pid) {
                continue;
            }
            let name = procs.name(pid).unwrap_or("?");
            match proc_loopback::open(pid, true, &wave_format(), 2_000_000) {
                Ok(stream) => {
                    crate::log!("{src:?}: adding {name} (pid {pid})");
                    self.sources.insert(pid, AppSource { stream, queue: VecDeque::new() });
                }
                Err(e) => {
                    crate::log!("{src:?}: couldn't capture {name} (pid {pid}): {e}");
                    self.failed.insert(pid);
                }
            }
        }
    }

    /// Queue each app, then mix up to (real time - MIX_DELAY) onto the timeline.
    fn mix_into(&mut self, tl: &mut Timeline) {
        let max = MIX_MAX_FRAMES * AUDIO_CHANNELS as usize;
        self.sources.retain(|_, s| {
            let q = &mut s.queue;
            let ok = read_packets(&s.stream.cap, |_, data| q.extend(data.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])))).is_ok();
            if q.len() > max {
                let extra = q.len() - max;
                q.drain(..extra);
            }
            ok // false: the app quit; sync opens it again if it's back
        });
        let start = tl.next_pts();
        let n = Timeline::frames_for(now_hns() - MIX_DELAY_HNS - start);
        if n <= 0 {
            return;
        }
        let samples = n as usize * AUDIO_CHANNELS as usize;
        let mut acc = vec![0i32; samples];
        for s in self.sources.values_mut() {
            let take = samples.min(s.queue.len());
            for (o, x) in acc.iter_mut().zip(s.queue.drain(..take)) {
                *o += x as i32;
            }
        }
        self.pcm.clear();
        self.pcm.extend(acc.iter().flat_map(|&x| (x.clamp(i16::MIN as i32, i16::MAX as i32) as i16).to_le_bytes()));
        tl.push_at(start, &self.pcm);
    }
}

/// System audio with apps left out (process loopback). Ok(true) = the plan
/// or the settings changed: start again.
fn app_session(devices: &IMMDeviceEnumerator, procs: Procs, plan: Plan, exclude: &[String], buf: &ReplayBuffer, stop: &AtomicBool, tl: &mut Timeline) -> Result<bool> {
    let src = Src::System;
    let mut single: Option<proc_loopback::ProcStream> = None;
    let mut apps = AppMix::default();
    match plan {
        Plan::Exclude(pid) => {
            let name = procs.name(pid).unwrap_or("?").to_string();
            // Never fall back to a plain loopback: that would record the app.
            let s = proc_loopback::open(pid, false, &wave_format(), 2_000_000).inspect_err(|e| {
                crate::log!("{src:?}: couldn't leave out {name} ({e}); no system audio");
            })?;
            crate::log!("{src:?}: everything except {name} (pid {pid})");
            single = Some(s);
        }
        Plan::Include => {
            crate::log!("{src:?}: several left-out apps running, mixing the others");
            apps.sync(&proc_loopback::include_pids(devices, &procs, exclude), &procs, src);
        }
        Plan::Device => return Ok(true),
    }
    drop(procs);

    let mut last_check = now_hns();
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(10));
        if now_hns() - last_check > APP_CHECK_HNS {
            last_check = now_hns();
            if system_exclude() != exclude {
                return Ok(true);
            }
            let procs = Procs::snapshot();
            if proc_loopback::plan(exclude, &procs) != plan {
                crate::log!("{src:?}: left-out or voice chat apps started or quit, switching");
                return Ok(true);
            }
            if plan == Plan::Include {
                apps.sync(&proc_loopback::include_pids(devices, &procs, exclude), &procs, src);
            }
        }

        if let Some(s) = &single {
            read_packets(&s.cap, |t, data| {
                // Don't trust a time far from now from the virtual device.
                let t = t.filter(|&t| (t - now_hns()).abs() < HNS_PER_SEC).unwrap_or_else(|| tl.next_pts());
                tl.push_at(t, data)
            })?;
        } else {
            apps.mix_into(tl);
        }
        pad_and_flush(src, buf, tl);
    }
    Ok(false)
}

/// The voice chat source: every running voice chat app (tracks::VOICE_APPS)
/// that the user didn't leave out, each captured with its child processes.
/// Silence while none is running.
fn voice_loop(buf: &ReplayBuffer, stop: &AtomicBool, tl: &mut Timeline) {
    let src = Src::Voice;
    let apps_list: Vec<String> = crate::tracks::VOICE_APPS.iter().map(|a| a.to_string()).collect();
    let mut apps = AppMix::default();
    let mut last_check = 0i64;
    let mut had: Vec<u32> = Vec::new();
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(10));
        if now_hns() - last_check > APP_CHECK_HNS {
            last_check = now_hns();
            let procs = Procs::snapshot();
            let user = user_exclude();
            let want: Vec<u32> = procs.roots(&apps_list).into_iter().filter(|&p| !procs.left_out(p, &user)).collect();
            if want.is_empty() && !had.is_empty() {
                crate::log!("{src:?}: no voice chat app running");
            }
            apps.sync(&want, &procs, src);
            had = want;
        }
        apps.mix_into(tl);
        pad_and_flush(src, buf, tl);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeline_fills_gaps_and_trims_overlap() {
        let mut tl = Timeline { origin_frame: 0, origin: 0, written: 0, pending: Vec::new() };
        // 10 ms of audio at t=0
        let ten_ms = vec![1u8; 480 * FRAME_BYTES];
        tl.push_at(0, &ten_ms);
        assert_eq!(tl.next_pts(), 100_000);
        // next packet arrives at 50 ms: 40 ms of silence inserted
        tl.push_at(500_000, &ten_ms);
        assert_eq!(tl.next_pts(), 600_000);
        // overlapping 30 ms packet stamped 40 ms (20 ms before the 60 ms we expect): first 20 ms trimmed
        let thirty_ms = vec![2u8; 1440 * FRAME_BYTES];
        tl.push_at(400_000, &thirty_ms);
        assert_eq!(tl.next_pts(), 700_000);
    }
}
