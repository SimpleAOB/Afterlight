//! D3D11 device setup. One device is shared by capture, colour conversion and
//! the hardware encoder, so frames never leave GPU memory.

use windows::core::{Interface, Result};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::*;


pub struct Device {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub adapter_name: String,
    /// The adapter's LUID (as one number) and PCI vendor id, to pick the encoder on the same GPU.
    pub luid: u64,
    pub vendor: u32,
}

#[derive(Clone, Debug)]
pub struct AdapterInfo {
    pub name: String,
    pub vendor: u32,
    pub luid: u64,
    pub vram: u64,
}

pub fn luid_u64(l: windows::Win32::Foundation::LUID) -> u64 {
    ((l.HighPart as u32 as u64) << 32) | l.LowPart as u64
}

/// Hardware GPUs, strongest first. "Strongest" is the most dedicated video
/// memory: a discrete card beats the integrated GPU, and of two cards the
/// newer/bigger one usually has more. Ties keep Windows' order.
pub fn adapters() -> Vec<(IDXGIAdapter1, AdapterInfo)> {
    let mut v = Vec::new();
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else { return v };
        let mut i = 0;
        while let Ok(a) = factory.EnumAdapters1(i) {
            i += 1;
            let Ok(desc) = a.GetDesc1() else { continue };
            // Skip the Basic Render Driver and other software adapters.
            if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 || desc.VendorId == 0x1414 {
                continue;
            }
            let name = String::from_utf16_lossy(&desc.Description).trim_end_matches('\0').to_string();
            let info = AdapterInfo { name, vendor: desc.VendorId, luid: luid_u64(desc.AdapterLuid), vram: desc.DedicatedVideoMemory as u64 };
            v.push((a, info));
        }
    }
    v.sort_by(|a, b| b.1.vram.cmp(&a.1.vram));
    v
}

/// A device on the strongest GPU.
pub fn create_device() -> Result<Device> {
    create_device_on(None)
}

/// A device on the GPU with this LUID (or the strongest one).
pub fn create_device_on(luid: Option<u64>) -> Result<Device> {
    unsafe {
        let list = adapters();
        for (i, (_, a)) in list.iter().enumerate() {
            crate::log!("GPU {i}: {} (vendor {:#06x}, {} MB)", a.name, a.vendor, a.vram / 1_048_576);
        }
        let chosen = luid.and_then(|l| list.iter().find(|(_, a)| a.luid == l)).or(list.first()).cloned();
        let (adapter, info) = match chosen {
            Some(c) => c,
            None => {
                let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
                let a = factory.EnumAdapters1(0)?;
                let d = a.GetDesc1()?;
                let name = String::from_utf16_lossy(&d.Description).trim_end_matches('\0').to_string();
                (a, AdapterInfo { name, vendor: d.VendorId, luid: luid_u64(d.AdapterLuid), vram: 0 })
            }
        };
        let adapter_name = info.name.clone();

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
        Ok(Device { device, context, adapter_name, luid: info.luid, vendor: info.vendor })
    }
}

/// Raise the process's GPU scheduling priority class (best effort; Windows may
/// refuse HIGH without extra privileges, in which case we just log it).
pub fn raise_gpu_scheduling_priority() {
    use windows::core::s;
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    use windows::Win32::System::Threading::GetCurrentProcess;
    type SetPrio = unsafe extern "system" fn(windows::Win32::Foundation::HANDLE, i32) -> i32;
    unsafe {
        let Ok(gdi) = LoadLibraryW(windows::core::w!("gdi32.dll")) else { return };
        let Some(f) = GetProcAddress(gdi, s!("D3DKMTSetProcessSchedulingPriorityClass")) else { return };
        let f: SetPrio = std::mem::transmute(f);
        const D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH: i32 = 4;
        let status = f(GetCurrentProcess(), D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH);
        crate::log!("D3DKMTSetProcessSchedulingPriorityClass(HIGH) -> {status:#x}");
    }
}
