//! Finding a tall (2:3) poster for a game. In order:
//! 1. an image the user picked (right-click a game tile),
//! 2. one downloaded earlier,
//! 3. Steam's own library art on this PC (no network),
//! 4. SteamGridDB, if the user added a free API key in Settings.
//!
//! Downloads are saved, so each game goes online at most once.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

pub fn dir() -> PathBuf {
    crate::ui::paths::app_data_dir().join("posters")
}

/// File-name-safe key for a game name.
pub fn key(game: &str) -> String {
    let k: String = game
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c.to_ascii_lowercase() } else { '_' })
        .collect();
    if k.is_empty() { "_".into() } else { k }
}

pub fn user_path(game: &str, ext: &str) -> PathBuf {
    dir().join(format!("{}.user.{ext}", key(game)))
}

pub fn downloaded_path(game: &str) -> PathBuf {
    dir().join(format!("{}.jpg", key(game)))
}

/// The user's own pick, whatever its extension.
pub fn user_file(game: &str) -> Option<PathBuf> {
    let prefix = format!("{}.user.", key(game));
    std::fs::read_dir(dir()).ok()?.flatten().map(|e| e.path()).find(|p| {
        p.file_name().map(|n| n.to_string_lossy().starts_with(&prefix)).unwrap_or(false)
    })
}

pub fn remove_user(game: &str) {
    while let Some(p) = user_file(game) {
        if std::fs::remove_file(&p).is_err() {
            break;
        }
    }
}

pub fn set_user(game: &str, src: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir())?;
    remove_user(game);
    let ext = src.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_else(|| "jpg".into());
    std::fs::copy(src, user_path(game, &ext)).map(|_| ())
}

/// A poster already on this PC (no network).
pub fn find_local(game: &str, steam_appid: Option<u32>) -> Option<PathBuf> {
    if let Some(p) = user_file(game) {
        return Some(p);
    }
    let d = downloaded_path(game);
    if d.exists() {
        return Some(d);
    }
    steam_appid.and_then(steam_library_art)
}

/// Steam keeps each owned game's library poster in appcache\librarycache,
/// either as <appid>_library_600x900.jpg or <appid>\...\library_600x900.jpg.
fn steam_library_art(appid: u32) -> Option<PathBuf> {
    let cache = crate::ui::paths::steam_dir()?.join("appcache").join("librarycache");
    let flat = cache.join(format!("{appid}_library_600x900.jpg"));
    if flat.exists() {
        return Some(flat);
    }
    fn walk(dir: &Path, depth: u32) -> Option<PathBuf> {
        for e in std::fs::read_dir(dir).ok()?.flatten() {
            let p = e.path();
            let name = e.file_name().to_string_lossy().to_ascii_lowercase();
            if p.is_dir() && depth > 0 {
                if let Some(f) = walk(&p, depth - 1) {
                    return Some(f);
                }
            } else if name.starts_with("library_600x900") && (name.ends_with(".jpg") || name.ends_with(".png")) {
                return Some(p);
            }
        }
        None
    }
    walk(&cache.join(appid.to_string()), 2)
}

fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Ask SteamGridDB for a 600x900 grid image and save it. Ok(None) = no match.
pub fn fetch_online(api_key: &str, game: &str, steam_appid: Option<u32>) -> Result<Option<PathBuf>, String> {
    let tls = native_tls::TlsConnector::new().map_err(|e| e.to_string())?;
    let agent = ureq::AgentBuilder::new().tls_connector(Arc::new(tls)).timeout(Duration::from_secs(15)).build();
    let auth = format!("Bearer {}", api_key.trim());
    let get = |url: &str| -> Result<serde_json::Value, String> {
        agent.get(url).set("Authorization", &auth).call().map_err(|e| e.to_string())?.into_json().map_err(|e| e.to_string())
    };
    const API: &str = "https://www.steamgriddb.com/api/v2";
    let mut grids = match steam_appid {
        Some(id) => get(&format!("{API}/grids/steam/{id}?dimensions=600x900")).ok(),
        None => None,
    };
    if grids.as_ref().and_then(|g| g["data"].as_array()).is_none_or(|a| a.is_empty()) {
        let found = get(&format!("{API}/search/autocomplete/{}", encode(game)))?;
        let Some(id) = found["data"].get(0).and_then(|g| g["id"].as_u64()) else { return Ok(None) };
        grids = Some(get(&format!("{API}/grids/game/{id}?dimensions=600x900"))?);
    }
    let Some(url) = grids.as_ref().and_then(|g| g["data"].get(0)).and_then(|g| g["url"].as_str()).map(String::from) else {
        return Ok(None);
    };
    let resp = agent.get(&url).call().map_err(|e| e.to_string())?;
    let mut bytes = Vec::new();
    resp.into_reader().take(20 << 20).read_to_end(&mut bytes).map_err(|e| e.to_string())?;
    if bytes.len() < 64 {
        return Err("The poster download was empty".into());
    }
    std::fs::create_dir_all(dir()).map_err(|e| e.to_string())?;
    // Saved as <game>.jpg whatever the format: browsers (and WIC in the old
    // window) look at the bytes, not the extension.
    let out = downloaded_path(game);
    std::fs::write(&out, &bytes).map_err(|e| e.to_string())?;
    Ok(Some(out))
}

#[cfg(test)]
mod tests {
    #[test]
    fn keys_and_encoding() {
        assert_eq!(super::key("Counter-Strike 2"), "counter-strike_2");
        assert_eq!(super::encode("Apex Legends™"), "Apex%20Legends%E2%84%A2");
    }
}
