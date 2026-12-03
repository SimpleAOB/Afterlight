//! Shrinks saved clips: re-encodes the H.264 video to AV1 on the GPU's own
//! encoder (NVENC on RTX 40, AMF on RX 7000, Arc...), copies the audio as is,
//! and swaps the smaller file in under the same name. About half the size at
//! the same look.
//!
//! GPUs without a hardware AV1 encoder: off by default. If turned on, the
//! video is encoded on the CPU with rav1e instead (much slower), on half the
//! cores at background priority.
//!
//! It runs on one background thread at background priority (low CPU and disk
//! priority, lowest GPU thread priority). Decoding uses the GPU's video
//! decoder and encoding its video encoder, which games don't use, so a game
//! running at the same time hardly notices. New clips are queued as soon as
//! they are saved; older H.264 clips are picked up a minute after start.
//!
//! Safety: the original goes to the Recycle Bin only after the AV1 file was
//! written, is smaller, and has the same length. Any failure leaves the
//! original untouched and is remembered in clips.json, so it isn't retried.
//!
//! The swap waits while the clip is open in the window's player or trim view
//! (see `crate::viewing`) or locked by another app: the finished AV1 file is
//! kept and swapped in a few seconds after the clip is closed. Swapping it
//! while the player streams the file would hand the player AV1 bytes at H.264
//! offsets, which stalls the player until the window restarts.
//!
//! On/off: "shrink_av1" in settings.json (default on) with a hardware AV1
//! encoder, "shrink_av1_cpu" (default off) without one.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::OnceLock;
use std::time::Duration;

use windows::core::{Interface, Result, HSTRING};
use windows::Win32::Foundation::E_FAIL;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN};

pub(crate) const HNS: f64 = 10_000_000.0;
pub(crate) const FIRST_VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
pub(crate) const ALL_STREAMS: u32 = MF_SOURCE_READER_ALL_STREAMS.0 as u32;
pub(crate) const ANY_STREAM: u32 = MF_SOURCE_READER_ANY_STREAM.0 as u32;
pub(crate) const MEDIASOURCE: u32 = MF_SOURCE_READER_MEDIASOURCE.0 as u32;

/// AV1 bitrate as a share of the H.264 one. AV1 at ~45% looks about the same.
pub(crate) const BITRATE_SHARE: f64 = 0.45;
pub(crate) const MIN_BITRATE: u32 = 6_000_000;

static QUEUE: OnceLock<Sender<PathBuf>> = OnceLock::new();

/// A finished AV1 file waiting for its clip to be closed.
struct Pending {
    src: PathBuf,
    tmp: PathBuf,
    before: u64,
    /// The clip's modified time when the encode started: it changes when the
    /// clip's sound is changed in the player meanwhile.
    mtime: Option<std::time::SystemTime>,
    after: u64,
    secs: f64,
}

/// Start the worker. Call once at startup.
pub fn start() {
    let (tx, rx) = channel();
    if QUEUE.set(tx).is_err() {
        return;
    }
    let _ = std::thread::Builder::new().name("shrink-av1".into()).spawn(move || worker(rx));
}

/// Queue a clip that was just saved.
pub fn enqueue(path: &Path) {
    if let Some(q) = QUEUE.get() {
        let _ = q.send(path.to_path_buf());
    }
}

fn enabled() -> bool {
    let path = crate::log::app_data_dir().join("settings.json");
    let (key, default) = if has_hardware_av1() { ("shrink_av1", true) } else { ("shrink_av1_cpu", false) };
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| v.get(key).and_then(|b| b.as_bool()))
        .unwrap_or(default)
}

/// clips.json remembers clips that are done or failed: "shrink": "av1" | "kept: ..." | "failed: ...".
fn mark(path: &Path, value: &str) {
    let mut meta = crate::sidecar::read(path).unwrap_or_default();
    meta.extra.insert("shrink".into(), serde_json::Value::String(value.into()));
    let _ = crate::sidecar::write(path, &meta);
}

fn already_handled(path: &Path) -> bool {
    crate::sidecar::read(path).is_some_and(|m| m.extra.contains_key("shrink"))
}

