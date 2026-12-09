//! macOS input injection with Quartz events. Needs Accessibility permission.
//!
//! macOS has no public way to create virtual game controllers without an
//! Apple-granted entitlement, so controllers aren't supported on a Mac host.

use super::RumbleFn;
use beam_proto::{GamepadState, MouseButton};
use objc2_core_foundation::{CGPoint, CGRect};
use objc2_core_graphics::{
    CGDisplayBounds, CGEvent, CGEventField, CGEventFlags, CGEventTapLocation, CGEventType, CGMainDisplayID,
    CGMouseButton, CGScrollEventUnit,
};
use std::sync::Mutex;

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> u8;
    fn AXIsProcessTrustedWithOptions(options: *const objc2_foundation::NSDictionary) -> u8;
    static kAXTrustedCheckOptionPrompt: *const objc2_foundation::NSString;
}

/// Whether macOS lets Beam post keyboard and mouse events (Accessibility).
/// Without it, input from the other computer is silently ignored.
pub fn accessibility_trusted() -> bool {
    unsafe { AXIsProcessTrusted() != 0 }
}

/// Shows macOS's "allow Beam to control this computer" prompt if needed. This
/// also adds Beam to the Accessibility list, so the user only flips a switch.
pub fn request_accessibility() {
    use objc2_foundation::{NSDictionary, NSNumber};
    if accessibility_trusted() {
        return;
    }
    unsafe {
        let key = &*kAXTrustedCheckOptionPrompt;
        let yes = NSNumber::numberWithBool(true);
        let options = NSDictionary::from_slices(&[key], &[&*yes]);
        AXIsProcessTrustedWithOptions((&*options as *const NSDictionary<_, _>).cast());
    }
}

/// Modifier and button state, so synthesized events carry the right flags.
struct State {
    flags: CGEventFlags,
    buttons: u8,
    wheel_rem: (i32, i32),
}

static STATE: Mutex<State> = Mutex::new(State { flags: CGEventFlags(0), buttons: 0, wheel_rem: (0, 0) });

fn post(event: Option<objc2_core_foundation::CFRetained<CGEvent>>) {
    if let Some(e) = event {
        CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&e));
    }
}

fn modifier_flag(keycode: u16) -> Option<CGEventFlags> {
    Some(match keycode {
        0x38 | 0x3C => CGEventFlags::MaskShift,
        0x3B | 0x3E => CGEventFlags::MaskControl,
        0x3A | 0x3D => CGEventFlags::MaskAlternate,
        0x37 | 0x36 => CGEventFlags::MaskCommand,
        _ => return None,
    })
}

pub fn key(scancode: u16, down: bool) {
    let Some(keycode) = mac_keycode(scancode) else { return };
    let mut st = STATE.lock().unwrap();
    if let Some(flag) = modifier_flag(keycode) {
        if down {
            st.flags |= flag;
        } else {
            st.flags &= !flag;
        }
    }
    let event = CGEvent::new_keyboard_event(None, keycode, down);
    if let Some(e) = &event {
        CGEvent::set_flags(Some(e), st.flags);
    }
    post(event);
}

fn cursor() -> CGPoint {
    CGEvent::new(None).map(|e| CGEvent::location(Some(&e))).unwrap_or(CGPoint { x: 0.0, y: 0.0 })
}

fn clamp_to_display(p: CGPoint) -> CGPoint {
    let b: CGRect = CGDisplayBounds(CGMainDisplayID());
    CGPoint {
        x: p.x.clamp(b.origin.x, b.origin.x + b.size.width - 1.0),
        y: p.y.clamp(b.origin.y, b.origin.y + b.size.height - 1.0),
    }
}

