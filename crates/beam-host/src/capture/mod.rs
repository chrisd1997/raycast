//! Screen capture backends. Each produces BGRA that is converted to I420, or
//! (on Windows) encoded on the GPU without leaving it.

use crate::convert::I420;
use anyhow::Result;
use std::time::Duration;

#[cfg(windows)]
mod gpu_encode;
#[cfg(windows)]
mod windows;
#[cfg(target_os = "macos")]
mod macos;

#[cfg(target_os = "macos")]
pub use macos::{
    allow_through_firewall, macos_at_least, permission_hints as macos_permission_hints, request_permission,
    reset_permissions,
};

pub trait Capturer: Send {
    /// Size of the captured display in pixels.
    fn native_size(&self) -> (u32, u32);

    /// Waits up to `timeout` for the screen (or mouse pointer) to change.
    /// Returns `true` when a new image is ready for [`Capturer::read`].
    fn acquire(&mut self, timeout: Duration) -> Result<bool>;

    /// Converts the most recent image into `out`, scaling to `out`'s size.
    fn read(&mut self, out: &mut I420) -> Result<()>;

    /// Starts (or restarts, for a new size) encoding on the GPU, where the system
    /// can. Returns the encoder's name; afterwards use [`Capturer::encode_hardware`].
    fn start_hardware_encoder(&mut self, _size: (u32, u32), _fps: u32, _bitrate_kbps: u32) -> Result<String> {
        anyhow::bail!("not available on this system")
    }

    /// Encodes the most recent image on the GPU at the size the encoder was
    /// started with. `fresh`: the image changed since the last call (otherwise the
    /// same picture is encoded again, refining its detail).
    fn encode_hardware(&mut self, _fresh: bool, _force_keyframe: bool) -> Result<Option<Encoded>> {
        anyhow::bail!("not available on this system")
    }

    /// Changes the GPU encoder's bitrate without restarting it.
    fn set_hardware_bitrate(&mut self, _bitrate_kbps: u32) -> Result<()> {
        anyhow::bail!("not available on this system")
    }
}

/// A frame encoded by a hardware encoder (Annex B H.264).
pub struct Encoded {
    pub data: Vec<u8>,
    pub keyframe: bool,
}

/// Opens the main display. `stream_size` is the size frames will be encoded at.
pub fn open_main_display(fps: u32, stream_size: impl Fn((u32, u32)) -> (u32, u32)) -> Result<Box<dyn Capturer>> {
    #[cfg(windows)]
    {
        let _ = (fps, &stream_size);
        Ok(Box::new(windows::DxgiCapturer::new()?))
    }
    #[cfg(target_os = "macos")]
    {
        Ok(Box::new(macos::ScreenCaptureKitCapturer::new(fps, stream_size)?))
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = (fps, stream_size);
        anyhow::bail!("screen capture is not implemented on this platform yet")
    }
}
