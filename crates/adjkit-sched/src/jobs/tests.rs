use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;
use tokio::sync::broadcast::error::TryRecvError;

use super::*;
use crate::{NOTHING, TaskGroup, lock};

const GRACE: Duration = Duration::from_secs(5);
const SECOND: Duration = Duration::from_secs(1);

fn runner() -> (TaskGroup, JobRunner) {
    let group = TaskGroup::new();
    let runner = JobRunner::new(&group);
    (group, runner)
}

/// Runs until it is cancelled or asked to stop, then takes a second to clean up.
async fn until_told(context: JobContext) -> Result<&'static str, JobError> {
    while !context.should_stop() {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tokio::time::sleep(SECOND).await;
    context.check()?;
    Ok("best so far")
}

fn states(runner: &JobRunner) -> Vec<JobState> {
    runner.jobs().iter().map(|job| job.state).collect()
}

#[tokio::test(start_paused = true)]
async fn a_job_reports_its_whole_life() {
    let (group, runner) = runner();
    let lane = runner.lane("search", LaneConfig::single(WhenBusy::Reject));
    let mut updates = runner.subscribe();
    let job = Job::new("Find the best option").for_plugin("example-plugin".parse().unwrap());
    let handle = lane
        .submit(job, |context| async move {
            for step in 1..=10 {
                tokio::time::sleep(Duration::from_millis(90)).await;
                context.report(
                    JobProgress::new("search", "Comparing", format!("{step} of 10"))
                        .with_count(step, 10),
                );
            }
            Ok(json!({ "score": 7 }))
        })
        .expect("submit");
    let id = handle.id().clone();
    assert_eq!(
        handle.outcome().await,
        JobOutcome::Finished(json!({ "score": 7 }))
    );

    let mut events = Vec::new();
    while let Ok(update) = updates.try_recv() {
        assert_eq!(update.id, id);
        events.push((
            update.event_name(),
            update.progress.map(|progress| progress.status_summary),
        ));
    }
    let progress = |text: &str| Some(text.to_owned());
    assert_eq!(
        events,
        [
            ("queued", None),
            ("started", None),
            ("progress", progress("2 of 10")),
            ("progress", progress("5 of 10")),
            ("progress", progress("8 of 10")),
            // The last report is not lost, even though the job ended before the next update.
            ("finished", progress("10 of 10")),
        ]
    );

    let info = runner.job(&id).expect("still known");
    assert!(info.has_result && info.started_epoch_ms.is_some() && info.ended_epoch_ms.is_some());
    assert_eq!(runner.result(&id).as_deref(), Some(&json!({ "score": 7 })));
    assert_eq!(runner.job(&"job-0-0".into()), None);
    group.shutdown(GRACE).await;
}

#[tokio::test(start_paused = true)]
async fn a_rejecting_lane_names_the_running_job() {
    let (group, runner) = runner();
    let lane = runner.lane("search", LaneConfig::single(WhenBusy::Reject));
    let first = lane.submit(Job::new("first"), until_told).expect("first");
    let Err(SubmitError::Busy(running)) = lane.submit(Job::new("second"), until_told) else {
        panic!("the lane is busy");
    };
    assert_eq!((&running.id, running.label.as_str()), (first.id(), "first"));

    // Another lane is not affected, and the lane is free as soon as the outcome is known.
    let other = runner.lane("sync", LaneConfig::single(WhenBusy::Reject));
    other.submit(Job::new("other"), until_told).expect("other");
    let first_id = first.id().clone();
    assert!(runner.cancel(&first_id));
    assert!(runner.job(&first_id).expect("known").is_stopping);
    assert_eq!(first.outcome().await, JobOutcome::Cancelled);
    lane.submit(Job::new("third"), until_told).expect("free");
    assert!(!runner.cancel(&first_id), "it is already over");
    group.shutdown(GRACE).await;
}

