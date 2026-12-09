//! Video: reassembles UDP shards into frames and decodes them.
//!
//! Each frame arrives as data shards plus Reed-Solomon repair shards; any
//! `data` of them rebuild the frame, so occasional packet loss is invisible.
//! Frames are decoded strictly in order. If one is still unrecoverable, every
//! later P-frame would decode with corruption, so we drop them and ask the
//! host for a keyframe instead.

use crate::timing::FrameTiming;
use beam_proto::fec;
use beam_proto::udp::MAX_VIDEO_PAYLOAD;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// How long a newer frame may wait for an older, incomplete one before we call it lost.
const REORDER_GRACE: Duration = Duration::from_millis(25);
/// How often to repeat a keyframe request while waiting for one.
const KEYFRAME_RETRY: Duration = Duration::from_millis(400);
/// Partial frames older than this are discarded.
const MAX_AGE: Duration = Duration::from_secs(2);

pub struct EncodedFrame {
    pub id: u32,
    pub keyframe: bool,
    pub data: Vec<u8>,
    pub timing: FrameTiming,
}

/// One received video packet.
pub struct Shard<'a> {
    pub frame_id: u32,
    pub frame_len: u32,
    pub index: u16,
    pub data: u16,
    pub parity: u16,
    pub capture_us: u32,
    pub keyframe: bool,
    pub payload: &'a [u8],
}

struct Partial {
    frame_len: usize,
    data: u16,
    parity: u16,
    shard_len: usize,
    /// Which of the `data + parity` shards arrived.
    have: Vec<bool>,
    /// Data shards, back to back.
    buf: Vec<u8>,
    repair: Vec<Option<Vec<u8>>>,
    data_received: u16,
    parity_received: u16,
    keyframe: bool,
    capture_us: u32,
    first_seen: Instant,
    completed_at: Option<Instant>,
}

impl Partial {
    fn complete(&self) -> bool {
        self.completed_at.is_some()
    }

    /// Marks the frame complete once all data shards are in, or rebuilds the
    /// missing ones as soon as enough repair shards have arrived.
    fn try_finish(&mut self, now: Instant, repaired: &mut u64) {
        if self.complete() {
            return;
        }
        if self.data_received == self.data {
            self.completed_at = Some(now);
            return;
        }
        if self.data_received + self.parity_received < self.data {
            return;
        }
        let sl = self.shard_len;
        let restored = {
            let have_data = (0..self.data as usize).filter(|&i| self.have[i]).map(|i| (i, &self.buf[i * sl..(i + 1) * sl]));
            let have_repair = self.repair.iter().enumerate().filter_map(|(j, s)| s.as_deref().map(|s| (j, s)));
            fec::recover(self.data as usize, self.parity as usize, have_data, have_repair)
        };
        match restored {
            Some(shards) => {
                for (i, shard) in shards {
                    if shard.len() == sl && i < self.data as usize {
                        self.buf[i * sl..(i + 1) * sl].copy_from_slice(&shard);
                        *repaired += 1;
                    }
                }
                self.completed_at = Some(now);
                self.repair = Vec::new();
            }
            None => log::debug!("couldn't rebuild a frame from its repair shards"),
        }
    }

    fn into_frame(mut self, id: u32, after_loss: bool) -> EncodedFrame {
        self.buf.truncate(self.frame_len);
        let received = self.completed_at.unwrap_or_else(Instant::now);
        let timing = FrameTiming {
            capture_us: self.capture_us,
            first_packet: self.first_seen,
            received,
            decoded: received,
            after_loss,
        };
        EncodedFrame { id, keyframe: self.keyframe, data: self.buf, timing }
    }
}

pub struct Reassembler {
    frames: BTreeMap<u32, Partial>,
    /// Next frame id we can decode. `None` until the first keyframe.
    next: Option<u32>,
    broken: bool,
    last_request: Option<Instant>,
    pub lost_frames: u64,
    /// Packets rebuilt from repair shards (each one a hitch avoided).
    pub repaired_packets: u64,
}

pub enum Output {
    Frame(EncodedFrame),
    RequestKeyframe,
}

impl Reassembler {
    pub fn new() -> Self {
        Reassembler {
            frames: BTreeMap::new(),
            next: None,
            broken: true,
            last_request: None,
            lost_frames: 0,
            repaired_packets: 0,
        }
    }

