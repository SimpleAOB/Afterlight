//! How the window talks to the tray process: one JSON line in, one JSON line
//! out, over a local named pipe (remote clients are refused). The tray process
//! owns the recorder and the screen share; the window only asks.

use std::io::{Read, Write};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use windows::core::w;
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_PIPE_CONNECTED, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::Storage::FileSystem::{FlushFileBuffers, ReadFile, WriteFile, PIPE_ACCESS_DUPLEX};
use windows::Win32::System::Pipes::*;

use crate::share::settings::Settings;

const PIPE: &str = r"\\.\pipe\Afterlight";

#[derive(Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Req {
    ShareState,
    ShareSave { settings: Settings },
    ShareStart,
    ShareStop,
    ShareKick { id: String },
}

type Reply = Result<Value, String>;

fn handle(req: Req) -> Reply {
    use crate::share;
    let ok = |v: Value| Ok::<Value, String>(v);
    match req {
        Req::ShareState => ok(serde_json::to_value(share::state()).unwrap_or(Value::Null)),
        Req::ShareSave { settings } => share::save(settings).map(|_| Value::Null),
        Req::ShareStart => share::start().map(|_| Value::Null),
        Req::ShareStop => {
            share::stop();
            ok(Value::Null)
        }
        Req::ShareKick { id } => {
            share::kick(&id);
            ok(Value::Null)
        }
    }
}

// ------------------------------------------------------------ server (tray process)

pub fn serve() {
    std::thread::Builder::new()
        .name("ipc".into())
        .spawn(|| loop {
            let pipe = unsafe {
                CreateNamedPipeW(
                    w!(r"\\.\pipe\Afterlight"),
                    PIPE_ACCESS_DUPLEX,
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                    PIPE_UNLIMITED_INSTANCES,
                    64 * 1024,
                    64 * 1024,
                    0,
                    None,
                )
            };
            if pipe == INVALID_HANDLE_VALUE {
                crate::log!("IPC: can't create pipe: {:?}", unsafe { GetLastError() });
                std::thread::sleep(Duration::from_secs(5));
                continue;
            }
            let connected = unsafe { ConnectNamedPipe(pipe, None).is_ok() || GetLastError() == ERROR_PIPE_CONNECTED };
            if !connected {
                unsafe {
                    let _ = CloseHandle(pipe);
                }
                continue;
            }
            // Handle it on its own thread, so the next window request (and a
            // slow Go live) never waits behind this one.
            let raw = pipe.0 as isize;
            std::thread::spawn(move || serve_one(HANDLE(raw as *mut _)));
        })
        .unwrap();
}

fn serve_one(pipe: HANDLE) {
    unsafe {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            let mut n = 0u32;
            if ReadFile(pipe, Some(&mut chunk), Some(&mut n), None).is_err() || n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n as usize]);
            if buf.contains(&b'\n') || buf.len() > 1 << 20 {
                break;
            }
        }
        let reply: Reply = match serde_json::from_slice::<Req>(buf.split(|b| *b == b'\n').next().unwrap_or(&[])) {
            Ok(req) => handle(req),
            Err(e) => Err(format!("Bad request: {e}")),
        };
        let mut out = serde_json::to_vec(&reply).unwrap_or_default();
        out.push(b'\n');
        let mut written = 0u32;
        let _ = WriteFile(pipe, Some(&out), Some(&mut written), None);
        // Waits until the client has read the reply; closing then reads as EOF there.
        let _ = FlushFileBuffers(pipe);
        let _ = CloseHandle(pipe);
    }
}

// ------------------------------------------------------------ client (window process)

/// The tray app isn't running.
pub const NOT_RUNNING: &str = "Afterlight isn't running";

pub fn request(req: &Req) -> Result<Value, String> {
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut pipe = loop {
        match std::fs::OpenOptions::new().read(true).write(true).open(PIPE) {
            Ok(f) => break f,
            // 231 = all instances busy; 2 = between instances (or not running).
            Err(e) if Instant::now() < deadline && (e.raw_os_error() == Some(231) || (e.raw_os_error() == Some(2) && crate::ui::settings::recorder_running())) => {
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(_) => return Err(NOT_RUNNING.into()),
        }
    };
    let mut line = serde_json::to_vec(req).map_err(|e| e.to_string())?;
    line.push(b'\n');
    pipe.write_all(&line).map_err(|e| e.to_string())?;
    // The reply is one line. Read up to its newline: once the server hangs up,
    // a further read fails with "pipe not connected" (233) instead of EOF.
    let mut text = Vec::new();
    let mut chunk = [0u8; 8192];
    while !text.contains(&b'\n') {
        match pipe.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => text.extend_from_slice(&chunk[..n]),
            Err(e) if matches!(e.raw_os_error(), Some(109 | 233)) => break,
            Err(e) => return Err(e.to_string()),
        }
    }
    if text.is_empty() {
        return Err("No reply from Afterlight".into());
    }
    serde_json::from_slice::<Reply>(text.trim_ascii()).map_err(|e| format!("Bad reply: {e}"))?
}

#[cfg(test)]
mod tests {
    /// Needs the tray app running: cargo test --release -- --ignored ipc_live
    #[test]
    #[ignore]
    fn ipc_live() {
        for _ in 0..20 {
            let v = super::request(&super::Req::ShareState).expect("share_state");
            assert_eq!(v["available"], true);
        }
    }
}
