//! Windows 10 capture without the yellow border: DXGI Desktop Duplication.
//! Like WGC, Windows hands us the composed desktop of one monitor, so nothing
//! is injected into games. Windows 10 always draws WGC's border; duplication
//! has none. The mouse pointer isn't in the image, so it's drawn on top here.
//!
//! Windows allows one duplication of a monitor per process, and the recorder
//! and Share often capture the same one. So each monitor has one `Hub`: a
//! thread with its own D3D device that duplicates into a shared texture
//! (desktop + pointer). Every `Dupl` (recorder, Share) opens that texture on
//! its own device and copies new frames into its `latest`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, Weak};
use std::thread::JoinHandle;
use std::time::Duration;

use windows::core::{s, Interface, Result, PCSTR};
use windows::Win32::Foundation::{E_FAIL, HANDLE, HMODULE};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{ID3DBlob, D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::UI::HiDpi::{SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};

use crate::hdr::{self, HdrState, ToneMap};

fn err(msg: &str) -> windows::core::Error {
    windows::core::Error::new(E_FAIL, msg)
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
        // Real pixels, not DPI-scaled: without this, a 125% scaled 4K screen
        // reads as 3072x1728 and only its top-left part gets captured.
        let rect = unsafe {
            let prev = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let d = output.GetDesc();
            SetThreadDpiAwarenessContext(prev);
            d?
        }
        .DesktopCoordinates;
        let (width, height) = ((rect.right - rect.left).max(1) as u32, (rect.bottom - rect.top).max(1) as u32);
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
}

impl Dupl {
    /// Starts duplicating `hmon` into `latest` (on `device`). Fails if the
    /// monitor isn't on `device`'s GPU or Windows refuses duplication; the
    /// caller then uses WGC.
    pub fn start(device: &ID3D11Device, hmon: HMONITOR, latest: &ID3D11Texture2D, frames: Arc<AtomicU64>) -> Result<Dupl> {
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
        let mut ld = D3D11_TEXTURE2D_DESC::default();
        unsafe { latest.GetDesc(&mut ld) };
        let (w, h) = (ld.Width.min(hub.width), ld.Height.min(hub.height));
        let refs = Refs { device: device.clone(), latest: latest.clone(), shared, mutex };
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let thread = std::thread::Builder::new()
            .name("dupl-copy".into())
            .spawn(move || {
                let r = refs;
                let Ok(ctx) = (unsafe { r.device.GetImmediateContext() }) else { return };
                let bx = D3D11_BOX { left: 0, top: 0, front: 0, right: w, bottom: h, back: 1 };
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
                        ctx.CopySubresourceRegion(&r.latest, 0, 0, 0, 0, &r.shared, 0, Some(&bx));
                        let _ = r.mutex.ReleaseSync(0);
                    }
                    frames.fetch_add(1, Ordering::Release);
                }
                // `hub` drops here; the last one stops the duplication.
            })
            .map_err(|e| err(&e.to_string()))?;
        Ok(Dupl { stop, thread: Some(thread) })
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
    unsafe {
        // DuplicateOutput1 needs a per-monitor DPI aware caller.
        let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let setup = (|| -> Result<_> {
        let ctx = unsafe { device.GetImmediateContext()? };
        let mutex: IDXGIKeyedMutex = out.cast()?;
        let desk = tex(device, width, height, (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32, 0, None)?;
        let pointer = Pointer::new(device, out)?;
        let fp16 = hdr.want_fp16();
        let dup = open(device, output, fp16)?;
        Ok((ctx, mutex, desk, pointer, dup, fp16))
    })();
    let (ctx, mutex, desk, mut pointer, dup, mut dup_fp16) = match setup {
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
    let mut tone: Option<ToneMap> = None;
    let mut have_frame = false;
    let mut lost_logged = false;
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
                }
                // Lock screen, UAC prompt, exclusive fullscreen mode change...
                Err(_) => std::thread::sleep(Duration::from_millis(250)),
            }
            continue;
        };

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
                let (w, h) = (td.Width.min(width), td.Height.min(height));
                if td.Format == DXGI_FORMAT_R16G16B16A16_FLOAT {
                    if tone.is_none() && !hdr.broken.load(Ordering::Relaxed) {
                        match ToneMap::new(device, &desk, width, height) {
                            Ok(t) => tone = Some(t),
                            Err(e) => {
                                crate::log!("HDR tone map unavailable: {e}");
                                hdr.broken.store(true, Ordering::Relaxed);
                            }
                        }
                    }
                    if let Some(tm) = tone.as_mut() {
                        tm.run(&ctx, &t, w, h, hdr.info());
                        changed = true;
                    }
                } else {
                    let bx = D3D11_BOX { left: 0, top: 0, front: 0, right: w, bottom: h, back: 1 };
                    unsafe { ctx.CopySubresourceRegion(&desk, 0, 0, 0, 0, &t, 0, Some(&bx)) };
                    changed = true;
                }
                have_frame |= changed;
            }
        }
        if info.LastMouseUpdateTime != 0 {
            pointer.visible = info.PointerPosition.Visible.as_bool();
            pointer.x = info.PointerPosition.Position.x;
            pointer.y = info.PointerPosition.Position.y;
            changed = true;
        }
        if info.PointerShapeBufferSize > 0 {
            shape_buf.resize(info.PointerShapeBufferSize as usize, 0);
            let mut need = 0u32;
            let mut si = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
            let r = unsafe { d.GetFramePointerShape(shape_buf.len() as u32, shape_buf.as_mut_ptr() as *mut _, &mut need, &mut si) };
            if r.is_ok() {
                if let Err(e) = pointer.set_shape(device, &si, &shape_buf) {
                    crate::log!("Pointer shape: {e}");
                }
            }
        }
        drop(res);
        let _ = unsafe { d.ReleaseFrame() };

        if changed && have_frame {
            unsafe {
                if mutex.AcquireSync(0, 100).is_err() {
                    continue;
                }
                ctx.CopyResource(out, &desk);
                pointer.draw(&ctx);
                let _ = mutex.ReleaseSync(0);
            }
            note.signal();
        }
    }
}

