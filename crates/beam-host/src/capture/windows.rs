//! Windows capture via DXGI Desktop Duplication.
//!
//! Each new desktop image is copied to a GPU texture we own (so the duplication
//! frame can be released immediately). With a hardware encoder the image stays
//! on the GPU; otherwise only frames that are actually encoded are read back to
//! the CPU.

use super::gpu_encode::GpuEncoder;
use super::{Capturer, Encoded};
use crate::convert::{self, I420};
use anyhow::{Context, Result, bail};
use std::time::Duration;
use windows::Win32::Foundation::{E_ACCESSDENIED, HMODULE, LUID};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::*;
use windows::core::Interface;

struct CursorShape {
    kind: u32,
    width: usize,
    height: usize,
    pitch: usize,
    pixels: Vec<u8>,
}

#[derive(Default)]
struct Cursor {
    visible: bool,
    x: i32,
    y: i32,
    shape: Option<CursorShape>,
}

pub struct DxgiCapturer {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    output: IDXGIOutput1,
    dup: Option<IDXGIOutputDuplication>,
    width: u32,
    height: u32,
    latest: Option<ID3D11Texture2D>,
    staging: Option<ID3D11Texture2D>,
    cursor: Cursor,
    /// The GPU this display is on, and whether its driver allows video processing.
    adapter: LUID,
    video_support: bool,
    /// For GPU encoding: the latest image with the pointer drawn in, and the
    /// small CPU-side copy used to draw it.
    composed: Option<ID3D11Texture2D>,
    pointer_area: Option<ID3D11Texture2D>,
    gpu: Option<GpuEncoder>,
    /// Stream size, frame rate and bitrate the GPU encoder runs at.
    gpu_params: ((u32, u32), u32, u32),
}

// The D3D11 objects are only ever used from the capture thread that owns this value.
unsafe impl Send for DxgiCapturer {}

