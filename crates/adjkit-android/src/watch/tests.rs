//! Whole runs of the watcher against simulated devices.

use std::sync::atomic::{AtomicU16, Ordering};

use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, timeout};

use super::*;
use crate::certificate::tests::SAMPLE_CA;
use crate::setup::AttachStep;
use crate::testing::{FakeAdb, FakeDevice, FakeReply, FakeRoot};

const USB: &str = "usb-1";
const OTHER_USB: &str = "usb-2";
const EMULATOR: &str = "127.0.0.1:16384";
const APP: &str = "com.example.app";
const MINUTE: Duration = Duration::from_secs(60);
/// A little longer than the time between two rounds of connecting devices.
const CONNECT_PAUSE: Duration = Duration::from_secs(12);

/// Hands out ports without opening them, and notes what happens in which order.
#[derive(Clone)]
struct TestHost {
    adb: FakeAdb,
    notes: Arc<Mutex<Vec<(Instant, String)>>>,
    next_port: Arc<AtomicU16>,
    failure: Arc<Mutex<Option<&'static str>>>,
}

impl TestHost {
    fn note(&self, what: &str, device: &Device) {
        // The device has to work normally before the listener opens and when it closes.
        let proxy = match self.adb.proxy(&device.serial) {
            Some(proxy) => format!(" with proxy {proxy}"),
            None => String::new(),
        };
        let note = format!("{what} {}{proxy}", device.serial);
        self.notes
            .lock()
            .expect("notes")
            .push((Instant::now(), note));
    }

    fn fail(&self, reason: Option<&'static str>) {
        *self.failure.lock().expect("failure") = reason;
    }

    /// Returns how many seconds there were between the notes.
    fn pauses(&self) -> Vec<u64> {
        let notes = self.notes.lock().expect("notes");
        notes
            .windows(2)
            .map(|pair| (pair[1].0 - pair[0].0).as_secs())
            .collect()
    }
}

impl DeviceHost for TestHost {
    type Listener = u16;

    async fn open(&self, device: &Device) -> Result<(u16, u16), Box<dyn Error + Send + Sync>> {
        self.note("open", device);
        sleep(Duration::from_millis(20)).await;
        let failure = *self.failure.lock().expect("failure");
        if let Some(reason) = failure {
            assert_ne!(reason, "panic");
            return Err(reason.into());
        }
        let port = self.next_port.fetch_add(1, Ordering::Relaxed);
        Ok((port, port))
    }

    async fn close(&self, device: &Device, _: u16) {
        self.note("close", device);
    }
}

/// A running watcher.
struct Run {
    host: TestHost,
    status: watch::Receiver<WatchStatus>,
    cancel: CancellationToken,
    task: JoinHandle<()>,
}

impl Run {
    fn start(adb: &FakeAdb, config: WatchConfig) -> Self {
        let host = TestHost {
            adb: adb.clone(),
            notes: Arc::default(),
            next_port: Arc::new(AtomicU16::new(4100)),
            failure: Arc::default(),
        };
        let watcher = DeviceWatcher::new(Adb::new(adb.clone()), config, host.clone());
        let status = watcher.status();
        let cancel = CancellationToken::new();
        Self {
            host,
            status,
            task: tokio::spawn(watcher.run(cancel.clone())),
            cancel,
        }
    }

    /// Waits until the status fits, for at most a few minutes on the paused clock.
    async fn until(&mut self, is_reached: impl Fn(&WatchStatus) -> bool) -> WatchStatus {
        let reached = timeout(10 * MINUTE, self.status.wait_for(|s| is_reached(s))).await;
        let reached = reached.map(|status| status.expect("watcher runs").clone());
        reached.unwrap_or_else(|_| panic!("not reached: {:#?}", *self.status.borrow()))
    }

    /// Waits until the device is in this state.
    async fn until_state(&mut self, serial: &str, state: &DeviceState) -> DeviceStatus {
        let is_there = |device: &&DeviceStatus| device.serial == serial && device.state == *state;
        let status = self
            .until(|status| status.devices.iter().any(|d| is_there(&d)))
            .await;
        status
            .devices
            .iter()
            .find(is_there)
            .expect("device")
            .clone()
    }

    /// Waits until the device is attached, and returns its id and port.
    async fn until_attached(&mut self, serial: &str) -> (String, u16) {
        let status = self.until(|status| port_of(status, serial).is_some()).await;
        let mut devices = status.devices.iter();
        let device = devices
            .find(|device| device.serial == serial)
            .expect("device");
        let port = port_of(&status, serial).expect("port");
        assert_eq!(
            self.host.adb.proxy(serial),
            Some(format!("127.0.0.1:{port}"))
        );
        assert!(self.host.adb.forwarded_ports(serial).contains(&port));
        (device.id.clone().expect("id"), port)
    }

    fn notes(&self) -> Vec<String> {
        let notes = self.host.notes.lock().expect("notes");
        notes.iter().map(|(_, note)| note.clone()).collect()
    }

    /// Stops the watcher and returns how long that took.
    async fn stop(self) -> Duration {
        let started = Instant::now();
        self.cancel.cancel();
        self.task.await.expect("the watcher ends normally");
        let status = self.status.borrow();
        assert_eq!(status.phase, WatchPhase::Stopped);
        assert_eq!(status.devices, Vec::new());
        started.elapsed()
    }
}

fn port_of(status: &WatchStatus, serial: &str) -> Option<u16> {
    let mut devices = status.devices.iter();
    match devices.find(|device| device.serial == serial)?.state {
        DeviceState::Attached { port, .. } => Some(port),
        _ => None,
    }
}

fn adb_with(devices: impl IntoIterator<Item = FakeDevice>) -> FakeAdb {
    let adb = FakeAdb::new();
    for device in devices {
        adb.plug_in(device);
    }
    adb
}

fn sample_certificate() -> CaCertificate {
    CaCertificate::from_pem(SAMPLE_CA.as_bytes()).expect("sample")
}

