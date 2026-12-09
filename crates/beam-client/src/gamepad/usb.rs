//! Drives wired Xbox controllers on macOS, which has no driver for most of them
//! (Steam carries its own for the same reason). Without this such a controller
//! stays dark: it waits for the computer to switch it on.

use super::xbox::{GIP_GUIDE, GIP_HELLO, GIP_INPUT, GIP_METADATA, GIP_RUMBLE, GIP_STATUS, Kind, Pad, Stage};
use super::{Event, PadControl, Source};
use crossbeam_channel::{Receiver, Sender, unbounded};
use nusb::transfer::{Buffer, ControlIn, ControlType, In, Interrupt, Out, Recipient, TransferError};
use nusb::{DeviceInfo, Endpoint, ErrorKind, MaybeFuture};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How often to look for newly plugged-in controllers.
const SCAN_EVERY: Duration = Duration::from_secs(1);
/// How often to try again for a controller another app holds.
const RETRY_BUSY: Duration = Duration::from_secs(3);

pub fn start(events: Sender<Event>) {
    let _ = std::thread::Builder::new().name("beam-usb-pads".into()).spawn(move || scan(events));
}

enum Cmd {
    Rumble(u8, u8),
    Player(u8),
}

struct Control(Sender<Cmd>);

impl PadControl for Control {
    fn rumble(&self, large: u8, small: u8) {
        let _ = self.0.send(Cmd::Rumble(large, small));
    }
    fn set_player(&self, slot: u8) {
        let _ = self.0.send(Cmd::Player(slot));
    }
}

/// A controller, claimed and ready to read.
struct Opened {
    name: String,
    kind: Kind,
    interface: nusb::Interface,
    ep_in: u8,
    ep_out: u8,
}

enum OpenError {
    /// Not an Xbox controller after all.
    NotAPad,
    /// Another app (Steam, a driver) holds it.
    Busy(String),
    Failed(String, nusb::Error),
}

fn scan(events: Sender<Event>) {
    // Controllers being read right now, by IOKit registry id.
    let live: Arc<Mutex<HashSet<u64>>> = Arc::default();
    let mut not_pads: HashSet<u64> = HashSet::new();
    let mut busy: HashMap<u64, (String, Instant)> = HashMap::new();
    let mut failed: HashMap<u64, Instant> = HashMap::new();
    let mut reported: Vec<String> = Vec::new();
    loop {
        let devices: Vec<DeviceInfo> = match nusb::list_devices().wait() {
            Ok(d) => d.collect(),
            Err(e) => {
                log::warn!("couldn't list USB devices: {e}");
                std::thread::sleep(SCAN_EVERY * 5);
                continue;
            }
        };
        let present: HashSet<u64> = devices.iter().map(|d| d.registry_entry_id()).collect();
        not_pads.retain(|id| present.contains(id));
        busy.retain(|id, _| present.contains(id));
        failed.retain(|id, _| present.contains(id));
        let now = Instant::now();
        for info in &devices {
            let id = info.registry_entry_id();
            if not_pads.contains(&id) || live.lock().unwrap().contains(&id) {
                continue;
            }
            let Some(sure) = might_be_pad(info) else { continue };
            if busy.get(&id).is_some_and(|(_, at)| now < *at) || failed.get(&id).is_some_and(|at| now < *at) {
                continue;
            }
            match open(info, sure) {
                Ok(pad) => {
                    busy.remove(&id);
                    failed.remove(&id);
                    live.lock().unwrap().insert(id);
                    let (events, live) = (events.clone(), live.clone());
                    let (vendor, product) = (info.vendor_id(), info.product_id());
                    let _ = std::thread::Builder::new().name("beam-usb-pad".into()).spawn(move || {
                        run(pad, vendor, product, id, &events);
                        live.lock().unwrap().remove(&id);
                    });
                }
                Err(OpenError::NotAPad) => {
                    not_pads.insert(id);
                }
                Err(OpenError::Busy(name)) => {
                    if !busy.contains_key(&id) {
                        log::warn!("{name} is in use by another app (such as Steam), so Beam can't read it");
                    }
                    busy.insert(id, (name, now + RETRY_BUSY));
                }
                Err(OpenError::Failed(name, e)) => {
                    log::warn!("couldn't open {name}: {e}");
                    failed.insert(id, now + RETRY_BUSY * 10);
                }
            }
        }
        let mut names: Vec<String> = busy.values().map(|(n, _)| n.clone()).collect();
        names.sort();
        if names != reported {
            reported = names.clone();
            if events.send(Event::Busy(names)).is_err() {
                return;
            }
        }
        std::thread::sleep(SCAN_EVERY);
    }
}

