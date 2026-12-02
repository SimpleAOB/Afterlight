//! "Fit to size": a re-encoded copy of a clip (or of a trim selection) that
//! stays under a file size, for sites with an upload limit (Discord 10 MB...).
//!
//! The original is never touched. Copies live in %LOCALAPPDATA%\Afterlight\sized\
//! and are listed in sized\index.json, so asking again for the same clip,
//! range and size hands back the file at once.
//!
//! Codec: H.264 (High profile) on the GPU encoder. AV1 would look a bit better
//! at the same size, but plenty of players and sites still don't play it
//! (older phones, many embeds); a copy made for sharing has to play everywhere.
//!
//! Size targeting: the bitrate is worked out from the length, minus the audio
//! (copied as is) and container overhead, and encoded at constant bitrate. If
//! the file still comes out over (or well under) the target, it is encoded
//! again with the bitrate corrected by how far off it was. Usually one pass,
//! at most four. Low budgets also lower the resolution, then the frame rate,
//! so the picture stays clean instead of turning to blocks.
//!
//! Cleanup: a copy goes when its clip is deleted or changed (trimmed in place),
//! when it hasn't been used for 14 days, and first in line, before any clip,
//! when the storage limit needs space (see `crate::storage`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Bytes per MB in the UI. Decimal, so "10 MB" is safely under limits counted either way.
pub const MB: u64 = 1_000_000;
/// Unused copies are deleted after this long.
const KEEP_UNUSED: Duration = Duration::from_secs(14 * 24 * 3600);
/// Below this the video is a smear; say so instead of making it.
const MIN_VIDEO_BPS: f64 = 150_000.0;
/// Bits per pixel per frame that still looks fine for H.264 game footage.
const GOOD_BPP: f64 = 0.04;

pub fn dir() -> PathBuf {
    crate::brand::app_data_dir().join("sized")
}