/// Counts the commands that contain a text.
fn count(adb: &FakeAdb, text: &str) -> usize {
    let commands = adb.commands();
    commands
        .iter()
        .filter(|command| command.contains(text))
        .count()
}

#[tokio::test(start_paused = true)]
async fn every_device_gets_its_own_listener_until_the_watcher_stops() {
    let root = tempfile::tempdir().expect("tempdir");
    let adb = adb_with([FakeDevice::new(USB).with_setting("http_proxy", "proxy.test:3128")]);
    adb.start_emulator(FakeDevice::new(EMULATOR).with_name("Main"));
    let mut run = Run::start(&adb, WatchConfig::automatic(root.path()));

    let (usb_id, usb_port) = run.until_attached(USB).await;
    let (emulator_id, emulator_port) = run.until_attached(EMULATOR).await;
    assert_ne!(usb_id, emulator_id);
    assert_ne!(usb_port, emulator_port);
    let status = run.status.borrow().clone();
    assert_eq!(status.phase, WatchPhase::Watching);
    assert_eq!(status.device(&usb_id).expect("usb").name, "Sample Phone");
    assert_eq!(status.device(&emulator_id).expect("emulator").name, "Main");

    let mut notes = run.notes();
    notes.sort();
    assert_eq!(
        notes,
        [
            "open 127.0.0.1:16384",
            "open usb-1 with proxy proxy.test:3128"
        ]
    );
    let host = run.host.clone();
    assert!(run.stop().await < Duration::from_secs(1));
    let mut notes: Vec<_> = host.notes.lock().expect("notes")[2..].to_vec();
    notes.sort_by(|(_, first), (_, second)| first.cmp(second));
    assert_eq!(notes[0].1, "close 127.0.0.1:16384");
    assert_eq!(notes[1].1, "close usb-1 with proxy proxy.test:3128");
    assert_eq!(adb.forwarded_ports(USB), Vec::<u16>::new());
    assert_eq!(adb.proxy(EMULATOR), None);
}

#[tokio::test(start_paused = true)]
async fn connected_emulator_does_not_wait_for_the_next_look() {
    let root = tempfile::tempdir().expect("tempdir");
    let adb = FakeAdb::new();
    adb.start_emulator(FakeDevice::new(EMULATOR));
    let started = Instant::now();
    let mut run = Run::start(&adb, WatchConfig::automatic(root.path()));
    run.until_attached(EMULATOR).await;
    assert!(started.elapsed() < POLL_INTERVAL);
    run.stop().await;
}

#[tokio::test(start_paused = true)]
async fn device_is_left_alone_until_the_app_runs() {
    let root = tempfile::tempdir().expect("tempdir");
    let adb = adb_with([FakeDevice::new(USB)]);
    let config = WatchConfig::automatic(root.path())
        .with_certificate(sample_certificate())
        .with_app(APP);
    let mut run = Run::start(&adb, config);
    run.until_state(USB, &DeviceState::WaitingForApp).await;
    sleep(MINUTE).await;
    for change in ["settings put", "reverse", " root", "push", "su -c"] {
        assert_eq!(count(&adb, change), 0, "{change}");
    }
    assert_eq!(run.notes(), Vec::<String>::new());

    adb.start_app(USB, APP);
    let (_, port) = run.until_attached(USB).await;
    // The app was there before the certificate, so it has to restart once.
    let restart_app = |restart_app| DeviceState::Attached { port, restart_app };
    run.until_state(USB, &restart_app(true)).await;
    adb.start_app(USB, APP);
    run.until_state(USB, &restart_app(false)).await;
    assert_eq!(run.notes(), ["open usb-1"]);

    // It may stay closed for a moment, but not for long.
    adb.stop_app(USB, APP);
    sleep(MINUTE / 2).await;
    assert_eq!(run.until_attached(USB).await.1, port);
    adb.start_app(USB, APP);
    sleep(MINUTE).await;
    assert_eq!(run.notes(), ["open usb-1"]);
    adb.stop_app(USB, APP);
    run.until_state(USB, &DeviceState::WaitingForApp).await;
    assert_eq!(run.notes(), ["open usb-1", "close usb-1"]);
    assert_eq!(adb.proxy(USB), None);
    run.stop().await;
}

#[tokio::test(start_paused = true)]
async fn hint_to_restart_the_app_survives_a_single_wrong_answer() {
    let root = tempfile::tempdir().expect("tempdir");
    let adb = adb_with([FakeDevice::new(USB).with_app(APP)]);
    let config = WatchConfig::automatic(root.path())
        .with_certificate(sample_certificate())
        .with_app(APP);
    let mut run = Run::start(&adb, config);
    let (_, port) = run.until_attached(USB).await;
    let restart_app = |restart_app| DeviceState::Attached { port, restart_app };
    adb.reply_once("pidof", FakeReply::Exit(1, String::new()));
    adb.reply_once("pidof", FakeReply::Fail("error: closed".to_owned()));
    sleep(MINUTE / 4).await;
    run.until_state(USB, &restart_app(true)).await;
    adb.stop_app(USB, APP);
    run.until_state(USB, &restart_app(false)).await;
    run.stop().await;
}

#[tokio::test(start_paused = true)]
async fn ui_can_follow_every_step() {
    let root = tempfile::tempdir().expect("tempdir");
    let adb = adb_with([FakeDevice::new(USB)]);
    let config = WatchConfig::automatic(root.path())
        .with_certificate(sample_certificate())
        .with_check_url("http://check.test/");
    let mut run = Run::start(&adb, config);
    let mut status = run.status.clone();
    let seen = tokio::spawn(async move {
        let mut seen = Vec::new();
        while status.changed().await.is_ok() {
            let status = status.borrow_and_update();
            let state = status.devices.first().map(|device| device.state.clone());
            if seen.last() != Some(&state) {
                seen.push(state);
            }
        }
        seen
    });
    let (_, port) = run.until_attached(USB).await;
    run.stop().await;

    let step = |step| Some(DeviceState::Attaching { step });
    let attached = DeviceState::Attached {
        port,
        restart_app: false,
    };
    let expected = [
        None,
        step(AttachStep::CleaningUp),
        step(AttachStep::OpeningProxy),
        step(AttachStep::ReadingSettings),
        step(AttachStep::GettingRoot),
        step(AttachStep::InstallingCertificate),
        step(AttachStep::ForwardingPort),
        step(AttachStep::CheckingProxy),
        step(AttachStep::SettingProxy),
        Some(attached),
        Some(DeviceState::Detaching),
        None,
    ];
    let seen = seen.await.expect("observer");
    assert_eq!(seen, expected);
}