#[tokio::test(start_paused = true)]
async fn a_queue_keeps_its_order_and_limits() {
    use JobState::{Cancelled, Finished, Queued, Running};

    let (group, runner) = runner();
    let config = LaneConfig {
        concurrency: 2,
        when_busy: WhenBusy::Queue(3),
    };
    let lane = runner.lane("sync", config);
    let order = Arc::new(Mutex::new(Vec::new()));
    let submit = |number: usize| {
        let order = Arc::clone(&order);
        lane.submit(Job::new(format!("job {number}")), move |_| async move {
            lock(&order).push(number);
            tokio::time::sleep(SECOND).await;
            Ok(number)
        })
    };
    let handles: Vec<_> = (0..5).map(|number| submit(number).expect("room")).collect();
    assert_eq!(submit(5).err(), Some(SubmitError::QueueFull));
    assert_eq!(states(&runner), [Running, Running, Queued, Queued, Queued]);

    // A waiting job disappears at once and never runs.
    assert!(runner.stop(handles[3].id()));
    assert_eq!(
        states(&runner),
        [Running, Running, Queued, Cancelled, Queued]
    );
    let mut outcomes = Vec::new();
    for handle in handles {
        outcomes.push(handle.outcome().await.into_result());
    }
    assert_eq!(outcomes, [Some(0), Some(1), Some(2), None, Some(4)]);
    assert_eq!(*lock(&order), [0, 1, 2, 4]);
    assert_eq!(
        states(&runner),
        [Finished, Finished, Finished, Cancelled, Finished]
    );
    group.shutdown(GRACE).await;
}

#[tokio::test(start_paused = true)]
async fn the_newest_job_replaces_older_ones() {
    let (group, runner) = runner();
    let lane = runner.lane("preview", LaneConfig::single(WhenBusy::Replace));
    let running = Arc::new(AtomicUsize::new(0));
    let submit = |label: &str| {
        let running = Arc::clone(&running);
        lane.submit(Job::new(label), move |context| async move {
            assert_eq!(
                running.fetch_add(1, Ordering::SeqCst),
                0,
                "never two at once"
            );
            let result = until_told(context).await;
            running.fetch_sub(1, Ordering::SeqCst);
            result
        })
        .expect("always accepted")
    };
    let first = submit("first");
    tokio::time::sleep(SECOND).await;
    let second = submit("second");
    let third = submit("third");
    assert_eq!(first.outcome().await, JobOutcome::Cancelled);
    assert_eq!(second.outcome().await, JobOutcome::Cancelled);

    tokio::time::sleep(SECOND).await;
    assert_eq!(runner.job(third.id()).unwrap().state, JobState::Running);
    assert!(runner.stop(third.id()));
    assert_eq!(third.outcome().await, JobOutcome::Stopped("best so far"));
    group.shutdown(GRACE).await;
}

#[tokio::test(start_paused = true)]
async fn the_same_work_is_not_queued_twice() {
    let (group, runner) = runner();
    let lane = runner.lane("sync", LaneConfig::single(WhenBusy::Queue(10)));
    let sync = |region: &str| {
        let job = Job::new(format!("Download {region}")).unique(region);
        lane.submit(job, until_told)
    };
    let north = sync("north").expect("running");
    let south = sync("south").expect("waiting");
    for (region, existing) in [("north", &north), ("south", &south)] {
        let Err(SubmitError::Duplicate(info)) = sync(region) else {
            panic!("{region} is already in progress");
        };
        assert_eq!(info.id, *existing.id());
    }
    // The same key in another lane is something else.
    let other = runner.lane("other", LaneConfig::single(WhenBusy::Reject));
    other
        .submit(Job::new("other").unique("north"), until_told)
        .expect("other lane");

    runner.cancel(north.id());
    let again = sync("north").expect("the cancelled job does not count");
    assert_eq!(runner.job(again.id()).unwrap().state, JobState::Queued);
    group.shutdown(GRACE).await;
}

#[tokio::test(start_paused = true)]
async fn a_time_limit_keeps_the_best_result() {
    let (group, runner) = runner();
    let lane = runner.lane("search", LaneConfig::single(WhenBusy::Queue(1)));
    let limited = || Job::new("search").time_limit(SECOND * 10);
    let first = lane.submit(limited(), until_told).expect("first");
    let second = lane.submit(limited(), until_told).expect("second");
    let second_id = second.id().clone();
    assert_eq!(first.outcome().await, JobOutcome::TimedOut("best so far"));

    // Waiting did not use up the time of the second job.
    tokio::time::sleep(SECOND * 9).await;
    assert_eq!(runner.job(&second_id).unwrap().state, JobState::Running);
    // It is stopped by hand just before the limit and still cleaning up when the time is over.
    runner.stop(&second_id);
    assert_eq!(second.outcome().await, JobOutcome::Stopped("best so far"));
    group.shutdown(GRACE).await;
}

