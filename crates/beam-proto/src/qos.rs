//! Tells the OS what kind of traffic a socket carries.
//!
//! On macOS this sets the socket's *network service type*, which picks the
//! Wi-Fi priority (WMM access category) and tells the networking stack that a
//! latency-sensitive flow is running. Values and meanings are from Apple's
//! `<sys/socket.h>`. Elsewhere it does nothing.
//!
//! Set `BEAM_NO_QOS=1` to leave sockets unmarked (to compare with and without).

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Traffic {
    /// The stream itself: low delay tolerance, a packet burst every frame,
    /// variable size (Apple: "Interactive Video", e.g. video calls).
    InteractiveVideo,
    /// Control and input: low delay and loss tolerance, short bursts
    /// (Apple: "Signaling").
    Signaling,
}

#[cfg(target_os = "macos")]
pub fn mark(socket: &impl std::os::fd::AsRawFd, traffic: Traffic, what: &str) {
    const SO_NET_SERVICE_TYPE: libc::c_int = 0x1116;
    const NET_SERVICE_TYPE_SIG: libc::c_int = 2;
    const NET_SERVICE_TYPE_VI: libc::c_int = 3;
    if std::env::var_os("BEAM_NO_QOS").is_some() {
        log::info!("{what}: left unmarked (BEAM_NO_QOS is set)");
        return;
    }
    let value: libc::c_int = match traffic {
        Traffic::InteractiveVideo => NET_SERVICE_TYPE_VI,
        Traffic::Signaling => NET_SERVICE_TYPE_SIG,
    };
    let rc = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            SO_NET_SERVICE_TYPE,
            (&raw const value).cast(),
            std::mem::size_of_val(&value) as libc::socklen_t,
        )
    };
    if rc == 0 {
        log::info!("{what}: marked as {traffic:?} traffic");
    } else {
        log::warn!("{what}: couldn't set the network service type: {}", std::io::Error::last_os_error());
    }
}

#[cfg(not(target_os = "macos"))]
pub fn mark<S>(_socket: &S, _traffic: Traffic, _what: &str) {}
