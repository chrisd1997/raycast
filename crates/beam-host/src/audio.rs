//! Captures whatever the host is playing ("loopback") as 16-bit stereo PCM.
//!
//! cpal handles the platform details: WASAPI loopback on Windows and Core Audio
//! process taps on macOS 14.2+.

use anyhow::{Context, Result, anyhow, bail};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use crossbeam_channel::{Sender, bounded};

/// Samples per channel in each network packet (5 ms at 48 kHz).
const FRAMES_PER_PACKET: usize = 240;

pub struct AudioCapture {
    pub sample_rate: u32,
    stop: Option<Sender<()>>,
}

impl AudioCapture {
    /// Starts capturing. `sink` receives interleaved stereo `i16` chunks.
    pub fn start(mut sink: impl FnMut(&[i16]) + Send + 'static) -> Result<Self> {
        let (ready_tx, ready_rx) = bounded::<Result<u32>>(1);
        let (stop_tx, stop_rx) = bounded::<()>(1);
        // The cpal stream lives on its own thread: it is not `Send` on every platform.
        std::thread::Builder::new().name("beam-audio-capture".into()).spawn(move || {
            let started = (|| -> Result<(cpal::Stream, u32)> {
                let host = cpal::default_host();
                let device = host.default_output_device().context("no audio output device")?;
                let config = device.default_output_config().context("reading output format")?;
                let channels = config.channels() as usize;
                let rate = config.sample_rate();
                let mut pending: Vec<i16> = Vec::with_capacity(FRAMES_PER_PACKET * 4);
                let mut push = move |frame: [i16; 2]| {
                    pending.extend_from_slice(&frame);
                    if pending.len() >= FRAMES_PER_PACKET * 2 {
                        sink(&pending);
                        pending.clear();
                    }
                };
                let err = |e| log::warn!("audio capture error: {e}");
                let stream = match config.sample_format() {
                    cpal::SampleFormat::F32 => device.build_input_stream(
                        config.config(),
                        move |data: &[f32], _: &_| {
                            for f in data.chunks_exact(channels) {
                                let (l, r) = if channels == 1 { (f[0], f[0]) } else { (f[0], f[1]) };
                                push([to_i16(l), to_i16(r)]);
                            }
                        },
                        err,
                        None,
                    ),
                    cpal::SampleFormat::I16 => device.build_input_stream(
                        config.config(),
                        move |data: &[i16], _: &_| {
                            for f in data.chunks_exact(channels) {
                                push(if channels == 1 { [f[0], f[0]] } else { [f[0], f[1]] });
                            }
                        },
                        err,
                        None,
                    ),
                    other => bail!("unsupported audio format {other:?}"),
                }
                .context("opening loopback capture")?;
                stream.play().context("starting loopback capture")?;
                Ok((stream, rate))
            })();
            match started {
                Ok((stream, rate)) => {
                    let _ = ready_tx.send(Ok(rate));
                    let _ = stop_rx.recv();
                    drop(stream);
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                }
            }
        })?;
        let sample_rate = ready_rx.recv().map_err(|_| anyhow!("audio thread exited"))??;
        log::info!("capturing system audio at {sample_rate} Hz");
        Ok(AudioCapture { sample_rate, stop: Some(stop_tx) })
    }
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

fn to_i16(v: f32) -> i16 {
    (v.clamp(-1.0, 1.0) * 32767.0) as i16
}
