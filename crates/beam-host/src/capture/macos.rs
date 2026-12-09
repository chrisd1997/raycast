//! macOS capture via ScreenCaptureKit (macOS 12.3+).
//!
//! ScreenCaptureKit scales on the GPU and includes the mouse pointer, so frames
//! arrive at stream size in BGRA. We keep only the newest pixel buffer and
//! convert it when the encoder asks for it.

use super::Capturer;
use crate::convert::{self, I420};
use anyhow::{Context, Result, anyhow, bail};
use block2::RcBlock;
use crossbeam_channel::bounded;
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{AllocAnyThread, DefinedClass, define_class, msg_send};
use objc2_core_foundation::CFRetained;
use objc2_core_graphics::{CGDisplayCopyDisplayMode, CGDisplayMode, CGPreflightScreenCaptureAccess, CGRequestScreenCaptureAccess};
use objc2_core_media::{CMSampleBuffer, CMTime};
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow, CVPixelBufferGetHeight,
    CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
    kCVPixelFormatType_32BGRA,
};
use objc2_foundation::{NSArray, NSError, NSObject, NSObjectProtocol};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCShareableContent, SCStream, SCStreamConfiguration, SCStreamOutput,
    SCStreamOutputType,
};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// Newest frame from ScreenCaptureKit. CoreVideo buffers are thread-safe to
/// retain and read, so it is fine to hand them between threads.
struct Frame(CFRetained<CVPixelBuffer>);
unsafe impl Send for Frame {}

#[derive(Default)]
struct Latest {
    frame: Option<Frame>,
    fresh: bool,
}

#[derive(Default)]
struct Shared {
    latest: Mutex<Latest>,
    signal: Condvar,
}

struct OutputIvars {
    shared: Arc<Shared>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements and this type has no Drop.
    #[unsafe(super(NSObject))]
    #[name = "BeamStreamOutput"]
    #[ivars = OutputIvars]
    struct StreamOutput;

    unsafe impl NSObjectProtocol for StreamOutput {}

    unsafe impl SCStreamOutput for StreamOutput {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn did_output(&self, _stream: &SCStream, sample: &CMSampleBuffer, kind: SCStreamOutputType) {
            if kind != SCStreamOutputType::Screen {
                return;
            }
            // Idle frames (nothing changed) carry no image.
            let Some(image) = (unsafe { sample.image_buffer() }) else { return };
            let shared = &self.ivars().shared;
            let mut latest = shared.latest.lock().unwrap();
            latest.frame = Some(Frame(image));
            latest.fresh = true;
            shared.signal.notify_one();
        }
    }
);

impl StreamOutput {
    fn new(shared: Arc<Shared>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(OutputIvars { shared });
        unsafe { msg_send![super(this), init] }
    }
}

struct Sck {
    stream: Retained<SCStream>,
    _output: Retained<StreamOutput>,
}
// ScreenCaptureKit objects may be used from any thread.
unsafe impl Send for Sck {}

pub struct ScreenCaptureKitCapturer {
    sck: Sck,
    shared: Arc<Shared>,
    native: (u32, u32),
}

/// True when running on at least macOS `major.minor`.
pub fn macos_at_least(major: isize, minor: isize) -> bool {
    let v = objc2_foundation::NSProcessInfo::processInfo().operatingSystemVersion();
    (v.majorVersion, v.minorVersion) >= (major, minor)
}

/// Asks macOS for Screen Recording permission (shows the system prompt once).
pub fn request_permission() {
    if !CGPreflightScreenCaptureAccess() {
        CGRequestScreenCaptureAccess();
    }
}

pub fn permission_hints() -> Vec<crate::PlatformHint> {
    use crate::{HintAction, PlatformHint};
    let mut hints = Vec::new();
    if !macos_at_least(12, 3) {
        hints.push(PlatformHint {
            text: "Sharing a Mac needs macOS 12.3 or newer. This Mac can still connect to other computers.".into(),
            actions: vec![],
        });
        return hints;
    }
    let settings = |anchor: &'static str| HintAction::OpenSettings(anchor);
    if !crate::input::accessibility_trusted() {
        hints.push(PlatformHint {
            text: "Turn on Beam under Accessibility so the other computer can use this Mac's mouse and keyboard. \
                   Already on? Click Reset, then allow it again."
                .into(),
            actions: vec![
                settings("x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"),
                HintAction::ResetPermissions,
            ],
        });
    }
    if !CGPreflightScreenCaptureAccess() {
        hints.push(PlatformHint {
            text: "Turn on Beam under Screen Recording so others can see this Mac's screen, then restart Beam. \
                   Already on? Click Reset, then allow it again."
                .into(),
            actions: vec![
                settings("x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture"),
                HintAction::ResetPermissions,
            ],
        });
    }
    if firewall_blocks_beam() {
        hints.push(PlatformHint {
            text: "The macOS Firewall may be blocking Beam, so other computers can't find or connect to this Mac.".into(),
            actions: vec![HintAction::AllowThroughFirewall],
        });
    }
    hints
}

