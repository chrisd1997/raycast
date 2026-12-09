//! The two protocols wired Xbox controllers speak over USB: the Xbox 360 one,
//! and GIP, which Xbox One and Series controllers (and their many clones) use.
//!
//! GIP startup follows Microsoft's spec (MS-GIPUSB) and what Windows and Steam
//! do. A controller announces itself with a Hello every 500 ms; the host asks
//! for its description (metadata), acknowledges the pieces, sends START, tells
//! it the security check passed (Windows "succeeds the security exchange by
//! default"), and lights the Xbox button. Until then some controllers (PDP and
//! Turtle Beach ones, for example) stay dark and send no input. Per-vendor
//! extras come from Linux's xpad driver.

use beam_proto::{GamepadState, buttons};
use std::time::{Duration, Instant};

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

// GIP message types.
pub const GIP_ACK: u8 = 0x01;
pub const GIP_HELLO: u8 = 0x02;
pub const GIP_STATUS: u8 = 0x03;
pub const GIP_METADATA: u8 = 0x04;
const GIP_SET_STATE: u8 = 0x05;
const GIP_SECURITY: u8 = 0x06;
pub const GIP_GUIDE: u8 = 0x07;
pub const GIP_RUMBLE: u8 = 0x09;
const GIP_LED: u8 = 0x0a;
pub const GIP_INPUT: u8 = 0x20;
// GIP header flags.
const FRAGMENT: u8 = 0x80;
const FIRST_FRAGMENT: u8 = 0x40;
const SYSTEM: u8 = 0x20;
const ACK_ME: u8 = 0x10;

/// A controller sends a Hello every 500 ms until answered.
const HELLO_WAIT: Duration = Duration::from_millis(600);
/// How long to wait for (the next piece of) the controller's description.
const METADATA_WAIT: Duration = Duration::from_millis(400);
/// Steam waits this long after START before lighting the Xbox button.
const LIGHT_DELAY: Duration = Duration::from_millis(150);
/// The light again, for controllers still busy starting up the first time.
const RELIGHT_DELAY: Duration = Duration::from_secs(1);
/// Guide button light: on, at the intensity Windows uses (the spec allows 0..=47).
const LIGHT_INTENSITY: u8 = 0x14;

/// Where a GIP controller's startup is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    /// Waiting for its Hello (or, if it's already running, for the wait to end).
    Hello { until: Instant },
    /// Asked for its description.
    Metadata { until: Instant },
    /// Switched on; the light follows.
    Light { at: Instant },
    /// Lit; lit once more a moment later.
    Relight { at: Instant },
    Ready,
}

/// A description arriving in pieces.
#[derive(Clone, Copy)]
struct Transfer {
    total: u32,
    received: u32,
}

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
    /// Sequence numbers: one shared by most system messages, one per type for
    /// the rest (security, extended commands, and non-system ones like rumble).
    shared_seq: u8,
    own_seq: [u8; 32],
    stage: Stage,
    metadata: Option<Transfer>,
    state: GamepadState,
}

impl Pad {
    pub fn new(kind: Kind, vendor: u16, product: u16, now: Instant) -> Self {
        let stage = match kind {
            Kind::Xbox360 => Stage::Ready, // Sends input from the start; the light shows the player number.
            Kind::XboxOne => Stage::Hello { until: now + HELLO_WAIT },
        };
        Pad { kind, vendor, product, shared_seq: 0, own_seq: [0; 32], stage, metadata: None, state: GamepadState::default() }
    }

    pub fn state(&self) -> GamepadState {
        self.state
    }

    pub fn stage(&self) -> Stage {
        self.stage
    }

    /// GIP numbers the messages the computer sends, 1..=255 then 1 again.
    fn gip(&mut self, mut packet: Vec<u8>) -> Vec<u8> {
        let (kind, flags) = (packet[0], packet[1]);
        let shared = flags & SYSTEM != 0 && !matches!(kind, GIP_SECURITY | 0x1e);
        let seq = if shared { &mut self.shared_seq } else { &mut self.own_seq[(kind & 0x1f) as usize] };
        *seq = seq.wrapping_add(1).max(1);
        packet[2] = *seq;
        packet
    }

