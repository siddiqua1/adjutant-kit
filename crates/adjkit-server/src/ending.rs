//! Ends an application in order, and in time.

use std::io::{self, Write as _};
use std::sync::Arc;
use std::time::Duration;

use adjkit_sched::TaskGroup;
use tokio::sync::watch;
use tokio::time::{Instant, sleep_until};

use crate::desktop::{ExitSignal, ExitSignals};

/// Windows ends a process about five seconds after its window was closed.
const CLOSED_WINDOW_TIME: Duration = Duration::from_secs(4);
/// Code that blocks its thread does not notice that the time is up. After this extra time, the
/// process ends without it.
const FORCE_AFTER: Duration = Duration::from_secs(2);
/// Nobody waits longer than this, and much longer times do not fit into the clock.
const LONGEST_TIME: Duration = Duration::from_hours(24);

/// Decides when an application ends and how long that may take. Clones share the decision.
#[derive(Debug, Clone)]
pub(crate) struct Ending {
    app_name: Arc<str>,
    tasks: TaskGroup,
    /// How long tasks may take to clean up.
    time: Duration,
    state: Arc<watch::Sender<State>>,
}

#[derive(Debug, Clone, Copy, Default)]
struct State {
    phase: Phase,
    /// The person or the system wants the application to end.
    was_asked: bool,
}

#[derive(Debug, Clone, Copy, Default)]
enum Phase {
    #[default]
    Running,
    /// Tasks have to be done at this time.
    CleaningUp(Instant),
    /// No task is left. The rest is short, but must not be cut off either.
    Finishing,
}

impl Ending {
    pub(crate) fn new(app_name: &str, tasks: TaskGroup, time: Duration) -> Self {
        Self {
            app_name: app_name.into(),
            tasks,
            time: time.min(LONGEST_TIME),
            state: Arc::default(),
        }
    }

    /// Reacts to Ctrl+C and the like, from now on until the process is gone.
    ///
    /// This has a thread of its own, so that it works no matter what the application does.
    pub(crate) fn listen_for_signals(&self) -> io::Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let mut signals = {
            let _context = runtime.enter();
            ExitSignals::listen()?
        };
        let ending = self.clone();
        let react = async move {
            loop {
                tokio::select! {
                    signal = signals.next() => {
                        if let Some(message) = ending.react_to(signal) {
                            // Nobody may be there to read this.
                            let _ = writeln!(io::stdout(), "{message}");
                        }
                    }
                    () = ending.is_late_by(FORCE_AFTER) => ending.force(),
                }
            }
        };
        std::thread::Builder::new()
            .name("exit-signals".to_owned())
            .spawn(move || runtime.block_on(react))
            .map(drop)
    }

    /// Starts the end, or returns what to tell somebody who asks again.
    fn react_to(&self, signal: ExitSignal) -> Option<String> {
        let time = match signal {
            ExitSignal::Asked => self.time,
            ExitSignal::Closing => self.time.min(CLOSED_WINDOW_TIME),
        };
        let before = *self.state.borrow();
        if !before.was_asked || signal == ExitSignal::Closing {
            tracing::info!(?signal, "somebody wants the application to end");
        }
        self.state.send_modify(|state| state.was_asked = true);
        self.begin(time);
        if matches!(before.phase, Phase::Running) {
            return None;
        }
        let tasks = self.tasks.running();
        let tasks = if tasks.is_empty() {
            String::new()
        } else {
            format!(" (still busy: {})", tasks.join(", "))
        };
        Some(format!("{} is ending, please wait{tasks}", self.app_name))
    }

    /// Asks all tasks to stop within this time. They never get more time than before.
    fn begin(&self, time: Duration) {
        let end = Instant::now() + time;
        self.state.send_modify(|state| {
            state.phase = match state.phase {
                Phase::Running => Phase::CleaningUp(end),
                Phase::CleaningUp(earlier) => Phase::CleaningUp(earlier.min(end)),
                Phase::Finishing => Phase::Finishing,
            };
        });
        self.tasks.token().cancel();
    }

    /// Asks all tasks to stop, and waits until they have, or until their time is up.
    pub(crate) async fn stop_tasks(&self) {
        self.begin(self.time);
        tokio::select! {
            _ = self.tasks.shutdown(Duration::MAX) => {}
            () = self.time_is_up() => {}
        }
        self.state
            .send_modify(|state| state.phase = Phase::Finishing);
    }

    /// Returns whether the person or the system wants the application to end.
    pub(crate) fn was_asked(&self) -> bool {
        self.state.borrow().was_asked
    }

    /// Waits until the person or the system wants the application to end.
    pub(crate) async fn asked(&self) {
        let mut state = self.state.subscribe();
        // This only fails without a sender, and `self` has one.
        let _ = state.wait_for(|state| state.was_asked).await;
    }

    /// Waits until tasks have to be done. Never returns if they are done before.
    pub(crate) async fn time_is_up(&self) {
        self.is_late_by(Duration::ZERO).await;
    }

    async fn is_late_by(&self, extra: Duration) {
        let mut state = self.state.subscribe();
        loop {
            let phase = state.borrow_and_update().phase;
            let time_is_up = async {
                match phase {
                    Phase::CleaningUp(end) => sleep_until(end + extra).await,
                    Phase::Running | Phase::Finishing => std::future::pending().await,
                }
            };
            tokio::select! {
                () = time_is_up => return,
                _ = state.changed() => {}
            }
        }
    }

    /// Ends the process although something still runs.
    fn force(&self) -> ! {
        let tasks = self.tasks.running();
        tracing::error!(?tasks, "the application blocks its end, so it is stopped");
        // Another thread writes the log file.
        std::thread::sleep(Duration::from_millis(200));
        std::process::exit(1)
    }
}

