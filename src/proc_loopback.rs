//! Per-app audio capture (process loopback, Windows 10 2004+), shared by the
//! recorder's system audio (audio.rs) and Share's (share/win/audio.rs).
//!
//! Leaving apps out works the same for both:
//! - no left-out app running: plain loopback of the default device;
//! - one: everything except that app's process tree;
//! - several: each other app with an audio session, captured on its own and
//!   mixed (process loopback can only leave out one tree per stream).
//! Nothing is injected into any process: this is the OS's own loopback API.

use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::core::{implement, Interface, Result, HRESULT};
use windows::Win32::Foundation::{CloseHandle, E_FAIL, HANDLE};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS};
use windows::Win32::System::Threading::{CreateEventW, GetCurrentProcessId};

// ------------------------------------------------------------ what to capture

#[derive(PartialEq, Debug, Clone, Copy)]
pub enum Plan {
    /// Plain loopback of the default device (nothing to leave out is running).
    Device,
    /// Everything except this process tree.
    Exclude(u32),
    /// Each other app on its own, mixed.
    Include,
}

/// `exclude`: lowercase exe names.
pub fn plan(exclude: &[String], procs: &Procs) -> Plan {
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

/// Running processes: parent and exe name by PID.
pub struct Procs(HashMap<u32, (u32, String)>);

impl Procs {
    pub fn snapshot() -> Procs {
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

    pub fn name(&self, pid: u32) -> Option<&str> {
        self.0.get(&pid).map(|(_, n)| n.as_str())
    }

    fn matches(&self, pid: u32, exclude: &[String]) -> bool {
        self.name(pid).is_some_and(|n| exclude.iter().any(|x| x.eq_ignore_ascii_case(n)))
    }

    /// The process's parent, grandparent, ... (not itself).
    pub fn ancestors(&self, pid: u32) -> impl Iterator<Item = u32> + '_ {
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
    pub fn roots(&self, exclude: &[String]) -> Vec<u32> {
        let mut r: Vec<u32> = self
            .0
            .keys()
            .copied()
            .filter(|&p| self.matches(p, exclude) && !self.ancestors(p).any(|a| self.matches(a, exclude)))
            .collect();
        r.sort_unstable();
        r
    }

    pub fn left_out(&self, pid: u32, exclude: &[String]) -> bool {
        self.matches(pid, exclude) || self.ancestors(pid).any(|a| self.matches(a, exclude))
    }
}

/// PIDs with an audio session on any active output device.
pub fn session_pids(devices: &IMMDeviceEnumerator) -> Vec<u32> {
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
pub fn include_pids(devices: &IMMDeviceEnumerator, procs: &Procs, exclude: &[String]) -> Vec<u32> {
    let pids: Vec<u32> = session_pids(devices).into_iter().filter(|&p| procs.0.contains_key(&p) && !procs.left_out(p, exclude)).collect();
    let set: HashSet<u32> = pids.iter().copied().collect();
    let mut r: Vec<u32> = pids.into_iter().filter(|&p| !procs.ancestors(p).any(|a| set.contains(&a))).collect();
    r.sort_unstable();
    r
}

/// Exe names of apps that have played audio, for the pickers.
/// Cached for a few seconds: the Share page asks every second.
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

// ------------------------------------------------------------ activation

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

/// A started process-loopback stream. Stops and closes its event when dropped.
pub struct ProcStream {
    pub client: IAudioClient,
    pub cap: IAudioCaptureClient,
    event: HANDLE,
}

impl Drop for ProcStream {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
            let _ = CloseHandle(self.event);
        }
    }
}

/// Process loopback of just `pid`'s tree (include) or everything but it, in
/// `format` with a `buffer_hns` buffer.
pub fn open(pid: u32, include: bool, format: &WAVEFORMATEX, buffer_hns: i64) -> Result<ProcStream> {
    let mode = if include { PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE } else { PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE };
    // The virtual device takes PCM as is; if it ever refuses, let WASAPI convert.
    let plain = AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
    match open_with(pid, mode, plain, format, buffer_hns) {
        Ok(s) => Ok(s),
        Err(_) => open_with(pid, mode, plain | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, format, buffer_hns),
    }
}

fn open_with(pid: u32, mode: PROCESS_LOOPBACK_MODE, flags: u32, format: &WAVEFORMATEX, buffer_hns: i64) -> Result<ProcStream> {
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
        client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, buffer_hns, 0, format, None)?;
        // Event mode is what process loopback is built for; callers poll, so
        // the event is set but never waited on.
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
        let s = ProcStream { client, cap, event };
        s.client.Start()?;
        Ok(s)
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
