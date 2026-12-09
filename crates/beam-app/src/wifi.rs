//! Wi-Fi stutter from AirDrop on a Mac.
//!
//! About once a second a Mac's Wi-Fi briefly leaves the network's channel to
//! look for nearby Apple devices. That link is AWDL, used by AirDrop, Handoff,
//! Sidecar and Universal Control. Packets wait at the router in the meantime,
//! so a stream stutters at a steady rhythm. Labelling Beam's traffic as
//! real-time doesn't stop this (tested in 0.4.1). Taking the `awdl0`
//! interface down does.
//!
//! This module spots the pattern. When the user asks, it takes AWDL down for
//! the length of a stream: macOS asks for their password once. A small root
//! shell loop keeps AWDL down, because macOS brings it back. The loop turns
//! AWDL back on when the stream ends, which Beam signals by deleting a flag
//! file, or when Beam quits.

use std::collections::VecDeque;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How far back the stutter check looks, the least history it needs, and in
/// how many of those seconds a network hitch must happen to look like AWDL.
/// AWDL's rhythm is steady (every second or two); a busy network's hitches
/// are occasional, and a stream's first seconds can have a burst.
const WINDOW: Duration = Duration::from_secs(20);
const MIN_SPAN: Duration = Duration::from_secs(19);
const MIN_SECONDS: usize = 8;

/// Spots network hitches at a steady rhythm in a running count.
#[derive(Default)]
pub struct StutterWatch {
    samples: VecDeque<(Instant, u32)>,
    seen: bool,
}

impl StutterWatch {
    /// Feeds the running count of network hitches; returns true the first
    /// time they come steadily enough to look like AWDL.
    pub fn update(&mut self, now: Instant, hitches: u32) -> bool {
        if self.seen || self.samples.back().is_some_and(|&(t, _)| now.duration_since(t) < Duration::from_secs(1)) {
            return false;
        }
        self.samples.push_back((now, hitches));
        while self.samples.front().is_some_and(|&(t, _)| now.duration_since(t) > WINDOW) {
            self.samples.pop_front();
        }
        let span = now.duration_since(self.samples[0].0);
        let seconds_with_hitches = self.samples.iter().zip(self.samples.iter().skip(1)).filter(|(a, b)| b.1 > a.1).count();
        self.seen = span >= MIN_SPAN && seconds_with_hitches >= MIN_SECONDS;
        self.seen
    }

    pub fn seen(&self) -> bool {
        self.seen
    }
}

