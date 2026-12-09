//! Injects remote keyboard, mouse and controller input into the host OS.

use beam_proto::{GamepadState, MouseButton, ReliableInput};
use std::collections::HashSet;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as platform;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(target_os = "macos")]
pub use macos::{accessibility_trusted, request_accessibility};

/// Inputs the OS refused since the last call (Windows: typically because the
/// focused app runs as administrator and Beam doesn't).
pub fn take_blocked() -> u32 {
    #[cfg(windows)]
    return windows::take_blocked();
    #[cfg(not(windows))]
    0
}

#[cfg(not(any(windows, target_os = "macos")))]
mod platform {
    use super::*;
    pub fn key(_scancode: u16, _down: bool) {}
    pub fn mouse_move(_dx: i32, _dy: i32) {}
    pub fn mouse_button(_b: MouseButton, _down: bool) {}
    pub fn wheel(_dx: i32, _dy: i32) {}
    pub fn gamepad_support() -> Result<(), String> {
        Err("controllers are not supported on this platform".into())
    }
    pub struct Gamepads;
    impl Gamepads {
        pub fn start(_rumble: super::RumbleFn) -> Result<Self, String> {
            Err("controllers are not supported on this platform".into())
        }
        pub fn update(&self, _pad: u8, _connected: bool, _state: GamepadState) {}
    }
}

/// Called with `(pad, large_motor, small_motor)` when a game makes a controller vibrate.
pub type RumbleFn = std::sync::Arc<dyn Fn(u8, u8, u8) + Send + Sync + 'static>;

/// Keyboard and mouse injection. Remembers what is held so a disconnect never
/// leaves a key stuck down on the host.
#[derive(Default)]
pub struct KeyboardMouse {
    keys: HashSet<u16>,
    buttons: HashSet<u8>,
}

fn button_id(b: MouseButton) -> u8 {
    b as u8
}

const ALL_BUTTONS: [MouseButton; 5] =
    [MouseButton::Left, MouseButton::Right, MouseButton::Middle, MouseButton::Back, MouseButton::Forward];

impl KeyboardMouse {
    pub fn apply(&mut self, input: ReliableInput) {
        match input {
            ReliableInput::Key { scancode, down } => {
                if down {
                    self.keys.insert(scancode);
                } else {
                    self.keys.remove(&scancode);
                }
                platform::key(scancode, down);
            }
            ReliableInput::MouseButton { button, down } => {
                if down {
                    self.buttons.insert(button_id(button));
                } else {
                    self.buttons.remove(&button_id(button));
                }
                platform::mouse_button(button, down);
            }
            ReliableInput::Wheel { dx, dy } => platform::wheel(dx, dy),
            ReliableInput::ReleaseAll => self.release_all(),
        }
    }

    pub fn mouse_move(&mut self, dx: i32, dy: i32) {
        if dx != 0 || dy != 0 {
            platform::mouse_move(dx, dy);
        }
    }

    pub fn release_all(&mut self) {
        for sc in self.keys.drain() {
            platform::key(sc, false);
        }
        for b in ALL_BUTTONS {
            if self.buttons.remove(&button_id(b)) {
                platform::mouse_button(b, false);
            }
        }
    }
}

impl Drop for KeyboardMouse {
    fn drop(&mut self) {
        self.release_all();
    }
}

/// Virtual controllers for one session.
///
/// If they can't be created yet (driver not installed), they're retried every
/// few seconds while controller input arrives, so installing the driver
/// mid-session makes controllers work without reconnecting.
pub struct Gamepads {
    inner: std::sync::Mutex<Option<platform::Gamepads>>,
    rumble: RumbleFn,
    last_try: std::sync::Mutex<std::time::Instant>,
}

impl Gamepads {
    pub fn start(rumble: RumbleFn) -> Self {
        let inner = match platform::Gamepads::start(rumble.clone()) {
            Ok(g) => Some(g),
            Err(reason) => {
                log::warn!("virtual controllers unavailable: {reason}");
                None
            }
        };
        Gamepads { inner: std::sync::Mutex::new(inner), rumble, last_try: std::sync::Mutex::new(std::time::Instant::now()) }
    }

    pub fn supported(&self) -> bool {
        self.inner.lock().unwrap().is_some()
    }

    pub fn update(&self, pad: u8, connected: bool, state: GamepadState) {
        let mut inner = self.inner.lock().unwrap();
        if inner.is_none() {
            let mut last = self.last_try.lock().unwrap();
            if last.elapsed() < std::time::Duration::from_secs(3) {
                return;
            }
            *last = std::time::Instant::now();
            if let Ok(g) = platform::Gamepads::start(self.rumble.clone()) {
                log::info!("virtual controllers are available now");
                *inner = Some(g);
            }
        }
        if let Some(g) = inner.as_ref() {
            g.update(pad, connected, state);
        }
    }
}

/// Reports whether controllers can be emulated, without creating any.
pub fn gamepad_support() -> Result<(), String> {
    platform::gamepad_support()
}
