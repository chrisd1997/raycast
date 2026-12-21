//! Wire protocol shared by the Beam host and client.
//!
//! Beam uses three channels:
//!
//! * **Control (TCP)** – handshake, PIN check, keyframe requests, reliable input
//!   (keys, mouse buttons, wheel), rumble and keep-alive. Messages are
//!   length-prefixed [`postcard`] frames, see [`write_msg`] / [`read_msg`].
//! * **Media (UDP)** – video fragments and PCM audio from host to client, and
//!   loss-tolerant input (mouse motion, controller snapshots) from client to host.
//!   These packets are hand-packed for speed, see [`udp`].
//! * **Discovery (UDP broadcast)** – lets clients find hosts on the LAN.

use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};

pub mod fec;
pub mod qos;
pub mod udp;

/// Bumped whenever the wire format changes incompatibly.
pub const PROTOCOL_VERSION: u32 = 5;

/// TCP control port on the host. The host's media UDP socket uses the same number.
pub const CONTROL_PORT: u16 = 47900;
pub const MEDIA_PORT: u16 = 47900;
/// UDP port hosts listen on for discovery broadcasts.
pub const DISCOVERY_PORT: u16 = 47901;

/// Largest control message we accept, to bound allocations from a bad peer.
pub const MAX_CONTROL_MSG: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Platform {
    Windows,
    MacOs,
    Linux,
    Other,
}

impl Platform {
    pub fn current() -> Self {
        if cfg!(windows) {
            Platform::Windows
        } else if cfg!(target_os = "macos") {
            Platform::MacOs
        } else if cfg!(target_os = "linux") {
            Platform::Linux
        } else {
            Platform::Other
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Platform::Windows => "Windows",
            Platform::MacOs => "macOS",
            Platform::Linux => "Linux",
            Platform::Other => "Computer",
        }
    }
}

