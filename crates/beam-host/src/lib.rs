//! Beam host: shares this computer's screen, sound and input with one client at a time.
//!
//! ```no_run
//! let host = beam_host::Host::start(beam_host::HostConfig {
//!     name: "Living room PC".into(),
//!     host_id: 1,
//!     pin: "123456".into(),
//! })?;
//! println!("{:?}", host.status());
//! # anyhow::Ok(())
//! ```

mod audio;
mod capture;
#[cfg(windows)]
mod compose;
mod convert;
mod encoder;
mod input;
mod session;

use anyhow::{Context, Result};
use beam_proto::qos;
use beam_proto::udp::{self, ClientPacket};
use beam_proto::*;
use socket2::{Domain, Protocol, Socket, Type};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr, TcpListener, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub use session::SessionStatus;

#[derive(Debug, Clone)]
pub struct HostConfig {
    /// Name shown to clients on the network.
    pub name: String,
    /// Stable random id so clients can remember this host.
    pub host_id: u64,
    /// PIN clients must enter to connect.
    pub pin: String,
}

#[derive(Debug, Clone, Default)]
pub struct HostStatus {
    pub session: Option<SessionStatus>,
    /// Why controllers can't be forwarded to this computer, if they can't.
    pub gamepad_note: Option<String>,
    /// Most recent problem worth showing the user (cleared when a session starts).
    pub last_error: Option<String>,
}

/// A viewer asked this computer to send its log to Beam's developer.
#[derive(Debug, Clone)]
pub struct LogRequest {
    pub client_name: String,
    /// Files this log with the viewer's, under one reference.
    pub reference: String,
}

type LogHandler = Arc<dyn Fn(LogRequest) + Send + Sync>;

pub(crate) struct Shared {
    config: Mutex<HostConfig>,
    log_handler: Mutex<Option<LogHandler>>,
    status: Mutex<HostStatus>,
    stop: AtomicBool,
    session: Mutex<Option<Arc<session::SessionCtl>>>,
    failed_pins: Mutex<HashMap<IpAddr, (u32, Instant)>>,
    media: UdpSocket,
}

/// A running host. Dropping it stops sharing and disconnects any client.
pub struct Host {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}

impl Host {
    pub fn start(config: HostConfig) -> Result<Host> {
        #[cfg(windows)]
        unsafe {
            // 1 ms timer resolution so frame pacing waits aren't rounded up to 15.6 ms.
            windows_timer::begin();
        }
        // Ask for Screen Recording permission now rather than when someone connects.
        #[cfg(target_os = "macos")]
        if capture::macos_at_least(12, 3) {
            capture::request_permission();
            input::request_accessibility();
        }

        let listener = TcpListener::bind(("0.0.0.0", CONTROL_PORT))
            .with_context(|| format!("port {CONTROL_PORT} is already in use (is Beam already sharing?)"))?;
        listener.set_nonblocking(true)?;
        let media = bind_udp(MEDIA_PORT, 4 << 20).context("opening media socket")?;
        qos::mark(&media, qos::Traffic::InteractiveVideo, "stream socket");
        media.set_read_timeout(Some(Duration::from_millis(250)))?;
        let discovery = bind_udp(DISCOVERY_PORT, 64 << 10).context("opening discovery socket")?;
        discovery.set_read_timeout(Some(Duration::from_millis(250)))?;

        let gamepad_note = input::gamepad_support().err();
        let shared = Arc::new(Shared {
            config: Mutex::new(config),
            log_handler: Mutex::new(None),
            status: Mutex::new(HostStatus { gamepad_note, ..Default::default() }),
            stop: AtomicBool::new(false),
            session: Mutex::new(None),
            failed_pins: Mutex::new(HashMap::new()),
            media,
        });

        let mut threads = Vec::new();
        let s = shared.clone();
        threads.push(spawn("beam-accept", move || accept_loop(&s, listener)));
        let s = shared.clone();
        threads.push(spawn("beam-media-rx", move || media_loop(&s)));
        let s = shared.clone();
        threads.push(spawn("beam-discovery", move || discovery_loop(&s, discovery)));
        log::info!("host started; control on TCP {CONTROL_PORT}, media on UDP {MEDIA_PORT}");
        Ok(Host { shared, threads })
    }

    pub fn status(&self) -> HostStatus {
        self.shared.status.lock().unwrap().clone()
    }

    /// Called (on a session thread) when a viewer asks for this computer's
    /// log; see [`LogRequest`].
    pub fn on_log_request(&self, handler: impl Fn(LogRequest) + Send + Sync + 'static) {
        *self.shared.log_handler.lock().unwrap() = Some(Arc::new(handler));
    }

    /// Updates the advertised name or PIN. Applies to new connections.
    pub fn set_config(&self, config: HostConfig) {
        *self.shared.config.lock().unwrap() = config;
    }

    /// Re-checks whether controllers can be emulated (e.g. after installing the driver).
    pub fn refresh_controller_support(&self) {
        self.shared.status.lock().unwrap().gamepad_note = input::gamepad_support().err();
    }

