//! Threads for calculations.

use std::fmt;
use std::sync::{Arc, OnceLock};

use rayon::{ThreadPool, ThreadPoolBuilder};
use sysinfo::{MemoryRefreshKind, RefreshKind, System};

/// Cores for everything else on the computer.
const SPARE_CORES: usize = 2;
/// Deeply nested parallel work needs more than the usual 2 MiB, because a thread that waits for
/// its own work may start other work on top. Unused space costs nothing.
const STACK_BYTES: usize = 16 << 20;

/// How much of the computer calculations may use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CpuLimits {
    /// Number of threads.
    pub threads: usize,
    /// Size of the stack of each thread.
    pub stack_bytes: usize,
}

impl CpuLimits {
    /// Looks at the computer and leaves two cores and half of the free memory to other programs.
    ///
    /// `bytes_per_thread` is how much memory each thread needs for the calculation.
    #[must_use]
    pub fn detect(bytes_per_thread: u64) -> Self {
        let cores = std::thread::available_parallelism().map_or(1, usize::from);
        Self::for_computer(cores, free_memory(), bytes_per_thread)
    }

    /// Returns the limits for a computer with this many `cores` and `free_bytes` of memory.
    #[must_use]
    pub fn for_computer(cores: usize, free_bytes: Option<u64>, bytes_per_thread: u64) -> Self {
        let fitting = free_bytes.map_or(u64::MAX, |bytes| bytes / 2 / bytes_per_thread.max(1));
        let fitting = usize::try_from(fitting).unwrap_or(usize::MAX);
        Self::with_threads(cores.saturating_sub(SPARE_CORES).min(fitting))
    }

    /// Uses a fixed number of threads, but at least one.
    #[must_use]
    pub fn with_threads(threads: usize) -> Self {
        Self {
            threads: threads.max(1),
            stack_bytes: STACK_BYTES,
        }
    }
}

/// Returns how much memory is free, also inside of a container.
fn free_memory() -> Option<u64> {
    let what = RefreshKind::nothing().with_memory(MemoryRefreshKind::nothing().with_ram());
    let system = System::new_with_specifics(what).ok()?;
    let free = match system.cgroup_limits() {
        Some(limits) => limits.free_memory.min(system.available_memory()),
        None => system.available_memory(),
    };
    (free > 0).then_some(free)
}

/// Threads that all calculations of a process share. Clones use the same threads.
///
/// The threads start when they are first needed. To leave more to other programs, use fewer of
/// them. They have the usual priority on purpose: with a low one, a calculation on a busy
/// computer can take seconds to notice that it should stop.
#[derive(Clone)]
pub struct CpuPool {
    shared: Arc<Shared>,
}

struct Shared {
    limits: CpuLimits,
    threads: OnceLock<Option<ThreadPool>>,
}

impl CpuPool {
    /// Creates a pool with these limits.
    #[must_use]
    pub fn new(limits: CpuLimits) -> Self {
        Self {
            shared: Arc::new(Shared {
                limits,
                threads: OnceLock::new(),
            }),
        }
    }

    /// Returns the limits of this pool.
    #[must_use]
    pub fn limits(&self) -> &CpuLimits {
        &self.shared.limits
    }

    /// Runs `work` in the pool and waits for it. Parallel iterators and other functions of
    /// `rayon` use all threads of the pool.
    ///
    /// This blocks the calling thread, so async code should call it from a blocking job. If the
    /// system does not allow any threads, the calling thread does the work.
    pub fn run<T: Send>(&self, work: impl FnOnce() -> T + Send) -> T {
        match self.shared.threads.get_or_init(|| start(self.limits())) {
            Some(threads) => threads.install(work),
            None => work(),
        }
    }
}

impl fmt::Debug for CpuPool {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CpuPool")
            .field("limits", self.limits())
            .finish_non_exhaustive()
    }
}

fn start(limits: &CpuLimits) -> Option<ThreadPool> {
    let mut count = limits.threads.max(1);
    loop {
        let threads = ThreadPoolBuilder::new()
            .num_threads(count)
            .stack_size(limits.stack_bytes)
            .thread_name(|index| format!("compute-{index}"))
            .build();
        match threads {
            Ok(threads) => return Some(threads),
            Err(error) => {
                tracing::warn!(%error, threads = count, "cannot start the threads");
                if count == 1 {
                    return None;
                }
                count /= 2;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use rayon::prelude::*;

    use super::*;

    const GIB: u64 = 1 << 30;

    #[test]
    fn other_programs_keep_cores_and_memory() {
        for (cores, free, per_thread, expected) in [
            (16, Some(64 * GIB), GIB / 4, 14),
            (16, Some(4 * GIB), GIB / 4, 8),
            (16, Some(GIB / 8), GIB / 4, 1),
            (16, None, GIB, 14),
            (16, Some(GIB), 0, 14),
            (2, Some(64 * GIB), GIB, 1),
            (1, Some(64 * GIB), GIB, 1),
        ] {
            let limits = CpuLimits::for_computer(cores, free, per_thread);
            assert_eq!(limits.threads, expected, "{cores} cores, {free:?} bytes");
        }
        assert!(free_memory().is_some_and(|bytes| bytes > 1 << 20));
        assert!(CpuLimits::detect(1).threads >= 1);
    }

    #[test]
    fn work_uses_the_threads_of_the_pool() {
        let pool = CpuPool::new(CpuLimits::with_threads(3));
        let (threads, sum) = pool.run(|| {
            let name = std::thread::current().name().map(str::to_owned);
            assert!(name.is_some_and(|name| name.starts_with("compute-")));
            let sum: u64 = (0..1000_u64).into_par_iter().sum();
            (rayon::current_num_threads(), sum)
        });
        assert_eq!((threads, sum), (3, 499_500));
    }

    #[test]
    fn deep_nesting_does_not_overflow() {
        fn nest(depth: usize) -> usize {
            let space = std::hint::black_box([0_u8; 4096]);
            if depth == 0 {
                return usize::from(space[0]);
            }
            let (left, right) = rayon::join(|| nest(depth - 1), || 0);
            left + right + usize::from(space[1])
        }
        let pool = CpuPool::new(CpuLimits::with_threads(2));
        assert_eq!(pool.run(|| nest(1000)), 0);
    }
}