fn worker(rx: Receiver<PathBuf>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        // Lowers this thread's CPU and disk priority below normal apps (games included).
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN);
    }
    if has_hardware_av1() {
        crate::log!("Shrink: AV1 hardware encoder found; saved clips will be re-encoded in the background");
    } else {
        crate::log!("Shrink: no hardware AV1 encoder; clips are shrunk on the CPU only if turned on in Settings");
    }
    clean_leftovers();
    let mut pending: Vec<Pending> = Vec::new();
    let mut backlog_at = std::time::Instant::now() + Duration::from_secs(60);
    let mut paused = false;
    loop {
        retry_swaps(&mut pending);
        // CPU shrinking waits while a game runs; catch up soon after it closes.
        if !has_hardware_av1() {
            let game = crate::shrink_cpu::game_running();
            if paused && !game {
                backlog_at = std::time::Instant::now() + Duration::from_secs(30);
            }
            paused = game;
        }
        // New clips first; the folder is checked for older H.264 clips every 10 minutes.
        let next = match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(p) => Some(p),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
            Err(_) => return,
        };
        let todo: Vec<PathBuf> = match next {
            Some(p) => vec![p],
            None if std::time::Instant::now() >= backlog_at => {
                backlog_at = std::time::Instant::now() + Duration::from_secs(600);
                backlog()
            }
            None => continue,
        };
        for path in todo {
            if !enabled() || already_handled(&path) || !path.exists() {
                continue;
            }
            if pending.iter().any(|p| p.src == path) {
                continue;
            }
            // Give the UI a moment if it just opened this clip, and let the save settle.
            std::thread::sleep(Duration::from_secs(2));
            pending.extend(shrink_one(&path));
            retry_swaps(&mut pending);
            // Take a pass at new clips between backlog items.
            while let Ok(p) = rx.try_recv() {
                if enabled() && !already_handled(&p) && p.exists() && !pending.iter().any(|x| x.src == p) {
                    pending.extend(shrink_one(&p));
                }
            }
        }
    }
}

/// H.264 clips in the clips folder, newest first.
fn backlog() -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(crate::clip_writer::clips_dir()) else { return Vec::new() };
    let mut v: Vec<(std::time::SystemTime, PathBuf)> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("mp4")))
        .filter(|p| !p.to_string_lossy().contains(".av1-tmp") && !p.to_string_lossy().contains(".crop-tmp") && !p.to_string_lossy().contains(".h264-old"))
        .filter_map(|p| Some((std::fs::metadata(&p).ok()?.modified().ok()?, p)))
        .collect();
    v.sort_by(|a, b| b.0.cmp(&a.0));
    v.into_iter().map(|(_, p)| p).filter(|p| !already_handled(p)).collect()
}

/// Re-encodes one clip. Returns the finished file when it can't be swapped in yet.
fn shrink_one(src: &Path) -> Option<Pending> {
    let tmp = src.with_extension("av1-tmp.mp4");
    let t0 = std::time::Instant::now();
    let before = std::fs::metadata(src).map(|m| m.len()).unwrap_or(0);
    let mtime = std::fs::metadata(src).and_then(|m| m.modified()).ok();
    let result = if has_hardware_av1() {
        transcode(src, &tmp)
    } else {
        if crate::shrink_cpu::game_running() {
            // Left unmarked: picked up again once the game is closed.
            return None;
        }
        crate::shrink_cpu::transcode(src, &tmp)
    };
    match result {
        Err(_) if !has_hardware_av1() && crate::shrink_cpu::game_running() => {
            let _ = std::fs::remove_file(&tmp);
            crate::log!("Shrink: paused {} for a game; it's done again later", src.display());
        }
        Ok(Outcome::AlreadyAv1) => mark(src, "av1"),
        Ok(Outcome::Done { src_secs, out_secs }) => {
            let after = std::fs::metadata(&tmp).map(|m| m.len()).unwrap_or(u64::MAX);
            if (out_secs - src_secs).abs() > 0.5 {
                let _ = std::fs::remove_file(&tmp);
                crate::log!("Shrink: {} came out {out_secs:.2} s instead of {src_secs:.2} s; kept the original", src.display());
                mark(src, "failed: length mismatch");
            } else if after >= before {
                let _ = std::fs::remove_file(&tmp);
                mark(src, "kept: AV1 was not smaller");
            } else {
                let reference = crate::mp4meta::audio_sample_sizes(src).ok();
                if let Err(e) = crate::mp4meta::label_audio(&tmp, &crate::tracks::NAMES, reference.as_deref()) {
                    crate::log!("Shrink: couldn't label the audio tracks: {e}");
                }
                let p = Pending { src: src.to_path_buf(), tmp, before, mtime, after, secs: t0.elapsed().as_secs_f64() };
                if crate::viewing::is_open(src) {
                    crate::log!("Shrink: {} is open; swapping in the AV1 file once it's closed", src.display());
                    return Some(p);
                }
                return try_swap(p);
            }
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            crate::log!("Shrink: {} failed: {e}", src.display());
            mark(src, &format!("failed: {e}"));
        }
    }
    None
}