    pub fn push(&mut self, shard: Shard<'_>, out: &mut Vec<Output>) {
        let Shard { frame_id, frame_len, index, data, parity, capture_us, keyframe, payload } = shard;
        let total = data as usize + parity as usize;
        let shard_len = payload.len();
        if data == 0
            || index as usize >= total
            || shard_len == 0
            || shard_len % 2 != 0
            || shard_len > MAX_VIDEO_PAYLOAD
            || frame_len as usize > data as usize * shard_len
        {
            return;
        }
        if let Some(next) = self.next
            && frame_id < next
            && !self.broken
        {
            return; // stale or duplicate
        }
        let now = Instant::now();
        let p = self.frames.entry(frame_id).or_insert_with(|| Partial {
            frame_len: frame_len as usize,
            data,
            parity,
            shard_len,
            have: vec![false; total],
            buf: vec![0; data as usize * shard_len],
            repair: vec![None; parity as usize],
            data_received: 0,
            parity_received: 0,
            keyframe,
            capture_us,
            first_seen: now,
            completed_at: None,
        });
        let consistent = p.data == data && p.parity == parity && p.shard_len == shard_len && p.frame_len == frame_len as usize;
        if !consistent || p.complete() || p.have[index as usize] {
            return;
        }
        p.have[index as usize] = true;
        let i = index as usize;
        if i < data as usize {
            p.buf[i * shard_len..(i + 1) * shard_len].copy_from_slice(payload);
            p.data_received += 1;
        } else {
            p.repair[i - data as usize] = Some(payload.to_vec());
            p.parity_received += 1;
        }
        p.try_finish(now, &mut self.repaired_packets);
        self.drain(now, out);
    }

    /// Delivers what can be delivered and detects loss. Call periodically too.
    pub fn drain(&mut self, now: Instant, out: &mut Vec<Output>) {
        loop {
            // A complete keyframe resets everything: deliver it and drop older data.
            let newest_key = self.frames.iter().rev().find(|(_, p)| p.complete() && p.keyframe).map(|(&id, _)| id);
            if let Some(key_id) = newest_key
                && (self.broken || self.next.is_none_or(|n| key_id >= n)) {
                    let older: Vec<u32> = self.frames.range(..key_id).map(|(&id, _)| id).collect();
                    for id in older {
                        self.frames.remove(&id);
                    }
                    let p = self.frames.remove(&key_id).unwrap();
                    out.push(Output::Frame(p.into_frame(key_id, self.broken)));
                    self.next = Some(key_id.wrapping_add(1));
                    self.broken = false;
                    continue;
                }
            let Some(next) = self.next else { break };
            if self.broken {
                break;
            }
            match self.frames.get(&next) {
                Some(p) if p.complete() => {
                    let p = self.frames.remove(&next).unwrap();
                    out.push(Output::Frame(p.into_frame(next, false)));
                    self.next = Some(next.wrapping_add(1));
                }
                _ => {
                    // `next` is missing or incomplete. If a newer frame finished a
                    // while ago, `next` isn't coming: wait for a keyframe instead.
                    let overdue = self
                        .frames
                        .range(next.wrapping_add(1)..)
                        .any(|(_, p)| p.completed_at.is_some_and(|t| now - t > REORDER_GRACE));
                    if overdue {
                        self.lose(next);
                    }
                    break;
                }
            }
        }

        if self.broken && self.last_request.is_none_or(|t| now - t > KEYFRAME_RETRY) {
            self.last_request = Some(now);
            out.push(Output::RequestKeyframe);
        }
        self.frames.retain(|_, p| now - p.first_seen < MAX_AGE);
    }

    fn lose(&mut self, id: u32) {
        log::debug!("video frame {id} lost; waiting for a keyframe");
        self.lost_frames += 1;
        self.broken = true;
        self.last_request = None;
        // Non-keyframes can't be decoded without their references.
        self.frames.retain(|_, p| p.keyframe);
    }

    /// The decoder hit corrupt data.
    pub fn mark_broken(&mut self) {
        if !self.broken {
            self.broken = true;
            self.last_request = None;
            self.frames.retain(|_, p| p.keyframe);
        }
    }
}

/// A decoded picture in I420 with tightly packed planes.
pub struct DecodedFrame {
    pub width: u32,
    pub height: u32,
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
    /// How this picture made its way here; report it with `Session::frame_shown`.
    pub timing: FrameTiming,
}

#[cfg(feature = "openh264")]
pub struct Decoder {
    inner: openh264::decoder::Decoder,
}

#[cfg(feature = "openh264")]
impl Decoder {
    pub fn new() -> anyhow::Result<Self> {
        Ok(Decoder { inner: openh264::decoder::Decoder::new()? })
    }

