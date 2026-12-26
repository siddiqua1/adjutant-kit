//! Everything that happens with one device, from finding it until the watcher stops.

use std::sync::Arc;
use std::time::Duration;

use adjkit_core::{Backoff, BackoffPolicy};
use tokio::sync::watch;
use tokio::time::{Instant, sleep, timeout};
use tokio_util::sync::CancellationToken;

use super::status::DeviceState;
use super::{DeviceHost, POLL_INTERVAL, Shared};
use crate::device::Device;
use crate::setup::{AttachStep, Attachment, Health, SetupError, Undone};

/// A device is given up after this many failures in a row. A device that was unplugged is
/// reported as gone before that.
const FAILURE_LIMIT: u32 = 5;
/// Longest time for putting a device back to normal.
const UNDO_LIMIT: Duration = Duration::from_secs(30);
/// How long a device stays attached without its app. Long enough to restart the app, which users
/// are asked to do after the certificate was installed.
const APP_PAUSE: Duration = Duration::from_secs(60);
/// The list of running apps can miss an app once.
const APP_MISSING_LIMIT: u32 = 2;
/// How often to check a device that is already attached.
const MONITOR_INTERVAL: Duration = Duration::from_secs(5);

/// Attaches one device again and again, whenever it is there.
pub(super) struct Session<H> {
    shared: Arc<Shared<H>>,
    id: String,
    /// Where to find the device; `None` while it is not connected.
    presence: watch::Receiver<Option<Device>>,
    cancel: CancellationToken,
    backoff: Backoff,
}

/// Why the work on a device ended.
enum End {
    /// The watcher stops.
    Stopped,
    /// The device is not connected any more.
    Gone,
    /// Start over at once.
    Again,
    Failed(SetupError),
}