fn app_path() -> Option<std::path::PathBuf> {
    let exe = std::env::current_exe().ok()?;
    Some(exe.ancestors().find(|p| p.extension().is_some_and(|e| e == "app")).map(|p| p.to_path_buf()).unwrap_or(exe))
}

/// Adds Beam to the application firewall's allow list. macOS asks for an
/// administrator password. With Beam's stable signature this lasts across updates.
pub fn allow_through_firewall() {
    let Some(app) = app_path() else { return };
    std::thread::spawn(move || {
        const FW: &str = "/usr/libexec/ApplicationFirewall/socketfilterfw";
        // Escape for an AppleScript string literal.
        let path = app.to_string_lossy().replace('\\', "\\\\").replace('"', "\\\"");
        let script = format!(
            "do shell script \"{FW} --add \" & quoted form of \"{path}\" & \" && {FW} --unblockapp \" & quoted form of \"{path}\" with administrator privileges"
        );
        match std::process::Command::new("/usr/bin/osascript").arg("-e").arg(&script).output() {
            Ok(o) if o.status.success() => log::info!("allowed Beam through the firewall"),
            Ok(o) => log::warn!("firewall allow failed: {}", String::from_utf8_lossy(&o.stderr).trim()),
            Err(e) => log::warn!("osascript: {e}"),
        }
        recheck_firewall_soon();
    });
}

/// macOS identifies an app's permissions by its code signature. After an update
/// from a differently signed build, Settings can show Beam as allowed while the
/// running copy isn't. Clearing Beam's entries lets macOS ask afresh.
pub fn reset_permissions() {
    let bundle_id = objc2_foundation::NSBundle::mainBundle()
        .bundleIdentifier()
        .map(|s| s.to_string())
        .unwrap_or_else(|| "com.chrisd1997.beam".to_string());
    for service in ["Accessibility", "ScreenCapture"] {
        match std::process::Command::new("/usr/bin/tccutil").args(["reset", service, &bundle_id]).output() {
            Ok(o) if o.status.success() => log::info!("reset {service} permission for {bundle_id}"),
            Ok(o) => log::warn!("tccutil reset {service}: {}", String::from_utf8_lossy(&o.stderr).trim()),
            Err(e) => log::warn!("tccutil: {e}"),
        }
    }
    crate::input::request_accessibility();
    CGRequestScreenCaptureAccess();
}

static FIREWALL: std::sync::Mutex<(Option<std::time::Instant>, bool)> = std::sync::Mutex::new((None, false));

fn recheck_firewall_soon() {
    FIREWALL.lock().unwrap().0 = None;
}

/// Whether the application firewall is on and Beam isn't clearly allowed.
/// Checked in the background (it runs a helper tool) and cached for a few seconds.
fn firewall_blocks_beam() -> bool {
    use std::time::{Duration, Instant};
    static STATE: &std::sync::Mutex<(Option<Instant>, bool)> = &FIREWALL;
    let mut state = STATE.lock().unwrap();
    if state.0.is_none_or(|t| t.elapsed() > Duration::from_secs(15)) {
        state.0 = Some(Instant::now());
        std::thread::spawn(|| {
            let blocked = check_firewall();
            STATE.lock().unwrap().1 = blocked;
        });
    }
    state.1
}

fn check_firewall() -> bool {
    const FW: &str = "/usr/libexec/ApplicationFirewall/socketfilterfw";
    let run = |args: &[&std::ffi::OsStr]| {
        std::process::Command::new(FW)
            .args(args)
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).to_lowercase())
            .unwrap_or_default()
    };
    if !run(&["--getglobalstate".as_ref()]).contains("enabled") {
        return false;
    }
    let Some(app) = app_path() else { return false };
    let answer = run(&["--getappblocked".as_ref(), app.as_os_str()]);
    log::info!("firewall is on; Beam: {}", answer.trim());
    // Not in the list, or blocked: either way incoming connections are dropped.
    let allowed = answer.contains("permit") || answer.contains("allow") || answer.contains("not block");
    !allowed
}

fn main_display() -> Result<Retained<SCDisplay>> {
    let (tx, rx) = bounded::<Result<SendDisplay, String>>(1);
    let handler = RcBlock::new(move |content: *mut SCShareableContent, error: *mut NSError| {
        let result = if let Some(content) = unsafe { content.as_ref() } {
            let displays = unsafe { content.displays() };
            let main = objc2_core_graphics::CGMainDisplayID();
            let chosen = displays.iter().find(|d| unsafe { d.displayID() } == main).or_else(|| displays.iter().next());
            chosen.ok_or_else(|| "no displays found".to_string())
        } else if let Some(error) = unsafe { error.as_ref() } {
            Err(error.localizedDescription().to_string())
        } else {
            Err("unknown error".to_string())
        };
        let _ = tx.send(result.map(SendDisplay));
    });
    unsafe { SCShareableContent::getShareableContentWithCompletionHandler(&handler) };
    rx.recv_timeout(Duration::from_secs(10))
        .map_err(|_| anyhow!("timed out asking macOS for the display list"))?
        .map(|d| d.0)
        .map_err(|e| {
            log::warn!("ScreenCaptureKit refused: {e}");
            anyhow!(
                "this Mac hasn't allowed Beam to record its screen yet. On the Mac, open Beam and follow the steps \
                 under \"This computer\" (if Beam already looks allowed in Settings, use Reset there)"
            )
        })
}

