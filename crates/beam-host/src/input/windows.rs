//! Windows input injection: `SendInput` for keyboard/mouse, ViGEmBus for controllers.

use super::RumbleFn;
use beam_proto::{GamepadState, MAX_GAMEPADS, MouseButton};
use crossbeam_channel::{Sender, unbounded};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use vigem_client::{Client, TargetId, XButtons, XGamepad, Xbox360Wired};
use windows::Win32::UI::Input::KeyboardAndMouse::*;

static BLOCKED: AtomicU32 = AtomicU32::new(0);

fn send(input: INPUT) {
    let sent = unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) };
    if sent == 0 {
        // Usually UIPI: the focused window belongs to an elevated process.
        BLOCKED.fetch_add(1, Ordering::Relaxed);
    }
}

/// Inputs Windows refused since the last call.
pub fn take_blocked() -> u32 {
    BLOCKED.swap(0, Ordering::Relaxed)
}

pub fn key(scancode: u16, down: bool) {
    let mut flags = KEYEVENTF_SCANCODE;
    if scancode & 0xFF00 == 0xE000 {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if !down {
        flags |= KEYEVENTF_KEYUP;
    }
    send(INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT { wVk: VIRTUAL_KEY(0), wScan: scancode & 0xFF, dwFlags: flags, time: 0, dwExtraInfo: 0 },
        },
    });
}

fn mouse(dx: i32, dy: i32, data: i32, flags: MOUSE_EVENT_FLAGS) {
    send(INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 { mi: MOUSEINPUT { dx, dy, mouseData: data as u32, dwFlags: flags, time: 0, dwExtraInfo: 0 } },
    });
}

pub fn mouse_move(dx: i32, dy: i32) {
    mouse(dx, dy, 0, MOUSEEVENTF_MOVE);
}

pub fn mouse_button(button: MouseButton, down: bool) {
    const XBUTTON1: i32 = 1;
    const XBUTTON2: i32 = 2;
    let (flags, data) = match (button, down) {
        (MouseButton::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
        (MouseButton::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
        (MouseButton::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
        (MouseButton::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
        (MouseButton::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
        (MouseButton::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
        (MouseButton::Back, true) => (MOUSEEVENTF_XDOWN, XBUTTON1),
        (MouseButton::Back, false) => (MOUSEEVENTF_XUP, XBUTTON1),
        (MouseButton::Forward, true) => (MOUSEEVENTF_XDOWN, XBUTTON2),
        (MouseButton::Forward, false) => (MOUSEEVENTF_XUP, XBUTTON2),
    };
    mouse(0, 0, data, flags);
}

pub fn wheel(dx: i32, dy: i32) {
    if dy != 0 {
        mouse(0, 0, dy, MOUSEEVENTF_WHEEL);
    }
    if dx != 0 {
        mouse(0, 0, dx, MOUSEEVENTF_HWHEEL);
    }
}

fn describe(e: vigem_client::Error) -> String {
    match e {
        vigem_client::Error::BusNotFound => {
            "the ViGEmBus controller driver isn't installed".to_string()
        }
        vigem_client::Error::BusVersionMismatch => "the installed ViGEmBus driver is too old".to_string(),
        other => format!("ViGEmBus error: {other}"),
    }
}

pub fn gamepad_support() -> Result<(), String> {
    Client::connect().map(|_| ()).map_err(describe)
}

type PadUpdate = (u8, bool, GamepadState);

/// Emulated Xbox 360 controllers, owned by one worker thread.
pub struct Gamepads {
    tx: Sender<PadUpdate>,
}

impl Gamepads {
    pub fn start(rumble: RumbleFn) -> Result<Self, String> {
        let client = Arc::new(Client::connect().map_err(describe)?);
        let (tx, rx) = unbounded::<PadUpdate>();
        std::thread::Builder::new()
            .name("beam-gamepads".into())
            .spawn(move || {
                let mut pads: Vec<Option<Xbox360Wired<Arc<Client>>>> = (0..MAX_GAMEPADS).map(|_| None).collect();
                while let Ok((pad, connected, state)) = rx.recv() {
                    let Some(slot) = pads.get_mut(pad as usize) else { continue };
                    if !connected {
                        if slot.take().is_some() {
                            log::info!("controller {pad} unplugged");
                        }
                        continue;
                    }
                    if slot.is_none() {
                        let mut target = Xbox360Wired::new(client.clone(), TargetId::XBOX360_WIRED);
                        if let Err(e) = target.plugin() {
                            log::warn!("could not plug in virtual controller {pad}: {e}");
                            continue;
                        }
                        let _ = target.wait_ready();
                        match target.request_notification() {
                            Ok(notif) => {
                                let rumble = rumble.clone();
                                notif.spawn_thread(move |_, n| rumble(pad, n.large_motor, n.small_motor));
                            }
                            Err(e) => log::debug!("no rumble for controller {pad}: {e}"),
                        }
                        log::info!("controller {pad} plugged in");
                        *slot = Some(target);
                    }
                    let report = XGamepad {
                        buttons: XButtons(state.buttons),
                        left_trigger: state.left_trigger,
                        right_trigger: state.right_trigger,
                        thumb_lx: state.thumb_lx,
                        thumb_ly: state.thumb_ly,
                        thumb_rx: state.thumb_rx,
                        thumb_ry: state.thumb_ry,
                    };
                    if let Some(target) = slot
                        && let Err(e) = target.update(&report) {
                            log::warn!("controller {pad} update failed: {e}");
                            *slot = None;
                        }
                }
                // Channel closed: dropping `pads` unplugs every controller.
            })
            .map_err(|e| e.to_string())?;
        Ok(Gamepads { tx })
    }

    pub fn update(&self, pad: u8, connected: bool, state: GamepadState) {
        let _ = self.tx.send((pad, connected, state));
    }
}
