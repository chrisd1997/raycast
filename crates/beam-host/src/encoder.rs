//! H.264 encoding.
//!
//! The default backend is OpenH264 (software), which runs on any CPU and so on
//! any PC or Mac. Hardware backends (NVENC/AMF/QSV/VideoToolbox) can be added
//! behind the same `VideoEncoder` API later.

use crate::convert::I420;
use anyhow::Result;

pub struct EncodedFrame<'a> {
    pub data: &'a [u8],
    pub keyframe: bool,
}

#[cfg(feature = "openh264")]
mod imp {
    use super::*;
    use anyhow::{Context, anyhow};
    use openh264::OpenH264API;
    use openh264::encoder::{
        BitRate, Complexity, Encoder, EncoderConfig, FrameRate, FrameType, IntraFramePeriod, QpRange, RateControlMode,
        UsageType, VuiConfig,
    };
    use openh264::formats::YUVSlices;
    use openh264_sys2::{ENCODER_OPTION_SVC_ENCODE_PARAM_EXT, SEncParamExt, SM_FIXEDSLCNUM_SLICE};

    /// Encoder trade-offs between speed and picture quality.
    #[derive(Clone, Copy, Debug)]
    pub struct Tuning {
        pub complexity: Complexity,
        /// Upper bound for the quantiser: lower keeps fast motion from turning to mush,
        /// at the cost of bitrate spikes.
        pub max_qp: u8,
    }

    impl Default for Tuning {
        /// Measured with `quality_sweep`: medium/high complexity give no quality
        /// gain on game-like content while costing 10-15% more time.
        fn default() -> Self {
            Tuning { complexity: Complexity::Low, max_qp: 51 }
        }
    }

    pub struct VideoEncoder {
        enc: Encoder,
        threads: u16,
        /// Dimensions the multi-slice configuration was applied for.
        sliced_for: Option<(usize, usize)>,
        out: Vec<u8>,
        epoch: std::time::Instant,
    }

    impl VideoEncoder {
        pub fn new(bitrate_kbps: u32, fps: u32) -> Result<Self> {
            Self::with_tuning(bitrate_kbps, fps, Tuning::default())
        }

        pub fn with_tuning(bitrate_kbps: u32, fps: u32, tuning: Tuning) -> Result<Self> {
            let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2);
            // Leave cores for capture, conversion and the game itself.
            let threads = (cores / 2).clamp(1, 8) as u16;
            let config = EncoderConfig::new()
                .bitrate(BitRate::from_bps(bitrate_kbps.saturating_mul(1000)))
                .max_frame_rate(FrameRate::from_hz(fps as f32))
                .usage_type(UsageType::CameraVideoRealTime)
                .rate_control_mode(RateControlMode::Bitrate)
                .skip_frames(false)
                .complexity(tuning.complexity)
                .qp(QpRange::new(0, tuning.max_qp))
                .scene_change_detect(false)
                .background_detection(false)
                .intra_frame_period(IntraFramePeriod::from_num_frames(0))
                .num_threads(threads)
                .vui(VuiConfig::bt709());
            let enc = Encoder::with_api_config(OpenH264API::from_source(), config).context("creating H.264 encoder")?;
            log::info!("OpenH264 encoder: {bitrate_kbps} kbps @ {fps} fps, {threads} thread(s), {tuning:?}");
            Ok(VideoEncoder {
                enc,
                threads,
                sliced_for: None,
                out: Vec::with_capacity(1 << 20),
                epoch: std::time::Instant::now(),
            })
        }

        fn yuv(frame: &I420) -> YUVSlices<'_> {
            YUVSlices::new(
                (&frame.y, &frame.u, &frame.v),
                (frame.width, frame.height),
                (frame.width, frame.width / 2, frame.width / 2),
            )
        }

        /// OpenH264 only uses several threads when the picture is split into
        /// slices, which its safe wrapper doesn't expose. After the wrapper has
        /// initialised for a size, switch to one slice per thread.
        fn ensure_sliced(&mut self, frame: &I420) -> Result<()> {
            let dims = (frame.width, frame.height);
            if self.sliced_for == Some(dims) {
                return Ok(());
            }
            // Initialises (or re-initialises) the encoder for these dimensions.
            self.enc.encode(&Self::yuv(frame)).map_err(|e| anyhow!("encoder init: {e}"))?;
            if self.threads > 1 {
                unsafe {
                    let api = self.enc.raw_api();
                    let mut params: SEncParamExt = std::mem::zeroed();
                    api.get_option(ENCODER_OPTION_SVC_ENCODE_PARAM_EXT, (&raw mut params).cast());
                    let layer = &mut params.sSpatialLayers[0];
                    layer.sSliceArgument.uiSliceMode = SM_FIXEDSLCNUM_SLICE;
                    layer.sSliceArgument.uiSliceNum = self.threads as _;
                    params.iMultipleThreadIdc = self.threads;
                    let rc = api.set_option(ENCODER_OPTION_SVC_ENCODE_PARAM_EXT, (&raw mut params).cast());
                    if rc != 0 {
                        log::warn!("could not enable multi-slice encoding (code {rc}); using one thread");
                    }
                }
            }
            self.sliced_for = Some(dims);
            self.enc.force_intra_frame();
            Ok(())
        }

        /// Encodes one picture. Returns `None` when the encoder chose to skip it.
        pub fn encode(&mut self, frame: &I420, force_keyframe: bool) -> Result<Option<EncodedFrame<'_>>> {
            self.ensure_sliced(frame)?;
            if force_keyframe {
                self.enc.force_intra_frame();
            }
            let now = openh264::Timestamp::from_millis(self.epoch.elapsed().as_millis() as u64);
            let bs = self.enc.encode_at(&Self::yuv(frame), now).map_err(|e| anyhow!("encode: {e}"))?;
            let keyframe = match bs.frame_type() {
                FrameType::Skip | FrameType::Invalid => return Ok(None),
                FrameType::IDR | FrameType::I => true,
                _ => false,
            };
            self.out.clear();
            bs.write_vec(&mut self.out);
            if self.out.is_empty() {
                return Ok(None);
            }
            Ok(Some(EncodedFrame { data: &self.out, keyframe }))
        }
    }
}