/// The clip is still the file the AV1 copy was made from.
fn unchanged(p: &Pending) -> bool {
    std::fs::metadata(&p.src).is_ok_and(|m| m.len() == p.before && m.modified().ok() == p.mtime)
}

/// Swaps in a finished AV1 file. Gives it back if the clip is still in use.
fn try_swap(p: Pending) -> Option<Pending> {
    if p.src.exists() && !unchanged(&p) {
        // Changed meanwhile (new sound): encode it again from the new file.
        let _ = std::fs::remove_file(&p.tmp);
        crate::log!("Shrink: {} changed while it was encoded; starting over", p.src.display());
        enqueue(&p.src);
        return None;
    }
    match swap(&p.src, &p.tmp) {
        Ok(()) => {
            crate::log!(
                "Shrink: {} {:.0} MB -> {:.0} MB in {:.1} s",
                p.src.display(),
                p.before as f64 / 1048576.0,
                p.after as f64 / 1048576.0,
                p.secs
            );
            mark(&p.src, "av1");
            crate::encoders::add_saved(p.before.saturating_sub(p.after));
            None
        }
        // Sharing violation / access denied: another app has it open. Try again shortly.
        Err(e) if matches!(e.raw_os_error(), Some(32) | Some(5)) => {
            crate::log!("Shrink: {} is in use ({e}); will swap it in once it's closed", p.src.display());
            Some(p)
        }
        Err(e) => {
            let _ = std::fs::remove_file(&p.tmp);
            crate::log!("Shrink: couldn't replace {}: {e}", p.src.display());
            None
        }
    }
}

/// Swaps in finished files whose clips were closed. Drops ones whose clip
/// was deleted or renamed meanwhile (a renamed clip is picked up again later).
fn retry_swaps(pending: &mut Vec<Pending>) {
    let mut keep = Vec::new();
    for p in pending.drain(..) {
        if !p.src.exists() || !p.tmp.exists() {
            let _ = std::fs::remove_file(&p.tmp);
            continue;
        }
        if crate::viewing::is_open(&p.src) {
            keep.push(p);
            continue;
        }
        let was = p.src.clone();
        if let Some(p) = try_swap(p) {
            keep.push(p);
        } else {
            crate::log!("Shrink: swapped in {} after it was closed", was.display());
        }
    }
    *pending = keep;
}

/// Work files from a run that was quit mid-way. The clip itself was never
/// marked done, so it is simply encoded again.
fn clean_leftovers() {
    let Ok(rd) = std::fs::read_dir(crate::clip_writer::clips_dir()) else { return };
    for p in rd.flatten().map(|e| e.path()) {
        let name = p.to_string_lossy().to_lowercase();
        if name.ends_with(".av1-tmp.mp4") {
            let _ = std::fs::remove_file(&p);
        } else if name.ends_with(".h264-old.mp4") {
            // The swap got as far as moving the original aside: finish it or undo it.
            let clip = PathBuf::from(&*p.to_string_lossy().replace(".h264-old.mp4", ".mp4"));
            if clip.exists() {
                let _ = recycle(&p);
            } else {
                let _ = std::fs::rename(&p, &clip);
            }
        }
    }
}

/// Original to the Recycle Bin, AV1 file takes its name.
fn swap(src: &Path, tmp: &Path) -> std::io::Result<()> {
    // Move the original aside first, so a failure can be undone.
    let aside = src.with_extension("h264-old.mp4");
    std::fs::rename(src, &aside)?;
    if let Err(e) = std::fs::rename(tmp, src) {
        let _ = std::fs::rename(&aside, src);
        return Err(e);
    }
    if let Err(e) = recycle(&aside) {
        crate::log!("Shrink: couldn't recycle {}: {e}; deleting it", aside.display());
        let _ = std::fs::remove_file(&aside);
    }
    Ok(())
}

