//! Video: reassembles UDP fragments into frames and decodes them.
//!
//! Frames are decoded strictly in order. If one goes missing, every later
//! P-frame would decode with corruption, so we drop them and ask the host for a
//! keyframe instead.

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
}

struct Partial {
    count: u16,
    received: u16,
    have: Vec<bool>,
    data: Vec<u8>,
    last_len: usize,
    keyframe: bool,
    first_seen: Instant,
    completed_at: Option<Instant>,
}

impl Partial {
    fn complete(&self) -> bool {
        self.received == self.count
    }

    fn into_frame(mut self, id: u32) -> EncodedFrame {
        let len = (self.count as usize - 1) * MAX_VIDEO_PAYLOAD + self.last_len;
        self.data.truncate(len);
        EncodedFrame { id, keyframe: self.keyframe, data: self.data }
    }
}

pub struct Reassembler {
    frames: BTreeMap<u32, Partial>,
    /// Next frame id we can decode. `None` until the first keyframe.
    next: Option<u32>,
    broken: bool,
    last_request: Option<Instant>,
    pub lost_frames: u64,
}

pub enum Output {
    Frame(EncodedFrame),
    RequestKeyframe,
}

impl Reassembler {
    pub fn new() -> Self {
        Reassembler { frames: BTreeMap::new(), next: None, broken: true, last_request: None, lost_frames: 0 }
    }

    pub fn push(&mut self, frame_id: u32, frag_idx: u16, frag_count: u16, keyframe: bool, payload: &[u8], out: &mut Vec<Output>) {
        if frag_count == 0 || frag_idx >= frag_count || payload.len() > MAX_VIDEO_PAYLOAD {
            return;
        }
        if let Some(next) = self.next
            && frame_id < next && !self.broken {
                return; // stale duplicate
            }
        let now = Instant::now();
        let p = self.frames.entry(frame_id).or_insert_with(|| Partial {
            count: frag_count,
            received: 0,
            have: vec![false; frag_count as usize],
            data: vec![0; frag_count as usize * MAX_VIDEO_PAYLOAD],
            last_len: 0,
            keyframe,
            first_seen: now,
            completed_at: None,
        });
        if p.count != frag_count || p.have[frag_idx as usize] {
            return;
        }
        // Every fragment but the last is exactly MAX_VIDEO_PAYLOAD bytes.
        let off = frag_idx as usize * MAX_VIDEO_PAYLOAD;
        p.data[off..off + payload.len()].copy_from_slice(payload);
        if frag_idx == frag_count - 1 {
            p.last_len = payload.len();
        }
        p.have[frag_idx as usize] = true;
        p.received += 1;
        if p.complete() {
            p.completed_at = Some(now);
        }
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
                    out.push(Output::Frame(p.into_frame(key_id)));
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
                    out.push(Output::Frame(p.into_frame(next)));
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
    pub fn decode(&mut self, data: &[u8]) -> anyhow::Result<Option<DecodedFrame>> {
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
    pub fn decode(&mut self, _data: &[u8]) -> anyhow::Result<Option<DecodedFrame>> {
        unreachable!()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frames(out: &mut Vec<Output>) -> Vec<u32> {
        out.drain(..).filter_map(|o| if let Output::Frame(f) = o { Some(f.id) } else { None }).collect()
    }

    #[test]
    fn delivers_in_order_and_reassembles() {
        let mut r = Reassembler::new();
        let mut out = Vec::new();
        let big = vec![7u8; MAX_VIDEO_PAYLOAD];
        r.push(0, 1, 2, true, &[1, 2, 3], &mut out);
        r.push(0, 0, 2, true, &big, &mut out);
        let got: Vec<_> = out.drain(..).filter_map(|o| if let Output::Frame(f) = o { Some(f) } else { None }).collect();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].data.len(), MAX_VIDEO_PAYLOAD + 3);
        assert_eq!(&got[0].data[MAX_VIDEO_PAYLOAD..], &[1, 2, 3]);
        r.push(1, 0, 1, false, &[9], &mut out);
        assert_eq!(frames(&mut out), vec![1]);
    }

    #[test]
    fn loss_waits_for_keyframe() {
        let mut r = Reassembler::new();
        let mut out = Vec::new();
        r.push(0, 0, 1, true, &[1], &mut out);
        assert_eq!(frames(&mut out), vec![0]);
        // Frame 1 never arrives; frame 2 completes.
        r.push(2, 0, 1, false, &[1], &mut out);
        assert!(frames(&mut out).is_empty());
        r.drain(Instant::now() + Duration::from_millis(100), &mut out);
        assert!(out.iter().any(|o| matches!(o, Output::RequestKeyframe)));
        out.clear();
        r.push(3, 0, 1, false, &[1], &mut out);
        assert!(frames(&mut out).is_empty());
        r.push(4, 0, 1, true, &[1], &mut out);
        assert_eq!(frames(&mut out), vec![4]);
        r.push(5, 0, 1, false, &[1], &mut out);
        assert_eq!(frames(&mut out), vec![5]);
    }
}
