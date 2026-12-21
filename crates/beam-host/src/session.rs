//! One streaming session: handshake, video pipeline, audio, and input.

use crate::audio::AudioCapture;
use crate::capture::{self, Capturer};
use crate::convert::{I420, fit_size};
use crate::encoder::VideoEncoder;
use crate::input::{Gamepads, KeyboardMouse};
use crate::Shared;
use anyhow::Result;
use beam_proto::fec;
use beam_proto::udp::{self, ClientPacket};
use beam_proto::*;
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, unbounded};
use std::io::ErrorKind;
use std::net::{IpAddr, Shutdown, SocketAddr, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Live information about the connected client, for the host UI.
#[derive(Debug, Clone)]
pub struct SessionStatus {
    pub client_name: String,
    pub client_addr: SocketAddr,
    pub width: u32,
    pub height: u32,
    pub fps: f32,
    pub bitrate_kbps: f32,
    /// Capture + convert + encode time per frame.
    pub encode_ms: f32,
    pub controllers: u8,
    pub audio: bool,
    pub started: Instant,
}

pub(crate) struct SessionCtl {
    pub id: u64,
    pub client_ip: IpAddr,
    client_udp: Mutex<Option<SocketAddr>>,
    stop: AtomicBool,
    keyframe: AtomicBool,
    kbm: Mutex<KeyboardMouse>,
    gamepads: Gamepads,
    pad_seq: Mutex<[Option<u32>; MAX_GAMEPADS as usize]>,
    pads_connected: AtomicU8,
    /// Repair data percentage; raised when the client still loses frames.
    fec_percent: std::sync::atomic::AtomicUsize,
    control_tx: Sender<HostMsg>,
    /// Input received since the last log summary: mouse moves, keys and
    /// clicks, controller updates.
    got_mouse: AtomicU32,
    got_keys: AtomicU32,
    got_pads: AtomicU32,
}

impl SessionCtl {
    pub fn end(&self, message: &str) {
        if !self.stop.swap(true, Ordering::SeqCst) {
            log::info!("ending session: {message}");
            let _ = self.control_tx.send(HostMsg::Goodbye { message: message.to_string() });
        }
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    pub fn on_udp(&self, socket: &UdpSocket, from: SocketAddr, packet: ClientPacket) {
        match packet {
            ClientPacket::Hello { .. } => {
                let mut addr = self.client_udp.lock().unwrap();
                if *addr != Some(from) {
                    log::info!("client media address is {from}");
                    *addr = Some(from);
                    self.keyframe.store(true, Ordering::SeqCst);
                }
                let _ = socket.send_to(&udp::encode_hello_ack(self.id), from);
            }
            ClientPacket::MouseMove { dx, dy, .. } => {
                self.got_mouse.fetch_add(1, Ordering::Relaxed);
                self.kbm.lock().unwrap().mouse_move(dx as i32, dy as i32);
            }
            ClientPacket::Gamepad { seq, pad, connected, state, .. } => {
                if pad >= MAX_GAMEPADS {
                    return;
                }
                {
                    let mut seqs = self.pad_seq.lock().unwrap();
                    let slot = &mut seqs[pad as usize];
                    if let Some(last) = *slot {
                        // Drop duplicates and packets that arrived out of order.
                        if (seq.wrapping_sub(last) as i32) <= 0 {
                            return;
                        }
                    }
                    *slot = Some(seq);
                }
                self.got_pads.fetch_add(1, Ordering::Relaxed);
                let bit = 1u8 << pad;
                if connected {
                    self.pads_connected.fetch_or(bit, Ordering::Relaxed);
                } else {
                    self.pads_connected.fetch_and(!bit, Ordering::Relaxed);
                }
                self.gamepads.update(pad, connected, state);
            }
        }
    }
}

fn reject(stream: &mut TcpStream, reason: RejectReason, message: impl Into<String>) {
    let message = message.into();
    log::info!("rejecting {:?}: {message}", stream.peer_addr().ok());
    let _ = write_msg(stream, &HostMsg::Rejected { reason, message });
}

/// Runs on its own thread for each incoming TCP connection.
pub(crate) fn handle_connection(shared: Arc<Shared>, mut stream: TcpStream, addr: SocketAddr) {
    beam_proto::qos::mark(&stream, beam_proto::qos::Traffic::Signaling, "control connection");
    let _ = stream.set_nodelay(true);
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let hello = match read_msg::<_, ClientMsg>(&mut stream) {
        Ok(ClientMsg::Hello(h)) => h,
        _ => return,
    };
    log::info!("connection from {} ({addr})", hello.client_name);

    if hello.version != PROTOCOL_VERSION {
        return reject(&mut stream, RejectReason::VersionMismatch, "This computer runs a different version of Beam.");
    }

    // PIN check with brute-force protection.
    {
        let mut failed = shared.failed_pins.lock().unwrap();
        if let Some((count, since)) = failed.get(&addr.ip())
            && *count >= 5 && since.elapsed() < Duration::from_secs(60) {
                return reject(&mut stream, RejectReason::TooManyAttempts, "Too many wrong PINs. Try again in a minute.");
            }
        let pin = shared.config.lock().unwrap().pin.clone();
        if hello.pin.trim() != pin {
            let entry = failed.entry(addr.ip()).or_insert((0, Instant::now()));
            if entry.1.elapsed() > Duration::from_secs(60) {
                *entry = (0, Instant::now());
            }
            entry.0 += 1;
            drop(failed);
            std::thread::sleep(Duration::from_millis(500));
            return reject(&mut stream, RejectReason::WrongPin, "That PIN isn't right.");
        }
        failed.remove(&addr.ip());
    }

    // One client at a time; the same machine reconnecting replaces its old session.
    let existing = shared.session.lock().unwrap().clone();
    if let Some(old) = existing {
        if old.client_ip == addr.ip() {
            old.end("Reconnected.");
            let deadline = Instant::now() + Duration::from_secs(3);
            while shared.session.lock().unwrap().is_some() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
        } else {
            let who = shared.status.lock().unwrap().session.as_ref().map(|s| s.client_name.clone()).unwrap_or_default();
            return reject(&mut stream, RejectReason::Busy, format!("This computer is already streaming to {who}."));
        }
    }

    let max = (hello.max_width.max(320), hello.max_height.max(240));
    let fps = hello.fps.clamp(10, 240);

    let capturer = match capture::open_main_display(fps, |native| fit_size(native, max)) {
        Ok(c) => c,
        Err(e) => {
            set_error(&shared, format!("Screen capture failed: {e:#}"));
            return reject(&mut stream, RejectReason::HostError, format!("The host couldn't capture its screen: {e:#}"));
        }
    };
    let (width, height) = fit_size(capturer.native_size(), max);
    let bitrate = match hello.bitrate_kbps {
        0 => auto_bitrate_kbps(width, height, fps),
        kbps => kbps.clamp(500, 150_000),
    };

    let (control_tx, control_rx) = unbounded::<HostMsg>();
    let rumble_tx = control_tx.clone();
    let gamepads = Gamepads::start(Arc::new(move |pad, large, small| {
        let _ = rumble_tx.send(HostMsg::Rumble { pad, large, small });
    }));
    let ctl = Arc::new(SessionCtl {
        id: rand::random::<u64>() | 1,
        client_ip: addr.ip(),
        client_udp: Mutex::new(None),
        stop: AtomicBool::new(false),
        keyframe: AtomicBool::new(true),
        kbm: Mutex::new(KeyboardMouse::default()),
        gamepads,
        pad_seq: Mutex::new([None; MAX_GAMEPADS as usize]),
        pads_connected: AtomicU8::new(0),
        fec_percent: std::sync::atomic::AtomicUsize::new(fec::PARITY_PERCENT),
        got_mouse: AtomicU32::new(0),
        got_keys: AtomicU32::new(0),
        got_pads: AtomicU32::new(0),
        control_tx,
    });

    let audio = if hello.audio { start_audio(&shared, &ctl) } else { None };

    let config = shared.config.lock().unwrap().clone();
    let welcome = Welcome {
        host_name: config.name,
        host_id: config.host_id,
        host_platform: Platform::current(),
        session_id: ctl.id,
        width,
        height,
        fps,
        bitrate_kbps: bitrate,
        audio_sample_rate: audio.as_ref().map_or(0, |a| a.sample_rate),
        audio_channels: 2,
        gamepads_supported: ctl.gamepads.supported(),
    };
    if write_msg(&mut stream, &HostMsg::Welcome(welcome)).is_err() {
        return;
    }

    #[cfg(target_os = "macos")]
    if !crate::input::accessibility_trusted() {
        log::warn!("Accessibility permission is missing: the client's keyboard and mouse will be ignored");
        crate::input::request_accessibility();
    }

    *shared.session.lock().unwrap() = Some(ctl.clone());
    {
        let mut status = shared.status.lock().unwrap();
        status.last_error = None;
        status.session = Some(SessionStatus {
            client_name: hello.client_name.clone(),
            client_addr: addr,
            width,
            height,
            fps: 0.0,
            bitrate_kbps: 0.0,
            encode_ms: 0.0,
            controllers: 0,
            audio: audio.is_some(),
            started: Instant::now(),
        });
    }
    log::info!("streaming to {} at {width}x{height} {fps} fps, {bitrate} kbps", hello.client_name);

    // Control writer.
    let writer = {
        let ctl = ctl.clone();
        let stream = stream.try_clone().expect("cloning TCP stream");
        std::thread::Builder::new()
            .name("beam-control-tx".into())
            .spawn(move || control_writer(&ctl, stream, control_rx))
            .expect("spawning thread")
    };

    // Video pipeline.
    let video = {
        let ctl = ctl.clone();
        let shared = shared.clone();
        std::thread::Builder::new()
            .name("beam-video".into())
            .spawn(move || {
                if let Err(e) = run_video(&shared, &ctl, capturer, max, fps, bitrate) {
                    log::error!("video pipeline failed: {e:#}");
                    set_error(&shared, format!("Streaming stopped: {e:#}"));
                    ctl.end(&format!("The host hit an error: {e:#}"));
                }
            })
            .expect("spawning thread")
    };

    // Control reader runs here until the client leaves or the session is ended.
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    while !ctl.stopped() {
        match read_msg::<_, ClientMsg>(&mut stream) {
            Ok(ClientMsg::RequestKeyframe) => {
                // The client lost a frame despite the repair data: send more of it.
                let before = ctl.fec_percent.fetch_add(10, Ordering::SeqCst);
                if before + 10 > fec::MAX_PARITY_PERCENT {
                    ctl.fec_percent.store(fec::MAX_PARITY_PERCENT, Ordering::SeqCst);
                }
                log::debug!("keyframe requested; repair data now {}%", ctl.fec_percent.load(Ordering::SeqCst));
                ctl.keyframe.store(true, Ordering::SeqCst);
            }
            Ok(ClientMsg::Input(input)) => {
                ctl.got_keys.fetch_add(1, Ordering::Relaxed);
                ctl.kbm.lock().unwrap().apply(input);
            }
            Ok(ClientMsg::Ping { client_time_us }) => {
                let _ = ctl.control_tx.send(HostMsg::Pong { client_time_us });
            }
            Ok(ClientMsg::Goodbye) => {
                ctl.end("Client disconnected.");
            }
            Ok(ClientMsg::ShareLogs { reference }) => {
                log::info!("{} is sharing its log with Beam's developer (reference {reference}); sending this computer's too", hello.client_name);
                let handler = shared.log_handler.lock().unwrap().clone();
                if let Some(handler) = handler {
                    handler(crate::LogRequest { client_name: hello.client_name.clone(), reference });
                }
            }
            Ok(ClientMsg::Hello(_)) => {}
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                ctl.end("Connection timed out.");
            }
            Err(_) => ctl.end("Connection lost."),
        }
    }

    let _ = video.join();
    let _ = writer.join();
    drop(audio);
    ctl.kbm.lock().unwrap().release_all();
    {
        let mut current = shared.session.lock().unwrap();
        if current.as_ref().is_some_and(|c| Arc::ptr_eq(c, &ctl)) {
            *current = None;
        }
    }
    shared.status.lock().unwrap().session = None;
    log::info!("session with {} finished", hello.client_name);
}

/// A bitrate that looks good for this picture size on a home network:
/// 40 Mbps for 1440p60, scaled with pixel rate (sub-linearly, since bigger
/// pictures compress better per pixel), kept between 8 and 80 Mbps.
pub fn auto_bitrate_kbps(width: u32, height: u32, fps: u32) -> u32 {
    let rate = (width as f64 * height as f64 * fps as f64) / (2560.0 * 1440.0 * 60.0);
    (40_000.0 * rate.powf(0.8)).clamp(8_000.0, 80_000.0) as u32
}

fn set_error(shared: &Shared, message: String) {
    shared.status.lock().unwrap().last_error = Some(message);
}

fn control_writer(ctl: &SessionCtl, mut stream: TcpStream, rx: Receiver<HostMsg>) {
    loop {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(msg) => {
                let last = matches!(msg, HostMsg::Goodbye { .. });
                if write_msg(&mut stream, &msg).is_err() || last {
                    break;
                }
            }
            Err(RecvTimeoutError::Timeout) if ctl.stopped() => break,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    ctl.end("Connection closed.");
    // Unblocks the reader.
    let _ = stream.shutdown(Shutdown::Both);
}

fn start_audio(shared: &Arc<Shared>, ctl: &Arc<SessionCtl>) -> Option<AudioCapture> {
    // Capturing a Mac's output uses Core Audio process taps (macOS 14.2+, weak-linked).
    #[cfg(target_os = "macos")]
    if !crate::capture::macos_at_least(14, 2) {
        log::warn!("sharing this Mac's sound needs macOS 14.2 or newer; streaming without audio");
        return None;
    }
    let socket = shared.media.try_clone().ok()?;
    let ctl = ctl.clone();
    let mut seq: u32 = 0;
    let mut packet = Vec::with_capacity(udp::AUDIO_HEADER_LEN + 2048);
    let result = AudioCapture::start(move |pcm: &[i16]| {
        let Some(dest) = *ctl.client_udp.lock().unwrap() else { return };
        packet.clear();
        packet.resize(udp::AUDIO_HEADER_LEN, 0);
        udp::write_audio_header(&mut packet, 2, seq);
        for s in pcm {
            packet.extend_from_slice(&s.to_le_bytes());
        }
        let _ = socket.send_to(&packet, dest);
        seq = seq.wrapping_add(1);
    });
    match result {
        Ok(a) => Some(a),
        Err(e) => {
            log::warn!("audio unavailable: {e:#}");
            None
        }
    }
}

struct Stats {
    since: Instant,
    frames: u32,
    bytes: usize,
    encode: Duration,
}

impl Stats {
    fn new() -> Self {
        Stats { since: Instant::now(), frames: 0, bytes: 0, encode: Duration::ZERO }
    }
}

fn run_video(
    shared: &Shared,
    ctl: &SessionCtl,
    mut cap: Box<dyn Capturer>,
    max: (u32, u32),
    fps: u32,
    bitrate_kbps: u32,
) -> Result<()> {
    // Encode on the GPU where the system can (BEAM_SOFTWARE_ENCODE=1 compares
    // with the CPU); the CPU encoder is only made when it's needed.
    let mut hardware = std::env::var_os("BEAM_SOFTWARE_ENCODE").is_none();
    let mut hardware_for: Option<((u32, u32), (u32, u32))> = None;
    let mut software: Option<VideoEncoder> = None;
    let mut encoder_name = String::from("the CPU");
    let session_start = Instant::now();
    let mut last_fec_decay = Instant::now();
    let mut seen_fec_percent = fec::PARITY_PERCENT;
    // Send frames at 6x the stream's bitrate (150 Mbps to 1 Gbps): bursts stay
    // short enough not to overflow Wi-Fi queues, yet frames go out within a few ms.
    let pace = (bitrate_kbps as f64 * 1000.0 * 6.0).clamp(150e6, 1e9) / 8.0;
    let socket = shared.media.try_clone()?;
    // Frames go out on their own thread: pacing one takes a few ms (a keyframe
    // more), which would otherwise come out of the next frame's encoding time.
    // Two frames of room; if the network is slower than that, encoding waits.
    let (outgoing, to_send) = crossbeam_channel::bounded::<Outgoing>(2);
    std::thread::Builder::new().name("beam-send".into()).spawn(move || {
        let mut packet = vec![0u8; udp::VIDEO_HEADER_LEN + udp::MAX_VIDEO_PAYLOAD];
        for o in to_send {
            send_frame(&socket, o.dest, o.frame_id, o.capture_us, o.keyframe, &o.data, &mut packet, pace, o.fec_percent);
        }
    })?;
    let mut clock = FrameClock::new(fps, Instant::now());
    let mut rate_match = RateMatch::new(fps, bitrate_kbps);
    // Frame generation's extra frames only reach Desktop Duplication when the
    // game goes through the compositor (see compose.rs)
    #[cfg(windows)]
    let _composed = crate::compose::KeepComposed::start((0, 0));
    let mut picture = I420::new(2, 2);
    let mut last_encode: Option<Instant> = None;
    let mut dirty = false;
    let mut force_key = true;
    let mut frame_id: u32 = 0;
    let mut stats = Stats::new();
    let mut capture_failing_since: Option<Instant> = None;
    // After the picture stops changing, keep re-encoding it for a few frames:
    // each pass refines the detail the encoder had to drop while things moved.
    const REFRESH_FRAMES: u32 = 10;
    let mut refresh_left: u32 = 0;
    // While the screen is still, resend the picture this often. A stream that
    // goes completely quiet lets the path to the viewer doze off (input then
    // seemed to stop until the host's own mouse moved, e.g. with Beam's window
    // minimized, when nothing on screen changes). An unchanged picture encodes
    // to a few bytes.
    const KEEPALIVE: Duration = Duration::from_millis(100);
    // A summary in the log every few seconds, to see where input goes missing.
    let mut summary_at = Instant::now();
    let mut frames_sent: u32 = 0;
    // Time per frame spent reading the screen (and converting it) and encoding it.
    let (mut reading, mut encoding) = (Duration::ZERO, Duration::ZERO);

    while !ctl.stopped() {
        if summary_at.elapsed() >= Duration::from_secs(5) {
            let blocked = crate::input::take_blocked();
            let blocked = if blocked > 0 { format!(" ({blocked} refused by the system)") } else { String::new() };
            let per_frame = |d: Duration| d.as_secs_f64() * 1000.0 / frames_sent.max(1) as f64;
            log::info!(
                "last 5 s: received {} mouse moves, {} keys/clicks, {} controller updates{blocked}; sent {frames_sent} frames (per frame: reading the screen {:.1} ms, encoding {:.1} ms on {encoder_name}, now at {} Mbps)",
                ctl.got_mouse.swap(0, Ordering::Relaxed),
                ctl.got_keys.swap(0, Ordering::Relaxed),
                ctl.got_pads.swap(0, Ordering::Relaxed),
                per_frame(reading),
                per_frame(encoding),
                rate_match.current / 1000,
            );
            summary_at = Instant::now();
            frames_sent = 0;
            (reading, encoding) = (Duration::ZERO, Duration::ZERO);
        }
        let since = last_encode.map_or(clock.interval, |t| t.elapsed());
        let wait = if dirty || refresh_left > 0 {
            let now = Instant::now();
            clock.due(now, !dirty).saturating_duration_since(now)
        } else {
            KEEPALIVE.saturating_sub(since).max(Duration::from_millis(1))
        };
        match cap.acquire(wait) {
            Ok(true) => {
                dirty = true;
                refresh_left = REFRESH_FRAMES;
                clock.changed(Instant::now());
                capture_failing_since = None;
            }
            Ok(false) => {}
            Err(e) => {
                let first = *capture_failing_since.get_or_insert_with(Instant::now);
                if first.elapsed() > Duration::from_secs(10) {
                    return Err(e);
                }
                log::warn!("capture error (retrying): {e:#}");
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
        }
        if ctl.keyframe.swap(false, Ordering::SeqCst) {
            force_key = true;
            dirty = true;
        }
        if !dirty && refresh_left == 0 && last_encode.is_some_and(|t| t.elapsed() >= KEEPALIVE) {
            refresh_left = 1;
        }
        if !(dirty || refresh_left > 0) || !clock.ready(Instant::now(), !dirty) {
            continue;
        }
        let Some(dest) = *ctl.client_udp.lock().unwrap() else {
            std::thread::sleep(Duration::from_millis(5));
            continue;
        };

        let started = Instant::now();
        let native = cap.native_size();
        let (w, h) = fit_size(native, max);
        if hardware && hardware_for != Some((native, (w, h))) {
            match cap.start_hardware_encoder((w, h), fps, bitrate_kbps) {
                Ok(name) => {
                    log::info!("encoding on the GPU with {name}: {w}x{h} at {fps} fps, {bitrate_kbps} kbps");
                    encoder_name = name;
                    rate_match.reset();
                    hardware_for = Some((native, (w, h)));
                    dirty = true;
                }
                Err(e) => {
                    log::warn!("can't encode on the GPU ({e:#}); encoding on the CPU");
                    hardware = false;
                }
            }
        }
        let fresh = dirty || (!hardware && (picture.width != w as usize || picture.height != h as usize));
        if fresh {
            dirty = false;
        } else {
            // Refresh pass: same picture again.
            refresh_left = refresh_left.saturating_sub(1);
        }
        last_encode = Some(started);
        clock.sent(started);

        let encoded = if hardware {
            match cap.encode_hardware(fresh, force_key) {
                Ok(frame) => {
                    encoding += started.elapsed();
                    frame.map(|f| (f.data, f.keyframe))
                }
                Err(e) => {
                    log::warn!("GPU encoding failed ({e:#}); encoding on the CPU from now on");
                    hardware = false;
                    encoder_name = String::from("the CPU");
                    (dirty, force_key) = (true, true);
                    continue;
                }
            }
        } else {
            if fresh {
                picture.ensure_size(w as usize, h as usize);
                cap.read(&mut picture)?;
                reading += started.elapsed();
            }
            let encode_started = Instant::now();
            let encoder = match software.as_mut() {
                Some(e) => e,
                None => software.insert(VideoEncoder::new(bitrate_kbps, fps)?),
            };
            let frame = encoder.encode(&picture, force_key)?;
            encoding += encode_started.elapsed();
            frame.map(|f| (f.data.to_vec(), f.keyframe))
        };
        let Some((data, keyframe)) = encoded else { continue };
        if keyframe {
            force_key = false;
        }
        if hardware
            && let Some(kbps) = rate_match.frame(started)
            && let Err(e) = cap.set_hardware_bitrate(kbps)
        {
            log::warn!("couldn't change the encoder's bitrate ({e:#}); keeping {} kbps", rate_match.current);
            rate_match.disable();
        }
        let elapsed = started.elapsed();
        let capture_us = started.duration_since(session_start).as_micros() as u32; // wraps, by design
        // After 10 s without losses, let the repair data drift back to the default.
        let fec_percent = ctl.fec_percent.load(Ordering::Relaxed);
        if fec_percent > seen_fec_percent {
            last_fec_decay = Instant::now(); // just raised: wait a full clean stretch
        }
        seen_fec_percent = fec_percent;
        if fec_percent > fec::PARITY_PERCENT && last_fec_decay.elapsed() > Duration::from_secs(10) {
            last_fec_decay = Instant::now();
            ctl.fec_percent.store((fec_percent - 5).max(fec::PARITY_PERCENT), Ordering::Relaxed);
        }
        let size = data.len();
        let o = Outgoing { dest, frame_id, capture_us, keyframe, data, fec_percent };
        if outgoing.send(o).is_err() {
            break;
        }
        frame_id = frame_id.wrapping_add(1);
        frames_sent += 1;

        stats.frames += 1;
        stats.bytes += size;
        stats.encode += elapsed;
        let window = stats.since.elapsed();
        if window >= Duration::from_secs(1) {
            let secs = window.as_secs_f32();
            if let Some(s) = shared.status.lock().unwrap().session.as_mut() {
                s.width = w;
                s.height = h;
                s.fps = stats.frames as f32 / secs;
                s.bitrate_kbps = stats.bytes as f32 * 8.0 / 1000.0 / secs;
                s.encode_ms = stats.encode.as_secs_f32() * 1000.0 / stats.frames.max(1) as f32;
                s.controllers = ctl.pads_connected.load(Ordering::Relaxed).count_ones() as u8;
            }
            stats = Stats::new();
        }
    }
    Ok(())
}

/// When frames go out: on a fixed clock, so the stream runs at exactly its
/// frame rate. (Spacing each frame from the one before drifted to ~123 fps
/// at 120, so a viewer whose screen refreshes at 120 Hz had to drop frames.)
struct FrameClock {
    interval: Duration,
    next_due: Option<Instant>,
    /// When the screen last changed.
    changed: Instant,
}

impl FrameClock {
    /// A frame may go out this early.
    const SLACK: Duration = Duration::from_micros(500);
    /// Refresh passes (the same picture again, to sharpen it) wait until the
    /// screen has been still this long. While things move, a repeat would
    /// only arrive just before the next new picture and hold it back.
    const STILL: Duration = Duration::from_millis(50);

    fn new(fps: u32, now: Instant) -> Self {
        FrameClock { interval: Duration::from_secs_f64(1.0 / fps.max(1) as f64), next_due: None, changed: now }
    }

    fn changed(&mut self, at: Instant) {
        self.changed = at;
    }

    /// When the next frame may go out: a new picture, or a refresh pass.
    fn due(&self, now: Instant, refresh_only: bool) -> Instant {
        let due = self.next_due.unwrap_or(now);
        if refresh_only { due.max(self.changed + Self::STILL) } else { due }
    }

    fn ready(&self, now: Instant, refresh_only: bool) -> bool {
        now + Self::SLACK >= self.due(now, refresh_only)
    }

    /// A frame went out at `at`. The next is due one interval after this one
    /// was, so a frame that went out a little late doesn't push back the
    /// ones after it. After a pause, the clock starts again.
    fn sent(&mut self, at: Instant) {
        self.next_due = Some(match self.next_due {
            Some(due) if at < due + self.interval / 2 => due + self.interval,
            _ => at + self.interval,
        });
    }
}

/// Raises the GPU encoder's bitrate while pictures come slower than the
/// stream's frame rate. The encoder gives each picture `bitrate / fps`
/// (rate control assumes the frame rate it was set up with), so a game
/// running at 35 fps in a 120 fps stream got barely a third of the bitrate:
/// blurry, though the network had room. Rates follow the median of the last
/// few frame intervals, so they drop back within a few frames of things
/// speeding up again (a still screen starting to move).
struct RateMatch {
    fps: u32,
    base_kbps: u32,
    times: std::collections::VecDeque<Instant>,
    /// The bitrate the encoder is at.
    current: u32,
    enabled: bool,
}

impl RateMatch {
    /// H.264 High profile's limit at level 5.1, which 1440p120 needs anyway.
    const MAX_KBPS: u32 = 240_000;
    const MAX_FACTOR: f64 = 4.0;
    const INTERVALS: usize = 8;

    fn new(fps: u32, base_kbps: u32) -> Self {
        RateMatch { fps: fps.max(1), base_kbps, times: std::collections::VecDeque::new(), current: base_kbps, enabled: true }
    }

    /// After (re)starting the encoder, which starts at the base rate.
    fn reset(&mut self) {
        self.times.clear();
        self.current = self.base_kbps;
    }

    fn disable(&mut self) {
        self.enabled = false;
    }

    /// A frame went out at `at`. Returns the bitrate to switch the encoder
    /// to, when it should change by more than a tenth.
    fn frame(&mut self, at: Instant) -> Option<u32> {
        if !self.enabled {
            return None;
        }
        self.times.push_back(at);
        while self.times.len() > Self::INTERVALS + 1 {
            self.times.pop_front();
        }
        if self.times.len() < 5 {
            return None;
        }
        let mut gaps: Vec<Duration> = self.times.iter().zip(self.times.iter().skip(1)).map(|(a, b)| *b - *a).collect();
        gaps.sort();
        let median = gaps[gaps.len() / 2].as_secs_f64().max(1e-4);
        let factor = (median * self.fps as f64).clamp(1.0, Self::MAX_FACTOR);
        let target = ((self.base_kbps as f64 * factor) as u32).min(Self::MAX_KBPS.max(self.base_kbps));
        if target.abs_diff(self.current) as u64 * 10 > self.current as u64 {
            self.current = target;
            return Some(target);
        }
        None
    }
}

/// An encoded frame on its way to the sending thread.
struct Outgoing {
    dest: SocketAddr,
    frame_id: u32,
    capture_us: u32,
    keyframe: bool,
    data: Vec<u8>,
    fec_percent: usize,
}

/// Sends one encoded frame as data shards followed by Reed-Solomon repair
/// shards, paced so a large frame doesn't hit the network as one burst.
#[allow(clippy::too_many_arguments)]
fn send_frame(
    socket: &UdpSocket,
    dest: SocketAddr,
    frame_id: u32,
    capture_us: u32,
    keyframe: bool,
    data: &[u8],
    packet: &mut [u8],
    pace_bytes_per_sec: f64,
    fec_percent: usize,
) {
    let (shards, shard_len) = fec::layout(data.len());
    let percent = if keyframe { fec_percent.max(fec::KEYFRAME_PARITY_PERCENT) } else { fec_percent };
    let parity = fec::parity_for(shards, percent);
    if shards + parity > u16::MAX as usize {
        log::warn!("dropping oversized frame ({} bytes)", data.len());
        return;
    }
    let repair = fec::parity_shards(data, shards, parity, shard_len);
    let flags = if keyframe { udp::VIDEO_FLAG_KEYFRAME } else { 0 };
    let start = Instant::now();
    let mut sent = 0usize;
    let mut tail = Vec::new();
    for i in 0..shards + parity {
        let payload: &[u8] = if i >= shards {
            &repair[i - shards]
        } else if (i + 1) * shard_len <= data.len() {
            &data[i * shard_len..(i + 1) * shard_len]
        } else {
            fec::data_shard(data, i, shard_len, &mut tail);
            &tail
        };
        udp::write_video_header(packet, flags, frame_id, data.len() as u32, i as u16, shards as u16, parity as u16, capture_us);
        let end = udp::VIDEO_HEADER_LEN + shard_len;
        packet[udp::VIDEO_HEADER_LEN..end].copy_from_slice(payload);
        send_datagram(socket, &packet[..end], dest);
        sent += end;
        if i % 8 == 7 {
            let due = Duration::from_secs_f64(sent as f64 / pace_bytes_per_sec);
            let elapsed = start.elapsed();
            if due > elapsed + Duration::from_micros(300) {
                std::thread::sleep(due - elapsed);
            }
        }
    }
}

/// Sends a datagram, waiting briefly if the OS send buffer is momentarily full
/// (macOS reports ENOBUFS instead of blocking).
fn send_datagram(socket: &UdpSocket, buf: &[u8], dest: SocketAddr) {
    const ENOBUFS: i32 = if cfg!(windows) { 10055 } else if cfg!(target_os = "macos") { 55 } else { 105 };
    for attempt in 0..3 {
        match socket.send_to(buf, dest) {
            Ok(_) => return,
            Err(e) if e.raw_os_error() == Some(ENOBUFS) || e.kind() == ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_micros(200 << attempt));
            }
            Err(_) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{FrameClock, RateMatch, auto_bitrate_kbps};
    use std::time::{Duration, Instant};

    /// Feeds frames `every` apart and returns the encoder's bitrate afterwards.
    fn rate_after(m: &mut RateMatch, start: Instant, every: Duration, frames: u32) -> (Instant, u32) {
        let mut t = start;
        for _ in 0..frames {
            m.frame(t);
            t += every;
        }
        (t, m.current)
    }

    #[test]
    fn a_slow_game_gets_the_bitrate_of_the_stream() {
        let ms = |n: f64| Duration::from_secs_f64(n / 1000.0);
        let start = Instant::now();
        // 40 Mbps at 120 fps, game at 35 fps: about 3.4x per frame
        let mut m = RateMatch::new(120, 40_000);
        let (t, kbps) = rate_after(&mut m, start, ms(1000.0 / 35.0), 20);
        assert!((130_000..=140_000).contains(&kbps), "{kbps}");
        // Back to full speed: down within a few frames, not a second
        let (_, kbps) = rate_after(&mut m, t, ms(1000.0 / 120.0), 6);
        assert_eq!(kbps, 40_000);
        // 100 Mbps can't go past the H.264 limit
        let mut m = RateMatch::new(120, 100_000);
        assert_eq!(rate_after(&mut m, start, ms(1000.0 / 35.0), 20).1, RateMatch::MAX_KBPS);
        // A still screen (keepalive every 100 ms) stops at 4x
        let mut m = RateMatch::new(120, 20_000);
        assert_eq!(rate_after(&mut m, start, ms(100.0), 20).1, 80_000);
        // Full speed: unchanged
        let mut m = RateMatch::new(120, 40_000);
        assert_eq!(rate_after(&mut m, start, ms(1000.0 / 120.0), 20).1, 40_000);
    }

    struct Run {
        /// New pictures sent, and repeats (refresh passes).
        fresh: u32,
        repeats: u32,
        /// Longest a new picture waited to go out.
        longest_wait: Duration,
    }

    /// Runs the capture loop's timing for a stream at `fps` against a screen
    /// that changes at the given times (seconds), for `secs` seconds.
    fn simulate(fps: u32, changes: &[f64], secs: f64) -> Run {
        let start = Instant::now();
        let at = |s: f64| start + Duration::from_secs_f64(s);
        let mut clock = FrameClock::new(fps, start);
        let mut changes = changes.iter().map(|&s| at(s)).peekable();
        let end = at(secs);
        let (mut now, mut dirty, mut changed_at, mut refresh_left) = (start, false, start, 0u32);
        let mut run = Run { fresh: 0, repeats: 0, longest_wait: Duration::ZERO };
        while now < end {
            // acquire(): back when the screen changes or the wait is over.
            let next_change = changes.peek().copied().unwrap_or(end);
            let wake = if dirty || refresh_left > 0 { clock.due(now, !dirty).max(now) } else { next_change };
            if next_change <= wake && changes.next().is_some() {
                now = next_change;
                if !dirty {
                    changed_at = now;
                }
                dirty = true;
                refresh_left = 10;
                clock.changed(now);
            } else if wake < end {
                now = wake;
            } else {
                break;
            }
            if (dirty || refresh_left > 0) && clock.ready(now, !dirty) {
                if dirty {
                    run.fresh += 1;
                    run.longest_wait = run.longest_wait.max(now - changed_at);
                    dirty = false;
                } else {
                    run.repeats += 1;
                    refresh_left -= 1;
                }
                clock.sent(now);
            }
        }
        run
    }

    fn every(hz: f64, from: f64, until: f64) -> Vec<f64> {
        (0..).map(|i| from + i as f64 / hz).take_while(|&t| t < until).collect()
    }

    #[test]
    fn a_fast_screen_streams_at_exactly_the_frame_rate() {
        // A 165 Hz screen in a 120 fps stream: 120 a second, not more.
        let run = simulate(120, &every(165.0, 0.001, 10.0), 10.0);
        assert!((1199..=1201).contains(&run.fresh), "{} frames", run.fresh);
        assert_eq!(run.repeats, 0);
    }

    #[test]
    fn a_screen_at_the_stream_rate_sends_each_picture_once() {
        // Slightly slower than the stream, so its timing drifts across every
        // point of the frame clock over the 10 s.
        for phase in [0.0, 0.002, 0.004, 0.006, 0.008] {
            let changes = every(119.9, phase, 10.0);
            let run = simulate(120, &changes, 10.0);
            assert!(run.fresh as usize >= changes.len() - 1, "phase {phase}: {} of {}", run.fresh, changes.len());
            assert_eq!(run.repeats, 0, "phase {phase}");
            assert!(run.longest_wait <= Duration::from_micros(8_400), "phase {phase}: {:?}", run.longest_wait);
        }
    }

    #[test]
    fn a_60_hz_game_in_a_120_fps_stream_sends_no_repeats() {
        let run = simulate(120, &every(60.0, 0.003, 10.0), 10.0);
        assert!((599..=600).contains(&run.fresh), "{} frames", run.fresh);
        assert_eq!(run.repeats, 0);
        assert!(run.longest_wait < Duration::from_micros(8_400), "{:?}", run.longest_wait);
    }

    #[test]
    fn a_still_screen_gets_its_refresh_passes() {
        let run = simulate(120, &every(165.0, 0.0, 1.0), 2.0);
        assert!((119..=121).contains(&run.fresh), "{} frames", run.fresh);
        assert_eq!(run.repeats, 10);
    }

    #[test]
    fn auto_bitrate_scales_with_picture() {
        assert_eq!(auto_bitrate_kbps(2560, 1440, 60), 40_000);
        let p1080 = auto_bitrate_kbps(1920, 1080, 60);
        assert!((24_000..27_000).contains(&p1080), "{p1080}");
        assert!(auto_bitrate_kbps(3840, 2160, 60) <= 80_000);
        assert!(auto_bitrate_kbps(1280, 720, 30) >= 8_000);
        assert!(auto_bitrate_kbps(1920, 1080, 30) < p1080);
    }
}
