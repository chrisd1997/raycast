//! Reads local controllers and forwards them as XInput state.
//!
//! gilrs covers Xbox, PlayStation, Switch Pro and most others on Windows and
//! macOS. macOS has no driver for most wired Xbox controllers, so on a Mac
//! `usb` drives those itself, as Steam does.

#[cfg(target_os = "macos")]
mod usb;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod xbox;

use beam_proto::udp::ClientPacket;
use beam_proto::{GamepadState, MAX_GAMEPADS, buttons};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, unbounded};
use gilrs::ff::{BaseEffect, BaseEffectType, Effect, EffectBuilder, Replay, Ticks};
use gilrs::{Axis, Button, EventType, GamepadId, Gilrs};
use std::net::UdpSocket;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Re-send unchanged state this often so a lost packet never sticks.
const HEARTBEAT: Duration = Duration::from_millis(100);
/// How long the hub waits for input before sending heartbeats.
const TICK: Duration = Duration::from_millis(25);

/// Where controller state goes while a session is active.
pub struct GamepadSink {
    pub socket: UdpSocket,
    pub session_id: u64,
}

/// Where a controller is read from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Source {
    Gilrs(GamepadId),
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Usb(u64),
}

/// Talks back to a controller.
trait PadControl: Send {
    /// XInput rumble: heavy (left) and light (right) motor, 0..=255; 0, 0 stops.
    fn rumble(&self, large: u8, small: u8);
    /// Shows which player the controller is, where it has lights for that.
    fn set_player(&self, _slot: u8) {}
}

enum Event {
    Connected { source: Source, name: String, control: Box<dyn PadControl> },
    Disconnected(Source),
    State(Source, GamepadState),
    /// Controllers that are plugged in but held by another app.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Busy(Vec<String>),
    Rumble { pad: u8, large: u8, small: u8 },
}

#[derive(Default)]
struct Shared {
    names: Vec<String>,
    busy: Vec<String>,
    sink: Option<GamepadSink>,
}

/// Runs for the lifetime of the app so the home screen can show connected controllers.
#[derive(Clone)]
pub struct GamepadService {
    shared: Arc<Mutex<Shared>>,
    events: Sender<Event>,
}

impl GamepadService {
    pub fn start() -> Self {
        let shared = Arc::new(Mutex::new(Shared::default()));
        let (events, rx) = unbounded();
        let s = shared.clone();
        let _ = std::thread::Builder::new().name("beam-gamepads".into()).spawn(move || hub(s, rx));
        let tx = events.clone();
        let _ = std::thread::Builder::new().name("beam-gilrs".into()).spawn(move || read_gilrs(tx));
        #[cfg(target_os = "macos")]
        usb::start(events.clone());
        GamepadService { shared, events }
    }

    /// Names of connected controllers, in slot order.
    pub fn connected(&self) -> Vec<String> {
        self.shared.lock().unwrap().names.clone()
    }

    /// Controllers that are plugged in but held by another app (such as Steam).
    pub fn busy(&self) -> Vec<String> {
        self.shared.lock().unwrap().busy.clone()
    }

    pub fn set_sink(&self, sink: Option<GamepadSink>) {
        self.shared.lock().unwrap().sink = sink;
    }

    pub fn rumble(&self, pad: u8, large: u8, small: u8) {
        let _ = self.events.send(Event::Rumble { pad, large, small });
    }
}

struct Slot {
    source: Source,
    name: String,
    control: Box<dyn PadControl>,
    state: GamepadState,
    sent: Option<(GamepadState, Instant)>,
}

