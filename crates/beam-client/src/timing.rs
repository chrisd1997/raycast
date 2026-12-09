//! Finds hitches (unusually long waits between pictures on screen) and works
//! out where the time went, so the stats overlay can say *why* it stuttered.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// When one frame passed each stage on its way to the screen.
#[derive(Debug, Clone, Copy)]
pub struct FrameTiming {
    /// When the host captured it, on the host's clock (µs since session start, wraps).
    pub capture_us: u32,
    pub first_packet: Instant,
    /// All of its data was here (after any repair).
    pub received: Instant,
    pub decoded: Instant,
    /// The first frame after waiting for a fresh keyframe.
    pub after_loss: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    /// Not a hitch.
    None,
    /// The frame was captured on time but reached us late.
    Network,
    /// Packets were lost beyond repair; we waited for a fresh keyframe.
    Lost,
    /// The host produced no frame for a while although you were using it.
    Host,
    /// Decoding or showing it on this computer was slow.
    Client,
}

#[derive(Debug, Clone, Copy)]
pub struct FrameSample {
    /// Time since the previous picture was shown.
    pub interval_ms: f32,
    pub cause: Cause,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct HitchCounts {
    pub network: u32,
    pub lost: u32,
    pub host: u32,
    pub client: u32,
}

/// Samples kept for the graph (about 4 s at 60 fps).
pub const HISTORY: usize = 240;

pub struct HitchMeter {
    prev: Option<(FrameTiming, Instant)>,
    threshold: Duration,
    pub samples: VecDeque<FrameSample>,
    pub counts: HitchCounts,
}

impl HitchMeter {
    pub fn new(fps: u32) -> Self {
        let interval = Duration::from_secs_f64(1.0 / fps.max(1) as f64);
        HitchMeter {
            prev: None,
            // Three frames at 60 fps; never less than 50 ms.
            threshold: (interval * 5 / 2).max(Duration::from_millis(50)),
            samples: VecDeque::with_capacity(HISTORY),
            counts: HitchCounts::default(),
        }
    }

    /// Records a picture shown at `shown`. `input_during(a, b)` tells whether the
    /// user was moving the mouse or typing between `a` and `b`: without input a
    /// pause in frames just means nothing on screen changed.
    pub fn on_shown(&mut self, t: FrameTiming, shown: Instant, input_during: impl Fn(Instant, Instant) -> bool) {
        let Some((p, p_shown)) = self.prev.replace((t, shown)) else { return };
        let gap = shown.saturating_duration_since(p_shown);
        let host_gap = Duration::from_micros(t.capture_us.wrapping_sub(p.capture_us) as u64);
        let mut cause = Cause::None;
        if gap > self.threshold {
            let unexplained = gap.saturating_sub(host_gap);
            if t.after_loss {
                cause = Cause::Lost;
            } else if unexplained < self.threshold / 2 {
                // The host itself left this gap. Only a hitch if you were using it
                // throughout (otherwise the screen simply didn't change).
                let before = p_shown.checked_sub(Duration::from_millis(60)).unwrap_or(p_shown);
                let was_active = input_during(before, p_shown) && input_during(p_shown, shown);
                if was_active && host_gap > self.threshold {
                    cause = Cause::Host;
                }
            } else {
                // Extra time beyond the host's spacing: arrival or local processing?
                let arrival = t.received.saturating_duration_since(p.received).saturating_sub(host_gap);
                let latency = shown.saturating_duration_since(t.received);
                let prev_latency = p_shown.saturating_duration_since(p.received);
                let local = latency.saturating_sub(prev_latency);
                cause = if local > arrival { Cause::Client } else { Cause::Network };
            }
        }
        match cause {
            Cause::Network => self.counts.network += 1,
            Cause::Lost => self.counts.lost += 1,
            Cause::Host => self.counts.host += 1,
            Cause::Client => self.counts.client += 1,
            Cause::None => {}
        }
        if self.samples.len() == HISTORY {
            self.samples.pop_front();
        }
        self.samples.push_back(FrameSample { interval_ms: gap.as_secs_f32() * 1000.0, cause });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    /// Feeds frames captured every `capture_ms`, received with `delay` extra
    /// latency, and returns the cause recorded for the last one.
    fn run(frames: &[(u32, u64, u64, bool)], input: bool) -> (Cause, HitchCounts) {
        // (capture ms, received ms, shown ms, after_loss)
        let base = Instant::now();
        let mut m = HitchMeter::new(60);
        for &(cap, recv, shown, after_loss) in frames {
            let t = FrameTiming {
                capture_us: cap * 1000,
                first_packet: base + MS * recv as u32,
                received: base + MS * recv as u32,
                decoded: base + MS * shown as u32,
                after_loss,
            };
            m.on_shown(t, base + MS * shown as u32, |_, _| input);
        }
        (m.samples.back().unwrap().cause, m.counts)
    }

    #[test]
    fn steady_stream_has_no_hitches() {
        let frames: Vec<_> = (0..10).map(|i| (i * 16, 5 + i as u64 * 16, 7 + i as u64 * 16, false)).collect();
        assert_eq!(run(&frames, true).0, Cause::None);
    }

    #[test]
    fn late_arrival_is_network() {
        // Captured 16 ms apart, but the second arrived 90 ms after the first.
        assert_eq!(run(&[(0, 5, 7, false), (16, 95, 97, false)], true).0, Cause::Network);
    }

    #[test]
    fn keyframe_wait_is_lost() {
        assert_eq!(run(&[(0, 5, 7, false), (100, 105, 107, true)], true).0, Cause::Lost);
    }

    #[test]
    fn host_pause_while_using_it_is_host() {
        assert_eq!(run(&[(0, 5, 7, false), (120, 125, 127, false)], true).0, Cause::Host);
    }

    #[test]
    fn host_pause_without_input_is_just_a_still_screen() {
        assert_eq!(run(&[(0, 5, 7, false), (120, 125, 127, false)], false).0, Cause::None);
    }

    #[test]
    fn slow_display_is_client() {
        // Arrived on time, shown 80 ms late.
        assert_eq!(run(&[(0, 5, 7, false), (16, 21, 101, false)], true).0, Cause::Client);
    }
}
