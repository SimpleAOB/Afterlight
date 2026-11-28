//! D3D11 device setup. (Copied from the recorder so this app stands alone.) One device is shared by capture, scaling and
//! the hardware encoder, so frames never leave GPU memory.

use windows::core::{Interface, Result};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::*;

pub const NVIDIA_VENDOR_ID: u32 = 0x10DE;

pub struct Device {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub adapter_name: String,
}

pub fn create_device() -> Result<Device> {
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        // Prefer the NVIDIA adapter so NVENC is reachable; fall back to adapter 0.
        let mut chosen: Option<(IDXGIAdapter1, String)> = None;
        let mut i = 0;
        while let Ok(a) = factory.EnumAdapters1(i) {
            let desc = a.GetDesc1()?;
            let name = String::from_utf16_lossy(&desc.Description).trim_end_matches('\0').to_string();
            crate::log!("GPU adapter {i}: {name} (vendor {:#06x})", desc.VendorId);
            if desc.VendorId == NVIDIA_VENDOR_ID && chosen.is_none() {
                chosen = Some((a.clone(), name.clone()));
            }
            if i == 0 && chosen.is_none() && desc.VendorId != NVIDIA_VENDOR_ID {
                // remember adapter 0 only as a fallback
            }
            i += 1;
        }
        let (adapter, adapter_name) = match chosen {
            Some(c) => c,
            None => {
                let a = factory.EnumAdapters1(0)?;
                let d = a.GetDesc1()?;
                (a, String::from_utf16_lossy(&d.Description).trim_end_matches('\0').to_string())
            }
        };

        let mut device = None;
        let mut context = None;
        D3D11CreateDevice(
            &adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )?;
        let device = device.unwrap();
        let context = context.unwrap();

        // Capture callbacks, the video thread and Media Foundation all touch the
        // immediate context, so turn on the D3D11 internal lock.
        let mt: ID3D11Multithread = device.cast()?;
        let _ = mt.SetMultithreadProtected(true);

        // Ask for high GPU thread priority (OBS does the same) so our small
        // convert/encode jobs aren't starved when a game saturates the GPU.
        if let Ok(dxgi) = device.cast::<IDXGIDevice>() {
            if let Err(e) = dxgi.SetGPUThreadPriority(7) {
                crate::log!("SetGPUThreadPriority failed: {e}");
            }
        }

        crate::log!("Using GPU: {adapter_name}");
        Ok(Device { device, context, adapter_name })
    }
}