/// Whether AWDL could be making a stream with `peer` stutter: AWDL is on and
/// this Mac reaches `peer` over Wi-Fi. Always false on other systems.
pub fn awdl_risk(peer: IpAddr) -> bool {
    #[cfg(target_os = "macos")]
    {
        static CACHE: Mutex<Option<(Instant, IpAddr, bool)>> = Mutex::new(None);
        let mut cache = CACHE.lock().unwrap();
        if let Some((at, ip, risk)) = *cache
            && ip == peer
            && at.elapsed() < Duration::from_secs(2)
        {
            return risk;
        }
        let risk = mac::interface_up("awdl0") == Some(true) && mac::via_wifi(peer);
        *cache = Some((Instant::now(), peer, risk));
        risk
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = peer;
        false
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pause {
    Off,
    /// macOS is asking for the user's password.
    Asking,
    On,
    Failed(String),
}

/// Pauses AirDrop (AWDL) while streaming. Dropping it turns AirDrop back on.
pub struct AirDropPause {
    inner: Arc<Mutex<Inner>>,
}

struct Inner {
    state: Pause,
    /// While this file exists the root loop keeps AWDL down.
    flag: Option<PathBuf>,
}

impl AirDropPause {
    pub fn new() -> Self {
        AirDropPause { inner: Arc::new(Mutex::new(Inner { state: Pause::Off, flag: None })) }
    }

    pub fn state(&self) -> Pause {
        self.inner.lock().unwrap().state.clone()
    }

    /// Asking for the password, or paused.
    pub fn engaged(&self) -> bool {
        matches!(self.state(), Pause::Asking | Pause::On)
    }

    /// Asks macOS for the user's password and pauses AirDrop until [`resume`].
    /// `wake` is called when the outcome is known.
    ///
    /// [`resume`]: Self::resume
    pub fn pause(&self, wake: impl Fn() + Send + 'static) {
        let flag = std::env::temp_dir().join(format!("beam-airdrop-paused-{}", std::process::id()));
        {
            let mut inner = self.inner.lock().unwrap();
            if matches!(inner.state, Pause::Asking | Pause::On) {
                return;
            }
            if let Err(e) = std::fs::write(&flag, b"") {
                inner.state = Pause::Failed(format!("can't write {}: {e}", flag.display()));
                return;
            }
            inner.state = Pause::Asking;
            inner.flag = Some(flag.clone());
        }
        let inner = self.inner.clone();
        std::thread::spawn(move || {
            let result = run_pause(&flag);
            let mut i = inner.lock().unwrap();
            // Unless the stream ended while macOS was asking (then the loop
            // finds no flag and turns AirDrop straight back on).
            if i.flag.as_ref() == Some(&flag) {
                match result {
                    Ok(()) => {
                        log::info!("AirDrop paused while streaming");
                        i.state = Pause::On;
                    }
                    Err(reason) => {
                        let _ = std::fs::remove_file(&flag);
                        i.flag = None;
                        i.state = reason.map_or(Pause::Off, Pause::Failed);
                    }
                }
            }
            drop(i);
            wake();
        });
    }

    /// Turns AirDrop back on (within half a second).
    pub fn resume(&self) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(flag) = inner.flag.take() {
            let _ = std::fs::remove_file(flag);
            log::info!("AirDrop: turning back on");
        }
        inner.state = Pause::Off;
    }
}

impl Drop for AirDropPause {
    fn drop(&mut self) {
        self.resume();
    }
}

/// Shell commands, run as root, that take AWDL down and keep it down while
/// process `pid` runs and `flag` exists, then bring it back up. The loop
/// checks twice a second because macOS turns AWDL back on by itself.
fn pause_script(ifconfig: &str, pid: u32, flag: &str) -> String {
    format!(
        "{ifconfig} awdl0 down || exit 1; \
         (while kill -0 {pid} 2>/dev/null && [ -e '{flag}' ]; do \
         case $({ifconfig} awdl0 2>/dev/null) in *'<UP'*) {ifconfig} awdl0 down;; esac; \
         sleep 0.5; done; {ifconfig} awdl0 up) >/dev/null 2>&1 &"
    )
}

/// `Err(None)`: the user cancelled the password prompt.
fn run_pause(flag: &std::path::Path) -> Result<(), Option<String>> {
    let flag = flag.to_str().filter(|f| !f.contains('\'')).ok_or_else(|| Some("unusual temporary folder name".to_string()))?;
    let script = pause_script("/sbin/ifconfig", std::process::id(), flag);
    #[cfg(target_os = "macos")]
    {
        // Escape for an AppleScript string literal.
        let quoted = script.replace('\\', "\\\\").replace('"', "\\\"");
        let apple = format!(
            "do shell script \"{quoted}\" with prompt \"Beam wants to pause AirDrop while you stream, to stop Wi-Fi stutter.\" with administrator privileges"
        );
        match std::process::Command::new("/usr/bin/osascript").arg("-e").arg(&apple).output() {
            Ok(o) if o.status.success() => Ok(()),
            Ok(o) => {
                let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
                if err.contains("-128") {
                    Err(None)
                } else {
                    log::warn!("pausing AirDrop failed: {err}");
                    Err(Some(err))
                }
            }
            Err(e) => Err(Some(format!("osascript: {e}"))),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = script;
        Err(Some("only on macOS".into()))
    }
}

/// Wi-Fi interface names from `networksetup -listallhardwareports`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn parse_hardware_ports(text: &str) -> Vec<String> {
    let mut devices = Vec::new();
    let mut wifi = false;
    for line in text.lines() {
        if let Some(port) = line.strip_prefix("Hardware Port: ") {
            wifi = matches!(port.trim(), "Wi-Fi" | "AirPort");
        } else if let Some(device) = line.strip_prefix("Device: ")
            && wifi
        {
            devices.push(device.trim().to_string());
            wifi = false;
        }
    }
    devices
}

#[cfg(target_os = "macos")]
mod mac {
    use std::ffi::CStr;
    use std::net::{IpAddr, Ipv4Addr, UdpSocket};
    use std::sync::OnceLock;

    /// Whether interface `name` is up, or None if there's no such interface.
    pub fn interface_up(name: &str) -> Option<bool> {
        let mut found = None;
        each_interface(|ifa| {
            if found.is_none() && ifa_name(ifa) == Some(name) {
                found = Some(ifa.ifa_flags & libc::IFF_UP as u32 != 0);
            }
        });
        found
    }

    /// Whether traffic to `peer` leaves through a Wi-Fi interface.
    pub fn via_wifi(peer: IpAddr) -> bool {
        // Connecting a UDP socket picks the route without sending anything.
        let local = UdpSocket::bind("0.0.0.0:0").and_then(|s| {
            s.connect((peer, 9))?;
            s.local_addr()
        });
        let Ok(std::net::SocketAddr::V4(local)) = local else { return false };
        let Some(interface) = interface_with(*local.ip()) else { return false };
        let wifi = wifi_devices();
        // If the Wi-Fi interfaces can't be listed, assume Wi-Fi: AWDL is on.
        wifi.is_empty() || wifi.contains(&interface)
    }

    fn interface_with(ip: Ipv4Addr) -> Option<String> {
        let mut found = None;
        each_interface(|ifa| {
            if found.is_some() || ifa.ifa_addr.is_null() {
                return;
            }
            // SAFETY: getifaddrs gives valid sockaddrs; AF_INET ones are sockaddr_in.
            unsafe {
                if (*ifa.ifa_addr).sa_family as i32 == libc::AF_INET {
                    let sin = &*(ifa.ifa_addr as *const libc::sockaddr_in);
                    if Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)) == ip {
                        found = ifa_name(ifa).map(str::to_string);
                    }
                }
            }
        });
        found
    }

    /// Wi-Fi interface names (usually just "en0"), from `networksetup`.
    fn wifi_devices() -> &'static [String] {
        static DEVICES: OnceLock<Vec<String>> = OnceLock::new();
        DEVICES.get_or_init(|| {
            let Ok(out) = std::process::Command::new("/usr/sbin/networksetup").arg("-listallhardwareports").output() else {
                return Vec::new();
            };
            super::parse_hardware_ports(&String::from_utf8_lossy(&out.stdout))
        })
    }

    fn ifa_name(ifa: &libc::ifaddrs) -> Option<&str> {
        if ifa.ifa_name.is_null() {
            return None;
        }
        // SAFETY: a NUL-terminated name that lives as long as the list.
        unsafe { CStr::from_ptr(ifa.ifa_name) }.to_str().ok()
    }

    fn each_interface(mut f: impl FnMut(&libc::ifaddrs)) {
        let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
        // SAFETY: the list is walked while valid and freed once.
        unsafe {
            if libc::getifaddrs(&mut list) != 0 {
                return;
            }
            let mut p = list;
            while !p.is_null() {
                f(&*p);
                p = (*p).ifa_next;
            }
            libc::freeifaddrs(list);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steady_hitches_are_spotted() {
        let start = Instant::now();
        let mut watch = StutterWatch::default();
        let mut fired = None;
        for s in 0..40u64 {
            // A network hitch or two every second, like AWDL.
            if watch.update(start + Duration::from_secs(s), s as u32 * 2) {
                fired = Some(s);
            }
        }
        assert_eq!(fired, Some(19));
        assert!(watch.seen());
    }

    #[test]
    fn occasional_hitches_are_not() {
        let start = Instant::now();
        let mut watch = StutterWatch::default();
        for s in 0..120u64 {
            // One every five seconds: a busy network, not AWDL.
            assert!(!watch.update(start + Duration::from_secs(s), (s / 5) as u32));
        }
        // Neither does a burst when the stream starts.
        let mut watch = StutterWatch::default();
        for s in 0..60u64 {
            let count = if s < 3 { s as u32 * 4 } else { 12 };
            assert!(!watch.update(start + Duration::from_secs(s), count));
        }
    }

    #[test]
    fn samples_once_a_second() {
        let start = Instant::now();
        let mut watch = StutterWatch::default();
        // Many calls per second (one per drawn frame) keep one sample each.
        for ms in (0..10_000u64).step_by(16) {
            watch.update(start + Duration::from_millis(ms), 0);
        }
        assert!(watch.samples.len() <= 11);
    }

    #[test]
    fn script_takes_awdl_down_then_restores_it() {
        let s = pause_script("/sbin/ifconfig", 4242, "/tmp/flag");
        assert!(s.starts_with("/sbin/ifconfig awdl0 down || exit 1;"));
        assert!(s.contains("kill -0 4242") && s.contains("[ -e '/tmp/flag' ]"));
        assert!(s.ends_with("/sbin/ifconfig awdl0 up) >/dev/null 2>&1 &"));
        // Nothing AppleScript would need escaped.
        assert!(!s.contains('"') && !s.contains('\\'));
    }

    #[test]
    fn finds_wifi_devices() {
        let text = "\nHardware Port: Ethernet\nDevice: en1\nEthernet Address: aa\n\nHardware Port: Wi-Fi\nDevice: en0\nEthernet Address: bb\n";
        assert_eq!(parse_hardware_ports(text), vec!["en0".to_string()]);
    }
}
