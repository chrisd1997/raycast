//! App state, window event handling and the connect/stream lifecycle.

use crate::gfx::Gfx;
use crate::keymap;
use crate::settings::{KnownHost, Settings};
use crate::theme;
use beam_client::discovery::Discovery;
use beam_client::gamepad::GamepadService;
use beam_client::{ConnectError, ConnectOptions, MouseButton, RejectReason, ReliableInput, Session};
use beam_proto::{CONTROL_PORT, Platform};
use egui_winit::winit;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::sync::Arc;
use std::time::{Duration, Instant};
use winit::application::ApplicationHandler;
use winit::event::{DeviceEvent, DeviceId, ElementState, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoopProxy};
use winit::keyboard::{KeyCode, ModifiersState, PhysicalKey};
use winit::window::{CursorGrabMode, Fullscreen, Window, WindowId};

pub enum UserEvent {
    /// Something changed off the UI thread (new video frame, host list, session ended).
    Wake,
    Connected { generation: u64, target: Target, result: Box<Result<Session, ConnectError>> },
}

/// A computer to connect to.
#[derive(Debug, Clone)]
pub struct Target {
    pub name: String,
    /// "ip:port" or a hostname; resolved when connecting.
    pub addr: String,
    pub host_id: Option<u64>,
    pub platform: Option<Platform>,
    pub pin: String,
}

/// What happened to input and drawing during a stream, logged every few
/// seconds to see where input goes missing.
pub struct StreamLog {
    since: Instant,
    mouse_events: u32,
    mouse_sent: u32,
    keys: u32,
    clicks: u32,
    frames: u32,
    /// Pictures skipped before this stretch began (the session counts from the start).
    skipped_before: u64,
    /// From decoded to on screen, over the frames shown.
    waited: Duration,
    longest_wait: Duration,
    slowest_draw: Duration,
    slowest_acquire: Duration,
}

impl Stream {
    /// How long a decoded picture may wait for the screen, if pictures are
    /// paced (shown one per refresh, in order) rather than newest-only.
    fn pacing_budget(&self, low_latency: bool, waits_for_screen: bool) -> Option<Duration> {
        if low_latency || !waits_for_screen {
            return None;
        }
        let fps = self.session.welcome.fps.max(1) as f64;
        // A stream faster than the screen can't be shown in full: newest only.
        if self.screen_hz.is_some_and(|hz| fps > hz * 1.05) {
            return None;
        }
        // Up to one and a half frames: covers pictures that arrive together.
        Some(Duration::from_secs_f64(1.5 / fps))
    }
}

impl StreamLog {
    fn new(skipped_before: u64) -> Self {
        StreamLog {
            since: Instant::now(),
            mouse_events: 0,
            mouse_sent: 0,
            keys: 0,
            clicks: 0,
            frames: 0,
            skipped_before,
            waited: Duration::ZERO,
            longest_wait: Duration::ZERO,
            slowest_draw: Duration::ZERO,
            slowest_acquire: Duration::ZERO,
        }
    }
}

pub struct Stream {
    pub session: Session,
    pub target: Target,
    /// Streaming this same computer: forwarding input would loop back to us.
    pub view_only: bool,
    pub captured: bool,
    pub menu: bool,
    pub started: Instant,
    pub first_frame: bool,
    pub host_ip: Option<IpAddr>,
    /// Watches for AirDrop's steady Wi-Fi stutter (macOS).
    pub stutter: crate::wifi::StutterWatch,
    /// Show the "AirDrop is causing stutter" tip until then.
    pub stutter_tip_until: Option<Instant>,
    /// Controllers connected here, last time we looked (to spot new ones).
    pub pads_seen: usize,
    /// Show "the host can't receive controllers" until then.
    pub pad_tip_until: Option<Instant>,
    /// The refresh rate of the screen the window is on, and when we last looked.
    screen_hz: Option<f64>,
    screen_checked: Option<Instant>,
    log: StreamLog,
    mouse: (f64, f64),
    scroll: (f64, f64),
}

pub enum Screen {
    Home,
    Connecting { target: Target, since: Instant },
    Streaming(Box<Stream>),
}

pub enum Dialog {
    Pin { target: Target, pin: String, error: Option<String> },
    AddHost { addr: String },
    Settings,
}

pub enum BannerKind {
    Info,
    Error,
}

pub struct Banner {
    pub text: String,
    pub kind: BannerKind,
    pub until: Instant,
}

/// Window-level changes the UI asks for; applied after the frame is drawn.
pub enum Action {
    Fullscreen(bool),
    Capture(bool),
    PresentMode,
}

