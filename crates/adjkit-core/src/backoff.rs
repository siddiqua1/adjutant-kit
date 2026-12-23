//! Retry delays that work the same in threads, async tasks, and tests.
//!
//! Nothing here reads a clock or sleeps. A [`Backoff`] only says how long to wait next, so any
//! loop can use it and tests can check the delays directly.

use std::time::Duration;

/// How long to wait before each retry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackoffPolicy {
    kind: Kind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Kind {
    Doubling { initial: Duration, max: Duration },
    Schedule(Vec<Duration>),
}

impl BackoffPolicy {
    /// Shortest delay a policy produces, so that a zero delay cannot cause a busy loop.
    pub const MIN_DELAY: Duration = Duration::from_millis(1);

    /// Starts at `initial` and doubles after every failure until it reaches `max`.
    ///
    /// A `max` below `initial` is raised to `initial`.
    #[must_use]
    pub fn doubling(initial: Duration, max: Duration) -> Self {
        let initial = initial.max(Self::MIN_DELAY);
        Self {
            kind: Kind::Doubling {
                initial,
                max: max.max(initial),
            },
        }
    }

    /// Waits the same time before every retry.
    #[must_use]
    pub fn fixed(delay: Duration) -> Self {
        Self::doubling(delay, delay)
    }

    /// Waits for each listed delay in turn, then keeps repeating the last one.
    ///
    /// An empty list behaves like [`BackoffPolicy::default`].
    #[must_use]
    pub fn schedule(delays: impl IntoIterator<Item = Duration>) -> Self {
        let delays: Vec<Duration> = delays
            .into_iter()
            .map(|delay| delay.max(Self::MIN_DELAY))
            .collect();
        if delays.is_empty() {
            return Self::default();
        }
        Self {
            kind: Kind::Schedule(delays),
        }
    }

    /// Returns the delay after `failures` earlier failures; zero gives the first delay.
    #[must_use]
    pub fn delay(&self, failures: u32) -> Duration {
        match &self.kind {
            Kind::Doubling { initial, max } => 2_u32
                .checked_pow(failures)
                .and_then(|factor| initial.checked_mul(factor))
                .map_or(*max, |delay| delay.min(*max)),
            Kind::Schedule(delays) => {
                let index = usize::try_from(failures).unwrap_or(usize::MAX);
                delays[index.min(delays.len() - 1)]
            }
        }
    }

    /// Starts counting failures from zero.
    #[must_use]
    pub const fn start(self) -> Backoff {
        Backoff {
            policy: self,
            failures: 0,
        }
    }
}

impl Default for BackoffPolicy {
    /// Two seconds, doubling to one minute.
    fn default() -> Self {
        Self::doubling(Duration::from_secs(2), Duration::from_secs(60))
    }
}

/// Counts failures in a row and gives the matching delay.
///
/// ```
/// use std::time::Duration;
/// use adjkit_core::BackoffPolicy;
///
/// let mut backoff = BackoffPolicy::default().start();
/// assert_eq!(backoff.next_delay(), Duration::from_secs(2));
/// assert_eq!(backoff.next_delay(), Duration::from_secs(4));
/// backoff.reset();
/// assert_eq!(backoff.next_delay(), Duration::from_secs(2));
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Backoff {
    policy: BackoffPolicy,
    failures: u32,
}

impl Backoff {
    /// Records a failure and returns how long to wait before the next attempt.
    pub fn next_delay(&mut self) -> Duration {
        let delay = self.current_delay();
        self.failures = self.failures.saturating_add(1);
        delay
    }

    /// Returns the delay that [`Self::next_delay`] would give, without recording a failure.
    #[must_use]
    pub fn current_delay(&self) -> Duration {
        self.policy.delay(self.failures)
    }

    /// Returns how many failures in a row have been recorded.
    #[must_use]
    pub const fn failures(&self) -> u32 {
        self.failures
    }

    /// Starts over at the first delay; call this after a success.
    pub const fn reset(&mut self) {
        self.failures = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn delays(policy: BackoffPolicy, count: usize) -> Vec<Duration> {
        let mut backoff = policy.start();
        (0..count).map(|_| backoff.next_delay()).collect()
    }

    fn secs(values: &[u64]) -> Vec<Duration> {
        values.iter().copied().map(Duration::from_secs).collect()
    }

    #[test]
    fn default_doubles_to_one_minute() {
        assert_eq!(
            delays(BackoffPolicy::default(), 8),
            secs(&[2, 4, 8, 16, 32, 60, 60, 60])
        );
    }

    #[test]
    fn schedule_repeats_its_last_delay() {
        let policy = BackoffPolicy::schedule(secs(&[30, 60, 120]));
        assert_eq!(delays(policy, 5), secs(&[30, 60, 120, 120, 120]));
        assert_eq!(BackoffPolicy::schedule([]), BackoffPolicy::default());
    }

    #[test]
    fn reset_starts_over() {
        let mut backoff = BackoffPolicy::fixed(Duration::from_secs(5)).start();
        assert_eq!(backoff.next_delay(), Duration::from_secs(5));
        assert_eq!(backoff.next_delay(), Duration::from_secs(5));
        assert_eq!(backoff.failures(), 2);
        backoff.reset();
        assert_eq!(backoff.failures(), 0);

        let mut backoff = BackoffPolicy::default().start();
        backoff.next_delay();
        assert_eq!(backoff.current_delay(), Duration::from_secs(4));
        backoff.reset();
        assert_eq!(backoff.current_delay(), Duration::from_secs(2));
    }

    #[test]
    fn unusable_bounds_never_give_a_zero_or_overflowing_delay() {
        assert_eq!(
            delays(BackoffPolicy::doubling(Duration::ZERO, Duration::ZERO), 2),
            vec![BackoffPolicy::MIN_DELAY; 2]
        );
        assert_eq!(
            delays(
                BackoffPolicy::doubling(Duration::from_secs(10), Duration::from_secs(1)),
                2
            ),
            secs(&[10, 10])
        );
        assert_eq!(
            BackoffPolicy::schedule([Duration::ZERO]).delay(0),
            BackoffPolicy::MIN_DELAY
        );
        assert_eq!(
            BackoffPolicy::default().delay(u32::MAX),
            Duration::from_secs(60)
        );
        assert_eq!(
            BackoffPolicy::doubling(Duration::MAX, Duration::MAX).delay(3),
            Duration::MAX
        );
    }
}
