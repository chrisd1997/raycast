//! Beam client: connects to a host, decodes its stream and sends input back.

mod audio;
pub mod discovery;
pub mod gamepad;
mod pacing;
mod timing;
mod video;
#[cfg(windows)]
mod mf;
#[cfg(target_os = "macos")]
mod vt;

use audio::AudioPlayer;
use beam_proto::udp::{self, ClientPacket, HostPacket};
use beam_proto::*;
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TrySendError, bounded, unbounded};
use gamepad::GamepadSink;
use socket2::{Domain, Protocol, Socket, Type};
use std::fmt;
use std::io::ErrorKind;
use std::net::{IpAddr, Shutdown, SocketAddr, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use video::{Decoder, EncodedFrame, Output, Reassembler, Shard};

pub use beam_proto::{MouseButton, ReliableInput, RejectReason, Welcome};
pub use timing::{Cause, FrameSample, FrameTiming, HISTORY as FRAME_HISTORY, HitchCounts};
pub use video::{Chroma, DecodedFrame};

#[derive(Debug, Clone)]
pub struct ConnectOptions {
    pub addr: SocketAddr,
    pub pin: String,
    pub client_name: String,
    pub max_width: u32,
    pub max_height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub audio: bool,
}

#[derive(Debug, Clone)]
pub enum ConnectError {
    Rejected { reason: RejectReason, message: String },
    Network(String),
    Protocol(String),
}

impl fmt::Display for ConnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConnectError::Rejected { message, .. } => f.write_str(message),
            ConnectError::Network(m) => write!(f, "Couldn't reach that computer: {m}"),
            ConnectError::Protocol(m) => write!(f, "Unexpected reply from host: {m}"),
        }
    }
}

impl std::error::Error for ConnectError {}

#[derive(Debug, Clone, Default)]
pub struct Stats {
    pub width: u32,
    pub height: u32,
    /// Frames decoded per second.
    pub fps: f32,
    pub bitrate_kbps: f32,
    pub rtt_ms: f32,
    /// Worst round trip of the last few pings: spikes point at Wi-Fi trouble.
    pub rtt_peak_ms: f32,
    pub decode_ms: f32,
    /// "hardware" or "software", once the first picture is decoded.
    pub decoder: &'static str,
    /// Longest wait between two pictures in the last second: shows hitches.
    pub max_frame_gap_ms: f32,
    /// Frames that couldn't be rebuilt, each costing a short freeze.
    pub lost_frames: u64,
    /// Lost packets rebuilt from repair data (hitches avoided).
    pub repaired_packets: u64,
    /// Pictures decoded but never shown (too late, or the screen is slower
    /// than the stream).
    pub skipped_frames: u64,
    /// Hitches so far, by cause.
    pub hitches: HitchCounts,
    /// Recent frame-to-frame times, oldest first, for the timing graph.
    pub frames: Vec<FrameSample>,
}

struct Inner {
    session_id: u64,
    stop: AtomicBool,
    ended: Mutex<Option<String>>,
    /// Decoded pictures waiting for the screen.
    pictures: Mutex<pacing::Pictures<DecodedFrame>>,
    stats: Mutex<Stats>,
    control_tx: Sender<ClientMsg>,
    udp: UdpSocket,
    tcp: TcpStream,
    decoder_broken: AtomicBool,
    meter: Mutex<timing::HitchMeter>,
    /// When the user last moved the mouse or pressed something (for the meter).
    inputs: Mutex<std::collections::VecDeque<Instant>>,
    epoch: Instant,
    waker: Box<dyn Fn() + Send + Sync>,
    rumble: Box<dyn Fn(u8, u8, u8) + Send + Sync>,
}