/// Gives controllers their player slots and sends their state to the host.
fn hub(shared: Arc<Mutex<Shared>>, events: Receiver<Event>) {
    let mut slots: Vec<Option<Slot>> = (0..MAX_GAMEPADS).map(|_| None).collect();
    let mut released: Vec<u8> = Vec::new();
    // Per-slot sequence numbers outlive the controller in the slot, so the host never
    // mistakes a new controller's packets for stale ones.
    let mut seqs = [0u32; MAX_GAMEPADS as usize];
    let mut streaming = false;
    let find = |slots: &[Option<Slot>], source: Source| slots.iter().position(|s| s.as_ref().is_some_and(|s| s.source == source));

    loop {
        let mut changed_list = false;
        match events.recv_timeout(TICK) {
            Ok(Event::Connected { source, name, control }) => {
                if find(&slots, source).is_some() {
                    // Already known.
                } else if let Some(free) = slots.iter().position(Option::is_none) {
                    control.set_player(free as u8);
                    slots[free] = Some(Slot { source, name, control, state: GamepadState::default(), sent: None });
                    changed_list = true;
                } else {
                    log::info!("{name} isn't forwarded: {MAX_GAMEPADS} controllers are already connected");
                }
            }
            Ok(Event::Disconnected(source)) => {
                if let Some(i) = find(&slots, source) {
                    slots[i] = None;
                    released.push(i as u8);
                    changed_list = true;
                }
            }
            Ok(Event::State(source, state)) => {
                if let Some(slot) = find(&slots, source).and_then(|i| slots[i].as_mut()) {
                    slot.state = state;
                }
            }
            Ok(Event::Busy(names)) => shared.lock().unwrap().busy = names,
            Ok(Event::Rumble { pad, large, small }) => {
                if let Some(Some(slot)) = slots.get(pad as usize) {
                    slot.control.rumble(large, small);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }

        let mut guard = shared.lock().unwrap();
        if changed_list {
            guard.names = slots.iter().flatten().map(|s| s.name.clone()).collect();
        }
        let Some(sink) = guard.sink.as_ref() else {
            if streaming {
                // The session ended: stop any rumble it started.
                for s in slots.iter().flatten() {
                    s.control.rumble(0, 0);
                }
                streaming = false;
            }
            released.clear();
            for s in slots.iter_mut().flatten() {
                s.sent = None;
            }
            continue;
        };
        streaming = true;
        for pad in released.drain(..) {
            seqs[pad as usize] = seqs[pad as usize].wrapping_add(1);
            let p = ClientPacket::Gamepad {
                session_id: sink.session_id,
                seq: seqs[pad as usize],
                pad,
                connected: false,
                state: GamepadState::default(),
            };
            let _ = sink.socket.send(&p.encode());
        }
        let now = Instant::now();
        for (i, slot) in slots.iter_mut().enumerate() {
            let Some(slot) = slot else { continue };
            let due = match slot.sent {
                Some((prev, at)) => prev != slot.state || now - at >= HEARTBEAT,
                None => true,
            };
            if !due {
                continue;
            }
            seqs[i] = seqs[i].wrapping_add(1);
            let p = ClientPacket::Gamepad { session_id: sink.session_id, seq: seqs[i], pad: i as u8, connected: true, state: slot.state };
            let _ = sink.socket.send(&p.encode());
            slot.sent = Some((slot.state, now));
        }
    }
}

struct GilrsControl {
    id: GamepadId,
    tx: Sender<(GamepadId, u8, u8)>,
}

impl PadControl for GilrsControl {
    fn rumble(&self, large: u8, small: u8) {
        let _ = self.tx.send((self.id, large, small));
    }
}

struct GilrsPad {
    id: GamepadId,
    last: Option<GamepadState>,
    effect: Option<Effect>,
}

fn read_gilrs(events: Sender<Event>) {
    let mut gilrs = match Gilrs::new() {
        Ok(g) => g,
        Err(gilrs::Error::NotImplemented(g)) => g,
        Err(e) => {
            log::warn!("controller support unavailable: {e}");
            return;
        }
    };
    let (rumble_tx, rumble_rx) = unbounded();
    let mut pads: Vec<GilrsPad> = Vec::new();
    let connect = |gilrs: &Gilrs, pads: &mut Vec<GilrsPad>, id: GamepadId| {
        if pads.iter().any(|p| p.id == id) {
            return true;
        }
        let name = gilrs.gamepad(id).name().to_string();
        log::info!("controller connected: {name}");
        pads.push(GilrsPad { id, last: None, effect: None });
        let control = Box::new(GilrsControl { id, tx: rumble_tx.clone() });
        events.send(Event::Connected { source: Source::Gilrs(id), name, control }).is_ok()
    };
    let ids: Vec<GamepadId> = gilrs.gamepads().map(|(id, _)| id).collect();
    for id in ids {
        connect(&gilrs, &mut pads, id);
    }

    loop {
        if let Some(first) = gilrs.next_event_blocking(Some(Duration::from_millis(8))) {
            let mut ev = Some(first);
            while let Some(e) = ev {
                match e.event {
                    EventType::Connected => {
                        if !connect(&gilrs, &mut pads, e.id) {
                            return;
                        }
                    }
                    EventType::Disconnected => {
                        log::info!("controller disconnected: {}", gilrs.gamepad(e.id).name());
                        pads.retain(|p| p.id != e.id);
                        let _ = events.send(Event::Disconnected(Source::Gilrs(e.id)));
                    }
                    _ => {}
                }
                ev = gilrs.next_event();
            }
        }
        while let Ok((id, large, small)) = rumble_rx.try_recv() {
            if let Some(p) = pads.iter_mut().find(|p| p.id == id) {
                p.effect = make_rumble(&mut gilrs, id, large, small);
            }
        }
        for p in &mut pads {
            let state = read_state(&gilrs, p.id);
            if p.last != Some(state) {
                p.last = Some(state);
                if events.send(Event::State(Source::Gilrs(p.id), state)).is_err() {
                    return;
                }
            }
        }
    }
}

fn read_state(gilrs: &Gilrs, id: GamepadId) -> GamepadState {
    let g = gilrs.gamepad(id);
    const MAP: [(Button, u16); 15] = [
        (Button::South, buttons::A),
        (Button::East, buttons::B),
        (Button::West, buttons::X),
        (Button::North, buttons::Y),
        (Button::LeftTrigger, buttons::LEFT_SHOULDER),
        (Button::RightTrigger, buttons::RIGHT_SHOULDER),
        (Button::Select, buttons::BACK),
        (Button::Start, buttons::START),
        (Button::Mode, buttons::GUIDE),
        (Button::LeftThumb, buttons::LEFT_THUMB),
        (Button::RightThumb, buttons::RIGHT_THUMB),
        (Button::DPadUp, buttons::DPAD_UP),
        (Button::DPadDown, buttons::DPAD_DOWN),
        (Button::DPadLeft, buttons::DPAD_LEFT),
        (Button::DPadRight, buttons::DPAD_RIGHT),
    ];
    let mut b = 0u16;
    for (button, bit) in MAP {
        if g.is_pressed(button) {
            b |= bit;
        }
    }
    let trigger = |button: Button| -> u8 {
        let v = g.button_data(button).map_or(0.0, |d| d.value());
        let v = if g.is_pressed(button) { v.max(1.0) } else { v };
        (v.clamp(0.0, 1.0) * 255.0).round() as u8
    };
    let stick = |axis: Axis| -> i16 { (g.value(axis).clamp(-1.0, 1.0) * 32767.0).round() as i16 };
    GamepadState {
        buttons: b,
        left_trigger: trigger(Button::LeftTrigger2),
        right_trigger: trigger(Button::RightTrigger2),
        thumb_lx: stick(Axis::LeftStickX),
        thumb_ly: stick(Axis::LeftStickY),
        thumb_rx: stick(Axis::RightStickX),
        thumb_ry: stick(Axis::RightStickY),
    }
}

fn make_rumble(gilrs: &mut Gilrs, id: GamepadId, large: u8, small: u8) -> Option<Effect> {
    if large == 0 && small == 0 || !gilrs.gamepad(id).is_ff_supported() {
        return None;
    }
    // XInput rumble stays on until the game changes it; refresh well before this runs out.
    let scheduling = Replay { play_for: Ticks::from_ms(10_000), ..Default::default() };
    let effect = EffectBuilder::new()
        .add_effect(BaseEffect {
            kind: BaseEffectType::Strong { magnitude: large as u16 * 257 },
            scheduling,
            ..Default::default()
        })
        .add_effect(BaseEffect {
            kind: BaseEffectType::Weak { magnitude: small as u16 * 257 },
            scheduling,
            ..Default::default()
        })
        .gamepads(&[id])
        .finish(gilrs)
        .ok()?;
    effect.play().ok()?;
    Some(effect)
}
