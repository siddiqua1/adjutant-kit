//! Lends graphics cards to calculations.

use std::any::Any;
use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::ops::{Deref, DerefMut};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;

use crate::lock;

/// How often a waiting thread looks whether it should stop.
const POLL: Duration = Duration::from_millis(50);
/// A device that did not work is tried again after this time.
const RETRY_AFTER: Duration = Duration::from_secs(60);

/// Why there is no graphics card for a calculation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DeviceError {
    /// None of them works at the moment. The processor has to do the work.
    #[error("no usable graphics card: {0}")]
    Unavailable(String),
    /// The calculation was called off while it waited.
    #[error("stopped while waiting for a graphics card")]
    Stopped,
}

/// The graphics cards of the computer. Clones share the same ones.
///
/// Each card belongs to one calculation at a time, because two of them could need more memory
/// than there is. Parts of an application that calculate on graphics cards are created with
/// [`Self::user`].
#[derive(Clone)]
pub struct DevicePool {
    shared: Arc<Shared>,
}

struct Shared {
    state: Mutex<State>,
    /// Notified when it may be somebody's turn.
    changed: Condvar,
    retry_after: Duration,
}

struct State {
    slots: Vec<Slot>,
    /// Calculations that wait, in the order in which they came.
    waiting: VecDeque<u64>,
    next_id: u64,
}

#[derive(Default)]
struct Slot {
    is_leased: bool,
    open: Option<Open>,
}

struct Open {
    user: u64,
    context: Box<dyn Any + Send>,
    last_used: Instant,
}

impl State {
    fn next_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    /// Finds a free device that takes the least time to prepare.
    fn best_slot(&self, user: u64, usable: &[usize]) -> Option<usize> {
        let cost = |index: &usize| match &self.slots[*index].open {
            Some(open) if open.user == user => (0, None),
            None => (1, None),
            Some(open) => (2, Some(open.last_used)),
        };
        usable
            .iter()
            .copied()
            .filter(|index| !self.slots[*index].is_leased)
            .min_by_key(cost)
    }
}

impl DevicePool {
    /// Creates a pool for `count` devices with the indices `0..count`.
    #[must_use]
    pub fn new(count: usize) -> Self {
        Self::with_retry_after(count, RETRY_AFTER)
    }

    fn with_retry_after(count: usize, retry_after: Duration) -> Self {
        Self {
            shared: Arc::new(Shared {
                state: Mutex::new(State {
                    slots: std::iter::repeat_with(Slot::default).take(count).collect(),
                    waiting: VecDeque::new(),
                    next_id: 0,
                }),
                changed: Condvar::new(),
                retry_after,
            }),
        }
    }

    /// Returns the number of devices.
    #[must_use]
    pub fn count(&self) -> usize {
        lock(&self.shared.state).slots.len()
    }

    /// Adds a part of the application with its own kind of context, such as a connection to the
    /// card with compiled programs and buffers.
    ///
    /// `open` creates the context for the device with this index. It is only called when a
    /// calculation needs the device, and may take its time. The context stays open until another
    /// user needs the device or [`Self::close_idle`] is called.
    #[must_use]
    pub fn user<C, E>(
        &self,
        open: impl Fn(usize) -> Result<C, E> + Send + Sync + 'static,
    ) -> DeviceUser<C>
    where
        C: Send + 'static,
        E: fmt::Display,
    {
        DeviceUser {
            pool: self.clone(),
            id: lock(&self.shared.state).next_id(),
            open: Box::new(move |index| open(index).map_err(|error| error.to_string())),
            broken: Mutex::default(),
        }
    }

    /// Closes contexts that nobody used for this long.
    ///
    /// Call this regularly, so that other programs get the memory of the graphics card back.
    pub fn close_idle(&self, unused_for: Duration) {
        // Closing takes time, so it has to happen after the lock is released.
        let idle: Vec<Open> = {
            let mut state = lock(&self.shared.state);
            let is_idle = |open: &mut Open| open.last_used.elapsed() >= unused_for;
            let slots = state.slots.iter_mut();
            slots
                .filter_map(|slot| slot.open.take_if(is_idle))
                .collect()
        };
        if !idle.is_empty() {
            tracing::debug!(count = idle.len(), "closing unused graphics cards");
        }
    }

    fn reserve(&self, state: &mut State, index: usize) -> Reserved {
        let slot = &mut state.slots[index];
        slot.is_leased = true;
        Reserved {
            open: slot.open.take(),
            pool: self.clone(),
            index,
        }
    }

