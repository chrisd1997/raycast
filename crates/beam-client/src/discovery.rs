//! Finds Beam hosts on the local network by UDP broadcast.

use beam_proto::*;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const QUERY_EVERY: Duration = Duration::from_secs(2);
const FORGET_AFTER: Duration = Duration::from_secs(7);

#[derive(Debug, Clone)]
pub struct DiscoveredHost {
    pub addr: SocketAddr,
    pub info: DiscoveryReply,
    pub last_seen: Instant,
}

pub struct Discovery {
    hosts: Arc<Mutex<HashMap<u64, DiscoveredHost>>>,
    stop: Arc<AtomicBool>,
}

impl Discovery {
    /// Starts searching. `on_change` is called whenever the list changes.
    pub fn start(on_change: impl Fn() + Send + 'static) -> Discovery {
        let hosts = Arc::new(Mutex::new(HashMap::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (h, s) = (hosts.clone(), stop.clone());
        let _ = std::thread::Builder::new().name("beam-discovery".into()).spawn(move || {
            if let Err(e) = run(&h, &s, &on_change) {
                log::warn!("LAN discovery stopped: {e}");
            }
        });
        Discovery { hosts, stop }
    }

    /// Hosts seen recently, sorted by name.
    pub fn hosts(&self) -> Vec<DiscoveredHost> {
        let mut v: Vec<_> = self.hosts.lock().unwrap().values().cloned().collect();
        v.sort_by(|a, b| a.info.name.to_lowercase().cmp(&b.info.name.to_lowercase()));
        v
    }
}

impl Drop for Discovery {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn broadcast_targets() -> Vec<SocketAddr> {
    let mut targets = vec![
        SocketAddr::from((Ipv4Addr::BROADCAST, DISCOVERY_PORT)),
        // Finds a host running on this same computer.
        SocketAddr::from((Ipv4Addr::LOCALHOST, DISCOVERY_PORT)),
    ];
    // Directed broadcasts reach every adapter, not only the default route's.
    if let Ok(ifaces) = if_addrs::get_if_addrs() {
        for iface in ifaces {
            if let if_addrs::IfAddr::V4(v4) = iface.addr
                && let Some(b) = v4.broadcast
                    && !v4.ip.is_loopback() {
                        targets.push(SocketAddr::from((b, DISCOVERY_PORT)));
                    }
        }
    }
    targets.dedup();
    targets
}

fn run(hosts: &Mutex<HashMap<u64, DiscoveredHost>>, stop: &AtomicBool, on_change: &dyn Fn()) -> std::io::Result<()> {
    let socket = UdpSocket::bind(("0.0.0.0", 0))?;
    socket.set_broadcast(true)?;
    socket.set_read_timeout(Some(Duration::from_millis(200)))?;
    let mut last_query: Option<Instant> = None;
    let mut buf = [0u8; 2048];
    while !stop.load(Ordering::Relaxed) {
        if last_query.is_none_or(|t| t.elapsed() >= QUERY_EVERY) {
            for target in broadcast_targets() {
                let _ = socket.send_to(DISCOVERY_QUERY, target);
            }
            last_query = Some(Instant::now());
            let before = hosts.lock().unwrap().len();
            hosts.lock().unwrap().retain(|_, h| h.last_seen.elapsed() < FORGET_AFTER);
            if hosts.lock().unwrap().len() != before {
                on_change();
            }
        }
        let Ok((len, from)) = socket.recv_from(&mut buf) else { continue };
        let Some(info) = decode_discovery_reply(&buf[..len]) else { continue };
        let mut ip = from.ip();
        // Prefer a LAN address over loopback for a host on this machine, so the
        // card shows something meaningful; both work for connecting.
        if let IpAddr::V4(v4) = ip
            && v4.is_unspecified() {
                ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
            }
        let host = DiscoveredHost { addr: SocketAddr::new(ip, info.control_port), info, last_seen: Instant::now() };
        let mut map = hosts.lock().unwrap();
        let changed = match map.get(&host.info.host_id) {
            Some(old) => old.info.name != host.info.name || old.info.busy_with != host.info.busy_with,
            None => true,
        };
        // Keep the first address we heard from (a LAN IP beats loopback if both answer).
        let addr = match map.get(&host.info.host_id) {
            Some(old) if !old.addr.ip().is_loopback() => old.addr,
            _ => host.addr,
        };
        map.insert(host.info.host_id, DiscoveredHost { addr, ..host });
        drop(map);
        if changed {
            on_change();
        }
    }
    Ok(())
}

/// This computer's LAN IPv4 addresses, for showing to the user.
pub fn local_addresses() -> Vec<Ipv4Addr> {
    let mut out: Vec<Ipv4Addr> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|i| !is_virtual_adapter(&i.name))
        .filter_map(|i| match i.addr {
            if_addrs::IfAddr::V4(v4) if !v4.ip.is_loopback() && !v4.ip.is_link_local() => Some(v4.ip),
            _ => None,
        })
        .collect();
    // Typical home networks first.
    out.sort_by_key(|ip| !ip.is_private());
    out.dedup();
    out.truncate(2);
    out
}

/// Adapters created by VM and container software; their addresses aren't
/// reachable from other computers, so don't show them.
fn is_virtual_adapter(name: &str) -> bool {
    let n = name.to_lowercase();
    ["vmware", "virtualbox", "vethernet", "hyper-v", "wsl", "docker", "vmnet", "vboxnet", "utun", "bridge"]
        .iter()
        .any(|v| n.contains(v))
}