/// The mouse pointer, as two small BGRA layers: one alpha blended, one XORed
/// with the screen (the inverting parts of text and monochrome cursors).
struct Pointer {
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    cb: ID3D11Buffer,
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
cbuffer P : register(b0) { float2 origin; float2 pad; };

float4 vs(uint id : SV_VertexID) : SV_Position {
    float2 uv = float2((id << 1) & 2, id & 2);
    return float4(uv * float2(2, -2) + float2(-1, 1), 0, 1);
}

float4 ps(float4 pos : SV_Position) : SV_Target {
    return src.Load(int3(pos.xy - origin, 0));
}
"#;

#[repr(C)]
struct Params {
    origin: [f32; 2],
    pad: [f32; 2],
}

impl Pointer {
    fn new(device: &ID3D11Device, target: &ID3D11Texture2D) -> Result<Pointer> {
        unsafe {
            let vs_code = compile(s!("vs"), s!("vs_5_0"))?;
            let ps_code = compile(s!("ps"), s!("ps_5_0"))?;
            let mut vs = None;
            device.CreateVertexShader(blob(&vs_code), None, Some(&mut vs))?;
            let mut ps = None;
            device.CreatePixelShader(blob(&ps_code), None, Some(&mut ps))?;
            let cb_desc = D3D11_BUFFER_DESC {
                ByteWidth: std::mem::size_of::<Params>() as u32,
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                ..Default::default()
            };
            let mut cb = None;
            device.CreateBuffer(&cb_desc, None, Some(&mut cb))?;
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
            Ok(Pointer {
                vs: vs.unwrap(),
                ps: ps.unwrap(),
                cb: cb.unwrap(),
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

    /// Draws the pointer into the hub texture. Call with its keyed mutex held.
    unsafe fn draw(&self, ctx: &ID3D11DeviceContext) {
        if !self.visible || self.layers[0].is_none() || !crate::user_settings::capture_cursor() {
            return;
        }
        // DXGI gives the shape's top-left corner (hot spot already applied).
        let (x, y) = (self.x, self.y);
        let p = Params { origin: [x as f32, y as f32], pad: [0.0; 2] };
        ctx.UpdateSubresource(&self.cb, 0, None, &p as *const Params as *const _, 0, 0);
        ctx.IASetInputLayout(None);
        ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        ctx.VSSetShader(&self.vs, None);
        ctx.PSSetShader(&self.ps, None);
        ctx.PSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
        ctx.RSSetState(None);
        ctx.OMSetRenderTargets(Some(&[Some(self.rtv.clone())]), None);
        ctx.RSSetViewports(Some(&[D3D11_VIEWPORT {
            TopLeftX: x as f32,
            TopLeftY: y as f32,
            Width: self.w as f32,
            Height: self.h as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        }]));
        for (layer, state) in self.layers.iter().zip([&self.blend, &self.xor]) {
            if let Some(srv) = layer {
                ctx.PSSetShaderResources(0, Some(&[Some(srv.clone())]));
                ctx.OMSetBlendState(state, None, 0xffff_ffff);
                ctx.Draw(3, 0);
            }
        }
        ctx.OMSetBlendState(None, None, 0xffff_ffff);
        ctx.OMSetRenderTargets(None, None);
        ctx.PSSetShaderResources(0, Some(&[None]));
    }
}

unsafe fn compile(entry: PCSTR, target: PCSTR) -> Result<ID3DBlob> {
    let mut code = None;
    let mut errors = None;
    let r = D3DCompile(SHADER.as_ptr() as *const _, SHADER.len(), s!("pointer.hlsl"), None, None, entry, target, 0, 0, &mut code, Some(&mut errors));
    if let Err(e) = r {
        if let Some(err) = errors {
            let msg = std::slice::from_raw_parts(err.GetBufferPointer() as *const u8, err.GetBufferSize());
            crate::log!("Pointer shader: {}", String::from_utf8_lossy(msg));
        }
        return Err(e);
    }
    Ok(code.unwrap())
}

unsafe fn blob(b: &ID3DBlob) -> &[u8] {
    std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize())
}