#[cfg(test)]
mod tests {
    use tokio::time::{sleep, timeout};

    use super::*;

    const TIME: Duration = Duration::from_secs(30);

    /// An application with a task that never ends.
    fn busy_application(time: Duration) -> Ending {
        let tasks = TaskGroup::new();
        tasks.spawn("clean-up", std::future::pending());
        Ending::new("Sample App", tasks, time)
    }

    #[tokio::test(start_paused = true)]
    async fn asking_again_changes_nothing() {
        let ending = busy_application(TIME);
        let start = Instant::now();
        assert!(!ending.was_asked());
        assert_eq!(ending.react_to(ExitSignal::Asked), None);
        assert!(ending.was_asked() && ending.tasks.token().is_cancelled());
        ending.asked().await;

        sleep(TIME / 2).await;
        let message = ending.react_to(ExitSignal::Asked);
        let expected = "Sample App is ending, please wait (still busy: clean-up)";
        assert_eq!(message.as_deref(), Some(expected));
        ending.time_is_up().await;
        assert_eq!(start.elapsed(), TIME);
    }

    #[tokio::test(start_paused = true)]
    async fn a_closed_window_leaves_less_time() {
        for (time, expected) in [
            (TIME, Duration::from_secs(1) + CLOSED_WINDOW_TIME),
            (Duration::from_secs(3), Duration::from_secs(3)),
        ] {
            let ending = busy_application(time);
            let start = Instant::now();
            ending.react_to(ExitSignal::Asked);
            let closing = async {
                sleep(Duration::from_secs(1)).await;
                ending.react_to(ExitSignal::Closing);
            };
            tokio::join!(ending.time_is_up(), closing);
            assert_eq!(start.elapsed(), expected);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn nothing_is_cut_off_after_the_tasks() {
        let ending = Ending::new("Sample App", TaskGroup::new(), Duration::MAX);
        let token = ending.tasks.token();
        ending.tasks.spawn("clean-up", async move {
            token.cancelled().await;
            sleep(TIME).await;
        });
        let start = Instant::now();
        ending.stop_tasks().await;
        assert_eq!(start.elapsed(), TIME);
        assert!(!ending.was_asked());

        let message = ending.react_to(ExitSignal::Asked);
        assert_eq!(
            message.as_deref(),
            Some("Sample App is ending, please wait")
        );
        let is_cut_off = timeout(LONGEST_TIME * 2, ending.time_is_up()).await;
        assert!(is_cut_off.is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn tasks_that_do_not_end_are_not_waited_for() {
        let ending = busy_application(TIME);
        let start = Instant::now();
        ending.stop_tasks().await;
        assert_eq!(start.elapsed(), TIME);
        assert_eq!(ending.tasks.running(), ["clean-up"]);
    }
}