impl DxgiCapturer {
    pub fn new() -> Result<Self> {
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1().context("CreateDXGIFactory1")?;
            let (adapter, output) = find_primary_output(&factory)?;
            let adapter_luid = adapter.GetDesc1().map(|d| d.AdapterLuid).unwrap_or_default();

            // Video support lets the GPU convert and encode frames itself; some
            // drivers (remote desktop, basic display) refuse it.
            let mut device = None;
            let mut context = None;
            let mut video_support = true;
            for flags in [D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_CREATE_DEVICE_BGRA_SUPPORT] {
                video_support = flags.contains(D3D11_CREATE_DEVICE_VIDEO_SUPPORT);
                let created = D3D11CreateDevice(
                    &adapter,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    HMODULE::default(),
                    flags,
                    Some(&[D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_10_0]),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                );
                if created.is_ok() {
                    break;
                }
                if !video_support {
                    created.context("D3D11CreateDevice")?;
                }
            }
            let device = device.context("no D3D11 device")?;
            let context = context.context("no D3D11 context")?;
            // A game keeps the GPU busy; let capture, conversion and encoding go
            // first so the stream doesn't wait behind its frames.
            if let Ok(dxgi) = device.cast::<IDXGIDevice>()
                && let Err(e) = dxgi.SetGPUThreadPriority(7)
            {
                log::debug!("couldn't raise GPU priority: {e}");
            }
            let output: IDXGIOutput1 = output.cast().context("IDXGIOutput1 (Windows 8 or newer is required)")?;

            let mut cap = DxgiCapturer {
                device,
                context,
                output,
                dup: None,
                width: 0,
                height: 0,
                latest: None,
                staging: None,
                cursor: Cursor::default(),
                adapter: adapter_luid,
                video_support,
                composed: None,
                pointer_area: None,
                gpu: None,
                gpu_params: ((0, 0), 0, 0),
            };
            cap.reopen().context("starting desktop duplication")?;
            Ok(cap)
        }
    }

    fn reopen(&mut self) -> Result<()> {
        self.dup = None;
        unsafe {
            let dup = match self.output.DuplicateOutput(&self.device) {
                Ok(d) => d,
                Err(e) if e.code() == DXGI_ERROR_UNSUPPORTED => bail!(
                    "desktop duplication isn't supported for this display. On laptops with two GPUs, \
                     set Beam to use the GPU the display is connected to in Windows Graphics settings."
                ),
                Err(e) if e.code() == DXGI_ERROR_NOT_CURRENTLY_AVAILABLE => {
                    bail!("too many apps are capturing the screen right now")
                }
                Err(e) => return Err(e).context("DuplicateOutput"),
            };
            let desc = dup.GetDesc();
            self.width = desc.ModeDesc.Width;
            self.height = desc.ModeDesc.Height;
            self.dup = Some(dup);
        }
        Ok(())
    }

    fn ensure_texture(&self, slot: &Option<ID3D11Texture2D>, like: &D3D11_TEXTURE2D_DESC, staging: bool) -> Result<Option<ID3D11Texture2D>> {
        if let Some(tex) = slot {
            let mut d = D3D11_TEXTURE2D_DESC::default();
            unsafe { tex.GetDesc(&mut d) };
            if d.Width == like.Width && d.Height == like.Height && d.Format == like.Format {
                return Ok(None);
            }
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: like.Width,
            Height: like.Height,
            MipLevels: 1,
            ArraySize: 1,
            Format: like.Format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: if staging { D3D11_USAGE_STAGING } else { D3D11_USAGE_DEFAULT },
            BindFlags: 0,
            CPUAccessFlags: if staging { (D3D11_CPU_ACCESS_READ.0 | D3D11_CPU_ACCESS_WRITE.0) as u32 } else { 0 },
            MiscFlags: 0,
        };
        let mut tex = None;
        unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut tex)) }.context("CreateTexture2D")?;
        Ok(tex)
    }

    /// A texture like `like` that the video processor can read.
    fn ensure_composed(&mut self, like: &D3D11_TEXTURE2D_DESC) -> Result<ID3D11Texture2D> {
        if let Some(tex) = &self.composed {
            let mut d = D3D11_TEXTURE2D_DESC::default();
            unsafe { tex.GetDesc(&mut d) };
            if d.Width == like.Width && d.Height == like.Height && d.Format == like.Format {
                return Ok(tex.clone());
            }
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: like.Width,
            Height: like.Height,
            MipLevels: 1,
            ArraySize: 1,
            Format: like.Format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut tex = None;
        unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut tex)) }.context("CreateTexture2D")?;
        let tex = tex.context("no texture")?;
        self.composed = Some(tex.clone());
        Ok(tex)
    }

    /// Draws the pointer into `target` on the GPU, through a CPU copy of just the
    /// small area under it.
    fn draw_pointer_on_gpu(&mut self, target: &ID3D11Texture2D, like: &D3D11_TEXTURE2D_DESC) -> Result<()> {
        let Some(shape) = &self.cursor.shape else { return Ok(()) };
        if !self.cursor.visible || like.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
            return Ok(());
        }
        let mono = shape.kind == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32;
        let shape_h = if mono { shape.height / 2 } else { shape.height } as i32;
        let (x0, y0) = (self.cursor.x.max(0), self.cursor.y.max(0));
        let x1 = (self.cursor.x + shape.width as i32).min(like.Width as i32);
        let y1 = (self.cursor.y + shape_h).min(like.Height as i32);
        if x1 <= x0 || y1 <= y0 {
            return Ok(());
        }
        let (w, h) = ((x1 - x0) as u32, (y1 - y0) as u32);
        let fits = self.pointer_area.as_ref().is_some_and(|t| {
            let mut d = D3D11_TEXTURE2D_DESC::default();
            unsafe { t.GetDesc(&mut d) };
            d.Width >= w && d.Height >= h
        });
        if !fits {
            let area = D3D11_TEXTURE2D_DESC { Width: w.max(64), Height: h.max(64), ..*like };
            self.pointer_area = self.ensure_texture(&None, &area, true)?;
        }
        let area = self.pointer_area.clone().context("no pointer texture")?;
        unsafe {
            let under = D3D11_BOX { left: x0 as u32, top: y0 as u32, front: 0, right: x1 as u32, bottom: y1 as u32, back: 1 };
            self.context.CopySubresourceRegion(&area, 0, 0, 0, 0, target, 0, Some(&under));
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context.Map(&area, 0, D3D11_MAP_READ_WRITE, 0, Some(&mut mapped)).context("Map")?;
            let pitch = mapped.RowPitch as usize;
            let pixels = std::slice::from_raw_parts_mut(mapped.pData as *mut u8, pitch * h as usize);
            draw_cursor(&self.cursor, (x0, y0), pixels, w as usize, h as usize, pitch);
            self.context.Unmap(&area, 0);
            let drawn = D3D11_BOX { left: 0, top: 0, front: 0, right: w, bottom: h, back: 1 };
            self.context.CopySubresourceRegion(target, 0, x0 as u32, y0 as u32, 0, &area, 0, Some(&drawn));
        }
        Ok(())
    }

    fn update_pointer_shape(&mut self, dup: &IDXGIOutputDuplication, size: u32) {
        let mut pixels = vec![0u8; size as usize];
        let mut required = 0u32;
        let mut info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
        let ok = unsafe { dup.GetFramePointerShape(size, pixels.as_mut_ptr().cast(), &mut required, &mut info) };
        if ok.is_ok() {
            self.cursor.shape = Some(CursorShape {
                kind: info.Type,
                width: info.Width as usize,
                height: info.Height as usize,
                pitch: info.Pitch as usize,
                pixels,
            });
        }
    }
}

