//! Hand-packed UDP media packets. All integers are little-endian.

use crate::GamepadState;

/// Largest video payload per datagram. Keeps packets well under a 1500-byte MTU
/// even with VPN / PPPoE overhead. Even, as Reed-Solomon shards must be.
pub const MAX_VIDEO_PAYLOAD: usize = 1200;
pub const VIDEO_HEADER_LEN: usize = 20;
pub const AUDIO_HEADER_LEN: usize = 6;

/// Big enough for any packet either side sends.
pub const MAX_DATAGRAM: usize = 2048;

mod kind {
    pub const VIDEO: u8 = 1;
    pub const AUDIO: u8 = 2;
    pub const HELLO_ACK: u8 = 3;
    pub const CLIENT_HELLO: u8 = 10;
    pub const GAMEPAD: u8 = 11;
    pub const MOUSE_MOVE: u8 = 12;
}

pub const VIDEO_FLAG_KEYFRAME: u8 = 1;

/// Packets sent from host to client.
#[derive(Debug)]
pub enum HostPacket<'a> {
    /// One shard of a frame: shards `0..data` carry the frame, `data..data+parity`
    /// are Reed-Solomon repair shards (see [`crate::fec`]).
    /// `capture_us`: when the host captured the frame (µs since the session began,
    /// wrapping), which lets the client tell host delays from network delays.
    Video { flags: u8, frame_id: u32, frame_len: u32, index: u16, data: u16, parity: u16, capture_us: u32, payload: &'a [u8] },
    /// Interleaved signed 16-bit PCM.
    Audio { channels: u8, seq: u32, pcm: &'a [u8] },
    HelloAck { session_id: u64 },
}

/// Packets sent from client to host. Each carries the session id as a capability token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientPacket {
    Hello { session_id: u64 },
    Gamepad { session_id: u64, seq: u32, pad: u8, connected: bool, state: GamepadState },
    MouseMove { session_id: u64, dx: i16, dy: i16 },
}

