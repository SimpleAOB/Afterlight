//! Windows 10 capture without the yellow border: DXGI Desktop Duplication.
//! Like WGC, Windows hands us the composed desktop of one monitor, so nothing
//! is injected into games. Windows 10 always draws WGC's border; duplication
//! has none. The mouse pointer isn't in the image, so it's drawn on top here.
//!
//! Windows allows one duplication of a monitor per process, and the recorder
//! and Share often capture the same one. So each monitor has one `Hub`: a
//! thread with its own D3D device that duplicates into a shared texture
//! (desktop + pointer). Every `Dupl` (recorder, Share) opens that texture on
//! its own device and copies new frames into its `latest`, which is the same
//! size as the hub's.
//!
//! The hub's size is fixed for its life (the encoders can't change size), and
//! is the monitor's saved desktop resolution, in real pixels. When the frames
//! Windows hands us are another size (a fullscreen game switched the display
//! mode, a rotated monitor, DPI confusion), they're scaled to fit instead of
//! being cropped into the top-left corner.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, Weak};
use std::thread::JoinHandle;
use std::time::Duration;

use windows::core::{s, Interface, Result, PCSTR, PCWSTR};
use windows::Win32::Foundation::{E_FAIL, HANDLE, HMODULE};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{ID3DBlob, D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::{EnumDisplaySettingsW, DEVMODEW, ENUM_REGISTRY_SETTINGS, HMONITOR};
use windows::Win32::UI::HiDpi::{
    SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};

use crate::hdr::{self, HdrState, ToneMap};

fn err(msg: &str) -> windows::core::Error {
    windows::core::Error::new(E_FAIL, msg)
}

/// Makes this thread per-monitor DPI aware (real pixels, and DuplicateOutput1
/// needs it). V2 needs Windows 10 1703; older builds get V1. Returns the
/// previous context, to put back with `SetThreadDpiAwarenessContext`.
fn dpi_aware_thread() -> DPI_AWARENESS_CONTEXT {
    unsafe {
        let prev = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        if !prev.0.is_null() {
            return prev;
        }
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE)
    }
}

/// One duplication of a monitor, shared by everyone capturing it.
struct Hub {
    /// Shared texture handle (legacy, keyed mutex), for OpenSharedResource.
    handle: isize,
    luid: u64,
    width: u32,
    height: u32,
    note: Arc<Note>,
    stop: Arc<AtomicBool>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

/// Frames written to the shared texture so far, and a wake-up for readers.
#[derive(Default)]
struct Note {
    count: Mutex<u64>,
    cv: Condvar,
}

impl Note {
    fn signal(&self) {
        *self.count.lock().unwrap() += 1;
        self.cv.notify_all();
    }

    /// Waits up to 100 ms for a frame newer than `seen`.
    fn wait(&self, seen: u64) -> u64 {
        let c = self.count.lock().unwrap();
        *self.cv.wait_timeout_while(c, Duration::from_millis(100), |c| *c == seen).unwrap().0
    }
}

impl Drop for Hub {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.lock().unwrap().take() {
            let _ = t.join();
        }
    }
}

static HUBS: Mutex<Option<HashMap<isize, Weak<Hub>>>> = Mutex::new(None);

fn adapter_luid(a: &IDXGIAdapter) -> Result<u64> {
    Ok(crate::d3d::luid_u64(unsafe { a.GetDesc()? }.AdapterLuid))
}

/// The running hub for `hmon`, or a new one on `adapter`.
fn hub(adapter: &IDXGIAdapter, hmon: HMONITOR) -> Result<Arc<Hub>> {
    let mut hubs = HUBS.lock().unwrap();
    let map = hubs.get_or_insert_with(HashMap::new);
    map.retain(|_, h| h.strong_count() > 0);
    if let Some(h) = map.get(&(hmon.0 as isize)).and_then(Weak::upgrade) {
        return Ok(h);
    }
    let h = Hub::start(adapter, hmon)?;
    map.insert(hmon.0 as isize, Arc::downgrade(&h));
    Ok(h)
}