/// Returns the reason if setting up this device failed.
fn failure_of(status: &WatchStatus, serial: &str) -> Option<String> {
    let mut devices = status.devices.iter();
    match &devices.find(|device| device.serial == serial)?.state {
        DeviceState::Failed { reason } => Some(reason.clone()),
        _ => None,
    }
}

#[tokio::test(start_paused = true)]
async fn gap_in_the_device_list_does_not_detach_a_device() {
    let root = tempfile::tempdir().expect("tempdir");
    let adb = adb_with([FakeDevice::new(USB)]);
    let mut run = Run::start(&adb, WatchConfig::automatic(root.path()));
    let (id, port) = run.until_attached(USB).await;
    let empty = FakeReply::Exit(0, "List of devices attached".to_owned());
    for _ in 0..2 {
        adb.reply_once("devices -l", empty.clone());
    }
    sleep(MINUTE).await;
    assert_eq!(run.until_attached(USB).await, (id.clone(), port));
    assert_eq!(run.notes(), ["open usb-1"]);

    // After a third one the device counts as gone. It could not be restored then, so that
    // happens when it is back.
    for _ in 0..3 {
        adb.reply_once("devices -l", empty.clone());
    }
    run.until(|status| status.devices.is_empty()).await;
    let (same_id, new_port) = run.until_attached(USB).await;
    assert_eq!(same_id, id);
    assert_ne!(new_port, port);
    assert_eq!(
        run.notes(),
        [
            "open usb-1",
            "close usb-1 with proxy 127.0.0.1:4100",
            "open usb-1"
        ]
    );
    run.stop().await;
}

#[tokio::test(start_paused = true)]
async fn emulator_that_returns_on_another_port_is_recognized_and_restored() {
    let root = tempfile::tempdir().expect("tempdir");
    let adb = FakeAdb::new();
    adb.start_emulator(FakeDevice::new("127.0.0.1:5555"));
    let mut run = Run::start(&adb, WatchConfig::automatic(root.path()));
    let (id, _) = run.until_attached("127.0.0.1:5555").await;

    adb.stop_device("127.0.0.1:5555");
    run.until(|status| status.phase == WatchPhase::Searching)
        .await;
    sleep(MINUTE).await;
    adb.change_serial("127.0.0.1:5555", "127.0.0.1:5557");
    adb.restart_device("127.0.0.1:5557");
    // Android still has the old setting, which leads nowhere now.
    assert_eq!(
        adb.proxy("127.0.0.1:5557").as_deref(),
        Some("127.0.0.1:4100")
    );

    let (same_id, _) = run.until_attached("127.0.0.1:5557").await;
    assert_eq!(same_id, id);
    assert_eq!(run.notes().last().expect("note"), "open 127.0.0.1:5557");
    run.stop().await;
    assert_eq!(adb.proxy("127.0.0.1:5557"), None);
}

#[tokio::test(start_paused = true)]
async fn restarted_adb_server_only_costs_the_forwarded_port() {
    let root = tempfile::tempdir().expect("tempdir");
    let adb = adb_with([FakeDevice::new(USB)]);
    let mut run = Run::start(&adb, WatchConfig::automatic(root.path()));
    let (_, port) = run.until_attached(USB).await;
    adb.restart_server();
    assert_eq!(adb.forwarded_ports(USB), Vec::<u16>::new());
    sleep(MINUTE / 6).await;
    assert_eq!(adb.forwarded_ports(USB), [port]);
    assert_eq!(run.notes(), ["open usb-1"]);
    run.stop().await;
}

#[tokio::test(start_paused = true)]
async fn restarted_device_is_set_up_from_the_beginning() {
    let root = tempfile::tempdir().expect("tempdir");
    let adb = adb_with([FakeDevice::new(USB)]);
    let mut run = Run::start(&adb, WatchConfig::automatic(root.path()));
    let (id, port) = run.until_attached(USB).await;
    adb.restart_device(USB);
    run.until(|status| port_of(status, USB) != Some(port)).await;
    assert_eq!(run.until_attached(USB).await.0, id);
    assert_eq!(run.notes(), ["open usb-1", "close usb-1", "open usb-1"]);
    run.stop().await;
}

#[tokio::test(start_paused = true)]
async fn other_device_with_the_same_serial_is_not_mistaken() {
    let (serial, moved) = ("127.0.0.1:5555", "127.0.0.1:5557");
    let root = tempfile::tempdir().expect("tempdir");
    let adb = adb_with([FakeDevice::new(serial)]);
    let mut run = Run::start(&adb, WatchConfig::automatic(root.path()));
    let (id, _) = run.until_attached(serial).await;

    // The list looks the same before and after this. The session of the first device is the
    // first one to notice.
    adb.stop_device(serial);
    adb.change_serial(serial, moved);
    adb.plug_in(FakeDevice::new(serial).with_android_id("0123"));
    let failure = FakeReply::Fail("error: protocol fault".to_owned());
    adb.reply("devices", failure);
    run.until(|status| failure_of(status, serial).is_some())
        .await;
    assert_eq!(count(&adb, "settings put"), 1);
    adb.clear_replies();
    // Now the first device is gone at once.
    let is_new = |device: &DeviceStatus| device.id.as_ref() != Some(&id);
    let status = run.until(|status| status.devices.iter().any(is_new)).await;
    assert_eq!(status.devices.len(), 1);
    run.until_attached(serial).await;
    run.stop().await;
    assert_eq!(adb.proxy(serial), None);

    // The first device could not be restored, and that is not forgotten.
    adb.restart_device(moved);
    let mut run = Run::start(&adb, WatchConfig::automatic(root.path()));
    assert_eq!(run.until_attached(moved).await.0, id);
    assert!(run.notes().contains(&format!("open {moved}")));
    run.stop().await;
}