/// Everything the UI reads and edits.
pub struct Beam {
    pub settings: Settings,
    pub screen: Screen,
    pub dialog: Option<Dialog>,
    pub host: Option<beam_host::Host>,
    pub host_error: Option<String>,
    pub discovery: Discovery,
    pub gamepads: GamepadService,
    pub banner: Option<Banner>,
    pub fullscreen: bool,
    pub monitor_size: Option<(u32, u32)>,
    pub actions: Vec<Action>,
    pub updater: crate::updater::Updater,
    pub driver: crate::driver::DriverInstaller,
    /// "Share logs with developer".
    pub logshare: crate::logshare::LogShare,
    /// "Capture frame generation" (Windows).
    pub overlays: crate::overlays::OverlayPlanes,
    /// AirDrop paused for the length of a stream (macOS).
    pub airdrop: crate::wifi::AirDropPause,
    proxy: EventLoopProxy<UserEvent>,
    generation: u64,
}

impl Beam {
    fn new(proxy: EventLoopProxy<UserEvent>) -> Self {
        let settings = Settings::load();
        let p = proxy.clone();
        let discovery = Discovery::start(move || {
            let _ = p.send_event(UserEvent::Wake);
        });
        let mut beam = Beam {
            settings,
            screen: Screen::Home,
            dialog: None,
            host: None,
            host_error: None,
            discovery,
            gamepads: GamepadService::start(),
            banner: None,
            fullscreen: false,
            monitor_size: None,
            actions: Vec::new(),
            updater: crate::updater::Updater::new({
                let p = proxy.clone();
                move || {
                    let _ = p.send_event(UserEvent::Wake);
                }
            }),
            driver: crate::driver::DriverInstaller::new({
                let p = proxy.clone();
                move || {
                    let _ = p.send_event(UserEvent::Wake);
                }
            }),
            logshare: crate::logshare::LogShare::new({
                let p = proxy.clone();
                move || {
                    let _ = p.send_event(UserEvent::Wake);
                }
            }),
            overlays: crate::overlays::OverlayPlanes::new({
                let p = proxy.clone();
                move || {
                    let _ = p.send_event(UserEvent::Wake);
                }
            }),
            airdrop: crate::wifi::AirDropPause::new(),
            proxy,
            generation: 0,
        };
        if beam.settings.share_on_start {
            beam.start_or_stop_host(true);
        }
        if beam.settings.check_updates {
            beam.updater.check(beam.update_token(), Duration::from_secs(3));
        }
        beam
    }

    /// Token for reading releases: `BEAM_GITHUB_TOKEN`, else the one in Settings.
    pub fn update_token(&self) -> String {
        std::env::var("BEAM_GITHUB_TOKEN").unwrap_or_else(|_| self.settings.github_token.trim().to_string())
    }

    pub fn check_for_updates(&self) {
        self.updater.check(self.update_token(), Duration::ZERO);
    }

    pub fn install_update(&self, release: crate::updater::Release) {
        self.updater.install(release, self.update_token());
    }

    /// Re-checks every few hours while the app stays open.
    pub fn maybe_recheck_updates(&self) {
        use crate::updater::State;
        let stale = self.updater.last_check().is_none_or(|t| t.elapsed() > Duration::from_secs(6 * 3600));
        if self.settings.check_updates && stale && matches!(self.updater.state(), State::Idle | State::UpToDate | State::Failed { release: None, .. }) {
            self.updater.check(self.update_token(), Duration::ZERO);
        }
    }

    /// Shows a banner. Information fades after a few seconds; errors stay until
    /// dismissed so they can be read (and reported).
    pub fn notify(&mut self, kind: BannerKind, text: impl Into<String>) {
        let lasts = match kind {
            BannerKind::Info => Duration::from_secs(6),
            BannerKind::Error => Duration::from_secs(24 * 3600),
        };
        self.banner = Some(Banner { text: text.into(), kind, until: Instant::now() + lasts });
    }

    /// Sends this computer's log to Beam's developer; while streaming, the
    /// host's too, under the same reference.
    pub fn share_logs(&mut self) {
        let reference = crate::logshare::LogShare::new_reference();
        let note = match &self.screen {
            Screen::Streaming(s) => {
                s.session.share_host_log(&reference);
                format!("while streaming from {}", s.target.name)
            }
            _ => "from Settings".to_string(),
        };
        self.logshare.send(&self.settings.device_name, reference, &note);
    }

    // ----- Sharing this computer -------------------------------------------------

    fn host_config(&self) -> beam_host::HostConfig {
        beam_host::HostConfig {
            name: self.settings.device_name.clone(),
            host_id: self.settings.host_id,
            pin: self.settings.host_pin.clone(),
        }
    }

