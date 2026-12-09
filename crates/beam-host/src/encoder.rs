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
        BitRate, Complexity, Encoder, EncoderConfig, FrameRate, FrameType, IntraFramePeriod, RateControlMode, UsageType,
        VuiConfig,
    };
    use openh264::formats::YUVSlices;
    use openh264_sys2::{ENCODER_OPTION_SVC_ENCODE_PARAM_EXT, SEncParamExt, SM_FIXEDSLCNUM_SLICE};

    pub struct VideoEncoder {
        enc: Encoder,
        threads: u16,
        /// Dimensions the multi-slice configuration was applied for.
        sliced_for: Option<(usize, usize)>,
        out: Vec<u8>,
    }

    impl VideoEncoder {
        pub fn new(bitrate_kbps: u32, fps: u32) -> Result<Self> {
            let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2);
            // Leave cores for capture, conversion and the game itself.
            let threads = (cores / 2).clamp(1, 8) as u16;
            let config = EncoderConfig::new()
                .bitrate(BitRate::from_bps(bitrate_kbps.saturating_mul(1000)))
                .max_frame_rate(FrameRate::from_hz(fps as f32))
                .usage_type(UsageType::CameraVideoRealTime)
                .rate_control_mode(RateControlMode::Bitrate)
                .skip_frames(false)
                .complexity(Complexity::Low)
                .scene_change_detect(false)
                .background_detection(false)
                .intra_frame_period(IntraFramePeriod::from_num_frames(0))
                .num_threads(threads)
                .vui(VuiConfig::bt709());
            let enc = Encoder::with_api_config(OpenH264API::from_source(), config).context("creating H.264 encoder")?;
            log::info!("OpenH264 encoder: {bitrate_kbps} kbps @ {fps} fps, {threads} thread(s)");
            Ok(VideoEncoder { enc, threads, sliced_for: None, out: Vec::with_capacity(1 << 20) })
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
            let bs = self.enc.encode(&Self::yuv(frame)).map_err(|e| anyhow!("encode: {e}"))?;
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
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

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
