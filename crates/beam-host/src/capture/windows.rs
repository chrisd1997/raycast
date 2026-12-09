//! Windows capture via DXGI Desktop Duplication.
//!
//! Each new desktop image is copied to a GPU texture we own (so the duplication
//! frame can be released immediately); only frames that are actually encoded
//! are read back to the CPU.

use super::Capturer;
use crate::convert::{self, I420};
use anyhow::{Context, Result, bail};
use std::time::Duration;
use windows::Win32::Foundation::{E_ACCESSDENIED, HMODULE};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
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
}

// The D3D11 objects are only ever used from the capture thread that owns this value.
unsafe impl Send for DxgiCapturer {}

impl DxgiCapturer {
    pub fn new() -> Result<Self> {
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1().context("CreateDXGIFactory1")?;
            let (adapter, output) = find_primary_output(&factory)?;

            let mut device = None;
            let mut context = None;
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_10_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .context("D3D11CreateDevice")?;
            let device = device.context("no D3D11 device")?;
            let context = context.context("no D3D11 context")?;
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
            draw_cursor(&self.cursor, pixels, w, h, pitch);
            convert::bgra_to_i420(pixels, w, h, pitch, out);
            self.context.Unmap(&staging, 0);
        }
        Ok(())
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

/// Composites the mouse pointer into the BGRA image (Desktop Duplication leaves it out).
fn draw_cursor(cursor: &Cursor, img: &mut [u8], w: usize, h: usize, pitch: usize) {
    let Some(shape) = &cursor.shape else { return };
    if !cursor.visible {
        return;
    }
    let mono = shape.kind == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32;
    let shape_h = if mono { shape.height / 2 } else { shape.height };
    for sy in 0..shape_h {
        let dy = cursor.y + sy as i32;
        if dy < 0 || dy as usize >= h {
            continue;
        }
        for sx in 0..shape.width {
            let dx = cursor.x + sx as i32;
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