/// The size to capture `output` at, in real pixels: the monitor's saved
/// desktop resolution. Not the current mode, which may be a fullscreen game's
/// (the hub keeps its size, so starting during a game would lock clips to the
/// game's resolution). Falls back to the current desktop size.
fn output_size(output: &IDXGIOutput1) -> Result<(u32, u32)> {
    let desc = unsafe {
        let prev = dpi_aware_thread();
        let d = output.GetDesc();
        if !prev.0.is_null() {
            SetThreadDpiAwarenessContext(prev);
        }
        d?
    };
    let r = desc.DesktopCoordinates;
    let now = ((r.right - r.left).max(1) as u32, (r.bottom - r.top).max(1) as u32);
    let mut dm = DEVMODEW { dmSize: std::mem::size_of::<DEVMODEW>() as u16, ..Default::default() };
    let saved = unsafe { EnumDisplaySettingsW(PCWSTR(desc.DeviceName.as_ptr()), ENUM_REGISTRY_SETTINGS, &mut dm) }.as_bool()
        && dm.dmPelsWidth > 0
        && dm.dmPelsHeight > 0;
    let name = String::from_utf16_lossy(&desc.DeviceName);
    let name = name.trim_end_matches('\0');
    if saved {
        crate::log!("Desktop Duplication {name}: desktop now {}x{}, saved mode {}x{}", now.0, now.1, dm.dmPelsWidth, dm.dmPelsHeight);
        Ok((dm.dmPelsWidth, dm.dmPelsHeight))
    } else {
        crate::log!("Desktop Duplication {name}: desktop now {}x{} (no saved mode)", now.0, now.1);
        Ok(now)
    }
}