/// Carries the display object from ScreenCaptureKit's callback thread.
struct SendDisplay(Retained<SCDisplay>);
unsafe impl Send for SendDisplay {}

impl ScreenCaptureKitCapturer {
    pub fn new(fps: u32, stream_size: impl Fn((u32, u32)) -> (u32, u32)) -> Result<Self> {
        // ScreenCaptureKit is weak-linked; its classes don't exist before 12.3.
        if !macos_at_least(12, 3) {
            bail!("sharing a Mac needs macOS 12.3 or newer");
        }
        // The pre-check can be stale after an update, so ask but still try:
        // ScreenCaptureKit itself is the authority on whether we're allowed.
        if !CGPreflightScreenCaptureAccess() {
            CGRequestScreenCaptureAccess();
        }
        let display = main_display()?;
        let id = unsafe { display.displayID() };
        let native = CGDisplayCopyDisplayMode(id)
            .map(|m| (CGDisplayMode::pixel_width(Some(&m)) as u32, CGDisplayMode::pixel_height(Some(&m)) as u32))
            .filter(|(w, h)| *w > 0 && *h > 0)
            .unwrap_or_else(|| unsafe { (display.width() as u32, display.height() as u32) });
        let (w, h) = stream_size(native);

        let shared = Arc::new(Shared::default());
        unsafe {
            let filter = SCContentFilter::initWithDisplay_excludingWindows(SCContentFilter::alloc(), &display, &NSArray::new());
            let config = SCStreamConfiguration::new();
            config.setWidth(w as usize);
            config.setHeight(h as usize);
            config.setPixelFormat(kCVPixelFormatType_32BGRA);
            config.setMinimumFrameInterval(CMTime::new(1, fps.max(1) as i32));
            config.setShowsCursor(true);
            config.setQueueDepth(4);

            let stream = SCStream::initWithFilter_configuration_delegate(SCStream::alloc(), &filter, &config, None);
            let output = StreamOutput::new(shared.clone());
            let queue = DispatchQueue::new("beam.capture", None);
            stream
                .addStreamOutput_type_sampleHandlerQueue_error(
                    ProtocolObject::from_ref(&*output),
                    SCStreamOutputType::Screen,
                    Some(&queue),
                )
                .map_err(|e| anyhow!("adding stream output: {}", e.localizedDescription()))?;

            let (tx, rx) = bounded::<Option<String>>(1);
            let done = RcBlock::new(move |error: *mut NSError| {
                let _ = tx.send(error.as_ref().map(|e| e.localizedDescription().to_string()));
            });
            stream.startCaptureWithCompletionHandler(Some(&done));
            match rx.recv_timeout(Duration::from_secs(10)) {
                Ok(None) => {}
                Ok(Some(e)) => bail!("ScreenCaptureKit couldn't start: {e}"),
                Err(_) => bail!("ScreenCaptureKit didn't start in time"),
            }
            log::info!("ScreenCaptureKit capturing {}x{} (native {}x{}) at up to {fps} fps", w, h, native.0, native.1);
            Ok::<_, anyhow::Error>(ScreenCaptureKitCapturer { sck: Sck { stream, _output: output }, shared, native })
        }
        .context("starting screen capture")
    }
}

impl Capturer for ScreenCaptureKitCapturer {
    fn native_size(&self) -> (u32, u32) {
        self.native
    }

    fn acquire(&mut self, timeout: Duration) -> Result<bool> {
        let latest = self.shared.latest.lock().unwrap();
        let (mut latest, _) = self.shared.signal.wait_timeout_while(latest, timeout, |l| !l.fresh).unwrap();
        let fresh = latest.fresh;
        latest.fresh = false;
        Ok(fresh && latest.frame.is_some())
    }

    fn read(&mut self, out: &mut I420) -> Result<()> {
        let buffer = match &self.shared.latest.lock().unwrap().frame {
            Some(f) => f.0.clone(),
            None => return Ok(()),
        };
        unsafe {
            if CVPixelBufferLockBaseAddress(&buffer, CVPixelBufferLockFlags::ReadOnly) != 0 {
                bail!("couldn't lock pixel buffer");
            }
            let base = CVPixelBufferGetBaseAddress(&buffer) as *const u8;
            let (w, h, stride) =
                (CVPixelBufferGetWidth(&buffer), CVPixelBufferGetHeight(&buffer), CVPixelBufferGetBytesPerRow(&buffer));
            if !base.is_null() && w > 0 && h > 0 {
                let pixels = std::slice::from_raw_parts(base, stride * h);
                convert::bgra_to_i420(pixels, w, h, stride, out);
            }
            CVPixelBufferUnlockBaseAddress(&buffer, CVPixelBufferLockFlags::ReadOnly);
        }
        Ok(())
    }
}

impl Drop for ScreenCaptureKitCapturer {
    fn drop(&mut self) {
        unsafe { self.sck.stream.stopCaptureWithCompletionHandler(None) };
    }
}
