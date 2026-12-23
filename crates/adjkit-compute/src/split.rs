//! Divides work between the processor and a graphics card.

use std::time::Duration;

/// Weight of the newest measurement.
const NEW_WEIGHT: f64 = 0.35;

/// When a graphics card is worth using.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SplitConfig {
    /// The graphics card never gets fewer items than this, because starting it takes time.
    pub min_items: usize,
    /// Most items for a graphics card whose speed is not known.
    pub max_trial_items: usize,
    /// A graphics card that was too slow gets another trial after this many batches.
    pub trial_interval: u32,
}

impl Default for SplitConfig {
    fn default() -> Self {
        Self {
            min_items: 1024,
            max_trial_items: 8192,
            trial_interval: 8,
        }
    }
}

/// Divides batches so that the processor and the graphics card finish at the same time.
///
/// It learns the speed of both from the batches. Call [`Self::gpu_items`] for every batch and
/// report the results with [`Self::cpu_took`] and [`Self::gpu_took`] or [`Self::gpu_failed`].
///
/// ```
/// use std::time::Duration;
///
/// use adjkit_compute::{AdaptiveSplit, SplitConfig};
///
/// let mut split = AdaptiveSplit::new(SplitConfig::default());
/// for _ in 0..10 {
///     let gpu = split.gpu_items(100_000, 0);
///     let cpu = 100_000 - gpu;
///     // This graphics card is three times as fast.
///     split.gpu_took(gpu, Duration::from_micros(gpu as u64));
///     split.cpu_took(cpu, Duration::from_micros(3 * cpu as u64));
/// }
/// assert_eq!(split.gpu_items(100_000, 0), 75_000);
/// ```
#[derive(Debug, Clone)]
pub struct AdaptiveSplit {
    config: SplitConfig,
    /// Items per second.
    cpu_speed: Option<f64>,
    /// Items per second, zero after a failure.
    gpu_speed: Option<f64>,
    is_gpu_warm: bool,
    batches_without_gpu: u32,
}

impl AdaptiveSplit {
    /// Creates a split that does not know anything yet.
    #[must_use]
    pub const fn new(config: SplitConfig) -> Self {
        Self {
            config,
            cpu_speed: None,
            gpu_speed: None,
            is_gpu_warm: false,
            batches_without_gpu: 0,
        }
    }

    /// Returns how many items of the next batch the graphics card should get.
    ///
    /// `for_both` items can run on either side. `for_cpu` items cannot run on the graphics card,
    /// but they keep the processor busy.
    #[must_use]
    pub fn gpu_items(&mut self, for_both: usize, for_cpu: usize) -> usize {
        let config = self.config;
        let min_items = config.min_items.max(1);
        if for_both < min_items {
            return 0;
        }
        // The processor also works on part of a trial batch, to learn its speed.
        let trial = (for_both / 4)
            .min(config.max_trial_items)
            .max(min_items)
            .min(for_both);
        let Some(gpu_speed) = self.gpu_speed else {
            return trial;
        };
        let Some(cpu_speed) = self.cpu_speed else {
            return (for_both / 2).max(min_items).min(for_both);
        };
        let share = gpu_speed / (gpu_speed + cpu_speed);
        let items = portion(for_both.saturating_add(for_cpu), share).min(for_both);
        if items >= min_items {
            self.batches_without_gpu = 0;
            return items;
        }
        self.batches_without_gpu += 1;
        if self.batches_without_gpu < config.trial_interval {
            return 0;
        }
        self.batches_without_gpu = 0;
        trial
    }

    /// Reports how long the processor took.
    pub fn cpu_took(&mut self, items: usize, time: Duration) {
        update(&mut self.cpu_speed, items, time);
    }

    /// Reports how long the graphics card took.
    pub fn gpu_took(&mut self, items: usize, time: Duration) {
        // The first time includes preparations, such as compiling the program for the card.
        if self.is_gpu_warm {
            update(&mut self.gpu_speed, items, time);
        }
        self.is_gpu_warm |= items > 0;
    }

    /// Reports that the graphics card did not deliver a result. It gets a break after that.
    pub const fn gpu_failed(&mut self) {
        self.gpu_speed = Some(0.0);
        self.batches_without_gpu = 0;
    }
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    reason = "batches are small enough, and the share is between 0 and 1"
)]
fn portion(items: usize, share: f64) -> usize {
    (items as f64 * share).round() as usize
}