    pub fn set_sharing(&mut self, on: bool) {
        self.settings.share_on_start = on;
        self.settings.save();
        self.start_or_stop_host(on);
    }

    fn start_or_stop_host(&mut self, on: bool) {
        if on {
            if self.host.is_none() {
                match beam_host::Host::start(self.host_config()) {
                    Ok(h) => {
                        // A viewer's "Share logs" sends this computer's log too
                        let (share, name) = (self.logshare.clone(), self.settings.device_name.clone());
                        h.on_log_request(move |r| {
                            share.send(&name, r.reference, &format!("asked by {}, which streamed from this computer", r.client_name));
                        });
                        self.host = Some(h);
                        self.host_error = None;
                    }
                    Err(e) => self.host_error = Some(format!("{e:#}")),
                }
            }
        } else if let Some(host) = self.host.take() {
            // Stopping joins worker threads; keep the UI responsive.
            std::thread::spawn(move || drop(host));
        }
    }

    pub fn new_pin(&mut self) {
        self.settings.host_pin = beam_host::random_pin();
        self.settings.save();
        self.push_host_config();
    }

    pub fn push_host_config(&self) {
        if let Some(h) = &self.host {
            h.set_config(self.host_config());
        }
    }

    // ----- Connecting ------------------------------------------------------------

    /// Starts connecting, asking for a PIN first if we don't have one saved.
    pub fn connect(&mut self, mut target: Target) {
        if target.pin.is_empty()
            && let Some(known) = self.settings.known_host(target.host_id, &target.addr) {
                target.pin = known.pin.clone();
            }
        if target.pin.is_empty() {
            self.dialog = Some(Dialog::Pin { target, pin: String::new(), error: None });
            return;
        }
        self.dialog = None;
        self.generation += 1;
        let generation = self.generation;
        let (max_w, max_h) = self.settings.resolution.size().or(self.monitor_size).unwrap_or((1920, 1080));
        let base = ConnectOptions {
            addr: SocketAddr::from(([0, 0, 0, 0], 0)),
            pin: target.pin.clone(),
            client_name: self.settings.device_name.clone(),
            max_width: max_w.min(3840),
            max_height: max_h.min(2160),
            fps: self.settings.fps,
            bitrate_kbps: if self.settings.auto_bitrate { 0 } else { self.settings.bitrate_mbps * 1000 },
            // Streaming to ourselves would capture our own playback: endless echo.
            audio: self.settings.audio && !self.is_self(&target),
        };
        self.screen = Screen::Connecting { target: target.clone(), since: Instant::now() };
        let proxy = self.proxy.clone();
        let gamepads = self.gamepads.clone();
        std::thread::spawn(move || {
            let result = resolve(&target.addr).and_then(|addr| {
                let wake = proxy.clone();
                Session::connect(
                    ConnectOptions { addr, ..base },
                    move || {
                        let _ = wake.send_event(UserEvent::Wake);
                    },
                    move |pad, large, small| gamepads.rumble(pad, large, small),
                )
            });
            let _ = proxy.send_event(UserEvent::Connected { generation, target, result: Box::new(result) });
        });
    }

    fn is_self(&self, target: &Target) -> bool {
        let host = target.addr.rsplit_once(':').map_or(target.addr.as_str(), |(h, _)| h);
        target.host_id == Some(self.settings.host_id)
            || host == "localhost"
            || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
    }

    pub fn cancel_connect(&mut self) {
        self.generation += 1;
        self.screen = Screen::Home;
    }

