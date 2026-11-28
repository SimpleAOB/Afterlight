//! Screen capture with Windows.Graphics.Capture (WGC). This is the API Discord
//! and OBS's "Display Capture (WGC)" use: the compositor hands us a GPU texture
//! of the monitor. Nothing is injected into any game, so anti-cheat has nothing
//! to object to.
//!
//! Each new frame is copied GPU-to-GPU into `latest`, and the video thread
//! samples `latest` at a fixed rate. Capture rate never drives encode rate.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use windows::core::{factory, IInspectable, Interface, Result};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::POINT;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{MonitorFromPoint, MONITOR_DEFAULTTOPRIMARY};
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;

use crate::config;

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
    pub fn start_primary_monitor(device: &ID3D11Device) -> Result<Capture> {
        unsafe {
            let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
            let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
            let item: GraphicsCaptureItem = interop.CreateForMonitor(hmon)?;
            let size = item.Size()?;
            let (width, height) = (size.Width as u32, size.Height as u32);
            crate::log!("Capturing primary monitor {width}x{height}");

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

            // Free-threaded pool: FrameArrived fires on a worker thread, no
            // dispatcher/message loop needed. 2 buffers is what OBS uses.
            let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
                &winrt_dev,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                2,
                size,
            )?;
            let session = pool.CreateCaptureSession(&item)?;
            // Win 11: no yellow border. Ignore failures on builds without it.
            let _ = session.SetIsBorderRequired(false);
            let _ = session.SetIsCursorCaptureEnabled(true);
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
            struct GpuRefs { ctx: ID3D11DeviceContext, latest: ID3D11Texture2D, winrt_dev: IDirect3DDevice }
            unsafe impl Send for GpuRefs {}
            let gpu = GpuRefs { ctx: device.GetImmediateContext()?, latest: latest.clone(), winrt_dev: winrt_dev.clone() };
            let handler_frames = frames.clone();
            let cur_size = std::sync::Mutex::new(size);
            pool.FrameArrived(&TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(
                move |sender, _| {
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
                    // Resolution changed (e.g. a game switched modes): rebuild the pool.
                    let mut cs = cur_size.lock().unwrap();
                    if content.Width != cs.Width || content.Height != cs.Height {
                        crate::log!("Capture size changed to {}x{}", content.Width, content.Height);
                        *cs = content;
                        let _ = pool.Recreate(&gpu.winrt_dev, DirectXPixelFormat::B8G8R8A8UIntNormalized, 2, content);
                    }
                    Ok(())
                },
            ))?;
            session.StartCapture()?;

            Ok(Capture { session, pool, latest, width, height, frames })
        }
    }

    pub fn stop(&self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}
