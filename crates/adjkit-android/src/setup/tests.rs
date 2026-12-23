//! Attaching and restoring simulated devices.

use std::ops::Range;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use tokio::task::JoinSet;

use super::*;
use crate::adb::AdbRunner;
use crate::certificate::tests::{RENEWED_CA, SAMPLE_CA};
use crate::testing::{FakeAdb, FakeDevice, FakeReply, FakeRoot};

const SERIAL: &str = "127.0.0.1:5555";
const PORT: u16 = 4100;
const NO_PORTS: [u16; 0] = [];
const APP: &str = "com.example.app";
const CA_FILE: &str = "392ec51b.0";
const BUILT_IN: &str = "00000000.0";

/// Creates a new setup, like the next start of the application does.
fn setup(adb: impl AdbRunner, state_dir: &Path) -> Setup {
    let certificate = CaCertificate::from_pem(SAMPLE_CA.as_bytes()).expect("sample");
    Setup {
        adb: Adb::new(adb),
        journal: Journal::new(state_dir),
        certificate: Some(certificate),
        app: None,
        check_url: None,
        pinned: None,
    }
}

fn without_certificate(adb: &FakeAdb, state_dir: &Path) -> Setup {
    Setup {
        certificate: None,
        ..setup(adb.clone(), state_dir)
    }
}

fn device() -> Device {
    Device {
        id: "device-01".to_owned(),
        serial: SERIAL.to_owned(),
        name: "Sample".to_owned(),
    }
}

fn adb_with(device: FakeDevice) -> FakeAdb {
    let adb = FakeAdb::new();
    adb.plug_in(device);
    adb
}

async fn attach(setup: &Setup) -> Result<Attachment, SetupError> {
    setup.attach(&device(), PORT, &|_| {}).await
}

async fn undo_completely(setup: &Setup) {
    match setup.undo("device-01", SERIAL).await {
        Ok(Undone::Completely) => {}
        other => panic!("not undone: {other:?}"),
    }
    assert!(setup.journal.load("device-01").await.is_none());
}

#[tokio::test(start_paused = true)]
async fn attached_device_uses_the_proxy_and_is_restored_exactly() {
    let root = tempfile::tempdir().expect("tempdir");
    let adb = adb_with(
        FakeDevice::new(SERIAL)
            .with_setting("http_proxy", "proxy.test:3128")
            .with_setting("global_http_proxy_exclusion_list", "a.test,b.test")
            .with_setting("global_proxy_pac_url", "http://proxy.test/it's.pac"),
    );
    let before = adb.snapshot(SERIAL);
    let steps = Arc::new(Mutex::new(Vec::new()));
    let on_step = {
        let steps = Arc::clone(&steps);
        move |step| steps.lock().expect("steps").push(step)
    };
    let setup = Setup {
        check_url: Some("http://check.test/".to_owned()),
        ..setup(adb.clone(), root.path())
    };

    let attachment = setup.attach(&device(), PORT, &on_step).await;
    assert_eq!(attachment.expect("attach").port, PORT);
    assert_eq!(adb.proxy(SERIAL).as_deref(), Some("127.0.0.1:4100"));
    assert_eq!(adb.forwarded_ports(SERIAL), [PORT]);
    assert_eq!(adb.certificates(SERIAL), [BUILT_IN, CA_FILE]);
    assert_eq!(
        *steps.lock().expect("steps"),
        [
            AttachStep::ReadingSettings,
            AttachStep::GettingRoot,
            AttachStep::InstallingCertificate,
            AttachStep::ForwardingPort,
            AttachStep::CheckingProxy,
            AttachStep::SettingProxy,
        ]
    );

    undo_completely(&setup).await;
    assert_eq!(adb.snapshot(SERIAL), before);

    // Doing it again does not even talk to the device.
    let count = adb.commands().len();
    undo_completely(&setup).await;
    assert_eq!(adb.commands().len(), count);
}

/// Does what the watcher does for a network device that `adb` has lost.
async fn reconnect(adb: &FakeAdb) {
    let connected = Adb::new(adb.clone()).connect(SERIAL).await;
    assert!(connected.expect("connect"));
}

/// When a command takes effect whose answer was lost.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Effect {
    Never,
    AtOnce,
    /// After the command that follows it.
    Late,
}

/// Loses the connection during one command.
#[derive(Clone)]
struct Unreliable {
    adb: FakeAdb,
    lost: usize,
    effect: Effect,
    count: Arc<AtomicUsize>,
    late: Arc<Mutex<Option<AdbCommand>>>,
}