#[tokio::test(start_paused = true)]
async fn failing_device_list_is_reported_but_detaches_nothing() {
    let root = tempfile::tempdir().expect("tempdir");
    let adb = adb_with([FakeDevice::new(USB)]);
    let mut run = Run::start(&adb, WatchConfig::automatic(root.path()));
    run.until_attached(USB).await;

    let failure = FakeReply::Fail("error: protocol fault".to_owned());
    adb.reply("devices -l", failure);
    sleep(MINUTE / 12).await;
    assert_eq!(run.status.borrow().phase, WatchPhase::Watching);
    let is_reported = |status: &WatchStatus| match &status.phase {
        WatchPhase::AdbFailed { reason } => reason.contains("protocol fault"),
        _ => false,
    };
    run.until(is_reported).await;
    sleep(MINUTE).await;
    run.until_attached(USB).await;
    adb.clear_replies();
    run.until(|status| status.phase == WatchPhase::Watching)
        .await;
    assert_eq!(run.notes(), ["open usb-1"]);
    run.stop().await;
}

#[tokio::test(start_paused = true)]
async fn attached_device_is_only_given_up_after_several_failures() {
    let root = tempfile::tempdir().expect("tempdir");
    let adb = adb_with([FakeDevice::new(USB)]);
    let mut run = Run::start(&adb, WatchConfig::automatic(root.path()));
    run.until_attached(USB).await;
    let failure = FakeReply::Fail("error: closed".to_owned());
    for _ in 0..4 {
        adb.reply_once("reverse --list", failure.clone());
    }
    sleep(MINUTE).await;
    assert_eq!(run.notes(), ["open usb-1"]);

    for _ in 0..5 {
        adb.reply_once("reverse --list", failure.clone());
    }
    let status = run.until(|status| failure_of(status, USB).is_some()).await;
    let reason = failure_of(&status, USB).expect("reason");
    assert!(reason.contains("stopped answering"), "{reason}");
    run.until_attached(USB).await;
    assert_eq!(run.notes(), ["open usb-1", "close usb-1", "open usb-1"]);
    run.stop().await;
}

#[tokio::test(start_paused = true)]
async fn missing_adb_is_reported_and_noticed_once_it_is_there() {
    let root = tempfile::tempdir().expect("tempdir");
    let adb = adb_with([FakeDevice::new(USB)]);
    adb.set_missing(true);
    let mut run = Run::start(&adb, WatchConfig::automatic(root.path()));
    let is_missing = |status: &WatchStatus| matches!(status.phase, WatchPhase::AdbMissing { .. });
    let status = run.until(is_missing).await;
    assert_eq!((status.adb, status.devices), (None, Vec::new()));

    adb.set_missing(false);
    run.until_attached(USB).await;
    assert!(run.status.borrow().adb.is_some());

    // Without `adb` the device cannot be restored, so that has to wait as well.
    adb.set_missing(true);
    let status = run.until(|status| failure_of(status, USB).is_some()).await;
    assert!(is_missing(&status));
    let reason = failure_of(&status, USB).expect("reason");
    assert!(reason.contains("stopped answering"), "{reason}");
    adb.set_missing(false);
    run.until_attached(USB).await;
    assert_eq!(run.notes().last().expect("note"), "open usb-1");
    run.stop().await;
    assert_eq!(adb.proxy(USB), None);
}

#[tokio::test(start_paused = true)]
async fn unusable_devices_are_listed_with_the_reason() {
    let root = tempfile::tempdir().expect("tempdir");
    let cases = [
        ("unauthorized", DeviceState::WaitingForAuthorization),
        ("authorizing", DeviceState::Connecting),
        ("offline", DeviceState::Offline),
        ("no permissions (udev rules)", DeviceState::NoPermission),
        (
            "recovery",
            DeviceState::WrongMode {
                mode: "recovery".to_owned(),
            },
        ),
    ];
    let adb = FakeAdb::new();
    for (listed_as, _) in &cases {
        let serial = format!("usb-{}", listed_as.replace(' ', "-"));
        adb.plug_in(FakeDevice::new(&serial));
        adb.set_state(&serial, listed_as);
    }
    let mut run = Run::start(&adb, WatchConfig::automatic(root.path()));
    let status = run.until(|status| !status.devices.is_empty()).await;
    let expected = cases.map(|(_, state)| state);
    let shown: Vec<_> = status
        .devices
        .into_iter()
        .map(|device| device.state)
        .collect();
    assert_eq!(shown, expected);
    assert_eq!(status.phase, WatchPhase::Searching);
    sleep(MINUTE).await;
    assert_eq!(run.notes(), Vec::<String>::new());

    adb.set_state("usb-unauthorized", "device");
    run.until_attached("usb-unauthorized").await;
    run.stop().await;
}

#[tokio::test(start_paused = true)]
async fn android_that_is_still_starting_is_not_touched() {
    let root = tempfile::tempdir().expect("tempdir");
    let adb = adb_with([FakeDevice::new(USB)]);
    adb.reply("sys.boot_completed", FakeReply::Exit(0, String::new()));
    let mut run = Run::start(&adb, WatchConfig::automatic(root.path()));
    run.until_state(USB, &DeviceState::Starting).await;
    sleep(MINUTE).await;
    assert_eq!(run.notes(), Vec::<String>::new());
    adb.clear_replies();
    let started = Instant::now();
    run.until_attached(USB).await;
    assert!(started.elapsed() < Duration::from_secs(5));
    run.stop().await;
}