    /// Packets due by now: the next startup step when its wait is over.
    pub fn poll(&mut self, now: Instant) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        match self.stage {
            Stage::Hello { until } if now >= until => self.ask_metadata(now, &mut out),
            Stage::Metadata { until } if now >= until => self.switch_on(now, &mut out),
            Stage::Light { at } if now >= at => {
                out.push(self.light());
                self.stage = Stage::Relight { at: now + RELIGHT_DELAY };
            }
            Stage::Relight { at } if now >= at => {
                out.push(self.light());
                self.stage = Stage::Ready;
            }
            _ => {}
        }
        out
    }

    fn light(&mut self) -> Vec<u8> {
        self.gip(vec![GIP_LED, SYSTEM, 0, 0x03, 0x00, 0x01, LIGHT_INTENSITY])
    }

    fn ask_metadata(&mut self, now: Instant, out: &mut Vec<Vec<u8>>) {
        out.push(self.gip(vec![GIP_METADATA, SYSTEM, 0, 0x00]));
        self.metadata = None;
        self.stage = Stage::Metadata { until: now + METADATA_WAIT };
    }

    /// START, "security passed", and what some makes need before they send input.
    fn switch_on(&mut self, now: Instant, out: &mut Vec<Vec<u8>>) {
        let (v, p) = (self.vendor, self.product);
        let mut packets = Vec::new();
        // Titanfall 2 and Hori pads want their identity acknowledged first.
        if (v, p) == (0x0e6f, 0x0165) || (v, p) == (0x0f0d, 0x0067) {
            packets.push(vec![GIP_ACK, SYSTEM, 0, 0x09, 0x00, GIP_METADATA, SYSTEM, 0x3a, 0, 0, 0, 0x80, 0]);
        }
        packets.push(vec![GIP_SET_STATE, SYSTEM, 0, 0x01, 0x00]);
        // Security control: passed. Windows sends this to every controller; PDP and
        // Turtle Beach ones (among others) stay dark and send no input without it.
        packets.push(vec![GIP_SECURITY, SYSTEM, 0, 0x02, 0x01, 0x00]);
        // Xbox One S and Elite 2 pads last used over Bluetooth.
        if v == 0x045e && matches!(p, 0x02ea | 0x0b00) {
            packets.push(vec![GIP_SET_STATE, SYSTEM, 0, 0x0f, 0x06]);
        }
        // Some PowerA pads only start after a (cancelled) rumble.
        if v == 0x24c6 && matches!(p, 0x541a | 0x542a | 0x543a) {
            packets.push(vec![GIP_RUMBLE, 0x00, 0, 0x09, 0x00, 0x0f, 0x00, 0x00, 0x1d, 0x1d, 0xff, 0x00, 0x00]);
            packets.push(vec![GIP_RUMBLE, 0x00, 0, 0x09, 0x00, 0x0f, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
        }
        for p in packets {
            let p = self.gip(p);
            out.push(p);
        }
        self.metadata = None;
        self.stage = Stage::Light { at: now + LIGHT_DELAY };
    }

    /// Reads one packet from the controller.
    pub fn on_packet(&mut self, data: &[u8], now: Instant) -> Update {
        match self.kind {
            Kind::Xbox360 => self.on_360(data),
            Kind::XboxOne => self.on_gip(data, now),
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

    fn on_gip(&mut self, d: &[u8], now: Instant) -> Update {
        let mut update = Update::default();
        if d.len() < 4 {
            return update;
        }
        let (kind, flags, seq) = (d[0], d[1], d[2]);
        let mut at = 3;
        let Some(len) = varint(d, &mut at) else { return update };
        if flags & FRAGMENT != 0 {
            // Total length (first piece) or offset (later pieces).
            let Some(tlo) = varint(d, &mut at) else { return update };
            if kind == GIP_METADATA && flags & SYSTEM != 0 {
                self.on_metadata(flags, seq, len, tlo, now, &mut update.send);
            } else if flags & ACK_ME != 0 {
                update.send.push(ack(seq, kind, flags, len, 0));
            }
            return update;
        }
        if flags & ACK_ME != 0 {
            // Unacknowledged messages are repeated, and the Xbox button stops reporting.
            update.send.push(ack(seq, kind, flags, len, 0));
        }
        let system = flags & SYSTEM != 0;
        match kind {
            // It (re)announced itself: just plugged in, woken by its Xbox button, or reset.
            GIP_HELLO if system => self.ask_metadata(now, &mut update.send),
            // A description small enough for one packet.
            GIP_METADATA if system && matches!(self.stage, Stage::Metadata { .. }) => self.switch_on(now, &mut update.send),
            GIP_GUIDE if d.len() >= 5 => {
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

    /// A piece of the controller's description. Pieces that ask for it are
    /// acknowledged with how much has arrived and how much is left; an empty
    /// last piece ("metadata complete") ends the exchange.
    fn on_metadata(&mut self, flags: u8, seq: u8, len: u32, tlo: u32, now: Instant, send: &mut Vec<Vec<u8>>) {
        if flags & FIRST_FRAGMENT != 0 {
            self.metadata = Some(Transfer { total: tlo, received: len });
        } else if len == 0 {
            if matches!(self.stage, Stage::Metadata { .. }) {
                self.switch_on(now, send);
            }
            return;
        } else if let Some(t) = self.metadata.as_mut()
            && tlo == t.received
        {
            t.received += len;
        }
        if let Stage::Metadata { until } = &mut self.stage {
            *until = now + METADATA_WAIT;
        }
        if flags & ACK_ME != 0 {
            let (received, left) = self.metadata.map_or((len, 0), |t| (t.received, t.total.saturating_sub(t.received)));
            send.push(ack(seq, GIP_METADATA, flags, received, left));
        }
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
                let p = vec![GIP_RUMBLE, 0x00, 0, 0x09, 0x00, 0x0f, 0x00, 0x00, pct(large), pct(small), 0xff, 0x00, 0xeb];
                self.gip(p)
            }
        }
    }

    /// Lights the player number (Xbox 360 pads only; GIP pads have one light).
    pub fn player(&mut self, slot: u8) -> Option<Vec<u8>> {
        (self.kind == Kind::Xbox360).then(|| vec![0x01, 0x03, 0x06 + slot.min(3)])
    }
}

/// An acknowledgement: the message's type and sequence number, the bytes
/// received so far and the bytes still to come.
fn ack(seq: u8, kind: u8, flags: u8, received: u32, left: u32) -> Vec<u8> {
    let [r0, r1, ..] = received.to_le_bytes();
    let [l0, l1, ..] = left.to_le_bytes();
    vec![GIP_ACK, SYSTEM, seq, 0x09, 0x00, kind, flags & SYSTEM, r0, r1, 0, 0, l0, l1]
}

/// GIP lengths and offsets: 7 bits per byte, low first, bit 7 set if more follow.
fn varint(d: &[u8], at: &mut usize) -> Option<u32> {
    let mut value = 0u32;
    for shift in [0, 7, 14, 21] {
        let b = *d.get(*at)?;
        *at += 1;
        value |= ((b & 0x7f) as u32) << shift;
        if b & 0x80 == 0 {
            return Some(value);
        }
    }
    None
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

    fn ready_pad() -> Pad {
        let t = Instant::now();
        let mut pad = Pad::new(Kind::XboxOne, 0x045e, 0x02dd, t);
        pad.poll(t + HELLO_WAIT);
        pad.poll(t + HELLO_WAIT + METADATA_WAIT);
        pad.poll(t + HELLO_WAIT + METADATA_WAIT + LIGHT_DELAY);
        pad.poll(t + HELLO_WAIT + METADATA_WAIT + LIGHT_DELAY + RELIGHT_DELAY);
        assert_eq!(pad.stage(), Stage::Ready);
        pad
    }

    #[test]
    fn hello_metadata_start_then_light() {
        let t = Instant::now();
        let mut pad = Pad::new(Kind::XboxOne, 0x045e, 0x02dd, t);
        assert!(pad.poll(t).is_empty());
        // The controller says hello: ask for its description.
        let up = pad.on_packet(&[GIP_HELLO, 0x20, 0x01, 0x1c, 0, 0, 0, 0], t);
        assert_eq!(up.send, vec![vec![0x04, 0x20, 1, 0x00]]);
        // First piece: 58 of 186 bytes, wants an ACK. Header: length 0x3a, total 186 as two bytes.
        let mut first = vec![GIP_METADATA, 0xf0, 0x05, 0x3a, 0x80 | (186 & 0x7f), 186 >> 7];
        first.extend([0u8; 58]);
        let up = pad.on_packet(&first, t);
        assert_eq!(up.send, vec![vec![0x01, 0x20, 0x05, 0x09, 0x00, 0x04, 0x20, 58, 0, 0, 0, 128, 0]]);
        // A middle piece without ACK, then the last one with it.
        let mut middle = vec![GIP_METADATA, 0xa0, 0x05, 0x80 | 64, 0x00, 58];
        middle.extend([0u8; 64]);
        assert!(pad.on_packet(&middle, t).send.is_empty());
        let mut last = vec![GIP_METADATA, 0xb0, 0x05, 0x80 | 64, 0x00, 0x80 | (122 & 0x7f), 122 >> 7];
        last.extend([0u8; 64]);
        let up = pad.on_packet(&last, t);
        assert_eq!(up.send, vec![vec![0x01, 0x20, 0x05, 0x09, 0x00, 0x04, 0x20, 186, 0, 0, 0, 0, 0]]);
        // "Metadata complete": START, then "security passed" (numbered on its own),
        // and the light after a moment, once more a second later.
        let up = pad.on_packet(&[GIP_METADATA, 0xa0, 0x05, 0x00, 0x80 | (186 & 0x7f), 186 >> 7], t);
        assert_eq!(up.send, vec![vec![0x05, 0x20, 2, 0x01, 0x00], vec![0x06, 0x20, 1, 0x02, 0x01, 0x00]]);
        assert!(pad.poll(t + LIGHT_DELAY / 2).is_empty());
        assert_eq!(pad.poll(t + LIGHT_DELAY), vec![vec![0x0a, 0x20, 3, 0x03, 0x00, 0x01, 0x14]]);
        assert!(pad.poll(t + LIGHT_DELAY + RELIGHT_DELAY / 2).is_empty());
        assert_eq!(pad.poll(t + LIGHT_DELAY + RELIGHT_DELAY), vec![vec![0x0a, 0x20, 4, 0x03, 0x00, 0x01, 0x14]]);
        assert_eq!(pad.stage(), Stage::Ready);
    }

    #[test]
    fn already_running_controller_is_started_after_waits() {
        let t = Instant::now();
        let mut pad = Pad::new(Kind::XboxOne, 0x045e, 0x02dd, t);
        assert_eq!(pad.poll(t + HELLO_WAIT), vec![vec![0x04, 0x20, 1, 0x00]]);
        assert_eq!(pad.poll(t + HELLO_WAIT + METADATA_WAIT), vec![vec![0x05, 0x20, 2, 0x01, 0x00], vec![0x06, 0x20, 1, 0x02, 0x01, 0x00]]);
        assert_eq!(pad.poll(t + HELLO_WAIT + METADATA_WAIT + LIGHT_DELAY)[0][0], GIP_LED);
        // A later Hello (it was reset or woken) starts over.
        let up = pad.on_packet(&[GIP_HELLO, 0x20, 0x09, 0x1c, 0, 0, 0, 0], t);
        assert_eq!(up.send, vec![vec![0x04, 0x20, 4, 0x00]]);
    }

    #[test]
    fn vendor_extras_go_with_start() {
        let t = Instant::now();
        let start = |v, p| {
            let mut pad = Pad::new(Kind::XboxOne, v, p, t);
            pad.poll(t + HELLO_WAIT);
            pad.poll(t + HELLO_WAIT + METADATA_WAIT)
        };
        assert_eq!(start(0x045e, 0x02dd).len(), 2);
        assert_eq!(start(0x10f5, 0x7128).len(), 2);
        assert_eq!(start(0x045e, 0x02ea).len(), 3);
        assert_eq!(start(0x0e6f, 0x02ab).len(), 2);
        // PowerA's rumble pair is numbered in rumble's own sequence.
        let powera = start(0x24c6, 0x543a);
        assert_eq!(powera.len(), 4);
        assert_eq!((powera[2][0], powera[2][2], powera[3][2]), (GIP_RUMBLE, 1, 2));
        assert_eq!(start(0x0f0d, 0x0067)[0][0], GIP_ACK);
        let mut pad360 = Pad::new(Kind::Xbox360, 0x045e, 0x028e, t);
        assert_eq!(pad360.stage(), Stage::Ready);
        assert!(pad360.poll(t + Duration::from_secs(5)).is_empty());
    }

    #[test]
    fn gip_input_maps_to_xinput() {
        let mut pad = ready_pad();
        let t = Instant::now();
        let up = pad.on_packet(&gip_input(0x10 | 0x04, 0x01 | 0x20, 1023, 512, [-32768, 32767, 100, -100]), t);
        assert!(up.changed && up.send.is_empty());
        let s = pad.state();
        assert_eq!(s.buttons, buttons::A | buttons::START | buttons::DPAD_UP | buttons::RIGHT_SHOULDER);
        assert_eq!((s.left_trigger, s.right_trigger), (255, 128));
        assert_eq!((s.thumb_lx, s.thumb_ly, s.thumb_rx, s.thumb_ry), (-32768, 32767, 100, -100));
        // The same report again changes nothing.
        assert!(!pad.on_packet(&gip_input(0x14, 0x21, 1023, 512, [-32768, 32767, 100, -100]), t).changed);
    }

    #[test]
    fn gip_guide_button_is_acknowledged_and_survives_input() {
        let mut pad = ready_pad();
        let t = Instant::now();
        let up = pad.on_packet(&[GIP_GUIDE, 0x30, 0x2a, 0x02, 0x01, 0x5b], t);
        assert!(up.changed);
        assert_eq!(up.send, vec![vec![0x01, 0x20, 0x2a, 0x09, 0x00, 0x07, 0x20, 0x02, 0, 0, 0, 0, 0]]);
        pad.on_packet(&gip_input(0x10, 0, 0, 0, [0; 4]), t);
        assert_eq!(pad.state().buttons, buttons::GUIDE | buttons::A);
        pad.on_packet(&[GIP_GUIDE, 0x20, 0x2b, 0x02, 0x00, 0x5b], t);
        assert_eq!(pad.state().buttons, buttons::A);
    }

    #[test]
    fn status_and_short_packets_are_ignored() {
        let mut pad = ready_pad();
        let t = Instant::now();
        assert_eq!(pad.on_packet(&[GIP_STATUS, 0x20, 0x02, 0x04, 0x80, 0, 0, 0], t), Update::default());
        assert_eq!(pad.on_packet(&[GIP_INPUT, 0, 1], t), Update::default());
        assert_eq!(pad.stage(), Stage::Ready);
    }

    #[test]
    fn gip_rumble_scales_to_percent() {
        let mut pad = Pad::new(Kind::XboxOne, 0x045e, 0x02dd, Instant::now());
        assert_eq!(pad.rumble(255, 128), vec![0x09, 0x00, 1, 0x09, 0x00, 0x0f, 0x00, 0x00, 100, 50, 0xff, 0x00, 0xeb]);
        assert_eq!(pad.rumble(0, 0)[8..10], [0, 0]);
        assert!(pad.player(0).is_none());
    }

    #[test]
    fn xbox360_report_is_xinput() {
        let mut pad = Pad::new(Kind::Xbox360, 0x045e, 0x028e, Instant::now());
        let mut d = vec![0x00, 0x14, 0x11, 0x14, 200, 10];
        for s in [1i16, -1, 300, -300] {
            d.extend(s.to_le_bytes());
        }
        d.extend([0; 6]);
        let t = Instant::now();
        assert!(pad.on_packet(&d, t).changed);
        let s = pad.state();
        assert_eq!(s.buttons, buttons::DPAD_UP | buttons::START | buttons::GUIDE | buttons::A);
        assert_eq!((s.left_trigger, s.right_trigger, s.thumb_lx, s.thumb_ly, s.thumb_rx, s.thumb_ry), (200, 10, 1, -1, 300, -300));
        // LED and rumble status reports are not input.
        assert!(!pad.on_packet(&[0x01, 0x03, 0x06], t).changed);
        assert_eq!(pad.rumble(255, 1), vec![0x00, 0x08, 0x00, 255, 1, 0, 0, 0]);
        assert_eq!(pad.player(1), Some(vec![0x01, 0x03, 0x07]));
    }

    #[test]
    fn varints() {
        let mut at = 0;
        assert_eq!(varint(&[0x3a], &mut at), Some(0x3a));
        at = 0;
        assert_eq!(varint(&[0xba, 0x01], &mut at), Some(186));
        assert_eq!(at, 2);
        at = 0;
        assert_eq!(varint(&[0x80], &mut at), None);
    }

    #[test]
    fn interface_kinds() {
        assert_eq!(Kind::of_interface(0xff, 0x47, 0xd0), Some(Kind::XboxOne));
        assert_eq!(Kind::of_interface(0xff, 0x5d, 0x01), Some(Kind::Xbox360));
        assert_eq!(Kind::of_interface(0xff, 0x5d, 0x03), None); // the 360 headset port
        assert_eq!(Kind::of_interface(0x03, 0x00, 0x00), None);
    }
}