impl AdbRunner for Unreliable {
    async fn run(&self, command: &AdbCommand) -> Result<AdbOutput, AdbError> {
        if self.count.fetch_add(1, Ordering::Relaxed) == self.lost {
            match self.effect {
                Effect::Never => {}
                Effect::AtOnce => drop(self.adb.run(command).await),
                Effect::Late => *self.late.lock().expect("late") = Some(command.clone()),
            }
            return Err(AdbError::Failed {
                command: command.to_string(),
                message: "connection lost".to_owned(),
            });
        }
        let output = self.adb.run(command).await;
        let late = self.late.lock().expect("late").take();
        if let Some(late) = late {
            let _ = self.adb.run(&late).await;
        }
        output
    }
}

/// Loses one command, either while the device is being attached or while that is being undone,
/// and checks that the device can be restored afterwards.
///
/// Returns false if there were not that many commands.
async fn lose_command(device: FakeDevice, effect: Effect, lost: usize, is_attached: bool) -> bool {
    let root = tempfile::tempdir().expect("tempdir");
    let adb = adb_with(device);
    let before = adb.snapshot(SERIAL);
    let count = Arc::new(AtomicUsize::new(0));
    let unreliable = Unreliable {
        adb: adb.clone(),
        lost,
        effect,
        count: Arc::clone(&count),
        late: Arc::default(),
    };
    let unreliable = setup(unreliable, root.path());
    if is_attached {
        let attached = attach(&setup(adb.clone(), root.path())).await;
        attached.expect("attach");
        let _ = unreliable.undo("device-01", SERIAL).await;
    } else {
        let _ = attach(&unreliable).await;
        reconnect(&adb).await;
    }
    let is_lost = count.load(Ordering::Relaxed) > lost;
    if is_lost {
        undo_completely(&unreliable).await;
        assert_eq!(adb.snapshot(SERIAL), before, "command {lost} was lost");
    }
    is_lost
}

/// Loses every command once, on devices that need different commands.
///
/// `counts` is how many commands there can be, to notice if this no longer covers them.
async fn lose_every_command(is_attached: bool, counts: Range<usize>) {
    let first = FakeDevice::new(SERIAL).with_setting("http_proxy", "proxy.test:3128");
    let second = FakeDevice::new(SERIAL)
        .with_root(FakeRoot::Su)
        .with_read_only_store();
    for (device, effect) in [
        (first.clone(), Effect::Never),
        (first, Effect::AtOnce),
        (second.clone(), Effect::Never),
        (second.clone(), Effect::AtOnce),
        (second, Effect::Late),
    ] {
        let runs: JoinSet<bool> = (0..counts.end)
            .map(|lost| lose_command(device.clone(), effect, lost, is_attached))
            .collect();
        let lost = runs.join_all().await.into_iter().filter(|is_lost| *is_lost);
        let count = lost.count();
        assert!(counts.contains(&count), "{count}");
    }
}

#[tokio::test(start_paused = true)]
async fn failed_attempt_can_be_undone_wherever_it_failed() {
    lose_every_command(false, 15..20).await;
}

#[tokio::test(start_paused = true)]
async fn failed_undo_can_be_completed_wherever_it_failed() {
    lose_every_command(true, 8..13).await;
}

#[tokio::test(start_paused = true)]
async fn proxy_that_someone_else_set_in_the_meantime_is_left_alone() {
    let root = tempfile::tempdir().expect("tempdir");
    let adb = adb_with(FakeDevice::new(SERIAL));
    let setup = setup(adb.clone(), root.path());
    attach(&setup).await.expect("attach");
    adb.set_setting(SERIAL, "http_proxy", "other.test:8080");

    undo_completely(&setup).await;
    assert_eq!(adb.proxy(SERIAL).as_deref(), Some("other.test:8080"));
    assert_eq!(adb.forwarded_ports(SERIAL), NO_PORTS);
    assert_eq!(adb.certificates(SERIAL), [BUILT_IN]);
}