impl Inner {
    fn end(&self, reason: impl Into<String>) {
        let mut ended = self.ended.lock().unwrap();
        if ended.is_none() {
            let reason = reason.into();
            log::info!("session ended: {reason}");
            *ended = Some(reason);
        }
        drop(ended);
        self.stop.store(true, Ordering::SeqCst);
        (self.waker)();
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    fn now_us(&self) -> u64 {
        self.epoch.elapsed().as_micros() as u64
    }
}

/// A live connection to a host. Dropping it disconnects.
pub struct Session {
    pub welcome: Welcome,
    inner: Arc<Inner>,
    threads: Vec<JoinHandle<()>>,
}

impl Session {
    /// Connects and starts streaming. Blocks for up to ~10 s; call it off the UI thread.
    ///
    /// `waker` is called whenever a new frame is ready or the session ends.
    /// `rumble` is called with `(pad, large, small)` when the game vibrates a controller.
    pub fn connect(
        opts: ConnectOptions,
        waker: impl Fn() + Send + Sync + 'static,
        rumble: impl Fn(u8, u8, u8) + Send + Sync + 'static,
    ) -> Result<Session, ConnectError> {
        let net = |e: std::io::Error| ConnectError::Network(e.to_string());
        let mut tcp = TcpStream::connect_timeout(&opts.addr, Duration::from_secs(4)).map_err(net)?;
        beam_proto::qos::mark(&tcp, beam_proto::qos::Traffic::Signaling, "control connection");
        tcp.set_nodelay(true).map_err(net)?;
        tcp.set_read_timeout(Some(Duration::from_secs(10))).map_err(net)?;
        write_msg(
            &mut tcp,
            &ClientMsg::Hello(Hello {
                version: PROTOCOL_VERSION,
                client_name: opts.client_name.clone(),
                pin: opts.pin.clone(),
                max_width: opts.max_width,
                max_height: opts.max_height,
                fps: opts.fps,
                bitrate_kbps: opts.bitrate_kbps,
                audio: opts.audio,
            }),
        )
        .map_err(net)?;
        let welcome = match read_msg::<_, HostMsg>(&mut tcp) {
            Ok(HostMsg::Welcome(w)) => w,
            Ok(HostMsg::Rejected { reason, message }) => return Err(ConnectError::Rejected { reason, message }),
            Ok(other) => return Err(ConnectError::Protocol(format!("{other:?}"))),
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => {
                return Err(ConnectError::Network("the host closed the connection".into()));
            }
            Err(e) => return Err(net(e)),
        };
        log::info!(
            "connected to {} ({}x{} @ {} fps, audio {} Hz)",
            welcome.host_name,
            welcome.width,
            welcome.height,
            welcome.fps,
            welcome.audio_sample_rate
        );

        let udp = {
            let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).map_err(net)?;
            // Room for several frames even if this thread is briefly busy. macOS
            // caps buffers below 8 MB, so step down until one is accepted.
            let mut size = 8usize << 20;
            while size >= 256 << 10 && s.set_recv_buffer_size(size).is_err() {
                size /= 2;
            }
            log::info!("UDP receive buffer {} KB", s.recv_buffer_size().unwrap_or(0) / 1024);
            s.bind(&SocketAddr::from(([0, 0, 0, 0], 0)).into()).map_err(net)?;
            let udp: UdpSocket = s.into();
            beam_proto::qos::mark(&udp, beam_proto::qos::Traffic::InteractiveVideo, "stream socket");
            udp.connect(SocketAddr::new(opts.addr.ip(), MEDIA_PORT)).map_err(net)?;
            udp.set_read_timeout(Some(Duration::from_millis(5))).map_err(net)?;
            udp
        };

        let audio = if welcome.audio_sample_rate > 0 {
            match AudioPlayer::start(welcome.audio_sample_rate) {
                Ok(a) => Some(a),
                Err(e) => {
                    log::warn!("no audio output: {e:#}");
                    None
                }
            }
        } else {
            None
        };

        let (control_tx, control_rx) = unbounded();
        let inner = Arc::new(Inner {
            session_id: welcome.session_id,
            stop: AtomicBool::new(false),
            ended: Mutex::new(None),
            pictures: Mutex::new(pacing::Pictures::default()),
            stats: Mutex::new(Stats { width: welcome.width, height: welcome.height, ..Default::default() }),
            control_tx,
            udp: udp.try_clone().map_err(net)?,
            tcp: tcp.try_clone().map_err(net)?,
            decoder_broken: AtomicBool::new(false),
            meter: Mutex::new(timing::HitchMeter::new(welcome.fps)),
            inputs: Mutex::new(std::collections::VecDeque::with_capacity(256)),
            epoch: Instant::now(),
            waker: Box::new(waker),
            rumble: Box::new(rumble),
        });

