//! Afterlight: an always-on instant replay recorder with live screen sharing.
//!
//! One exe, two kinds of process:
//!   Afterlight.exe            the tray app: replay buffer (F7 saves the last
//!                             30 s to Videos\Afterlight) and the screen share
//!   Afterlight.exe --window   the window (Clips, Share, Settings), started
//!                             on demand and gone when closed
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[macro_use]
mod log;
mod brand;
mod ipc;
mod share;
mod ui;
mod audio;
mod denoise;
mod mp4meta;
mod tracks;
mod capture;
mod clip_writer;
mod clock;
mod config;
mod d3d;
mod dupl;
mod discord;
mod fit;
mod game_tag;
mod hdr;
mod loudness;
mod mf;
mod raw_hotkey;
mod replay;
mod session_watch;
mod encoders;
mod shrink;
mod shrink_cpu;
mod update;
mod sidecar;
mod storage;
mod user_settings;
mod proc_loopback;
mod video;
mod video_encoder;
mod viewing;

use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;

use windows::core::{w, Result, HSTRING, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Media::MediaFoundation::{MFShutdown, MFStartup, MFSTARTUP_FULL, MF_VERSION};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{CreateMutexW, GetCurrentProcess, SetPriorityClass, ABOVE_NORMAL_PRIORITY_CLASS};
use windows::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_NOREPEAT};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use replay::{ReplayBuffer, Src, Track};

const WM_TRAY: u32 = WM_APP + 1;
const WM_CLIP_DONE: u32 = WM_APP + 2;
/// The share went live or stopped.
const WM_SHARE_CHANGED: u32 = WM_APP + 4;
/// Going live from the tray failed (LPARAM: boxed String).
const WM_SHARE_FAILED: u32 = WM_APP + 5;
/// Update check or download finished (LPARAM: boxed update::Event).
const WM_UPDATE: u32 = WM_APP + 20;
const HOTKEY_ID: i32 = 1;
const TIMER_LIVE: usize = 1;
const ID_SAVE: usize = 100;
const ID_OPEN: usize = 101;
const ID_EXIT: usize = 102;
const ID_WINDOW: usize = 103;
const ID_SETTINGS: usize = 104;
const ID_LIVE: usize = 105;
const ID_COPY_LINK: usize = 106;
const ID_UPDATE: usize = 107;

/// Last share state seen by the tray ("live", "connecting", "error"), so an
/// error is announced once.
static LAST_SHARE_STATE: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
/// The last notification was "Update available", so clicking it installs.
static UPDATE_BALLOON: AtomicBool = AtomicBool::new(false);

struct Recorder {
    buf: Arc<ReplayBuffer>,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
    saving: Arc<AtomicBool>,
    status: String,
}

static RECORDER: OnceLock<std::sync::Mutex<Option<Recorder>>> = OnceLock::new();
static HWND_RAW: AtomicIsize = AtomicIsize::new(0);
static TASKBAR_CREATED: OnceLock<u32> = OnceLock::new();

fn recorder() -> &'static std::sync::Mutex<Option<Recorder>> {
    RECORDER.get_or_init(|| std::sync::Mutex::new(None))
}

fn start_recorder() -> std::result::Result<Recorder, String> {
    let buf = ReplayBuffer::new();
    let stop = Arc::new(AtomicBool::new(false));
    let stats = Arc::new(video::VideoStats::default());
    let (tx, rx) = std::sync::mpsc::channel();
    let mut threads = Vec::new();
    {
        let (b, s, st) = (buf.clone(), stop.clone(), stats.clone());
        threads.push(std::thread::Builder::new().name("video".into()).spawn(move || video::run(b, s, st, tx)).unwrap());
    }
    let status = match rx.recv_timeout(std::time::Duration::from_secs(15)) {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            stop.store(true, Ordering::Relaxed);
            return Err(e);
        }
        Err(_) => {
            stop.store(true, Ordering::Relaxed);
            return Err("Video pipeline did not start within 15 s".into());
        }
    };
    for (src, name) in [(Src::System, "audio-game"), (Src::Mic, "audio-mic"), (Src::Voice, "audio-voice")] {
        let (b, s) = (buf.clone(), stop.clone());
        threads.push(std::thread::Builder::new().name(name.into()).spawn(move || audio::run(src, b, s)).unwrap());
    }
    log!("Recorder running: {status}");
    Ok(Recorder { buf, stop, threads, saving: Arc::new(AtomicBool::new(false)), status })
}

