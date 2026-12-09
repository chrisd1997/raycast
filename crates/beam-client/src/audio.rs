//! Plays the host's audio through the default output device.
//!
//! Packets go into a small jitter buffer; the output callback resamples from the
//! host's rate to the device's rate, so any device works. Latency is capped by
//! dropping audio when the buffer grows (clock drift between machines).

use anyhow::{Context, Result, anyhow, bail};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use crossbeam_channel::{Sender, bounded};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

const TARGET_MS: f64 = 40.0;
const MAX_MS: f64 = 120.0;

struct Jitter {
    /// Interleaved stereo at the host's sample rate.
    samples: VecDeque<f32>,
    primed: bool,
    /// Fractional read position (in frames) into `samples`.
    pos: f64,
    target_frames: usize,
    max_frames: usize,
}

impl Jitter {
    fn frames(&self) -> usize {
        self.samples.len() / 2
    }

    fn push(&mut self, pcm: &[u8]) {
        for s in pcm.chunks_exact(2) {
            self.samples.push_back(i16::from_le_bytes([s[0], s[1]]) as f32 / 32768.0);
        }
        if self.frames() > self.max_frames {
            let drop = (self.frames() - self.target_frames) * 2;
            self.samples.drain(..drop);
            self.pos = 0.0;
        }
    }

    /// Returns the next stereo frame, advancing by `step` source frames.
    fn next(&mut self, step: f64) -> [f32; 2] {
        if !self.primed {
            if self.frames() >= self.target_frames {
                self.primed = true;
            } else {
                return [0.0; 2];
            }
        }
        let i = self.pos as usize;
        if i + 1 >= self.frames() {
            self.primed = false; // underrun: rebuffer
            return [0.0; 2];
        }
        let t = (self.pos - i as f64) as f32;
        let a = [self.samples[i * 2], self.samples[i * 2 + 1]];
        let b = [self.samples[i * 2 + 2], self.samples[i * 2 + 3]];
        self.pos += step;
        let consumed = self.pos as usize;
        if consumed > 0 {
            self.samples.drain(..consumed * 2);
            self.pos -= consumed as f64;
        }
        [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t]
    }
}

pub struct AudioPlayer {
    jitter: Arc<Mutex<Jitter>>,
    stop: Option<Sender<()>>,
}

impl AudioPlayer {
    pub fn start(source_rate: u32) -> Result<Self> {
        let jitter = Arc::new(Mutex::new(Jitter {
            samples: VecDeque::with_capacity(source_rate as usize),
            primed: false,
            pos: 0.0,
            target_frames: (source_rate as f64 * TARGET_MS / 1000.0) as usize,
            max_frames: (source_rate as f64 * MAX_MS / 1000.0) as usize,
        }));
        let (ready_tx, ready_rx) = bounded::<Result<()>>(1);
        let (stop_tx, stop_rx) = bounded::<()>(1);
        let j = jitter.clone();
        std::thread::Builder::new().name("beam-audio-out".into()).spawn(move || {
            let started = (|| -> Result<cpal::Stream> {
                let device = cpal::default_host().default_output_device().context("no audio output device")?;
                let config = device.default_output_config().context("reading output format")?;
                let channels = config.channels() as usize;
                let step = source_rate as f64 / config.sample_rate() as f64;
                let err = |e| log::warn!("audio output error: {e}");
                macro_rules! build {
                    ($t:ty, $conv:expr) => {{
                        let j = j.clone();
                        device.build_output_stream(
                            config.config(),
                            move |out: &mut [$t], _: &_| {
                                let mut j = j.lock().unwrap();
                                for frame in out.chunks_exact_mut(channels) {
                                    let [l, r] = j.next(step);
                                    if channels == 1 {
                                        frame[0] = $conv((l + r) * 0.5);
                                    } else {
                                        frame[0] = $conv(l);
                                        frame[1] = $conv(r);
                                        for c in &mut frame[2..] {
                                            *c = $conv(0.0);
                                        }
                                    }
                                }
                            },
                            err,
                            None,
                        )
                    }};
                }
                let stream = match config.sample_format() {
                    cpal::SampleFormat::F32 => build!(f32, |v: f32| v),
                    cpal::SampleFormat::I16 => build!(i16, |v: f32| (v.clamp(-1.0, 1.0) * 32767.0) as i16),
                    other => bail!("unsupported output format {other:?}"),
                }
                .context("opening audio output")?;
                stream.play().context("starting audio output")?;
                log::info!("audio out: {} Hz device, {} Hz stream", config.sample_rate(), source_rate);
                Ok(stream)
            })();
            match started {
                Ok(stream) => {
                    let _ = ready_tx.send(Ok(()));
                    let _ = stop_rx.recv();
                    drop(stream);
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                }
            }
        })?;
        ready_rx.recv().map_err(|_| anyhow!("audio thread exited"))??;
        Ok(AudioPlayer { jitter, stop: Some(stop_tx) })
    }

    /// Queues interleaved little-endian i16 stereo PCM.
    pub fn push(&self, pcm: &[u8]) {
        self.jitter.lock().unwrap().push(pcm);
    }
}

impl Drop for AudioPlayer {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}
