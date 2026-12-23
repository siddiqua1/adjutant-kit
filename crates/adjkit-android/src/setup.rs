//! Pointing a device at the local proxy, and putting everything back.

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::error::Error;
use std::io;
use std::time::Duration;

use serde::Serialize;
use tokio::task::spawn_blocking;
use tokio::time::{Instant, sleep};

use crate::adb::{Adb, AdbCommand, AdbError, AdbOutput, quote};
use crate::certificate::CaCertificate;
use crate::device::{Answer, Device, Identity, answers, canonical_address, identify, joined};
use crate::journal::{InstalledCertificate, Journal, ProxyChange, Record};

const SHELL_TIMEOUT: Duration = Duration::from_secs(15);
const PUSH_TIMEOUT: Duration = Duration::from_secs(60);
const CERTIFICATE_TIMEOUT: Duration = Duration::from_secs(60);
const ROOT_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a device may take to come back after `adb root` restarted its connection.
const RECONNECT_TIMEOUT: Duration = Duration::from_secs(60);
const RECONNECT_INTERVAL: Duration = Duration::from_secs(1);
/// Undoing gets less time, because the user may be waiting for the application to close.
const UNDO_TIMEOUT: Duration = Duration::from_secs(10);
/// Regular checks are repeated soon anyway.
const POLL_TIMEOUT: Duration = Duration::from_secs(5);
const CHECK_SECONDS: u32 = 5;
/// How often to look whether Android has noticed a new proxy. That normally takes it a few
/// milliseconds.
const REACTION_CHECKS: u32 = 10;
const REACTION_INTERVAL: Duration = Duration::from_millis(200);

const HTTP_PROXY: &str = "http_proxy";
const PROXY_HOST: &str = "global_http_proxy_host";
const PROXY_PORT: &str = "global_http_proxy_port";
/// Global settings that Android changes along with `http_proxy`.
const PROXY_SETTINGS: [&str; 5] = [
    PROXY_HOST,
    PROXY_PORT,
    "global_http_proxy_exclusion_list",
    "global_proxy_pac_url",
    HTTP_PROXY,
];

/// Folder of the certificates that all apps trust.
const STORE: &str = "/system/etc/security/cacerts";
/// Android 14 and newer read the certificates from here instead, and nothing can be added.
const LOCKED_STORE: &str = "/apex/com.android.conscrypt/cacerts";
const FIRST_LOCKED_SDK: u32 = 34;
const STORE_COPY: &str = "/data/local/tmp/adjkit-cacerts";
const UPLOAD: &str = "/data/local/tmp/adjkit-ca.pem";
/// More certificates with one subject than a device can sensibly have.
const MAX_SAME_SUBJECT: u32 = 10;

/// What is happening while a device is being attached.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachStep {
    /// Looking for changes that an earlier run left behind, and undoing them.
    CleaningUp,
    /// Waiting for the host to open a proxy for this device.
    OpeningProxy,
    /// Reading the settings that will be put back later.
    ReadingSettings,
    /// Asking the device for root access.
    GettingRoot,
    /// Adding the certificate to the system store.
    InstallingCertificate,
    /// Forwarding a port of the device to the proxy.
    ForwardingPort,
    /// Letting the device send a request through the proxy.
    CheckingProxy,
    /// Switching the device to the proxy.
    SettingProxy,
}