    fn on_connected(&mut self, generation: u64, target: Target, result: Result<Session, ConnectError>) {
        if generation != self.generation || !matches!(self.screen, Screen::Connecting { .. }) {
            return; // cancelled; dropping the session disconnects it
        }
        match result {
            Ok(session) => {
                let platform = Some(session.welcome.host_platform);
                let name = session.welcome.host_name.clone();
                if !self.is_self(&target) {
                    self.settings.remember_host(KnownHost {
                        host_id: Some(session.welcome.host_id),
                        name: name.clone(),
                        addr: target.addr.clone(),
                        pin: target.pin.clone(),
                        platform,
                    });
                }
                if !session.welcome.gamepads_supported && !self.gamepads.connected().is_empty() {
                    self.notify(BannerKind::Info, format!("{name} can't receive controllers, so they won't be forwarded."));
                }
                let view_only = self.is_self(&target);
                if !view_only {
                    self.gamepads.set_sink(session.gamepad_sink());
                }
                let host_ip = session.host_ip();
                let pads_seen = self.gamepads.connected().len();
                self.screen = Screen::Streaming(Box::new(Stream {
                    session,
                    target: Target { name, ..target },
                    view_only,
                    captured: false,
                    menu: false,
                    started: Instant::now(),
                    first_frame: false,
                    host_ip,
                    stutter: Default::default(),
                    stutter_tip_until: None,
                    pads_seen,
                    pad_tip_until: None,
                    screen_hz: None,
                    screen_checked: None,
                    log: StreamLog::new(0),
                    mouse: (0.0, 0.0),
                    scroll: (0.0, 0.0),
                }));
            }
            Err(ConnectError::Rejected { reason: RejectReason::WrongPin, .. }) => {
                self.settings.forget_pin(target.host_id, &target.addr);
                self.screen = Screen::Home;
                let error = if target.pin.is_empty() { None } else { Some("That PIN isn't right. Check the other computer and try again.".into()) };
                self.dialog = Some(Dialog::Pin { target: Target { pin: String::new(), ..target }, pin: String::new(), error });
            }
            Err(e) => {
                self.screen = Screen::Home;
                let mut text = e.to_string();
                if matches!(e, ConnectError::Network(_)) && target.platform == Some(Platform::MacOs) {
                    text.push_str(". On the Mac, check Beam's window: sharing must be on, and macOS may need you to allow Beam through its firewall.");
                }
                self.notify(BannerKind::Error, text);
            }
        }
    }

    pub fn disconnect(&mut self) {
        if let Screen::Streaming(stream) = std::mem::replace(&mut self.screen, Screen::Home) {
            self.gamepads.set_sink(None);
            let session = stream.session;
            std::thread::spawn(move || session.disconnect());
        }
        self.actions.push(Action::Capture(false));
        if self.fullscreen {
            self.actions.push(Action::Fullscreen(false));
        }
    }

    /// After the controller driver installs, re-check support and say so.
    fn poll_driver(&mut self) {
        if let Some(restart_needed) = self.driver.take_installed() {
            if let Some(host) = &self.host {
                host.refresh_controller_support();
            }
            let text = if restart_needed {
                "Controller driver installed. Restart Windows to finish setting it up."
            } else {
                "Controller driver installed. Controllers now work in games on this PC."
            };
            self.notify(BannerKind::Info, text);
        }
    }

    /// Asks macOS for the password and pauses AirDrop until the stream ends.
    pub fn pause_airdrop(&self) {
        let p = self.proxy.clone();
        self.airdrop.pause(move || {
            let _ = p.send_event(UserEvent::Wake);
        });
    }

    /// Streaming to or from this computer.
    fn streaming_anywhere(&self) -> bool {
        matches!(self.screen, Screen::Streaming(_)) || self.host.as_ref().is_some_and(|h| h.status().session.is_some())
    }

    /// Turns AirDrop back on once no stream is running.
    fn poll_airdrop(&mut self) {
        if self.airdrop.engaged() && !self.streaming_anywhere() {
            self.airdrop.resume();
        }
    }

    /// Checks whether the host ended the session.
    fn poll_session(&mut self) {
        let ended = match &self.screen {
            Screen::Streaming(s) => s.session.ended(),
            _ => None,
        };
        if let Some(reason) = ended {
            self.disconnect();
            self.notify(BannerKind::Info, reason);
        }
    }

    pub fn stream_mut(&mut self) -> Option<&mut Stream> {
        match &mut self.screen {
            Screen::Streaming(s) => Some(s),
            _ => None,
        }
    }

    pub fn toggle_menu(&mut self) {
        let Some(s) = self.stream_mut() else { return };
        s.menu = !s.menu;
        if s.menu {
            s.session.send_input(ReliableInput::ReleaseAll);
            self.actions.push(Action::Capture(false));
        }
    }
}

fn resolve(addr: &str) -> Result<SocketAddr, ConnectError> {
    let with_port = if addr.parse::<SocketAddr>().is_ok() || addr.rsplit_once(':').is_some_and(|(_, p)| p.parse::<u16>().is_ok()) && !addr.contains("::") {
        addr.to_string()
    } else {
        format!("{addr}:{CONTROL_PORT}")
    };
    with_port
        .to_socket_addrs()
        .map_err(|e| ConnectError::Network(format!("can't find \"{addr}\": {e}")))?
        .find(|a| a.is_ipv4())
        .ok_or_else(|| ConnectError::Network(format!("can't find \"{addr}\"")))
}

// ---------------------------------------------------------------------------