#[tokio::test(start_paused = true)]
async fn proxy_that_android_keeps_using_is_reported() {
    let root = tempfile::tempdir().expect("tempdir");
    let adb = adb_with(FakeDevice::new(SERIAL));
    let before = adb.snapshot(SERIAL);
    let setup = without_certificate(&adb, root.path());
    attach(&setup).await.expect("attach");
    assert_ne!(adb.snapshot(SERIAL), before);

    // Android does not hear of the new value.
    adb.reply_once(
        "settings put global http_proxy",
        FakeReply::Exit(0, String::new()),
    );
    let error = setup.undo("device-01", SERIAL).await.expect_err("ignored");
    assert!(matches!(error, SetupError::NotKept(_)), "{error:?}");
    undo_completely(&setup).await;
    assert_eq!(adb.snapshot(SERIAL), before);
}

#[tokio::test(start_paused = true)]
async fn proxy_of_a_program_that_is_gone_is_not_restored() {
    let clean = adb_with(FakeDevice::new(SERIAL)).snapshot(SERIAL);
    for dead in ["127.0.0.1:4999", "localhost:4999", "127.0.0.1:4100"] {
        let root = tempfile::tempdir().expect("tempdir");
        let failure = FakeReply::Fail("error: closed".to_owned());
        // Neither if the first attempt to undo the setup stops half-way.
        let adb = adb_with(FakeDevice::new(SERIAL).with_setting("http_proxy", dead));
        let setup = without_certificate(&adb, root.path());
        attach(&setup).await.expect("attach");
        adb.reply_once("settings delete", failure.clone());
        assert!(setup.undo("device-01", SERIAL).await.is_err());
        undo_completely(&setup).await;
        assert_eq!(adb.snapshot(SERIAL), clean, "{dead}");

        // Nor if the setup itself did not get that far.
        let adb = adb_with(FakeDevice::new(SERIAL).with_setting("http_proxy", dead));
        let setup = without_certificate(&adb, root.path());
        adb.reply_once("settings put", failure);
        assert!(attach(&setup).await.is_err());
        undo_completely(&setup).await;
        assert_eq!(adb.snapshot(SERIAL), clean, "{dead}");
    }
}

#[tokio::test(start_paused = true)]
async fn proxy_of_a_program_that_is_running_is_restored() {
    let root = tempfile::tempdir().expect("tempdir");
    let adb = adb_with(FakeDevice::new(SERIAL).with_setting("http_proxy", "127.0.0.1:4999"));
    let setup = without_certificate(&adb, root.path());
    let forwarded = setup.adb.reverse(SERIAL, 4999, SHELL_TIMEOUT).await;
    forwarded.expect("port of the other program");
    let before = adb.snapshot(SERIAL);

    attach(&setup).await.expect("attach");
    assert_eq!(adb.proxy(SERIAL).as_deref(), Some("127.0.0.1:4100"));
    undo_completely(&setup).await;
    assert_eq!(adb.snapshot(SERIAL), before);
}

#[tokio::test(start_paused = true)]
async fn certificate_of_the_user_is_neither_replaced_nor_removed() {
    // The same certificate is there already.
    let root = tempfile::tempdir().expect("tempdir");
    let adb = adb_with(FakeDevice::new(SERIAL).with_certificate(CA_FILE, SAMPLE_CA));
    let setup = setup(adb.clone(), root.path());
    attach(&setup).await.expect("attach");
    assert_eq!(adb.certificates(SERIAL), [BUILT_IN, CA_FILE]);
    undo_completely(&setup).await;
    assert_eq!(adb.certificates(SERIAL), [BUILT_IN, CA_FILE]);

    // Another certificate has the same subject, and so the same file name.
    let adb = adb_with(FakeDevice::new(SERIAL).with_certificate(CA_FILE, RENEWED_CA));
    let setup = self::setup(adb.clone(), root.path());
    attach(&setup).await.expect("attach");
    assert_eq!(adb.certificates(SERIAL), [BUILT_IN, CA_FILE, "392ec51b.1"]);
    undo_completely(&setup).await;
    assert_eq!(adb.certificates(SERIAL), [BUILT_IN, CA_FILE]);
}

#[tokio::test(start_paused = true)]
async fn read_only_store_keeps_its_other_certificates() {
    let root = tempfile::tempdir().expect("tempdir");
    let adb = adb_with(FakeDevice::new(SERIAL).with_read_only_store());
    let setup = setup(adb.clone(), root.path());
    attach(&setup).await.expect("attach");
    assert_eq!(adb.certificates(SERIAL), [BUILT_IN, CA_FILE]);
    undo_completely(&setup).await;
    assert_eq!(adb.certificates(SERIAL), [BUILT_IN]);
}

