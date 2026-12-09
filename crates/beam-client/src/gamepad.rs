//! Reads local controllers with gilrs (Xbox, PlayStation, Switch Pro and most
//! others, on both Windows and macOS) and forwards them as XInput state.

use beam_proto::udp::ClientPacket;
use beam_proto::{GamepadState, MAX_GAMEPADS, buttons};
use crossbeam_channel::{Receiver, Sender, unbounded};
use gilrs::ff::{BaseEffect, BaseEffectType, Effect, EffectBuilder, Replay, Ticks};
use gilrs::{Axis, Button, EventType, GamepadId, Gilrs};
use std::net::UdpSocket;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Re-send unchanged state this often so a lost packet never sticks.
const HEARTBEAT: Duration = Duration::from_millis(100);

/// Where controller state goes while a session is active.
pub struct GamepadSink {
    pub socket: UdpSocket,
    pub session_id: u64,
}

enum Cmd {
    Rumble { pad: u8, large: u8, small: u8 },
}

#[derive(Default)]
struct Shared {
    names: Vec<String>,
    sink: Option<GamepadSink>,
}

/// Runs for the lifetime of the app so the home screen can show connected controllers.
#[derive(Clone)]
pub struct GamepadService {
    shared: Arc<Mutex<Shared>>,
    cmd: Sender<Cmd>,
}

impl GamepadService {
    pub fn start() -> Self {
        let shared = Arc::new(Mutex::new(Shared::default()));
        let (cmd, rx) = unbounded();
        let s = shared.clone();
        let _ = std::thread::Builder::new().name("beam-gamepads".into()).spawn(move || run(s, rx));
        GamepadService { shared, cmd }
    }

    /// Names of connected controllers, in slot order.
    pub fn connected(&self) -> Vec<String> {
        self.shared.lock().unwrap().names.clone()
    }

    pub fn set_sink(&self, sink: Option<GamepadSink>) {
        self.shared.lock().unwrap().sink = sink;
    }

    pub fn rumble(&self, pad: u8, large: u8, small: u8) {
        let _ = self.cmd.send(Cmd::Rumble { pad, large, small });
    }
}

struct Slot {
    id: GamepadId,
    last: Option<(GamepadState, Instant)>,
    effect: Option<Effect>,
}

fn run(shared: Arc<Mutex<Shared>>, cmds: Receiver<Cmd>) {
    let mut gilrs = match Gilrs::new() {
        Ok(g) => g,
        Err(gilrs::Error::NotImplemented(g)) => g,
        Err(e) => {
            log::warn!("controller support unavailable: {e}");
            return;
        }
    };
    let mut slots: Vec<Option<Slot>> = (0..MAX_GAMEPADS).map(|_| None).collect();
    let mut released: Vec<u8> = Vec::new();
    // Per-slot sequence numbers outlive the controller in the slot, so the host never
    // mistakes a new controller's packets for stale ones.
    let mut seqs = [0u32; MAX_GAMEPADS as usize];

    let ids: Vec<GamepadId> = gilrs.gamepads().map(|(id, _)| id).collect();
    for id in ids {
        assign(&mut slots, id);
    }
    publish_names(&gilrs, &slots, &shared);

    loop {
        let mut changed_list = false;
        if let Some(first) = gilrs.next_event_blocking(Some(Duration::from_millis(8))) {
            let mut ev = Some(first);
            while let Some(e) = ev {
                match e.event {
                    EventType::Connected => {
                        log::info!("controller connected: {}", gilrs.gamepad(e.id).name());
                        assign(&mut slots, e.id);
                        changed_list = true;
                    }
                    EventType::Disconnected => {
                        log::info!("controller disconnected: {}", gilrs.gamepad(e.id).name());
                        if let Some(i) = slots.iter().position(|s| s.as_ref().is_some_and(|s| s.id == e.id)) {
                            slots[i] = None;
                            released.push(i as u8);
                        }
                        changed_list = true;
                    }
                    _ => {}
                }
                ev = gilrs.next_event();
            }
        }
        if changed_list {
            publish_names(&gilrs, &slots, &shared);
        }

        while let Ok(cmd) = cmds.try_recv() {
            match cmd {
                Cmd::Rumble { pad, large, small } => {
                    if let Some(Some(slot)) = slots.get_mut(pad as usize) {
                        slot.effect = make_rumble(&mut gilrs, slot.id, large, small);
                    }
                }
            }
        }

        let guard = shared.lock().unwrap();
        let Some(sink) = guard.sink.as_ref() else {
            released.clear();
            for s in slots.iter_mut().flatten() {
                s.last = None;
                s.effect = None;
            }
            continue;
        };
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
            let state = read_state(&gilrs, slot.id);
            let due = match slot.last {
                Some((prev, at)) => prev != state || now - at >= HEARTBEAT,
                None => true,
            };
            if !due {
                continue;
            }
            seqs[i] = seqs[i].wrapping_add(1);
            let p = ClientPacket::Gamepad { session_id: sink.session_id, seq: seqs[i], pad: i as u8, connected: true, state };
            let _ = sink.socket.send(&p.encode());
            slot.last = Some((state, now));
        }
    }
}

fn assign(slots: &mut [Option<Slot>], id: GamepadId) {
    if slots.iter().flatten().any(|s| s.id == id) {
        return;
    }
    if let Some(free) = slots.iter_mut().find(|s| s.is_none()) {
        *free = Some(Slot { id, last: None, effect: None });
    }
}

fn publish_names(gilrs: &Gilrs, slots: &[Option<Slot>], shared: &Mutex<Shared>) {
    let names = slots.iter().flatten().map(|s| gilrs.gamepad(s.id).name().to_string()).collect();
    shared.lock().unwrap().names = names;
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
