//! Detects that the host was suspended (or the worker otherwise frozen)
//! between two iterations of the service loop.
//!
//! "The loop has not run for a while" is not evidence of that: an idle
//! worker deliberately blocks in the endpoint for as long as nothing is due,
//! which can be hours. And the monotonic clock alone cannot see a suspend on
//! macOS and Linux, where it stops while the machine sleeps. So two
//! independent signs are used, either of which is sufficient:
//!
//! * the wall clock advanced much further than the monotonic clock: time
//!   passed while the monotonic clock (and therefore this process) stood
//!   still;
//! * the monotonic clock advanced much further than the wait we asked for:
//!   on platforms whose monotonic clock keeps counting through a suspend
//!   (Windows), a wait bounded by `intended` overran it.
//!
//! An intentional long block satisfies neither: both clocks advance together
//! and by no more than was asked. A forward step of the wall clock of more
//! than [`THRESHOLD`] is indistinguishable from the first sign and is
//! reported as a suspend; a backward step is ignored.
use std::time::{Duration, Instant, SystemTime};

/// How far the clocks must disagree. Calls do not survive a gap this long:
/// T.30 timers and media watchdogs have expired on the peer's side.
const THRESHOLD: Duration = Duration::from_secs(30);

/// `monotonic` and `wall` are the time elapsed on each clock over one loop
/// iteration (`wall` is `None` if the wall clock went backwards); `intended`
/// is the longest the iteration meant to block.
pub(super) fn suspended(monotonic: Duration, wall: Option<Duration>, intended: Duration) -> bool {
    let clock_stood_still = wall.is_some_and(|wall| wall > monotonic.saturating_add(THRESHOLD));
    let overslept = monotonic > intended.saturating_add(THRESHOLD);
    clock_stood_still || overslept
}

/// Measures one service-loop iteration on both clocks.
pub(super) struct SuspendClock {
    monotonic: Instant,
    wall: SystemTime,
    intended: Duration,
}

impl SuspendClock {
    pub(super) fn start() -> Self {
        Self {
            monotonic: Instant::now(),
            wall: SystemTime::now(),
            intended: Duration::ZERO,
        }
    }

    /// The worker is about to block for at most `timeout`.
    pub(super) fn expect_wait(&mut self, timeout: Duration) {
        self.intended = timeout;
    }

    /// Whether the host was suspended since the previous lap (or `start`).
    /// Begins the next measurement.
    pub(super) fn lap(&mut self) -> bool {
        let suspended = suspended(
            self.monotonic.elapsed(),
            self.wall.elapsed().ok(),
            self.intended,
        );
        *self = Self::start();
        suspended
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn secs(seconds: u64) -> Duration {
        Duration::from_secs(seconds)
    }

    #[test]
    fn an_intentional_long_block_is_never_a_suspend() {
        // A listener with nothing due blocks for up to a day. The first
        // INVITE after hours of idleness must not be mistaken for a wake-up.
        for idle in [secs(31), secs(3600), secs(86_400)] {
            assert!(!suspended(idle, Some(idle), secs(86_400)));
            // Returning early, or a little late, is equally unremarkable.
            assert!(!suspended(idle, Some(idle + secs(2)), idle));
            assert!(!suspended(idle + secs(29), Some(idle + secs(29)), idle));
        }
        assert!(!suspended(
            Duration::ZERO,
            Some(Duration::ZERO),
            Duration::ZERO
        ));
        assert!(!suspended(
            Duration::from_millis(20),
            Some(secs(29)),
            Duration::from_millis(20)
        ));
    }

    #[test]
    fn wall_clock_running_ahead_of_a_stopped_monotonic_clock_is_a_suspend() {
        // macOS/Linux: the monotonic clock does not advance while asleep.
        assert!(suspended(
            Duration::from_millis(20),
            Some(secs(600)),
            Duration::from_millis(20)
        ));
        // Even in the middle of a long intended block.
        assert!(suspended(secs(100), Some(secs(100 + 31)), secs(86_400)));
        assert!(!suspended(secs(100), Some(secs(100 + 30)), secs(86_400)));
    }

    #[test]
    fn overrunning_the_requested_wait_is_a_suspend_where_monotonic_time_keeps_counting() {
        // Windows: both clocks advance through the suspend.
        assert!(suspended(secs(600), Some(secs(600)), secs(5)));
        assert!(suspended(secs(36), Some(secs(36)), secs(5)));
        assert!(!suspended(secs(35), Some(secs(35)), secs(5)));
    }

    #[test]
    fn a_wall_clock_set_backwards_is_not_a_suspend() {
        assert!(!suspended(secs(10), None, secs(10)));
        assert!(!suspended(secs(10), Some(Duration::ZERO), secs(10)));
        // Oversleeping is still detected without a usable wall clock.
        assert!(suspended(secs(100), None, secs(10)));
    }

    #[test]
    fn a_lap_measures_from_the_previous_lap() {
        let mut clock = SuspendClock::start();
        clock.expect_wait(secs(86_400));
        assert!(!clock.lap());
        assert_eq!(clock.intended, Duration::ZERO);
        // Pretend the last lap began long ago on the wall clock only.
        clock.wall = SystemTime::now() - secs(120);
        assert!(clock.lap());
        assert!(!clock.lap());
    }
}