#[tokio::test(start_paused = true)]
async fn hanging_device_does_not_hold_up_another_one() {
    let root = tempfile::tempdir().expect("tempdir");
    let adb = adb_with([FakeDevice::new(USB), FakeDevice::new(OTHER_USB)]);
    adb.reply("-s usb-1 shell", FakeReply::Hang);
    let mut run = Run::start(&adb, WatchConfig::automatic(root.path()));
    let started = Instant::now();
    run.until_attached(OTHER_USB).await;
    assert!(started.elapsed() < Duration::from_secs(10));
    run.until_state(USB, &DeviceState::NotAnswering).await;

    // It is asked less and less often.
    sleep(MINUTE).await;
    let before = count(&adb, "-s usb-1 shell");
    sleep(5 * MINUTE).await;
    let asked = count(&adb, "-s usb-1 shell") - before;
    assert!((7..=10).contains(&asked), "{asked}");
    adb.clear_replies();
    run.until_attached(USB).await;
    run.stop().await;
}

#[tokio::test(start_paused = true)]
async fn network_device_that_stays_offline_is_connected_again() {
    let root = tempfile::tempdir().expect("tempdir");
    let adb = FakeAdb::new();
    adb.start_emulator(FakeDevice::new(EMULATOR));
    let mut run = Run::start(&adb, WatchConfig::automatic(root.path()));
    run.until_attached(EMULATOR).await;
    adb.set_state(EMULATOR, "offline");
    run.until_state(EMULATOR, &DeviceState::Offline).await;
    run.until_attached(EMULATOR).await;
    assert_eq!(count(&adb, "disconnect 127.0.0.1:16384"), 1);
    run.stop().await;
}

#[tokio::test(start_paused = true)]
async fn network_device_may_come_back_on_its_own() {
    let root = tempfile::tempdir().expect("tempdir");
    let adb = FakeAdb::new();
    adb.start_emulator(FakeDevice::new(EMULATOR));
    let mut run = Run::start(&adb, WatchConfig::automatic(root.path()));
    run.until_attached(EMULATOR).await;
    // Long enough to be noticed once by the part that connects devices.
    adb.set_state(EMULATOR, "offline");
    sleep(CONNECT_PAUSE).await;
    adb.set_state(EMULATOR, "device");
    run.until_attached(EMULATOR).await;
    sleep(MINUTE).await;
    assert_eq!(count(&adb, "disconnect"), 0);
    run.stop().await;
}

#[tokio::test(start_paused = true)]
async fn port_of_another_program_is_rarely_tried_unless_it_is_pinned() {
    let root = tempfile::tempdir().expect("tempdir");
    let address = "127.0.0.1:5565";
    for (config, tries) in [
        (WatchConfig::automatic(root.path()), 9..=11),
        (WatchConfig::pinned(address, root.path()), 55..=61),
    ] {
        let adb = FakeAdb::new();
        adb.add_stranger(address);
        let mut run = Run::start(&adb, config);
        let status = run.until(|status| !status.devices.is_empty()).await;
        let DeviceState::ConnectionFailed { reason } = &status.devices[0].state else {
            panic!("{status:?}");
        };
        assert!(reason.contains("refused"), "{reason}");
        assert_eq!(status.phase, WatchPhase::Searching);
        sleep(10 * MINUTE).await;
        let tried = count(&adb, "connect 127.0.0.1:5565");
        assert!(tries.contains(&tried), "{tried}");
        run.stop().await;
    }
}

#[tokio::test(start_paused = true)]
async fn failed_connection_is_forgotten_once_nothing_listens() {
    let root = tempfile::tempdir().expect("tempdir");
    let adb = FakeAdb::new();
    adb.start_emulator(FakeDevice::new(EMULATOR));
    adb.reply("connect", FakeReply::Fail("error: closed".to_owned()));
    let mut run = Run::start(&adb, WatchConfig::automatic(root.path()));
    run.until(|status| !status.devices.is_empty()).await;
    adb.stop_device(EMULATOR);
    run.until(|status| status.devices.is_empty()).await;
    run.stop().await;
}

#[tokio::test(start_paused = true)]
async fn device_with_two_serials_is_attached_once() {
    let root = tempfile::tempdir().expect("tempdir");
    let adb = adb_with([FakeDevice::new("emulator-5554").with_alias("127.0.0.1:5555")]);
    adb.start_emulator(FakeDevice::new(EMULATOR).with_alias("127.0.0.1:7555"));
    let mut run = Run::start(&adb, WatchConfig::automatic(root.path()));
    let (id, port) = run.until_attached("127.0.0.1:5555").await;
    run.until(|status| status.devices.len() == 2).await;
    sleep(MINUTE).await;
    assert_eq!(run.status.borrow().devices.len(), 2);
    assert_eq!(run.notes().len(), 2);
    // The connection does not change as long as it works.
    assert_eq!(count(&adb, "reverse tcp:"), 2);

    // One connection is lost; the other one leads to the same device.
    let disconnected = Adb::new(adb.clone()).disconnect("127.0.0.1:5555").await;
    disconnected.expect("disconnect");
    run.until(|status| port_of(status, "emulator-5554").is_some())
        .await;
    sleep(MINUTE / 6).await;
    assert_eq!(run.until_attached("emulator-5554").await, (id, port));
    assert_eq!(run.notes().len(), 2);
    run.stop().await;
    assert_eq!(adb.proxy("emulator-5554"), None);
}

#[tokio::test(start_paused = true)]
async fn copies_of_an_emulator_keep_their_own_ids() {
    let root = tempfile::tempdir().expect("tempdir");
    let copy = |serial| FakeDevice::new(serial).with_android_id("0123456789abcdef");
    let adb = adb_with([copy(USB), copy(OTHER_USB)]);
    let mut run = Run::start(&adb, WatchConfig::automatic(root.path()));
    let (first, _) = run.until_attached(USB).await;
    let (second, _) = run.until_attached(OTHER_USB).await;
    assert_ne!(first, second);

    // The ids are written once, not at every look at the devices.
    let ids = root.path().join("devices.json");
    let copy_of_ids = root.path().join("copy.json");
    std::fs::rename(&ids, &copy_of_ids).expect("move ids");
    sleep(MINUTE).await;
    assert!(!ids.exists());
    std::fs::rename(&copy_of_ids, &ids).expect("move ids back");
    run.stop().await;

    // The next time only the second one runs.
    let adb = adb_with([copy(OTHER_USB)]);
    let mut run = Run::start(&adb, WatchConfig::automatic(root.path()));
    assert_eq!(run.until_attached(OTHER_USB).await.0, second);
    run.stop().await;
}

