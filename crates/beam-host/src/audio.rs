//! Captures whatever the host is playing ("loopback") as 16-bit stereo PCM.
//!
//! cpal handles the platform details: WASAPI loopback on Windows and Core Audio
//! process taps on macOS 14.2+. Capture follows the default output device:
//! when that changes (headphones plugged in, a monitor's speakers going to
//! sleep) or the device stops working, it reopens on whatever plays the sound
//! now. The stream keeps the sample rate it started with (the client was told
//! it), so a device with another rate is resampled to it. Surround output is
//! mixed down to stereo, so dialogue in the centre channel isn't lost.

use anyhow::{Context, Result, anyhow, bail};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, bounded, select};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Samples per channel in each network packet (5 ms at 48 kHz).
const FRAMES_PER_PACKET: usize = 240;

pub struct AudioCapture {
    pub sample_rate: u32,
    stop: Option<Sender<()>>,
}

impl AudioCapture {
    /// Starts capturing. `sink` receives interleaved stereo `i16` chunks.
    pub fn start(sink: impl FnMut(&[i16]) + Send + 'static) -> Result<Self> {
        let (ready_tx, ready_rx) = bounded::<Result<u32>>(1);
        let (stop_tx, stop_rx) = bounded::<()>(1);
        let packer = Arc::new(Mutex::new(Packer::new(Box::new(sink))));
        // The cpal stream lives on its own thread: it is not `Send` on every platform.
        std::thread::Builder::new().name("beam-audio-capture".into()).spawn(move || {
            let first = match open(&packer, None) {
                Ok(o) => o,
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                    return;
                }
            };
            let rate = first.rate;
            let _ = ready_tx.send(Ok(rate));
            follow(&stop_rx, first, "audio capture", || open(&packer, Some(rate)));
        })?;
        let sample_rate = ready_rx.recv().map_err(|_| anyhow!("audio thread exited"))??;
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

/// An open stream on the default output device.
struct Opened<S = cpal::Stream> {
    _stream: S,
    /// Which device that was, to notice when the default changes.
    device: Option<cpal::DeviceId>,
    errors: Receiver<cpal::Error>,
    rate: u32,
}

/// Captures the default output device into `packer`, resampled to `stream_rate`.
fn open(packer: &Arc<Mutex<Packer>>, stream_rate: Option<u32>) -> Result<Opened> {
    let device = cpal::default_host().default_output_device().context("no audio output device")?;
    let name = device.description().map(|d| d.name().to_string()).unwrap_or_else(|_| "the audio output".into());
    let config = device.default_output_config().context("reading output format")?;
    let channels = config.channels() as usize;
    let rate = config.sample_rate();
    packer.lock().unwrap().reset(rate, stream_rate.unwrap_or(rate));
    let (err_tx, errors) = bounded(1);
    let on_error = move |e: cpal::Error| {
        if harmless(&e) {
            log::debug!("audio capture: {e}");
        } else {
            let _ = err_tx.try_send(e);
        }
    };
    let p = packer.clone();
    let stream = match config.sample_format() {
        cpal::SampleFormat::F32 => device.build_input_stream(
            config.config(),
            move |data: &[f32], _: &_| {
                let mut p = p.lock().unwrap();
                for f in data.chunks_exact(channels) {
                    p.push(downmix(f));
                }
            },
            on_error,
            None,
        ),
        cpal::SampleFormat::I16 => device.build_input_stream(
            config.config(),
            move |data: &[i16], _: &_| {
                let mut p = p.lock().unwrap();
                let mut frame = [0.0f32; 8];
                for f in data.chunks_exact(channels) {
                    let n = f.len().min(8);
                    for (o, &s) in frame.iter_mut().zip(f) {
                        *o = s as f32 / 32768.0;
                    }
                    p.push(downmix(&frame[..n]));
                }
            },
            on_error,
            None,
        ),
        other => bail!("unsupported audio format {other:?}"),
    }
    .context("opening loopback capture")?;
    stream.play().context("starting loopback capture")?;
    let resampled = stream_rate.filter(|&r| r != rate).map(|r| format!(", resampled to {r} Hz")).unwrap_or_default();
    log::info!("capturing system audio from {name} ({rate} Hz, {channels} channels{resampled})");
    Ok(Opened { _stream: stream, device: device.id().ok(), errors, rate })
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

/// Receives each packet's interleaved stereo samples.
type Sink = Box<dyn FnMut(&[i16]) + Send>;

/// Turns the device's audio into packets at the stream's sample rate.
struct Packer {
    sink: Sink,
    pending: Vec<i16>,
    /// Device frames per stream frame (1.0: no resampling).
    step: f64,
    /// Where the next stream frame falls after `prev`, in device frames.
    pos: f64,
    prev: Option<[f32; 2]>,
}

impl Packer {
    fn new(sink: Sink) -> Self {
        Packer { sink, pending: Vec::with_capacity(FRAMES_PER_PACKET * 4), step: 1.0, pos: 0.0, prev: None }
    }

    fn reset(&mut self, device_rate: u32, stream_rate: u32) {
        self.step = device_rate as f64 / stream_rate.max(1) as f64;
        self.pos = 0.0;
        self.prev = None;
    }

    fn push(&mut self, frame: [f32; 2]) {
        if self.step == 1.0 {
            return self.emit(frame);
        }
        // Linear interpolation between the last device frame and this one.
        let Some(prev) = self.prev.replace(frame) else { return };
        while self.pos < 1.0 {
            let t = self.pos as f32;
            self.emit([prev[0] + (frame[0] - prev[0]) * t, prev[1] + (frame[1] - prev[1]) * t]);
            self.pos += self.step;
        }
        self.pos -= 1.0;
    }

    fn emit(&mut self, [l, r]: [f32; 2]) {
        self.pending.extend_from_slice(&[to_i16(l), to_i16(r)]);
        if self.pending.len() >= FRAMES_PER_PACKET * 2 {
            (self.sink)(&self.pending);
            self.pending.clear();
        }
    }
}

/// Stereo from one frame of the device's channels, in Windows's order
/// (front left, front right, centre, LFE, back/side left, right, ...).
fn downmix(f: &[f32]) -> [f32; 2] {
    const H: f32 = std::f32::consts::FRAC_1_SQRT_2;
    match f.len() {
        0 => [0.0; 2],
        1 => [f[0]; 2],
        4 => [f[0] + H * f[2], f[1] + H * f[3]],
        6 => [f[0] + H * (f[2] + f[4]), f[1] + H * (f[2] + f[5])],
        8 => [f[0] + H * (f[2] + f[4] + f[6]), f[1] + H * (f[2] + f[5] + f[7])],
        _ => [f[0], f[1]],
    }
}

fn to_i16(v: f32) -> i16 {
    (v.clamp(-1.0, 1.0) * 32767.0) as i16
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packer() -> (Packer, Arc<Mutex<Vec<i16>>>) {
        let out = Arc::new(Mutex::new(Vec::new()));
        let o = out.clone();
        (Packer::new(Box::new(move |pcm: &[i16]| o.lock().unwrap().extend_from_slice(pcm))), out)
    }

    #[test]
    fn same_rate_passes_through() {
        let (mut p, out) = packer();
        p.reset(48_000, 48_000);
        for i in 0..FRAMES_PER_PACKET {
            p.push([i as f32 / 1000.0, -(i as f32) / 1000.0]);
        }
        let out = out.lock().unwrap();
        assert_eq!(out.len(), FRAMES_PER_PACKET * 2);
        assert_eq!(out[2 * 100], to_i16(0.1));
        assert_eq!(out[2 * 100 + 1], to_i16(-0.1));
    }

    /// A 44.1 kHz device (after headphones were plugged in, say) still makes a
    /// 48 kHz stream: the right number of samples, and a tone stays that tone.
    #[test]
    fn another_device_rate_is_resampled_to_the_stream_rate() {
        let (mut p, out) = packer();
        p.reset(44_100, 48_000);
        let tone = |t: f64| (t * 440.0 * std::f64::consts::TAU).sin() as f32 * 0.5;
        for i in 0..44_100 {
            let v = tone(i as f64 / 44_100.0);
            p.push([v, v]);
        }
        let out = out.lock().unwrap();
        let frames = out.len() / 2;
        assert!((48_000 - FRAMES_PER_PACKET..=48_000).contains(&frames), "{frames} frames");
        let worst = (0..frames).map(|i| (out[i * 2] as f32 / 32767.0 - tone(i as f64 / 48_000.0)).abs()).fold(0.0, f32::max);
        assert!(worst < 0.01, "off by up to {worst}");
    }

    /// A stream that dies (its device unplugged) is opened again, and
    /// stopping still stops promptly while that goes on.
    #[test]
    fn a_failed_stream_is_reopened() {
        use std::sync::atomic::{AtomicU32, Ordering};
        let device = cpal::default_host().default_output_device().and_then(|d| d.id().ok());
        let (stop_tx, stop_rx) = bounded(1);
        let (err_tx, errors) = bounded(1);
        err_tx.send(cpal::Error::from(cpal::ErrorKind::DeviceNotAvailable)).unwrap();
        let first = Opened { _stream: (), device: device.clone(), errors, rate: 48_000 };
        let opens = Arc::new(AtomicU32::new(0));
        let o = opens.clone();
        let follower = std::thread::spawn(move || {
            let mut alive = Vec::new();
            follow(&stop_rx, first, "test capture", || {
                o.fetch_add(1, Ordering::SeqCst);
                let (tx, errors) = bounded(1);
                alive.push(tx);
                Ok(Opened { _stream: (), device: device.clone(), errors, rate: 48_000 })
            });
        });
        std::thread::sleep(Duration::from_millis(1200));
        assert_eq!(opens.load(Ordering::SeqCst), 1, "reopened once");
        let t = Instant::now();
        stop_tx.send(()).unwrap();
        follower.join().unwrap();
        assert!(t.elapsed() < Duration::from_millis(100), "stopping took {:?}", t.elapsed());
    }

    #[test]
    fn glitches_are_not_failures() {
        assert!(harmless(&cpal::Error::from(cpal::ErrorKind::Xrun)));
        assert!(!harmless(&cpal::Error::from(cpal::ErrorKind::StreamInvalidated)));
        assert!(!harmless(&cpal::Error::from(cpal::ErrorKind::DeviceNotAvailable)));
    }

    #[test]
    fn surround_keeps_the_centre_channel() {
        // Dialogue only in the centre channel of 5.1 and 7.1.
        let five_one = [0.0, 0.0, 0.5, 0.0, 0.0, 0.0];
        let seven_one = [0.0, 0.0, 0.5, 0.0, 0.0, 0.0, 0.0, 0.0];
        for f in [&five_one[..], &seven_one[..]] {
            let [l, r] = downmix(f);
            assert!(l > 0.3 && r > 0.3, "{l} {r}");
        }
        assert_eq!(downmix(&[0.25, -0.25]), [0.25, -0.25]);
    }
}
