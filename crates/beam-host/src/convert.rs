//! BGRA → I420 (BT.709, limited range) conversion with optional downscaling.
//!
//! Both capture backends hand us BGRA, and the encoder wants planar 4:2:0.
//! Rows are processed in parallel; scaling uses area averaging so text stays
//! readable when a 4K desktop is streamed at 1080p.

use rayon::prelude::*;

/// A planar YUV 4:2:0 picture with tightly packed planes.
pub struct I420 {
    pub width: usize,
    pub height: usize,
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
}

impl I420 {
    pub fn new(width: usize, height: usize) -> Self {
        debug_assert!(width.is_multiple_of(2) && height.is_multiple_of(2));
        I420 {
            width,
            height,
            y: vec![16; width * height],
            u: vec![128; width * height / 4],
            v: vec![128; width * height / 4],
        }
    }

    /// Reallocates if the dimensions differ.
    pub fn ensure_size(&mut self, width: usize, height: usize) {
        if self.width != width || self.height != height {
            *self = I420::new(width, height);
        }
    }
}

/// Picks an even output size that fits within `max` while keeping the source aspect ratio.
pub fn fit_size(src: (u32, u32), max: (u32, u32)) -> (u32, u32) {
    // H.264 level limits and OpenH264 cap us at 4K.
    let max_w = max.0.clamp(320, 3840) as f64;
    let max_h = max.1.clamp(240, 2160) as f64;
    let (sw, sh) = (src.0.max(2) as f64, src.1.max(2) as f64);
    let scale = (max_w / sw).min(max_h / sh).min(1.0);
    let even = |v: f64| ((v.round() as u32) & !1).max(2);
    (even(sw * scale), even(sh * scale))
}

#[inline(always)]
fn luma(r: i32, g: i32, b: i32) -> u8 {
    (16 + ((187 * r + 629 * g + 63 * b + 512) >> 10)) as u8
}

#[inline(always)]
fn chroma(r: i32, g: i32, b: i32) -> (u8, u8) {
    let u = 128 + ((-103 * r - 347 * g + 450 * b + 512) >> 10);
    let v = 128 + ((450 * r - 409 * g - 41 * b + 512) >> 10);
    (u.clamp(16, 240) as u8, v.clamp(16, 240) as u8)
}

/// Converts a BGRA image (`stride` bytes per row) into `dst`, scaling to `dst`'s size.
pub fn bgra_to_i420(src: &[u8], src_w: usize, src_h: usize, stride: usize, dst: &mut I420) {
    assert!(src.len() >= stride * (src_h - 1) + src_w * 4, "source buffer too small");
    if src_w == dst.width && src_h == dst.height {
        convert_same_size(src, stride, dst);
    } else {
        convert_scaled(src, src_w, src_h, stride, dst);
    }
}

fn convert_same_size(src: &[u8], stride: usize, dst: &mut I420) {
    let w = dst.width;
    let cw = w / 2;
    dst.y
        .par_chunks_mut(w * 2)
        .zip(dst.u.par_chunks_mut(cw))
        .zip(dst.v.par_chunks_mut(cw))
        .enumerate()
        .for_each(|(row_pair, ((y_rows, u_row), v_row))| {
            let r0 = &src[row_pair * 2 * stride..];
            let r1 = &src[(row_pair * 2 + 1) * stride..];
            let (y0, y1) = y_rows.split_at_mut(w);
            for cx in 0..cw {
                let x = cx * 2;
                let px = |row: &[u8], x: usize| {
                    let p = &row[x * 4..x * 4 + 3];
                    (p[2] as i32, p[1] as i32, p[0] as i32)
                };
                let (ra, ga, ba) = px(r0, x);
                let (rb, gb, bb) = px(r0, x + 1);
                let (rc, gc, bc) = px(r1, x);
                let (rd, gd, bd) = px(r1, x + 1);
                y0[x] = luma(ra, ga, ba);
                y0[x + 1] = luma(rb, gb, bb);
                y1[x] = luma(rc, gc, bc);
                y1[x + 1] = luma(rd, gd, bd);
                let (u, v) = chroma((ra + rb + rc + rd + 2) >> 2, (ga + gb + gc + gd + 2) >> 2, (ba + bb + bc + bd + 2) >> 2);
                u_row[cx] = u;
                v_row[cx] = v;
            }
        });
}