/// From what IOKit already knows, without opening the device: `Some(true)` for
/// a controller, `Some(false)` for a device to look inside, `None` otherwise.
fn might_be_pad(info: &DeviceInfo) -> Option<bool> {
    if Kind::of_interface(info.class(), info.subclass(), info.protocol()).is_some()
        || info.interfaces().any(|i| Kind::of_interface(i.class(), i.subclass(), i.protocol()).is_some())
    {
        return Some(true);
    }
    // Xbox 360 pads are "vendor specific" throughout, and macOS leaves such devices
    // unconfigured, so their interfaces only show in the descriptors.
    let unconfigured_vendor = (info.class(), info.subclass(), info.protocol()) == (0xff, 0xff, 0xff) && info.interfaces().next().is_none();
    unconfigured_vendor.then_some(false)
}

fn name_of(info: &DeviceInfo, kind: Kind) -> String {
    match info.product_string().map(str::trim) {
        Some(p) if !p.is_empty() && !matches!(p.to_ascii_lowercase().as_str(), "controller" | "gamepad" | "game controller") => {
            p.to_string()
        }
        _ => kind.generic_name().to_string(),
    }
}

/// `sure`: the device says it's a controller, rather than maybe being one.
fn open(info: &DeviceInfo, sure: bool) -> Result<Opened, OpenError> {
    let device = match info.open().wait() {
        Ok(d) => d,
        Err(e) if sure => return Err(failed(info, Kind::XboxOne, e)),
        Err(_) => return Err(OpenError::NotAPad),
    };
    // The input interface: the first one that speaks a known protocol and has an
    // interrupt endpoint each way (others carry headset audio).
    let found = device.configurations().find_map(|config| {
        config.interfaces().find_map(|i| {
            let alt = i.first_alt_setting();
            let kind = Kind::of_interface(alt.class(), alt.subclass(), alt.protocol())?;
            let interrupt = |dir: nusb::transfer::Direction| {
                alt.endpoints()
                    .find(|e| e.transfer_type() == nusb::descriptors::TransferType::Interrupt && e.direction() == dir)
                    .map(|e| e.address())
            };
            let ep_in = interrupt(nusb::transfer::Direction::In)?;
            let ep_out = interrupt(nusb::transfer::Direction::Out)?;
            Some((config.configuration_value(), i.interface_number(), kind, ep_in, ep_out))
        })
    });
    let Some((config, number, kind, ep_in, ep_out)) = found else {
        return Err(OpenError::NotAPad);
    };
    let name = name_of(info, kind);
    if device.active_configuration().is_err() {
        device.set_configuration(config).wait().map_err(|e| failed(info, kind, e))?;
    }
    // macOS publishes the interfaces of a freshly configured device a moment later.
    let mut tries = 0;
    let interface = loop {
        match device.claim_interface(number).wait() {
            Ok(i) => break i,
            Err(e) if e.kind() == ErrorKind::NotFound && tries < 20 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(failed(info, kind, e)),
        }
    };
    if kind == Kind::Xbox360 {
        // Some third-party 360 pads only start sending after this request (as in xpad).
        let _ = device
            .control_in(
                ControlIn {
                    control_type: ControlType::Vendor,
                    recipient: Recipient::Interface,
                    request: 0x01,
                    value: 0x100,
                    index: 0,
                    length: 20,
                },
                Duration::from_millis(100),
            )
            .wait();
    }
    Ok(Opened { name, kind, interface, ep_in, ep_out })
}