pub fn mouse_move(dx: i32, dy: i32) {
    let st = STATE.lock().unwrap();
    let here = cursor();
    let to = clamp_to_display(CGPoint { x: here.x + dx as f64, y: here.y + dy as f64 });
    // While a button is held, macOS expects "dragged" events.
    let (kind, button) = if st.buttons & 1 != 0 {
        (CGEventType::LeftMouseDragged, CGMouseButton::Left)
    } else if st.buttons & 2 != 0 {
        (CGEventType::RightMouseDragged, CGMouseButton::Right)
    } else if st.buttons != 0 {
        (CGEventType::OtherMouseDragged, CGMouseButton::Center)
    } else {
        (CGEventType::MouseMoved, CGMouseButton::Left)
    };
    let event = CGEvent::new_mouse_event(None, kind, to, button);
    if let Some(e) = &event {
        // Games reading raw motion use the delta fields, not the position.
        CGEvent::set_integer_value_field(Some(e), CGEventField::MouseEventDeltaX, dx as i64);
        CGEvent::set_integer_value_field(Some(e), CGEventField::MouseEventDeltaY, dy as i64);
        CGEvent::set_flags(Some(e), st.flags);
    }
    post(event);
}

pub fn mouse_button(button: MouseButton, down: bool) {
    let mut st = STATE.lock().unwrap();
    let (bit, kind, cg_button, number) = match (button, down) {
        (MouseButton::Left, true) => (1, CGEventType::LeftMouseDown, CGMouseButton::Left, 0),
        (MouseButton::Left, false) => (1, CGEventType::LeftMouseUp, CGMouseButton::Left, 0),
        (MouseButton::Right, true) => (2, CGEventType::RightMouseDown, CGMouseButton::Right, 1),
        (MouseButton::Right, false) => (2, CGEventType::RightMouseUp, CGMouseButton::Right, 1),
        (MouseButton::Middle, d) => (4, if d { CGEventType::OtherMouseDown } else { CGEventType::OtherMouseUp }, CGMouseButton::Center, 2),
        (MouseButton::Back, d) => (8, if d { CGEventType::OtherMouseDown } else { CGEventType::OtherMouseUp }, CGMouseButton::Center, 3),
        (MouseButton::Forward, d) => (16, if d { CGEventType::OtherMouseDown } else { CGEventType::OtherMouseUp }, CGMouseButton::Center, 4),
    };
    if down {
        st.buttons |= bit;
    } else {
        st.buttons &= !bit;
    }
    let event = CGEvent::new_mouse_event(None, kind, cursor(), cg_button);
    if let Some(e) = &event {
        CGEvent::set_integer_value_field(Some(e), CGEventField::MouseEventButtonNumber, number);
        CGEvent::set_integer_value_field(Some(e), CGEventField::MouseEventClickState, 1);
        CGEvent::set_flags(Some(e), st.flags);
    }
    post(event);
}

/// `dx`/`dy` are in Windows wheel units (120 per notch).
pub fn wheel(dx: i32, dy: i32) {
    let mut st = STATE.lock().unwrap();
    st.wheel_rem.0 += dx;
    st.wheel_rem.1 += dy;
    let lines_y = st.wheel_rem.1 / 120;
    let lines_x = st.wheel_rem.0 / 120;
    st.wheel_rem.1 -= lines_y * 120;
    st.wheel_rem.0 -= lines_x * 120;
    if lines_x != 0 || lines_y != 0 {
        // Positive horizontal on macOS scrolls left; Windows' positive means right.
        post(CGEvent::new_scroll_wheel_event2(None, CGScrollEventUnit::Line, 2, lines_y, -lines_x, 0));
    }
}

pub fn gamepad_support() -> Result<(), String> {
    Err("macOS doesn't let apps create virtual controllers, so a Mac can't receive controller input".into())
}

pub struct Gamepads;

impl Gamepads {
    pub fn start(_rumble: RumbleFn) -> Result<Self, String> {
        gamepad_support().map(|_| Gamepads)
    }
    pub fn update(&self, _pad: u8, _connected: bool, _state: GamepadState) {}
}

