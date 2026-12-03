//! Which encoders are in use, for Settings, and how much space shrinking has
//! saved. The tray app writes these files; the window only reads them.
//!   %LOCALAPPDATA%\Afterlight\encoders.json  {"record": "<GPU name>" | "CPU"}
//!   %LOCALAPPDATA%\Afterlight\shrink.json    {"saved_bytes": n}

use std::path::PathBuf;
use std::sync::Mutex;

use serde_json::{json, Value};

fn dir() -> PathBuf {
    crate::log::app_data_dir()
}

fn read(name: &str) -> Value {
    std::fs::read_to_string(dir().join(name)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(json!({}))
}

fn write(name: &str, v: &Value) {
    let path = dir().join(name);
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, v.to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

/// The recorder started its H.264 encoder on this GPU (None = on the CPU).
pub fn set_record(gpu: Option<&str>) {
    let mut v = read("encoders.json");
    v["record"] = json!(gpu.unwrap_or("CPU"));
    write("encoders.json", &v);
}

/// Shrinking swapped in a clip `bytes` smaller.
pub fn add_saved(bytes: u64) {
    static LOCK: Mutex<()> = Mutex::new(());
    let _g = LOCK.lock();
    let mut v = read("shrink.json");
    let total = v.get("saved_bytes").and_then(|n| n.as_u64()).unwrap_or(0) + bytes;
    v["saved_bytes"] = json!(total);
    write("shrink.json", &v);
}

pub fn saved_bytes() -> u64 {
    read("shrink.json").get("saved_bytes").and_then(|n| n.as_u64()).unwrap_or(0)
}

/// "NVIDIA GeForce RTX 4070" -> "RTX 4070"; others as they are, minus "(R)" and "(TM)".
pub fn short_gpu(name: &str) -> String {
    let mut s = name.replace("(R)", "").replace("(TM)", "").replace("®", "").replace("™", "");
    for p in ["NVIDIA GeForce ", "NVIDIA ", "AMD Radeon ", "AMD ", "Intel "] {
        if let Some(rest) = s.strip_prefix(p) {
            s = if p.starts_with("AMD Radeon") { format!("Radeon {rest}") } else { rest.to_string() };
            break;
        }
    }
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// For Settings: "H.264 on RTX 4070 · AV1 shrink on RTX 4070".
pub fn summary() -> String {
    let record = match read("encoders.json").get("record").and_then(|v| v.as_str()) {
        Some("CPU") => "H.264 on the CPU".to_string(),
        Some(gpu) => format!("H.264 on {}", short_gpu(gpu)),
        None => match crate::d3d::adapters().first() {
            Some((_, a)) => format!("H.264 on {}", short_gpu(&a.name)),
            None => "H.264".to_string(),
        },
    };
    let shrink = match crate::shrink::av1_gpu() {
        Some(a) => format!("AV1 shrink on {}", short_gpu(&a.name)),
        None => "AV1 shrink on the CPU".to_string(),
    };
    format!("{record} · {shrink}")
}

#[cfg(test)]
mod tests {
    #[test]
    fn short_names() {
        assert_eq!(super::short_gpu("NVIDIA GeForce RTX 4070"), "RTX 4070");
        assert_eq!(super::short_gpu("AMD Radeon RX 7800 XT"), "Radeon RX 7800 XT");
        assert_eq!(super::short_gpu("Intel(R) Arc(TM) A770 Graphics"), "Arc A770 Graphics");
    }
}