#[tokio::test(start_paused = true)]
async fn errors_and_crashes_do_not_block_the_lane() {
    let (group, runner) = runner();
    let lane = runner.lane("search", LaneConfig::single(WhenBusy::Reject));
    let failed = lane
        .submit::<(), _>(Job::new("fails"), |_| async {
            Err(JobError::failed("the file is missing"))
        })
        .expect("fails");
    let id = failed.id().clone();
    let reason = "the file is missing".to_owned();
    assert_eq!(failed.outcome().await, JobOutcome::Failed(reason.clone()));
    let info = runner.job(&id).expect("known");
    assert_eq!((info.state, info.error), (JobState::Failed, Some(reason)));
    assert!(!info.has_result && runner.result(&id).is_none());

    // The first one crashes on its own thread, the second one before its future even exists.
    let crash = |_: JobContext| -> Result<(), JobError> { panic!("expected by this test") };
    let on_thread = lane.submit_blocking(Job::new("crashes"), crash);
    let outcome = on_thread.expect("free").outcome().await;
    let JobOutcome::Failed(reason) = outcome else {
        panic!("a crash is a failure, not {outcome:?}");
    };
    assert!(!reason.contains("expected by this test"), "{reason}");
    let early = lane.submit(Job::new("crashes early"), move |context| {
        std::future::ready(crash(context))
    });
    let outcome = early.expect("free").outcome().await;
    assert!(matches!(outcome, JobOutcome::Failed(_)), "{outcome:?}");
    lane.submit(Job::new("works"), until_told).expect("free");
    group.shutdown(GRACE).await;
}

#[tokio::test(start_paused = true)]
async fn shutting_down_cancels_everything() {
    let (group, runner) = runner();
    let lane = runner.lane("search", LaneConfig::single(WhenBusy::Queue(5)));
    let running = lane.submit(Job::new("running"), until_told).expect("one");
    let waiting = lane.submit(Job::new("waiting"), until_told).expect("two");
    tokio::time::sleep(SECOND).await;
    let mut updates = runner.subscribe();
    assert_eq!(group.shutdown(GRACE).await, NOTHING);
    assert_eq!(running.outcome().await, JobOutcome::Cancelled);
    assert_eq!(waiting.outcome().await, JobOutcome::Cancelled);
    assert_eq!(states(&runner), [JobState::Cancelled; 2]);
    while let Ok(update) = updates.try_recv() {
        assert_eq!(
            update.state,
            JobState::Cancelled,
            "the waiting job never started"
        );
    }
    let refused = lane.submit(Job::new("late"), until_told).err();
    assert_eq!(refused, Some(SubmitError::ShuttingDown));
}

#[tokio::test(start_paused = true)]
async fn stuck_jobs_are_aborted_and_leave_the_lane() {
    let (group, runner) = runner();
    let lane = runner.lane("search", LaneConfig::single(WhenBusy::Reject));
    let handle = lane
        .submit::<(), _>(Job::new("stuck"), |_| std::future::pending())
        .expect("submit");
    tokio::time::sleep(SECOND).await;
    assert_eq!(group.shutdown(GRACE).await, ["search"]);
    assert_eq!(handle.outcome().await, JobOutcome::Cancelled);
    assert_eq!(states(&runner), [JobState::Cancelled]);
}

#[tokio::test(start_paused = true)]
async fn jobs_end_when_nobody_is_left_to_care() {
    let (group, runner) = runner();
    let lane = runner.lane("search", LaneConfig::single(WhenBusy::Reject));
    let handle = lane.submit(Job::new("search"), until_told).expect("one");
    tokio::time::sleep(SECOND).await;
    drop((group, runner, lane));
    assert_eq!(handle.outcome().await, JobOutcome::Cancelled);
}

#[tokio::test(start_paused = true)]
async fn only_the_latest_jobs_are_remembered() {
    let group = TaskGroup::new();
    let runner = JobRunner::with_history(&group, 2);
    let lane = runner.lane("quick", LaneConfig::single(WhenBusy::Queue(10)));
    let long = runner.lane("long", LaneConfig::single(WhenBusy::Reject));
    long.submit(Job::new("long"), until_told).expect("long");
    let mut ids = std::collections::BTreeSet::new();
    for number in 0..5 {
        let job = Job::new(format!("quick {number}"));
        let handle = lane.submit(job, |_| async { Ok(()) }).expect("quick");
        ids.insert(handle.id().clone());
        handle.outcome().await;
    }
    let labels: Vec<String> = runner.jobs().into_iter().map(|job| job.label).collect();
    assert_eq!(labels, ["long", "quick 3", "quick 4"]);
    assert_eq!(ids.len(), 5, "ids are not reused");
    group.shutdown(GRACE).await;
}