impl Capturer for DxgiCapturer {
    fn native_size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn acquire(&mut self, timeout: Duration) -> Result<bool> {
        if self.dup.is_none() {
            // Lost access (resolution change, UAC prompt, lock screen). Keep retrying.
            match self.reopen() {
                Ok(()) => log::info!("desktop duplication restarted at {}x{}", self.width, self.height),
                Err(e) => {
                    log::debug!("desktop duplication unavailable: {e:#}");
                    std::thread::sleep(timeout.min(Duration::from_millis(200)));
                    return Ok(false);
                }
            }
        }
        let dup = self.dup.clone().expect("duplication present");
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        let timeout_ms = timeout.as_millis().min(u32::MAX as u128) as u32;
        match unsafe { dup.AcquireNextFrame(timeout_ms, &mut info, &mut resource) } {
            Ok(()) => {}
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(false),
            Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST || e.code() == E_ACCESSDENIED => {
                self.dup = None;
                return Ok(false);
            }
            Err(e) => {
                self.dup = None;
                return Err(e).context("AcquireNextFrame");
            }
        }

        let mut changed = false;
        if info.LastMouseUpdateTime != 0 {
            let pos = info.PointerPosition;
            self.cursor.visible = pos.Visible.as_bool();
            self.cursor.x = pos.Position.x;
            self.cursor.y = pos.Position.y;
            changed = true;
        }
        if info.PointerShapeBufferSize > 0 {
            self.update_pointer_shape(&dup, info.PointerShapeBufferSize);
            changed = true;
        }

        let result = (|| -> Result<()> {
            if info.LastPresentTime != 0
                && let Some(resource) = resource {
                    let tex: ID3D11Texture2D = resource.cast()?;
                    let mut desc = D3D11_TEXTURE2D_DESC::default();
                    unsafe { tex.GetDesc(&mut desc) };
                    if let Some(new) = self.ensure_texture(&self.latest, &desc, false)? {
                        self.latest = Some(new);
                    }
                    unsafe { self.context.CopyResource(self.latest.as_ref().unwrap(), &tex) };
                    self.width = desc.Width;
                    self.height = desc.Height;
                    changed = true;
                }
            Ok(())
        })();
        unsafe {
            let _ = dup.ReleaseFrame();
        }
        result?;
        Ok(changed && self.latest.is_some())
    }

    fn read(&mut self, out: &mut I420) -> Result<()> {
        let Some(latest) = self.latest.clone() else {
            return Ok(());
        };
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { latest.GetDesc(&mut desc) };
        if let Some(new) = self.ensure_texture(&self.staging, &desc, true)? {
            self.staging = Some(new);
        }
        let staging = self.staging.clone().unwrap();
        unsafe {
            self.context.CopyResource(&staging, &latest);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context.Map(&staging, 0, D3D11_MAP_READ_WRITE, 0, Some(&mut mapped)).context("Map")?;
            let (w, h, pitch) = (desc.Width as usize, desc.Height as usize, mapped.RowPitch as usize);
            let pixels = std::slice::from_raw_parts_mut(mapped.pData as *mut u8, pitch * h);
            draw_cursor(&self.cursor, (0, 0), pixels, w, h, pitch);
            convert::bgra_to_i420(pixels, w, h, pitch, out);
            self.context.Unmap(&staging, 0);
        }
        Ok(())
    }

    fn start_hardware_encoder(&mut self, size: (u32, u32), fps: u32, bitrate_kbps: u32) -> Result<String> {
        if !self.video_support {
            bail!("the graphics driver doesn't offer video processing");
        }
        self.gpu = None;
        let gpu = GpuEncoder::new(&self.device, &self.context, self.adapter, (self.width, self.height), size, fps, bitrate_kbps)?;
        let name = gpu.name.clone();
        self.gpu = Some(gpu);
        self.gpu_params = (size, fps, bitrate_kbps);
        Ok(name)
    }