pub struct App {
    beam: Beam,
    gfx: Option<Gfx>,
    egui: egui::Context,
    egui_state: Option<egui_winit::State>,
    modifiers: ModifiersState,
    next_repaint: Option<Instant>,
    /// `--connect` target, started once the window exists so "Display"
    /// resolution knows the screen size.
    pending_connect: Option<Target>,
    /// When the event loop last finished a round (to spot a stalled window thread).
    last_round: Option<Instant>,
}

impl App {
    pub fn new(proxy: EventLoopProxy<UserEvent>, args: crate::Args) -> Self {
        let egui = egui::Context::default();
        theme::install(&egui);
        let p = proxy.clone();
        egui.set_request_repaint_callback(move |info| {
            if info.delay.is_zero() {
                let _ = p.send_event(UserEvent::Wake);
            }
        });
        let mut beam = Beam::new(proxy);
        if args.updated {
            beam.notify(BannerKind::Info, format!("Beam was updated to {}.", crate::updater::CURRENT_VERSION));
        }
        if args.share && beam.host.is_none() {
            beam.start_or_stop_host(true);
        }
        let pending_connect = args.connect.map(|addr| Target {
            name: addr.clone(),
            addr,
            host_id: None,
            platform: None,
            pin: args.pin.unwrap_or_default(),
        });
        App {
            beam,
            gfx: None,
            egui,
            egui_state: None,
            modifiers: ModifiersState::empty(),
            next_repaint: None,
            pending_connect,
            last_round: None,
        }
    }

    fn window(&self) -> Option<&Arc<Window>> {
        self.gfx.as_ref().map(|g| &g.window)
    }

    fn request_redraw(&self) {
        if let Some(w) = self.window() {
            w.request_redraw();
        }
    }

    fn set_capture(&mut self, on: bool) {
        let Some(window) = self.gfx.as_ref().map(|g| g.window.clone()) else { return };
        let Some(stream) = self.beam.stream_mut() else {
            let _ = window.set_cursor_grab(CursorGrabMode::None);
            window.set_cursor_visible(true);
            return;
        };
        if on {
            // macOS supports locking the pointer; Windows only confining it. Either works
            // because we read raw motion deltas, not cursor positions.
            let grabbed = window
                .set_cursor_grab(CursorGrabMode::Locked)
                .or_else(|_| window.set_cursor_grab(CursorGrabMode::Confined))
                .is_ok();
            if grabbed {
                window.set_cursor_visible(false);
                if !stream.captured {
                    log::info!("mouse captured");
                }
                stream.captured = true;
            } else {
                log::warn!("couldn't capture the mouse");
            }
        } else {
            let _ = window.set_cursor_grab(CursorGrabMode::None);
            window.set_cursor_visible(true);
            if stream.captured {
                log::info!("mouse released");
            }
            stream.captured = false;
        }
    }

    fn apply_actions(&mut self) {
        for action in std::mem::take(&mut self.beam.actions) {
            match action {
                Action::Fullscreen(on) => {
                    log::info!("full screen {}", if on { "on" } else { "off" });
                    self.beam.fullscreen = on;
                    if let Some(w) = self.window() {
                        w.set_fullscreen(on.then_some(Fullscreen::Borderless(None)));
                    }
                }
                Action::Capture(on) => self.set_capture(on),
                Action::PresentMode => {
                    let low = self.beam.settings.low_latency;
                    if let Some(g) = &mut self.gfx {
                        g.set_low_latency(low);
                    }
                }
            }
        }
    }

    /// Every 5 s while streaming, logs what happened to input and drawing.
    /// Returns whether a stream is running.
    fn log_stream(&mut self) -> bool {
        let fullscreen = self.beam.fullscreen;
        let focused = self.gfx.as_ref().is_some_and(|g| g.window.has_focus());
        let low_latency = self.beam.settings.low_latency;
        let waits_for_screen = self.gfx.as_ref().is_some_and(|g| g.waits_for_screen());
        let Some(s) = self.beam.stream_mut() else { return false };
        if s.log.since.elapsed() < Duration::from_secs(5) {
            return true;
        }
        let l = &s.log;
        let ms = |d: Duration| d.as_secs_f64() * 1000.0;
        let st = s.session.stats();
        let skipped = s.session.skipped_frames();
        let screen = match s.screen_hz {
            Some(hz) => format!("{hz:.0} Hz screen"),
            None => "screen rate unknown".into(),
        };
        let pacing = if s.pacing_budget(low_latency, waits_for_screen).is_some() { "paced" } else { "newest only" };
        log::info!(
            "last 5 s: {} mouse events ({} moves sent), {} keys, {} clicks, {} frames shown and {} skipped ({pacing}, {screen}), {:.1} ms from decoded to drawn on average (at most {:.0} ms), {} lost so far; network {:.1} ms round trip (peak {:.0} ms), {:.1} Mbps (last second: {:.0} decoded, {:.1} ms each in {}); slowest draw {:.0} ms ({:.0} ms waiting for the screen); captured {}, full screen {}, focused {}",
            l.mouse_events,
            l.mouse_sent,
            l.keys,
            l.clicks,
            l.frames,
            skipped - l.skipped_before,
            ms(l.waited) / l.frames.max(1) as f64,
            ms(l.longest_wait),
            st.lost_frames,
            st.rtt_ms,
            st.rtt_peak_ms,
            st.bitrate_kbps / 1000.0,
            st.fps,
            st.decode_ms,
            st.decoder,
            ms(l.slowest_draw),
            ms(l.slowest_acquire),
            s.captured,
            fullscreen,
            focused
        );
        s.log = StreamLog::new(skipped);
        true
    }

