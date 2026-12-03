//! HDR to SDR at capture time. When Windows HDR is on for the captured
//! monitor, the capture pool hands us FP16 scRGB frames (linear, BT.709
//! primaries, 1.0 = 80 nits). A small pixel shader maps them to 8-bit sRGB so
//! saved clips look right on SDR screens and players. With HDR off nothing
//! changes: the pool stays BGRA8 and frames are copied as before.
//!
//! Tone map: scale so Windows' "SDR content brightness" white lands at 1.0,
//! keep everything below a knee as is, and roll highlights from the knee up to
//! the monitor's peak smoothly into the remaining range. The curve runs on the
//! brightest channel and scales all three, so colours keep their hue.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use windows::core::{s, Interface, Result, PCSTR};
use windows::Win32::Devices::Display::*;
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{ID3DBlob, D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::HMONITOR;

/// Below this (relative to SDR white) pixels pass through untouched.
const KNEE: f32 = 0.85;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HdrInfo {
    /// Windows' SDR white level for this monitor, in nits.
    pub sdr_white: f32,
    /// The monitor's reported peak, in nits.
    pub peak: f32,
}

/// HDR state of a monitor, or None when HDR is off (or can't be read).
pub fn monitor_hdr(hmon: HMONITOR) -> Option<HdrInfo> {
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let mut ai = 0;
        while let Ok(adapter) = factory.EnumAdapters1(ai) {
            ai += 1;
            let mut oi = 0;
            while let Ok(output) = adapter.EnumOutputs(oi) {
                oi += 1;
                let Ok(o6) = output.cast::<IDXGIOutput6>() else { continue };
                let Ok(d) = o6.GetDesc1() else { continue };
                if d.Monitor != hmon {
                    continue;
                }
                if d.ColorSpace != DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020 {
                    return None;
                }
                let sdr_white = sdr_white_nits(&d.DeviceName).unwrap_or(80.0);
                let peak = if d.MaxLuminance >= 300.0 { d.MaxLuminance } else { 1000.0 };
                return Some(HdrInfo { sdr_white, peak });
            }
        }
        None
    }
}

/// "SDR content brightness" from Windows display settings, for the display
/// whose GDI name is `gdi_name` (e.g. \\.\DISPLAY1).
fn sdr_white_nits(gdi_name: &[u16; 32]) -> Option<f32> {
    unsafe {
        let (mut np, mut nm) = (0u32, 0u32);
        if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut np, &mut nm).is_err() {
            return None;
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
        if QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS, &mut np, paths.as_mut_ptr(), &mut nm, modes.as_mut_ptr(), None).is_err() {
            return None;
        }
        let want = trim(gdi_name);
        for p in &paths[..np as usize] {
            let mut src = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
            src.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
            src.header.size = std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
            src.header.adapterId = p.sourceInfo.adapterId;
            src.header.id = p.sourceInfo.id;
            if DisplayConfigGetDeviceInfo(&mut src.header) != 0 || trim(&src.viewGdiDeviceName) != want {
                continue;
            }
            let mut white = DISPLAYCONFIG_SDR_WHITE_LEVEL::default();
            white.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL;
            white.header.size = std::mem::size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32;
            white.header.adapterId = p.targetInfo.adapterId;
            white.header.id = p.targetInfo.id;
            if DisplayConfigGetDeviceInfo(&mut white.header) != 0 || white.SDRWhiteLevel == 0 {
                return None;
            }
            // SDRWhiteLevel is in thousandths of 80 nits.
            return Some(white.SDRWhiteLevel as f32 / 1000.0 * 80.0);
        }
        None
    }
}

fn trim(s: &[u16]) -> &[u16] {
    let n = s.iter().position(|&c| c == 0).unwrap_or(s.len());
    &s[..n]
}

/// Shared between the capture callback and the watcher thread.
pub struct HdrState {
    /// The monitor is in HDR mode, so the pool should deliver FP16 frames.
    pub on: AtomicBool,
    /// The tone mapper couldn't be set up; stay on BGRA8 capture.
    pub broken: AtomicBool,
    sdr_white: AtomicU32,
    peak: AtomicU32,
}