        let (frames_tx, frames_rx) = bounded::<EncodedFrame>(16);
        let mut threads = Vec::new();
        let spawn = |name: &str, f: Box<dyn FnOnce() + Send>| {
            std::thread::Builder::new().name(name.into()).spawn(f).expect("spawning thread")
        };
        let i = inner.clone();
        threads.push(spawn("beam-decode", Box::new(move || decode_loop(&i, frames_rx))));
        let i = inner.clone();
        threads.push(spawn("beam-media", Box::new(move || media_loop(&i, udp, frames_tx, audio))));
        let i = inner.clone();
        let reader = tcp.try_clone().map_err(net)?;
        threads.push(spawn("beam-control-rx", Box::new(move || control_reader(&i, reader))));
        let i = inner.clone();
        threads.push(spawn("beam-control-tx", Box::new(move || control_writer(&i, tcp, control_rx))));

        Ok(Session { welcome, inner, threads })
    }

    /// The decoded picture to show now, if any. Call it once the screen is
    /// ready for a new picture (after acquiring the surface), not before.
    ///
    /// `budget` paces pictures: the oldest one waiting that hasn't waited
    /// longer than that, so pictures that arrive together are shown one per
    /// refresh instead of all but the newest being thrown away. While
    /// [`Session::frames_waiting`], draw again at the next refresh.
    /// Without a budget, the newest picture.
    pub fn take_frame(&self, budget: Option<Duration>) -> Option<DecodedFrame> {
        self.inner.pictures.lock().unwrap().take(Instant::now(), budget)
    }

    /// Whether decoded pictures are still waiting to be shown.
    pub fn frames_waiting(&self) -> bool {
        !self.inner.pictures.lock().unwrap().is_empty()
    }

    /// Pictures decoded but never shown, so far.
    pub fn skipped_frames(&self) -> u64 {
        self.inner.pictures.lock().unwrap().skipped
    }

    /// The host's address.
    pub fn host_ip(&self) -> Option<IpAddr> {
        self.inner.tcp.peer_addr().ok().map(|a| a.ip())
    }

    pub fn stats(&self) -> Stats {
        let mut s = self.inner.stats.lock().unwrap().clone();
        let meter = self.inner.meter.lock().unwrap();
        s.hitches = meter.counts;
        s.frames = meter.samples.iter().copied().collect();
        drop(meter);
        s.skipped_frames = self.skipped_frames();
        s
    }

    /// Call right after a picture from [`Session::take_frame`] is on screen.
    pub fn frame_shown(&self, timing: FrameTiming) {
        let now = Instant::now();
        let inputs = self.inner.inputs.lock().unwrap();
        self.inner.meter.lock().unwrap().on_shown(timing, now, |a, b| inputs.iter().any(|t| *t >= a && *t <= b));
    }

    fn note_input(&self) {
        let mut inputs = self.inner.inputs.lock().unwrap();
        if inputs.len() == 256 {
            inputs.pop_front();
        }
        inputs.push_back(Instant::now());
    }

    /// Why the session ended, once it has.
    pub fn ended(&self) -> Option<String> {
        self.inner.ended.lock().unwrap().clone()
    }

    pub fn send_input(&self, input: ReliableInput) {
        self.note_input();
        let _ = self.inner.control_tx.send(ClientMsg::Input(input));
    }

    /// Asks the host to send its log to Beam's developer, under `reference`
    /// (see the "Share logs" button).
    pub fn share_host_log(&self, reference: &str) {
        let _ = self.inner.control_tx.send(ClientMsg::ShareLogs { reference: reference.to_string() });
    }

    /// Relative mouse motion in host pixels.
    pub fn mouse_move(&self, mut dx: i32, mut dy: i32) {
        self.note_input();
        while dx != 0 || dy != 0 {
            let sx = dx.clamp(i16::MIN as i32, i16::MAX as i32);
            let sy = dy.clamp(i16::MIN as i32, i16::MAX as i32);
            let p = ClientPacket::MouseMove { session_id: self.inner.session_id, dx: sx as i16, dy: sy as i16 };
            let _ = self.inner.udp.send(&p.encode());
            dx -= sx;
            dy -= sy;
        }
    }