    fn try_reserve(&self, user: u64, usable: &[usize]) -> Option<Reserved> {
        let mut state = lock(&self.shared.state);
        if !state.waiting.is_empty() {
            return None;
        }
        let index = state.best_slot(user, usable)?;
        Some(self.reserve(&mut state, index))
    }

    fn wait(&self, user: u64, usable: &[usize], stop: &CancellationToken) -> Option<Reserved> {
        let changed = &self.shared.changed;
        let mut state = lock(&self.shared.state);
        let turn = state.next_id();
        state.waiting.push_back(turn);
        let index = loop {
            if stop.is_cancelled() {
                break None;
            }
            if state.waiting.front() == Some(&turn)
                && let Some(index) = state.best_slot(user, usable)
            {
                break Some(index);
            }
            (state, _) = changed
                .wait_timeout(state, POLL)
                .unwrap_or_else(PoisonError::into_inner);
        };
        state.waiting.retain(|waiting| *waiting != turn);
        let reserved = index.map(|index| self.reserve(&mut state, index));
        drop(state);
        // There may be another free device for the next one.
        changed.notify_all();
        reserved
    }
}

impl fmt::Debug for DevicePool {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = lock(&self.shared.state);
        let leased = state.slots.iter().filter(|slot| slot.is_leased).count();
        formatter
            .debug_struct("DevicePool")
            .field("count", &state.slots.len())
            .field("leased", &leased)
            .field("waiting", &state.waiting.len())
            .finish_non_exhaustive()
    }
}

/// A device that nobody else can use until this is dropped.
struct Reserved {
    open: Option<Open>,
    pool: DevicePool,
    index: usize,
}

impl Drop for Reserved {
    fn drop(&mut self) {
        let mut state = lock(&self.pool.shared.state);
        let slot = &mut state.slots[self.index];
        slot.open = self.open.take();
        slot.is_leased = false;
        drop(state);
        self.pool.shared.changed.notify_all();
    }
}

type OpenContext<C> = Box<dyn Fn(usize) -> Result<C, String> + Send + Sync>;

/// A part of an application that calculates on graphics cards, see [`DevicePool::user`].
pub struct DeviceUser<C> {
    pool: DevicePool,
    id: u64,
    open: OpenContext<C>,
    /// When and why devices did not work.
    broken: Mutex<BTreeMap<usize, (Instant, String)>>,
}

impl<C: Send + 'static> DeviceUser<C> {
    /// Waits for a graphics card. Whoever came first gets the next free one.
    ///
    /// This blocks the calling thread, so async code should call it from a blocking job.
    ///
    /// # Errors
    ///
    /// Returns [`DeviceError::Unavailable`] if the processor has to do the work, and
    /// [`DeviceError::Stopped`] when `stop` is cancelled.
    pub fn lease(&self, stop: &CancellationToken) -> Result<DeviceLease<C>, DeviceError> {
        loop {
            let usable = self.usable()?;
            let reserved = self
                .pool
                .wait(self.id, &usable, stop)
                .ok_or(DeviceError::Stopped)?;
            // If this one does not work, there may be others.
            if let Some(lease) = self.prepare(reserved) {
                return Ok(lease);
            }
        }
    }

    /// Returns a graphics card if one is free right now. A calculation that already has one can
    /// use this to get more, because it never waits.
    #[must_use]
    pub fn try_lease(&self) -> Option<DeviceLease<C>> {
        let usable = self.usable().ok()?;
        self.prepare(self.pool.try_reserve(self.id, &usable)?)
    }

    fn usable(&self) -> Result<Vec<usize>, DeviceError> {
        let mut broken = lock(&self.broken);
        broken.retain(|_, (since, _)| since.elapsed() < self.pool.shared.retry_after);
        let usable: Vec<usize> = (0..self.pool.count())
            .filter(|index| !broken.contains_key(index))
            .collect();
        if usable.is_empty() {
            let reason = broken.values().next().map(|(_, reason)| reason.clone());
            let reason = reason.unwrap_or_else(|| "there is none".to_owned());
            return Err(DeviceError::Unavailable(reason));
        }
        Ok(usable)
    }

    fn prepare(&self, mut reserved: Reserved) -> Option<DeviceLease<C>> {
        let index = reserved.index;
        // This closes the context of another user and frees its memory.
        let own = reserved
            .open
            .take()
            .filter(|open| open.user == self.id)
            .and_then(|open| open.context.downcast().ok());
        let context = if let Some(context) = own {
            context
        } else {
            // Some drivers crash in place of reporting an error.
            let opened = catch_unwind(AssertUnwindSafe(|| (self.open)(index)))
                .unwrap_or_else(|_| Err("it crashed at the start".to_owned()));
            match opened {
                Ok(context) => Box::new(context),
                Err(reason) => {
                    tracing::warn!(device = index, reason, "cannot use a graphics card");
                    lock(&self.broken).insert(index, (Instant::now(), reason));
                    return None;
                }
            }
        };
        Some(DeviceLease {
            context: Some(context),
            user: self.id,
            reserved,
        })
    }
}