impl HdrState {
    pub fn new(info: Option<HdrInfo>) -> Arc<HdrState> {
        let st = Arc::new(HdrState {
            on: AtomicBool::new(false),
            broken: AtomicBool::new(false),
            sdr_white: AtomicU32::new(80f32.to_bits()),
            peak: AtomicU32::new(1000f32.to_bits()),
        });
        st.set(info);
        st
    }

    pub fn set(&self, info: Option<HdrInfo>) {
        if let Some(i) = info {
            self.sdr_white.store(i.sdr_white.to_bits(), Ordering::Relaxed);
            self.peak.store(i.peak.to_bits(), Ordering::Relaxed);
        }
        self.on.store(info.is_some(), Ordering::Release);
    }

    pub fn info(&self) -> HdrInfo {
        HdrInfo {
            sdr_white: f32::from_bits(self.sdr_white.load(Ordering::Relaxed)),
            peak: f32::from_bits(self.peak.load(Ordering::Relaxed)),
        }
    }

    /// FP16 capture wanted right now.
    pub fn want_fp16(&self) -> bool {
        self.on.load(Ordering::Acquire) && !self.broken.load(Ordering::Relaxed)
    }
}

/// Re-reads the monitor's HDR state every 2 s until `stop` is set, so turning
/// HDR on or off (or moving the SDR brightness slider) mid-session is picked
/// up. Runs off the video thread so a slow DXGI query never delays a frame.
pub fn watch(hmon: HMONITOR, state: Arc<HdrState>, stop: Arc<AtomicBool>) {
    let hmon_raw = hmon.0 as isize;
    let _ = std::thread::Builder::new().name("hdr-watch".into()).spawn(move || {
        let hmon = HMONITOR(hmon_raw as *mut _);
        let mut last = monitor_hdr(hmon);
        while !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_secs(2));
            let now = monitor_hdr(hmon);
            if now != last {
                match now {
                    Some(i) => crate::log!("HDR on (SDR white {:.0} nits, peak {:.0} nits): tone mapping to SDR", i.sdr_white, i.peak),
                    None => crate::log!("HDR off"),
                }
                state.set(now);
                last = now;
            }
        }
    });
}

const SHADER: &str = r#"
Texture2D<float4> src : register(t0);
cbuffer Params : register(b0) { float scale; float knee; float peak; float pad; };

float4 vs(uint id : SV_VertexID) : SV_Position {
    float2 uv = float2((id << 1) & 2, id & 2);
    return float4(uv * float2(2, -2) + float2(-1, 1), 0, 1);
}

float3 to_srgb(float3 c) {
    float3 lo = c * 12.92;
    float3 hi = 1.055 * pow(c, 1.0 / 2.4) - 0.055;
    return lerp(hi, lo, step(c, 0.0031308));
}

float4 ps(float4 pos : SV_Position) : SV_Target {
    float3 c = max(src.Load(int3(pos.xy, 0)).rgb * scale, 0.0);
    float m = max(c.r, max(c.g, c.b));
    if (m > knee) {
        float s = 1.0 - knee;
        float w = max((peak - knee) / s, 1.0);
        float u = (m - knee) / s;
        float y = min(u * (1.0 + u / (w * w)) / (1.0 + u), 1.0);
        c *= (knee + s * y) / m;
    }
    return float4(to_srgb(saturate(c)), 1.0);
}
"#;

#[repr(C)]
struct Params {
    scale: f32,
    knee: f32,
    peak: f32,
    pad: f32,
}

/// The GPU side: an FP16 staging copy of the frame, and a full-screen pass
/// that writes the tone-mapped result into the BGRA8 `latest` texture.
pub struct ToneMap {
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    cb: ID3D11Buffer,
    src: ID3D11Texture2D,
    srv: ID3D11ShaderResourceView,
    rtv: ID3D11RenderTargetView,
    mt: ID3D11Multithread,
    last: Option<HdrInfo>,
}