/// Why a device could not be attached or restored.
#[derive(Debug, thiserror::Error)]
pub enum SetupError {
    /// A command for the device failed.
    #[error("{action}: {source}")]
    Command {
        /// What did not work, in plain words.
        action: &'static str,
        /// The failure of the command.
        source: AdbError,
    },
    /// Root access is needed for the certificate, but the device refuses it.
    #[error(
        "the device does not allow root access, which is needed to install the certificate; turn on root in the settings of the emulator"
    )]
    NoRoot,
    /// This Android version does not let anyone add certificates to the system store.
    #[error("Android 14 and newer do not allow adding certificates to the system store")]
    StoreLocked,
    /// A command reported success, but the device did not keep the change.
    #[error("the device did not keep the change: {0}")]
    NotKept(&'static str),
    /// The device cannot reach the proxy although the port is forwarded.
    #[error("the device cannot reach the local proxy: {0}")]
    Unreachable(String),
    /// The notes needed to undo the changes could not be written.
    #[error("the notes needed to undo the setup could not be saved: {0}")]
    Journal(#[source] io::Error),
    /// The certificate could not be written to a temporary file.
    #[error("the certificate could not be prepared: {0}")]
    Upload(#[source] io::Error),
    /// The host could not open a proxy for this device.
    #[error("the local proxy for this device could not be started: {0}")]
    Host(#[source] Box<dyn Error + Send + Sync>),
    /// The device is not connected, so nothing on it can be changed.
    #[error("the device is not connected; start it and try again")]
    NotConnected,
    /// Android is not far enough yet to change its settings.
    #[error("Android is still starting on the device")]
    Starting,
    /// An attached device stopped answering.
    #[error("the device stopped answering: {0}")]
    Lost(#[source] Box<SetupError>),
    /// Undoing the changes took too long.
    #[error("the device did not answer in time while its settings were being restored")]
    UndoTimeout,
}

trait Describe<T> {
    /// Says in plain words what a failed command was meant to do.
    fn describe(self, action: &'static str) -> Result<T, SetupError>;
}

impl<T> Describe<T> for Result<T, AdbError> {
    fn describe(self, action: &'static str) -> Result<T, SetupError> {
        self.map_err(|source| SetupError::Command { action, source })
    }
}

/// Everything needed to attach any device.
#[derive(Debug, Clone)]
pub(crate) struct Setup {
    pub(crate) adb: Adb,
    pub(crate) journal: Journal,
    pub(crate) certificate: Option<CaCertificate>,
    pub(crate) app: Option<String>,
    pub(crate) check_url: Option<String>,
    /// The only device outside of this computer that may be connected again.
    pub(crate) pinned: Option<String>,
}

/// A device that uses the local proxy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Attachment {
    pub(crate) port: u16,
    boot_id: String,
    /// Process of the app if it was already running when the certificate was installed. It has
    /// loaded its list of trusted certificates before that.
    pub(crate) distrusting_pid: Option<u32>,
}

/// State of an attached device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Health {
    Good,
    /// The port was not forwarded any more, and is again now.
    Repaired,
    /// The device restarted, so everything has to be set up again.
    Restarted,
}

/// Result of undoing the changes to a device.
#[derive(Debug)]
pub(crate) enum Undone {
    Completely,
    /// The device works normally again, but still trusts the certificate.
    ExceptCertificate(SetupError),
}

impl Setup {
    /// Makes a device use the proxy that listens on `port` of this computer.
    ///
    /// Every change is noted on disk before it is made. If this fails or is dropped half-way,
    /// call [`Self::undo`]. It must also be called before, to clean up after an earlier run.
    pub(crate) async fn attach(
        &self,
        device: &Device,
        port: u16,
        on_step: &(dyn Fn(AttachStep) + Send + Sync),
    ) -> Result<Attachment, SetupError> {
        let serial = &device.serial;
        on_step(AttachStep::ReadingSettings);
        let identity = self.identify(serial, SHELL_TIMEOUT).await?;
        let previous = self
            .settings(serial, &PROXY_SETTINGS, SHELL_TIMEOUT)
            .await?;
        let left_over = self.journal.load(&device.id).await;
        let mut record = Record {
            device_id: device.id.clone(),
            fingerprint: identity.fingerprint(),
            name: device.name.clone(),
            proxy: Some(ProxyChange { port, previous }),
            certificates: left_over.map_or_else(Vec::new, |record| record.certificates),
        };
        self.save(&record).await?;

        let mut distrusting_pid = None;
        if let Some(certificate) = &self.certificate {
            on_step(AttachStep::GettingRoot);
            self.become_root(serial).await?;
            on_step(AttachStep::InstallingCertificate);
            // The process has to be the same before and after, or the app was restarted and
            // trusts the certificate. A failed lookup only costs the hint.
            let before = self.app_pid(serial).await.ok().flatten();
            if self.install(serial, certificate, &mut record).await? {
                let after = self.app_pid(serial).await.ok().flatten();
                distrusting_pid = before.filter(|before| after == Some(*before));
            }
        }

        on_step(AttachStep::ForwardingPort);
        self.forward(serial, port).await?;
        if let Some(url) = &self.check_url {
            on_step(AttachStep::CheckingProxy);
            self.check(serial, port, url).await?;
        }
        // This comes last, so that the device never uses a proxy that it cannot reach.
        on_step(AttachStep::SettingProxy);
        let set = format!("settings put global {HTTP_PROXY} 127.0.0.1:{port}");
        self.shell(serial, &set, SHELL_TIMEOUT)
            .await
            .describe("the proxy could not be set")?;
        let kept = self.settings(serial, &[HTTP_PROXY], SHELL_TIMEOUT);
        if !leads_to(&kept.await?, port) {
            return Err(SetupError::NotKept("the proxy setting"));
        }
        Ok(Attachment {
            port,
            boot_id: identity.boot_id,
            distrusting_pid,
        })
    }

    /// Puts back everything that the journal lists for a device. Safe to call at any time.
    ///
    /// An error means that the device may still use the proxy. The journal keeps whatever could
    /// not be undone, so a later call tries it again.
    pub(crate) async fn undo(&self, device_id: &str, serial: &str) -> Result<Undone, SetupError> {
        let Some(mut record) = self.journal.load(device_id).await else {
            return Ok(Undone::Completely);
        };
        // Another device may have taken over the serial. It must not be changed, and the notes
        // are still needed for the right one.
        let identity = self.identify(serial, UNDO_TIMEOUT).await?;
        if record.fingerprint.is_some() && identity.fingerprint() != record.fingerprint {
            return Err(SetupError::NotConnected);
        }
        if let Some(change) = &record.proxy {
            self.undo_proxy(serial, change).await?;
            record.proxy = None;
            self.save(&record).await?;
        }
        while let Some(installed) = record.certificates.last() {
            if let Err(error) = self.remove_certificate(serial, installed).await {
                return Ok(Undone::ExceptCertificate(error));
            }
            record.certificates.pop();
            self.save(&record).await?;
        }
        Ok(Undone::Completely)
    }

    /// Makes sure that an attached device still reaches the proxy.
    pub(crate) async fn keep_alive(
        &self,
        serial: &str,
        attachment: &Attachment,
    ) -> Result<Health, SetupError> {
        // The entry is lost whenever the connection is: after a restart of the device, but also
        // after a restart of the `adb` server.
        let is_forwarded = self.is_forwarded(serial, attachment.port, POLL_TIMEOUT);
        if is_forwarded.await? {
            return Ok(Health::Good);
        }
        if self.identify(serial, POLL_TIMEOUT).await?.boot_id != attachment.boot_id {
            return Ok(Health::Restarted);
        }
        self.forward(serial, attachment.port).await?;
        Ok(Health::Repaired)
    }

    /// Returns the process of the configured app, or `None` if it is not running.
    pub(crate) async fn app_pid(&self, serial: &str) -> Result<Option<u32>, SetupError> {
        let Some(app) = &self.app else {
            return Ok(None);
        };
        let output = self
            .adb
            .shell(serial, &format!("pidof {}", quote(app)), POLL_TIMEOUT)
            .await
            .describe("the running apps could not be listed")?;
        let pid = output
            .stdout
            .split_whitespace()
            .find_map(|word| word.parse().ok());
        // An app that is not running gives exit code 1 and no text. Anything else is a failure
        // of the device and says nothing about the app.
        let is_silent = output.text().trim().is_empty();
        match (pid, output.exit_code) {
            (Some(pid), _) => Ok(Some(pid)),
            (None, Some(0 | 1)) if is_silent => Ok(None),
            _ => {
                Err(output.failure(&"shell pidof")).describe("the running apps could not be listed")
            }
        }
    }

    /// Saves the record, or removes it once nothing is left to undo.
    async fn save(&self, record: &Record) -> Result<(), SetupError> {
        if record.is_empty() {
            self.journal.remove(&record.device_id).await
        } else {
            self.journal.save(record).await
        }
        .map_err(SetupError::Journal)
    }

    async fn shell(
        &self,
        serial: &str,
        script: &str,
        timeout: Duration,
    ) -> Result<AdbOutput, AdbError> {
        self.adb
            .shell(serial, script, timeout)
            .await?
            .checked(&format_args!("shell {script}"))
    }

    async fn root_shell(
        &self,
        serial: &str,
        script: &str,
        timeout: Duration,
    ) -> Result<AdbOutput, AdbError> {
        self.adb
            .root_shell(serial, script, timeout)
            .await?
            .checked(&format_args!("shell {script}"))
    }

    async fn identify(&self, serial: &str, timeout: Duration) -> Result<Identity, SetupError> {
        let answer = identify(&self.adb, serial, timeout).await;
        match answer.describe("the device does not answer")? {
            Answer::Ready(identity) => Ok(identity),
            Answer::Starting => Err(SetupError::Starting),
        }
    }

    async fn is_forwarded(
        &self,
        serial: &str,
        port: u16,
        timeout: Duration,
    ) -> Result<bool, SetupError> {
        self.adb
            .is_reversed(serial, port, timeout)
            .await
            .describe("the forwarded ports could not be listed")
    }

    async fn forward(&self, serial: &str, port: u16) -> Result<(), SetupError> {
        self.adb
            .reverse(serial, port, SHELL_TIMEOUT)
            .await
            .describe("the port could not be forwarded")?;
        if self.is_forwarded(serial, port, SHELL_TIMEOUT).await? {
            Ok(())
        } else {
            Err(SetupError::NotKept("the forwarded port"))
        }
    }

    /// Lets the device fetch `url`, which the proxy has to answer itself.
    ///
    /// `adb` can report a forwarded port that does not work. Setting it up again helps then, but
    /// only the first time.
    async fn check(&self, serial: &str, port: u16, url: &str) -> Result<(), SetupError> {
        let Err(first) = self.fetch(serial, port, url).await else {
            return Ok(());
        };
        tracing::info!(serial, reason = %first, "the device cannot reach the proxy; forwarding the port again");
        self.forward(serial, port).await?;
        self.fetch(serial, port, url).await
    }

    async fn fetch(&self, serial: &str, port: u16, url: &str) -> Result<(), SetupError> {
        let script = format!(
            "curl -sS -m {CHECK_SECONDS} -o /dev/null -w '%{{http_code}}' -x http://127.0.0.1:{port} {}",
            quote(url)
        );
        let output = self
            .adb
            .shell(serial, &script, SHELL_TIMEOUT)
            .await
            .map_err(|error| SetupError::Unreachable(error.to_string()))?;
        let code = output.stdout.trim();
        match output.exit_code {
            // Any other answer came from something that is not the proxy.
            Some(0) if code == "200" => Ok(()),
            Some(0) => Err(SetupError::Unreachable(format!("got HTTP status {code}"))),
            // The device has no working `curl`, which says nothing about the proxy. Do not use
            // `nc` instead: it reports success for connections that do not work.
            Some(126 | 127) => {
                tracing::info!(
                    serial,
                    "the device has no curl, so the proxy is not checked"
                );
                Ok(())
            }
            _ => Err(SetupError::Unreachable(
                output.failure(&"shell curl").to_string(),
            )),
        }
    }

    /// Reads the settings with these names. Those without a value are left out.
    async fn settings(
        &self,
        serial: &str,
        keys: &[&str],
        timeout: Duration,
    ) -> Result<BTreeMap<String, String>, SetupError> {
        let commands: Vec<String> = keys
            .iter()
            .map(|key| format!("settings get global {key}"))
            .collect();
        let script = joined(commands.iter().map(String::as_str));
        let output = self
            .shell(serial, &script, timeout)
            .await
            .describe("the proxy settings could not be read")?;
        Ok(keys
            .iter()
            .zip(answers(&output.stdout))
            .filter(|(_, value)| !value.is_empty() && value != "null")
            .map(|(key, value)| ((*key).to_owned(), value))
            .collect())
    }

    /// Returns true if the settings lead to a port of the device where nothing listens.
    ///
    /// Such a proxy belonged to a program like this one that is no longer running. Putting it
    /// back would leave the device without a network.
    async fn is_dead(
        &self,
        serial: &str,
        settings: &BTreeMap<String, String>,
    ) -> Result<bool, SetupError> {
        let Some(port) = proxy_address(settings).and_then(|address| local_port(&address)) else {
            return Ok(false);
        };
        let output = self
            .adb
            .shell(
                serial,
                "cat /proc/net/tcp /proc/net/tcp6 2>/dev/null",
                UNDO_TIMEOUT,
            )
            .await
            .describe("the open ports could not be listed")?;
        Ok(is_listening(&output.stdout, port) == Some(false))
    }

    async fn undo_proxy(&self, serial: &str, change: &ProxyChange) -> Result<(), SetupError> {
        const ACTION: &str = "the proxy setting could not be restored";
        let current = self.settings(serial, &PROXY_SETTINGS, UNDO_TIMEOUT).await?;
        // An earlier run can have left our own port in the settings.
        let is_dead = leads_to(&change.previous, change.port)
            || self.is_dead(serial, &change.previous).await?;
        let nothing = BTreeMap::new();
        let previous = if is_dead { &nothing } else { &change.previous };
        // Someone else may have changed the proxy since; that setting is not ours to remove. If
        // the old proxy is still there, or there again, write everything all the same: a
        // cancelled command may take effect a moment later, and an earlier attempt to undo this
        // may have stopped half-way.
        let proxy = proxy_address(&current);
        if leads_to(&current, change.port)
            || proxy == proxy_address(&change.previous)
            || proxy == proxy_address(previous)
        {
            let active = proxy_address(previous).unwrap_or_else(|| ":0".to_owned());
            let set = format!("settings put global {HTTP_PROXY} {}", quote(&active));
            self.shell(serial, &set, UNDO_TIMEOUT)
                .await
                .describe(ACTION)?;
            let used = self.wait_until_noticed(serial, &active).await?;
            self.shell(serial, &restore_script(previous), UNDO_TIMEOUT)
                .await
                .describe(ACTION)?;
            if leads_to(&used, change.port) {
                return Err(SetupError::NotKept("the restored proxy setting"));
            }
        }
        self.adb
            .unreverse(serial, change.port, UNDO_TIMEOUT)
            .await
            .describe("the forwarded port could not be removed")
    }

    /// Gives Android time to notice a new proxy, and returns the host and port it uses then.
    ///
    /// If `http_proxy` were deleted too early, Android would go on using the old proxy. It
    /// copies a value that it has noticed to the settings for host and port.
    async fn wait_until_noticed(
        &self,
        serial: &str,
        proxy: &str,
    ) -> Result<BTreeMap<String, String>, SetupError> {
        let mut checks = 0;
        loop {
            let keys = [PROXY_HOST, PROXY_PORT];
            let used = self.settings(serial, &keys, UNDO_TIMEOUT).await?;
            checks += 1;
            if keys.map(|key| used.get(key).map_or("", |value| value)) == host_and_port(proxy)
                || checks == REACTION_CHECKS
            {
                return Ok(used);
            }
            sleep(REACTION_INTERVAL).await;
        }
    }

    /// Makes sure that commands can run as root.
    async fn become_root(&self, serial: &str) -> Result<(), SetupError> {
        const ACTION: &str = "root access could not be checked";
        if self.is_shell_root(serial).await.describe(ACTION)? {
            return Ok(());
        }
        // Prefer this to `su`: a shell started through `su` may see its own set of mounts, and
        // then apps do not see what it mounts.
        let command = AdbCommand::for_device(serial, ["root"], ROOT_TIMEOUT);
        let answer = self.adb.run(&command).await.describe(ACTION)?;
        if answer.text().contains("restarting") {
            let started = Instant::now();
            while started.elapsed() < RECONNECT_TIMEOUT {
                sleep(RECONNECT_INTERVAL).await;
                if self.may_connect(serial) {
                    // Network devices do not always come back on their own.
                    let _ = self.adb.connect(serial).await;
                }
                if self.is_shell_root(serial).await.unwrap_or(false) {
                    return Ok(());
                }
            }
        }
        let with_su = self.adb.root_shell(serial, "id", SHELL_TIMEOUT).await;
        if with_su.describe(ACTION)?.stdout.contains("uid=0") {
            Ok(())
        } else {
            Err(SetupError::NoRoot)
        }
    }

    /// Returns whether to ask for a new connection to a device.
    ///
    /// In the network, another device may have the same address by now, and would be told to
    /// trust the certificate. So the user has to choose such a device.
    fn may_connect(&self, serial: &str) -> bool {
        let address = canonical_address(serial);
        let pinned = self.pinned.as_deref().map(canonical_address);
        serial.contains(':') && (address.starts_with("127.0.0.1:") || pinned == Some(address))
    }

    async fn is_shell_root(&self, serial: &str) -> Result<bool, AdbError> {
        let output = self.adb.shell(serial, "id", SHELL_TIMEOUT).await?;
        Ok(output.stdout.contains("uid=0"))
    }

    /// Adds the certificate to the system store. Returns false if it was there already.
    async fn install(
        &self,
        serial: &str,
        certificate: &CaCertificate,
        record: &mut Record,
    ) -> Result<bool, SetupError> {
        const ACTION: &str = "the certificate could not be installed";
        let Some(file) = self.free_file(serial, certificate).await? else {
            return Ok(false);
        };
        if self.is_store_locked(serial).await? {
            return Err(SetupError::StoreLocked);
        }
        let position = record.certificates.len();
        record.certificates.push(InstalledCertificate {
            file: file.clone(),
            overlay: false,
        });
        self.save(record).await?;

        self.upload(serial, certificate).await?;
        if !self.unlock_store(serial).await? {
            record.certificates[position].overlay = true;
            self.save(record).await?;
            // Without these permissions, every app could add certificates of its own.
            let mount = format!(
                "umask 022; rm -rf {STORE_COPY}; mkdir -p {STORE_COPY} && \
                 cp -a {STORE}/. {STORE_COPY}/ && \
                 mount -t tmpfs -o mode=755 tmpfs {STORE} && cp -a {STORE_COPY}/. {STORE}/"
            );
            self.root_shell(serial, &mount, CERTIFICATE_TIMEOUT)
                .await
                .describe(ACTION)?;
        }
        let copy = format!("umask 022; cp {UPLOAD} {STORE}/{file} && chmod 644 {STORE}/{file}");
        self.root_shell(serial, &copy, CERTIFICATE_TIMEOUT)
            .await
            .describe(ACTION)?;
        if record.certificates[position].overlay {
            // Apps may only read files with this label. Devices without labels report an error.
            let label = format!("chcon u:object_r:system_file:s0 {STORE} {STORE}/*");
            let _ = self.root_shell(serial, &label, CERTIFICATE_TIMEOUT).await;
        }
        let is_kept = self.read_certificate(serial, &file).await?;
        if !is_kept.is_some_and(|content| certificate.is_all_of(&content)) {
            return Err(SetupError::NotKept("the certificate"));
        }
        Ok(true)
    }

    /// Returns the name for a new certificate file, or `None` if the certificate is installed.
    ///
    /// Files are named after the subject only. An older certificate with the same subject must
    /// not be mistaken for this one, and must not be overwritten.
    async fn free_file(
        &self,
        serial: &str,
        certificate: &CaCertificate,
    ) -> Result<Option<String>, SetupError> {
        for number in 0..MAX_SAME_SUBJECT {
            let file = certificate.file_name(number);
            match self.read_certificate(serial, &file).await? {
                None => return Ok(Some(file)),
                Some(content) if certificate.is_in(&content) => return Ok(None),
                Some(_) => {}
            }
        }
        Err(SetupError::NotKept(
            "the certificate, because too many others have the same subject",
        ))
    }

    async fn read_certificate(
        &self,
        serial: &str,
        file: &str,
    ) -> Result<Option<String>, SetupError> {
        let output = self
            .adb
            .root_shell(serial, &format!("cat {STORE}/{file}"), SHELL_TIMEOUT)
            .await
            .describe("the installed certificates could not be read")?;
        Ok(output.succeeded().then_some(output.stdout))
    }

    async fn is_store_locked(&self, serial: &str) -> Result<bool, SetupError> {
        let script = format!("test -d {LOCKED_STORE} && getprop ro.build.version.sdk");
        let output = self
            .adb
            .shell(serial, &script, SHELL_TIMEOUT)
            .await
            .describe("the Android version could not be read")?;
        let sdk = output.stdout.trim().parse::<u32>();
        Ok(sdk.is_ok_and(|sdk| sdk >= FIRST_LOCKED_SDK))
    }

    async fn upload(&self, serial: &str, certificate: &CaCertificate) -> Result<(), SetupError> {
        let pem = certificate.pem().to_owned();
        let file = spawn_blocking(move || {
            let file = tempfile::NamedTempFile::new()?;
            std::fs::write(&file, pem)?;
            // Closed, so that nothing keeps `adb` from reading it, but still removed on drop.
            io::Result::Ok(file.into_temp_path())
        });
        let file = file
            .await
            .map_err(io::Error::other)
            .flatten()
            .map_err(SetupError::Upload)?;
        let path = file.to_string_lossy();
        let command = AdbCommand::for_device(serial, ["push", &path, UPLOAD], PUSH_TIMEOUT);
        self.adb
            .run(&command)
            .await
            .and_then(|output| output.checked(&command))
            .map(drop)
            .describe("the certificate could not be copied to the device")
    }

    /// Tries to make the system store writable, and returns whether that worked.
    async fn unlock_store(&self, serial: &str) -> Result<bool, SetupError> {
        let probe = format!("{STORE}/.adjkit-write-test");
        // Which of the two is mounted depends on the device, so either may fail.
        let script = format!(
            "mount -o remount,rw /system 2>/dev/null; mount -o remount,rw / 2>/dev/null; \
             touch {probe} && rm -f {probe}"
        );
        let output = self
            .adb
            .root_shell(serial, &script, CERTIFICATE_TIMEOUT)
            .await
            .describe("the certificate store could not be opened")?;
        Ok(output.succeeded())
    }

    async fn remove_certificate(
        &self,
        serial: &str,
        installed: &InstalledCertificate,
    ) -> Result<(), SetupError> {
        const ACTION: &str = "the certificate could not be removed";
        self.become_root(serial).await?;
        let file = format!("{STORE}/{}", installed.file);
        let remove = format!("rm -f {file} {UPLOAD} 2>/dev/null");
        // The mount is gone if the device restarted, and that is fine.
        let unmount = format!("umount {STORE} 2>/dev/null; rm -rf {STORE_COPY}");
        let is_there = format!("test -e {file}");

        let script = if installed.overlay {
            format!("{remove}; {unmount}; {is_there}")
        } else {
            format!("{remove}; {is_there}")
        };
        let output = self
            .adb
            .root_shell(serial, &script, UNDO_TIMEOUT)
            .await
            .describe(ACTION)?;
        if !output.succeeded() {
            return Ok(());
        }
        // After a restart the store is read-only again.
        self.unlock_store(serial).await?;
        let output = self
            .adb
            .root_shell(serial, &format!("{remove}; {is_there}"), UNDO_TIMEOUT)
            .await
            .describe(ACTION)?;
        if output.succeeded() {
            return Err(SetupError::NotKept("the removal of the certificate"));
        }
        Ok(())
    }
}

/// Returns the commands that put back the given settings and remove all others.
fn restore_script(settings: &BTreeMap<String, String>) -> String {
    let commands = PROXY_SETTINGS.map(|key| match settings.get(key) {
        Some(value) => format!("settings put global {key} {}", quote(value)),
        None => format!("settings delete global {key}"),
    });
    commands.join(" && ")
}

/// Takes the value of `http_proxy` apart like Android does.
fn host_and_port(proxy: &str) -> [&str; 2] {
    proxy.split_once(':').unwrap_or((proxy, "8080")).into()
}

/// Returns the proxy that the settings make Android use, as `host:port`.
fn proxy_address(settings: &BTreeMap<String, String>) -> Option<String> {
    let setting = |key| settings.get(key).map(String::as_str);
    let is_used = |address: &String| {
        let [host, port] = host_and_port(address);
        !host.is_empty() && port.parse::<u16>().is_ok_and(|port| port != 0)
    };
    let parts = setting(PROXY_HOST).zip(setting(PROXY_PORT));
    setting(HTTP_PROXY)
        .map(str::to_owned)
        .filter(is_used)
        .or_else(|| {
            parts
                .map(|(host, port)| format!("{host}:{port}"))
                .filter(is_used)
        })
}

/// Returns true if any of the settings still lead to this port of the device.
fn leads_to(settings: &BTreeMap<String, String>, port: u16) -> bool {
    let address = format!("127.0.0.1:{port}");
    let port = port.to_string();
    let is = |key, value: &str| settings.get(key).is_some_and(|setting| setting == value);
    is(HTTP_PROXY, &address) || (is(PROXY_HOST, "127.0.0.1") && is(PROXY_PORT, &port))
}

/// Returns the port if the address belongs to the device itself.
fn local_port(address: &str) -> Option<u16> {
    let (host, port) = address.split_once(':')?;
    matches!(host, "127.0.0.1" | "localhost")
        .then_some(port)?
        .parse()
        .ok()
}

/// Looks for a listening port in the text of `/proc/net/tcp`. Returns `None` if the text has no
/// table, because the device does not let everyone read it.
fn is_listening(table: &str, port: u16) -> Option<bool> {
    const LISTEN: &str = "0A";
    let end = format!(":{port:04X}");
    let is_match = |line: &str| {
        let words: Vec<&str> = line.split_whitespace().collect();
        matches!(words[..], [_, address, _, LISTEN, ..] if address.ends_with(&end))
    };
    table
        .contains("local_address")
        .then(|| table.lines().any(is_match))
}
