//! Monitor capture with Windows.Graphics.Capture, the same non-injecting API
//! the recorder and Discord use, so it is safe with anti-cheat. Each new frame
//! is copied GPU-to-GPU into `latest`; the video thread samples it at a fixed rate.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use windows::core::{factory, IInspectable, Interface, Result, BOOL};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::{LPARAM, RECT};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::core::PCWSTR;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;

use crate::capture::{use_duplication, Backend};
use crate::hdr::{self, HdrState, ToneMap};

const MONITORINFOF_PRIMARY: u32 = 1;

fn pool_format(fp16: bool) -> DirectXPixelFormat {
    if fp16 { DirectXPixelFormat::R16G16B16A16Float } else { DirectXPixelFormat::B8G8R8A8UIntNormalized }
}

pub struct Monitor {
    pub handle: HMONITOR,
    pub label: String,
    /// Desktop rectangle (for previews).
    pub rect: RECT,
    /// Real resolution in pixels (not DPI-scaled).
    pub width: u32,
    pub height: u32,
}

/// Monitors with the primary one first, then in Windows' order.
pub fn monitors() -> Vec<Monitor> {
    unsafe extern "system" fn cb(h: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
        let list = &mut *(data.0 as *mut Vec<HMONITOR>);
        list.push(h);
        BOOL(1)
    }
    let mut handles: Vec<HMONITOR> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(cb), LPARAM(&mut handles as *mut _ as isize));
    }
    let mut out: Vec<(bool, Monitor)> = handles
        .into_iter()
        .enumerate()
        .map(|(i, h)| unsafe {
            let mut info = MONITORINFOEXW::default();
            info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
            let ok = GetMonitorInfoW(h, &mut info as *mut MONITORINFOEXW as *mut MONITORINFO).as_bool();
            let r = info.monitorInfo.rcMonitor;
            let primary = ok && info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0;
            let (mut width, mut height) = ((r.right - r.left).max(0) as u32, (r.bottom - r.top).max(0) as u32);
            let mut mode = DEVMODEW { dmSize: std::mem::size_of::<DEVMODEW>() as u16, ..Default::default() };
            if EnumDisplaySettingsW(PCWSTR(info.szDevice.as_ptr()), ENUM_CURRENT_SETTINGS, &mut mode).as_bool() && mode.dmPelsWidth > 0 {
                (width, height) = (mode.dmPelsWidth, mode.dmPelsHeight);
            }
            let label = format!("Display {} ({}x{}){}", i + 1, width, height, if primary { ", main" } else { "" });
            (primary, Monitor { handle: h, label, rect: r, width, height })
        })
        .collect();
    out.sort_by_key(|(p, _)| !*p);
    out.into_iter().map(|(_, m)| m).collect()
}

/// A small picture of each monitor (same order as `monitors()`), as JPEG.
/// GDI copy of the desktop: cheap, no capture border, good enough to tell
/// screens apart. Exclusive-fullscreen games may show black.
pub fn thumbnails(max_w: u32) -> Vec<Option<(Vec<u8>, u32, u32)>> {
    let mons = monitors();
    unsafe {
        let screen = GetDC(None);
        let out = mons.iter().map(|m| thumbnail(screen, m, max_w)).collect();
        ReleaseDC(None, screen);
        out
    }
}

