//! System audio to Opus.
//!
//! Normally a WASAPI loopback of the default output device, following it when
//! it changes, like the recorder does. With apps left out (Settings::
//! exclude_apps) it uses process loopback instead (Windows 10 2004+):
//! - one left-out app running: everything except that app's process tree;
//! - several: each other app with an audio session, captured on its own and
//!   mixed (process loopback can only leave out one tree per stream).
//! Left-out apps starting or quitting switch between these on the fly.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::core::{implement, Interface, Result, HRESULT};
use windows::Win32::Foundation::{CloseHandle, E_FAIL, HANDLE};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS};
use windows::Win32::System::Threading::{AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW, GetCurrentProcessId};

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

// ------------------------------------------------------------ what to capture

#[derive(PartialEq, Debug, Clone, Copy)]
enum Plan {
    /// Plain loopback of the default device (nothing to leave out is running).
    Device,
    /// Everything except this process tree.
    Exclude(u32),
    /// Each other app on its own, mixed.
    Include,
}

fn plan(exclude: &[String], procs: &Procs) -> Plan {
    if exclude.is_empty() {
        return Plan::Device;
    }
    let roots = procs.roots(exclude);
    match roots.len() {
        0 => Plan::Device,
        1 => Plan::Exclude(roots[0]),
        _ => Plan::Include,
    }
}

/// Running processes: parent and exe name (lowercase) by PID.
struct Procs(HashMap<u32, (u32, String)>);

impl Procs {
    fn snapshot() -> Procs {
        let mut map = HashMap::new();
        unsafe {
            let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
                return Procs(map);
            };
            let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
            let mut ok = Process32FirstW(snap, &mut e).is_ok();
            while ok {
                let len = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
                let name = String::from_utf16_lossy(&e.szExeFile[..len]);
                map.insert(e.th32ProcessID, (e.th32ParentProcessID, name));
                ok = Process32NextW(snap, &mut e).is_ok();
            }
            let _ = CloseHandle(snap);
        }
        Procs(map)
    }

    fn name(&self, pid: u32) -> Option<&str> {
        self.0.get(&pid).map(|(_, n)| n.as_str())
    }

    fn matches(&self, pid: u32, exclude: &[String]) -> bool {
        self.name(pid).is_some_and(|n| exclude.iter().any(|x| x.eq_ignore_ascii_case(n)))
    }

    /// The process's parent, grandparent, ... (not itself).
    fn ancestors(&self, pid: u32) -> impl Iterator<Item = u32> + '_ {
        let mut cur = pid;
        let mut seen = 0;
        std::iter::from_fn(move || {
            seen += 1;
            let parent = self.0.get(&cur)?.0;
            if parent == 0 || parent == cur || seen > 32 {
                return None;
            }
            cur = parent;
            Some(parent)
        })
    }

    /// Left-out processes that aren't children of other left-out processes.
    fn roots(&self, exclude: &[String]) -> Vec<u32> {
        let mut r: Vec<u32> = self
            .0
            .keys()
            .copied()
            .filter(|&p| self.matches(p, exclude) && !self.ancestors(p).any(|a| self.matches(a, exclude)))
            .collect();
        r.sort_unstable();
        r
    }

    fn left_out(&self, pid: u32, exclude: &[String]) -> bool {
        self.matches(pid, exclude) || self.ancestors(pid).any(|a| self.matches(a, exclude))
    }
}

/// PIDs with an audio session on any active output device.
fn session_pids(devices: &IMMDeviceEnumerator) -> Vec<u32> {
    let mut pids = Vec::new();
    unsafe {
        let Ok(list) = devices.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) else {
            return pids;
        };
        for i in 0..list.GetCount().unwrap_or(0) {
            let Ok(dev) = list.Item(i) else { continue };
            let Ok(mgr) = dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else { continue };
            let Ok(sessions) = mgr.GetSessionEnumerator() else { continue };
            for j in 0..sessions.GetCount().unwrap_or(0) {
                let Ok(ctl) = sessions.GetSession(j) else { continue };
                if ctl.GetState().ok() == Some(AudioSessionStateExpired) {
                    continue;
                }
                let Ok(ctl2) = ctl.cast::<IAudioSessionControl2>() else { continue };
                if let Ok(pid) = ctl2.GetProcessId() {
                    if pid != 0 && !pids.contains(&pid) {
                        pids.push(pid);
                    }
                }
            }
        }
    }
    pids
}

/// Apps to capture one by one when several are left out: those with audio,
/// minus left-out trees, minus ones already inside another's tree.
fn include_pids(devices: &IMMDeviceEnumerator, procs: &Procs, exclude: &[String]) -> Vec<u32> {
    let pids: Vec<u32> = session_pids(devices).into_iter().filter(|&p| procs.0.contains_key(&p) && !procs.left_out(p, exclude)).collect();
    let set: HashSet<u32> = pids.iter().copied().collect();
    let mut r: Vec<u32> = pids.into_iter().filter(|&p| !procs.ancestors(p).any(|a| set.contains(&a))).collect();
    r.sort_unstable();
    r
}