#[cfg(not(feature = "openh264"))]
mod imp {
    use super::*;

    pub struct VideoEncoder;

    impl VideoEncoder {
        pub fn new(_bitrate_kbps: u32, _fps: u32) -> Result<Self> {
            anyhow::bail!("this build has no video encoder (enable the `openh264` feature)")
        }
        pub fn encode(&mut self, _frame: &I420, _force_keyframe: bool) -> Result<Option<EncodedFrame<'_>>> {
            unreachable!()
        }
    }
}

pub use imp::VideoEncoder;
#[cfg(all(test, feature = "openh264"))]
use imp::Tuning;

#[cfg(all(test, feature = "openh264"))]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// A detailed texture (several octaves of value noise, like terrain or foliage)
    /// that the camera pans across and zooms into by fractions of a pixel, which
    /// is what makes real game footage hard to compress.
    struct Scene {
        tex: Vec<f32>,
        tw: usize,
    }

    impl Scene {
        fn new(w: usize, h: usize) -> Scene {
            let (tw, th) = (w * 3 / 2, h * 3 / 2);
            let hash = |x: i64, y: i64, o: i64| -> f32 {
                let mut v = (x.wrapping_mul(374_761_393) ^ y.wrapping_mul(668_265_263) ^ o.wrapping_mul(2_147_483_647)) as u64;
                v = (v ^ (v >> 13)).wrapping_mul(1_274_126_177);
                ((v >> 40) & 0xFFFF) as f32 / 65535.0
            };
            let mut tex = vec![0f32; tw * th];
            let octaves = [(96.0f32, 0.40f32), (40.0, 0.25), (16.0, 0.17), (6.0, 0.10), (2.0, 0.08)];
            for y in 0..th {
                for x in 0..tw {
                    let mut v = 0.0;
                    for (o, &(cell, amp)) in octaves.iter().enumerate() {
                        let (fx, fy) = (x as f32 / cell, y as f32 / cell);
                        let (ix, iy) = (fx.floor() as i64, fy.floor() as i64);
                        let (tx, ty) = (fx - ix as f32, fy - iy as f32);
                        let (sx, sy) = (tx * tx * (3.0 - 2.0 * tx), ty * ty * (3.0 - 2.0 * ty));
                        let a = hash(ix, iy, o as i64) + (hash(ix + 1, iy, o as i64) - hash(ix, iy, o as i64)) * sx;
                        let b = hash(ix, iy + 1, o as i64) + (hash(ix + 1, iy + 1, o as i64) - hash(ix, iy + 1, o as i64)) * sx;
                        v += (a + (b - a) * sy) * amp;
                    }
                    tex[y * tw + x] = 16.0 + v * 219.0;
                }
            }
            Scene { tex, tw }
        }

        fn sample(&self, x: f32, y: f32) -> f32 {
            let (x0, y0) = (x as usize, y as usize);
            let (fx, fy) = (x - x0 as f32, y - y0 as f32);
            let i = y0 * self.tw + x0;
            let top = self.tex[i] + (self.tex[i + 1] - self.tex[i]) * fx;
            let bot = self.tex[i + self.tw] + (self.tex[i + self.tw + 1] - self.tex[i + self.tw]) * fx;
            top + (bot - top) * fy
        }

        fn render(&self, n: usize, f: &mut I420) {
            let (w, h) = (f.width, f.height);
            let zoom = 1.0 - n as f32 * 0.0012;
            let (ox, oy) = (20.0 + n as f32 * 3.37, 15.0 + n as f32 * 1.13);
            for y in 0..h {
                for x in 0..w {
                    let v = self.sample(ox + x as f32 * zoom, oy + y as f32 * zoom);
                    f.y[y * w + x] = v.clamp(16.0, 235.0) as u8;
                }
            }
            let cw = w / 2;
            for cy in 0..h / 2 {
                for cx in 0..cw {
                    let v = self.sample(ox + (cx * 2) as f32 * zoom, oy + (cy * 2) as f32 * zoom);
                    f.u[cy * cw + cx] = (128.0 + (v - 125.0) * 0.25) as u8;
                    f.v[cy * cw + cx] = (128.0 - (v - 125.0) * 0.18) as u8;
                }
            }
        }
    }

    fn psnr(a: &[u8], b: &[u8]) -> f64 {
        let mse = a.iter().zip(b).map(|(&x, &y)| (x as f64 - y as f64).powi(2)).sum::<f64>() / a.len() as f64;
        if mse == 0.0 { 99.0 } else { 10.0 * (255.0f64.powi(2) / mse).log10() }
    }

    /// Picture quality (Y PSNR) vs speed for encoder tunings at 1440p60.
    /// `cargo test --release -p beam-host quality_sweep -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn quality_sweep() {
        use openh264::encoder::Complexity;
        let (w, h, fps, kbps) = (2560usize, 1440usize, 60u32, 40_000u32);
        let tunings = [
            ("low", Tuning { complexity: Complexity::Low, max_qp: 51 }),
            ("medium", Tuning { complexity: Complexity::Medium, max_qp: 51 }),
            ("high", Tuning { complexity: Complexity::High, max_qp: 51 }),
        ];
        let moving = 90;
        let still = 12;
        let scene = Scene::new(w, h);
        for kbps in [20_000u32, kbps] {
        println!("1440p60 @ {} Mbps: moving content, then a still picture re-encoded", kbps / 1000);
        for (name, tuning) in tunings {
            let mut enc = VideoEncoder::with_tuning(kbps, fps, tuning).unwrap();
            let mut dec = openh264::decoder::Decoder::new().unwrap();
            let mut src = I420::new(w, h);
            let (mut t, mut bytes, mut psnr_moving, mut peak) = (Duration::ZERO, 0usize, 0.0, 0usize);
            let mut still_psnr = Vec::new();
            for n in 0..moving + still {
                if n < moving {
                    scene.render(n, &mut src);
                }
                let start = Instant::now();
                let data = enc.encode(&src, n == 0).unwrap().map(|f| f.data.to_vec()).unwrap_or_default();
                t += start.elapsed();
                bytes += data.len();
                peak = peak.max(data.len());
                use openh264::formats::YUVSource;
                let yuv = dec.decode(&data).unwrap().expect("picture");
                let (sy, _, _) = yuv.strides();
                let decoded: Vec<u8> = (0..h).flat_map(|r| yuv.y()[r * sy..r * sy + w].to_vec()).collect();
                let p = psnr(&src.y, &decoded);
                if n < moving {
                    psnr_moving += p;
                } else {
                    still_psnr.push(p);
                }
            }
            let total = (moving + still) as f64;
            println!(
                "  {name:<16} {:5.2} ms/frame  moving {:5.2} dB  still: first {:5.2} → +3 {:5.2} → +11 {:5.2} dB  avg {:5.1} Mbps  biggest frame {} KB",
                t.as_secs_f64() * 1000.0 / total,
                psnr_moving / moving as f64,
                still_psnr[0],
                still_psnr[3],
                still_psnr[11],
                bytes as f64 * 8.0 * fps as f64 / total / 1e6,
                peak / 1024
            );
        }
        }
    }

    /// Encoder throughput at 1080p on busy, game-like content.
    /// `cargo test --release -p beam-host encode_speed -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn encode_speed() {
        let (w, h) = (1920usize, 1080usize);
        let mut frame = I420::new(w, h);
        let mut enc = VideoEncoder::new(20_000, 60).unwrap();
        let mut seed = 0x1234_5678u32;
        let mut total = Duration::ZERO;
        let mut bytes = 0usize;
        let frames = 120;
        for n in 0..frames {
            // Moving gradients plus noise: hard to predict, like a fast game scene.
            for y in 0..h {
                for x in 0..w {
                    seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                    frame.y[y * w + x] = ((x + y + n * 7) as u8 / 2).wrapping_add((seed >> 28) as u8);
                }
            }
            for (i, (u, v)) in frame.u.iter_mut().zip(frame.v.iter_mut()).enumerate() {
                *u = (i / w + n) as u8;
                *v = (i % (w / 2) + n * 3) as u8;
            }
            let t = Instant::now();
            let out = enc.encode(&frame, n == 0).unwrap();
            if n > 0 {
                total += t.elapsed();
            }
            bytes += out.map_or(0, |f| f.data.len());
        }
        let ms = total.as_secs_f64() * 1000.0 / (frames - 1) as f64;
        println!("1080p encode: {ms:.2} ms/frame ({:.0} fps max), {:.1} Mbps", 1000.0 / ms, bytes as f64 * 8.0 * 60.0 / frames as f64 / 1e6);
    }
}