    fn hotkey_held(&self) -> bool {
        let m = self.modifiers;
        m.control_key() && m.alt_key() && m.shift_key()
    }

    /// Routes input to the stream. Returns true if egui should not see the event.
    fn stream_event(&mut self, event: &WindowEvent) -> bool {
        let hotkey = self.hotkey_held();
        let Some(stream) = self.beam.stream_mut() else { return false };
        match event {
            WindowEvent::KeyboardInput { event, .. } => {
                let PhysicalKey::Code(code) = event.physical_key else { return !stream.menu };
                let down = event.state == ElementState::Pressed;
                if hotkey && matches!(code, KeyCode::KeyM | KeyCode::KeyZ | KeyCode::KeyF | KeyCode::KeyQ | KeyCode::KeyS) {
                    if down && !event.repeat {
                        match code {
                            KeyCode::KeyM => self.beam.toggle_menu(),
                            KeyCode::KeyZ => {
                                let on = !stream.captured;
                                self.beam.actions.push(Action::Capture(on));
                            }
                            KeyCode::KeyF => {
                                let on = !self.beam.fullscreen;
                                self.beam.actions.push(Action::Fullscreen(on));
                            }
                            KeyCode::KeyQ => self.beam.disconnect(),
                            KeyCode::KeyS => {
                                self.beam.settings.show_stats = !self.beam.settings.show_stats;
                                self.beam.settings.save();
                            }
                            _ => {}
                        }
                    }
                    return true;
                }
                if stream.menu {
                    return false;
                }
                if stream.view_only {
                    return true;
                }
                if let Some(scancode) = keymap::scancode(code) {
                    stream.log.keys += 1;
                    stream.session.send_input(ReliableInput::Key { scancode, down });
                }
                true
            }
            WindowEvent::MouseInput { state, button, .. } => {
                if stream.menu {
                    return false;
                }
                let down = *state == ElementState::Pressed;
                if stream.view_only {
                    return true;
                }
                if !stream.captured {
                    if down && *button == winit::event::MouseButton::Left && stream.first_frame {
                        self.beam.actions.push(Action::Capture(true));
                    }
                    return true;
                }
                let b = match button {
                    winit::event::MouseButton::Left => MouseButton::Left,
                    winit::event::MouseButton::Right => MouseButton::Right,
                    winit::event::MouseButton::Middle => MouseButton::Middle,
                    winit::event::MouseButton::Back => MouseButton::Back,
                    winit::event::MouseButton::Forward => MouseButton::Forward,
                    winit::event::MouseButton::Other(_) => return true,
                };
                stream.log.clicks += 1;
                stream.session.send_input(ReliableInput::MouseButton { button: b, down });
                true
            }
            WindowEvent::MouseWheel { delta, .. } => {
                if stream.menu {
                    return false;
                }
                if stream.captured {
                    // Windows wheel units: 120 per notch, +y scrolls up, +x scrolls right.
                    let (dx, dy) = match delta {
                        MouseScrollDelta::LineDelta(x, y) => (*x as f64 * 120.0, *y as f64 * 120.0),
                        MouseScrollDelta::PixelDelta(p) => (p.x * 2.4, p.y * 2.4),
                    };
                    stream.scroll.0 += -dx;
                    stream.scroll.1 += dy;
                    let (sx, sy) = (stream.scroll.0.trunc(), stream.scroll.1.trunc());
                    if sx != 0.0 || sy != 0.0 {
                        stream.scroll.0 -= sx;
                        stream.scroll.1 -= sy;
                        stream.session.send_input(ReliableInput::Wheel { dx: sx as i32, dy: sy as i32 });
                    }
                }
                true
            }
            WindowEvent::CursorMoved { .. } | WindowEvent::CursorEntered { .. } | WindowEvent::CursorLeft { .. } => {
                !stream.menu
            }
            WindowEvent::Focused(false) => {
                stream.session.send_input(ReliableInput::ReleaseAll);
                self.beam.actions.push(Action::Capture(false));
                false
            }
            _ => false,
        }
    }