    /// Decodes one access unit. `Ok(None)` means no picture came out yet.
    pub fn decode(&mut self, data: &[u8], timing: FrameTiming) -> anyhow::Result<Option<DecodedFrame>> {
        use openh264::formats::YUVSource;
        let Some(yuv) = self.inner.decode(data)? else { return Ok(None) };
        let (w, h) = yuv.dimensions();
        let (sy, su, sv) = yuv.strides();
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        let copy = |src: &[u8], stride: usize, w: usize, h: usize| {
            let mut out = Vec::with_capacity(w * h);
            for row in 0..h {
                out.extend_from_slice(&src[row * stride..row * stride + w]);
            }
            out
        };
        Ok(Some(DecodedFrame {
            width: w as u32,
            height: h as u32,
            y: copy(yuv.y(), sy, w, h),
            u: copy(yuv.u(), su, cw, ch),
            v: copy(yuv.v(), sv, cw, ch),
            timing: FrameTiming { decoded: std::time::Instant::now(), ..timing },
        }))
    }
}

#[cfg(not(feature = "openh264"))]
pub struct Decoder;

#[cfg(not(feature = "openh264"))]
impl Decoder {
    pub fn new() -> anyhow::Result<Self> {
        anyhow::bail!("this build has no video decoder (enable the `openh264` feature)")
    }
    pub fn decode(&mut self, _data: &[u8], _timing: FrameTiming) -> anyhow::Result<Option<DecodedFrame>> {
        unreachable!()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sends `frame` as the host would, skipping the shard indices in `drop`.
    fn send(r: &mut Reassembler, id: u32, key: bool, frame: &[u8], drop: &[usize], out: &mut Vec<Output>) {
        let (data, shard_len) = fec::layout(frame.len());
        let parity = fec::parity_for(data, fec::PARITY_PERCENT);
        let repair = fec::parity_shards(frame, data, parity, shard_len);
        let mut tmp = Vec::new();
        for i in 0..data + parity {
            if drop.contains(&i) {
                continue;
            }
            let payload: Vec<u8> = if i < data {
                fec::data_shard(frame, i, shard_len, &mut tmp);
                tmp.clone()
            } else {
                repair[i - data].clone()
            };
            let shard = Shard {
                frame_id: id,
                frame_len: frame.len() as u32,
                index: i as u16,
                data: data as u16,
                parity: parity as u16,
                capture_us: id * 16_667,
                keyframe: key,
                payload: &payload,
            };
            r.push(shard, out);
        }
    }

    fn frames(out: &mut Vec<Output>) -> Vec<(u32, Vec<u8>)> {
        out.drain(..).filter_map(|o| if let Output::Frame(f) = o { Some((f.id, f.data)) } else { None }).collect()
    }

    #[test]
    fn delivers_in_order() {
        let mut r = Reassembler::new();
        let mut out = Vec::new();
        let big: Vec<u8> = (0..5000u32).map(|i| i as u8).collect();
        send(&mut r, 0, true, &big, &[], &mut out);
        assert_eq!(frames(&mut out), vec![(0, big.clone())]);
        send(&mut r, 1, false, &[9, 8, 7], &[], &mut out);
        assert_eq!(frames(&mut out), vec![(1, vec![9, 8, 7])]);
    }

    #[test]
    fn repairs_lost_packets_without_a_keyframe() {
        let mut r = Reassembler::new();
        let mut out = Vec::new();
        let f: Vec<u8> = (0..83_000u32).map(|i| (i * 7) as u8).collect();
        send(&mut r, 0, true, &[1; 100], &[], &mut out);
        frames(&mut out);
        // Lose 5 data packets of a ~70-packet frame: rebuilt from repair shards.
        send(&mut r, 1, false, &f, &[0, 10, 20, 30, 69], &mut out);
        let got = frames(&mut out);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].1, f);
        assert_eq!(r.repaired_packets, 5);
        assert!(!out.iter().any(|o| matches!(o, Output::RequestKeyframe)));
    }

    #[test]
    fn unrecoverable_loss_waits_for_keyframe() {
        let mut r = Reassembler::new();
        let mut out = Vec::new();
        send(&mut r, 0, true, &[1; 100], &[], &mut out);
        assert_eq!(frames(&mut out).len(), 1);
        // Frame 1: one data shard and both repair shards lost, so it can't be rebuilt.
        send(&mut r, 1, false, &[1; 100], &[0, 1, 2], &mut out);
        send(&mut r, 2, false, &[2; 100], &[], &mut out);
        assert!(frames(&mut out).is_empty());
        r.drain(Instant::now() + Duration::from_millis(100), &mut out);
        assert!(out.iter().any(|o| matches!(o, Output::RequestKeyframe)));
        out.clear();
        send(&mut r, 3, false, &[3; 100], &[], &mut out);
        assert!(frames(&mut out).is_empty());
        send(&mut r, 4, true, &[4; 100], &[], &mut out);
        assert_eq!(frames(&mut out).iter().map(|f| f.0).collect::<Vec<_>>(), vec![4]);
        send(&mut r, 5, false, &[5; 100], &[], &mut out);
        assert_eq!(frames(&mut out).iter().map(|f| f.0).collect::<Vec<_>>(), vec![5]);
    }
}
