//! Auto-update from GitHub Releases.
//!
//! The release workflow signs `Afterlight-Setup.exe` with the Tauri updater
//! key (minisign) and attaches a `latest.json` in Tauri's updater format. The
//! tray checks `releases/latest/download/latest.json` a minute after start and
//! every 6 hours. A newer version shows one notification and an "Update to x"
//! tray item. Installing downloads the setup, checks its signature against
//! `updater.pub` (built in), and, once the tray has shut down cleanly, runs it
//! passively (`/P /UPDATE /R`): it replaces the exe and starts Afterlight again.
//!
//! Off when `updater.pub` is empty. Builds run from a cargo `target` folder
//! don't check by themselves (they can still check from the tray menu).

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const MANIFEST_URL: &str = "https://github.com/SimpleAOB/Afterlight/releases/latest/download/latest.json";
const PLATFORM: &str = "windows-x86_64";
const PUBKEY: &str = include_str!("../updater.pub");
const FIRST_CHECK: Duration = Duration::from_secs(60);
const EVERY: Duration = Duration::from_secs(6 * 3600);
const MAX_SETUP_BYTES: u64 = 512 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub struct Release {
    pub version: String,
    pub url: String,
    pub signature: String,
}

/// What the background work reports to the tray.
#[derive(Debug)]
pub enum Event {
    /// A newer version. `quiet`: a scheduled check that already announced it.
    Found { version: String, quiet: bool },
    /// Manual check: nothing newer.
    UpToDate,
    /// Manual check failed (scheduled checks fail silently, into the log).
    CheckFailed(String),
    /// The setup is downloaded and verified: shut down, then `run_pending()`.
    Ready,
    InstallFailed(String),
}

static AVAILABLE: Mutex<Option<Release>> = Mutex::new(None);
static PENDING: Mutex<Option<PathBuf>> = Mutex::new(None);
static BUSY: AtomicBool = AtomicBool::new(false);

pub fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

pub fn enabled() -> bool {
    !PUBKEY.trim().is_empty()
}

/// The newer version found by the last check, if any.
pub fn available() -> Option<String> {
    AVAILABLE.lock().unwrap().as_ref().map(|r| r.version.clone())
}

pub fn busy() -> bool {
    BUSY.load(Ordering::Relaxed)
}

/// Run from a cargo build folder rather than an install.
fn is_dev_build() -> bool {
    let exe = std::env::current_exe().unwrap_or_default();
    exe.components().any(|c| c.as_os_str().eq_ignore_ascii_case("target"))
}

/// Starts the scheduled checks. `post` hands an event to the tray thread.
pub fn start(post: impl Fn(Event) + Send + Sync + 'static) {
    if !enabled() {
        log!("Updates off: updater.pub is empty");
        return;
    }
    if is_dev_build() {
        log!("Updates: dev build, no scheduled checks");
        return;
    }
    let post = Arc::new(post);
    std::thread::Builder::new()
        .name("update-check".into())
        .spawn(move || {
            std::thread::sleep(FIRST_CHECK);
            loop {
                check_now(false, &*post);
                std::thread::sleep(EVERY);
            }
        })
        .ok();
}

/// "Check for updates" from the tray menu.
pub fn check_manual(post: impl Fn(Event) + Send + 'static) {
    std::thread::spawn(move || check_now(true, &post));
}

fn check_now(manual: bool, post: &dyn Fn(Event)) {
    if BUSY.swap(true, Ordering::AcqRel) {
        return;
    }
    let result = fetch_manifest().and_then(|m| parse_manifest(&m));
    BUSY.store(false, Ordering::Release);
    match result {
        Ok(rel) if is_newer(&rel.version, current_version()) => {
            log!("Update available: {} (have {})", rel.version, current_version());
            let version = rel.version.clone();
            *AVAILABLE.lock().unwrap() = Some(rel);
            let first = first_notice(&version);
            let quiet = !manual && !first;
            post(Event::Found { version, quiet });
        }
        Ok(rel) => {
            log!("Update check: latest is {}, have {}", rel.version, current_version());
            *AVAILABLE.lock().unwrap() = None;
            if manual {
                post(Event::UpToDate);
            }
        }
        Err(e) => {
            log!("Update check failed: {e}");
            if manual {
                post(Event::CheckFailed(e));
            }
        }
    }
}