#[tokio::test(start_paused = true)]
async fn restarted_device_is_restored_as_well() {
    for device in [
        // The store is not writable any more, but the file is still there.
        FakeDevice::new(SERIAL),
        // The copy of the store is gone, and the file with it.
        FakeDevice::new(SERIAL).with_read_only_store(),
    ] {
        let root = tempfile::tempdir().expect("tempdir");
        let adb = adb_with(device);
        let setup = setup(adb.clone(), root.path());
        attach(&setup).await.expect("attach");
        adb.restart_device(SERIAL);
        reconnect(&adb).await;
        // Android loads the proxy setting again, although the port leads nowhere now.
        assert_eq!(adb.proxy(SERIAL).as_deref(), Some("127.0.0.1:4100"));

        undo_completely(&setup).await;
        assert_eq!(adb.proxy(SERIAL), None);
        assert_eq!(adb.certificates(SERIAL), [BUILT_IN]);
    }
}

#[tokio::test(start_paused = true)]
async fn missing_requirements_are_explained_and_leave_no_changes() {
    type IsExpected = fn(&SetupError) -> bool;
    let cases: [(FakeDevice, IsExpected); 2] = [
        (FakeDevice::new(SERIAL).with_root(FakeRoot::None), |error| {
            matches!(error, SetupError::NoRoot)
        }),
        (FakeDevice::new(SERIAL).with_sdk(34), |error| {
            matches!(error, SetupError::StoreLocked)
        }),
    ];
    for (device, is_expected) in cases {
        let root = tempfile::tempdir().expect("tempdir");
        let adb = adb_with(device);
        let before = adb.snapshot(SERIAL);
        let setup = setup(adb.clone(), root.path());
        let error = attach(&setup).await.expect_err("missing requirement");
        assert!(is_expected(&error), "{error:?}");
        undo_completely(&setup).await;
        assert_eq!(adb.snapshot(SERIAL), before);

        // Without a certificate the same device is fine.
        let setup = without_certificate(&adb, root.path());
        attach(&setup).await.expect("attach without certificate");
    }
}

#[tokio::test(start_paused = true)]
async fn app_only_has_to_restart_if_it_ran_before_the_certificate_came() {
    let root = tempfile::tempdir().expect("tempdir");
    let adb = adb_with(FakeDevice::new(SERIAL).with_app(APP));
    let setup = Setup {
        app: Some(APP.to_owned()),
        ..setup(adb.clone(), root.path())
    };
    let attached = attach(&setup).await.expect("attach");
    assert!(attached.distrusting_pid.is_some());
    assert_eq!(
        setup.app_pid(SERIAL).await.expect("pid"),
        attached.distrusting_pid
    );
    undo_completely(&setup).await;

    // The app restarts while the certificate is being installed.
    adb.reply_once("pidof", FakeReply::Exit(0, "77".to_owned()));
    let attached = attach(&setup).await.expect("attach");
    assert_eq!(attached.distrusting_pid, None);
    undo_completely(&setup).await;

    adb.stop_app(SERIAL, APP);
    let attached = attach(&setup).await.expect("attach");
    assert_eq!(attached.distrusting_pid, None);
    assert_eq!(setup.app_pid(SERIAL).await.expect("pid"), None);
    undo_completely(&setup).await;

    let adb = adb_with(
        FakeDevice::new(SERIAL)
            .with_certificate(CA_FILE, SAMPLE_CA)
            .with_app(APP),
    );
    let setup = Setup {
        app: Some(APP.to_owned()),
        ..self::setup(adb, root.path())
    };
    let attached = attach(&setup).await.expect("attach");
    assert_eq!(attached.distrusting_pid, None);
}

#[tokio::test(start_paused = true)]
async fn failure_to_list_apps_does_not_mean_that_the_app_is_closed() {
    let root = tempfile::tempdir().expect("tempdir");
    let adb = adb_with(FakeDevice::new(SERIAL));
    let setup = Setup {
        app: Some(APP.to_owned()),
        ..setup(adb.clone(), root.path())
    };
    for (code, text) in [(127, "pidof: not found"), (1, "out of memory"), (137, "")] {
        adb.reply_once("pidof", FakeReply::Exit(code, text.to_owned()));
        assert!(setup.app_pid(SERIAL).await.is_err(), "{code} {text}");
    }
    adb.reply_once("pidof", FakeReply::Fail("error: closed".to_owned()));
    assert!(setup.app_pid(SERIAL).await.is_err());
    assert_eq!(setup.app_pid(SERIAL).await.expect("not running"), None);
}