/// Exe names of apps that have played audio, for the Share page's picker.
/// Cached for a few seconds: the page asks every second.
pub fn audio_apps() -> Vec<String> {
    static CACHE: Mutex<Option<(Instant, Vec<String>)>> = Mutex::new(None);
    let mut c = CACHE.lock().unwrap();
    if let Some((t, v)) = c.as_ref() {
        if t.elapsed() < Duration::from_secs(3) {
            return v.clone();
        }
    }
    let list = unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        match CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) {
            Ok(devices) => {
                let procs = Procs::snapshot();
                let me = GetCurrentProcessId();
                let mut names: Vec<String> = session_pids(&devices)
                    .into_iter()
                    .filter(|&p| p != me && !procs.ancestors(p).any(|a| a == me))
                    .filter_map(|p| procs.name(p).map(str::to_string))
                    .collect();
                names.sort_by_key(|n| n.to_ascii_lowercase());
                names.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
                names
            }
            Err(_) => Vec::new(),
        }
    };
    *c = Some((Instant::now(), list.clone()));
    list
}

// ------------------------------------------------------------ capture

#[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
struct Activated(SyncSender<()>);

impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
    fn ActivateCompleted(&self, _op: windows::core::Ref<'_, IActivateAudioInterfaceAsyncOperation>) -> Result<()> {
        let _ = self.0.try_send(());
        Ok(())
    }
}

impl IAgileObject_Impl for Activated_Impl {}

/// PROPVARIANT holding a VT_BLOB (same layout as the Windows struct).
#[repr(C)]
struct BlobVariant {
    vt: u16,
    reserved: [u16; 3],
    size: u32,
    data: *mut u8,
}

/// One loopback stream: a whole device or a process tree.
struct Source {
    client: IAudioClient,
    cap: IAudioCaptureClient,
    event: Option<HANDLE>,
    /// Mixing only: samples not yet mixed.
    queue: VecDeque<f32>,
}

impl Drop for Source {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
            if let Some(e) = self.event {
                let _ = CloseHandle(e);
            }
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
            Ok(Source { client, cap, event: None, queue: VecDeque::new() })
        }
    }

    /// Process loopback: just `pid`'s tree (include) or everything but it.
    fn process(pid: u32, include: bool) -> Result<Source> {
        let mode = if include { PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE } else { PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE };
        // The virtual device takes PCM as is; if it ever refuses, let WASAPI convert.
        let plain = AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
        match Self::process_with(pid, mode, plain) {
            Ok(s) => Ok(s),
            Err(_) => Self::process_with(pid, mode, plain | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY),
        }
    }

    fn process_with(pid: u32, mode: PROCESS_LOOPBACK_MODE, flags: u32) -> Result<Source> {
        unsafe {
            let params = AUDIOCLIENT_ACTIVATION_PARAMS {
                ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
                Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                    ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS { TargetProcessId: pid, ProcessLoopbackMode: mode },
                },
            };
            let var = BlobVariant {
                vt: 65, // VT_BLOB
                reserved: [0; 3],
                size: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                data: &params as *const _ as *mut u8,
            };
            let (tx, rx) = sync_channel(1);
            let handler: IActivateAudioInterfaceCompletionHandler = Activated(tx).into();
            let op = ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, &IAudioClient::IID, Some((&var as *const BlobVariant).cast()), &handler)?;
            // `params` and `var` must outlive the activation: wait here.
            if rx.recv_timeout(Duration::from_secs(5)).is_err() {
                return Err(E_FAIL.into());
            }
            let mut hr = HRESULT(0);
            let mut unk = None;
            op.GetActivateResult(&mut hr, &mut unk)?;
            hr.ok()?;
            let client: IAudioClient = unk.ok_or_else(|| windows::core::Error::from(E_FAIL))?.cast()?;
            client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 1_000_000, 0, &format(), None)?;
            // Event mode is what process loopback is built for; we still poll
            // every 5 ms, so the event is set but never waited on.
            let event = CreateEventW(None, false, false, None)?;
            if let Err(e) = client.SetEventHandle(event) {
                let _ = CloseHandle(event);
                return Err(e);
            }
            let cap: IAudioCaptureClient = match client.GetService() {
                Ok(c) => c,
                Err(e) => {
                    let _ = CloseHandle(event);
                    return Err(e);
                }
            };
            let src = Source { client, cap, event: Some(event), queue: VecDeque::new() };
            src.client.Start()?;
            Ok(src)
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn procs(list: &[(u32, u32, &str)]) -> Procs {
        Procs(list.iter().map(|&(p, pp, n)| (p, (pp, n.to_string()))).collect())
    }

    #[test]
    fn plans() {
        let ex = vec!["discord.exe".to_string(), "spotify.exe".to_string()];
        // Discord: one main process with children of the same name.
        let p = procs(&[(4, 0, "System"), (10, 4, "explorer.exe"), (20, 10, "Discord.exe"), (21, 20, "Discord.exe"), (22, 20, "Discord.exe"), (30, 10, "game.exe")]);
        assert_eq!(plan(&ex, &p), Plan::Exclude(20));
        assert!(p.left_out(22, &ex));
        assert!(!p.left_out(30, &ex));
        assert_eq!(plan(&[], &p), Plan::Device);
        let p2 = procs(&[(10, 4, "explorer.exe"), (30, 10, "game.exe")]);
        assert_eq!(plan(&ex, &p2), Plan::Device);
        let p3 = procs(&[(10, 4, "explorer.exe"), (20, 10, "Discord.exe"), (40, 10, "Spotify.exe")]);
        assert_eq!(plan(&ex, &p3), Plan::Include);
    }
}