// ---------------------------------------------------------------------------
// Control channel
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hello {
    pub version: u32,
    pub client_name: String,
    pub pin: String,
    /// Largest picture the client wants; the host scales down to fit (keeping aspect).
    pub max_width: u32,
    pub max_height: u32,
    pub fps: u32,
    /// 0 lets the host pick a bitrate for the stream's resolution and frame rate.
    pub bitrate_kbps: u32,
    pub audio: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ClientMsg {
    Hello(Hello),
    /// The client lost video data and needs an IDR frame to resume decoding.
    RequestKeyframe,
    Input(ReliableInput),
    Ping { client_time_us: u64 },
    Goodbye,
    /// The viewer is sending its log to Beam's developer (the "Share logs"
    /// button) and asks the host to send its own under the same reference,
    /// so both sides of a problem are filed together. Protocol 5 on.
    ShareLogs { reference: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Welcome {
    pub host_name: String,
    /// Same id the host advertises in discovery, so clients can remember it.
    pub host_id: u64,
    pub host_platform: Platform,
    /// Random token the client must put in every UDP packet it sends.
    pub session_id: u64,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Bitrate the host is encoding at.
    pub bitrate_kbps: u32,
    pub audio_sample_rate: u32,
    pub audio_channels: u16,
    /// False when the host cannot create virtual controllers (no driver, or macOS).
    pub gamepads_supported: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RejectReason {
    WrongPin,
    TooManyAttempts,
    Busy,
    VersionMismatch,
    HostError,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum HostMsg {
    Welcome(Welcome),
    Rejected { reason: RejectReason, message: String },
    Pong { client_time_us: u64 },
    /// Controller vibration requested by the game. Motor strengths are 0–255.
    Rumble { pad: u8, large: u8, small: u8 },
    Goodbye { message: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

/// Input that must not be lost (a dropped key-up means a stuck key).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReliableInput {
    /// `scancode` is a PC/AT "set 1" scan code; extended keys carry `0xE0` in the high byte.
    Key { scancode: u16, down: bool },
    MouseButton { button: MouseButton, down: bool },
    /// Wheel motion in Windows units (120 = one notch).
    Wheel { dx: i32, dy: i32 },
    /// Release every key and button the client may be holding (focus lost, disconnect).
    ReleaseAll,
}

/// Writes one length-prefixed control message.
pub fn write_msg<W: Write, T: Serialize>(w: &mut W, msg: &T) -> io::Result<()> {
    let body = postcard::to_allocvec(msg).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let mut frame = Vec::with_capacity(4 + body.len());
    frame.extend_from_slice(&(body.len() as u32).to_le_bytes());
    frame.extend_from_slice(&body);
    w.write_all(&frame)?;
    w.flush()
}

/// Reads one length-prefixed control message.
pub fn read_msg<R: Read, T: for<'de> Deserialize<'de>>(r: &mut R) -> io::Result<T> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_CONTROL_MSG {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "control message too large"));
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body)?;
    postcard::from_bytes(&body).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

// ---------------------------------------------------------------------------
// Discovery
// ---------------------------------------------------------------------------

/// Sent by clients (broadcast) to find hosts.
pub const DISCOVERY_QUERY: &[u8; 8] = b"BEAM?v1\0";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveryReply {
    pub version: u32,
    pub host_id: u64,
    pub name: String,
    pub platform: Platform,
    pub control_port: u16,
    /// Name of the client currently streaming, if any.
    pub busy_with: Option<String>,
}

pub const DISCOVERY_REPLY_MAGIC: &[u8; 4] = b"BEAM";

pub fn encode_discovery_reply(reply: &DiscoveryReply) -> Vec<u8> {
    let mut out = DISCOVERY_REPLY_MAGIC.to_vec();
    out.extend(postcard::to_allocvec(reply).unwrap_or_default());
    out
}

pub fn decode_discovery_reply(buf: &[u8]) -> Option<DiscoveryReply> {
    let body = buf.strip_prefix(DISCOVERY_REPLY_MAGIC.as_slice())?;
    postcard::from_bytes(body).ok()
}

// ---------------------------------------------------------------------------
// Controllers
// ---------------------------------------------------------------------------

/// Controller state in XInput layout, which every PC game understands.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GamepadState {
    pub buttons: u16,
    pub left_trigger: u8,
    pub right_trigger: u8,
    pub thumb_lx: i16,
    pub thumb_ly: i16,
    pub thumb_rx: i16,
    pub thumb_ry: i16,
}

/// XInput button bits.
pub mod buttons {
    pub const DPAD_UP: u16 = 0x0001;
    pub const DPAD_DOWN: u16 = 0x0002;
    pub const DPAD_LEFT: u16 = 0x0004;
    pub const DPAD_RIGHT: u16 = 0x0008;
    pub const START: u16 = 0x0010;
    pub const BACK: u16 = 0x0020;
    pub const LEFT_THUMB: u16 = 0x0040;
    pub const RIGHT_THUMB: u16 = 0x0080;
    pub const LEFT_SHOULDER: u16 = 0x0100;
    pub const RIGHT_SHOULDER: u16 = 0x0200;
    pub const GUIDE: u16 = 0x0400;
    pub const A: u16 = 0x1000;
    pub const B: u16 = 0x2000;
    pub const X: u16 = 0x4000;
    pub const Y: u16 = 0x8000;
}

/// Maximum number of controllers forwarded per session (XInput's limit).
pub const MAX_GAMEPADS: u8 = 4;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_roundtrip() {
        let mut buf = Vec::new();
        let msg = ClientMsg::Input(ReliableInput::Key { scancode: 0xE04B, down: true });
        write_msg(&mut buf, &msg).unwrap();
        let back: ClientMsg = read_msg(&mut buf.as_slice()).unwrap();
        assert!(matches!(back, ClientMsg::Input(ReliableInput::Key { scancode: 0xE04B, down: true })));
    }

    #[test]
    fn discovery_roundtrip() {
        let reply = DiscoveryReply {
            version: PROTOCOL_VERSION,
            host_id: 42,
            name: "Desk".into(),
            platform: Platform::Windows,
            control_port: CONTROL_PORT,
            busy_with: None,
        };
        let back = decode_discovery_reply(&encode_discovery_reply(&reply)).unwrap();
        assert_eq!(back.host_id, 42);
        assert_eq!(back.name, "Desk");
    }
}