    fn redraw(&mut self) {
        let draw_started = Instant::now();
        self.beam.poll_session();
        self.beam.poll_driver();
        self.beam.poll_airdrop();
        let Some(gfx) = self.gfx.as_mut() else { return };
        let Some(state) = self.egui_state.as_mut() else { return };
        let monitor = gfx.window.current_monitor();
        self.beam.monitor_size = monitor.as_ref().map(|m| (m.size().width, m.size().height));

        // Wait for the screen first, then pick the picture: one that arrives
        // during the wait still makes this refresh.
        let Some(target) = gfx.acquire() else { return };
        let streaming = matches!(self.beam.screen, Screen::Streaming(_));
        let mut shown = None;
        let mut paced = false;
        if let Screen::Streaming(stream) = &mut self.beam.screen {
            if stream.screen_checked.is_none_or(|t| t.elapsed() >= Duration::from_secs(5)) {
                stream.screen_checked = Some(Instant::now());
                let hz = monitor.as_ref().and_then(|m| m.refresh_rate_millihertz()).map(|mhz| mhz as f64 / 1000.0);
                if hz != stream.screen_hz {
                    log::info!("screen refreshes at {}", hz.map_or("an unknown rate".into(), |hz| format!("{hz:.1} Hz")));
                    stream.screen_hz = hz;
                }
            }
            let budget = stream.pacing_budget(self.beam.settings.low_latency, gfx.waits_for_screen());
            paced = budget.is_some();
            if let Some(frame) = stream.session.take_frame(budget) {
                gfx.upload_video(&frame);
                stream.first_frame = true;
                shown = Some(frame.timing);
            }
        } else if gfx.video_size().is_some() {
            gfx.clear_video();
        }

        let raw = state.take_egui_input(&gfx.window);
        let out = self.egui.run(raw, |ctx| crate::ui::draw(ctx, &mut self.beam));
        state.handle_platform_output(&gfx.window, out.platform_output);
        let jobs = self.egui.tessellate(out.shapes, out.pixels_per_point);
        gfx.render(target, &jobs, &out.textures_delta, out.pixels_per_point, streaming);
        let acquire = gfx.last_acquire;
        let mut more = false;
        if let Screen::Streaming(stream) = &mut self.beam.screen {
            if let Some(timing) = shown {
                stream.session.frame_shown(timing);
                stream.log.frames += 1;
                let waited = timing.decoded.elapsed();
                stream.log.waited += waited;
                stream.log.longest_wait = stream.log.longest_wait.max(waited);
            }
            // Paced, a picture still waiting goes up at the next refresh: drawing
            // again now waits for the screen to take this one first.
            more = paced && stream.session.frames_waiting();
            let took = draw_started.elapsed();
            if took > Duration::from_millis(150) {
                log::warn!(
                    "drawing a frame took {:.0} ms ({:.0} ms waiting for the screen)",
                    took.as_secs_f64() * 1000.0,
                    acquire.as_secs_f64() * 1000.0
                );
            }
            stream.log.slowest_draw = stream.log.slowest_draw.max(took);
            stream.log.slowest_acquire = stream.log.slowest_acquire.max(acquire);
        }

        let delay = out.viewport_output.get(&egui::ViewportId::ROOT).map_or(Duration::MAX, |v| v.repaint_delay);
        self.next_repaint = if delay.is_zero() || more {
            gfx.window.request_redraw();
            None
        } else if delay < Duration::from_secs(60) {
            Some(Instant::now() + delay)
        } else {
            None
        };
        self.apply_actions();
    }
}

