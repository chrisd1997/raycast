//! The two protocols wired Xbox controllers speak over USB: the Xbox 360 one,
//! and GIP, which Xbox One and Series controllers (and their many clones) use.
//! Follows Linux's xpad driver, which handles a long list of third-party pads.
//!
//! A GIP controller stays dark and silent until the computer sends it a
//! power-on message; that's what "turning it on" means here.

use beam_proto::{GamepadState, buttons};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Xbox360,
    XboxOne,
}

impl Kind {
    /// Which protocol an interface speaks, by its class, subclass and protocol.
    pub fn of_interface(class: u8, subclass: u8, protocol: u8) -> Option<Kind> {
        match (class, subclass, protocol) {
            (0xff, 0x5d, 0x01) => Some(Kind::Xbox360),
            (0xff, 0x47, 0xd0) => Some(Kind::XboxOne),
            _ => None,
        }
    }

    /// A name for pads whose own name says nothing ("Controller").
    pub fn generic_name(self) -> &'static str {
        match self {
            Kind::Xbox360 => "Xbox 360 controller",
            Kind::XboxOne => "Xbox controller",
        }
    }
}

// GIP message types and flags.
const GIP_ACK: u8 = 0x01;
const GIP_ANNOUNCE: u8 = 0x02;
const GIP_VIRTUAL_KEY: u8 = 0x07;
const GIP_INPUT: u8 = 0x20;
const GIP_OPT_ACK: u8 = 0x10;
const GIP_OPT_INTERNAL: u8 = 0x20;

/// What a packet from the controller changed.
#[derive(Debug, Default, PartialEq)]
pub struct Update {
    /// The controller's state changed; read it with [`Pad::state`].
    pub changed: bool,
    /// Packets to send back, such as acknowledgements.
    pub send: Vec<Vec<u8>>,
}

/// One controller: decodes its reports and builds the packets sent to it.
pub struct Pad {
    kind: Kind,
    vendor: u16,
    product: u16,
    seq: u8,
    state: GamepadState,
}

impl Pad {
    pub fn new(kind: Kind, vendor: u16, product: u16) -> Self {
        Pad { kind, vendor, product, seq: 0, state: GamepadState::default() }
    }

    pub fn state(&self) -> GamepadState {
        self.state
    }

    /// GIP numbers every message the computer sends; 0 is left out.
    fn next_seq(&mut self) -> u8 {
        self.seq = self.seq.wrapping_add(1).max(1);
        self.seq
    }

    fn gip(&mut self, mut packet: Vec<u8>) -> Vec<u8> {
        packet[2] = self.next_seq();
        packet
    }