    fn set_hardware_bitrate(&mut self, bitrate_kbps: u32) -> Result<()> {
        self.gpu.as_mut().context("the GPU encoder isn't running")?.set_bitrate(bitrate_kbps)?;
        // An encoder remade for a new display size starts at this rate too
        self.gpu_params.2 = bitrate_kbps;
        Ok(())
    }

    fn encode_hardware(&mut self, fresh: bool, force_keyframe: bool) -> Result<Option<Encoded>> {
        let Some(latest) = self.latest.clone() else { return Ok(None) };
        let mut gpu = self.gpu.take().context("the GPU encoder isn't running")?;
        let result = (|| -> Result<Option<Encoded>> {
            if fresh {
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                unsafe { latest.GetDesc(&mut desc) };
                if gpu.source_size != (desc.Width, desc.Height) {
                    // The display changed size: same stream, new conversion.
                    let (size, fps, kbps) = self.gpu_params;
                    drop(std::mem::replace(
                        &mut gpu,
                        GpuEncoder::new(&self.device, &self.context, self.adapter, (desc.Width, desc.Height), size, fps, kbps)?,
                    ));
                }
                let composed = self.ensure_composed(&desc)?;
                unsafe { self.context.CopyResource(&composed, &latest) };
                self.draw_pointer_on_gpu(&composed, &desc)?;
                gpu.convert(&composed)?;
            }
            Ok(gpu.encode(force_keyframe)?.map(|(data, keyframe)| Encoded { data, keyframe }))
        })();
        self.gpu = Some(gpu);
        result
    }
}

unsafe fn find_primary_output(factory: &IDXGIFactory1) -> Result<(IDXGIAdapter1, IDXGIOutput)> {
    let mut fallback = None;
    for a in 0.. {
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(a) }) else { break };
        for o in 0.. {
            let Ok(output) = (unsafe { adapter.EnumOutputs(o) }) else { break };
            let Ok(desc) = (unsafe { output.GetDesc() }) else { continue };
            if !desc.AttachedToDesktop.as_bool() {
                continue;
            }
            let r = desc.DesktopCoordinates;
            if r.left == 0 && r.top == 0 {
                return Ok((adapter, output));
            }
            if fallback.is_none() {
                fallback = Some((adapter.clone(), output));
            }
        }
    }
    fallback.context("no display is attached to the desktop")
}

/// Composites the mouse pointer into the BGRA image (Desktop Duplication leaves
/// it out). `img` shows the desktop from `origin`.
fn draw_cursor(cursor: &Cursor, origin: (i32, i32), img: &mut [u8], w: usize, h: usize, pitch: usize) {
    let Some(shape) = &cursor.shape else { return };
    if !cursor.visible {
        return;
    }
    let mono = shape.kind == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32;
    let shape_h = if mono { shape.height / 2 } else { shape.height };
    for sy in 0..shape_h {
        let dy = cursor.y - origin.1 + sy as i32;
        if dy < 0 || dy as usize >= h {
            continue;
        }
        for sx in 0..shape.width {
            let dx = cursor.x - origin.0 + sx as i32;
            if dx < 0 || dx as usize >= w {
                continue;
            }
            let d = dy as usize * pitch + dx as usize * 4;
            let dst = &mut img[d..d + 4];
            if mono {
                let bit = 0x80 >> (sx % 8);
                let and = shape.pixels[sy * shape.pitch + sx / 8] & bit != 0;
                let xor = shape.pixels[(sy + shape_h) * shape.pitch + sx / 8] & bit != 0;
                for c in &mut dst[..3] {
                    let mut v = if and { *c } else { 0 };
                    if xor {
                        v ^= 0xFF;
                    }
                    *c = v;
                }
            } else {
                let s = sy * shape.pitch + sx * 4;
                let src = &shape.pixels[s..s + 4];
                if shape.kind == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32 {
                    if src[3] == 0 {
                        dst[..3].copy_from_slice(&src[..3]);
                    } else {
                        for i in 0..3 {
                            dst[i] ^= src[i];
                        }
                    }
                } else {
                    let a = src[3] as u32;
                    for i in 0..3 {
                        dst[i] = ((src[i] as u32 * a + dst[i] as u32 * (255 - a) + 127) / 255) as u8;
                    }
                }
            }
        }
    }
}
