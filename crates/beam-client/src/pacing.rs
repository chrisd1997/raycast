//! Decoded pictures waiting for the screen, and which one to show next.
//!
//! Showing only the newest picture at each screen refresh throws away every
//! picture that arrives in the same refresh as the one after it. Wi-Fi
//! delivers in bursts, so at 120 fps a Mac threw away 10-20 pictures a second
//! that way, each one a visible hitch. Paced, pictures go to the screen in
//! order, one per refresh; only a picture that has waited too long is skipped,
//! which keeps the delay this adds small.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Most pictures kept while nothing draws them (a hidden window, say).
const MAX_WAITING: usize = 4;

/// Running a refresh behind for this long without catching up on its own
/// (the stream is a touch faster than the screen): skip one to catch up.
const BEHIND_FOR: Duration = Duration::from_secs(1);

pub struct Pictures<T> {
    waiting: VecDeque<(Instant, T)>,
    /// Since when every picture shown had another one waiting behind it.
    behind_since: Option<Instant>,
    /// Pictures thrown away without being shown.
    pub skipped: u64,
}

impl<T> Default for Pictures<T> {
    fn default() -> Self {
        Pictures { waiting: VecDeque::with_capacity(MAX_WAITING), behind_since: None, skipped: 0 }
    }
}

impl<T> Pictures<T> {
    /// Adds a picture that became ready at `ready`.
    pub fn push(&mut self, ready: Instant, picture: T) {
        if self.waiting.len() == MAX_WAITING {
            self.skip();
        }
        self.waiting.push_back((ready, picture));
    }

    /// The picture to show now, if any.
    ///
    /// With a `budget`, the oldest picture that hasn't waited longer than that
    /// (call again at the next refresh while [`Pictures::is_empty`] is false).
    /// Without one, the newest picture: the rest are skipped.
    pub fn take(&mut self, now: Instant, budget: Option<Duration>) -> Option<T> {
        let fresh = |ready: Instant| budget.is_some_and(|b| now.saturating_duration_since(ready) <= b);
        while self.waiting.len() > 1 && !fresh(self.waiting[0].0) {
            self.skip();
        }
        if self.waiting.len() > 1 {
            let since = *self.behind_since.get_or_insert(now);
            if now.saturating_duration_since(since) >= BEHIND_FOR {
                self.skip();
                self.behind_since = None;
            }
        } else {
            self.behind_since = None;
        }
        self.waiting.pop_front().map(|(_, p)| p)
    }

    pub fn is_empty(&self) -> bool {
        self.waiting.is_empty()
    }

    fn skip(&mut self) {
        self.waiting.pop_front();
        self.skipped += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);
    /// 1.5 refreshes at 120 Hz.
    const BUDGET: Option<Duration> = Some(Duration::from_micros(12_500));

    #[test]
    fn unpaced_shows_the_newest() {
        let t = Instant::now();
        let mut p = Pictures::default();
        for i in 0..3 {
            p.push(t + MS * i, i);
        }
        assert_eq!(p.take(t + MS * 3, None), Some(2));
        assert_eq!(p.skipped, 2);
        assert!(p.is_empty());
    }

    #[test]
    fn a_burst_is_shown_in_order() {
        // Two pictures 1 ms apart: the second waits for the next refresh.
        let t = Instant::now();
        let mut p = Pictures::default();
        p.push(t, 'a');
        p.push(t + MS, 'b');
        assert_eq!(p.take(t + MS * 2, BUDGET), Some('a'));
        assert!(!p.is_empty());
        assert_eq!(p.take(t + MS * 10, BUDGET), Some('b'));
        assert_eq!(p.skipped, 0);
    }

    #[test]
    fn a_picture_that_waited_too_long_is_skipped_for_a_newer_one() {
        let t = Instant::now();
        let mut p = Pictures::default();
        p.push(t, 'a');
        p.push(t + MS * 9, 'b');
        assert_eq!(p.take(t + MS * 14, BUDGET), Some('b'));
        assert_eq!(p.skipped, 1);
    }

    #[test]
    fn the_last_picture_is_shown_however_old() {
        let t = Instant::now();
        let mut p = Pictures::default();
        p.push(t, 'a');
        assert_eq!(p.take(t + MS * 100, BUDGET), Some('a'));
    }

    #[test]
    fn running_behind_for_a_second_catches_up() {
        // One picture per 8 ms refresh, but always one waiting behind it.
        let t = Instant::now();
        let mut p = Pictures::default();
        p.push(t, 0u32);
        let mut skipped_at = None;
        for i in 1..200u32 {
            let now = t + MS * (8 * i);
            p.push(now, i);
            p.take(now, BUDGET);
            if p.skipped > 0 {
                skipped_at = Some(i);
                break;
            }
        }
        let i = skipped_at.expect("caught up");
        assert!((120..=130).contains(&i), "caught up after {i} refreshes");
        assert!(p.is_empty());
    }

    #[test]
    fn a_hidden_window_keeps_only_a_few() {
        let t = Instant::now();
        let mut p = Pictures::default();
        for i in 0..10 {
            p.push(t + MS * i, i);
        }
        assert_eq!(p.skipped, 6);
        assert_eq!(p.take(t + MS * 10, None), Some(9));
    }
}