/// Download and verify the available update. Sends Ready or InstallFailed.
pub fn install(post: impl Fn(Event) + Send + 'static) {
    let Some(rel) = AVAILABLE.lock().unwrap().clone() else { return };
    if BUSY.swap(true, Ordering::AcqRel) {
        return;
    }
    std::thread::Builder::new()
        .name("update-download".into())
        .spawn(move || {
            let result = download(&rel);
            BUSY.store(false, Ordering::Release);
            match result {
                Ok(path) => {
                    log!("Update {} downloaded and verified: {}", rel.version, path.display());
                    *PENDING.lock().unwrap() = Some(path);
                    post(Event::Ready);
                }
                Err(e) => {
                    log!("Update {} failed: {e}", rel.version);
                    post(Event::InstallFailed(e));
                }
            }
        })
        .ok();
}

/// Call last, after the tray has shut down: starts the downloaded setup,
/// which replaces Afterlight and starts it again.
pub fn run_pending() {
    let Some(path) = PENDING.lock().unwrap().take() else { return };
    log!("Starting update: {}", path.display());
    if let Err(e) = std::process::Command::new(&path).args(["/P", "/UPDATE", "/R"]).spawn() {
        log!("Couldn't start the update: {e}");
    }
}

fn agent() -> Result<ureq::Agent, String> {
    let tls = native_tls::TlsConnector::new().map_err(|e| e.to_string())?;
    Ok(ureq::AgentBuilder::new()
        .tls_connector(Arc::new(tls))
        .timeout_connect(Duration::from_secs(15))
        .timeout_read(Duration::from_secs(60))
        .user_agent(concat!("Afterlight/", env!("CARGO_PKG_VERSION")))
        .build())
}

fn fetch_manifest() -> Result<String, String> {
    match agent()?.get(MANIFEST_URL).call() {
        Ok(r) => r.into_string().map_err(|e| e.to_string()),
        Err(ureq::Error::Status(404, _)) => Err("no release with updates yet".into()),
        Err(e) => Err(e.to_string()),
    }
}

/// Tauri updater format: {"version","platforms":{"windows-x86_64":{"url","signature"}}}
pub fn parse_manifest(text: &str) -> Result<Release, String> {
    let v: serde_json::Value = serde_json::from_str(text).map_err(|e| format!("bad latest.json: {e}"))?;
    let version = v["version"].as_str().ok_or("latest.json has no version")?;
    let version = version.trim_start_matches('v').to_string();
    parse_version(&version).ok_or_else(|| format!("bad version {version}"))?;
    let p = &v["platforms"][PLATFORM];
    let url = p["url"].as_str().ok_or("latest.json has no Windows build")?.to_string();
    let signature = p["signature"].as_str().ok_or("latest.json has no signature")?.to_string();
    if !url.starts_with("https://") {
        return Err("update URL isn't https".into());
    }
    Ok(Release { version, url, signature })
}

fn download(rel: &Release) -> Result<PathBuf, String> {
    let resp = agent()?.get(&rel.url).call().map_err(|e| e.to_string())?;
    let mut data = Vec::new();
    resp.into_reader().take(MAX_SETUP_BYTES).read_to_end(&mut data).map_err(|e| e.to_string())?;
    verify(&data, &rel.signature, PUBKEY)?;
    let dir = std::env::temp_dir().join("Afterlight-Update");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join(format!("Afterlight-Setup-{}.exe", rel.version));
    std::fs::write(&path, &data).map_err(|e| e.to_string())?;
    Ok(path)
}