    /// A handle the controller service uses to send controller state to this host.
    pub fn gamepad_sink(&self) -> Option<GamepadSink> {
        Some(GamepadSink { socket: self.inner.udp.try_clone().ok()?, session_id: self.inner.session_id })
    }

    pub fn disconnect(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        if self.threads.is_empty() {
            return;
        }
        let _ = self.inner.control_tx.send(ClientMsg::Input(ReliableInput::ReleaseAll));
        let _ = self.inner.control_tx.send(ClientMsg::Goodbye);
        // Give the writer a moment to flush the goodbye.
        std::thread::sleep(Duration::from_millis(30));
        self.inner.end("Disconnected.");
        let _ = self.inner.tcp.shutdown(Shutdown::Both);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn media_loop(inner: &Inner, udp: UdpSocket, frames: Sender<EncodedFrame>, audio: Option<AudioPlayer>) {
    let mut buf = [0u8; udp::MAX_DATAGRAM];
    let mut reasm = Reassembler::new();
    let mut out = Vec::new();
    let hello = ClientPacket::Hello { session_id: inner.session_id }.encode();
    let mut acked = false;
    let mut last_hello: Option<Instant> = None;
    let mut window = Instant::now();
    let mut bytes = 0usize;
    let mut silent_since = Instant::now();
    // Developer aid: BEAM_SIMULATE_LOSS=<percent> drops that share of incoming
    // packets, to see how the stream copes with a poor Wi-Fi link.
    let loss_percent: f64 = std::env::var("BEAM_SIMULATE_LOSS").ok().and_then(|v| v.parse().ok()).unwrap_or(0.0);
    let mut rng: u64 = 0x9E37_79B9_7F4A_7C15;
    if loss_percent > 0.0 {
        log::warn!("simulating {loss_percent}% packet loss");
    }

    while !inner.stopped() {
        // Hello doubles as a keep-alive and opens NATs/firewalls for the host's packets.
        let hello_every = if acked { Duration::from_secs(1) } else { Duration::from_millis(200) };
        if last_hello.is_none_or(|t| t.elapsed() >= hello_every) {
            let _ = udp.send(&hello);
            last_hello = Some(Instant::now());
        }

        match udp.recv(&mut buf) {
            Ok(_) if loss_percent > 0.0 && {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                (rng % 10_000) as f64 / 100.0 < loss_percent
            } => {}
            Ok(len) => {
                bytes += len;
                silent_since = Instant::now();
                match udp::parse_host_packet(&buf[..len]) {
                    Some(HostPacket::Video { flags, frame_id, frame_len, index, data, parity, capture_us, payload }) => {
                        let keyframe = flags & udp::VIDEO_FLAG_KEYFRAME != 0;
                        let shard = Shard { frame_id, frame_len, index, data, parity, capture_us, keyframe, payload };
                        reasm.push(shard, &mut out);
                    }
                    Some(HostPacket::Audio { pcm, .. }) => {
                        if let Some(a) = &audio {
                            a.push(pcm);
                        }
                    }
                    Some(HostPacket::HelloAck { session_id }) if session_id == inner.session_id => acked = true,
                    _ => {}
                }
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            // ICMP errors (host not listening yet) surface here on Windows; keep going.
            Err(_) => std::thread::sleep(Duration::from_millis(5)),
        }

        if inner.decoder_broken.swap(false, Ordering::SeqCst) {
            reasm.mark_broken();
        }
        reasm.drain(Instant::now(), &mut out);
        for o in out.drain(..) {
            match o {
                Output::Frame(f) => match frames.try_send(f) {
                    Ok(()) => {}
                    Err(TrySendError::Full(_)) => {
                        log::warn!("decoder can't keep up; skipping to next keyframe");
                        reasm.mark_broken();
                    }
                    Err(TrySendError::Disconnected(_)) => return,
                },
                Output::RequestKeyframe => {
                    let _ = inner.control_tx.send(ClientMsg::RequestKeyframe);
                }
            }
        }

        if window.elapsed() >= Duration::from_secs(1) {
            let mut s = inner.stats.lock().unwrap();
            s.bitrate_kbps = bytes as f32 * 8.0 / 1000.0 / window.elapsed().as_secs_f32();
            s.lost_frames = reasm.lost_frames;
            s.repaired_packets = reasm.repaired_packets;
            bytes = 0;
            window = Instant::now();
        }
        if silent_since.elapsed() > Duration::from_secs(10) {
            inner.end("The host stopped sending video.");
        }
    }
}

fn decode_loop(inner: &Inner, frames: Receiver<EncodedFrame>) {
    // Made here: Media Foundation's decoder belongs to the thread that creates it.
    let mut decoder = match Decoder::new() {
        Ok(d) => d,
        Err(e) => {
            inner.end(format!("Can't decode the video: {e}"));
            return;
        }
    };
    let mut window = Instant::now();
    let mut decoded = 0u32;
    let mut decode_time = Duration::ZERO;
    let mut last_picture: Option<Instant> = None;
    let mut max_gap = Duration::ZERO;
    while !inner.stopped() {
        let frame = match frames.recv_timeout(Duration::from_millis(100)) {
            Ok(f) => f,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        let t = Instant::now();
        match decoder.decode(&frame.data, frame.timing) {
            Ok(Some(pic)) => {
                decode_time += t.elapsed();
                decoded += 1;
                let now = Instant::now();
                if let Some(prev) = last_picture {
                    max_gap = max_gap.max(now - prev);
                }
                last_picture = Some(now);
                inner.pictures.lock().unwrap().push(now, pic);
                (inner.waker)();
            }
            Ok(None) => {}
            Err(e) => {
                log::debug!("decode error on frame {} (key={}): {e}", frame.id, frame.keyframe);
                inner.decoder_broken.store(true, Ordering::SeqCst);
            }
        }
        if window.elapsed() >= Duration::from_secs(1) {
            let mut s = inner.stats.lock().unwrap();
            s.fps = decoded as f32 / window.elapsed().as_secs_f32();
            s.decode_ms = decode_time.as_secs_f32() * 1000.0 / decoded.max(1) as f32;
            s.decoder = decoder.kind();
            s.max_frame_gap_ms = max_gap.as_secs_f32() * 1000.0;
            decoded = 0;
            decode_time = Duration::ZERO;
            max_gap = Duration::ZERO;
            window = Instant::now();
        }
    }
}

fn control_reader(inner: &Inner, mut tcp: TcpStream) {
    let mut recent = std::collections::VecDeque::with_capacity(5);
    while !inner.stopped() {
        match read_msg::<_, HostMsg>(&mut tcp) {
            Ok(HostMsg::Pong { client_time_us }) => {
                let rtt = inner.now_us().saturating_sub(client_time_us) as f32 / 1000.0;
                if recent.len() == 5 {
                    recent.pop_front();
                }
                recent.push_back(rtt);
                let mut s = inner.stats.lock().unwrap();
                s.rtt_ms = if s.rtt_ms == 0.0 { rtt } else { s.rtt_ms * 0.7 + rtt * 0.3 };
                s.rtt_peak_ms = recent.iter().copied().fold(0.0, f32::max);
            }
            Ok(HostMsg::Rumble { pad, large, small }) => (inner.rumble)(pad, large, small),
            Ok(HostMsg::Goodbye { message }) => inner.end(message),
            Ok(_) => {}
            Err(_) => inner.end("Lost connection to the host."),
        }
    }
}

fn control_writer(inner: &Inner, mut tcp: TcpStream, rx: Receiver<ClientMsg>) {
    let mut last_ping = Instant::now();
    loop {
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(msg) => {
                let bye = matches!(msg, ClientMsg::Goodbye);
                if write_msg(&mut tcp, &msg).is_err() || bye {
                    return;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        if inner.stopped() {
            return;
        }
        if last_ping.elapsed() >= Duration::from_secs(1) {
            last_ping = Instant::now();
            if write_msg(&mut tcp, &ClientMsg::Ping { client_time_us: inner.now_us() }).is_err() {
                inner.end("Lost connection to the host.");
                return;
            }
        }
    }
}