#[tokio::test(start_paused = true)]
async fn copy_does_not_take_the_id_of_a_device_that_is_away_for_a_moment() {
    let root = tempfile::tempdir().expect("tempdir");
    let copy = |serial| FakeDevice::new(serial).with_android_id("0123456789abcdef");
    let adb = adb_with([copy(USB)]);
    let mut run = Run::start(&adb, WatchConfig::automatic(root.path()));
    let first = run.until_attached(USB).await;
    adb.set_state(USB, "offline");
    adb.plug_in(copy(OTHER_USB));
    let (second, _) = run.until_attached(OTHER_USB).await;
    assert_ne!(second, first.0);
    adb.set_state(USB, "device");
    sleep(MINUTE).await;
    assert_eq!(run.until_attached(USB).await, first);
    assert_eq!(run.notes(), ["open usb-1", "open usb-2"]);
    run.stop().await;
}

/// Ends the watcher without giving it a chance to detach anything.
async fn crash(run: Run) {
    run.task.abort();
    assert!(run.task.await.expect_err("aborted").is_cancelled());
}

#[tokio::test(start_paused = true)]
async fn leftovers_of_a_crash_are_undone_by_the_next_run() {
    let root = tempfile::tempdir().expect("tempdir");
    let adb = adb_with([FakeDevice::new(USB).with_setting("http_proxy", "proxy.test:3128")]);
    let config = WatchConfig::automatic(root.path()).with_certificate(sample_certificate());
    let mut run = Run::start(&adb, config.clone());
    run.until_attached(USB).await;
    crash(run).await;
    assert_eq!(adb.proxy(USB).as_deref(), Some("127.0.0.1:4100"));

    let mut run = Run::start(&adb, config);
    run.until_attached(USB).await;
    // The original setting was back before the new listener opened.
    assert_eq!(run.notes(), ["open usb-1 with proxy proxy.test:3128"]);
    crash(run).await;

    // This also happens if the next run is not interested in the device.
    let config = WatchConfig::pinned(OTHER_USB, root.path());
    let mut run = Run::start(&adb, config.clone());
    run.until_state(USB, &DeviceState::NotSelected).await;
    assert_eq!(run.status.borrow().phase, WatchPhase::Searching);
    assert_eq!(adb.proxy(USB).as_deref(), Some("proxy.test:3128"));
    assert_eq!(adb.forwarded_ports(USB), Vec::<u16>::new());
    assert_eq!(adb.certificates(USB).len(), 1);
    assert_eq!(run.notes(), Vec::<String>::new());
    run.stop().await;

    // Afterwards the device is not even asked for its name.
    let before = count(&adb, "-s usb-1");
    let run = Run::start(&adb, config);
    sleep(MINUTE).await;
    assert_eq!(count(&adb, "-s usb-1"), before);
    run.stop().await;
}

#[tokio::test(start_paused = true)]
async fn failed_attempts_are_repeated_with_growing_delays() {
    let root = tempfile::tempdir().expect("tempdir");
    let adb = adb_with([FakeDevice::new(USB)]);
    let mut run = Run::start(&adb, WatchConfig::automatic(root.path()));
    run.host.fail(Some("no free port"));
    let status = run.until(|status| failure_of(status, USB).is_some()).await;
    let reason = failure_of(&status, USB).expect("reason");
    assert!(reason.contains("no free port"), "{reason}");

    sleep(5 * MINUTE).await;
    assert_eq!(run.host.pauses()[..8], [2, 4, 8, 16, 32, 60, 60, 60]);
    assert_eq!(count(&adb, "settings put"), 0);

    // After a success the delays are short again.
    run.host.fail(None);
    run.until_attached(USB).await;
    adb.reply(
        "reverse --list",
        FakeReply::Fail("error: closed".to_owned()),
    );
    run.until(|status| failure_of(status, USB).is_some()).await;
    adb.clear_replies();
    let started = Instant::now();
    run.until_attached(USB).await;
    assert!(started.elapsed() < Duration::from_secs(3));
    run.stop().await;
}

#[tokio::test(start_paused = true)]
async fn device_or_app_that_comes_back_does_not_wait_for_an_old_delay() {
    let root = tempfile::tempdir().expect("tempdir");
    let adb = adb_with([FakeDevice::new(USB).with_app(APP)]);
    let config = WatchConfig::automatic(root.path()).with_app(APP);
    let mut run = Run::start(&adb, config);
    run.host.fail(Some("no free port"));
    let pauses_after = async |run: &Run| {
        run.host.notes.lock().expect("notes").clear();
        sleep(MINUTE / 4).await;
        run.host.pauses()
    };

    // The next attempt is half a minute away.
    sleep(MINUTE * 9 / 2).await;
    adb.stop_device(USB);
    run.until(|status| status.devices.is_empty()).await;
    adb.restart_device(USB);
    adb.start_app(USB, APP);
    assert_eq!(pauses_after(&run).await, [2, 4]);

    sleep(5 * MINUTE).await;
    adb.stop_app(USB, APP);
    run.until_state(USB, &DeviceState::WaitingForApp).await;
    adb.start_app(USB, APP);
    assert_eq!(pauses_after(&run).await, [2, 4]);
    run.stop().await;
}