fn failed(info: &DeviceInfo, kind: Kind, e: nusb::Error) -> OpenError {
    let name = name_of(info, kind);
    // An exclusive open that fails means another app has the device.
    if e.kind() == ErrorKind::Busy || e.to_string().contains("exclusive") {
        OpenError::Busy(name)
    } else {
        OpenError::Failed(name, e)
    }
}

fn run(pad: Opened, vendor: u16, product: u16, id: u64, events: &Sender<Event>) {
    let Opened { name, kind, interface, ep_in, ep_out } = pad;
    let endpoints = interface
        .endpoint::<Interrupt, In>(ep_in)
        .and_then(|i| Ok((i, interface.endpoint::<Interrupt, Out>(ep_out)?)));
    let (mut reader, mut writer) = match endpoints {
        Ok(e) => e,
        Err(e) => {
            log::warn!("couldn't open {name}'s endpoints: {e}");
            return;
        }
    };
    let size = reader.max_packet_size().max(8);
    for _ in 0..4 {
        reader.submit(Buffer::new(size));
    }
    let mut proto = Pad::new(kind, vendor, product, Instant::now());
    let (tx, cmds) = unbounded();
    log::info!("controller connected: {name} (USB {vendor:04x}:{product:04x}, {kind:?} protocol, driven by Beam)");
    let source = Source::Usb(id);
    if events.send(Event::Connected { source, name: name.clone(), control: Box::new(Control(tx)) }).is_err() {
        return;
    }
    let mut trace = Trace::new(&name, kind);
    let reason = read(&mut reader, &mut writer, &mut proto, &cmds, source, events, &mut trace);
    log::info!("controller disconnected: {name} ({reason})");
    let _ = events.send(Event::Disconnected(source));
}

/// Reads until the controller goes away; returns why it stopped.
fn read(
    reader: &mut Endpoint<Interrupt, In>,
    writer: &mut Endpoint<Interrupt, Out>,
    pad: &mut Pad,
    cmds: &Receiver<Cmd>,
    source: Source,
    events: &Sender<Event>,
    trace: &mut Trace,
) -> String {
    let size = reader.max_packet_size().max(8);
    let mut errors = 0;
    loop {
        // Short waits so startup steps and rumble go out promptly too.
        if let Some(done) = reader.wait_next_complete(Duration::from_millis(10)) {
            match done.status {
                Ok(()) => {
                    errors = 0;
                    let len = done.actual_len.min(done.buffer.len());
                    let data = &done.buffer[..len];
                    trace.received(data);
                    let update = pad.on_packet(data, Instant::now());
                    for p in update.send {
                        send(writer, p, trace);
                    }
                    if update.changed && events.send(Event::State(source, pad.state())).is_err() {
                        return "Beam is closing".into();
                    }
                }
                Err(TransferError::Disconnected) => return "unplugged".into(),
                Err(e) => {
                    errors += 1;
                    if errors >= 8 {
                        return format!("read failed: {e}");
                    }
                }
            }
            let mut buf = done.buffer;
            buf.clear();
            buf.set_requested_len(size);
            reader.submit(buf);
        }
        let now = Instant::now();
        for p in pad.poll(now) {
            send(writer, p, trace);
        }
        while let Ok(cmd) = cmds.try_recv() {
            let packet = match cmd {
                Cmd::Rumble(large, small) => Some(pad.rumble(large, small)),
                Cmd::Player(slot) => pad.player(slot),
            };
            if let Some(p) = packet {
                send(writer, p, trace);
            }
        }
        while writer.pending() > 0 {
            let Some(done) = writer.wait_next_complete(Duration::ZERO) else { break };
            if let Err(e) = done.status {
                trace.send_failed(e);
            }
        }
        trace.tick(now, pad.stage());
    }
}

fn send(writer: &mut Endpoint<Interrupt, Out>, packet: Vec<u8>, trace: &mut Trace) {
    // A controller that stopped taking packets mustn't grow the queue forever.
    if writer.pending() < 32 {
        trace.sent(&packet);
        writer.submit(Buffer::from(packet));
    }
}

