//! Screen capture with Windows.Graphics.Capture (WGC). This is the API Discord
//! and OBS's "Display Capture (WGC)" use: the compositor hands us a GPU texture
//! of the monitor. Nothing is injected into any game, so anti-cheat has nothing
//! to object to.
//!
//! Each new frame is copied GPU-to-GPU into `latest`, and the video thread
//! samples `latest` at a fixed rate. Capture rate never drives encode rate.
//!
//! When the monitor is in HDR mode the pool delivers FP16 frames instead, and
//! hdr.rs tone maps them into `latest`, so `latest` is always SDR BGRA8.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use windows::core::{factory, h, IInspectable, Interface, Result};
use windows::Foundation::Metadata::ApiInformation;
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureAccess, GraphicsCaptureAccessKind, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Security::Authorization::AppCapabilityAccess::AppCapabilityAccessStatus;
use windows::Win32::Foundation::POINT;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{MonitorFromPoint, MONITOR_DEFAULTTOPRIMARY};
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;

use crate::config;
use crate::hdr::{self, HdrState, ToneMap};

fn pool_format(fp16: bool) -> DirectXPixelFormat {
    if fp16 { DirectXPixelFormat::R16G16B16A16Float } else { DirectXPixelFormat::B8G8R8A8UIntNormalized }
}

/// Windows 11 lets the app hide the yellow capture border. Windows 10 doesn't.
pub fn can_hide_border() -> bool {
    static OK: OnceLock<bool> = OnceLock::new();
    *OK.get_or_init(|| {
        let present = ApiInformation::IsPropertyPresent(h!("Windows.Graphics.Capture.GraphicsCaptureSession"), h!("IsBorderRequired"))
            .unwrap_or(false);
        if !present {
            crate::log!("Capture border can't be hidden on this Windows version");
            return false;
        }
        match GraphicsCaptureAccess::RequestAccessAsync(GraphicsCaptureAccessKind::Borderless).and_then(|op| op.join()) {
            Ok(AppCapabilityAccessStatus::Allowed) => true,
            Ok(s) => {
                crate::log!("Borderless capture not allowed ({s:?})");
                false
            }
            Err(e) => {
                crate::log!("Borderless capture not available: {e}");
                false
            }
        }
    })
}

/// Turns off the yellow capture border where Windows allows it.
pub fn hide_border(session: &GraphicsCaptureSession) {
    if can_hide_border() {
        if let Err(e) = session.SetIsBorderRequired(false) {
            crate::log!("Couldn't hide capture border: {e}");
        }
    }
}

/// Capture with Desktop Duplication instead of WGC: on Windows 10, where WGC
/// always shows the border. AFTERLIGHT_DUPL=1 forces it (for testing).
pub fn use_duplication() -> bool {
    std::env::var_os("AFTERLIGHT_DUPL").is_some_and(|v| v == "1") || !can_hide_border()
}

pub(crate) enum Backend {
    Wgc { session: GraphicsCaptureSession, pool: Direct3D11CaptureFramePool },
    Dupl(crate::dupl::Dupl),
}

impl Backend {
    pub(crate) fn stop(&self) {
        match self {
            Backend::Wgc { session, pool } => {
                let _ = session.Close();
                let _ = pool.Close();
            }
            Backend::Dupl(d) => d.stop(),
        }
    }
}

pub struct Capture {
    backend: Backend,
    /// GPU texture holding the newest captured frame (BGRA, monitor size).
    pub latest: ID3D11Texture2D,
    pub width: u32,
    pub height: u32,
    /// Incremented for every frame copied into `latest`.
    pub frames: Arc<AtomicU64>,
    hdr_stop: Arc<AtomicBool>,
}