    /// Ends the current session, if any.
    pub fn disconnect_client(&self) {
        if let Some(s) = self.shared.session.lock().unwrap().clone() {
            s.end("The host ended the session.");
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.disconnect_client();
        self.shared.stop.store(true, Ordering::SeqCst);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
        #[cfg(windows)]
        unsafe {
            windows_timer::end();
        }
        log::info!("host stopped");
    }
}

fn spawn(name: &str, f: impl FnOnce() + Send + 'static) -> JoinHandle<()> {
    std::thread::Builder::new().name(name.into()).spawn(f).expect("spawning thread")
}

fn bind_udp(port: u16, buffer: usize) -> Result<UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    // Ask for big buffers, stepping down until the OS accepts (macOS caps them,
    // and its UDP default send buffer is only 9 KB).
    let mut size = buffer;
    while size >= 256 << 10 && socket.set_send_buffer_size(size).is_err() {
        size /= 2;
    }
    let mut size = buffer;
    while size >= 256 << 10 && socket.set_recv_buffer_size(size).is_err() {
        size /= 2;
    }
    log::info!(
        "UDP {port}: send buffer {} KB, receive buffer {} KB",
        socket.send_buffer_size().unwrap_or(0) / 1024,
        socket.recv_buffer_size().unwrap_or(0) / 1024
    );
    socket.bind(&SocketAddr::from(([0, 0, 0, 0], port)).into())?;
    Ok(socket.into())
}

fn accept_loop(shared: &Arc<Shared>, listener: TcpListener) {
    while !shared.stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, addr)) => {
                let s = shared.clone();
                spawn("beam-session", move || session::handle_connection(s, stream, addr));
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => {
                log::warn!("accept failed: {e}");
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }
}

/// Receives client UDP packets: hello/keep-alive, mouse motion and controller state.
fn media_loop(shared: &Arc<Shared>) {
    let mut buf = [0u8; udp::MAX_DATAGRAM];
    while !shared.stop.load(Ordering::Relaxed) {
        let (len, from) = match shared.media.recv_from(&mut buf) {
            Ok(r) => r,
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => continue,
            // Windows reports ICMP "port unreachable" from earlier sends as an error here; ignore it.
            Err(_) => continue,
        };
        let Some(packet) = ClientPacket::parse(&buf[..len]) else { continue };
        let Some(session) = shared.session.lock().unwrap().clone() else { continue };
        if packet.session_id() != session.id || from.ip() != session.client_ip {
            continue;
        }
        session.on_udp(&shared.media, from, packet);
    }
}

fn discovery_loop(shared: &Arc<Shared>, socket: UdpSocket) {
    let mut buf = [0u8; 64];
    while !shared.stop.load(Ordering::Relaxed) {
        let Ok((len, from)) = socket.recv_from(&mut buf) else { continue };
        if &buf[..len] != DISCOVERY_QUERY {
            continue;
        }
        let config = shared.config.lock().unwrap().clone();
        let busy_with = shared.status.lock().unwrap().session.as_ref().map(|s| s.client_name.clone());
        let reply = DiscoveryReply {
            version: PROTOCOL_VERSION,
            host_id: config.host_id,
            name: config.name,
            platform: Platform::current(),
            control_port: CONTROL_PORT,
            busy_with,
        };
        let _ = socket.send_to(&encode_discovery_reply(&reply), from);
    }
}

#[cfg(windows)]
mod windows_timer {
    #[link(name = "winmm")]
    unsafe extern "system" {
        fn timeBeginPeriod(period: u32) -> u32;
        fn timeEndPeriod(period: u32) -> u32;
    }
    pub unsafe fn begin() {
        unsafe { timeBeginPeriod(1) };
    }
    pub unsafe fn end() {
        unsafe { timeEndPeriod(1) };
    }
}

/// Whether this computer can emulate game controllers, or why not.
pub fn controller_support() -> Result<(), String> {
    input::gamepad_support()
}

/// Makes a random 6-digit PIN.
pub fn random_pin() -> String {
    format!("{:06}", rand::random_range(0..1_000_000u32))
}

/// Something the user must do before this computer can be fully shared.
#[derive(Debug, Clone)]
pub struct PlatformHint {
    pub text: String,
    pub actions: Vec<HintAction>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HintAction {
    /// Open this System Settings page.
    OpenSettings(&'static str),
    /// Clear Beam's stale privacy permissions so macOS asks again.
    ResetPermissions,
    /// Add Beam to the macOS application firewall's allow list (asks for a password).
    AllowThroughFirewall,
}

/// Runs a hint's "Allow Beam" action (macOS application firewall).
pub fn allow_through_firewall() {
    #[cfg(target_os = "macos")]
    capture::allow_through_firewall();
}

/// Runs a hint's "Reset" action (macOS privacy permissions).
pub fn reset_permissions() {
    #[cfg(target_os = "macos")]
    capture::reset_permissions();
}

/// Things the user may need to do before this computer can be shared
/// (e.g. macOS privacy permissions). Empty when everything is in place.
pub fn platform_hints() -> Vec<PlatformHint> {
    #[cfg(target_os = "macos")]
    {
        capture::macos_permission_hints()
    }
    #[cfg(not(target_os = "macos"))]
    {
        Vec::new()
    }
}