fn save_clip() {
    let guard = recorder().lock().unwrap();
    let Some(rec) = guard.as_ref() else { return };
    if rec.saving.swap(true, Ordering::AcqRel) {
        return; // a save is already running
    }
    // Which app was in front when F7 was pressed (a few cheap calls, no injection).
    let fg = game_tag::capture_foreground();
    // Clips saved in a fullscreen app are shown again when it closes.
    let session = session_watch::on_save(&fg);
    let snap = rec.buf.snapshot();
    let saving = rec.saving.clone();
    std::thread::Builder::new()
        .name("clip-writer".into())
        .spawn(move || {
            let path = clip_writer::new_clip_path();
            let t0 = std::time::Instant::now();
            let msg = match clip_writer::write_clip(&snap, &path) {
                Ok(secs) => {
                    log!("Saved {:.1} s clip to {} in {} ms", secs, path.display(), t0.elapsed().as_millis());
                    let game = write_sidecar(&path, &snap, secs, &fg, session.as_ref().map(|t| t.id.as_str()));
                    shrink::enqueue(&path);
                    enforce_storage_limit();
                    discord::poke();
                    Ok(format!("Saved {:.0} s clip of {}: {}", secs, game, path.file_name().unwrap_or_default().to_string_lossy()))
                }
                Err(e) => {
                    log!("Clip save failed: {e}");
                    Err(format!("Couldn't save clip: {e}"))
                }
            };
            drop(session);
            saving.store(false, Ordering::Release);
            let boxed = Box::into_raw(Box::new(msg));
            unsafe {
                let hwnd = HWND(HWND_RAW.load(Ordering::Relaxed) as *mut _);
                if PostMessageW(Some(hwnd), WM_CLIP_DONE, WPARAM(0), LPARAM(boxed as isize)).is_err() {
                    drop(Box::from_raw(boxed));
                }
            }
        })
        .unwrap();
}

/// Deletes the oldest clips if the folder is over the storage limit.
fn enforce_storage_limit() {
    if let Some(line) = storage::summary(&storage::enforce()) {
        log!("{line}");
    }
}

/// Records the clip's game and format in clips.json. Returns the game name.
fn write_sidecar(path: &std::path::Path, snap: &replay::Snapshot, secs: f64, fg: &game_tag::Foreground, session: Option<&str>) -> String {
    let info = game_tag::resolve(fg);
    let v = snap.video.as_ref();
    let mut meta = sidecar::ClipMeta {
        game: info.name.clone(),
        exe: info.exe,
        steam_appid: info.steam_appid,
        duration: secs,
        width: v.map(|v| v.width).unwrap_or(0),
        height: v.map(|v| v.height).unwrap_or(0),
        fps: v.map(|v| v.fps).unwrap_or(0),
        cropped_from: None,
        recorded: None,
        title: None,
        favorite: false,
        extra: Default::default(),
    };
    if let Some(id) = session {
        meta.extra.insert("session".into(), serde_json::Value::String(id.into()));
    }
    // Separate audio tracks and what the mix has in it (the player can change it).
    let st = user_settings::current();
    meta.extra.insert("audio".into(), serde_json::json!({ "tracks": tracks::KEYS, "mic": st.mic_in_mix, "voice": st.voice_in_mix }));
    if let Err(e) = sidecar::write(path, &meta) {
        log!("Couldn't write clip info: {e}");
    }
    info.name
}

/// Opens the window on a page ("clips", "share", "settings"). It's this exe
/// with --window, as its own process, so the recorder pays nothing for it
/// while it is closed. It's single-instance: an open window just switches page.
fn open_window(view: &str) {
    let exe = std::env::current_exe().unwrap_or_default();
    if let Err(e) = std::process::Command::new(&exe).args(["--window", "--view", view]).spawn() {
        log!("Couldn't open the window: {e}");
    }
}

/// Opens the window on the clips of one session (a game that just closed).
fn open_session(id: &str) {
    let exe = std::env::current_exe().unwrap_or_default();
    if let Err(e) = std::process::Command::new(&exe).args(["--window", "--view", "clips", "--session", id]).spawn() {
        log!("Couldn't open the window: {e}");
    }
}

