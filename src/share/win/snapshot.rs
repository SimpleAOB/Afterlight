//! A still frame of the stream for link previews (the relay shows it behind
//! its LIVE card). The video engine scales the captured monitor to about
//! 1200 px wide into a small BGRA texture, which is read back one tick later
//! (so the video thread never waits on the GPU) and turned into a JPEG on its
//! own thread with WIC.

use windows::core::{Interface, Result, BOOL, PWSTR};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::StructuredStorage::PROPBAG2;
use windows::Win32::System::Com::*;
use windows::Win32::System::Variant::VARIANT;

/// Width of the still (the relay crops it to 1200x630).
const WIDTH: u32 = 1200;

pub struct Snapshot {
    vp: ID3D11VideoProcessor,
    in_view: ID3D11VideoProcessorInputView,
    out_view: ID3D11VideoProcessorOutputView,
    target: ID3D11Texture2D,
    staging: ID3D11Texture2D,
    pub width: u32,
    pub height: u32,
    /// A copy is on its way to `staging`; read it on the next call to `read`.
    pending: bool,
}

impl Snapshot {
    /// `source` is the captured BGRA texture (`cw`x`ch`).
    pub fn new(device: &ID3D11Device, source: &ID3D11Texture2D, cw: u32, ch: u32) -> Result<Snapshot> {
        unsafe {
            let width = WIDTH.min(cw) & !1;
            let height = ((ch as u64 * width as u64 / cw.max(1) as u64) as u32).max(2) & !1;
            let vdev: ID3D11VideoDevice = device.cast()?;
            let vctx: ID3D11VideoContext = device.GetImmediateContext()?.cast()?;
            let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: DXGI_RATIONAL { Numerator: 1, Denominator: 1 },
                InputWidth: cw,
                InputHeight: ch,
                OutputFrameRate: DXGI_RATIONAL { Numerator: 1, Denominator: 1 },
                OutputWidth: width,
                OutputHeight: height,
                Usage: D3D11_VIDEO_USAGE_OPTIMAL_QUALITY,
            };
            let vp_enum = vdev.CreateVideoProcessorEnumerator(&content)?;
            let vp = vdev.CreateVideoProcessor(&vp_enum, 0)?;
            if let Ok(vctx1) = vctx.cast::<ID3D11VideoContext1>() {
                vctx1.VideoProcessorSetStreamColorSpace1(&vp, 0, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709);
                vctx1.VideoProcessorSetOutputColorSpace1(&vp, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709);
            }
            vctx.VideoProcessorSetStreamAutoProcessingMode(&vp, 0, false);
            vctx.VideoProcessorSetStreamFrameFormat(&vp, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
            let src = RECT { left: 0, top: 0, right: cw as i32, bottom: ch as i32 };
            let dst = RECT { left: 0, top: 0, right: width as i32, bottom: height as i32 };
            vctx.VideoProcessorSetStreamSourceRect(&vp, 0, true, Some(&src));
            vctx.VideoProcessorSetStreamDestRect(&vp, 0, true, Some(&dst));
            vctx.VideoProcessorSetOutputTargetRect(&vp, true, Some(&dst));

            let in_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 } },
            };
            let mut in_view = None;
            vdev.CreateVideoProcessorInputView(source, &vp_enum, &in_desc, Some(&mut in_view))?;

            let mut desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut target = None;
            device.CreateTexture2D(&desc, None, Some(&mut target))?;
            let target = target.unwrap();
            let out_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 } },
            };
            let mut out_view = None;
            vdev.CreateVideoProcessorOutputView(&target, &vp_enum, &out_desc, Some(&mut out_view))?;

            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            let mut staging = None;
            device.CreateTexture2D(&desc, None, Some(&mut staging))?;

            Ok(Snapshot {
                vp,
                in_view: in_view.unwrap(),
                out_view: out_view.unwrap(),
                target,
                staging: staging.unwrap(),
                width,
                height,
                pending: false,
            })
        }
    }

    /// Scale the current capture into the small texture and start copying it
    /// to CPU memory. Cheap: one blit and one small copy, no waiting.
    pub fn grab(&mut self, context: &ID3D11DeviceContext) -> Result<()> {
        unsafe {
            let vctx: ID3D11VideoContext = context.cast()?;
            let stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: BOOL(1),
                OutputIndex: 0,
                InputFrameOrField: 0,
                PastFrames: 0,
                FutureFrames: 0,
                ppPastSurfaces: std::ptr::null_mut(),
                pInputSurface: std::mem::ManuallyDrop::new(Some(self.in_view.clone())),
                ppFutureSurfaces: std::ptr::null_mut(),
                ppPastSurfacesRight: std::ptr::null_mut(),
                pInputSurfaceRight: std::mem::ManuallyDrop::new(None),
                ppFutureSurfacesRight: std::ptr::null_mut(),
            };
            let mut streams = [stream];
            let r = vctx.VideoProcessorBlt(&self.vp, &self.out_view, 0, &streams);
            std::mem::ManuallyDrop::drop(&mut streams[0].pInputSurface);
            r?;
            context.CopyResource(&self.staging, &self.target);
            self.pending = true;
            Ok(())
        }
    }

    /// The pixels from the last `grab` (tightly packed BGRA), if one is waiting.
    pub fn read(&mut self, context: &ID3D11DeviceContext) -> Result<Option<Vec<u8>>> {
        if !self.pending {
            return Ok(None);
        }
        self.pending = false;
        unsafe {
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            context.Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
            let row = self.width as usize * 4;
            let mut out = vec![0u8; row * self.height as usize];
            for y in 0..self.height as usize {
                let src = (map.pData as *const u8).add(y * map.RowPitch as usize);
                std::ptr::copy_nonoverlapping(src, out.as_mut_ptr().add(y * row), row);
            }
            context.Unmap(&self.staging, 0);
            Ok(Some(out))
        }
    }
}

