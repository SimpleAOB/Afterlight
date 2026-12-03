//! AV1 on the CPU (rav1e) for `shrink.rs`, used when the GPU has no AV1
//! encoder. Same result as the GPU path: AV1 video at the same bitrate share,
//! a keyframe every second, audio copied as is.
//!
//! H.264 is decoded by Media Foundation into NV12 in memory, handed to rav1e
//! at its fastest preset, and the AV1 packets go to the MP4 sink writer as
//! they are (no encoder MFT in between). rav1e runs on its own pool of half
//! the logical cores, each thread at background priority, so a game keeps
//! the CPU when it wants it. It also stops while a game is running (a
//! fullscreen app in front, until that process ends): the clip is dropped
//! half-done and encoded again after the game closes.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use rav1e::prelude::*;
use windows::core::{Interface, Result, HSTRING};
use windows::Win32::Foundation::E_FAIL;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN};

use crate::shrink::{unpack, Outcome, ALL_STREAMS, ANY_STREAM, BITRATE_SHARE, FIRST_VIDEO, HNS, MEDIASOURCE, MIN_BITRATE};

/// Error message of an encode stopped for a game.
const PAUSED: &str = "paused for a game";

/// AFTERLIGHT_FORCE_CPU=1: act as if the GPU had no encoders (for testing the CPU paths).
pub fn forced() -> bool {
    std::env::var_os("AFTERLIGHT_FORCE_CPU").is_some_and(|v| v == "1")
}

/// A game is running: a fullscreen app (not a browser, player, etc.) was seen
/// in front and its process hasn't ended. Checked at most once a second.
pub fn game_running() -> bool {
    use windows::Win32::Foundation::{CloseHandle, HANDLE, STILL_ACTIVE};
    use windows::Win32::System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    struct State {
        game: Option<(u32, isize)>,
        checked: Option<std::time::Instant>,
        last: bool,
    }
    static STATE: std::sync::Mutex<State> = std::sync::Mutex::new(State { game: None, checked: None, last: false });
    let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if st.checked.is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(1)) {
        return st.last;
    }
    st.checked = Some(std::time::Instant::now());
    let fg = crate::game_tag::capture_foreground();
    if fg.fullscreen && fg.pid != 0 && fg.pid != std::process::id() && st.game.map(|g| g.0) != Some(fg.pid) {
        let exe = fg.exe_path.as_deref().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
        if !exe.is_empty() && !crate::discord::NOT_GAMES.contains(&exe.as_str()) {
            if let Ok(h) = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, fg.pid) } {
                if let Some((_, old)) = st.game.replace((fg.pid, h.0 as isize)) {
                    unsafe {
                        let _ = CloseHandle(HANDLE(old as *mut _));
                    }
                }
                crate::log!("Shrink: {exe} is running; CPU shrinking waits for it to close");
            }
        }
    }
    if let Some((_, h)) = st.game {
        let h = HANDLE(h as *mut _);
        let mut code = 0u32;
        let alive = unsafe { GetExitCodeProcess(h, &mut code).is_ok() && code == STILL_ACTIVE.0 as u32 };
        if !alive {
            unsafe {
                let _ = CloseHandle(h);
            }
            st.game = None;
        }
    }
    st.last = st.game.is_some();
    st.last
}

fn err(msg: impl Into<String>) -> windows::core::Error {
    windows::core::Error::new(E_FAIL, msg.into())
}

/// `--shrink-cpu-test <clip> <out.mp4>`: writes the result to the log and shrink-cpu-test.txt.
pub fn test_cli(args: &[String]) {
    let out = |msg: String| {
        crate::ui::paths::log(&msg);
        let _ = std::fs::write(crate::brand::app_data_dir().join("shrink-cpu-test.txt"), &msg);
    };
    let (Some(src), Some(dst)) = (args.first().map(std::path::PathBuf::from), args.get(1).map(std::path::PathBuf::from)) else {
        out("usage: --shrink-cpu-test <clip> <out.mp4>".into());
        return;
    };
    let (s2, d2) = (src.clone(), dst.clone());
    let t0 = std::time::Instant::now();
    let r = crate::ui::media::with_mf(move || transcode(&s2, &d2).map_err(|e| e.to_string()));
    let secs = t0.elapsed().as_secs_f64();
    let mb = |p: &Path| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0) as f64 / 1_048_576.0;
    out(match r {
        Ok(Outcome::Done { src_secs, out_secs }) => format!(
            "CPU shrink test OK: {:.1} s clip -> {out_secs:.2} s, {:.1} MB -> {:.1} MB in {secs:.1} s ({} threads)",
            src_secs,
            mb(&src),
            mb(&dst),
            pool().1
        ),
        Ok(Outcome::AlreadyAv1) => "CPU shrink test: already AV1".into(),
        Err(e) => format!("CPU shrink test failed after {secs:.1} s: {e}"),
    });
}