fn index_path() -> PathBuf {
    dir().join("index.json")
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Entry {
    /// File name of the clip it was made from.
    pub src: String,
    /// The clip's length when it was made; a different length means it was trimmed in place.
    pub src_duration: f64,
    pub start: f64,
    pub end: f64,
    /// Target in bytes.
    pub target: u64,
    pub bytes: u64,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Unix seconds.
    pub made: u64,
    pub used: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Index {
    /// Keyed by file name in sized\.
    #[serde(default)]
    copies: BTreeMap<String, Entry>,
}

static INDEX_LOCK: Mutex<()> = Mutex::new(());

fn load() -> Index {
    std::fs::read_to_string(index_path()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

fn save(ix: &Index) {
    let _ = std::fs::create_dir_all(dir());
    let tmp = index_path().with_extension("json.tmp");
    if let Ok(text) = serde_json::to_string_pretty(ix) {
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, index_path());
        }
    }
}

fn update<R>(f: impl FnOnce(&mut Index) -> R) -> R {
    let _g = INDEX_LOCK.lock();
    let mut ix = load();
    let r = f(&mut ix);
    save(&ix);
    r
}

fn same(a: f64, b: f64, tol: f64) -> bool {
    (a - b).abs() <= tol
}

/// A copy already made for this clip, range and size.
pub fn find(clip: &Path, clip_duration: f64, start: f64, end: f64, target: u64) -> Option<(PathBuf, Entry)> {
    let name = clip.file_name()?.to_string_lossy().into_owned();
    let hit = update(|ix| {
        let (file, e) = ix.copies.iter_mut().find(|(f, e)| {
            e.src.eq_ignore_ascii_case(&name)
                && e.target == target
                && same(e.start, start, 0.02)
                && same(e.end, end, 0.02)
                && same(e.src_duration, clip_duration, 0.3)
                && dir().join(f).is_file()
        })?;
        e.used = now();
        Some((file.clone(), e.clone()))
    })?;
    Some((dir().join(hit.0), hit.1))
}

/// A free file name in sized\ for a new copy: Clip_..._10MB.mp4, or with the
/// range, Clip_..._12-25s_10MB.mp4.
fn new_name(clip: &Path, full: bool, start: f64, end: f64, target: u64) -> String {
    let stem = clip.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "Clip".into());
    let mb = target as f64 / MB as f64;
    let mb = if mb.fract() == 0.0 { format!("{mb:.0}") } else { format!("{mb:.1}") };
    let num = |t: f64| {
        let s = format!("{t:.1}");
        s.strip_suffix(".0").map(str::to_owned).unwrap_or(s)
    };
    let range = if full { String::new() } else { format!("_{}-{}s", num(start), num(end)) };
    let base = format!("{stem}{range}_{mb}MB");
    let taken = load();
    for i in 1.. {
        let name = if i == 1 { format!("{base}.mp4") } else { format!("{base}_{i}.mp4") };
        if !taken.copies.contains_key(&name) && !dir().join(&name).exists() {
            return name;
        }
    }
    unreachable!()
}

fn remember(file: &str, e: Entry) {
    update(|ix| {
        ix.copies.insert(file.to_string(), e);
    });
}

/// Total size of all copies.
pub fn usage() -> u64 {
    load().copies.keys().filter_map(|f| std::fs::metadata(dir().join(f)).ok()).map(|m| m.len()).sum()
}

/// Copies of a clip that was renamed follow it.
pub fn renamed(old: &Path, new: &Path) {
    let (Some(o), Some(n)) = (old.file_name(), new.file_name()) else { return };
    let (o, n) = (o.to_string_lossy().into_owned(), n.to_string_lossy().into_owned());
    update(|ix| {
        for e in ix.copies.values_mut() {
            if e.src.eq_ignore_ascii_case(&o) {
                e.src = n.clone();
            }
        }
    });
}

/// Deletes the copies made from a clip whose sound changed (`src` = its file name).
pub fn forget(src: &str) {
    let gone: Vec<String> = update(|ix| {
        let drop: Vec<String> = ix.copies.iter().filter(|(_, e)| e.src.eq_ignore_ascii_case(src)).map(|(f, _)| f.clone()).collect();
        for f in &drop {
            ix.copies.remove(f);
        }
        drop
    });
    for f in &gone {
        let _ = std::fs::remove_file(dir().join(f));
    }
}

/// Deletes copies whose clip is gone or was trimmed in place, copies unused
/// for 14 days, and stray files (an encode that was quit half-way).
/// `durations` gives each clip's current length by file name (lower case);
/// None skips the "changed" check.
pub fn prune(durations: Option<&BTreeMap<String, f64>>) {
    let clips = crate::brand::clips_dir();
    let cutoff = now().saturating_sub(KEEP_UNUSED.as_secs());
    let gone: Vec<String> = update(|ix| {
        let drop: Vec<String> = ix
            .copies
            .iter()
            .filter(|(f, e)| {
                let missing = !clips.join(&e.src).is_file() || !dir().join(f).is_file();
                let changed = durations
                    .and_then(|d| d.get(&e.src.to_lowercase()))
                    .is_some_and(|d| *d > 0.0 && !same(*d, e.src_duration, 0.3));
                missing || changed || e.used < cutoff
            })
            .map(|(f, _)| f.clone())
            .collect();
        for f in &drop {
            ix.copies.remove(f);
        }
        drop
    });
    for f in &gone {
        let _ = std::fs::remove_file(dir().join(f));
    }
    // Files the index doesn't know: leftovers of an encode that didn't finish.
    let known = load();
    if let Ok(rd) = std::fs::read_dir(dir()) {
        for p in rd.flatten().map(|e| e.path()) {
            let Some(name) = p.file_name().map(|n| n.to_string_lossy().into_owned()) else { continue };
            if name.ends_with(".mp4") && !known.copies.contains_key(&name) && !busy(&p) {
                let _ = std::fs::remove_file(&p);
            }
        }
    }
}

/// A file being written right now (by an encode in progress).
fn busy(p: &Path) -> bool {
    std::fs::metadata(p)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .is_some_and(|age| age < Duration::from_secs(120))
}

/// Deletes least recently used copies until at least `need` bytes are freed
/// (for the storage limit). Returns the bytes freed.
pub fn evict(need: u64) -> u64 {
    if need == 0 {
        return 0;
    }
    let files: Vec<(String, u64)> = update(|ix| {
        let mut all: Vec<(String, u64)> = ix.copies.iter().map(|(f, e)| (f.clone(), e.used)).collect();
        all.sort_by_key(|(_, used)| *used);
        let mut freed = 0;
        let mut out = Vec::new();
        for (f, _) in all {
            if freed >= need {
                break;
            }
            let size = std::fs::metadata(dir().join(&f)).map(|m| m.len()).unwrap_or(0);
            freed += size;
            ix.copies.remove(&f);
            out.push((f, size));
        }
        out
    });
    let mut freed = 0;
    for (f, size) in files {
        if std::fs::remove_file(dir().join(&f)).is_ok() {
            freed += size;
        }
    }
    freed
}

// ---------------------------------------------------------------- planning

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct Plan {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Video bits per second.
    pub video_bps: f64,
}

/// What the source looks like, for planning.
#[derive(Clone, Copy, Debug)]
pub struct Source {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Audio bytes per second (copied as is).
    pub audio_bytes_per_sec: f64,
    /// Video bits per second of the source.
    pub video_bps: f64,
    pub av1: bool,
}

fn even(x: f64) -> u32 {
    ((x / 2.0).round() as u32 * 2).max(2)
}

/// The video bitrate that lands the file at `target` bytes for `secs` seconds.
pub fn video_budget(target: u64, secs: f64, audio_bytes_per_sec: f64) -> f64 {
    // A little under the target, and MP4 overhead (~1.5% plus headers).
    let total = target as f64 * 0.96 - 40_000.0;
    let audio = audio_bytes_per_sec * secs;
    ((total / 1.015 - audio) * 8.0 / secs.max(0.1)).max(0.0)
}

/// Picks resolution and frame rate for a video bitrate: the largest picture
/// that still gets enough bits, keeping 60 fps down to 720p before halving it.
pub fn plan(src: &Source, video_bps: f64) -> Result<Plan, String> {
    if video_bps < MIN_VIDEO_BPS {
        return Err("Too long for that size. Trim it or pick a bigger size.".into());
    }
    // No point spending more than the source has (AV1 sources need ~2x in H.264).
    let cap = (src.video_bps * if src.av1 { 2.2 } else { 1.0 }).clamp(2_000_000.0, 80_000_000.0);
    let video_bps = video_bps.min(cap);
    let (w, h) = (src.width.max(2), src.height.max(2));
    let fps0 = src.fps.clamp(1, 60);
    let mut heights: Vec<u32> = vec![h];
    heights.extend([2160u32, 1440, 1080, 720, 540, 480, 360].into_iter().filter(|x| *x < h));
    let mut rates = vec![fps0];
    if fps0 > 40 {
        rates.push(30);
    }
    let fits = |hh: u32, f: u32| {
        let ww = even(w as f64 * hh as f64 / h as f64);
        video_bps / (ww as f64 * hh as f64 * f as f64) >= GOOD_BPP
    };
    for (i, &f) in rates.iter().enumerate() {
        // Full frame rate only while it can stay at 720p or more.
        let floor = if i + 1 < rates.len() { 720.min(h) } else { 0 };
        if let Some(&hh) = heights.iter().find(|&&hh| hh >= floor && fits(hh, f)) {
            return Ok(Plan { width: even(w as f64 * hh as f64 / h as f64), height: even(hh as f64), fps: f, video_bps });
        }
    }
    let hh = *heights.last().unwrap();
    Ok(Plan { width: even(w as f64 * hh as f64 / h as f64), height: even(hh as f64), fps: *rates.last().unwrap(), video_bps })
}

// ---------------------------------------------------------------- making

/// Reads what `plan` needs from the clip. Needs Media Foundation started.
pub fn source(clip: &Path) -> Result<Source, String> {
    encode::source(clip).map_err(|e| format!("Couldn't read the clip: {}", e.message()))
}

static BUSY: Mutex<()> = Mutex::new(());
static CANCEL: AtomicBool = AtomicBool::new(false);

pub fn cancel() {
    CANCEL.store(true, Ordering::SeqCst);
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Made {
    pub path: PathBuf,
    pub bytes: u64,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Came from the cache (or the clip already fit).
    pub instant: bool,
    /// The clip itself is already under the size; `path` is the clip.
    pub original: bool,
}

pub struct Request<'a> {
    pub clip: &'a Path,
    pub clip_duration: f64,
    pub clip_size: u64,
    pub start: f64,
    pub end: f64,
    pub target: u64,
}

/// Makes (or finds) the copy. `progress(fraction, pass)` is called while encoding.
/// Must run on a thread with COM and Media Foundation started.
pub fn make(req: &Request, progress: &dyn Fn(f64, u32)) -> Result<Made, String> {
    let full = req.start <= 0.05 && req.end >= req.clip_duration - 0.05;
    let (start, end) = if full { (0.0, req.clip_duration) } else { (req.start.max(0.0), req.end.min(req.clip_duration)) };
    if end - start < 0.3 {
        return Err("Selection too short".into());
    }
    if full && req.clip_size <= req.target {
        return Ok(Made { path: req.clip.to_path_buf(), bytes: req.clip_size, width: 0, height: 0, fps: 0, instant: true, original: true });
    }
    if let Some((path, e)) = find(req.clip, req.clip_duration, start, end, req.target) {
        return Ok(Made { path, bytes: e.bytes, width: e.width, height: e.height, fps: e.fps, instant: true, original: false });
    }
    let Ok(_one) = BUSY.try_lock() else { return Err("Already making one".into()) };
    CANCEL.store(false, Ordering::SeqCst);

    let src = source(req.clip)?;
    let secs = end - start;
    let mut bps = video_budget(req.target, secs, src.audio_bytes_per_sec);
    let first = plan(&src, bps)?;
    std::fs::create_dir_all(dir()).map_err(|e| e.to_string())?;
    let name = new_name(req.clip, full, start, end, req.target);
    let out = dir().join(&name);
    let tmp = out.with_extension("part.mp4");

    let mut best: Option<u64> = None;
    let mut pass = 0u32;
    let result = loop {
        pass += 1;
        let p = Plan { video_bps: bps, ..first };
        if let Err(e) = encode::run(req.clip, &tmp, start, end, &p, &|f| progress(f, pass), &CANCEL) {
            let _ = std::fs::remove_file(&tmp);
            break Err(if CANCEL.load(Ordering::SeqCst) { "Cancelled".to_string() } else { format!("Encode failed: {}", e.message()) });
        }
        let size = std::fs::metadata(&tmp).map(|m| m.len()).unwrap_or(u64::MAX);
        crate::ui::paths::log(&format!(
            "Fit to size: {} pass {pass} at {:.2} Mbps ({}x{} {} fps) -> {:.2} MB (target {:.1} MB)",
            req.clip.display(),
            bps / 1e6,
            p.width,
            p.height,
            p.fps,
            size as f64 / MB as f64,
            req.target as f64 / MB as f64
        ));
        let under = size <= req.target;
        if under && best.map_or(true, |b| size > b) {
            let _ = std::fs::remove_file(&out);
            if std::fs::rename(&tmp, &out).is_err() {
                break Err("Couldn't save the copy".into());
            }
            best = Some(size);
        }
        // Close enough, or out of tries.
        let good = under && size as f64 >= req.target as f64 * 0.85;
        if good || pass >= 4 || (under && pass >= 2) {
            break best.ok_or_else(|| "Couldn't get it that small. Trim it or pick a bigger size.".to_string());
        }
        // Correct the video bitrate by how far off the video part was.
        let audio = src.audio_bytes_per_sec * secs;
        let want = req.target as f64 * 0.95 - audio;
        let got = (size as f64 - audio).max(1.0);
        let scale = (want / got).clamp(0.4, 1.35);
        let next = bps * scale;
        if next < MIN_VIDEO_BPS || (under && next <= bps) {
            break best.ok_or_else(|| "Couldn't get it that small. Trim it or pick a bigger size.".to_string());
        }
        bps = next;
    };
    let _ = std::fs::remove_file(&tmp);
    let bytes = result?;
    let t = now();
    remember(
        &name,
        Entry {
            src: req.clip.file_name().unwrap_or_default().to_string_lossy().into_owned(),
            src_duration: req.clip_duration,
            start,
            end,
            target: req.target,
            bytes,
            width: first.width,
            height: first.height,
            fps: first.fps,
            made: t,
            used: t,
        },
    );
    Ok(Made { path: out, bytes, width: first.width, height: first.height, fps: first.fps, instant: false, original: false })
}

/// `Afterlight.exe --fit-test <clip> <MB> [start end]`: makes a copy and writes
/// the outcome to log.txt (and fit-test.txt in AppData). For trying it without the window.
pub fn test_cli(args: &[String]) {
    let out = |msg: String| {
        crate::ui::paths::log(&msg);
        let _ = std::fs::write(crate::brand::app_data_dir().join("fit-test.txt"), &msg);
    };
    let (Some(clip), Some(mb)) = (args.first(), args.get(1).and_then(|m| m.parse::<f64>().ok())) else {
        out("usage: --fit-test <clip> <MB> [start end]".into());
        return;
    };
    let clip = PathBuf::from(clip);
    let size = std::fs::metadata(&clip).map(|m| m.len()).unwrap_or(0);
    let c2 = clip.clone();
    let start = args.get(2).and_then(|v| v.parse().ok());
    let end = args.get(3).and_then(|v| v.parse().ok());
    let r = crate::ui::media::with_mf(move || {
        let dur = crate::ui::media::probe(&c2).map_err(|e| e.to_string())?.duration;
        let req = Request { clip: &c2, clip_duration: dur, clip_size: size, start: start.unwrap_or(0.0), end: end.unwrap_or(dur), target: (mb * MB as f64) as u64 };
        let t0 = std::time::Instant::now();
        make(&req, &|_, _| {}).map(|m| (m, t0.elapsed().as_secs_f64()))
    });
    out(match r {
        Ok((m, secs)) => format!(
            "Fit test OK: {} -> {} ({:.2} MB, {}x{} {} fps, instant {}, original {}) in {secs:.1} s",
            clip.display(),
            m.path.display(),
            m.bytes as f64 / MB as f64,
            m.width,
            m.height,
            m.fps,
            m.instant,
            m.original
        ),
        Err(e) => format!("Fit test FAILED for {}: {e}", clip.display()),
    });
}

mod encode {
    //! Decode (GPU), scale (GPU video processor), drop frames for a lower
    //! frame rate, encode H.264 CBR (NVENC), copy the audio.

    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};

    use windows::core::{Result, GUID, HSTRING};
    use windows::Win32::Foundation::E_FAIL;
    use windows::Win32::Media::MediaFoundation::*;
    use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;

    use super::{Plan, Source};

    const HNS: f64 = 10_000_000.0;
    const FIRST_VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    const ALL_STREAMS: u32 = MF_SOURCE_READER_ALL_STREAMS.0 as u32;
    const ANY_STREAM: u32 = MF_SOURCE_READER_ANY_STREAM.0 as u32;
    const MEDIASOURCE: u32 = MF_SOURCE_READER_MEDIASOURCE.0 as u32;

    fn fail(msg: &str) -> windows::core::Error {
        windows::core::Error::new(E_FAIL, msg)
    }

    fn unpack(v: u64) -> (u32, u32) {
        ((v >> 32) as u32, v as u32)
    }

    fn pack(a: u32, b: u32) -> u64 {
        ((a as u64) << 32) | b as u64
    }

    pub fn source(path: &Path) -> Result<Source> {
        unsafe {
            let r = MFCreateSourceReaderFromURL(&HSTRING::from(path.as_os_str()), None)?;
            let v = r.GetNativeMediaType(FIRST_VIDEO, 0)?;
            let (width, height) = unpack(v.GetUINT64(&MF_MT_FRAME_SIZE)?);
            let (n, d) = unpack(v.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or(pack(60, 1)));
            let fps = if d > 0 { (n as f64 / d as f64).round() as u32 } else { 60 };
            let av1 = v.GetGUID(&MF_MT_SUBTYPE)? == MFVideoFormat_AV1;
            let dur = r.GetPresentationAttribute(MEDIASOURCE, &MF_PD_DURATION)?;
            let secs = (u64::try_from(&dur).unwrap_or(0) as f64 / HNS).max(0.1);
            let mut audio_bytes_per_sec = 0.0;
            let mut i = 0u32;
            while let Ok(t) = r.GetNativeMediaType(i, 0) {
                // Only the first audio track (the mix) goes into the copy.
                if t.GetGUID(&MF_MT_MAJOR_TYPE)? == MFMediaType_Audio && audio_bytes_per_sec == 0.0 {
                    audio_bytes_per_sec = t.GetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND).unwrap_or(24_000) as f64;
                }
                i += 1;
            }
            let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0) as f64;
            let video_bps = v
                .GetUINT32(&MF_MT_AVG_BITRATE)
                .ok()
                .filter(|b| *b > 0)
                .map(|b| b as f64)
                .unwrap_or(((size - audio_bytes_per_sec * secs) * 8.0 / secs).max(1_000_000.0));
            Ok(Source { width, height, fps: fps.max(1), audio_bytes_per_sec, video_bps, av1 })
        }
    }

    fn attrs(n: u32) -> Result<IMFAttributes> {
        unsafe {
            let mut a = None;
            MFCreateAttributes(&mut a, n)?;
            a.ok_or_else(|| fail("no attributes"))
        }
    }

    /// Encoder settings, from most to least wanted; the first one the encoder takes is used.
    fn encoder_params(p: &Plan) -> Vec<Option<IMFAttributes>> {
        let bps = p.video_bps as u32;
        let full = || -> Result<IMFAttributes> {
            let a = attrs(4)?;
            unsafe {
                a.SetUINT32(&CODECAPI_AVEncCommonRateControlMode, eAVEncCommonRateControlMode_CBR.0 as u32)?;
                a.SetUINT32(&CODECAPI_AVEncCommonMeanBitRate, bps)?;
                a.SetUINT32(&CODECAPI_AVEncMPVGOPSize, p.fps * 2)?;
                a.SetUINT32(&CODECAPI_AVEncCommonQualityVsSpeed, 100)?;
            }
            Ok(a)
        };
        let basic = || -> Result<IMFAttributes> {
            let a = attrs(2)?;
            unsafe {
                a.SetUINT32(&CODECAPI_AVEncCommonRateControlMode, eAVEncCommonRateControlMode_CBR.0 as u32)?;
                a.SetUINT32(&CODECAPI_AVEncCommonMeanBitRate, bps)?;
            }
            Ok(a)
        };
        vec![full().ok(), basic().ok(), None]
    }

    pub fn run(src: &Path, dst: &Path, start: f64, end: f64, p: &Plan, progress: &dyn Fn(f64), cancel: &AtomicBool) -> Result<()> {
        unsafe {
            let dev = crate::d3d::create_device()?;
            let mut token = 0u32;
            let mut manager = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.ok_or_else(|| fail("no device manager"))?;
            manager.ResetDevice(&dev.device, token)?;

            let ra = attrs(3)?;
            ra.SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, &manager)?;
            ra.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)?;
            ra.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
            let r = MFCreateSourceReaderFromURL(&HSTRING::from(src.as_os_str()), &ra)?;

            let native = r.GetNativeMediaType(FIRST_VIDEO, 0)?;
            let src_rate = native.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or(pack(60, 1));

            // Decoded NV12 at the planned size; the reader's video processor scales on the GPU.
            let nv12 = MFCreateMediaType()?;
            nv12.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            nv12.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            nv12.SetUINT64(&MF_MT_FRAME_SIZE, pack(p.width, p.height))?;
            nv12.SetUINT64(&MF_MT_FRAME_RATE, src_rate)?;
            nv12.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
            nv12.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            r.SetCurrentMediaType(FIRST_VIDEO, None, &nv12)?;
            let decoded = r.GetCurrentMediaType(FIRST_VIDEO)?;
            let (dw, dh) = unpack(decoded.GetUINT64(&MF_MT_FRAME_SIZE)?);
            if (dw, dh) != (p.width, p.height) {
                return Err(fail("the video couldn't be scaled"));
            }
            // What the encoder gets: the decoded frames at the output frame rate.
            let input = MFCreateMediaType()?;
            decoded.CopyAllItems(&input)?;
            input.SetUINT64(&MF_MT_FRAME_RATE, pack(p.fps, 1))?;

            let wa = attrs(4)?;
            wa.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4)?;
            wa.SetUnknown(&MF_SINK_WRITER_D3D_MANAGER, &manager)?;
            wa.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
            let _ = wa.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1);
            let wr = MFCreateSinkWriterFromURL(&HSTRING::from(dst.as_os_str()), None, &wa)?;

            // (writer stream, is video) for each reader stream.
            let mut map: Vec<Option<(u32, bool)>> = Vec::new();
            let mut i = 0u32;
            let mix = crate::ui::media::file_audio_streams(src, &r).first().copied();
            while let Ok(t) = r.GetNativeMediaType(i, 0) {
                let major = t.GetGUID(&MF_MT_MAJOR_TYPE)?;
                if major == MFMediaType_Video && map.iter().all(|m| !matches!(m, Some((_, true)))) {
                    let h264 = MFCreateMediaType()?;
                    h264.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                    h264.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
                    h264.SetUINT32(&MF_MT_AVG_BITRATE, p.video_bps as u32)?;
                    h264.SetUINT64(&MF_MT_FRAME_SIZE, pack(p.width, p.height))?;
                    h264.SetUINT64(&MF_MT_FRAME_RATE, pack(p.fps, 1))?;
                    h264.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
                    h264.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                    h264.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
                    let idx = wr.AddStream(&h264)?;
                    let mut last = Err(fail("no encoder settings"));
                    for params in encoder_params(p) {
                        last = wr.SetInputMediaType(idx, &input, params.as_ref());
                        if last.is_ok() {
                            break;
                        }
                    }
                    last?;
                    map.push(Some((idx, true)));
                } else if major == MFMediaType_Audio && Some(i) == mix {
                    // The mix only: the separate system/mic/voice chat tracks
                    // would cost size, and sites play the first track anyway.
                    let idx = wr.AddStream(&t)?;
                    wr.SetInputMediaType(idx, &t, None)?;
                    map.push(Some((idx, false)));
                } else {
                    map.push(None);
                }
                i += 1;
            }
            r.SetStreamSelection(ALL_STREAMS, false)?;
            for (i, m) in map.iter().enumerate() {
                if m.is_some() {
                    r.SetStreamSelection(i as u32, true)?;
                }
            }
            if start > 0.0 {
                r.SetCurrentPosition(&GUID::zeroed(), &PROPVARIANT::from((start * HNS) as i64))?;
            }
            wr.BeginWriting()?;

            let (s0, s1) = ((start * HNS) as i64, (end * HNS) as i64);
            let frame = HNS / p.fps as f64;
            let mut done = vec![false; map.len()];
            for (i, m) in map.iter().enumerate() {
                done[i] = m.is_none();
            }
            let mut last_frame: i64 = -1;
            let mut wrote_video = false;
            while done.iter().any(|d| !d) {
                if cancel.load(Ordering::SeqCst) {
                    return Err(fail("cancelled"));
                }
                let mut stream = 0u32;
                let mut flags = 0u32;
                let mut ts = 0i64;
                let mut sample: Option<IMFSample> = None;
                r.ReadSample(ANY_STREAM, 0, Some(&mut stream), Some(&mut flags), Some(&mut ts), Some(&mut sample))?;
                let si = stream as usize;
                if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                    if let Some(d) = done.get_mut(si) {
                        *d = true;
                    }
                }
                let (Some(s), Some(Some((idx, is_video)))) = (sample, map.get(si)) else { continue };
                if done[si] {
                    continue;
                }
                if ts >= s1 {
                    done[si] = true;
                    // Stop decoding video past the end.
                    let _ = r.SetStreamSelection(stream, false);
                    continue;
                }
                if *is_video {
                    let t = (ts - s0) as f64;
                    // Frames before the start (decoded from the keyframe before it).
                    if t < -frame / 2.0 {
                        continue;
                    }
                    // Lower frame rate: keep the first frame in each output slot.
                    let n = (t / frame).round().max(0.0) as i64;
                    if n <= last_frame {
                        continue;
                    }
                    last_frame = n;
                    s.SetSampleTime((n as f64 * frame) as i64)?;
                    s.SetSampleDuration(frame as i64)?;
                    if !wrote_video {
                        s.SetUINT32(&MFSampleExtension_Discontinuity, 1)?;
                        wrote_video = true;
                    }
                    wr.WriteSample(*idx, &s)?;
                    progress(((t / HNS) / (end - start)).clamp(0.0, 1.0));
                } else {
                    if ts < s0 {
                        continue;
                    }
                    s.SetSampleTime(ts - s0)?;
                    wr.WriteSample(*idx, &s)?;
                }
            }
            if !wrote_video {
                return Err(fail("no video in that range"));
            }
            wr.Finalize()?;
            progress(1.0);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn src(w: u32, h: u32, fps: u32) -> Source {
        Source { width: w, height: h, fps, audio_bytes_per_sec: 24_000.0, video_bps: 60_000_000.0, av1: false }
    }

    #[test]
    fn discord_10mb_30s_4k60_goes_720p60() {
        let bps = video_budget(10 * MB, 30.0, 24_000.0);
        assert!(bps > 2_000_000.0 && bps < 2_600_000.0, "{bps}");
        let p = plan(&src(3840, 2160, 60), bps).unwrap();
        assert_eq!((p.width, p.height, p.fps), (1280, 720, 60));
    }

    #[test]
    fn longer_clip_drops_to_30fps() {
        let bps = video_budget(10 * MB, 60.0, 24_000.0);
        let p = plan(&src(3840, 2160, 60), bps).unwrap();
        assert_eq!(p.fps, 30);
        assert!(p.height <= 720);
    }

    #[test]
    fn big_budget_keeps_more() {
        let bps = video_budget(50 * MB, 30.0, 24_000.0);
        let p = plan(&src(3840, 2160, 60), bps).unwrap();
        assert_eq!((p.height, p.fps), (1440, 60));
        let p = plan(&src(2560, 1440, 60), video_budget(100 * MB, 30.0, 24_000.0)).unwrap();
        assert_eq!((p.width, p.height, p.fps), (2560, 1440, 60));
    }

    #[test]
    fn too_small_is_refused() {
        assert!(plan(&src(1920, 1080, 60), video_budget(MB, 120.0, 24_000.0)).is_err());
    }

    #[test]
    fn never_more_than_the_source() {
        let s = Source { video_bps: 8_000_000.0, ..src(1920, 1080, 60) };
        let p = plan(&s, 40_000_000.0).unwrap();
        assert_eq!(p.video_bps, 8_000_000.0);
        assert_eq!((p.width, p.height), (1920, 1080));
    }
}