/// BGRA pixels to a JPEG (quality 85). Call from a thread that may init COM.
pub fn encode_jpeg(bgra: &[u8], width: u32, height: u32) -> Result<Vec<u8>> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let factory: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let bitmap = factory.CreateBitmapFromMemory(width, height, &GUID_WICPixelFormat32bppBGRA, width * 4, bgra)?;
        let conv = factory.CreateFormatConverter()?;
        conv.Initialize(&bitmap, &GUID_WICPixelFormat24bppBGR, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom)?;

        let stream = windows::Win32::UI::Shell::SHCreateMemStream(None).ok_or_else(windows::core::Error::from_thread)?;
        let encoder = factory.CreateEncoder(&GUID_ContainerFormatJpeg, std::ptr::null())?;
        encoder.Initialize(&stream, WICBitmapEncoderNoCache)?;
        let mut frame = None;
        let mut props = None;
        encoder.CreateNewFrame(&mut frame, &mut props)?;
        let frame = frame.unwrap();
        let props = props.unwrap();
        let mut name: Vec<u16> = "ImageQuality\0".encode_utf16().collect();
        let bag = PROPBAG2 { pstrName: PWSTR(name.as_mut_ptr()), ..Default::default() };
        let quality = VARIANT::from(0.85f32);
        props.Write(1, &bag, &quality)?;
        frame.Initialize(&props)?;
        frame.SetSize(width, height)?;
        let mut fmt = GUID_WICPixelFormat24bppBGR;
        frame.SetPixelFormat(&mut fmt)?;
        frame.WriteSource(&conv, std::ptr::null())?;
        frame.Commit()?;
        encoder.Commit()?;

        let mut size = 0u64;
        stream.Seek(0, STREAM_SEEK_END, Some(&mut size))?;
        stream.Seek(0, STREAM_SEEK_SET, None)?;
        let mut out = vec![0u8; size as usize];
        let mut read = 0u32;
        stream.Read(out.as_mut_ptr() as *mut _, size as u32, Some(&mut read)).ok()?;
        out.truncate(read as usize);
        Ok(out)
    }
}