/// Encoder threads: half the logical cores, at background priority.
fn pool() -> (Arc<rayon::ThreadPool>, usize) {
    static POOL: OnceLock<(Arc<rayon::ThreadPool>, usize)> = OnceLock::new();
    POOL.get_or_init(|| {
        let n = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
        let threads = (n / 2).max(1);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|i| format!("shrink-cpu-{i}"))
            .start_handler(|_| unsafe {
                let _ = SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN);
            })
            .build()
            .expect("thread pool");
        (Arc::new(pool), threads)
    })
    .clone()
}

pub fn transcode(src: &Path, dst: &Path) -> Result<Outcome> {
    unsafe {
        // Reader: H.264 decoded into NV12 in system memory.
        let mut ra = None;
        MFCreateAttributes(&mut ra, 1)?;
        let ra = ra.ok_or_else(|| err("attributes"))?;
        ra.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)?;
        let r = MFCreateSourceReaderFromURL(&HSTRING::from(src.as_os_str()), &ra)?;

        let native = r.GetNativeMediaType(FIRST_VIDEO, 0)?;
        if native.GetGUID(&MF_MT_SUBTYPE)? == MFVideoFormat_AV1 {
            return Ok(Outcome::AlreadyAv1);
        }
        let (w, h) = unpack(native.GetUINT64(&MF_MT_FRAME_SIZE)?);
        let rate = native.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or((60u64 << 32) | 1);
        let (rn, rd) = match unpack(rate) {
            (n, d) if n > 0 && d > 0 => (n, d),
            _ => (60, 1),
        };
        let fps = ((rn as f64 / rd as f64).round() as u64).max(1);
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
        // The decoded frame can be taller than the picture (1080 -> 1088).
        let (_, coded_h) = unpack(decoded.GetUINT64(&MF_MT_FRAME_SIZE)?);
        let coded_h = (coded_h as usize).max(h as usize);

        // rav1e at its fastest preset, a keyframe every second (trims start within 1 s).
        let (pool, threads) = pool();
        let mut enc = EncoderConfig::with_speed_preset(10);
        enc.width = w as usize;
        enc.height = h as usize;
        enc.time_base = Rational::new(rd as u64, rn as u64);
        enc.bit_depth = 8;
        enc.chroma_sampling = ChromaSampling::Cs420;
        enc.pixel_range = PixelRange::Limited;
        enc.color_description = Some(ColorDescription {
            color_primaries: ColorPrimaries::BT709,
            transfer_characteristics: TransferCharacteristics::BT709,
            matrix_coefficients: MatrixCoefficients::BT709,
        });
        enc.min_key_frame_interval = fps;
        enc.max_key_frame_interval = fps;
        enc.bitrate = bitrate.min(i32::MAX as u32) as i32;
        enc.tiles = threads.clamp(1, 16);
        let cfg = Config::new().with_encoder_config(enc).with_thread_pool(pool);
        let mut ctx: Context<u8> = cfg.new_context().map_err(|e| err(format!("rav1e: {e}")))?;
        // av1C for the MP4: rav1e's 4-byte header plus the sequence header OBU.
        let mut av1c = ctx.container_sequence_header();
        av1c.extend(sequence_header_obu(&cfg)?);

        // Writer: MP4, AV1 packets passed straight through; audio copied unchanged.
        let mut wa = None;
        MFCreateAttributes(&mut wa, 2)?;
        let wa = wa.ok_or_else(|| err("attributes"))?;
        wa.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4)?;
        let _ = wa.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1);
        let wr = MFCreateSinkWriterFromURL(&HSTRING::from(dst.as_os_str()), None, &wa)?;

        let mut video_idx = None;
        let mut map: Vec<Option<(u32, bool)>> = Vec::new();
        let mut i = 0u32;
        while let Ok(t) = r.GetNativeMediaType(i, 0) {
            let major = t.GetGUID(&MF_MT_MAJOR_TYPE)?;
            if major == MFMediaType_Video && video_idx.is_none() {
                let av1 = MFCreateMediaType()?;
                av1.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                av1.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_AV1)?;
                av1.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
                av1.SetUINT64(&MF_MT_FRAME_SIZE, ((w as u64) << 32) | h as u64)?;
                av1.SetUINT64(&MF_MT_FRAME_RATE, ((rn as u64) << 32) | rd as u64)?;
                av1.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
                av1.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                av1.SetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &av1c)?;
                let idx = wr.AddStream(&av1)?;
                wr.SetInputMediaType(idx, &av1, None)?;
                video_idx = Some(idx);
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
        let video_idx = video_idx.ok_or_else(|| err("no video"))?;
        r.SetStreamSelection(ALL_STREAMS, false)?;
        for (i, m) in map.iter().enumerate() {
            if m.is_some() {
                r.SetStreamSelection(i as u32, true)?;
            }
        }
        let active = map.iter().filter(|m| m.is_some()).count();
        wr.BeginWriting()?;

        // Times of the frames sent, given to the packets in the same order.
        let mut times: VecDeque<(i64, i64)> = VecDeque::new();
        let frame_dur = (HNS * rd as f64 / rn as f64) as i64;
        let mut uv = (Vec::new(), Vec::new());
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
            let (Some(s), Some(Some((idx, is_video)))) = (sample, map.get(stream as usize)) else { continue };
            if !*is_video {
                wr.WriteSample(*idx, &s)?;
                continue;
            }
            if game_running() {
                return Err(err(PAUSED));
            }
            let t = s.GetSampleTime().unwrap_or(ts);
            let d = s.GetSampleDuration().ok().filter(|d| *d > 0).unwrap_or(frame_dur);
            let frame = to_frame(&ctx, &s, w as usize, h as usize, coded_h, &mut uv)?;
            times.push_back((t, d));
            let frame = Arc::new(frame);
            loop {
                match ctx.send_frame(frame.clone()) {
                    Ok(()) => break,
                    Err(EncoderStatus::EnoughData) => {
                        if !drain_one(&mut ctx, &wr, video_idx, &mut times)? {
                            return Err(err("rav1e is full but has nothing to give"));
                        }
                    }
                    Err(e) => return Err(err(format!("rav1e: {e}"))),
                }
            }
            while drain_one(&mut ctx, &wr, video_idx, &mut times)? {}
        }
        ctx.flush();
        loop {
            match ctx.receive_packet() {
                Ok(p) => write_packet(&wr, video_idx, &p, &mut times)?,
                Err(EncoderStatus::Encoded) => {}
                Err(EncoderStatus::LimitReached) => break,
                Err(e) => return Err(err(format!("rav1e: {e}"))),
            }
        }
        wr.Finalize()?;
        drop(r);

        // Check the result opens and has the length we wrote.
        let check = MFCreateSourceReaderFromURL(&HSTRING::from(dst.as_os_str()), None)?;
        let d2 = check.GetPresentationAttribute(MEDIASOURCE, &MF_PD_DURATION)?;
        let file_secs = u64::try_from(&d2).unwrap_or(0) as f64 / HNS;
        let sub = check.GetNativeMediaType(FIRST_VIDEO, 0)?.GetGUID(&MF_MT_SUBTYPE)?;
        if sub != MFVideoFormat_AV1 {
            return Err(err("the output isn't AV1"));
        }
        Ok(Outcome::Done { src_secs, out_secs: file_secs })
    }
}