impl ToneMap {
    pub fn new(device: &ID3D11Device, latest: &ID3D11Texture2D, width: u32, height: u32) -> Result<ToneMap> {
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

            let src_desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_R16G16B16A16_FLOAT,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut src = None;
            device.CreateTexture2D(&src_desc, None, Some(&mut src))?;
            let src = src.unwrap();
            let mut srv = None;
            device.CreateShaderResourceView(&src, None, Some(&mut srv))?;
            let mut rtv = None;
            device.CreateRenderTargetView(latest, None, Some(&mut rtv))?;

            Ok(ToneMap {
                vs: vs.unwrap(),
                ps: ps.unwrap(),
                cb: cb.unwrap(),
                src,
                srv: srv.unwrap(),
                rtv: rtv.unwrap(),
                mt: device.cast()?,
                last: None,
            })
        }
    }

    /// Tone map the `w`x`h` top-left region of an FP16 capture frame into `latest`.
    pub fn run(&mut self, ctx: &ID3D11DeviceContext, frame: &ID3D11Texture2D, w: u32, h: u32, info: HdrInfo) {
        unsafe {
            // Hold the device lock for the whole pass so the video thread and
            // the encoder can't change pipeline state in the middle of it.
            self.mt.Enter();
            let bx = D3D11_BOX { left: 0, top: 0, front: 0, right: w, bottom: h, back: 1 };
            ctx.CopySubresourceRegion(&self.src, 0, 0, 0, 0, frame, 0, Some(&bx));
            if self.last != Some(info) {
                let white = info.sdr_white.max(80.0);
                let p = Params { scale: 80.0 / white, knee: KNEE, peak: (info.peak / white).max(1.0), pad: 0.0 };
                ctx.UpdateSubresource(&self.cb, 0, None, &p as *const Params as *const _, 0, 0);
                self.last = Some(info);
            }
            ctx.IASetInputLayout(None);
            ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.VSSetShader(&self.vs, None);
            ctx.PSSetShader(&self.ps, None);
            ctx.PSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
            ctx.PSSetShaderResources(0, Some(&[Some(self.srv.clone())]));
            ctx.RSSetState(None);
            ctx.OMSetBlendState(None, None, 0xffff_ffff);
            ctx.OMSetRenderTargets(Some(&[Some(self.rtv.clone())]), None);
            ctx.RSSetViewports(Some(&[D3D11_VIEWPORT { TopLeftX: 0.0, TopLeftY: 0.0, Width: w as f32, Height: h as f32, MinDepth: 0.0, MaxDepth: 1.0 }]));
            ctx.Draw(3, 0);
            // Unbind so `latest` is free for the video processor.
            ctx.OMSetRenderTargets(None, None);
            ctx.PSSetShaderResources(0, Some(&[None]));
            self.mt.Leave();
        }
    }
}

unsafe fn compile(entry: PCSTR, target: PCSTR) -> Result<ID3DBlob> {
    let mut code = None;
    let mut errors = None;
    let r = D3DCompile(
        SHADER.as_ptr() as *const _,
        SHADER.len(),
        s!("tonemap.hlsl"),
        None,
        None,
        entry,
        target,
        D3DCOMPILE_OPTIMIZATION_LEVEL3,
        0,
        &mut code,
        Some(&mut errors),
    );
    if let Err(e) = r {
        if let Some(err) = errors {
            let msg = std::slice::from_raw_parts(err.GetBufferPointer() as *const u8, err.GetBufferSize());
            crate::log!("Tone map shader: {}", String::from_utf8_lossy(msg));
        }
        return Err(e);
    }
    Ok(code.unwrap())
}

unsafe fn blob(b: &ID3DBlob) -> &[u8] {
    std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize())
}

const D3DCOMPILE_OPTIMIZATION_LEVEL3: u32 = 1 << 15;