#[test]
fn progress_values_make_sense() {
    let progress = JobProgress::new("search", "Comparing", "3 of 12")
        .with_count(3, 12)
        .with_eta(Duration::from_millis(1_500))
        .with_best_result("12 ms")
        .with_metric("Checked", "1.2 million", "How many options were compared.")
        .with_details([1, 2]);
    assert_eq!(progress.fraction, Some(0.25));
    assert_eq!(progress.details, Some(serde_json::json!([1, 2])));
    let parsed: JobProgress =
        serde_json::from_value(serde_json::to_value(&progress).unwrap()).unwrap();
    assert_eq!(parsed, progress);

    let fraction = |value| {
        let progress = JobProgress::new("a", "b", "c").with_fraction(value);
        progress.fraction
    };
    assert_eq!(fraction(1.7), Some(1.0));
    assert_eq!(fraction(-1.0), Some(0.0));
    assert_eq!(fraction(f64::NAN), None);
    assert_eq!(progress.with_count(5, 0).fraction, Some(0.25));
}

#[test]
fn the_remaining_time_follows_from_the_progress() {
    let eta = |fraction| {
        let progress = JobProgress::new("a", "b", "c").with_fraction(fraction);
        progress.with_estimated_eta(Duration::from_secs(10)).eta_ms
    };
    assert_eq!(eta(0.25), Some(30_000));
    assert_eq!(eta(1.0), Some(0));
    for unknown in [0.0, 1e-300, f64::NAN] {
        assert_eq!(eta(unknown), None);
    }
}

#[test]
fn calculations_end_together_with_the_runtime() {
    const TOO_LONG: Duration = Duration::from_secs(20);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let group = TaskGroup::new();
    let (started, has_started) = std::sync::mpsc::channel();
    let start = std::time::Instant::now();
    runtime.block_on(async {
        let lane = JobRunner::new(&group).lane("test", LaneConfig::single(WhenBusy::Reject));
        let work = move |context: JobContext| {
            started.send(()).unwrap();
            while !context.should_stop() && start.elapsed() < TOO_LONG {
                std::thread::sleep(Duration::from_millis(1));
            }
            Ok(())
        };
        lane.submit_blocking(Job::new("endless"), work).unwrap();
        while has_started.try_recv().is_err() {
            tokio::task::yield_now().await;
        }
    });
    // Waits for the calculation, although nobody stopped the group.
    drop(runtime);
    assert!(start.elapsed() < TOO_LONG);
}

/// Many threads submit, cancel, and finish jobs at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn lanes_hold_their_limit_under_load() {
    let (group, runner) = runner();
    let running = Arc::new(AtomicUsize::new(0));
    let most = Arc::new(AtomicUsize::new(0));
    let started = Arc::new(AtomicUsize::new(0));
    let mut updates = runner.subscribe();
    let submitters: Vec<_> = (0..8)
        .map(|_| {
            let lane = runner.lane(
                "load",
                LaneConfig {
                    concurrency: 3,
                    when_busy: WhenBusy::Queue(50),
                },
            );
            let runner = runner.clone();
            let (running, most) = (Arc::clone(&running), Arc::clone(&most));
            let started = Arc::clone(&started);
            tokio::spawn(async move {
                for number in 0..200 {
                    let (running, most) = (Arc::clone(&running), Arc::clone(&most));
                    let count = Arc::clone(&started);
                    let submitted = lane.submit_blocking(Job::new("load"), move |context| {
                        count.fetch_add(1, Ordering::SeqCst);
                        let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                        most.fetch_max(now, Ordering::SeqCst);
                        std::thread::yield_now();
                        running.fetch_sub(1, Ordering::SeqCst);
                        context.check()
                    });
                    match submitted {
                        Ok(handle) if number % 3 == 0 => {
                            runner.cancel(handle.id());
                            handle.outcome().await;
                        }
                        Ok(handle) if number % 3 == 1 => {
                            assert_eq!(handle.outcome().await, JobOutcome::Finished(()));
                        }
                        Ok(_) => {}
                        Err(error) => assert_eq!(error, SubmitError::QueueFull),
                    }
                }
            })
        })
        .collect();
    for submitter in submitters {
        submitter.await.expect("submitter");
    }
    let idle = async {
        while runner.jobs().iter().any(|job| !job.state.is_final()) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(GRACE * 4, idle)
        .await
        .expect("no job got lost");
    assert!((1..=3).contains(&most.load(Ordering::SeqCst)));
    assert!(started.load(Ordering::SeqCst) >= 400);
    assert_eq!(running.load(Ordering::SeqCst), 0);
    assert_eq!(group.shutdown(GRACE).await, NOTHING);
    // A subscriber that never read anything is told that it missed updates.
    assert!(matches!(updates.try_recv(), Err(TryRecvError::Lagged(_))));
}
