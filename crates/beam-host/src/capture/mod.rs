//! Screen capture backends. Each produces BGRA that is converted to I420.

use crate::convert::I420;
use anyhow::Result;
use std::time::Duration;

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