fn recycle(path: &Path) -> std::result::Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::UI::Shell::*;
    let mut list: Vec<u16> = path.as_os_str().encode_wide().collect();
    list.extend([0, 0]);
    let mut op = SHFILEOPSTRUCTW {
        wFunc: FO_DELETE,
        pFrom: PCWSTR(list.as_ptr()),
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI).0 as u16,
        ..Default::default()
    };
    let r = unsafe { SHFileOperationW(&mut op) };
    if r != 0 || op.fAnyOperationsAborted.as_bool() {
        return Err(format!("code {r}"));
    }
    Ok(())
}

/// Is there a hardware AV1 encoder (checked once)? Safe to call from any thread.
pub fn has_hardware_av1() -> bool {
    av1_gpu().is_some()
}

/// The strongest GPU with a hardware AV1 encoder (checked once).
pub fn av1_gpu() -> Option<crate::d3d::AdapterInfo> {
    static GPU: OnceLock<Option<crate::d3d::AdapterInfo>> = OnceLock::new();
    // Own thread: COM in MTA, whatever the caller's thread is set up as.
    GPU.get_or_init(|| {
        std::thread::spawn(|| unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            find_av1_gpu()
        })
        .join()
        .ok()
        .flatten()
    })
    .clone()
}

fn find_av1_gpu() -> Option<crate::d3d::AdapterInfo> {
    if crate::shrink_cpu::forced() {
        return None;
    }
    let list = crate::video_encoder::enum_encoders(&MFVideoFormat_AV1, MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER).ok()?;
    if list.is_empty() {
        return None;
    }
    let gpus = crate::d3d::adapters();
    // Adapters come strongest first; take the first one an AV1 encoder runs on.
    for (_, a) in &gpus {
        let ven = format!("VEN_{:04X}", a.vendor);
        if list.iter().any(|e| (e.3 != 0 && e.3 == a.luid) || (e.3 == 0 && e.2.to_ascii_uppercase().contains(&ven))) {
            return Some(a.clone());
        }
    }
    // Encoders that name no adapter: assume the strongest GPU.
    gpus.into_iter().next().map(|(_, a)| a)
}

pub(crate) enum Outcome {
    AlreadyAv1,
    Done { src_secs: f64, out_secs: f64 },
}

pub(crate) fn unpack(v: u64) -> (u32, u32) {
    ((v >> 32) as u32, v as u32)
}