/// The sequence header OBU this config writes: taken from the first packet of
/// a one-frame encode (rav1e only gives the 4-byte av1C header on its own).
fn sequence_header_obu(cfg: &Config) -> Result<Vec<u8>> {
    let mut ctx: Context<u8> = cfg.new_context().map_err(|e| err(format!("rav1e: {e}")))?;
    let mut f = ctx.new_frame();
    for p in &mut f.planes {
        p.data.fill(128);
    }
    ctx.send_frame(f).map_err(|e| err(format!("rav1e: {e}")))?;
    ctx.flush();
    let data = loop {
        match ctx.receive_packet() {
            Ok(p) => break p.data,
            Err(EncoderStatus::Encoded) => continue,
            Err(e) => return Err(err(format!("rav1e: {e}"))),
        }
    };
    find_obu(&data, 1).ok_or_else(|| err("no AV1 sequence header"))
}

/// The first OBU of this type in a temporal unit, whole (header, size, payload).
fn find_obu(data: &[u8], obu_type: u8) -> Option<Vec<u8>> {
    let mut at = 0usize;
    while at < data.len() {
        let header = data[at];
        let has_ext = header & 0x04 != 0;
        let has_size = header & 0x02 != 0;
        let mut pos = at + 1 + has_ext as usize;
        let size = if has_size {
            // leb128
            let mut v = 0usize;
            for i in 0..8 {
                let b = *data.get(pos)?;
                pos += 1;
                v |= ((b & 0x7f) as usize) << (i * 7);
                if b & 0x80 == 0 {
                    break;
                }
            }
            v
        } else {
            data.len() - pos
        };
        let end = pos.checked_add(size)?;
        if end > data.len() {
            return None;
        }
        if (header >> 3) & 0x0f == obu_type {
            return Some(data[at..end].to_vec());
        }
        at = end;
    }
    None
}

