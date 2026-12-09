//! Forward error correction for video frames.
//!
//! Each encoded frame is cut into equal "data" shards plus Reed-Solomon
//! "parity" shards. The client can rebuild the frame from *any* `data` of the
//! `data + parity` shards, so a few packets lost on Wi-Fi no longer freeze the
//! picture while a new keyframe is fetched.

use crate::udp::MAX_VIDEO_PAYLOAD;
use std::collections::BTreeMap;

/// Default repair data, as a percentage of the frame's shards. The host raises
/// it when frames are still being lost (see `beam-host`), up to [`MAX_PARITY_PERCENT`].
pub const PARITY_PERCENT: usize = 20;
pub const MAX_PARITY_PERCENT: usize = 60;
/// Keyframes are big and losing one is costly, so they always get at least this much.
pub const KEYFRAME_PARITY_PERCENT: usize = 40;
/// Every frame gets at least this many repair shards (small frames are cheap).
pub const MIN_PARITY: usize = 2;

/// How a frame of `len` bytes is cut up: `(data_shards, shard_len)`.
/// Shards are as equal as possible, even-sized and at most [`MAX_VIDEO_PAYLOAD`].
pub fn layout(len: usize) -> (usize, usize) {
    let data = len.div_ceil(MAX_VIDEO_PAYLOAD).max(1);
    let shard_len = len.div_ceil(data).max(2).next_multiple_of(2);
    (data, shard_len)
}

/// Repair shards for `data` data shards at `percent` overhead.
pub fn parity_for(data: usize, percent: usize) -> usize {
    (data * percent).div_ceil(100).max(MIN_PARITY)
}

/// Data shard `i` of `frame`, zero-padded to `shard_len`.
pub fn data_shard(frame: &[u8], i: usize, shard_len: usize, out: &mut Vec<u8>) {
    out.clear();
    let start = (i * shard_len).min(frame.len());
    let end = ((i + 1) * shard_len).min(frame.len());
    out.extend_from_slice(&frame[start..end]);
    out.resize(shard_len, 0);
}

/// Repair shards for `frame`.
pub fn parity_shards(frame: &[u8], data: usize, parity: usize, shard_len: usize) -> Vec<Vec<u8>> {
    // Shards fully inside the frame are borrowed; only the padded tail is copied.
    let full = (frame.len() / shard_len).min(data);
    let padded: Vec<Vec<u8>> = (full..data)
        .map(|i| {
            let mut s = Vec::new();
            data_shard(frame, i, shard_len, &mut s);
            s
        })
        .collect();
    let shards = (0..data).map(|i| if i < full { &frame[i * shard_len..(i + 1) * shard_len] } else { padded[i - full].as_slice() });
    reed_solomon_simd::encode(data, parity, shards).expect("valid shard counts")
}

/// Rebuilds missing data shards. `have_data`/`have_parity` yield `(index, shard)`
/// with parity indices counted from 0. Returns the restored data shards.
pub fn recover<'a>(
    data: usize,
    parity: usize,
    have_data: impl IntoIterator<Item = (usize, &'a [u8])>,
    have_parity: impl IntoIterator<Item = (usize, &'a [u8])>,
) -> Option<BTreeMap<usize, Vec<u8>>> {
    reed_solomon_simd::decode(data, parity, have_data, have_parity).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i * 31 % 251) as u8).collect()
    }

    #[test]
    fn layout_is_even_and_bounded() {
        for len in [1, 2, 3, 1199, 1200, 1201, 5_000, 83_000, 400_000] {
            let (data, shard_len) = layout(len);
            assert!(shard_len % 2 == 0 && shard_len <= MAX_VIDEO_PAYLOAD, "{len}: {shard_len}");
            assert!(data * shard_len >= len, "{len}");
            assert!(parity_for(data, PARITY_PERCENT) >= MIN_PARITY);
        }
    }

    /// Lose up to `parity` shards anywhere and the frame still comes back intact.
    #[test]
    fn recovers_lost_shards() {
        for len in [1, 700, 2_401, 83_000] {
            let f = frame(len);
            let (data, shard_len) = layout(len);
            let parity = parity_for(data, PARITY_PERCENT);
            let par = parity_shards(&f, data, parity, shard_len);
            let shards: Vec<Vec<u8>> = (0..data)
                .map(|i| {
                    let mut s = Vec::new();
                    data_shard(&f, i, shard_len, &mut s);
                    s
                })
                .collect();
            // Drop `parity` data shards spread across the frame.
            let lost: Vec<usize> = (0..parity.min(data)).map(|k| k * data / parity.min(data)).collect();
            let have_data = shards.iter().enumerate().filter(|(i, _)| !lost.contains(i)).map(|(i, s)| (i, s.as_slice()));
            let have_parity = par.iter().enumerate().map(|(i, s)| (i, s.as_slice()));
            let restored = recover(data, parity, have_data, have_parity).expect("recoverable");
            let mut rebuilt = Vec::new();
            for (i, s) in shards.iter().enumerate() {
                rebuilt.extend_from_slice(restored.get(&i).unwrap_or(s));
            }
            rebuilt.truncate(len);
            assert_eq!(rebuilt, f, "len {len}");
        }
    }
}
