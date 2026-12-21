//! Keeps a full-screen game going through Windows' compositor while streaming.
//!
//! Desktop Duplication only sees frames that Windows' compositor (DWM) puts
//! together. A full-screen game can skip it and flip its frames straight to
//! the display ("independent flip"), and the extra frames that frame
//! generation (DLSS, FSR) presents often do: the stream then showed only the
//! game's own frames, at half the rate or less. Another window on top makes
//! Windows compose the screen, so this keeps a 1x1 window, nearly invisible
//! and click-through, over the captured display's corner for the length of a
//! stream. (Windows can still give the game a display plane of its own while
//! multiplane overlays are on; Beam's Settings can turn those off.)
//!
//! It costs the game a frame of delay on this computer's own screen, and may
//! pause variable refresh (G-Sync, FreeSync) there; the stream is unaffected.
//! `BEAM_NO_COMPOSE=1` turns it off.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::COLORREF;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::w;

pub struct KeepComposed {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl KeepComposed {
    /// Starts keeping the display whose top-left corner is at `corner` (desktop
    /// coordinates) composed, unless `BEAM_NO_COMPOSE` is set.
    pub fn start(corner: (i32, i32)) -> Option<Self> {
        if std::env::var_os("BEAM_NO_COMPOSE").is_some() {
            log::info!("not keeping the screen composed (BEAM_NO_COMPOSE)");
            return None;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let s = stop.clone();
        let (created, made) = std::sync::mpsc::channel();
        let thread = std::thread::Builder::new().name("beam-compose".into()).spawn(move || run(corner, &s, created)).ok()?;
        match made.recv_timeout(Duration::from_secs(2)) {
            Ok(Ok(())) => {
                log::info!("keeping the screen composed while streaming, so frame generation's frames are captured");
                Some(KeepComposed { stop, thread: Some(thread) })
            }
            Ok(Err(e)) => {
                log::warn!("couldn't keep the screen composed (frame generation may not reach the stream): {e}");
                None
            }
            Err(_) => {
                stop.store(true, Ordering::SeqCst);
                log::warn!("couldn't keep the screen composed: no window after 2 s");
                None
            }
        }
    }
}

impl Drop for KeepComposed {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn run(corner: (i32, i32), stop: &AtomicBool, created: std::sync::mpsc::Sender<windows::core::Result<()>>) {
    // SAFETY: plain Win32 calls on a window this thread creates, owns and destroys.
    unsafe {
        let window = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT | WS_EX_LAYERED | WS_EX_NOACTIVATE,
            w!("STATIC"),
            w!(""),
            WS_POPUP,
            corner.0,
            corner.1,
            1,
            1,
            None,
            None,
            None,
            None,
        );
        let window = match window {
            Ok(w) => w,
            Err(e) => {
                let _ = created.send(Err(e));
                return;
            }
        };
        // Almost transparent: a fully transparent window would be left out of
        // composition, which is the point of having it.
        let _ = SetLayeredWindowAttributes(window, COLORREF(0), 1, LWA_ALPHA);
        let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
        let _ = created.send(Ok(()));
        let mut msg = MSG::default();
        let mut raised = Instant::now();
        while !stop.load(Ordering::SeqCst) {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            // A game coming to the front can go above it; stay on top
            if raised.elapsed() >= Duration::from_millis(500) {
                let _ = SetWindowPos(window, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW);
                raised = Instant::now();
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = DestroyWindow(window);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::{HWND, RECT};

    /// Puts the 1x1 window up for a moment: it must exist, sit on top,
    /// and leave the active window alone.
    #[test]
    fn the_window_stays_on_top_without_taking_focus() {
        unsafe {
            let before = GetForegroundWindow();
            let keep = KeepComposed::start((0, 0)).expect("window created");
            std::thread::sleep(Duration::from_millis(700));
            assert_eq!(GetForegroundWindow(), before, "took the focus");
            // Find it among this process's top-level windows
            let mut found: Option<(HWND, RECT, u32)> = None;
            let mut w = FindWindowExW(None, None, w!("Static"), w!("")).ok();
            while let Some(h) = w {
                let mut pid = 0;
                GetWindowThreadProcessId(h, Some(&mut pid));
                if pid == std::process::id() {
                    let mut r = RECT::default();
                    let _ = GetWindowRect(h, &mut r);
                    found = Some((h, r, GetWindowLongW(h, GWL_EXSTYLE) as u32));
                    break;
                }
                w = FindWindowExW(None, Some(h), w!("Static"), w!("")).ok();
            }
            let (_, r, ex) = found.expect("window found");
            assert_eq!((r.left, r.top, r.right - r.left, r.bottom - r.top), (0, 0, 1, 1));
            assert!(ex & WS_EX_TOPMOST.0 != 0 && ex & WS_EX_TRANSPARENT.0 != 0 && ex & WS_EX_LAYERED.0 != 0);
            drop(keep);
        }
    }
}