impl<C> fmt::Debug for DeviceUser<C> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DeviceUser")
            .field("pool", &self.pool)
            .field("broken", &lock(&self.broken))
            .finish_non_exhaustive()
    }
}

/// A graphics card that belongs to one calculation until this is dropped.
///
/// It gives access to the context of the [`DeviceUser`].
pub struct DeviceLease<C: Send + 'static> {
    /// Only empty while this is dropped.
    context: Option<Box<C>>,
    user: u64,
    reserved: Reserved,
}

impl<C: Send + 'static> DeviceLease<C> {
    /// Returns the index of the device.
    #[must_use]
    pub const fn index(&self) -> usize {
        self.reserved.index
    }

    /// Closes the context, for example because the connection to the card was lost. The next
    /// calculation opens a new one.
    pub fn discard(mut self) {
        self.context = None;
    }
}

impl<C: Send + 'static> Deref for DeviceLease<C> {
    type Target = C;

    fn deref(&self) -> &C {
        self.context.as_ref().expect("not dropped yet")
    }
}

impl<C: Send + 'static> DerefMut for DeviceLease<C> {
    fn deref_mut(&mut self) -> &mut C {
        self.context.as_mut().expect("not dropped yet")
    }
}

impl<C: Send + 'static> Drop for DeviceLease<C> {
    fn drop(&mut self) {
        // After a crash, nobody knows what state the context is in.
        if let Some(context) = self.context.take()
            && !std::thread::panicking()
        {
            self.reserved.open = Some(Open {
                user: self.user,
                context,
                last_used: Instant::now(),
            });
        }
    }
}