/// Checks a Tauri updater signature (base64 of a minisign .sig) against a
/// Tauri updater public key (base64 of a minisign .pub).
pub fn verify(data: &[u8], signature_b64: &str, pubkey_b64: &str) -> Result<(), String> {
    use base64::Engine;
    let b64 = |s: &str| -> Result<String, String> {
        let bytes = base64::engine::general_purpose::STANDARD.decode(s.trim()).map_err(|e| e.to_string())?;
        String::from_utf8(bytes).map_err(|e| e.to_string())
    };
    let key = minisign_verify::PublicKey::decode(&b64(pubkey_b64)?).map_err(|e| format!("bad updater key: {e}"))?;
    let sig = minisign_verify::Signature::decode(&b64(signature_b64)?).map_err(|e| format!("bad signature: {e}"))?;
    key.verify(data, &sig, true).map_err(|_| "signature doesn't match, not installing".to_string())
}

/// (major, minor, patch, pre-release or "")
fn parse_version(v: &str) -> Option<(u64, u64, u64, String)> {
    let v = v.trim().trim_start_matches('v');
    let (core, pre) = match v.split_once('-') {
        Some((c, p)) => (c, p.to_string()),
        None => (v, String::new()),
    };
    let core = core.split('+').next()?;
    let mut it = core.split('.').map(|n| n.parse::<u64>().ok());
    let r = (it.next()??, it.next()??, it.next()??, pre);
    it.next().is_none().then_some(r)
}

/// Is `new` a later version than `cur`? A release beats its pre-releases.
pub fn is_newer(new: &str, cur: &str) -> bool {
    let (Some(a), Some(b)) = (parse_version(new), parse_version(cur)) else { return false };
    match (a.0, a.1, a.2).cmp(&(b.0, b.1, b.2)) {
        std::cmp::Ordering::Greater => true,
        std::cmp::Ordering::Less => false,
        std::cmp::Ordering::Equal => match (a.3.is_empty(), b.3.is_empty()) {
            (true, false) => true,
            (false, false) => a.3 > b.3,
            _ => false,
        },
    }
}

/// True the first time a version is announced (remembered across restarts),
/// so a scheduled check doesn't repeat the notification every start.
fn first_notice(version: &str) -> bool {
    let file = notice_file();
    if std::fs::read_to_string(&file).map(|s| s.trim() == version).unwrap_or(false) {
        return false;
    }
    let _ = std::fs::write(&file, version);
    true
}

fn notice_file() -> PathBuf {
    Path::new(&crate::log::app_data_dir()).join("update-notified.txt")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert!(is_newer("0.2.0", "0.1.0"));
        assert!(is_newer("1.0.0", "0.9.9"));
        assert!(is_newer("0.10.0", "0.9.0"));
        assert!(is_newer("v0.2.0", "0.1.9"));
        assert!(is_newer("0.2.0", "0.2.0-beta.1"));
        assert!(!is_newer("0.2.0-beta.1", "0.2.0"));
        assert!(!is_newer("0.1.0", "0.1.0"));
        assert!(!is_newer("0.1.0", "0.2.0"));
        assert!(!is_newer("garbage", "0.1.0"));
    }

    #[test]
    fn manifest() {
        let m = r#"{"version":"0.3.0","notes":"","pub_date":"2026-11-30T00:00:00Z",
            "platforms":{"windows-x86_64":{"signature":"c2ln","url":"https://github.com/SimpleAOB/Afterlight/releases/download/v0.3.0/Afterlight-Setup.exe"}}}"#;
        let r = parse_manifest(m).unwrap();
        assert_eq!(r.version, "0.3.0");
        assert_eq!(r.signature, "c2ln");
        assert!(parse_manifest(r#"{"version":"0.3.0","platforms":{}}"#).is_err());
    }
}