    /// Packets that switch the controller on and make it send input.
    pub fn init(&mut self) -> Vec<Vec<u8>> {
        if self.kind == Kind::Xbox360 {
            return Vec::new(); // Sends input from the start; the light is set with the player number.
        }
        let (v, p) = (self.vendor, self.product);
        let mut out = Vec::new();
        // Titanfall 2 and Hori pads want their identity acknowledged first.
        if (v, p) == (0x0e6f, 0x0165) || (v, p) == (0x0f0d, 0x0067) {
            out.push(vec![GIP_ACK, GIP_OPT_INTERNAL, 0, 0x09, 0x00, 0x04, GIP_OPT_INTERNAL, 0x3a, 0, 0, 0, 0x80, 0]);
        }
        // Power on: every GIP pad needs this.
        out.push(vec![0x05, GIP_OPT_INTERNAL, 0, 0x01, 0x00]);
        // Xbox One S and Elite 2 pads last used over Bluetooth.
        if v == 0x045e && matches!(p, 0x02ea | 0x0b00) {
            out.push(vec![0x05, GIP_OPT_INTERNAL, 0, 0x0f, 0x06]);
        }
        // Light the Xbox button.
        out.push(vec![0x0a, GIP_OPT_INTERNAL, 0, 0x03, 0x00, 0x01, 0x14]);
        // PDP pads wait to be told they passed authentication.
        if v == 0x0e6f {
            out.push(vec![0x06, GIP_OPT_INTERNAL, 0, 0x02, 0x01, 0x00]);
        }
        // Some PowerA pads only start after a (cancelled) rumble.
        if v == 0x24c6 && matches!(p, 0x541a | 0x542a | 0x543a) {
            out.push(vec![0x09, 0x00, 0, 0x09, 0x00, 0x0f, 0x00, 0x00, 0x1d, 0x1d, 0xff, 0x00, 0x00]);
            out.push(vec![0x09, 0x00, 0, 0x09, 0x00, 0x0f, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
        }
        out.into_iter().map(|p| self.gip(p)).collect()
    }

    /// Reads one packet from the controller.
    pub fn on_packet(&mut self, data: &[u8]) -> Update {
        match self.kind {
            Kind::Xbox360 => self.on_360(data),
            Kind::XboxOne => self.on_gip(data),
        }
    }

    fn on_360(&mut self, d: &[u8]) -> Update {
        // Type 0 is input; others report the light and rumble.
        if d.len() < 14 || d[0] != 0x00 {
            return Update::default();
        }
        let state = GamepadState {
            // Same bits as XInput; bit 11 is unused.
            buttons: u16::from_le_bytes([d[2], d[3]]) & !0x0800,
            left_trigger: d[4],
            right_trigger: d[5],
            thumb_lx: i16::from_le_bytes([d[6], d[7]]),
            thumb_ly: i16::from_le_bytes([d[8], d[9]]),
            thumb_rx: i16::from_le_bytes([d[10], d[11]]),
            thumb_ry: i16::from_le_bytes([d[12], d[13]]),
        };
        self.set(state)
    }

    fn on_gip(&mut self, d: &[u8]) -> Update {
        if d.len() < 4 {
            return Update::default();
        }
        let (kind, flags, seq, len) = (d[0], d[1], d[2], d[3]);
        let mut update = Update::default();
        if flags & GIP_OPT_ACK != 0 {
            // Unacknowledged messages are repeated, and the Xbox button stops reporting.
            update.send.push(vec![GIP_ACK, GIP_OPT_INTERNAL, seq, 0x09, 0x00, kind, flags & GIP_OPT_INTERNAL, len, 0, 0, 0, 0, 0]);
        }
        match kind {
            // The controller (re)announced itself, after a reset or power cycle: switch it on again.
            GIP_ANNOUNCE if flags & GIP_OPT_INTERNAL != 0 => update.send.extend(self.init()),
            GIP_VIRTUAL_KEY if d.len() >= 5 => {
                let mut state = self.state;
                state.buttons = if d[4] & 0x03 != 0 { state.buttons | buttons::GUIDE } else { state.buttons & !buttons::GUIDE };
                update.changed = self.set(state).changed;
            }
            GIP_INPUT if d.len() >= 18 => {
                const BITS: [(usize, u8, u16); 14] = [
                    (4, 0x04, buttons::START),
                    (4, 0x08, buttons::BACK),
                    (4, 0x10, buttons::A),
                    (4, 0x20, buttons::B),
                    (4, 0x40, buttons::X),
                    (4, 0x80, buttons::Y),
                    (5, 0x01, buttons::DPAD_UP),
                    (5, 0x02, buttons::DPAD_DOWN),
                    (5, 0x04, buttons::DPAD_LEFT),
                    (5, 0x08, buttons::DPAD_RIGHT),
                    (5, 0x10, buttons::LEFT_SHOULDER),
                    (5, 0x20, buttons::RIGHT_SHOULDER),
                    (5, 0x40, buttons::LEFT_THUMB),
                    (5, 0x80, buttons::RIGHT_THUMB),
                ];
                let mut b = self.state.buttons & buttons::GUIDE;
                for (byte, mask, bit) in BITS {
                    if d[byte] & mask != 0 {
                        b |= bit;
                    }
                }
                // Triggers run 0..=1023.
                let trigger = |i: usize| -> u8 {
                    let v = u16::from_le_bytes([d[i], d[i + 1]]).min(1023) as u32;
                    ((v * 255 + 511) / 1023) as u8
                };
                let stick = |i: usize| i16::from_le_bytes([d[i], d[i + 1]]);
                let state = GamepadState {
                    buttons: b,
                    left_trigger: trigger(6),
                    right_trigger: trigger(8),
                    thumb_lx: stick(10),
                    thumb_ly: stick(12),
                    thumb_rx: stick(14),
                    thumb_ry: stick(16),
                };
                update.changed = self.set(state).changed;
            }
            _ => {}
        }
        update
    }

    fn set(&mut self, state: GamepadState) -> Update {
        let changed = state != self.state;
        self.state = state;
        Update { changed, send: Vec::new() }
    }

    /// Rumble, as XInput gives it: heavy (left) and light (right) motor, 0..=255.
    pub fn rumble(&mut self, large: u8, small: u8) -> Vec<u8> {
        match self.kind {
            Kind::Xbox360 => vec![0x00, 0x08, 0x00, large, small, 0x00, 0x00, 0x00],
            Kind::XboxOne => {
                // Motor strength runs 0..=100; the effect lasts until replaced.
                let pct = |v: u8| ((v as u16 * 100 + 127) / 255) as u8;
                let p = vec![0x09, 0x00, 0, 0x09, 0x00, 0x0f, 0x00, 0x00, pct(large), pct(small), 0xff, 0x00, 0xeb];
                self.gip(p)
            }
        }
    }

    /// Lights the player number (Xbox 360 pads only; GIP pads have one light).
    pub fn player(&mut self, slot: u8) -> Option<Vec<u8>> {
        (self.kind == Kind::Xbox360).then(|| vec![0x01, 0x03, 0x06 + slot.min(3)])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gip_input(b4: u8, b5: u8, lt: u16, rt: u16, sticks: [i16; 4]) -> Vec<u8> {
        let mut d = vec![GIP_INPUT, 0x00, 0x07, 0x0e, b4, b5];
        d.extend(lt.to_le_bytes());
        d.extend(rt.to_le_bytes());
        for s in sticks {
            d.extend(s.to_le_bytes());
        }
        d
    }

    #[test]
    fn gip_power_on_comes_first_and_is_numbered() {
        let mut pad = Pad::new(Kind::XboxOne, 0x045e, 0x02dd);
        let init = pad.init();
        assert_eq!(init[0], vec![0x05, 0x20, 1, 0x01, 0x00]);
        assert_eq!(init[1], vec![0x0a, 0x20, 2, 0x03, 0x00, 0x01, 0x14]);
        assert_eq!(init.len(), 2);
    }

    #[test]
    fn gip_vendor_extras() {
        assert_eq!(Pad::new(Kind::XboxOne, 0x045e, 0x02ea).init().len(), 3);
        assert_eq!(Pad::new(Kind::XboxOne, 0x0e6f, 0x02ab).init().len(), 3);
        assert_eq!(Pad::new(Kind::XboxOne, 0x24c6, 0x543a).init().len(), 4);
        assert_eq!(Pad::new(Kind::XboxOne, 0x0f0d, 0x0067).init()[0][0], GIP_ACK);
        assert!(Pad::new(Kind::Xbox360, 0x045e, 0x028e).init().is_empty());
    }

    #[test]
    fn gip_input_maps_to_xinput() {
        let mut pad = Pad::new(Kind::XboxOne, 0x045e, 0x02dd);
        let up = pad.on_packet(&gip_input(0x10 | 0x04, 0x01 | 0x20, 1023, 512, [-32768, 32767, 100, -100]));
        assert!(up.changed && up.send.is_empty());
        let s = pad.state();
        assert_eq!(s.buttons, buttons::A | buttons::START | buttons::DPAD_UP | buttons::RIGHT_SHOULDER);
        assert_eq!((s.left_trigger, s.right_trigger), (255, 128));
        assert_eq!((s.thumb_lx, s.thumb_ly, s.thumb_rx, s.thumb_ry), (-32768, 32767, 100, -100));
        // The same report again changes nothing.
        assert!(!pad.on_packet(&gip_input(0x14, 0x21, 1023, 512, [-32768, 32767, 100, -100])).changed);
    }

    #[test]
    fn gip_guide_button_is_acknowledged_and_survives_input() {
        let mut pad = Pad::new(Kind::XboxOne, 0x045e, 0x02dd);
        let up = pad.on_packet(&[GIP_VIRTUAL_KEY, 0x30, 0x2a, 0x02, 0x01, 0x5b]);
        assert!(up.changed);
        assert_eq!(up.send, vec![vec![0x01, 0x20, 0x2a, 0x09, 0x00, 0x07, 0x20, 0x02, 0, 0, 0, 0, 0]]);
        pad.on_packet(&gip_input(0x10, 0, 0, 0, [0; 4]));
        assert_eq!(pad.state().buttons, buttons::GUIDE | buttons::A);
        pad.on_packet(&[GIP_VIRTUAL_KEY, 0x20, 0x2b, 0x02, 0x00, 0x5b]);
        assert_eq!(pad.state().buttons, buttons::A);
    }

    #[test]
    fn gip_announce_switches_it_on_again() {
        let mut pad = Pad::new(Kind::XboxOne, 0x045e, 0x02dd);
        pad.init();
        let up = pad.on_packet(&[GIP_ANNOUNCE, 0x20, 0x01, 0x1c, 0, 0, 0, 0]);
        assert_eq!(up.send[0], vec![0x05, 0x20, 3, 0x01, 0x00]);
        // Heartbeats and short packets are ignored.
        assert_eq!(pad.on_packet(&[0x03, 0x20, 0x02, 0x04, 0x80, 0, 0, 0]), Update::default());
        assert_eq!(pad.on_packet(&[GIP_INPUT, 0, 1]), Update::default());
    }

    #[test]
    fn gip_rumble_scales_to_percent() {
        let mut pad = Pad::new(Kind::XboxOne, 0x045e, 0x02dd);
        assert_eq!(pad.rumble(255, 128), vec![0x09, 0x00, 1, 0x09, 0x00, 0x0f, 0x00, 0x00, 100, 50, 0xff, 0x00, 0xeb]);
        assert_eq!(pad.rumble(0, 0)[8..10], [0, 0]);
        assert!(pad.player(0).is_none());
    }

    #[test]
    fn xbox360_report_is_xinput() {
        let mut pad = Pad::new(Kind::Xbox360, 0x045e, 0x028e);
        let mut d = vec![0x00, 0x14, 0x11, 0x14, 200, 10];
        for s in [1i16, -1, 300, -300] {
            d.extend(s.to_le_bytes());
        }
        d.extend([0; 6]);
        assert!(pad.on_packet(&d).changed);
        let s = pad.state();
        assert_eq!(s.buttons, buttons::DPAD_UP | buttons::START | buttons::GUIDE | buttons::A);
        assert_eq!((s.left_trigger, s.right_trigger, s.thumb_lx, s.thumb_ly, s.thumb_rx, s.thumb_ry), (200, 10, 1, -1, 300, -300));
        // LED and rumble status reports are not input.
        assert!(!pad.on_packet(&[0x01, 0x03, 0x06]).changed);
        assert_eq!(pad.rumble(255, 1), vec![0x00, 0x08, 0x00, 255, 1, 0, 0, 0]);
        assert_eq!(pad.player(1), Some(vec![0x01, 0x03, 0x07]));
    }

    #[test]
    fn interface_kinds() {
        assert_eq!(Kind::of_interface(0xff, 0x47, 0xd0), Some(Kind::XboxOne));
        assert_eq!(Kind::of_interface(0xff, 0x5d, 0x01), Some(Kind::Xbox360));
        assert_eq!(Kind::of_interface(0xff, 0x5d, 0x03), None); // the 360 headset port
        assert_eq!(Kind::of_interface(0x03, 0x00, 0x00), None);
    }
}