/// Source pixel span `[start, end)` that each destination pixel averages over.
fn spans(src_len: usize, dst_len: usize) -> Vec<(usize, usize)> {
    (0..dst_len)
        .map(|d| {
            let a = d * src_len / dst_len;
            let b = ((d + 1) * src_len / dst_len).clamp(a + 1, src_len);
            (a, b)
        })
        .collect()
}

fn convert_scaled(src: &[u8], src_w: usize, src_h: usize, stride: usize, dst: &mut I420) {
    let w = dst.width;
    let cw = w / 2;
    let xs = spans(src_w, w);
    let ys = spans(src_h, dst.height);
    dst.y
        .par_chunks_mut(w * 2)
        .zip(dst.u.par_chunks_mut(cw))
        .zip(dst.v.par_chunks_mut(cw))
        .enumerate()
        .for_each_init(
            || vec![(0i32, 0i32, 0i32); w * 2],
            |rgb, (row_pair, ((y_rows, u_row), v_row))| {
                // Box-filter two destination rows into `rgb`.
                for k in 0..2 {
                    let (sy0, sy1) = ys[row_pair * 2 + k];
                    for (x, &(sx0, sx1)) in xs.iter().enumerate() {
                        let (mut r, mut g, mut b) = (0u32, 0u32, 0u32);
                        for sy in sy0..sy1 {
                            let row = &src[sy * stride + sx0 * 4..sy * stride + sx1 * 4];
                            for p in row.as_chunks::<4>().0 {
                                b += p[0] as u32;
                                g += p[1] as u32;
                                r += p[2] as u32;
                            }
                        }
                        let n = ((sy1 - sy0) * (sx1 - sx0)) as u32;
                        rgb[k * w + x] = (((r + n / 2) / n) as i32, ((g + n / 2) / n) as i32, ((b + n / 2) / n) as i32);
                    }
                }
                for x in 0..w {
                    let (r, g, b) = rgb[x];
                    y_rows[x] = luma(r, g, b);
                    let (r, g, b) = rgb[w + x];
                    y_rows[w + x] = luma(r, g, b);
                }
                for cx in 0..cw {
                    let x = cx * 2;
                    let (a, bq, c, d) = (rgb[x], rgb[x + 1], rgb[w + x], rgb[w + x + 1]);
                    let (u, v) = chroma(
                        (a.0 + bq.0 + c.0 + d.0 + 2) >> 2,
                        (a.1 + bq.1 + c.1 + d.1 + 2) >> 2,
                        (a.2 + bq.2 + c.2 + d.2 + 2) >> 2,
                    );
                    u_row[cx] = u;
                    v_row[cx] = v;
                }
            },
        );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(w: usize, h: usize, bgra: [u8; 4]) -> Vec<u8> {
        bgra.iter().copied().cycle().take(w * h * 4).collect()
    }

    #[test]
    fn white_and_black_hit_video_range() {
        let mut out = I420::new(4, 4);
        bgra_to_i420(&solid(4, 4, [255, 255, 255, 255]), 4, 4, 16, &mut out);
        assert!(out.y.iter().all(|&y| y == 235));
        assert!(out.u.iter().all(|&u| u == 128) && out.v.iter().all(|&v| v == 128));
        bgra_to_i420(&solid(4, 4, [0, 0, 0, 255]), 4, 4, 16, &mut out);
        assert!(out.y.iter().all(|&y| y == 16));
    }

    #[test]
    fn scaled_matches_solid_color() {
        let mut out = I420::new(4, 2);
        bgra_to_i420(&solid(8, 4, [0, 0, 255, 255]), 8, 4, 32, &mut out); // pure red
        assert!(out.y.iter().all(|&y| y == luma(255, 0, 0)));
        assert!(out.v.iter().all(|&v| v > 200));
    }

    #[test]
    fn fit_keeps_aspect_and_even() {
        assert_eq!(fit_size((3840, 2160), (1920, 1080)), (1920, 1080));
        assert_eq!(fit_size((2560, 1080), (1920, 1080)), (1920, 810));
        assert_eq!(fit_size((1280, 720), (1920, 1080)), (1280, 720));
        let (w, h) = fit_size((1366, 768), (1280, 720));
        assert!(w % 2 == 0 && h % 2 == 0 && w <= 1280 && h <= 720);
    }
}
