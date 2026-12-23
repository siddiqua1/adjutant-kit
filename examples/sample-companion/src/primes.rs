//! Counts prime numbers in a simple and slow way.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use adjkit_core::ExecutionTarget;
use adjkit_sched::{JobContext, JobError, JobProgress};
use rayon::prelude::*;
use serde::Serialize;

/// Numbers that a thread checks before it looks whether somebody wants it to stop.
const CHUNK: u64 = 20_000;

/// How many prime numbers there are.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub(crate) struct Count {
    pub limit: u64,
    /// Less than the limit if somebody stopped the calculation early.
    pub checked: u64,
    pub primes: u64,
}

pub(crate) fn count(limit: u64, context: &JobContext) -> Result<Count, JobError> {
    let (checked, primes) = (AtomicU64::new(0), AtomicU64::new(0));
    let chunks = limit.div_ceil(CHUNK);
    (0..chunks).into_par_iter().try_for_each(|chunk| {
        // Ends everything if the calculation was cancelled.
        context.check()?;
        if context.should_stop() {
            // Somebody wants the result as it is now.
            return Ok(());
        }
        let numbers = chunk * CHUNK..limit.min((chunk + 1) * CHUNK);
        let size = numbers.end - numbers.start;
        let found = numbers.map(|number| u64::from(is_prime(number))).sum();
        let primes = primes.fetch_add(found, Relaxed) + found;
        let checked = checked.fetch_add(size, Relaxed) + size;
        // Most of these calls do nothing, because pages only need a few updates per second.
        context.report_with(|| {
            JobProgress::new(
                "count",
                "Counting primes",
                format!(
                    "{} of {} million numbers",
                    checked / 1_000_000,
                    limit / 1_000_000
                ),
            )
            .with_count(checked, limit)
            .with_estimated_eta(context.elapsed())
            .on_target(ExecutionTarget::LocalCpu)
            .with_best_result(format!("{primes} primes so far"))
        });
        Ok(())
    })?;
    Ok(Count {
        limit,
        checked: checked.into_inner(),
        primes: primes.into_inner(),
    })
}

fn is_prime(number: u64) -> bool {
    if number < 4 {
        return number > 1;
    }
    !number.is_multiple_of(2)
        && (3..)
            .step_by(2)
            .take_while(|divisor| divisor * divisor <= number)
            .all(|divisor| !number.is_multiple_of(divisor))
}
