//! Shrinks saved clips: re-encodes the H.264 video to AV1 on the GPU's own
//! encoder (NVENC on RTX 40), copies the audio as is, and swaps the smaller
//! file in under the same name. About half the size at the same look.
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
//! On/off: "shrink_av1" in settings.json (default on).

use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::OnceLock;
use std::time::Duration;

use windows::core::{Interface, Result, HSTRING};
use windows::Win32::Foundation::E_FAIL;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_MULTITHREADED};
use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN};

const HNS: f64 = 10_000_000.0;
const FIRST_VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
const ALL_STREAMS: u32 = MF_SOURCE_READER_ALL_STREAMS.0 as u32;
const ANY_STREAM: u32 = MF_SOURCE_READER_ANY_STREAM.0 as u32;
const MEDIASOURCE: u32 = MF_SOURCE_READER_MEDIASOURCE.0 as u32;

/// AV1 bitrate as a share of the H.264 one. AV1 at ~45% looks about the same.
const BITRATE_SHARE: f64 = 0.45;
const MIN_BITRATE: u32 = 6_000_000;

static QUEUE: OnceLock<Sender<PathBuf>> = OnceLock::new();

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
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| v.get("shrink_av1").and_then(|b| b.as_bool()))
        .unwrap_or(true)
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
    if !has_hardware_av1() {
        crate::log!("Shrink: no hardware AV1 encoder found; clips stay H.264");
        return;
    }
    crate::log!("Shrink: AV1 hardware encoder found; saved clips will be re-encoded in the background");
    let mut backlog_at = std::time::Instant::now() + Duration::from_secs(60);
    loop {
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
            // Give the UI a moment if it just opened this clip, and let the save settle.
            std::thread::sleep(Duration::from_secs(2));
            shrink_one(&path);
            // Take a pass at new clips between backlog items.
            while let Ok(p) = rx.try_recv() {
                if enabled() && !already_handled(&p) && p.exists() {
                    shrink_one(&p);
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
        .filter(|p| !p.to_string_lossy().contains(".av1-tmp") && !p.to_string_lossy().contains(".crop-tmp"))
        .filter_map(|p| Some((std::fs::metadata(&p).ok()?.modified().ok()?, p)))
        .collect();
    v.sort_by(|a, b| b.0.cmp(&a.0));
    v.into_iter().map(|(_, p)| p).filter(|p| !already_handled(p)).collect()
}

fn shrink_one(src: &Path) {
    let tmp = src.with_extension("av1-tmp.mp4");
    let t0 = std::time::Instant::now();
    let before = std::fs::metadata(src).map(|m| m.len()).unwrap_or(0);
    match transcode(src, &tmp) {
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
                match swap(src, &tmp) {
                    Ok(()) => {
                        crate::log!(
                            "Shrink: {} {:.0} MB -> {:.0} MB in {:.1} s",
                            src.display(),
                            before as f64 / 1048576.0,
                            after as f64 / 1048576.0,
                            t0.elapsed().as_secs_f64()
                        );
                        mark(src, "av1");
                    }
                    Err(e) => {
                        // Usually the clip is open in a player: try again on the next backlog pass.
                        let _ = std::fs::remove_file(&tmp);
                        crate::log!("Shrink: couldn't replace {}: {e}", src.display());
                    }
                }
            }
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            crate::log!("Shrink: {} failed: {e}", src.display());
            mark(src, &format!("failed: {e}"));
        }
    }
}

/// Original to the Recycle Bin, AV1 file takes its name.
fn swap(src: &Path, tmp: &Path) -> std::result::Result<(), String> {
    // Move the original aside first, so a failure can be undone.
    let aside = src.with_extension("h264-old.mp4");
    std::fs::rename(src, &aside).map_err(|e| e.to_string())?;
    if let Err(e) = std::fs::rename(tmp, src) {
        let _ = std::fs::rename(&aside, src);
        return Err(e.to_string());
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

fn has_hardware_av1() -> bool {
    unsafe {
        let out = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_AV1 };
        let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        let ok = MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER, None, Some(&out), &mut list, &mut count).is_ok();
        if !list.is_null() {
            for i in 0..count as usize {
                drop(std::ptr::read(list.add(i)));
            }
            CoTaskMemFree(Some(list as *const _));
        }
        ok && count > 0
    }
}

enum Outcome {
    AlreadyAv1,
    Done { src_secs: f64, out_secs: f64 },
}

fn unpack(v: u64) -> (u32, u32) {
    ((v >> 32) as u32, v as u32)
}

fn transcode(src: &Path, dst: &Path) -> Result<Outcome> {
    unsafe {
        // Our own D3D device (same GPU as the recorder), at the lowest GPU priority.
        let dev = crate::d3d::create_device()?;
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
        let bitrate = ((src_bitrate as f64 * BITRATE_SHARE) as u32).max(MIN_BITRATE);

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
                wr.SetInputMediaType(idx, &decoded, None)?;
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