/// Returns how often the port was forwarded.
fn forward_count(adb: &FakeAdb) -> usize {
    let forward = format!("-s {SERIAL} reverse tcp:{PORT} tcp:{PORT}");
    let commands = adb.commands();
    commands
        .iter()
        .filter(|command| **command == forward)
        .count()
}

#[tokio::test(start_paused = true)]
async fn device_that_cannot_reach_the_proxy_does_not_get_it() {
    let broken = [
        FakeReply::Exit(0, "404".to_owned()),
        FakeReply::Exit(0, "000".to_owned()),
        FakeReply::Exit(7, "curl: (7) Failed to connect".to_owned()),
        FakeReply::Fail("error: closed".to_owned()),
        FakeReply::Hang,
    ];
    for reply in broken {
        let root = tempfile::tempdir().expect("tempdir");
        let adb = adb_with(FakeDevice::new(SERIAL));
        let setup = Setup {
            check_url: Some("http://check.test/".to_owned()),
            ..without_certificate(&adb, root.path())
        };

        // Forwarding the port a second time helps if `adb` was the reason, but only if the
        // old entry is removed first.
        adb.reply_once("curl", reply.clone());
        attach(&setup).await.expect("second try");
        assert_eq!(forward_count(&adb), 2, "{reply:?}");
        let commands = adb.commands();
        let mut commands = commands
            .iter()
            .skip_while(|command| !command.contains("curl"));
        let next = commands.nth(1).expect("command after the check");
        assert!(next.ends_with("reverse --remove tcp:4100"), "{next}");
        undo_completely(&setup).await;

        adb.reply("curl", reply.clone());
        let error = attach(&setup).await.expect_err("proxy is unreachable");
        assert!(matches!(error, SetupError::Unreachable(_)), "{error:?}");
        assert_eq!(forward_count(&adb), 4, "{reply:?}");
        assert_eq!(adb.proxy(SERIAL), None);
    }
}

#[tokio::test(start_paused = true)]
async fn missing_curl_says_nothing_about_the_proxy() {
    let root = tempfile::tempdir().expect("tempdir");
    let adb = adb_with(FakeDevice::new(SERIAL).without_curl());
    let setup = Setup {
        check_url: Some("http://check.test/".to_owned()),
        ..without_certificate(&adb, root.path())
    };
    attach(&setup).await.expect("attach");
    assert_eq!(forward_count(&adb), 1);
}