/// Logs how a controller starts up (what it says and what Beam answers), so a
/// controller that stays dark can be diagnosed from the log. Kept short: the
/// first messages of each kind, not the stream of input.
struct Trace {
    name: String,
    input_type: u8,
    since: Instant,
    received: u32,
    inputs: u32,
    /// The last input report, to log only changes.
    last_input: Vec<u8>,
    inputs_logged: u32,
    logged_in: u32,
    logged_out: u32,
    failed_out: u32,
    said_silent: bool,
    last_stage: Option<Stage>,
}

impl Trace {
    const MAX_LINES: u32 = 40;

    fn new(name: &str, kind: Kind) -> Self {
        Trace {
            name: name.to_string(),
            input_type: if kind == Kind::XboxOne { GIP_INPUT } else { 0x00 },
            since: Instant::now(),
            received: 0,
            inputs: 0,
            last_input: Vec::new(),
            inputs_logged: 0,
            logged_in: 0,
            logged_out: 0,
            failed_out: 0,
            said_silent: false,
            last_stage: None,
        }
    }

    fn received(&mut self, data: &[u8]) {
        self.received += 1;
        let first = data.first().copied();
        if first == Some(self.input_type) {
            // Log the first changes (buttons pressed), so the log shows whether input
            // arrives. GIP numbers each report, so its number doesn't count as a change.
            self.inputs += 1;
            let mut report = data.to_vec();
            if self.input_type == GIP_INPUT && report.len() > 2 {
                report[2] = 0;
            }
            if report == self.last_input || self.inputs_logged >= 15 {
                self.last_input = report;
                return;
            }
            self.last_input = report;
            self.inputs_logged += 1;
            let what = if self.inputs == 1 { "first input" } else { "input changed" };
            log::info!("{} +{} ms → Beam: {} ({what})", self.name, self.since.elapsed().as_millis(), hex(data));
            return;
        }
        if self.logged_in < Self::MAX_LINES {
            self.logged_in += 1;
            let what = match first {
                Some(GIP_HELLO) if self.input_type == GIP_INPUT => " (hello)",
                Some(GIP_METADATA) if self.input_type == GIP_INPUT => " (description)",
                Some(GIP_STATUS) if self.input_type == GIP_INPUT => " (status)",
                Some(GIP_GUIDE) if self.input_type == GIP_INPUT => " (Xbox button)",
                _ => "",
            };
            log::info!("{} +{} ms → Beam: {}{what}", self.name, self.since.elapsed().as_millis(), hex(data));
        }
    }

    fn sent(&mut self, packet: &[u8]) {
        // Rumble repeats while a game plays; its first message is enough.
        if packet.first() == Some(&GIP_RUMBLE) && self.input_type == GIP_INPUT && self.logged_out > 0 {
            return;
        }
        if self.logged_out < Self::MAX_LINES {
            self.logged_out += 1;
            log::info!("{} +{} ms ← Beam: {}", self.name, self.since.elapsed().as_millis(), hex(packet));
        }
    }

    fn send_failed(&mut self, e: TransferError) {
        self.failed_out += 1;
        if self.failed_out <= 3 {
            log::warn!("{}: a message to it failed: {e}", self.name);
        }
    }

    fn tick(&mut self, now: Instant, stage: Stage) {
        let simple = |s: Stage| match s {
            Stage::Hello { .. } => "waiting for its hello",
            Stage::Metadata { .. } => "asked for its description",
            Stage::Light { .. } => "switched on, told security passed",
            Stage::Relight { .. } => "lit the Xbox button",
            Stage::Ready => "ready",
        };
        if self.last_stage.map(simple) != Some(simple(stage)) {
            self.last_stage = Some(stage);
            log::info!("{} +{} ms: {}", self.name, self.since.elapsed().as_millis(), simple(stage));
        }
        if !self.said_silent && self.received == 0 && now - self.since > Duration::from_secs(3) {
            self.said_silent = true;
            log::info!("{} hasn't sent anything yet; if its light is off, hold its Xbox button", self.name);
        }
    }
}

fn hex(data: &[u8]) -> String {
    let mut s: Vec<String> = data.iter().take(24).map(|b| format!("{b:02x}")).collect();
    if data.len() > 24 {
        s.push(format!("… ({} bytes)", data.len()));
    }
    s.join(" ")
}