fn transcode(src: &Path, dst: &Path) -> Result<Outcome> {
    unsafe {
        // Our own D3D device on the GPU with the AV1 encoder, at the lowest GPU priority.
        let dev = crate::d3d::create_device_on(av1_gpu().map(|a| a.luid))?;
        if let Ok(dx) = dev.device.cast::<IDXGIDevice>() {
            let _ = dx.SetGPUThreadPriority(-7);
        }
        let mut token = 0u32;
        let mut manager = None;
        MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
        let manager = manager.ok_or_else(|| windows::core::Error::from(E_FAIL))?;
        manager.ResetDevice(&dev.device, token)?;

        // Reader: H.264 decoded on the GPU into NV12 textures.
        let mut ra = None;
        MFCreateAttributes(&mut ra, 3)?;
        let ra = ra.ok_or_else(|| windows::core::Error::from(E_FAIL))?;
        ra.SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, &manager)?;
        ra.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)?;
        ra.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
        let r = MFCreateSourceReaderFromURL(&HSTRING::from(src.as_os_str()), &ra)?;

        let native = r.GetNativeMediaType(FIRST_VIDEO, 0)?;
        if native.GetGUID(&MF_MT_SUBTYPE)? == MFVideoFormat_AV1 {
            return Ok(Outcome::AlreadyAv1);
        }
        let (w, h) = unpack(native.GetUINT64(&MF_MT_FRAME_SIZE)?);
        let rate = native.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or((60u64 << 32) | 1);
        let dur = r.GetPresentationAttribute(MEDIASOURCE, &MF_PD_DURATION)?;
        let src_secs = u64::try_from(&dur).unwrap_or(0) as f64 / HNS;
        let src_bitrate = native.GetUINT32(&MF_MT_AVG_BITRATE).ok().filter(|b| *b > 0).unwrap_or_else(|| {
            let size = std::fs::metadata(src).map(|m| m.len()).unwrap_or(0) as f64;
            if src_secs > 0.0 { (size * 8.0 / src_secs) as u32 } else { 40_000_000 }
        });
        // The type's bitrate is the recorder's nominal CBR; quiet clips come out far
        // smaller, so go by the file's real rate when it's lower. The floor never
        // goes above 60% of that, or a quiet clip would come out bigger.
        let real = {
            let size = std::fs::metadata(src).map(|m| m.len()).unwrap_or(0) as f64;
            if src_secs > 0.0 && size > 0.0 { (size * 8.0 / src_secs) as u32 } else { src_bitrate }
        };
        let src_bitrate = src_bitrate.min(real);
        let bitrate = ((src_bitrate as f64 * BITRATE_SHARE) as u32).max(MIN_BITRATE.min((src_bitrate as f64 * 0.6) as u32));

        let nv12 = MFCreateMediaType()?;
        nv12.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        nv12.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        r.SetCurrentMediaType(FIRST_VIDEO, None, &nv12)?;
        let decoded = r.GetCurrentMediaType(FIRST_VIDEO)?;

        // Writer: MP4 with AV1 video from the hardware encoder; audio copied unchanged.
        let mut wa = None;
        MFCreateAttributes(&mut wa, 4)?;
        let wa = wa.ok_or_else(|| windows::core::Error::from(E_FAIL))?;
        wa.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4)?;
        wa.SetUnknown(&MF_SINK_WRITER_D3D_MANAGER, &manager)?;
        wa.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
        let _ = wa.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1);
        let wr = MFCreateSinkWriterFromURL(&HSTRING::from(dst.as_os_str()), None, &wa)?;

        let mut map: Vec<Option<(u32, bool)>> = Vec::new();
        let mut i = 0u32;
        while let Ok(t) = r.GetNativeMediaType(i, 0) {
            let major = t.GetGUID(&MF_MT_MAJOR_TYPE)?;
            if major == MFMediaType_Video && map.iter().all(|m| !matches!(m, Some((_, true)))) {
                let av1 = MFCreateMediaType()?;
                av1.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                av1.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_AV1)?;
                av1.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
                av1.SetUINT64(&MF_MT_FRAME_SIZE, ((w as u64) << 32) | h as u64)?;
                av1.SetUINT64(&MF_MT_FRAME_RATE, rate)?;
                av1.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
                av1.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                let idx = wr.AddStream(&av1)?;
                // A keyframe every second (like the recorder's H.264), so a
                // trim can start within 1 s of any point.
                let fps = {
                    let (n, d) = unpack(rate);
                    if d > 0 { ((n as f64 / d as f64).round() as u32).max(1) } else { 60 }
                };
                let mut enc = None;
                MFCreateAttributes(&mut enc, 1)?;
                let enc = enc.ok_or_else(|| windows::core::Error::from(E_FAIL))?;
                enc.SetUINT32(&CODECAPI_AVEncMPVGOPSize, fps)?;
                wr.SetInputMediaType(idx, &decoded, &enc)?;
                map.push(Some((idx, true)));
            } else if major == MFMediaType_Audio {
                let idx = wr.AddStream(&t)?;
                wr.SetInputMediaType(idx, &t, None)?;
                map.push(Some((idx, false)));
            } else {
                r.SetStreamSelection(i, false)?;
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
        let active = map.iter().filter(|m| m.is_some()).count();
        wr.BeginWriting()?;

        let mut ended = 0usize;
        while ended < active {
            let mut stream = 0u32;
            let mut flags = 0u32;
            let mut ts = 0i64;
            let mut sample: Option<IMFSample> = None;
            r.ReadSample(ANY_STREAM, 0, Some(&mut stream), Some(&mut flags), Some(&mut ts), Some(&mut sample))?;
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                ended += 1;
            }
            let (Some(s), Some(Some((idx, _)))) = (sample, map.get(stream as usize)) else { continue };
            let _ = ts;
            wr.WriteSample(*idx, &s)?;
        }
        wr.Finalize()?;
        drop(r);
        // Check the result opens and has the length we wrote.
        let check = MFCreateSourceReaderFromURL(&HSTRING::from(dst.as_os_str()), None)?;
        let d2 = check.GetPresentationAttribute(MEDIASOURCE, &MF_PD_DURATION)?;
        let file_secs = u64::try_from(&d2).unwrap_or(0) as f64 / HNS;
        let sub = check.GetNativeMediaType(FIRST_VIDEO, 0)?.GetGUID(&MF_MT_SUBTYPE)?;
        if sub != MFVideoFormat_AV1 {
            return Err(windows::core::Error::new(E_FAIL, "the output isn't AV1"));
        }
        Ok(Outcome::Done { src_secs, out_secs: file_secs })
    }
}
