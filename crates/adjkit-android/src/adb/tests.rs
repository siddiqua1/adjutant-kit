//! Reading what `adb` prints.

use std::future::ready;

use super::*;
use crate::testing::{FakeAdb, FakeDevice, FakeReply, FakeRoot};

const LIMIT: Duration = Duration::from_secs(5);
const SERIAL: &str = "127.0.0.1:5555";

/// Gives the same answer to every command.
struct Says(&'static str, &'static str);

impl AdbRunner for Says {
    fn run(&self, _: &AdbCommand) -> impl Future<Output = Result<AdbOutput, AdbError>> + Send {
        ready(Ok(AdbOutput {
            exit_code: Some(0),
            stdout: self.0.to_owned(),
            stderr: self.1.to_owned(),
        }))
    }
}

#[test]
fn device_list_is_read_without_the_noise() {
    let text = "\
* daemon not running; starting now at tcp:5037\r
* daemon started successfully\r
adb server version (41) doesn't match this client (40); killing...\r
List of devices attached\r
127.0.0.1:16384        device product:sample model:Sample_Phone device:sample transport_id:7\r
R5CSAMPLE              unauthorized usb:1-1 transport_id:2\r
emulator-5554          offline transport_id:3\r
usb-1                  no permissions (user in plugdev group; are your udev rules wrong?); see [http://example.test]\r
usb-2                  authorizing transport_id:5\r
usb-3                  sideload\r
usb-4                  detached\r
(no serial number)     no permissions\r
usb-5                  something new\r
\r
";
    let listed = parse_devices(text);
    let states: Vec<(&str, &ListedState)> = listed
        .iter()
        .map(|device| (device.serial.as_str(), &device.state))
        .collect();
    assert_eq!(
        states,
        [
            ("127.0.0.1:16384", &ListedState::Ready),
            ("R5CSAMPLE", &ListedState::Unauthorized),
            ("emulator-5554", &ListedState::Offline),
            ("usb-1", &ListedState::NoPermission),
            ("usb-2", &ListedState::Connecting),
            ("usb-3", &ListedState::Other("sideload".to_owned())),
            ("usb-4", &ListedState::Offline),
        ]
    );
    assert_eq!(listed[0].model.as_deref(), Some("Sample Phone"));
    assert_eq!(listed[0].transport_id, Some(7));
    // Old versions print neither of them.
    let plain = parse_devices("List of devices attached\nusb-1\tdevice\n");
    assert_eq!(
        (plain[0].model.as_deref(), plain[0].transport_id),
        (None, None)
    );
}

#[tokio::test]
async fn connecting_is_judged_by_the_text() {
    for text in [
        "connected to 127.0.0.1:5555",
        "already connected to 127.0.0.1:5555",
        "failed to authenticate to 127.0.0.1:5555",
    ] {
        let connected = Adb::new(Says(text, "")).connect(SERIAL).await;
        assert!(connected.expect(text));
    }
    for (stdout, stderr) in [
        ("cannot connect to 127.0.0.1:5555: refused (10061)", ""),
        ("failed to connect to '127.0.0.1:5555'", ""),
        ("", "* failed to start daemon"),
        ("", ""),
    ] {
        let connected = Adb::new(Says(stdout, stderr)).connect(SERIAL).await;
        assert!(connected.is_err(), "{stdout}{stderr}");
    }
}

#[tokio::test]
async fn nothing_is_connected_if_nothing_listens() {
    let fake = FakeAdb::new();
    let connected = Adb::new(fake.clone()).connect(SERIAL).await;
    assert!(!connected.expect("not an error"));
    assert_eq!(fake.commands(), Vec::<String>::new());
}

#[tokio::test]
async fn exit_code_comes_from_the_script_and_not_from_adb() {
    let shell = async |stdout| Adb::new(Says(stdout, "")).shell(SERIAL, "x", LIMIT).await;
    let output = shell("text\r\nadjkit-exit:3\r\n").await.expect("answer");
    assert_eq!(output.exit_code, Some(3));
    assert_eq!(output.stdout, "text\r\n");
    // Only the last one counts, and the text in front of it does not have to end a line.
    let output = shell("adjkit-exit:1 text adjkit-exit:0").await;
    assert!(output.expect("answer").succeeded());
}

#[tokio::test]
async fn answer_that_was_cut_off_is_a_failure() {
    for (stdout, stderr, message) in [
        ("some text", "", "some text"),
        ("some text", "error: closed", "error: closed"),
        ("text\nadjkit-exit:", "", "text adjkit-exit:"),
        ("", "", "the answer was cut off"),
    ] {
        let adb = Adb::new(Says(stdout, stderr));
        let error = adb.shell(SERIAL, "x", LIMIT).await.expect_err("cut off");
        assert!(error.to_string().ends_with(message), "{error}");
    }
}

#[tokio::test(start_paused = true)]
async fn scripts_arrive_unchanged_with_and_without_root() {
    let fake = FakeAdb::new();
    fake.plug_in(FakeDevice::new("usb-1").with_root(FakeRoot::Su));
    let adb = Adb::new(fake.clone());
    let script = "echo 'a  b'";
    let output = adb.shell("usb-1", script, LIMIT).await.expect("shell");
    assert_eq!(output.stdout, "a  b\n");
    let output = adb.root_shell("usb-1", script, LIMIT).await;
    assert_eq!(output.expect("root shell").stdout, "a  b\n");
    // Both were tried in a real shell.
    assert_eq!(
        fake.commands(),
        [
            r#"-s usb-1 shell (echo 'a  b'); echo "adjkit-exit:$?""#,
            r#"-s usb-1 shell (if [ "$(id -u)" = "0" ]; then sh -c 'echo '\''a  b'\'''; else su -c 'echo '\''a  b'\'''; fi); echo "adjkit-exit:$?""#,
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn forwarded_ports_are_told_apart() {
    let list =
        "host-12 tcp:41000 tcp:41000\n(reverse) tcp:4200 tcp:9999\nhost-12 tcp:4300 tcp:4300\n";
    let adb = Adb::new(Says(list, ""));
    for (port, is_forwarded) in [(4100, false), (4200, false), (4300, true), (41000, true)] {
        let answer = adb.is_reversed(SERIAL, port, LIMIT).await;
        assert_eq!(answer.expect("list"), is_forwarded, "{port}");
    }
}

#[tokio::test(start_paused = true)]
async fn port_that_is_not_forwarded_needs_no_removal() {
    let fake = FakeAdb::new();
    fake.plug_in(FakeDevice::new(SERIAL));
    let adb = Adb::new(fake.clone());
    adb.unreverse(SERIAL, 4100, LIMIT)
        .await
        .expect("nothing to do");

    adb.reverse(SERIAL, 4100, LIMIT).await.expect("forward");
    fake.reply_once("--remove", FakeReply::Fail("error: closed".to_owned()));
    let error = adb.unreverse(SERIAL, 4100, LIMIT).await;
    assert!(
        error
            .expect_err("still there")
            .to_string()
            .contains("closed")
    );
}

#[test]
fn long_texts_are_shortened_in_messages() {
    let command = AdbCommand::for_device("usb-1", ["shell", &"ä".repeat(200)], LIMIT);
    let label = command.to_string();
    assert!(label.starts_with("-s usb-1 shell ää"), "{label}");
    assert_eq!(label.chars().count(), 83);

    let output = AdbOutput {
        exit_code: Some(1),
        stdout: String::new(),
        stderr: format!("error:\n\t{}", "x".repeat(500)),
    };
    let message = output.failure(&"test").to_string();
    assert!(
        message.starts_with("`adb test` failed: error: xxx"),
        "{message}"
    );
    assert!(message.len() < 250, "{message}");
}