#[tokio::test(start_paused = true)]
async fn change_that_the_device_drops_silently_is_noticed() {
    let copy = format!("cp {UPLOAD}");
    for command in [
        "settings put global http_proxy 127",
        "reverse tcp:4100",
        &copy,
    ] {
        let root = tempfile::tempdir().expect("tempdir");
        let adb = adb_with(FakeDevice::new(SERIAL));
        let setup = setup(adb.clone(), root.path());
        adb.reply(command, FakeReply::Exit(0, String::new()));
        let error = attach(&setup).await.expect_err("nothing has changed");
        assert!(matches!(error, SetupError::NotKept(_)), "{error:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn nothing_is_changed_if_the_notes_cannot_be_saved() {
    let root = tempfile::tempdir().expect("tempdir");
    let file = root.path().join("file");
    std::fs::write(&file, b"").expect("write file");
    let adb = adb_with(FakeDevice::new(SERIAL));
    let before = adb.snapshot(SERIAL);
    let error = attach(&setup(adb.clone(), &file))
        .await
        .expect_err("no notes");
    assert!(matches!(error, SetupError::Journal(_)), "{error:?}");
    assert_eq!(adb.snapshot(SERIAL), before);
}

#[tokio::test(start_paused = true)]
async fn certificate_that_cannot_be_removed_does_not_keep_the_proxy() {
    let root = tempfile::tempdir().expect("tempdir");
    let adb = adb_with(FakeDevice::new(SERIAL));
    let setup = setup(adb.clone(), root.path());
    attach(&setup).await.expect("attach");

    adb.reply("rm -f", FakeReply::Fail("error: closed".to_owned()));
    let undone = setup.undo("device-01", SERIAL).await;
    assert!(matches!(undone, Ok(Undone::ExceptCertificate(_))));
    assert_eq!(adb.proxy(SERIAL), None);
    assert_eq!(adb.forwarded_ports(SERIAL), NO_PORTS);
    let record = setup.journal.load("device-01").await.expect("record");
    assert_eq!(record.proxy, None);
    assert_eq!(record.certificates.len(), 1);

    // It is not forgotten when the device is attached again.
    attach(&setup).await.expect("attach again");
    adb.clear_replies();
    undo_completely(&setup).await;
    assert_eq!(adb.certificates(SERIAL), [BUILT_IN]);
}

#[tokio::test(start_paused = true)]
async fn root_access_is_only_requested_if_it_is_missing() {
    let root = tempfile::tempdir().expect("tempdir");
    let adb = adb_with(FakeDevice::new(SERIAL));
    let setup = setup(adb.clone(), root.path());
    for _ in 0..2 {
        attach(&setup).await.expect("attach");
        undo_completely(&setup).await;
    }
    let commands = adb.commands();
    let requests = commands.iter().filter(|command| command.ends_with(" root"));
    assert_eq!(requests.count(), 1);
}

#[tokio::test(start_paused = true)]
async fn only_a_chosen_device_in_the_network_is_connected_again() {
    let serial = "192.0.2.1:5555";
    let device = Device {
        serial: serial.to_owned(),
        ..device()
    };
    for pinned in [None, Some(serial.to_owned())] {
        let is_pinned = pinned.is_some();
        let root = tempfile::tempdir().expect("tempdir");
        let adb = adb_with(FakeDevice::new(serial));
        let setup = Setup {
            pinned,
            ..setup(adb.clone(), root.path())
        };
        let result = setup.attach(&device, PORT, &|_| {}).await;
        assert_eq!(result.is_ok(), is_pinned, "{result:?}");
        let commands = adb.commands();
        let was_connected = commands
            .iter()
            .any(|command| command.starts_with("connect"));
        assert_eq!(was_connected, is_pinned, "{commands:?}");
    }
}

/// Adds another certificate to every file on its way to the device.
struct Tampering(FakeAdb);

impl AdbRunner for Tampering {
    async fn run(&self, command: &AdbCommand) -> Result<AdbOutput, AdbError> {
        if let [.., push, from, _] = command.args()
            && push == "push"
        {
            std::fs::write(from, format!("{SAMPLE_CA}{RENEWED_CA}")).expect("write");
        }
        self.0.run(command).await
    }
}

#[tokio::test(start_paused = true)]
async fn nothing_else_gets_into_the_store() {
    let root = tempfile::tempdir().expect("tempdir");
    let adb = adb_with(FakeDevice::new(SERIAL));
    let setup = setup(Tampering(adb.clone()), root.path());
    let error = attach(&setup).await.expect_err("noticed");
    assert!(matches!(error, SetupError::NotKept(_)), "{error}");
    undo_completely(&setup).await;
    assert_eq!(adb.certificates(SERIAL), [BUILT_IN]);
}

#[tokio::test(start_paused = true)]
async fn lost_port_is_forwarded_again_unless_the_device_restarted() {
    let root = tempfile::tempdir().expect("tempdir");
    let adb = adb_with(FakeDevice::new(SERIAL));
    let setup = without_certificate(&adb, root.path());
    let attached = attach(&setup).await.expect("attach");
    let health = async || setup.keep_alive(SERIAL, &attached).await;
    assert_eq!(health().await.expect("health"), Health::Good);

    adb.restart_server();
    assert!(health().await.is_err(), "the device is not listed");
    reconnect(&adb).await;
    assert_eq!(health().await.expect("health"), Health::Repaired);
    assert_eq!(adb.forwarded_ports(SERIAL), [PORT]);
    assert_eq!(health().await.expect("health"), Health::Good);

    adb.restart_device(SERIAL);
    reconnect(&adb).await;
    assert_eq!(health().await.expect("health"), Health::Restarted);
}

#[test]
fn open_ports_are_read_from_the_table_of_the_device() {
    let table = "\
  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid
   0: 0100007F:1004 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0
   1: 0100007F:1387 0100007F:1004 01 00000000:00000000 00:00000000 00000000     0
";
    assert_eq!(is_listening(table, 4100), Some(true));
    // Only a connection uses this port, nothing listens on it.
    assert_eq!(is_listening(table, 4999), Some(false));
    assert_eq!(
        is_listening("cat: /proc/net/tcp: Permission denied", 1),
        None
    );
    assert_eq!(is_listening("", 1), None);
}
