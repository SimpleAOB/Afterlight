//! Monitor capture with Windows.Graphics.Capture, the same non-injecting API
//! the recorder and Discord use, so it is safe with anti-cheat. Each new frame
//! is copied GPU-to-GPU into `latest`; the video thread samples it at a fixed rate.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use windows::core::{factory, IInspectable, Interface, Result, BOOL};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::{LPARAM, RECT};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW};
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;

const MONITORINFOF_PRIMARY: u32 = 1;

pub struct Monitor {
    pub handle: HMONITOR,
    pub label: String,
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
            let label = format!(
                "Display {} ({}x{}){}",
                i + 1,
                r.right - r.left,
                r.bottom - r.top,
                if primary { ", main" } else { "" }
            );
            (primary, Monitor { handle: h, label })
        })
        .collect();
    out.sort_by_key(|(p, _)| !*p);
    out.into_iter().map(|(_, m)| m).collect()
}

pub struct Capture {
    session: GraphicsCaptureSession,
    pool: Direct3D11CaptureFramePool,
    /// GPU texture holding the newest captured frame (BGRA, monitor size).
    pub latest: ID3D11Texture2D,
    pub width: u32,
    pub height: u32,
    /// Incremented for every frame copied into `latest`.
    pub frames: Arc<AtomicU64>,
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

            let dxgi: IDXGIDevice = device.cast()?;
            let winrt_dev: IDirect3DDevice = CreateDirect3D11DeviceFromDXGIDevice(&dxgi)?.cast()?;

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
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                2,
                size,
            )?;
            let session = pool.CreateCaptureSession(&item)?;
            let _ = session.SetIsBorderRequired(false);
            let _ = session.SetIsCursorCaptureEnabled(true);
            let interval = windows::Foundation::TimeSpan { Duration: crate::share::win::clock::HNS_PER_SEC / fps.max(1) as i64 };
            let _ = session.SetMinUpdateInterval(interval);

            let frames = Arc::new(AtomicU64::new(0));
            // The device is multithread-protected (d3d.rs), so using it from
            // the capture callback thread is safe.
            struct GpuRefs {
                ctx: ID3D11DeviceContext,
                latest: ID3D11Texture2D,
                winrt_dev: IDirect3DDevice,
            }
            unsafe impl Send for GpuRefs {}
            let gpu = GpuRefs { ctx: device.GetImmediateContext()?, latest: latest.clone(), winrt_dev: winrt_dev.clone() };
            let handler_frames = frames.clone();
            let cur_size = std::sync::Mutex::new(size);
            pool.FrameArrived(&TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(move |sender, _| {
                let Some(pool) = sender.as_ref() else { return Ok(()) };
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
                let bx = D3D11_BOX { left: 0, top: 0, front: 0, right: w, bottom: h, back: 1 };
                let g = &gpu;
                g.ctx.CopySubresourceRegion(&g.latest, 0, 0, 0, 0, &tex, 0, Some(&bx));
                handler_frames.fetch_add(1, Ordering::Release);
                drop(frame);
                let mut cs = cur_size.lock().unwrap();
                if content.Width != cs.Width || content.Height != cs.Height {
                    crate::log!("Capture size changed to {}x{}", content.Width, content.Height);
                    *cs = content;
                    let _ = pool.Recreate(&g.winrt_dev, DirectXPixelFormat::B8G8R8A8UIntNormalized, 2, content);
                }
                Ok(())
            }))?;
            session.StartCapture()?;
            Ok(Capture { session, pool, latest, width, height, frames })
        }
    }

    pub fn stop(&self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}