unsafe fn thumbnail(screen: HDC, m: &Monitor, max_w: u32) -> Option<(Vec<u8>, u32, u32)> {
    let (sw, sh) = (m.rect.right - m.rect.left, m.rect.bottom - m.rect.top);
    if sw <= 0 || sh <= 0 {
        return None;
    }
    let w = max_w.min(sw as u32).max(16);
    let h = ((w as u64 * sh as u64 / sw as u64) as u32).max(9);
    let dc = CreateCompatibleDC(Some(screen));
    let bmp = CreateCompatibleBitmap(screen, w as i32, h as i32);
    let old = SelectObject(dc, bmp.into());
    SetStretchBltMode(dc, HALFTONE);
    let _ = SetBrushOrgEx(dc, 0, 0, None);
    let ok = StretchBlt(dc, 0, 0, w as i32, h as i32, Some(screen), m.rect.left, m.rect.top, sw, sh, SRCCOPY).as_bool();
    let mut info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w as i32,
            biHeight: -(h as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut px = vec![0u8; (w * h * 4) as usize];
    SelectObject(dc, old);
    let lines = if ok { GetDIBits(dc, bmp, 0, h, Some(px.as_mut_ptr() as *mut _), &mut info, DIB_RGB_COLORS) } else { 0 };
    let _ = DeleteObject(bmp.into());
    let _ = DeleteDC(dc);
    if lines == 0 {
        return None;
    }
    for p in px.chunks_exact_mut(4) {
        p[3] = 255;
    }
    super::snapshot::encode_jpeg(&px, w, h).ok().map(|j| (j, w, h))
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
    pub fn start(device: &ID3D11Device, monitor_index: usize, fps: u32) -> Result<Capture> {
        unsafe {
            let mons = monitors();
            let mon = mons.get(monitor_index).or(mons.first()).ok_or_else(|| windows::core::Error::from_hresult(windows::Win32::Foundation::E_FAIL))?;
            let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
            let item: GraphicsCaptureItem = interop.CreateForMonitor(mon.handle)?;
            let size = item.Size()?;
            let (width, height) = (size.Width as u32, size.Height as u32);
            crate::log!("Capturing {} -> {width}x{height}", mon.label);
            // HDR monitor: capture FP16 and tone map to SDR (see hdr.rs).
            let hdr_info = hdr::monitor_hdr(mon.handle);
            if let Some(i) = hdr_info {
                crate::log!("HDR on (SDR white {:.0} nits, peak {:.0} nits): tone mapping to SDR", i.sdr_white, i.peak);
            }
            let hdr_state = HdrState::new(hdr_info);

            let dxgi: IDXGIDevice = device.cast()?;
            let winrt_dev: IDirect3DDevice = CreateDirect3D11DeviceFromDXGIDevice(&dxgi)?.cast()?;

            if use_duplication() {
                let frames = Arc::new(AtomicU64::new(0));
                match crate::dupl::Dupl::start(device, mon.handle, frames.clone()) {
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

            let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
                &winrt_dev,
                pool_format(hdr_state.want_fp16()),
                2,
                size,
            )?;
            let session = pool.CreateCaptureSession(&item)?;
            crate::capture::hide_border(&session);
            let cursor_on = crate::user_settings::capture_cursor();
            let _ = session.SetIsCursorCaptureEnabled(cursor_on);
            let cursor_session = session.clone();
            let cursor_last = AtomicBool::new(cursor_on);
            let interval = windows::Foundation::TimeSpan { Duration: crate::share::win::clock::HNS_PER_SEC / fps.max(1) as i64 };
            let _ = session.SetMinUpdateInterval(interval);

            let frames = Arc::new(AtomicU64::new(0));
            // The device is multithread-protected (d3d.rs), so using it from
            // the capture callback thread is safe.
            struct GpuRefs {
                device: ID3D11Device,
                ctx: ID3D11DeviceContext,
                latest: ID3D11Texture2D,
                winrt_dev: IDirect3DDevice,
                // Built on the first HDR frame.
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
            pool.FrameArrived(&TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(move |sender, _| {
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
                // Size changed or HDR turned on/off: rebuild the pool.
                let fp16 = handler_hdr.want_fp16();
                let mut cs = cur.lock().unwrap();
                if content.Width != cs.0.Width || content.Height != cs.0.Height || fp16 != cs.1 {
                    if fp16 != cs.1 {
                        crate::log!("Capture format now {}", if fp16 { "FP16 (HDR)" } else { "BGRA8" });
                    } else {
                        crate::log!("Capture size changed to {}x{}", content.Width, content.Height);
                    }
                    *cs = (content, fp16);
                    let _ = pool.Recreate(&g.winrt_dev, pool_format(fp16), 2, content);
                }
                Ok(())
            }))?;
            session.StartCapture()?;
            let hdr_stop = Arc::new(AtomicBool::new(false));
            hdr::watch(mon.handle, hdr_state, hdr_stop.clone());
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