impl<H: DeviceHost> Session<H> {
    pub(super) fn new(
        shared: Arc<Shared<H>>,
        id: String,
        presence: watch::Receiver<Option<Device>>,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            shared,
            id,
            presence,
            cancel,
            backoff: BackoffPolicy::default().start(),
        }
    }

    pub(super) async fn run(mut self) {
        while let Some(device) = self.wait_for_device().await {
            let failure = match self.serve(&device).await {
                End::Stopped => return,
                End::Gone => {
                    tracing::info!(device = self.id, "the device is gone");
                    continue;
                }
                End::Again => continue,
                End::Failed(error) => error,
            };
            let delay = self.backoff.next_delay();
            tracing::warn!(device = self.id, error = %failure, retry_in = ?delay, "the device could not be attached");
            self.show(DeviceState::Failed {
                reason: self.shared.reason(&failure),
            });
            // Whatever ends this early is noticed above.
            let _ = self.unless_interrupted(sleep(delay)).await;
        }
    }

    /// Attaches the device and keeps it attached until something ends it.
    async fn serve(&mut self, device: &Device) -> End {
        match self.clean_up(device).await {
            Ok(()) => {}
            Err(end) => return end,
        }
        if !self.shared.target.includes(&device.serial) {
            self.show(DeviceState::NotSelected);
            return self.wait_for_change().await;
        }
        if let Err(end) = self.wait_for_app(device).await {
            return end;
        }

        self.show_step(AttachStep::OpeningProxy);
        let device = &self.current(device);
        let opened = self.unless_interrupted(self.shared.host.open(device)).await;
        let (port, listener) = match opened {
            Ok(Ok(opened)) => opened,
            Ok(Err(error)) => return End::Failed(SetupError::Host(error)),
            Err(end) => return end,
        };
        let end = self.keep_attached(device, port).await;
        let end = self.detach(device, end).await;
        self.shared.host.close(device, listener).await;
        end
    }

    /// Undoes what an earlier run left behind, before anything new is changed.
    async fn clean_up(&self, device: &Device) -> Result<(), End> {
        let setup = &self.shared.setup;
        if setup.journal.load(&self.id).await.is_none() {
            return Ok(());
        }
        self.show_step(AttachStep::CleaningUp);
        tracing::info!(device = self.id, "undoing changes of an earlier run");
        let undo = setup.undo(&self.id, &device.serial);
        match self.unless_interrupted(undo).await? {
            Ok(Undone::Completely) => Ok(()),
            Ok(Undone::ExceptCertificate(error)) => {
                tracing::warn!(device = self.id, %error, "an old certificate is still installed");
                Ok(())
            }
            Err(error) => Err(End::Failed(error)),
        }
    }

    async fn wait_for_app(&mut self, device: &Device) -> Result<(), End> {
        if self.shared.setup.app.is_none() {
            return Ok(());
        }
        let mut failures = 0;
        loop {
            let serial = self.current(device).serial;
            let pid = self.shared.setup.app_pid(&serial);
            match self.unless_interrupted(pid).await? {
                Ok(Some(_)) => return Ok(()),
                Ok(None) => {
                    failures = 0;
                    // Do not make the user wait once it is back.
                    self.backoff.reset();
                }
                Err(error) => {
                    failures += 1;
                    if failures >= FAILURE_LIMIT {
                        return Err(End::Failed(error));
                    }
                }
            }
            self.show(DeviceState::WaitingForApp);
            self.unless_interrupted(sleep(POLL_INTERVAL)).await?;
        }
    }

    async fn keep_attached(&mut self, device: &Device, port: u16) -> End {
        let on_step = |step| self.show_step(step);
        let attaching = self.shared.setup.attach(device, port, &on_step);
        let attachment = match self.unless_interrupted(attaching).await {
            Ok(Ok(attachment)) => attachment,
            Ok(Err(error)) => return End::Failed(error),
            Err(end) => return end,
        };
        self.backoff.reset();
        match self.monitor(device, attachment).await {
            Ok(end) | Err(end) => end,
        }
    }

    /// Checks an attached device regularly. Only returns with the reason to detach it.
    async fn monitor(&self, device: &Device, attachment: Attachment) -> Result<End, End> {
        let setup = &self.shared.setup;
        let mut distrusting_pid = attachment.distrusting_pid;
        let mut failures = 0;
        let mut app_missing = 0;
        let mut app_seen = Instant::now();
        loop {
            self.show(DeviceState::Attached {
                port: attachment.port,
                restart_app: distrusting_pid.is_some(),
            });
            self.unless_interrupted(sleep(MONITOR_INTERVAL)).await?;

            let serial = self.current(device).serial;
            let health = self.unless_interrupted(setup.keep_alive(&serial, &attachment));
            match health.await? {
                Ok(Health::Good) => failures = 0,
                Ok(Health::Repaired) => {
                    tracing::info!(device = self.id, "the port is forwarded again");
                    failures = 0;
                }
                Ok(Health::Restarted) => return Ok(End::Again),
                Err(error) => {
                    failures += 1;
                    tracing::debug!(device = self.id, %error, failures, "the device does not answer");
                    if failures >= FAILURE_LIMIT {
                        return Ok(End::Failed(SetupError::Lost(Box::new(error))));
                    }
                    continue;
                }
            }

            if setup.app.is_none() {
                continue;
            }
            // Keep the last answer if this one fails; the device itself was fine just now.
            match self.unless_interrupted(setup.app_pid(&serial)).await? {
                Ok(Some(pid)) => {
                    app_missing = 0;
                    app_seen = Instant::now();
                    distrusting_pid = distrusting_pid.filter(|old| *old == pid);
                }
                Ok(None) => {
                    app_missing += 1;
                    if app_missing >= APP_MISSING_LIMIT {
                        distrusting_pid = None;
                    }
                    if app_seen.elapsed() >= APP_PAUSE {
                        tracing::info!(device = self.id, "the app was closed");
                        return Ok(End::Again);
                    }
                }
                Err(_) => {}
            }
        }
    }

    /// Puts the device back to normal. What fails here stays in the journal for later.
    async fn detach(&self, device: &Device, end: End) -> End {
        if matches!(end, End::Gone) {
            return end;
        }
        self.show(DeviceState::Detaching);
        let serial = self.current(device).serial;
        let undo = self.shared.setup.undo(&self.id, &serial);
        let result = timeout(UNDO_LIMIT, undo).await;
        let error = match result.unwrap_or(Err(SetupError::UndoTimeout)) {
            Ok(Undone::Completely) => return end,
            Ok(Undone::ExceptCertificate(error)) | Err(error) => error,
        };
        tracing::warn!(device = self.id, %error, "the device could not be put back to normal completely");
        match end {
            End::Again => End::Failed(error),
            end => end,
        }
    }

    /// Runs `work`, but drops it when the watcher stops or the device is gone.
    async fn unless_interrupted<T>(&self, work: impl Future<Output = T>) -> Result<T, End> {
        let mut presence = self.presence.clone();
        let gone = async move {
            let _ = presence.wait_for(Option::is_none).await;
        };
        tokio::select! {
            biased;
            () = self.cancel.cancelled() => Err(End::Stopped),
            () = gone => Err(End::Gone),
            result = work => Ok(result),
        }
    }

    /// Returns `None` when the watcher stops.
    async fn wait_for_device(&mut self) -> Option<Device> {
        if self.presence.borrow().is_none() {
            // Do not make the user wait once it is back.
            self.backoff.reset();
        }
        tokio::select! {
            biased;
            () = self.cancel.cancelled() => None,
            device = self.presence.wait_for(Option::is_some) => device.ok()?.clone(),
        }
    }

    async fn wait_for_change(&mut self) -> End {
        tokio::select! {
            biased;
            () = self.cancel.cancelled() => End::Stopped,
            _ = self.presence.changed() => End::Again,
        }
    }

    /// Returns what is known about the device now, which may have changed since `device`.
    fn current(&self, device: &Device) -> Device {
        self.presence
            .borrow()
            .clone()
            .unwrap_or_else(|| device.clone())
    }

    fn show(&self, state: DeviceState) {
        self.shared.board.set_state(&self.id, state);
    }

    fn show_step(&self, step: AttachStep) {
        self.show(DeviceState::Attaching { step });
    }
}