#[expect(clippy::cast_precision_loss, reason = "batches are small enough")]
fn update(speed: &mut Option<f64>, items: usize, time: Duration) {
    let seconds = time.as_secs_f64();
    if items == 0 || seconds <= 0.0 {
        return;
    }
    let measured = items as f64 / seconds;
    *speed = Some(match *speed {
        // Nothing can be learned from zero, which stands for a failure.
        Some(speed) if speed > 0.0 => speed + NEW_WEIGHT * (measured - speed),
        _ => measured,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const BATCH: usize = 100_000;
    /// The processor needs one microsecond per item.
    const CPU_NANOS: u64 = 1000;

    /// A graphics card with this many nanoseconds per item and a fixed time per start.
    #[derive(Clone, Copy)]
    struct Card {
        nanos: u64,
        start: Duration,
    }

    /// Runs one batch and returns the items and times of the processor and the graphics card.
    fn run(split: &mut AdaptiveSplit, for_cpu: usize, card: Card) -> (usize, Duration, Duration) {
        let time = |items: usize, nanos| Duration::from_nanos(items as u64 * nanos);
        let gpu = split.gpu_items(BATCH, for_cpu);
        let cpu_time = time(BATCH - gpu + for_cpu, CPU_NANOS);
        split.cpu_took(BATCH - gpu + for_cpu, cpu_time);
        let mut gpu_time = Duration::ZERO;
        if gpu > 0 {
            gpu_time = card.start + time(gpu, card.nanos);
            split.gpu_took(gpu, gpu_time);
        }
        (gpu, cpu_time, gpu_time)
    }

    #[test]
    fn both_sides_finish_at_the_same_time() {
        for (nanos, for_cpu) in [(100, 0), (100, 5_000), (900, 0), (3000, 20_000)] {
            let card = Card {
                nanos,
                start: Duration::from_micros(500),
            };
            let mut split = AdaptiveSplit::new(SplitConfig::default());
            for _ in 0..20 {
                let _ = run(&mut split, for_cpu, card);
            }
            let (gpu, cpu_time, gpu_time) = run(&mut split, for_cpu, card);
            let difference = cpu_time.abs_diff(gpu_time);
            assert!(
                gpu > 0 && difference < cpu_time / 20,
                "{gpu} items: {cpu_time:?} and {gpu_time:?}"
            );
        }
    }

    #[test]
    fn a_slow_card_only_gets_trials() {
        let mut split = AdaptiveSplit::new(SplitConfig::default());
        let card = Card {
            nanos: 1_000_000,
            start: Duration::ZERO,
        };
        let batches: Vec<usize> = (0..18).map(|_| run(&mut split, 0, card).0).collect();
        let trials: Vec<usize> = (0..18).filter(|batch| batches[*batch] > 0).collect();
        assert_eq!(trials, [0, 1, 9, 17], "{batches:?}");
        assert_eq!(batches[9], 8192);
    }

    #[test]
    fn a_failed_card_gets_another_chance() {
        let mut split = AdaptiveSplit::new(SplitConfig::default());
        let card = Card {
            nanos: 100,
            start: Duration::ZERO,
        };
        for _ in 0..5 {
            let _ = run(&mut split, 0, card);
        }
        split.gpu_failed();
        let batches: Vec<usize> = (0..9).map(|_| run(&mut split, 0, card).0).collect();
        assert_eq!(batches[..7], [0; 7]);
        assert_eq!(batches[7], 8192);
        assert!(batches[8] > BATCH / 2, "{batches:?}");
    }

    #[test]
    fn small_batches_stay_on_the_processor() {
        let mut split = AdaptiveSplit::new(SplitConfig::default());
        assert_eq!(split.gpu_items(1023, 0), 0);
        assert_eq!(split.gpu_items(1024, 0), 1024);
        assert_eq!(split.gpu_items(0, 5000), 0);
        let mut split = AdaptiveSplit::new(SplitConfig {
            min_items: 0,
            ..SplitConfig::default()
        });
        assert_eq!(split.gpu_items(0, 0), 0);
        assert_eq!(split.gpu_items(1, 0), 1);
    }
}