impl Hub {
    fn start(adapter: &IDXGIAdapter, hmon: HMONITOR) -> Result<Arc<Hub>> {
        struct Refs {
            device: ID3D11Device,
            output: IDXGIOutput1,
            out: ID3D11Texture2D,
        }
        // D3D11/DXGI objects aren't marked Send; the device is only used by
        // the hub thread (and is multithread-protected anyway).
        unsafe impl Send for Refs {}
        let output = find_output(adapter, hmon)?;
        let (width, height) = output_size(&output)?;
        let device = unsafe {
            let mut device = None;
            D3D11CreateDevice(
                adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )?;
            let device = device.ok_or_else(|| err("no device"))?;
            let _ = device.cast::<ID3D11Multithread>()?.SetMultithreadProtected(true);
            device
        };
        let out = tex(
            &device,
            width,
            height,
            (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
            D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 as u32,
            None,
        )?;
        let handle = unsafe { out.cast::<IDXGIResource>()?.GetSharedHandle()? }.0 as isize;
        let luid = adapter_luid(adapter)?;
        let stop = Arc::new(AtomicBool::new(false));
        let note = Arc::new(Note::default());
        let hub = Arc::new(Hub { handle, luid, width, height, note: note.clone(), stop: stop.clone(), thread: Mutex::new(None) });
        let refs = Refs { device, output, out };
        let (tx, rx) = mpsc::channel::<Result<()>>();
        let hdr_state = HdrState::new(hdr::monitor_hdr(hmon));
        hdr::watch(hmon, hdr_state.clone(), stop.clone());
        let thread = std::thread::Builder::new()
            .name("dupl".into())
            .spawn(move || {
                let r = refs;
                run(&r.device, &r.output, &r.out, width, height, &note, &hdr_state, &stop, tx);
            })
            .map_err(|e| err(&e.to_string()))?;
        match rx.recv() {
            Ok(Ok(())) => {
                *hub.thread.lock().unwrap() = Some(thread);
                Ok(hub)
            }
            // Dropping the hub stops the thread (and the HDR watcher).
            Ok(Err(e)) => {
                *hub.thread.lock().unwrap() = Some(thread);
                Err(e)
            }
            Err(_) => Err(err("duplication thread ended")),
        }
    }
}

/// One capture's view of a hub: copies each new frame into its `latest`.
pub struct Dupl {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    /// Newest frame (BGRA, on the caller's device), `width` x `height`.
    pub latest: ID3D11Texture2D,
    pub width: u32,
    pub height: u32,
}

impl Dupl {
    /// Starts duplicating `hmon` into a new `latest` texture on `device`, the
    /// size of the hub. Fails if the monitor isn't on `device`'s GPU or
    /// Windows refuses duplication; the caller then uses WGC.
    pub fn start(device: &ID3D11Device, hmon: HMONITOR, frames: Arc<AtomicU64>) -> Result<Dupl> {
        struct Refs {
            device: ID3D11Device,
            latest: ID3D11Texture2D,
            shared: ID3D11Texture2D,
            mutex: IDXGIKeyedMutex,
        }
        // The device is multithread-protected (d3d.rs).
        unsafe impl Send for Refs {}
        let adapter = unsafe { device.cast::<IDXGIDevice>()?.GetAdapter()? };
        let hub = hub(&adapter, hmon)?;
        if hub.luid != adapter_luid(&adapter)? {
            return Err(err("monitor is being captured on another GPU"));
        }
        let mut shared: Option<ID3D11Texture2D> = None;
        unsafe { device.OpenSharedResource(HANDLE(hub.handle as *mut _), &mut shared)? };
        let shared = shared.ok_or_else(|| err("couldn't open the shared frame"))?;
        let mutex: IDXGIKeyedMutex = shared.cast()?;
        let (width, height) = (hub.width, hub.height);
        let latest = tex(device, width, height, (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32, 0, None)?;
        let refs = Refs { device: device.clone(), latest: latest.clone(), shared, mutex };
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let thread = std::thread::Builder::new()
            .name("dupl-copy".into())
            .spawn(move || {
                let r = refs;
                let Ok(ctx) = (unsafe { r.device.GetImmediateContext() }) else { return };
                // 0, so a desktop that's already up (and not changing) is copied once.
                let mut seen = 0;
                while !thread_stop.load(Ordering::Relaxed) {
                    let now = hub.note.wait(seen);
                    if now == seen {
                        continue;
                    }
                    seen = now;
                    unsafe {
                        if r.mutex.AcquireSync(0, 100).is_err() {
                            continue;
                        }
                        ctx.CopyResource(&r.latest, &r.shared);
                        let _ = r.mutex.ReleaseSync(0);
                    }
                    frames.fetch_add(1, Ordering::Release);
                }
                // `hub` drops here; the last one stops the duplication.
            })
            .map_err(|e| err(&e.to_string()))?;
        Ok(Dupl { stop, thread: Some(thread), latest, width, height })
    }

    /// Stops copying (the thread exits within ~100 ms).
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl Drop for Dupl {
    fn drop(&mut self) {
        self.stop();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// The output for `hmon` on the device's own GPU (duplication only works there).
fn find_output(adapter: &IDXGIAdapter, hmon: HMONITOR) -> Result<IDXGIOutput1> {
    unsafe {
        let mut i = 0;
        while let Ok(output) = adapter.EnumOutputs(i) {
            i += 1;
            if output.GetDesc()?.Monitor == hmon {
                return output.cast();
            }
        }
        Err(err("monitor isn't on the capture GPU"))
    }
}

fn open(device: &ID3D11Device, output: &IDXGIOutput1, fp16: bool) -> Result<IDXGIOutputDuplication> {
    unsafe {
        if let Ok(o5) = output.cast::<IDXGIOutput5>() {
            let formats: &[DXGI_FORMAT] =
                if fp16 { &[DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_B8G8R8A8_UNORM] } else { &[DXGI_FORMAT_B8G8R8A8_UNORM] };
            match o5.DuplicateOutput1(device, 0, formats) {
                Ok(d) => return Ok(d),
                Err(e) => crate::log!("DuplicateOutput1 failed: {e}"),
            }
        }
        output.DuplicateOutput(device)
    }
}

fn tex(device: &ID3D11Device, w: u32, h: u32, bind: u32, misc: u32, data: Option<&[u8]>) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: bind,
        CPUAccessFlags: 0,
        MiscFlags: misc,
    };
    let init = data.map(|d| D3D11_SUBRESOURCE_DATA { pSysMem: d.as_ptr() as *const _, SysMemPitch: w * 4, SysMemSlicePitch: 0 });
    let mut t = None;
    unsafe { device.CreateTexture2D(&desc, init.as_ref().map(|i| i as *const _), Some(&mut t))? };
    Ok(t.unwrap())
}

/// The last whole desktop image as Windows gave it (scan-out orientation,
/// current mode size), kept so pointer-only updates can be redrawn.
struct Raw {
    tex: ID3D11Texture2D,
    srv: ID3D11ShaderResourceView,
    w: u32,
    h: u32,
}

/// Quarter turns (0-3) to undo for a monitor's rotation.
fn quarter_turns(r: DXGI_MODE_ROTATION) -> u32 {
    match r {
        DXGI_MODE_ROTATION_ROTATE90 => 1,
        DXGI_MODE_ROTATION_ROTATE180 => 2,
        DXGI_MODE_ROTATION_ROTATE270 => 3,
        _ => 0,
    }
}

/// Where a `w`x`h` desktop goes in the `ow`x`oh` output: scale and offset,
/// fitted with black bars if the shapes differ.
fn fit(w: u32, h: u32, ow: u32, oh: u32) -> (f32, f32, f32) {
    let s = (ow as f32 / w as f32).min(oh as f32 / h as f32);
    let (dw, dh) = ((w as f32 * s).round(), (h as f32 * s).round());
    (s, ((ow as f32 - dw) / 2.0).floor(), ((oh as f32 - dh) / 2.0).floor())
}

#[allow(clippy::too_many_arguments)]
fn run(
    device: &ID3D11Device,
    output: &IDXGIOutput1,
    out: &ID3D11Texture2D,
    width: u32,
    height: u32,
    note: &Note,
    hdr: &HdrState,
    stop: &AtomicBool,
    ready: mpsc::Sender<Result<()>>,
) {
    // DuplicateOutput1 needs a per-monitor DPI aware caller.
    let _ = dpi_aware_thread();
    let setup = (|| -> Result<_> {
        let ctx = unsafe { device.GetImmediateContext()? };
        let mutex: IDXGIKeyedMutex = out.cast()?;
        let draw = Draw::new(device, out)?;
        let fp16 = hdr.want_fp16();
        let dup = open(device, output, fp16)?;
        Ok((ctx, mutex, draw, dup, fp16))
    })();
    let (ctx, mutex, mut draw, dup, mut dup_fp16) = match setup {
        Ok(s) => {
            let _ = ready.send(Ok(()));
            s
        }
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let mut dup = Some(dup);
    let mut turns = 0u32;
    let mut new_dup = true;
    let mut raw: Option<Raw> = None;
    let mut tone: Option<ToneMap> = None;
    let mut have_frame = false;
    let mut lost_logged = false;
    let mut last_layout = (0u32, 0u32, 0u32);
    let mut shape_buf: Vec<u8> = Vec::new();

    while !stop.load(Ordering::Relaxed) {
        // HDR turned on/off: reopen asking for the matching format.
        if dup.is_some() && hdr.want_fp16() != dup_fp16 {
            dup = None;
        }
        let Some(d) = dup.as_ref() else {
            dup_fp16 = hdr.want_fp16();
            match open(device, output, dup_fp16) {
                Ok(d) => {
                    if lost_logged {
                        crate::log!("Desktop Duplication back");
                    }
                    lost_logged = false;
                    dup = Some(d);
                    new_dup = true;
                }
                // Lock screen, UAC prompt, exclusive fullscreen mode change...
                Err(_) => std::thread::sleep(Duration::from_millis(250)),
            }
            continue;
        };
        if new_dup {
            new_dup = false;
            let dd = unsafe { d.GetDesc() };
            turns = quarter_turns(dd.Rotation);
        }

        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut res: Option<IDXGIResource> = None;
        match unsafe { d.AcquireNextFrame(100, &mut info, &mut res) } {
            Ok(()) => {}
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => continue,
            Err(e) => {
                if !lost_logged {
                    crate::log!("Desktop Duplication lost ({e}), reopening");
                    lost_logged = true;
                }
                dup = None;
                continue;
            }
        }

        let mut changed = false;
        if info.LastPresentTime != 0 {
            if let Some(t) = res.as_ref().and_then(|r| r.cast::<ID3D11Texture2D>().ok()) {
                let mut td = D3D11_TEXTURE2D_DESC::default();
                unsafe { t.GetDesc(&mut td) };
                // New mode (game resolution, rotation, ...): new raw texture.
                if raw.as_ref().is_none_or(|r| (r.w, r.h) != (td.Width, td.Height)) {
                    raw = None;
                    tone = None;
                    have_frame = false;
                    match make_raw(device, td.Width, td.Height) {
                        Ok(r) => raw = Some(r),
                        Err(e) => crate::log!("Desktop Duplication: frame texture {}x{} failed: {e}", td.Width, td.Height),
                    }
                }
                if let Some(rw) = raw.as_ref() {
                    if td.Format == DXGI_FORMAT_R16G16B16A16_FLOAT {
                        if tone.is_none() && !hdr.broken.load(Ordering::Relaxed) {
                            match ToneMap::new(device, &rw.tex, rw.w, rw.h) {
                                Ok(t) => tone = Some(t),
                                Err(e) => {
                                    crate::log!("HDR tone map unavailable: {e}");
                                    hdr.broken.store(true, Ordering::Relaxed);
                                }
                            }
                        }
                        if let Some(tm) = tone.as_mut() {
                            tm.run(&ctx, &t, rw.w, rw.h, hdr.info());
                            changed = true;
                        }
                    } else {
                        unsafe { ctx.CopySubresourceRegion(&rw.tex, 0, 0, 0, 0, &t, 0, None) };
                        changed = true;
                    }
                    have_frame |= changed;
                }
            }
        }
        if info.LastMouseUpdateTime != 0 {
            draw.visible = info.PointerPosition.Visible.as_bool();
            draw.x = info.PointerPosition.Position.x;
            draw.y = info.PointerPosition.Position.y;
            changed = true;
        }
        if info.PointerShapeBufferSize > 0 {
            shape_buf.resize(info.PointerShapeBufferSize as usize, 0);
            let mut need = 0u32;
            let mut si = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
            let r = unsafe { d.GetFramePointerShape(shape_buf.len() as u32, shape_buf.as_mut_ptr() as *mut _, &mut need, &mut si) };
            if r.is_ok() {
                if let Err(e) = draw.set_shape(device, &si, &shape_buf) {
                    crate::log!("Pointer shape: {e}");
                }
            }
        }
        drop(res);
        let _ = unsafe { d.ReleaseFrame() };

        let Some(rw) = raw.as_ref() else { continue };
        if changed && have_frame {
            // The desktop as the user sees it (rotation undone).
            let (dw, dh) = if turns % 2 == 1 { (rw.h, rw.w) } else { (rw.w, rw.h) };
            let layout = (dw, dh, turns);
            if layout != last_layout {
                last_layout = layout;
                if (dw, dh) == (width, height) && turns == 0 {
                    crate::log!("Desktop Duplication frames {dw}x{dh}, output {width}x{height}");
                } else {
                    crate::log!(
                        "Desktop Duplication frames {}x{} (rotation {}), scaling to fit {width}x{height}",
                        rw.w,
                        rw.h,
                        turns * 90
                    );
                }
            }
            unsafe {
                if mutex.AcquireSync(0, 100).is_err() {
                    continue;
                }
                let (s, ox, oy) = if (dw, dh) == (width, height) && turns == 0 {
                    ctx.CopyResource(out, &rw.tex);
                    (1.0, 0.0, 0.0)
                } else {
                    let (s, ox, oy) = fit(dw, dh, width, height);
                    draw.blit(&ctx, &rw.srv, ox, oy, dw as f32 * s, dh as f32 * s, turns);
                    (s, ox, oy)
                };
                draw.pointer(&ctx, s, ox, oy);
                let _ = mutex.ReleaseSync(0);
            }
            note.signal();
        }
    }
}

fn make_raw(device: &ID3D11Device, w: u32, h: u32) -> Result<Raw> {
    let tex = tex(device, w, h, (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32, 0, None)?;
    let mut srv = None;
    unsafe { device.CreateShaderResourceView(&tex, None, Some(&mut srv))? };
    Ok(Raw { tex, srv: srv.unwrap(), w, h })
}

/// Drawing into the hub texture: the scaled desktop, and the mouse pointer as
/// two small BGRA layers: one alpha blended, one XORed with the screen (the
/// inverting parts of text and monochrome cursors).
struct Draw {
    vs: ID3D11VertexShader,
    ps_pointer: ID3D11PixelShader,
    ps_blit: ID3D11PixelShader,
    cb: ID3D11Buffer,
    sampler: ID3D11SamplerState,
    blend: ID3D11BlendState,
    xor: ID3D11BlendState,
    rtv: ID3D11RenderTargetView,
    layers: [Option<ID3D11ShaderResourceView>; 2],
    w: u32,
    h: u32,
    visible: bool,
    x: i32,
    y: i32,
}

const SHADER: &str = r#"
Texture2D<float4> src : register(t0);
SamplerState smp : register(s0);
cbuffer P : register(b0) { float2 origin; float2 size; uint turns; uint3 pad; };

float4 vs(uint id : SV_VertexID) : SV_Position {
    float2 uv = float2((id << 1) & 2, id & 2);
    return float4(uv * float2(2, -2) + float2(-1, 1), 0, 1);
}

float4 pointer(float4 pos : SV_Position) : SV_Target {
    return src.Sample(smp, (pos.xy - origin) / size);
}

// Desktop position -> scan-out texture position, undoing the monitor's rotation.
float4 blit(float4 pos : SV_Position) : SV_Target {
    float2 uv = (pos.xy - origin) / size;
    if (turns == 1) uv = float2(uv.y, 1 - uv.x);
    else if (turns == 2) uv = 1 - uv;
    else if (turns == 3) uv = float2(1 - uv.y, uv.x);
    return float4(src.Sample(smp, uv).rgb, 1);
}
"#;

#[repr(C)]
struct Params {
    origin: [f32; 2],
    size: [f32; 2],
    turns: u32,
    pad: [u32; 3],
}

impl Draw {
    fn new(device: &ID3D11Device, target: &ID3D11Texture2D) -> Result<Draw> {
        unsafe {
            let vs_code = compile(s!("vs"), s!("vs_5_0"))?;
            let pointer_code = compile(s!("pointer"), s!("ps_5_0"))?;
            let blit_code = compile(s!("blit"), s!("ps_5_0"))?;
            let mut vs = None;
            device.CreateVertexShader(blob(&vs_code), None, Some(&mut vs))?;
            let mut ps_pointer = None;
            device.CreatePixelShader(blob(&pointer_code), None, Some(&mut ps_pointer))?;
            let mut ps_blit = None;
            device.CreatePixelShader(blob(&blit_code), None, Some(&mut ps_blit))?;
            let cb_desc = D3D11_BUFFER_DESC {
                ByteWidth: std::mem::size_of::<Params>() as u32,
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                ..Default::default()
            };
            let mut cb = None;
            device.CreateBuffer(&cb_desc, None, Some(&mut cb))?;
            let sd = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MaxLOD: f32::MAX,
                ..Default::default()
            };
            let mut sampler = None;
            device.CreateSamplerState(&sd, Some(&mut sampler))?;
            let blend_state = |src: D3D11_BLEND, dst: D3D11_BLEND| -> Result<ID3D11BlendState> {
                let mut d = D3D11_BLEND_DESC::default();
                d.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
                    BlendEnable: true.into(),
                    SrcBlend: src,
                    DestBlend: dst,
                    BlendOp: D3D11_BLEND_OP_ADD,
                    SrcBlendAlpha: D3D11_BLEND_ZERO,
                    DestBlendAlpha: D3D11_BLEND_ONE,
                    BlendOpAlpha: D3D11_BLEND_OP_ADD,
                    RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
                };
                let mut b = None;
                device.CreateBlendState(&d, Some(&mut b))?;
                Ok(b.unwrap())
            };
            // src * (1 - dst) + dst * (1 - src): XOR for black/white, keeps the screen where src is 0.
            let xor = blend_state(D3D11_BLEND_INV_DEST_COLOR, D3D11_BLEND_INV_SRC_COLOR)?;
            let blend = blend_state(D3D11_BLEND_SRC_ALPHA, D3D11_BLEND_INV_SRC_ALPHA)?;
            let mut rtv = None;
            device.CreateRenderTargetView(target, None, Some(&mut rtv))?;
            Ok(Draw {
                vs: vs.unwrap(),
                ps_pointer: ps_pointer.unwrap(),
                ps_blit: ps_blit.unwrap(),
                cb: cb.unwrap(),
                sampler: sampler.unwrap(),
                blend,
                xor,
                rtv: rtv.unwrap(),
                layers: [None, None],
                w: 0,
                h: 0,
                visible: false,
                x: 0,
                y: 0,
            })
        }
    }

    fn set_shape(&mut self, device: &ID3D11Device, si: &DXGI_OUTDUPL_POINTER_SHAPE_INFO, buf: &[u8]) -> Result<()> {
        let (w, pitch) = (si.Width as usize, si.Pitch as usize);
        let mono = si.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32;
        let h = if mono { si.Height as usize / 2 } else { si.Height as usize };
        if w == 0 || h == 0 {
            self.layers = [None, None];
            return Ok(());
        }
        let mut color = vec![0u8; w * h * 4];
        let mut xor = vec![0u8; w * h * 4];
        let mut any_xor = false;
        for y in 0..h {
            for x in 0..w {
                let o = (y * w + x) * 4;
                if mono {
                    let bit = |row: usize| (buf.get(row * pitch + x / 8).copied().unwrap_or(0) >> (7 - x % 8)) & 1;
                    let (and, xr) = (bit(y), bit(y + h));
                    match (and, xr) {
                        (0, 0) => color[o..o + 4].copy_from_slice(&[0, 0, 0, 255]),
                        (0, _) => color[o..o + 4].copy_from_slice(&[255, 255, 255, 255]),
                        (_, 0) => {}
                        _ => {
                            xor[o..o + 4].copy_from_slice(&[255, 255, 255, 255]);
                            any_xor = true;
                        }
                    }
                } else {
                    let i = y * pitch + x * 4;
                    let Some(p) = buf.get(i..i + 4) else { continue };
                    if si.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32 {
                        // Alpha 0: draw the colour. 0xFF: XOR it with the screen.
                        if p[3] == 0 {
                            color[o..o + 4].copy_from_slice(&[p[0], p[1], p[2], 255]);
                        } else if p[0] | p[1] | p[2] != 0 {
                            xor[o..o + 4].copy_from_slice(&[p[0], p[1], p[2], 255]);
                            any_xor = true;
                        }
                    } else {
                        color[o..o + 4].copy_from_slice(p);
                    }
                }
            }
        }
        let srv = |data: &[u8]| -> Result<ID3D11ShaderResourceView> {
            let t = tex(device, w as u32, h as u32, D3D11_BIND_SHADER_RESOURCE.0 as u32, 0, Some(data))?;
            let mut v = None;
            unsafe { device.CreateShaderResourceView(&t, None, Some(&mut v))? };
            Ok(v.unwrap())
        };
        self.layers = [Some(srv(&color)?), if any_xor { Some(srv(&xor)?) } else { None }];
        self.w = w as u32;
        self.h = h as u32;
        Ok(())
    }

    /// One full-screen-triangle pass of `ps` over the `w`x`h` rect at (x, y).
    #[allow(clippy::too_many_arguments)]
    unsafe fn pass(&self, ctx: &ID3D11DeviceContext, ps: &ID3D11PixelShader, srv: &ID3D11ShaderResourceView, x: f32, y: f32, w: f32, h: f32, turns: u32, blend: Option<&ID3D11BlendState>) {
        let p = Params { origin: [x, y], size: [w, h], turns, pad: [0; 3] };
        ctx.UpdateSubresource(&self.cb, 0, None, &p as *const Params as *const _, 0, 0);
        ctx.IASetInputLayout(None);
        ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        ctx.VSSetShader(&self.vs, None);
        ctx.PSSetShader(ps, None);
        ctx.PSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
        ctx.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
        ctx.PSSetShaderResources(0, Some(&[Some(srv.clone())]));
        ctx.RSSetState(None);
        ctx.OMSetBlendState(blend, None, 0xffff_ffff);
        ctx.OMSetRenderTargets(Some(&[Some(self.rtv.clone())]), None);
        ctx.RSSetViewports(Some(&[D3D11_VIEWPORT { TopLeftX: x, TopLeftY: y, Width: w, Height: h, MinDepth: 0.0, MaxDepth: 1.0 }]));
        ctx.Draw(3, 0);
        ctx.OMSetBlendState(None, None, 0xffff_ffff);
        ctx.OMSetRenderTargets(None, None);
        ctx.PSSetShaderResources(0, Some(&[None]));
    }

    /// Clears the hub texture to black and draws the desktop scaled into the
    /// `w`x`h` rect at (x, y), undoing `turns` quarter turns of rotation.
    /// Call with its keyed mutex held.
    #[allow(clippy::too_many_arguments)]
    unsafe fn blit(&self, ctx: &ID3D11DeviceContext, srv: &ID3D11ShaderResourceView, x: f32, y: f32, w: f32, h: f32, turns: u32) {
        ctx.ClearRenderTargetView(&self.rtv, &[0.0, 0.0, 0.0, 1.0]);
        self.pass(ctx, &self.ps_blit, srv, x, y, w, h, turns, None);
    }

    /// Draws the pointer into the hub texture, with the desktop's scale and
    /// offset. Call with its keyed mutex held.
    unsafe fn pointer(&self, ctx: &ID3D11DeviceContext, scale: f32, ox: f32, oy: f32) {
        if !self.visible || self.layers[0].is_none() || !crate::user_settings::capture_cursor() {
            return;
        }
        // DXGI gives the shape's top-left corner (hot spot already applied).
        let (x, y) = (ox + self.x as f32 * scale, oy + self.y as f32 * scale);
        let (w, h) = (self.w as f32 * scale, self.h as f32 * scale);
        for (layer, state) in self.layers.iter().zip([&self.blend, &self.xor]) {
            if let Some(srv) = layer {
                self.pass(ctx, &self.ps_pointer, srv, x, y, w, h, 0, Some(state));
            }
        }
    }
}

unsafe fn compile(entry: PCSTR, target: PCSTR) -> Result<ID3DBlob> {
    let mut code = None;
    let mut errors = None;
    let r = D3DCompile(SHADER.as_ptr() as *const _, SHADER.len(), s!("dupl.hlsl"), None, None, entry, target, 0, 0, &mut code, Some(&mut errors));
    if let Err(e) = r {
        if let Some(err) = errors {
            let msg = std::slice::from_raw_parts(err.GetBufferPointer() as *const u8, err.GetBufferSize());
            crate::log!("Capture shader: {}", String::from_utf8_lossy(msg));
        }
        return Err(e);
    }
    Ok(code.unwrap())
}

unsafe fn blob(b: &ID3DBlob) -> &[u8] {
    std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize())
}
