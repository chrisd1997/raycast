//! Plays the host's audio through the default output device.
//!
//! Packets go into a small jitter buffer; the output callback resamples from the
//! host's rate to the device's rate, so any device works. Latency is capped by
//! dropping audio when the buffer grows (clock drift between machines).
//!
//! Playback follows the default output device: when that changes (headphones
//! plugged in, a headset turned off) or the device stops working, it reopens
//! on whatever is the default now, instead of going quiet for the rest of the
//! session.

use anyhow::{Context, Result, anyhow, bail};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, bounded, select};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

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
        for s in pcm.as_chunks::<2>().0 {
            self.samples.push_back(i16::from_le_bytes(*s) as f32 / 32768.0);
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
        // The cpal stream lives on its own thread: it is not `Send` on every platform.
        std::thread::Builder::new().name("beam-audio-out".into()).spawn(move || {
            let first = match open(&j, source_rate) {
                Ok(o) => o,
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                    return;
                }
            };
            let _ = ready_tx.send(Ok(()));
            follow(&stop_rx, first, "audio output", || open(&j, source_rate));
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

/// An open stream on the default output device.
struct Opened<S = cpal::Stream> {
    _stream: S,
    /// Which device that was, to notice when the default changes.
    device: Option<cpal::DeviceId>,
    errors: Receiver<cpal::Error>,
}

/// Plays `jitter` (at `source_rate`) on the default output device.
fn open(jitter: &Arc<Mutex<Jitter>>, source_rate: u32) -> Result<Opened> {
    let device = cpal::default_host().default_output_device().context("no audio output device")?;
    let name = device.description().map(|d| d.name().to_string()).unwrap_or_else(|_| "the audio output".into());
    let config = device.default_output_config().context("reading output format")?;
    let channels = config.channels() as usize;
    let step = source_rate as f64 / config.sample_rate() as f64;
    let (err_tx, errors) = bounded(1);
    macro_rules! build {
        ($t:ty, $conv:expr) => {{
            let j = jitter.clone();
            let err_tx = err_tx.clone();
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
                move |e: cpal::Error| {
                    if harmless(&e) {
                        log::debug!("audio output: {e}");
                    } else {
                        let _ = err_tx.try_send(e);
                    }
                },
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
    log::info!("audio out: {name}, {} Hz device, {} Hz stream", config.sample_rate(), source_rate);
    Ok(Opened { _stream: stream, device: device.id().ok(), errors })
}

/// Keeps `current` going until `stop`, reopening it when it fails or when the
/// default output device changes.
fn follow<S>(stop: &Receiver<()>, mut current: Opened<S>, what: &str, mut open: impl FnMut() -> Result<Opened<S>>) {
    let mut opened_at = Instant::now();
    let mut backoff = Duration::from_millis(250);
    loop {
        let ended = watch(stop, &current);
        drop(current);
        match ended {
            Ended::Stopped => return,
            Ended::Moved => log::info!("the default audio output changed; {what} moves to it"),
            Ended::Failed(e) => {
                log::warn!("{what} stopped ({e}); reopening");
                // A device that fails again straight away is retried less and less often.
                backoff = if opened_at.elapsed() > Duration::from_secs(10) {
                    Duration::from_millis(250)
                } else {
                    (backoff * 2).min(Duration::from_secs(10))
                };
                if !wait(stop, backoff) {
                    return;
                }
            }
        }
        let mut told = false;
        current = loop {
            match open() {
                Ok(o) => break o,
                Err(e) => {
                    if !told {
                        log::warn!("{what} can't reopen yet ({e:#}); trying every second");
                        told = true;
                    }
                    if !wait(stop, Duration::from_secs(1)) {
                        return;
                    }
                }
            }
        };
        opened_at = Instant::now();
    }
}

enum Ended {
    Stopped,
    Failed(String),
    Moved,
}

fn watch<S>(stop: &Receiver<()>, current: &Opened<S>) -> Ended {
    loop {
        select! {
            recv(stop) -> _ => return Ended::Stopped,
            recv(current.errors) -> e => return Ended::Failed(e.map_or_else(|_| "the stream closed".into(), |e| e.to_string())),
            default(Duration::from_secs(1)) => {}
        }
        let default = cpal::default_host().default_output_device().and_then(|d| d.id().ok());
        if default.is_some() && default != current.device {
            return Ended::Moved;
        }
    }
}

/// Errors after which the stream carries on by itself: a glitch (common in
/// loopback capture, after silence), or cpal having already followed a new
/// default device. Anything else means the stream is gone.
fn harmless(e: &cpal::Error) -> bool {
    matches!(e.kind(), cpal::ErrorKind::Xrun | cpal::ErrorKind::DeviceChanged | cpal::ErrorKind::RealtimeDenied)
}

/// Waits `time` unless stopped first; false once stopped.
fn wait(stop: &Receiver<()>, time: Duration) -> bool {
    matches!(stop.recv_timeout(time), Err(RecvTimeoutError::Timeout))
}