#[tokio::test(start_paused = true)]
async fn reasons_do_not_contain_the_home_folder() {
    const MESSAGE: &str = r"cannot open C:\Users\sample\key";
    let shown = |status: &WatchStatus| {
        let shown = serde_json::to_string(status).expect("json");
        assert!(shown.contains("cannot open"), "{shown}");
        assert!(!shown.contains("sample"), "{shown}");
    };
    let root = tempfile::tempdir().expect("tempdir");
    let adb = FakeAdb::new();
    adb.start_emulator(FakeDevice::new(EMULATOR).with_name("Main"));
    adb.reply("devices", FakeReply::Fail(MESSAGE.to_owned()));
    let mut run = Run::start(&adb, WatchConfig::automatic(root.path()));
    let is_broken = |status: &WatchStatus| matches!(status.phase, WatchPhase::AdbFailed { .. });
    shown(&run.until(is_broken).await);

    adb.clear_replies();
    adb.reply("connect", FakeReply::Fail(MESSAGE.to_owned()));
    let status = run.until(|status| !status.devices.is_empty()).await;
    assert_eq!(status.devices[0].name, "Main");
    shown(&status);

    adb.clear_replies();
    run.host.fail(Some(MESSAGE));
    let has_failed = |status: &WatchStatus| failure_of(status, EMULATOR).is_some();
    shown(&run.until(has_failed).await);
    run.stop().await;
}

#[tokio::test(start_paused = true)]
async fn hanging_root_request_is_given_up_and_repeated() {
    let root = tempfile::tempdir().expect("tempdir");
    let adb = adb_with([FakeDevice::new(USB)]);
    adb.reply_once("usb-1 root", FakeReply::Hang);
    let config = WatchConfig::automatic(root.path()).with_certificate(sample_certificate());
    let mut run = Run::start(&adb, config);
    let step = AttachStep::GettingRoot;
    run.until_state(USB, &DeviceState::Attaching { step }).await;
    let status = run.until(|status| failure_of(status, USB).is_some()).await;
    let reason = failure_of(&status, USB).expect("reason");
    assert!(reason.contains("did not finish"), "{reason}");
    run.until_attached(USB).await;
    assert_eq!(run.notes(), ["open usb-1", "close usb-1", "open usb-1"]);
    run.stop().await;
}

#[tokio::test(start_paused = true)]
async fn missing_root_is_explained() {
    let root = tempfile::tempdir().expect("tempdir");
    let adb = adb_with([FakeDevice::new(USB).with_root(FakeRoot::None)]);
    let config = WatchConfig::automatic(root.path()).with_certificate(sample_certificate());
    let mut run = Run::start(&adb, config);
    let status = run.until(|status| failure_of(status, USB).is_some()).await;
    let reason = failure_of(&status, USB).expect("reason");
    assert!(reason.contains("turn on root"), "{reason}");
    assert_eq!(adb.proxy(USB), None);
    run.stop().await;
}

#[tokio::test(start_paused = true)]
async fn stopping_while_a_device_is_being_attached_restores_it() {
    for hangs_at in [
        "usb-1 root",
        "push",
        "usb-1 reverse tcp",
        "settings put global http_proxy 127",
    ] {
        let root = tempfile::tempdir().expect("tempdir");
        let adb = adb_with([FakeDevice::new(USB)]);
        adb.reply(hangs_at, FakeReply::Hang);
        let config = WatchConfig::automatic(root.path()).with_certificate(sample_certificate());
        let run = Run::start(&adb, config);
        while count(&adb, hangs_at) == 0 {
            sleep(Duration::from_millis(10)).await;
        }
        let host = run.host.clone();
        let took = run.stop().await;
        assert!(took < Duration::from_secs(2), "{hangs_at}: {took:?}");
        assert_eq!(adb.proxy(USB), None, "{hangs_at}");
        assert_eq!(adb.forwarded_ports(USB), Vec::<u16>::new(), "{hangs_at}");
        assert_eq!(adb.certificates(USB).len(), 1, "{hangs_at}");
        assert_eq!(host.notes.lock().expect("notes").len(), 2, "{hangs_at}");
    }
}

#[tokio::test(start_paused = true)]
async fn stopping_does_not_wait_forever_for_a_hanging_device() {
    for hangs_at in ["-s usb-1", "usb-1 root"] {
        let root = tempfile::tempdir().expect("tempdir");
        let adb = adb_with([FakeDevice::new(USB)]);
        let config = WatchConfig::automatic(root.path()).with_certificate(sample_certificate());
        let mut run = Run::start(&adb, config);
        run.until_attached(USB).await;
        // Without this, root access is not requested again.
        adb.reply("(id)", FakeReply::Exit(0, "uid=2000(shell)".to_owned()));
        adb.reply(hangs_at, FakeReply::Hang);
        let took = run.stop().await;
        assert!(took < Duration::from_secs(31), "{hangs_at}: {took:?}");

        // The notes are still there, so the next run can finish the job.
        adb.clear_replies();
        let mut run = Run::start(&adb, WatchConfig::pinned(OTHER_USB, root.path()));
        run.until_state(USB, &DeviceState::NotSelected).await;
        assert_eq!(adb.proxy(USB), None, "{hangs_at}");
        assert_eq!(adb.certificates(USB).len(), 1, "{hangs_at}");
        run.stop().await;
    }
}

#[tokio::test(start_paused = true)]
async fn only_the_pinned_device_is_touched() {
    let root = tempfile::tempdir().expect("tempdir");
    let adb = adb_with([FakeDevice::new("emulator-5554"), FakeDevice::new(USB)]);
    adb.start_emulator(FakeDevice::new(EMULATOR));
    // The other name of `emulator-5554`.
    let config = WatchConfig::pinned("127.0.0.1:5555", root.path());
    let mut run = Run::start(&adb, config);
    run.until_attached("emulator-5554").await;
    run.until_state(USB, &DeviceState::NotSelected).await;
    sleep(MINUTE).await;
    assert_eq!(count(&adb, "-s usb-1"), 0);
    assert_eq!(count(&adb, "connect 127.0.0.1:16384"), 0);
    assert_eq!(run.notes(), ["open emulator-5554"]);
    run.stop().await;
}

#[tokio::test(start_paused = true)]
async fn pinned_connection_is_used_once_it_is_there() {
    let network = "device.test:5555";
    let root = tempfile::tempdir().expect("tempdir");
    let adb = adb_with([FakeDevice::new(USB).with_alias(network)]);
    let config = WatchConfig::pinned(network, root.path());
    let mut run = Run::start(&adb, config.clone());
    let (id, _) = run.until_attached(network).await;
    crash(run).await;

    // Only the cable is left, and nobody asked for that one.
    adb.restart_server();
    adb.reply_once("connect", FakeReply::Fail("error: closed".to_owned()));
    let mut run = Run::start(&adb, config);
    run.until_state(USB, &DeviceState::NotSelected).await;
    assert_eq!(run.notes(), Vec::<String>::new());
    assert_eq!(run.until_attached(network).await.0, id);
    run.stop().await;
}