/// PC set-1 scan code → macOS virtual key code (`kVK_*`).
fn mac_keycode(scancode: u16) -> Option<u16> {
    Some(match scancode {
        0x01 => 0x35, // Escape
        0x02 => 0x12,
        0x03 => 0x13,
        0x04 => 0x14,
        0x05 => 0x15,
        0x06 => 0x17,
        0x07 => 0x16,
        0x08 => 0x1A,
        0x09 => 0x1C,
        0x0A => 0x19,
        0x0B => 0x1D,
        0x0C => 0x1B, // -
        0x0D => 0x18, // =
        0x0E => 0x33, // Backspace
        0x0F => 0x30, // Tab
        0x10 => 0x0C, // Q
        0x11 => 0x0D,
        0x12 => 0x0E,
        0x13 => 0x0F,
        0x14 => 0x11,
        0x15 => 0x10,
        0x16 => 0x20,
        0x17 => 0x22,
        0x18 => 0x1F,
        0x19 => 0x23,
        0x1A => 0x21, // [
        0x1B => 0x1E, // ]
        0x1C => 0x24, // Return
        0x1D => 0x3B, // Left Control
        0x1E => 0x00, // A
        0x1F => 0x01,
        0x20 => 0x02,
        0x21 => 0x03,
        0x22 => 0x05,
        0x23 => 0x04,
        0x24 => 0x26,
        0x25 => 0x28,
        0x26 => 0x25,
        0x27 => 0x29, // ;
        0x28 => 0x27, // '
        0x29 => 0x32, // `
        0x2A => 0x38, // Left Shift
        0x2B => 0x2A, // backslash
        0x2C => 0x06, // Z
        0x2D => 0x07,
        0x2E => 0x08,
        0x2F => 0x09,
        0x30 => 0x0B,
        0x31 => 0x2D,
        0x32 => 0x2E,
        0x33 => 0x2B, // ,
        0x34 => 0x2F, // .
        0x35 => 0x2C, // /
        0x36 => 0x3C, // Right Shift
        0x37 => 0x43, // Keypad *
        0x38 => 0x3A, // Left Option (Alt)
        0x39 => 0x31, // Space
        0x3A => 0x39, // Caps Lock
        0x3B => 0x7A, // F1
        0x3C => 0x78,
        0x3D => 0x63,
        0x3E => 0x76,
        0x3F => 0x60,
        0x40 => 0x61,
        0x41 => 0x62,
        0x42 => 0x64,
        0x43 => 0x65,
        0x44 => 0x6D, // F10
        0x47 => 0x59, // Keypad 7
        0x48 => 0x5B,
        0x49 => 0x5C,
        0x4A => 0x4E, // Keypad -
        0x4B => 0x56,
        0x4C => 0x57,
        0x4D => 0x58,
        0x4E => 0x45, // Keypad +
        0x4F => 0x53,
        0x50 => 0x54,
        0x51 => 0x55,
        0x52 => 0x52, // Keypad 0
        0x53 => 0x41, // Keypad .
        0x56 => 0x0A, // ISO section
        0x57 => 0x67, // F11
        0x58 => 0x6F, // F12
        0x59 => 0x51, // Keypad =
        0x64 => 0x69, // F13
        0x65 => 0x6B,
        0x66 => 0x71,
        0x67 => 0x6A,
        0x68 => 0x40,
        0x69 => 0x4F,
        0x6A => 0x50,
        0x6B => 0x5A, // F20
        0x73 => 0x5E, // JIS underscore
        0x7D => 0x5D, // JIS yen
        0xE01C => 0x4C, // Keypad Enter
        0xE01D => 0x3E, // Right Control
        0xE020 => 0x4A, // Mute
        0xE02E => 0x49, // Volume down
        0xE030 => 0x48, // Volume up
        0xE035 => 0x4B, // Keypad /
        0xE038 => 0x3D, // Right Option
        0xE045 => 0x47, // Num Lock → Clear
        0xE047 => 0x73, // Home
        0xE048 => 0x7E, // Up
        0xE049 => 0x74, // Page Up
        0xE04B => 0x7B, // Left
        0xE04D => 0x7C, // Right
        0xE04F => 0x77, // End
        0xE050 => 0x7D, // Down
        0xE051 => 0x79, // Page Down
        0xE052 => 0x72, // Insert → Help
        0xE053 => 0x75, // Forward Delete
        0xE05B => 0x37, // Windows → Command
        0xE05C => 0x36, // Right Windows → Right Command
        0xE05D => 0x6E, // Menu
        _ => return None,
    })
}