impl<C: Send + 'static> fmt::Debug for DeviceLease<C> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DeviceLease")
            .field("index", &self.index())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    type Log = Arc<Mutex<Vec<String>>>;

    /// Writes down when it is opened and closed.
    struct Context {
        name: String,
        log: Log,
    }

    impl Drop for Context {
        fn drop(&mut self) {
            lock(&self.log).push(format!("close {}", self.name));
        }
    }

    fn user(pool: &DevicePool, name: &'static str, log: &Log) -> DeviceUser<Context> {
        let log = Arc::clone(log);
        pool.user(move |index| {
            let name = format!("{name}{index}");
            lock(&log).push(format!("open {name}"));
            Ok::<_, String>(Context {
                name,
                log: Arc::clone(&log),
            })
        })
    }

    fn lease<C: Send>(user: &DeviceUser<C>) -> DeviceLease<C> {
        user.lease(&CancellationToken::new()).expect("a device")
    }

    #[test]
    fn contexts_stay_open_until_another_user_needs_the_device() {
        let log = Log::default();
        let pool = DevicePool::new(1);
        let (a, b) = (user(&pool, "a", &log), user(&pool, "b", &log));
        for _ in 0..3 {
            assert_eq!(lease(&a).name, "a0");
        }
        drop(lease(&b));
        assert_eq!(*lock(&log), ["open a0", "close a0", "open b0"]);
    }

    #[test]
    fn a_device_with_the_right_context_comes_first() {
        let log = Log::default();
        let pool = DevicePool::new(3);
        let (a, b) = (user(&pool, "a", &log), user(&pool, "b", &log));
        drop(lease(&a));
        drop(lease(&b));
        assert_eq!(lease(&b).index(), 1);
        assert_eq!(lease(&a).index(), 0);
        let (_first, second) = (lease(&a), lease(&a));
        assert_eq!(second.index(), 2, "nobody had to close anything");
        assert_eq!(*lock(&log), ["open a0", "open b1", "open a2"]);
    }

    #[test]
    fn a_device_has_one_user_at_a_time() {
        let pool = DevicePool::new(2);
        let users: Vec<_> = (0..4).map(|_| pool.user(|_| Ok::<_, String>(()))).collect();
        let in_use = [AtomicUsize::new(0), AtomicUsize::new(0)];
        let count = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for thread in 0..8 {
                let (user, in_use, count) = (&users[thread % 4], &in_use, &count);
                scope.spawn(move || {
                    for _ in 0..100 {
                        let lease = lease(user);
                        let device = &in_use[lease.index()];
                        assert_eq!(device.fetch_add(1, Ordering::SeqCst), 0);
                        std::thread::yield_now();
                        device.fetch_sub(1, Ordering::SeqCst);
                        count.fetch_add(1, Ordering::SeqCst);
                    }
                });
            }
        });
        assert_eq!(count.into_inner(), 800);
    }

    #[test]
    fn whoever_came_first_is_served_first() {
        let pool = DevicePool::new(1);
        let user = pool.user(|_| Ok::<_, String>(()));
        let order = Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            let first = lease(&user);
            for number in 0..5 {
                let (user, order) = (&user, &order);
                scope.spawn(move || {
                    let _lease = lease(user);
                    lock(order).push(number);
                });
                while lock(&pool.shared.state).waiting.len() <= number {
                    std::thread::yield_now();
                }
            }
            assert!(user.try_lease().is_none(), "others are waiting");
            drop(first);
        });
        assert_eq!(*lock(&order), [0, 1, 2, 3, 4]);
    }

    #[test]
    fn waiting_ends_when_the_calculation_is_stopped() {
        let pool = DevicePool::new(1);
        let user = pool.user(|_| Ok::<_, String>(()));
        let lease = lease(&user);
        let stop = CancellationToken::new();
        std::thread::scope(|scope| {
            let waiting = scope.spawn(|| user.lease(&stop).map(drop));
            std::thread::sleep(Duration::from_millis(20));
            assert!(!waiting.is_finished());
            stop.cancel();
            assert_eq!(waiting.join().expect("ended"), Err(DeviceError::Stopped));
        });
        drop(lease);
        assert!(user.try_lease().is_some(), "nobody waits any more");
    }

    #[test]
    fn broken_devices_are_left_out_for_a_while() {
        let pool = DevicePool::with_retry_after(2, Duration::from_millis(300));
        let attempts = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&attempts);
        let user = pool.user(move |index| {
            // First 0 fails, then 1 works, then 0 and 1 crash, and in the end everything works.
            match (count.fetch_add(1, Ordering::SeqCst), index) {
                (0, 0) => Err("the driver is too old"),
                (2 | 3, _) => panic!("the driver crashed"),
                _ => Ok(index),
            }
        });
        let working = lease(&user);
        assert_eq!((*working, attempts.load(Ordering::SeqCst)), (1, 2));
        assert!(user.try_lease().is_none(), "0 is broken and 1 is in use");
        working.discard();
        std::thread::sleep(Duration::from_millis(300));

        let error = user.lease(&CancellationToken::new()).map(drop);
        let expected = DeviceError::Unavailable("it crashed at the start".to_owned());
        assert_eq!(error, Err(expected));
        assert_eq!(attempts.load(Ordering::SeqCst), 4);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(*lease(&user), 0);
    }

    #[test]
    fn a_computer_may_have_no_graphics_card() {
        let user = DevicePool::new(0).user(|_| Ok::<_, String>(()));
        let error = user.lease(&CancellationToken::new()).expect_err("none");
        assert_eq!(error.to_string(), "no usable graphics card: there is none");
    }

    #[test]
    fn contexts_are_closed_after_a_crash_and_when_nobody_needs_them() {
        let log = Log::default();
        let pool = DevicePool::new(1);
        let a = user(&pool, "a", &log);
        std::thread::scope(|scope| {
            let crash = scope.spawn(|| {
                let _lease = lease(&a);
                panic!("a wrong calculation");
            });
            crash.join().expect_err("crashed");
        });
        assert_eq!(*lock(&log), ["open a0", "close a0"]);
        let lease = lease(&a);
        pool.close_idle(Duration::ZERO);
        drop(lease);
        pool.close_idle(Duration::from_secs(60));
        assert_eq!(lock(&log).len(), 3, "in use or just used");
        pool.close_idle(Duration::ZERO);
        assert_eq!(*lock(&log), ["open a0", "close a0", "open a0", "close a0"]);
    }
}