impl ApplicationHandler<UserEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.gfx.is_some() {
            return;
        }
        const ICON: &[u8] = include_bytes!("../assets/icon-64.rgba");
        let attrs = Window::default_attributes()
            .with_title("Beam")
            // Title bar and taskbar (Windows/Linux); macOS uses the bundle's icon.
            .with_window_icon(winit::window::Icon::from_rgba(ICON.to_vec(), 64, 64).ok())
            .with_inner_size(winit::dpi::LogicalSize::new(1120.0, 760.0))
            .with_min_inner_size(winit::dpi::LogicalSize::new(720.0, 520.0));
        let window = match event_loop.create_window(attrs) {
            Ok(w) => Arc::new(w),
            Err(e) => {
                log::error!("couldn't create window: {e}");
                event_loop.exit();
                return;
            }
        };
        match Gfx::new(window.clone(), self.beam.settings.low_latency) {
            Ok(gfx) => {
                self.egui_state = Some(egui_winit::State::new(
                    self.egui.clone(),
                    egui::ViewportId::ROOT,
                    &window,
                    Some(window.scale_factor() as f32),
                    Some(winit::window::Theme::Dark),
                    Some(gfx.max_texture_side()),
                ));
                self.gfx = Some(gfx);
                self.beam.monitor_size = window.current_monitor().map(|m| (m.size().width, m.size().height));
                if let Some(target) = self.pending_connect.take() {
                    self.beam.connect(target);
                }
                window.request_redraw();
            }
            Err(e) => {
                log::error!("graphics initialisation failed: {e:#}");
                event_loop.exit();
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        if let WindowEvent::ModifiersChanged(m) = &event {
            self.modifiers = m.state();
        }
        let consumed = self.stream_event(&event);
        if !consumed
            && let (Some(state), Some(gfx)) = (self.egui_state.as_mut(), self.gfx.as_ref()) {
                let response = state.on_window_event(&gfx.window, &event);
                if response.repaint {
                    gfx.window.request_redraw();
                }
            }
        match event {
            WindowEvent::CloseRequested => {
                self.beam.disconnect();
                if let Some(host) = self.beam.host.take() {
                    drop(host);
                }
                event_loop.exit();
            }
            WindowEvent::Resized(size) => {
                if let Some(g) = &mut self.gfx {
                    g.resize(size.width, size.height);
                }
                self.request_redraw();
            }
            WindowEvent::RedrawRequested => self.redraw(),
            WindowEvent::Focused(focused) => log::info!("window {}", if focused { "focused" } else { "lost focus" }),
            WindowEvent::Occluded(hidden) => log::info!("window {}", if hidden { "hidden" } else { "visible" }),
            _ => {}
        }
        if !self.beam.actions.is_empty() {
            self.apply_actions();
            self.request_redraw();
        }
    }

    fn device_event(&mut self, _event_loop: &ActiveEventLoop, _id: DeviceId, event: DeviceEvent) {
        // Send motion as soon as it arrives, at the mouse's own rate, so the host
        // moves the pointer smoothly. Sub-pixel remainders carry over.
        if let DeviceEvent::MouseMotion { delta } = event
            && let Some(s) = self.beam.stream_mut()
        {
            s.log.mouse_events += 1;
            if !s.captured || s.menu {
                return;
            }
            s.mouse.0 += delta.0;
            s.mouse.1 += delta.1;
            let (dx, dy) = (s.mouse.0.trunc(), s.mouse.1.trunc());
            if dx != 0.0 || dy != 0.0 {
                s.mouse.0 -= dx;
                s.mouse.1 -= dy;
                s.log.mouse_sent += 1;
                s.session.mouse_move(dx as i32, dy as i32);
            }
        }
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::Wake => {}
            UserEvent::Connected { generation, target, result } => self.beam.on_connected(generation, target, *result),
        }
        self.request_redraw();
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        // An update finished installing: shut down cleanly and start the new version.
        if let Some(path) = self.beam.updater.take_installed() {
            self.beam.disconnect();
            drop(self.beam.host.take()); // free the network ports before the new copy starts
            crate::updater::relaunch(&path);
            event_loop.exit();
            return;
        }
        // AirDrop goes back on when streaming stops, even if Beam's window
        // isn't being drawn (hosting from the background), so check now and then.
        self.beam.poll_airdrop();
        // While streaming, wake at least once a second for the log summary; a
        // longer gap means the window thread was stuck.
        let streaming = self.log_stream();
        let now = Instant::now();
        if streaming
            && let Some(last) = self.last_round
            && now - last > Duration::from_millis(2500)
        {
            log::warn!("the window thread didn't run for {:.1} s", (now - last).as_secs_f64());
        }
        self.last_round = streaming.then_some(now);
        let check_at = if streaming {
            Some(now + Duration::from_secs(1))
        } else if self.beam.airdrop.engaged() {
            Some(now + Duration::from_secs(2))
        } else {
            None
        };
        let repaint = match self.next_repaint {
            Some(t) if t <= Instant::now() => {
                self.next_repaint = None;
                self.request_redraw();
                None
            }
            other => other,
        };
        let wake = match (repaint, check_at) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        event_loop.set_control_flow(wake.map_or(ControlFlow::Wait, ControlFlow::WaitUntil));
    }
}