#[tokio::test(start_paused = true)]
async fn pinned_emulator_is_connected_once_it_runs() {
    let root = tempfile::tempdir().expect("tempdir");
    let adb = FakeAdb::new();
    let mut run = Run::start(&adb, WatchConfig::pinned(EMULATOR, root.path()));
    run.until(|status| status.phase == WatchPhase::Searching)
        .await;
    sleep(MINUTE).await;
    adb.start_emulator(FakeDevice::new(EMULATOR));
    let started = Instant::now();
    run.until_attached(EMULATOR).await;
    assert!(started.elapsed() < MINUTE / 5);
    run.stop().await;
}

#[tokio::test(start_paused = true)]
async fn new_name_is_shown_without_attaching_again() {
    let root = tempfile::tempdir().expect("tempdir");
    let adb = FakeAdb::new();
    adb.start_emulator(FakeDevice::new(EMULATOR).with_name("MuMu 0"));
    let mut run = Run::start(&adb, WatchConfig::automatic(root.path()));
    let attached = run.until_attached(EMULATOR).await;
    adb.rename(EMULATOR, "Main");
    let status = run.until(|status| status.devices[0].name == "Main").await;
    assert_eq!(status.device(&attached.0).expect("device").serial, EMULATOR);
    assert_eq!(run.until_attached(EMULATOR).await, attached);
    assert_eq!(run.notes().len(), 1);
    run.stop().await;
}

#[tokio::test(start_paused = true)]
async fn panic_of_the_host_only_affects_one_device() {
    let root = tempfile::tempdir().expect("tempdir");
    let adb = adb_with([FakeDevice::new(USB)]);
    let mut run = Run::start(&adb, WatchConfig::automatic(root.path()));
    run.host.fail(Some("panic"));
    let status = run.until(|status| failure_of(status, USB).is_some()).await;
    let reason = failure_of(&status, USB).expect("reason");
    assert!(reason.contains("internal error"), "{reason}");

    run.host.fail(None);
    adb.plug_in(FakeDevice::new(OTHER_USB));
    run.until_attached(OTHER_USB).await;
    // As the reason says, connecting the device again helps.
    adb.stop_device(USB);
    run.until(|status| status.devices.len() == 1).await;
    adb.restart_device(USB);
    run.until_attached(USB).await;
    run.stop().await;
}

#[tokio::test(start_paused = true)]
async fn repair_command_restores_what_a_crash_left_behind() {
    let root = tempfile::tempdir().expect("tempdir");
    let fake = adb_with([FakeDevice::new(USB)]);
    fake.start_emulator(FakeDevice::new(EMULATOR));
    let adb = Adb::new(fake.clone());
    let mut run = Run::start(&fake, WatchConfig::automatic(root.path()));
    let (usb_id, _) = run.until_attached(USB).await;
    let (emulator_id, _) = run.until_attached(EMULATOR).await;
    crash(run).await;

    fake.set_missing(true);
    let result = restore_leftovers(&adb, root.path()).await;
    assert!(matches!(result, Err(AdbError::NotFound)));

    fake.set_missing(false);
    fake.stop_device(USB);
    adb.disconnect(EMULATOR).await.expect("disconnect");
    let leftovers = restore_leftovers(&adb, root.path()).await.expect("adb");
    assert_eq!(leftovers.len(), 2);
    for leftover in leftovers {
        if leftover.device_id == usb_id {
            assert!(matches!(leftover.result, Err(SetupError::NotConnected)));
        } else {
            assert_eq!(leftover.device_id, emulator_id);
            leftover.result.expect("restored");
        }
    }
    assert_eq!(fake.proxy(EMULATOR), None);

    fake.restart_device(USB);
    let leftovers = restore_leftovers(&adb, root.path()).await.expect("adb");
    assert_eq!(leftovers.len(), 1);
    assert!(leftovers[0].result.is_ok());
    assert_eq!(fake.proxy(USB), None);

    // Now there is nothing left to do.
    let before = fake.commands().len();
    let leftovers = restore_leftovers(&adb, root.path()).await.expect("adb");
    assert!(leftovers.is_empty());
    assert_eq!(fake.commands().len(), before);
}

#[test]
fn status_has_a_flat_json_form() {
    let device = |id: Option<&str>, state| DeviceStatus {
        id: id.map(str::to_owned),
        serial: USB.to_owned(),
        name: "Sample".to_owned(),
        state,
    };
    let status = WatchStatus {
        phase: WatchPhase::AdbFailed {
            reason: "broken".to_owned(),
        },
        adb: Some(crate::AdbProgram {
            path: "adb".into(),
            source: crate::AdbSource::SearchPath,
        }),
        devices: vec![
            device(
                Some("android-1"),
                DeviceState::Attached {
                    port: 4100,
                    restart_app: true,
                },
            ),
            device(
                None,
                DeviceState::Attaching {
                    step: AttachStep::SettingProxy,
                },
            ),
            device(None, DeviceState::WaitingForAuthorization),
        ],
    };
    assert_eq!(
        serde_json::to_value(&status).expect("json"),
        serde_json::json!({
            "phase": "adb_failed",
            "reason": "broken",
            "adb": { "path": "adb", "source": "search_path" },
            "devices": [
                {
                    "id": "android-1", "serial": "usb-1", "name": "Sample",
                    "state": "attached", "port": 4100, "restart_app": true,
                },
                {
                    "id": null, "serial": "usb-1", "name": "Sample",
                    "state": "attaching", "step": "setting_proxy",
                },
                {
                    "id": null, "serial": "usb-1", "name": "Sample",
                    "state": "waiting_for_authorization",
                },
            ],
        })
    );
}