impl Capture {
    pub fn start_primary_monitor(device: &ID3D11Device) -> Result<Capture> {
        unsafe {
            let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
            let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
            let item: GraphicsCaptureItem = interop.CreateForMonitor(hmon)?;
            let size = item.Size()?;
            let (width, height) = (size.Width as u32, size.Height as u32);
            crate::log!("Capturing primary monitor {width}x{height}");
            let hdr_info = hdr::monitor_hdr(hmon);
            if let Some(i) = hdr_info {
                crate::log!("HDR on (SDR white {:.0} nits, peak {:.0} nits): tone mapping to SDR", i.sdr_white, i.peak);
            }
            let hdr_state = HdrState::new(hdr_info);

            let dxgi: IDXGIDevice = device.cast()?;
            let winrt_dev: IDirect3DDevice = CreateDirect3D11DeviceFromDXGIDevice(&dxgi)?.cast()?;

            if use_duplication() {
                let frames = Arc::new(AtomicU64::new(0));
                match crate::dupl::Dupl::start(device, hmon, frames.clone()) {
                    Ok(d) => {
                        // The hub's size wins: it's the monitor's real desktop size,
                        // and `latest` must match it or frames get cropped.
                        crate::log!("Capturing with Desktop Duplication (no border): {}x{} (WGC size {width}x{height})", d.width, d.height);
                        let (latest, width, height) = (d.latest.clone(), d.width, d.height);
                        // The duplication watches HDR itself.
                        let hdr_stop = Arc::new(AtomicBool::new(true));
                        return Ok(Capture { backend: Backend::Dupl(d), latest, width, height, frames, hdr_stop });
                    }
                    Err(e) => crate::log!("Desktop Duplication unavailable ({e}), using WGC"),
                }
            }

            let desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut latest = None;
            device.CreateTexture2D(&desc, None, Some(&mut latest))?;
            let latest = latest.unwrap();

            // Free-threaded pool: FrameArrived fires on a worker thread, no
            // dispatcher/message loop needed. 2 buffers is what OBS uses.
            let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
                &winrt_dev,
                pool_format(hdr_state.want_fp16()),
                2,
                size,
            )?;
            let session = pool.CreateCaptureSession(&item)?;
            hide_border(&session);
            let cursor_on = crate::user_settings::capture_cursor();
            let _ = session.SetIsCursorCaptureEnabled(cursor_on);
            let cursor_session = session.clone();
            let cursor_last = AtomicBool::new(cursor_on);
            // Win 11 24H2+: don't deliver more frames than we encode (saves
            // work on high-refresh monitors). Older builds just ignore this.
            let interval = windows::Foundation::TimeSpan {
                Duration: crate::clock::HNS_PER_SEC / config::FPS as i64,
            };
            if let Err(e) = session.SetMinUpdateInterval(interval) {
                crate::log!("SetMinUpdateInterval not available: {e}");
            }

            let frames = Arc::new(AtomicU64::new(0));
            // D3D11 objects aren't marked Send in the bindings, but the device is
            // multithread-protected (see d3d.rs), so using them from the
            // capture callback thread is safe.
            struct GpuRefs {
                device: ID3D11Device,
                ctx: ID3D11DeviceContext,
                latest: ID3D11Texture2D,
                winrt_dev: IDirect3DDevice,
                // Built on the first HDR frame, so SDR users never pay for it.
                tone: std::sync::Mutex<Option<ToneMap>>,
            }
            unsafe impl Send for GpuRefs {}
            let gpu = GpuRefs {
                device: device.clone(),
                ctx: device.GetImmediateContext()?,
                latest: latest.clone(),
                winrt_dev: winrt_dev.clone(),
                tone: std::sync::Mutex::new(None),
            };
            let handler_frames = frames.clone();
            let handler_hdr = hdr_state.clone();
            let cur = std::sync::Mutex::new((size, hdr_state.want_fp16()));
            pool.FrameArrived(&TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(
                move |sender, _| {
                    let Some(pool) = sender.as_ref() else { return Ok(()) };
                    // Setting changed: applies from the next frame.
                    let want = crate::user_settings::capture_cursor();
                    if cursor_last.swap(want, Ordering::Relaxed) != want {
                        let _ = cursor_session.SetIsCursorCaptureEnabled(want);
                    }
                    let frame = match pool.TryGetNextFrame() {
                        Ok(f) => f,
                        Err(_) => return Ok(()),
                    };
                    let content = frame.ContentSize()?;
                    let surface = frame.Surface()?;
                    let access: IDirect3DDxgiInterfaceAccess = surface.cast()?;
                    let tex: ID3D11Texture2D = access.GetInterface()?;
                    let w = (content.Width as u32).min(width);
                    let h = (content.Height as u32).min(height);
                    let g = &gpu;
                    let mut desc = D3D11_TEXTURE2D_DESC::default();
                    tex.GetDesc(&mut desc);
                    if desc.Format == DXGI_FORMAT_R16G16B16A16_FLOAT {
                        let mut tone = g.tone.lock().unwrap();
                        if tone.is_none() && !handler_hdr.broken.load(Ordering::Relaxed) {
                            match ToneMap::new(&g.device, &g.latest, width, height) {
                                Ok(t) => *tone = Some(t),
                                Err(e) => {
                                    // Fall back to plain BGRA capture (Windows' own conversion).
                                    crate::log!("HDR tone map unavailable: {e}");
                                    handler_hdr.broken.store(true, Ordering::Relaxed);
                                }
                            }
                        }
                        if let Some(t) = tone.as_mut() {
                            t.run(&g.ctx, &tex, w, h, handler_hdr.info());
                            handler_frames.fetch_add(1, Ordering::Release);
                        }
                    } else {
                        let bx = D3D11_BOX { left: 0, top: 0, front: 0, right: w, bottom: h, back: 1 };
                        g.ctx.CopySubresourceRegion(&g.latest, 0, 0, 0, 0, &tex, 0, Some(&bx));
                        handler_frames.fetch_add(1, Ordering::Release);
                    }
                    drop(frame);
                    // Resolution changed (e.g. a game switched modes) or HDR was
                    // turned on/off: rebuild the pool.
                    let fp16 = handler_hdr.want_fp16();
                    let mut cs = cur.lock().unwrap();
                    if content.Width != cs.0.Width || content.Height != cs.0.Height || fp16 != cs.1 {
                        if fp16 != cs.1 {
                            crate::log!("Capture format now {}", if fp16 { "FP16 (HDR)" } else { "BGRA8" });
                        } else {
                            crate::log!("Capture size changed to {}x{}", content.Width, content.Height);
                        }
                        *cs = (content, fp16);
                        let _ = pool.Recreate(&gpu.winrt_dev, pool_format(fp16), 2, content);
                    }
                    Ok(())
                },
            ))?;
            session.StartCapture()?;

            let hdr_stop = Arc::new(AtomicBool::new(false));
            hdr::watch(hmon, hdr_state, hdr_stop.clone());

            Ok(Capture { backend: Backend::Wgc { session, pool }, latest, width, height, frames, hdr_stop })
        }
    }

    pub fn stop(&self) {
        self.hdr_stop.store(true, Ordering::Relaxed);
        self.backend.stop();
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.hdr_stop.store(true, Ordering::Relaxed);
    }
}