/// Exit from the tray also closes the window, which runs as its own process
/// (this exe with --window). Asks each one to close (WM_CLOSE on its visible
/// top-level windows) and returns their handles for `wait_closed`.
fn close_windows() -> Vec<HANDLE> {
    use windows::Win32::System::Diagnostics::ToolHelp::*;
    use windows::Win32::System::Threading::*;
    let exe = std::env::current_exe().unwrap_or_default();
    let exe_path = exe.to_string_lossy().to_lowercase();
    let exe_name = exe.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    let mut procs: Vec<(u32, HANDLE)> = Vec::new();
    unsafe {
        let me = GetCurrentProcessId();
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return Vec::new() };
        let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut more = Process32FirstW(snap, &mut e).is_ok();
        while more {
            let len = e.szExeFile.iter().position(|c| *c == 0).unwrap_or(e.szExeFile.len());
            let name = String::from_utf16_lossy(&e.szExeFile[..len]).to_lowercase();
            if e.th32ProcessID != me && name == exe_name {
                if let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, false, e.th32ProcessID) {
                    // Same exe file, not just the same name.
                    let mut buf = [0u16; 1024];
                    let mut n = buf.len() as u32;
                    let same = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, windows::core::PWSTR(buf.as_mut_ptr()), &mut n).is_ok()
                        && String::from_utf16_lossy(&buf[..n as usize]).to_lowercase() == exe_path;
                    if same {
                        procs.push((e.th32ProcessID, h));
                    } else {
                        let _ = CloseHandle(h);
                    }
                }
            }
            more = Process32NextW(snap, &mut e).is_ok();
        }
        let _ = CloseHandle(snap);
        if procs.is_empty() {
            return Vec::new();
        }
        let mut after: Option<HWND> = None;
        while let Ok(h) = FindWindowExW(None, after, PCWSTR::null(), PCWSTR::null()) {
            if h.is_invalid() {
                break;
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(h, Some(&mut pid as *mut u32));
            if IsWindowVisible(h).as_bool() && procs.iter().any(|(p, _)| *p == pid) {
                let _ = PostMessageW(Some(h), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
            after = Some(h);
        }
    }
    log!("Closing {} window process(es)", procs.len());
    procs.into_iter().map(|(_, h)| h).collect()
}

/// Gives the windows asked to close by `close_windows` a few seconds, then ends any still open.
fn wait_closed(procs: Vec<HANDLE>) {
    use windows::Win32::System::Threading::{TerminateProcess, WaitForSingleObject};
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    for h in procs {
        unsafe {
            let left = deadline.saturating_duration_since(std::time::Instant::now()).as_millis() as u32;
            if WaitForSingleObject(h, left) != WAIT_OBJECT_0 {
                log!("Window didn't close, ending it");
                let _ = TerminateProcess(h, 0);
            }
            let _ = CloseHandle(h);
        }
    }
}

fn tray_hwnd() -> Option<HWND> {
    std::num::NonZeroIsize::new(HWND_RAW.load(Ordering::Relaxed)).map(|h| HWND(h.get() as *mut _))
}

/// share::start/stop ran (from the tray menu or the window): refresh the tray.
fn on_share_changed() {
    discord::poke();
    if let Some(h) = tray_hwnd() {
        unsafe {
            let _ = PostMessageW(Some(h), WM_SHARE_CHANGED, WPARAM(0), LPARAM(0));
        }
    }
}

fn toggle_live() {
    if share::is_live() {
        std::thread::spawn(share::stop);
        return;
    }
    if !share::has_server() {
        open_window("share");
        return;
    }
    // Off the tray thread: connecting can take a moment.
    std::thread::spawn(|| {
        if let Err(e) = share::start() {
            log!("Go live failed: {e}");
            let boxed = Box::into_raw(Box::new(e));
            unsafe {
                match tray_hwnd() {
                    Some(h) if PostMessageW(Some(h), WM_SHARE_FAILED, WPARAM(0), LPARAM(boxed as isize)).is_ok() => {}
                    _ => drop(Box::from_raw(boxed)),
                }
            }
        }
    });
}

fn copy_share_link(hwnd: HWND) {
    let link = share::link();
    if link.is_empty() {
        return;
    }
    match ui::shell::copy_text(&link) {
        Ok(()) => notify(hwnd, "Link copied", &link, false),
        Err(e) => notify(hwnd, "Couldn't copy the link", &e, true),
    }
}

/// Hands an update event to the tray thread.
fn post_update(ev: update::Event) {
    let boxed = Box::into_raw(Box::new(ev));
    unsafe {
        match tray_hwnd() {
            Some(h) if PostMessageW(Some(h), WM_UPDATE, WPARAM(0), LPARAM(boxed as isize)).is_ok() => {}
            _ => drop(Box::from_raw(boxed)),
        }
    }
}

/// Tray menu "Update to x" / "Check for updates", or a click on the notification.
fn update_clicked(hwnd: HWND) {
    if update::busy() {
        return;
    }
    match update::available() {
        Some(v) => {
            notify(hwnd, "Updating", &format!("Downloading Afterlight {v}…"), false);
            update::install(post_update);
        }
        None => update::check_manual(post_update),
    }
}

fn on_update_event(hwnd: HWND, ev: update::Event) {
    use update::Event::*;
    match ev {
        Found { quiet: true, .. } => {}
        Found { version, .. } => {
            notify(hwnd, "Update available", &format!("Afterlight {version} is out. Click to install."), false);
            UPDATE_BALLOON.store(true, Ordering::Relaxed);
        }
        UpToDate => notify(hwnd, "No updates", &format!("Afterlight {} is the latest.", update::current_version()), false),
        CheckFailed(e) => notify(hwnd, "Couldn't check for updates", &e, true),
        InstallFailed(e) => notify(hwnd, "Update failed", &e, true),
        // Shut down cleanly; main() starts the setup once the recorder has stopped.
        Ready => unsafe {
            let _ = DestroyWindow(hwnd);
        },
    }
}

/// Tray icon and tooltip for the share state; announces a share error once.
fn refresh_share(hwnd: HWND) {
    let summary = share::summary();
    let state = summary.as_ref().map(|s| s.0.clone()).unwrap_or_default();
    let prev = std::mem::replace(&mut *LAST_SHARE_STATE.lock().unwrap(), state.clone());
    unsafe {
        let nid = tray_data(hwnd);
        let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        if summary.is_some() {
            let _ = SetTimer(Some(hwnd), TIMER_LIVE, 2000, None);
        } else {
            let _ = KillTimer(Some(hwnd), TIMER_LIVE);
        }
    }
    if state == "error" && prev != "error" {
        let msg = summary.map(|s| s.2).unwrap_or_default();
        notify(hwnd, "Share problem", if msg.is_empty() { "Open Share for details." } else { &msg }, true);
    }
}

fn hotkey_label() -> String {
    user_settings::current().hotkey.label()
}

fn register_hotkey(hwnd: HWND, hk: user_settings::Hotkey) -> bool {
    unsafe { RegisterHotKey(Some(hwnd), HOTKEY_ID, HOT_KEY_MODIFIERS(hk.mods) | MOD_NOREPEAT, hk.vk).is_ok() }
}

/// settings.json changed (the Settings window saved it): apply it live.
fn reload_settings(hwnd: HWND) {
    let old = user_settings::current();
    let new = user_settings::UserSettings::load();
    log!(
        "Settings: system {}%, mic {}%, normalize {} to {} LUFS, hotkey {}, clip length {} s",
        new.system_volume, new.mic_volume, new.normalize, new.target_lufs, new.hotkey.label(), new.clip_seconds
    );
    let hk_changed = new.hotkey != old.hotkey;
    let len_changed = new.clip_seconds != old.clip_seconds;
    let hk = new.hotkey;
    user_settings::apply(new);
    // The storage limit may have been lowered.
    std::thread::spawn(enforce_storage_limit);
    discord::poke();
    if hk_changed {
        unsafe {
            let _ = UnregisterHotKey(Some(hwnd), HOTKEY_ID);
        }
        if register_hotkey(hwnd, hk) {
            notify(hwnd, "Hotkey changed", &format!("Press {} to save the last {} s.", hk.label(), user_settings::clip_seconds()), false);
        } else {
            log!("Hotkey {} is taken; keeping {}", hk.label(), old.hotkey.label());
            let mut back = user_settings::current();
            back.hotkey = old.hotkey;
            user_settings::apply(back);
            let _ = register_hotkey(hwnd, old.hotkey);
            notify(hwnd, "Hotkey unavailable", &format!("{} is used by another app. Still using {}.", hk.label(), old.hotkey.label()), true);
        }
    }
    if hk_changed || len_changed {
        unsafe {
            let nid = tray_data(hwnd);
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }
}

fn stop_recorder() {
    if let Some(rec) = recorder().lock().unwrap().take() {
        rec.stop.store(true, Ordering::Relaxed);
        for t in rec.threads {
            let _ = t.join();
        }
    }
}

fn open_clips_folder() {
    let dir = clip_writer::clips_dir();
    let _ = std::fs::create_dir_all(&dir);
    unsafe {
        ShellExecuteW(None, w!("open"), &HSTRING::from(dir.as_os_str()), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
    }
}

fn copy_wide(dst: &mut [u16], s: &str) {
    let v: Vec<u16> = s.encode_utf16().take(dst.len() - 1).collect();
    dst[..v.len()].copy_from_slice(&v);
    dst[v.len()] = 0;
}

fn tray_data(hwnd: HWND) -> NOTIFYICONDATAW {
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        ..Default::default()
    };
    nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
    nid.uCallbackMessage = WM_TRAY;
    let summary = share::summary();
    nid.hIcon = tray_icon(summary.is_some());
    let tip = match summary {
        Some((state, watching, _)) => match state.as_str() {
            "live" => format!("Afterlight · Live · {watching} watching"),
            "error" => "Afterlight · Share problem".to_string(),
            _ => "Afterlight · Connecting".to_string(),
        },
        None => format!("Afterlight · {} saves {} s", hotkey_label(), user_settings::clip_seconds()),
    };
    copy_wide(&mut nid.szTip, &tip);
    nid
}

/// The tray icon (idle or live), at the size this screen's tray uses.
fn tray_icon(live: bool) -> HICON {
    use std::sync::Mutex;
    static CACHE: Mutex<[Option<isize>; 2]> = Mutex::new([None, None]);
    const IDLE: [(i32, &[u8]); 7] = [
        (16, include_bytes!("../icons/tray/idle-16.png")),
        (20, include_bytes!("../icons/tray/idle-20.png")),
        (24, include_bytes!("../icons/tray/idle-24.png")),
        (32, include_bytes!("../icons/tray/idle-32.png")),
        (40, include_bytes!("../icons/tray/idle-40.png")),
        (48, include_bytes!("../icons/tray/idle-48.png")),
        (64, include_bytes!("../icons/tray/idle-64.png")),
    ];
    const LIVE: [(i32, &[u8]); 7] = [
        (16, include_bytes!("../icons/tray/live-16.png")),
        (20, include_bytes!("../icons/tray/live-20.png")),
        (24, include_bytes!("../icons/tray/live-24.png")),
        (32, include_bytes!("../icons/tray/live-32.png")),
        (40, include_bytes!("../icons/tray/live-40.png")),
        (48, include_bytes!("../icons/tray/live-48.png")),
        (64, include_bytes!("../icons/tray/live-64.png")),
    ];
    let mut cache = CACHE.lock().unwrap();
    if let Some(h) = cache[live as usize] {
        return HICON(h as *mut _);
    }
    unsafe {
        let want = GetSystemMetrics(SM_CXSMICON).max(16);
        let set = if live { &LIVE } else { &IDLE };
        let (size, png) = set.iter().find(|(s, _)| *s >= want).copied().unwrap_or(set[set.len() - 1]);
        let icon = CreateIconFromResourceEx(png, true, 0x0003_0000, size, size, LR_DEFAULTCOLOR)
            .or_else(|_| LoadIconW(None, IDI_APPLICATION))
            .unwrap_or_default();
        cache[live as usize] = Some(icon.0 as isize);
        icon
    }
}

fn add_tray(hwnd: HWND) {
    unsafe {
        let nid = tray_data(hwnd);
        let _ = Shell_NotifyIconW(NIM_ADD, &nid);
    }
}

fn notify(hwnd: HWND, title: &str, text: &str, error: bool) {
    UPDATE_BALLOON.store(false, Ordering::Relaxed);
    unsafe {
        let mut nid = tray_data(hwnd);
        nid.uFlags = NIF_INFO;
        copy_wide(&mut nid.szInfoTitle, title);
        copy_wide(&mut nid.szInfo, text);
        nid.dwInfoFlags = if error { NIIF_ERROR } else { NIIF_INFO | NIIF_NOSOUND };
        let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
    }
}

fn show_menu(hwnd: HWND) {
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let save = HSTRING::from(format!("Save last {} s\t{}", user_settings::clip_seconds(), hotkey_label()));
        let _ = AppendMenuW(menu, MF_STRING, ID_SAVE, &save);
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        if share::is_live() {
            let _ = AppendMenuW(menu, MF_STRING, ID_LIVE, w!("Stop sharing"));
            let _ = AppendMenuW(menu, MF_STRING, ID_COPY_LINK, w!("Copy share link"));
        } else {
            let _ = AppendMenuW(menu, MF_STRING, ID_LIVE, w!("Go live"));
        }
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING | MF_DEFAULT, ID_WINDOW, w!("Open Afterlight"));
        let _ = AppendMenuW(menu, MF_STRING, ID_OPEN, w!("Clips folder"));
        let _ = AppendMenuW(menu, MF_STRING, ID_SETTINGS, w!("Settings"));
        if update::enabled() {
            let label = match update::available() {
                Some(v) => HSTRING::from(format!("Update to {v}")),
                None => HSTRING::from("Check for updates"),
            };
            let flags = if update::busy() { MF_STRING | MF_GRAYED } else { MF_STRING };
            let _ = AppendMenuW(menu, flags, ID_UPDATE, &label);
        }
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, ID_EXIT, w!("Exit"));
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let _ = TrackPopupMenu(menu, TPM_RIGHTBUTTON, pt.x, pt.y, Some(0), hwnd, None);
        let _ = DestroyMenu(menu);
    }
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_HOTKEY if wp.0 as i32 == HOTKEY_ID => {
                if raw_hotkey::trigger() {
                    save_clip();
                }
                LRESULT(0)
            }
            // Same hotkey via raw input: still works when a game in front
            // turns off app hotkeys (League of Legends does).
            WM_INPUT => {
                if raw_hotkey::on_input(lp) {
                    log!("Hotkey seen via raw input");
                    save_clip();
                }
                DefWindowProcW(hwnd, msg, wp, lp)
            }
            WM_TRAY => {
                match (lp.0 as u32) & 0xFFFF {
                    WM_RBUTTONUP | WM_CONTEXTMENU => show_menu(hwnd),
                    WM_LBUTTONDBLCLK => open_window("clips"),
                    NIN_BALLOONUSERCLICK if UPDATE_BALLOON.swap(false, Ordering::Relaxed) => update_clicked(hwnd),
                    _ => {}
                }
                LRESULT(0)
            }
            WM_COMMAND => {
                match wp.0 & 0xFFFF {
                    ID_SAVE => save_clip(),
                    ID_OPEN => open_clips_folder(),
                    ID_WINDOW => open_window("clips"),
                    ID_SETTINGS => open_window("settings"),
                    ID_LIVE => toggle_live(),
                    ID_COPY_LINK => copy_share_link(hwnd),
                    ID_UPDATE => update_clicked(hwnd),
                    ID_EXIT => {
                        let _ = DestroyWindow(hwnd);
                    }
                    _ => {}
                }
                LRESULT(0)
            }
            WM_SHARE_CHANGED => {
                refresh_share(hwnd);
                LRESULT(0)
            }
            WM_TIMER if wp.0 == TIMER_LIVE => {
                refresh_share(hwnd);
                LRESULT(0)
            }
            WM_SHARE_FAILED => {
                let msg = Box::from_raw(lp.0 as *mut String);
                notify(hwnd, "Couldn't go live", &msg, true);
                LRESULT(0)
            }
            WM_CLIP_DONE => {
                let msg = Box::from_raw(lp.0 as *mut std::result::Result<String, String>);
                match *msg {
                    Ok(text) => {
                        let _ = windows::Win32::System::Diagnostics::Debug::MessageBeep(MB_OK);
                        notify(hwnd, "Clip saved", &text, false);
                    }
                    Err(text) => notify(hwnd, "Clip not saved", &text, true),
                }
                LRESULT(0)
            }
            WM_UPDATE => {
                let ev = Box::from_raw(lp.0 as *mut update::Event);
                on_update_event(hwnd, *ev);
                LRESULT(0)
            }
            user_settings::WM_RELOAD_SETTINGS => {
                reload_settings(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                let _ = KillTimer(Some(hwnd), TIMER_LIVE);
                share::stop();
                let _ = UnregisterHotKey(Some(hwnd), HOTKEY_ID);
                let nid = tray_data(hwnd);
                let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
                PostQuitMessage(0);
                LRESULT(0)
            }
            m if Some(&m) == TASKBAR_CREATED.get() => {
                add_tray(hwnd); // Explorer restarted: put the icon back.
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

fn cpu_time_100ns() -> i64 {
    use windows::Win32::System::Threading::GetProcessTimes;
    let (mut c, mut e, mut k, mut u) = (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
    unsafe {
        let _ = GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u);
    }
    let f = |t: FILETIME| ((t.dwHighDateTime as i64) << 32) | t.dwLowDateTime as i64;
    f(k) + f(u)
}

fn self_test(secs: u64) -> i32 {
    let cpu0 = cpu_time_100ns();
    let t0 = std::time::Instant::now();
    std::thread::sleep(std::time::Duration::from_secs(secs));
    let wall = t0.elapsed().as_secs_f64();
    let cpu = (cpu_time_100ns() - cpu0) as f64 / 1e7;
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1) as f64;
    let guard = recorder().lock().unwrap();
    let Some(rec) = guard.as_ref() else { return 2 };
    let snap = rec.buf.snapshot();
    let count = |t: Track| snap.packets.iter().filter(|p| p.track == t).count();
    let secs = |s: Src| snap.pcm[s as usize].samples.len() as f64 / 2.0 / config::AUDIO_RATE as f64;
    log!(
        "TEST: {wall:.1} s, CPU {:.2}% of whole machine ({:.1}% of one core), buffer {:.1} MB, video packets {}, audio game {:.1} s mic {:.1} s voice {:.1} s",
        cpu / wall / cores * 100.0,
        cpu / wall * 100.0,
        rec.buf.memory_bytes() as f64 / 1e6,
        count(Track::Video),
        secs(Src::System),
        secs(Src::Mic),
        secs(Src::Voice)
    );
    let path = clip_writer::new_clip_path();
    let t1 = std::time::Instant::now();
    match clip_writer::write_clip(&snap, &path) {
        Ok(d) => {
            log!("TEST: saved {d:.1} s clip to {} in {} ms", path.display(), t1.elapsed().as_millis());
            let game = write_sidecar(&path, &snap, d, &game_tag::capture_foreground(), None);
            log!("TEST: tagged clip as \"{game}\"");
            0
        }
        Err(e) => {
            log!("TEST: clip save failed: {e}");
            1
        }
    }
}

fn error_box(text: &str) {
    unsafe {
        MessageBoxW(None, &HSTRING::from(text), w!("Afterlight"), MB_OK | MB_ICONERROR);
    }
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    // Release builds have no console: put panics in the log.
    std::panic::set_hook(Box::new(|info| {
        let bt = std::backtrace::Backtrace::force_capture();
        ui::paths::log(&format!("PANIC on {:?}: {info}\n{bt}", std::thread::current().name()));
    }));
    // `--fit-test <clip> <MB> [start end]`: makes a fit-to-size copy and logs the result (for testing).
    if let Some(i) = args.iter().position(|a| a == "--fit-test") {
        fit::test_cli(&args[i + 1..]);
        return Ok(());
    }
    // `--audio-test <clip> [mic voice]`: rebuilds the main audio track and logs a report (for testing).
    if let Some(i) = args.iter().position(|a| a == "--audio-test") {
        ui::media::test_cli(&args[i + 1..]);
        return Ok(());
    }
    // `--shrink-cpu-test <clip> <out.mp4>`: one CPU AV1 encode, logged with its time (for testing).
    if let Some(i) = args.iter().position(|a| a == "--shrink-cpu-test") {
        shrink_cpu::test_cli(&args[i + 1..]);
        return Ok(());
    }
    // The window (also "--history" from older shortcuts).
    if args.iter().any(|a| a == "--window" || a == "--history") {
        ui::run(&args);
        return Ok(());
    }
    // Already running: starting Afterlight again opens the window.
    let mutex = unsafe { CreateMutexW(None, true, w!("Local\\Afterlight.SingleInstance"))? };
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe {
            let _ = CloseHandle(mutex);
        }
        ui::run(&args);
        return Ok(());
    }

    // Before anything creates the new folders: move the old "Screen Clips Recorder" ones.
    let moved = brand::migrate();
    log::init();
    for note in moved {
        log!("{note}");
    }
    if let Some(note) = brand::migrate_autostart(&std::env::current_exe().unwrap_or_default()) {
        log!("{note}");
    }
    user_settings::apply(user_settings::UserSettings::load());
    log!("Afterlight {} starting", env!("CARGO_PKG_VERSION"));
    // Clip info now lives in one clips.json in AppData: tidy up older .json files in the clips folder.
    std::thread::spawn(|| {
        let n = sidecar::migrate(&clip_writer::clips_dir());
        if n > 0 {
            log!("Moved {n} clip info files into {}", sidecar::store_path().display());
        }
        enforce_storage_limit();
    });
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        MFStartup(MF_VERSION, MFSTARTUP_FULL)?;
        let _ = SetPriorityClass(GetCurrentProcess(), ABOVE_NORMAL_PRIORITY_CLASS);
        d3d::raise_gpu_scheduling_priority();

        match start_recorder() {
            Ok(r) => *recorder().lock().unwrap() = Some(r),
            Err(e) => {
                log!("Startup failed: {e}");
                error_box(&format!("Couldn't start recording:\n\n{e}\n\nDetails are in {}", log::app_data_dir().join("log.txt").display()));
                let _ = MFShutdown();
                return Ok(());
            }
        }

        // `--test-clip <seconds>`: record for that long, save one clip, log
        // stats and exit. Used to verify a build without pressing the hotkey.
        let args: Vec<String> = std::env::args().collect();
        if let Some(i) = args.iter().position(|a| a == "--test-clip") {
            let secs: u64 = args.get(i + 1).and_then(|v| v.parse().ok()).unwrap_or(35);
            let code = self_test(secs);
            stop_recorder();
            let _ = MFShutdown();
            std::process::exit(code);
        }

        // Re-encodes saved clips to AV1 on the GPU in the background (smaller files).
        shrink::start();
        // The window drives the screen share (and asks its state) over a pipe.
        share::set_on_change(on_share_changed);
        share::new_room();
        ipc::serve();
        // "Playing Afterlight" on Discord, if turned on in Settings.
        discord::start();

        let hinst = GetModuleHandleW(None)?;
        let class = user_settings::TRAY_CLASS;
        let wc = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: hinst.into(), lpszClassName: class, ..Default::default() };
        RegisterClassW(&wc);
        let _ = TASKBAR_CREATED.set(RegisterWindowMessageW(w!("TaskbarCreated")));
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            class,
            w!("Afterlight"),
            WINDOW_STYLE::default(),
            0, 0, 0, 0,
            None,
            None,
            Some(hinst.into()),
            None,
        )?;
        HWND_RAW.store(hwnd.0 as isize, Ordering::Relaxed);
        add_tray(hwnd);
        raw_hotkey::register(hwnd);

        if !register_hotkey(hwnd, user_settings::current().hotkey) {
            log!("Hotkey {} is taken by another app", hotkey_label());
            notify(hwnd, "Hotkey unavailable", &format!("{} is used by another app.", hotkey_label()), true);
        } else {
            let status = recorder().lock().unwrap().as_ref().map(|r| r.status.clone()).unwrap_or_default();
            notify(hwnd, "Replay buffer on", &format!("Press {} to save the last {} s.\n{status}", hotkey_label(), user_settings::clip_seconds()), false);
        }
        if video_encoder::SOFTWARE.load(Ordering::Relaxed) {
            // Replaces the note above: this one matters more.
            notify(hwnd, "Recording on the CPU", "No hardware video encoder found, so games may run slower. Try updating your graphics driver.", true);
        }

        update::start(post_update);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        log!("Shutting down");
        // The window is its own process: close it too.
        let windows = close_windows();
        stop_recorder();
        let _ = MFShutdown();
        wait_closed(windows);
        // An update was downloaded: its setup replaces the exe and restarts us.
        update::run_pending();
    }
    Ok(())
}