impl ClientPacket {
    pub fn session_id(&self) -> u64 {
        match *self {
            ClientPacket::Hello { session_id }
            | ClientPacket::Gamepad { session_id, .. }
            | ClientPacket::MouseMove { session_id, .. } => session_id,
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn write_video_header(
    out: &mut [u8],
    flags: u8,
    frame_id: u32,
    frame_len: u32,
    index: u16,
    data: u16,
    parity: u16,
    capture_us: u32,
) {
    out[0] = kind::VIDEO;
    out[1] = flags;
    out[2..6].copy_from_slice(&frame_id.to_le_bytes());
    out[6..10].copy_from_slice(&frame_len.to_le_bytes());
    out[10..12].copy_from_slice(&index.to_le_bytes());
    out[12..14].copy_from_slice(&data.to_le_bytes());
    out[14..16].copy_from_slice(&parity.to_le_bytes());
    out[16..20].copy_from_slice(&capture_us.to_le_bytes());
}

pub fn write_audio_header(out: &mut [u8], channels: u8, seq: u32) {
    out[0] = kind::AUDIO;
    out[1] = channels;
    out[2..6].copy_from_slice(&seq.to_le_bytes());
}

pub fn encode_hello_ack(session_id: u64) -> [u8; 9] {
    let mut b = [0u8; 9];
    b[0] = kind::HELLO_ACK;
    b[1..9].copy_from_slice(&session_id.to_le_bytes());
    b
}

pub fn parse_host_packet(buf: &[u8]) -> Option<HostPacket<'_>> {
    match *buf.first()? {
        kind::VIDEO if buf.len() >= VIDEO_HEADER_LEN => Some(HostPacket::Video {
            flags: buf[1],
            frame_id: u32::from_le_bytes(buf[2..6].try_into().ok()?),
            frame_len: u32::from_le_bytes(buf[6..10].try_into().ok()?),
            index: u16::from_le_bytes(buf[10..12].try_into().ok()?),
            data: u16::from_le_bytes(buf[12..14].try_into().ok()?),
            parity: u16::from_le_bytes(buf[14..16].try_into().ok()?),
            capture_us: u32::from_le_bytes(buf[16..20].try_into().ok()?),
            payload: &buf[VIDEO_HEADER_LEN..],
        }),
        kind::AUDIO if buf.len() >= AUDIO_HEADER_LEN => Some(HostPacket::Audio {
            channels: buf[1],
            seq: u32::from_le_bytes(buf[2..6].try_into().ok()?),
            pcm: &buf[AUDIO_HEADER_LEN..],
        }),
        kind::HELLO_ACK if buf.len() >= 9 => {
            Some(HostPacket::HelloAck { session_id: u64::from_le_bytes(buf[1..9].try_into().ok()?) })
        }
        _ => None,
    }
}

impl ClientPacket {
    pub fn encode(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(32);
        match *self {
            ClientPacket::Hello { session_id } => {
                b.push(kind::CLIENT_HELLO);
                b.extend_from_slice(&session_id.to_le_bytes());
            }
            ClientPacket::Gamepad { session_id, seq, pad, connected, state } => {
                b.push(kind::GAMEPAD);
                b.extend_from_slice(&session_id.to_le_bytes());
                b.extend_from_slice(&seq.to_le_bytes());
                b.push(pad);
                b.push(connected as u8);
                b.extend_from_slice(&state.buttons.to_le_bytes());
                b.push(state.left_trigger);
                b.push(state.right_trigger);
                for v in [state.thumb_lx, state.thumb_ly, state.thumb_rx, state.thumb_ry] {
                    b.extend_from_slice(&v.to_le_bytes());
                }
            }
            ClientPacket::MouseMove { session_id, dx, dy } => {
                b.push(kind::MOUSE_MOVE);
                b.extend_from_slice(&session_id.to_le_bytes());
                b.extend_from_slice(&dx.to_le_bytes());
                b.extend_from_slice(&dy.to_le_bytes());
            }
        }
        b
    }

    pub fn parse(buf: &[u8]) -> Option<ClientPacket> {
        let k = *buf.first()?;
        let session_id = u64::from_le_bytes(buf.get(1..9)?.try_into().ok()?);
        let i16_at = |o: usize| -> Option<i16> { Some(i16::from_le_bytes(buf.get(o..o + 2)?.try_into().ok()?)) };
        match k {
            kind::CLIENT_HELLO => Some(ClientPacket::Hello { session_id }),
            kind::GAMEPAD => {
                let seq = u32::from_le_bytes(buf.get(9..13)?.try_into().ok()?);
                let pad = *buf.get(13)?;
                let connected = *buf.get(14)? != 0;
                let state = GamepadState {
                    buttons: u16::from_le_bytes(buf.get(15..17)?.try_into().ok()?),
                    left_trigger: *buf.get(17)?,
                    right_trigger: *buf.get(18)?,
                    thumb_lx: i16_at(19)?,
                    thumb_ly: i16_at(21)?,
                    thumb_rx: i16_at(23)?,
                    thumb_ry: i16_at(25)?,
                };
                Some(ClientPacket::Gamepad { session_id, seq, pad, connected, state })
            }
            kind::MOUSE_MOVE => Some(ClientPacket::MouseMove { session_id, dx: i16_at(9)?, dy: i16_at(11)? }),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gamepad_roundtrip() {
        let p = ClientPacket::Gamepad {
            session_id: 0xDEAD_BEEF_1234,
            seq: 7,
            pad: 2,
            connected: true,
            state: GamepadState {
                buttons: 0x1234,
                left_trigger: 10,
                right_trigger: 255,
                thumb_lx: -32768,
                thumb_ly: 32767,
                thumb_rx: -1,
                thumb_ry: 5,
            },
        };
        assert_eq!(ClientPacket::parse(&p.encode()), Some(p));
    }

    #[test]
    fn video_header_roundtrip() {
        let mut buf = vec![0u8; VIDEO_HEADER_LEN + 4];
        write_video_header(&mut buf, VIDEO_FLAG_KEYFRAME, 99, 70_000, 3, 59, 12, 123_456);
        buf[VIDEO_HEADER_LEN..].copy_from_slice(&[1, 2, 3, 4]);
        match parse_host_packet(&buf) {
            Some(HostPacket::Video { flags, frame_id, frame_len, index, data, parity, capture_us, payload }) => {
                assert_eq!((flags, frame_id, frame_len, index, data, parity, capture_us), (1, 99, 70_000, 3, 59, 12, 123_456));
                assert_eq!(payload, &[1u8, 2, 3, 4][..]);
            }
            other => panic!("unexpected {other:?}"),
        }
    }
}