/// Takes one packet if rav1e has one ready. False when it needs more frames.
fn drain_one(ctx: &mut Context<u8>, wr: &IMFSinkWriter, idx: u32, times: &mut VecDeque<(i64, i64)>) -> Result<bool> {
    loop {
        match ctx.receive_packet() {
            Ok(p) => {
                write_packet(wr, idx, &p, times)?;
                return Ok(true);
            }
            Err(EncoderStatus::Encoded) => continue,
            Err(EncoderStatus::NeedMoreData) | Err(EncoderStatus::LimitReached) => return Ok(false),
            Err(e) => return Err(err(format!("rav1e: {e}"))),
        }
    }
}

fn write_packet(wr: &IMFSinkWriter, idx: u32, p: &Packet<u8>, times: &mut VecDeque<(i64, i64)>) -> Result<()> {
    let (t, d) = times.pop_front().ok_or_else(|| err("more packets than frames"))?;
    unsafe {
        let buf = MFCreateMemoryBuffer(p.data.len() as u32)?;
        let mut ptr = std::ptr::null_mut();
        buf.Lock(&mut ptr, None, None)?;
        std::ptr::copy_nonoverlapping(p.data.as_ptr(), ptr, p.data.len());
        buf.Unlock()?;
        buf.SetCurrentLength(p.data.len() as u32)?;
        let s = MFCreateSample()?;
        s.AddBuffer(&buf)?;
        s.SetSampleTime(t)?;
        s.SetSampleDuration(d)?;
        if p.frame_type == FrameType::KEY {
            s.SetUINT32(&MFSampleExtension_CleanPoint, 1)?;
        }
        wr.WriteSample(idx, &s)
    }
}

/// NV12 sample -> rav1e frame (Y as is, UV split into two planes).
fn to_frame(ctx: &Context<u8>, s: &IMFSample, w: usize, h: usize, coded_h: usize, uv: &mut (Vec<u8>, Vec<u8>)) -> Result<Frame<u8>> {
    unsafe {
        let buf = s.ConvertToContiguousBuffer()?;
        let mut f = ctx.new_frame();
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        let mut fill = |data: &[u8], pitch: usize| -> Result<()> {
            // Rows of padding below the picture, if the length says so.
            let rows = if pitch > 0 { data.len() / pitch } else { 0 };
            let y_rows = if rows % 3 == 0 && rows * 2 / 3 >= h { rows * 2 / 3 } else { coded_h };
            let uv_at = pitch * y_rows;
            if pitch < w || data.len() < uv_at + pitch * (ch - 1) + cw * 2 {
                return Err(err("unexpected NV12 layout"));
            }
            f.planes[0].copy_from_raw_u8(&data[..pitch * h], pitch, 1);
            uv.0.resize(cw * ch, 0);
            uv.1.resize(cw * ch, 0);
            for row in 0..ch {
                let line = &data[uv_at + row * pitch..uv_at + row * pitch + cw * 2];
                for x in 0..cw {
                    uv.0[row * cw + x] = line[x * 2];
                    uv.1[row * cw + x] = line[x * 2 + 1];
                }
            }
            f.planes[1].copy_from_raw_u8(&uv.0, cw, 1);
            f.planes[2].copy_from_raw_u8(&uv.1, cw, 1);
            for p in &mut f.planes {
                p.pad(w, h);
            }
            Ok(())
        };
        if let Ok(b2) = buf.cast::<IMF2DBuffer>() {
            let mut scan = std::ptr::null_mut();
            let mut pitch = 0i32;
            if b2.Lock2D(&mut scan, &mut pitch).is_ok() {
                let r = if pitch > 0 && !scan.is_null() {
                    // Lock2D gives the whole decoded frame: coded_h rows of Y, then coded_h / 2 of UV.
                    let len = pitch as usize * (coded_h + coded_h.div_ceil(2));
                    fill(std::slice::from_raw_parts(scan, len), pitch as usize)
                } else {
                    Err(err("bottom-up NV12"))
                };
                let _ = b2.Unlock2D();
                r?;
                return Ok(f);
            }
        }
        let mut ptr = std::ptr::null_mut();
        let mut len = 0u32;
        buf.Lock(&mut ptr, None, Some(&mut len))?;
        let r = fill(std::slice::from_raw_parts(ptr, len as usize), w);
        let _ = buf.Unlock();
        r?;
        Ok(f)
    }
}
