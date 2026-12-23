//! Tests with a small server on this computer and a program that only pretends to start.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};

use adjkit_sched::{JobOutcome, JobRunner, LaneConfig, TaskGroup, WhenBusy};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

use super::*;
use crate::archive::tests::raw_archive;
use crate::{PluginRelease, SigningKey};

const REGION: &str = "default";
const MANIFEST: &str = "/v1/apps/sample-app/manifest.json";
const DOES_NOT_START: &str = "a damaged program";
/// Much longer than anything here takes, even on a busy computer. The updater itself gives up on a
/// silent server after 30 seconds, which must not look like a success.
const SOON: Duration = Duration::from_secs(25);

/// What the server says when someone asks for a path.
#[derive(Debug, Clone)]
enum Reply {
    File(Vec<u8>),
    Redirect(String),
    Error,
    /// Sends the start of a file with this size and then nothing more.
    Stall(Vec<u8>, usize),
    /// Sends the same bytes over and over, without telling how many there will be.
    Endless(Vec<u8>),
}

impl Reply {
    async fn send(self, stream: &mut TcpStream) -> io::Result<()> {
        let head = match &self {
            Self::File(body) => format!("200 OK\r\ncontent-length: {}", body.len()),
            Self::Redirect(url) => format!("302 Found\r\ncontent-length: 0\r\nlocation: {url}"),
            Self::Error => "503 Service Unavailable\r\ncontent-length: 0".to_owned(),
            Self::Stall(_, size) => format!("200 OK\r\ncontent-length: {size}"),
            Self::Endless(_) => "200 OK".to_owned(),
        };
        let head = format!("HTTP/1.1 {head}\r\nconnection: close\r\n\r\n");
        stream.write_all(head.as_bytes()).await?;
        match self {
            Self::File(body) => stream.write_all(&body).await,
            Self::Redirect(_) | Self::Error => Ok(()),
            Self::Stall(start, _) => {
                stream.write_all(&start).await?;
                std::future::pending().await
            }
            Self::Endless(bytes) => loop {
                stream.write_all(&bytes).await?;
            },
        }
    }
}

/// Ends together with the runtime of the test.
#[derive(Debug, Clone, Default)]
struct Server {
    url: String,
    replies: Arc<Mutex<BTreeMap<String, Reply>>>,
    requests: Arc<Mutex<Vec<String>>>,
}

impl Server {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listen");
        let server = Self {
            url: format!("http://{}", listener.local_addr().unwrap()),
            ..Self::default()
        };
        let running = server.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let server = running.clone();
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    while !request.ends_with(b"\r\n\r\n") {
                        request.push(stream.read_u8().await?);
                    }
                    let request = String::from_utf8_lossy(&request);
                    let path = request.split(' ').nth(1).unwrap_or_default().to_owned();
                    let reply = server.replies.lock().unwrap().get(&path).cloned();
                    server.requests.lock().unwrap().push(path);
                    let reply = reply.unwrap_or(Reply::Error);
                    reply.send(&mut stream).await
                });
            }
        });
        server
    }

    fn set(&self, path: &str, reply: Reply) {
        self.replies.lock().unwrap().insert(path.to_owned(), reply);
    }

    /// Returns the requests since the last call.
    fn requests(&self) -> Vec<String> {
        std::mem::take(&mut self.requests.lock().unwrap())
    }
}

/// Remembers what was started instead of starting it.
#[derive(Debug)]
struct FakeProgram {
    path: PathBuf,
    started: Mutex<Vec<(String, Vec<OsString>)>>,
}

impl Program for FakeProgram {
    fn path(&self) -> io::Result<PathBuf> {
        Ok(self.path.clone())
    }

    fn start(&self, path: &Path, args: &[OsString]) -> io::Result<()> {
        let program = fs::read_to_string(path)?;
        if program == DOES_NOT_START {
            return Err(io::Error::other("not a program"));
        }
        self.started.lock().unwrap().push((program, args.to_vec()));
        Ok(())
    }
}

/// An installation of version 1.0.0 and the server that it asks for updates.
struct Fixture {
    dir: TempDir,
    server: Server,
    key: SigningKey,
    program: Arc<FakeProgram>,
    manifest: ReleaseManifest,
}

impl Fixture {
    async fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("sample-app.exe");
        fs::write(&path, "version 1.0.0").expect("write");
        let key = SigningKey::generate().expect("generate");
        Self {
            server: Server::start().await,
            key: SigningKey::from_base64(&key).expect("read"),
            program: Arc::new(FakeProgram {
                path,
                started: Mutex::default(),
            }),
            manifest: ReleaseManifest::new("sample-app", "1.0.0", "2026-01-31T12:00:00Z"),
            dir,
        }
    }

    fn config(&self) -> UpdaterConfig {
        UpdaterConfig {
            program: self.program.clone(),
            ..UpdaterConfig::new("sample-app", "1.0.0", self.dir.path())
                .with_server(&self.server.url, [self.key.public_key()])
        }
    }

    fn updater(&self) -> Updater {
        start(self.config(), self.packs())
    }

    fn packs(&self) -> PackStore {
        PackStore::open(self.dir.path().join("packs"))
    }

    /// Offers a new application for this platform.
    fn offer_app(&mut self, version: &str, content: &str) {
        version.clone_into(&mut self.manifest.core_version);
        let artifact = self.file(&format!("app-{version}"), content.as_bytes());
        self.manifest.downloads.insert(current_platform(), artifact);
        self.publish();
    }

    /// Offers new data for the plugin.
    fn offer_pack(&mut self, region: &str, version: &str, content: &str) {
        let archive = raw_archive(1, &[(b"data.txt", content.as_bytes())], b"");
        let pack = DataPackRelease {
            version: version.to_owned(),
            artifact: self.file(&format!("{region}-{version}"), &archive),
        };
        let release = self.manifest.plugins.entry(plugin());
        let release = release.or_insert_with(|| PluginRelease {
            version: "0.3.0".to_owned(),
            data_packs: BTreeMap::new(),
        });
        release.data_packs.insert(region.to_owned(), pack);
        self.publish();
    }

    fn file(&self, name: &str, content: &[u8]) -> Artifact {
        self.server
            .set(&path_of(name), Reply::File(content.to_vec()));
        Artifact::new(name, &Checksum::of_bytes(content))
    }

    fn publish(&self) {
        self.publish_signed_by(&self.key);
    }

    fn publish_signed_by(&self, key: &SigningKey) {
        let signed = key.sign(&self.manifest).expect("sign");
        let signed = serde_json::to_vec(&signed).expect("json");
        self.server.set(MANIFEST, Reply::File(signed));
    }

    /// Returns the name and content of all files next to the program.
    fn program_files(&self) -> Vec<(String, String)> {
        let entries = fs::read_dir(self.dir.path()).unwrap().flatten();
        let files = entries.filter(|entry| entry.path().is_file());
        let mut files: Vec<_> = files
            .map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                (name, fs::read_to_string(entry.path()).unwrap())
            })
            .collect();
        files.sort();
        files
    }

    #[track_caller]
    fn assert_untouched(&self) {
        let program = ("sample-app.exe".to_owned(), "version 1.0.0".to_owned());
        assert_eq!(self.program_files(), [program]);
        assert_eq!(*self.program.started.lock().unwrap(), []);
    }

    /// Returns how many downloads were not cleaned up.
    fn unfinished_downloads(&self) -> usize {
        let downloads = fs::read_dir(self.dir.path().join("updates/downloads"));
        downloads.map_or(0, Iterator::count)
    }
}

/// Starts the application, which has one plugin.
fn start(config: UpdaterConfig, packs: PackStore) -> Updater {
    let updater = Updater::new(config, packs).expect("valid configuration");
    updater.set_plugins([EnabledPlugin::new(plugin(), "0.3.0").with_region(REGION)]);
    updater
}

fn plugin() -> PluginId {
    "example-plugin".parse().expect("valid id")
}

fn path_of(file: &str) -> String {
    format!("/v1/apps/sample-app/packs/{file}")
}

async fn check(updater: &Updater) -> Result<(), UpdateError> {
    let stop = CancellationToken::new();
    let checking = timeout(SOON, updater.check(&stop));
    checking.await.expect("a check does not hang")
}

async fn install(updater: &Updater) -> Result<String, UpdateError> {
    let stop = CancellationToken::new();
    let installing = timeout(SOON, updater.install_update(&stop, |_| {}));
    installing.await.expect("an update does not hang")
}

/// Describes the data of the plugin: version that is installed, version that is offered, state.
fn data(updater: &Updater) -> String {
    let mut packs = updater.status().data_packs;
    assert_eq!(packs.len(), 1, "one region");
    let pack = packs.remove(0);
    let show = |version: Option<String>| version.unwrap_or_else(|| "none".to_owned());
    let (installed, offered) = (show(pack.installed), show(pack.offered));
    format!("{installed}, {offered}, {:?}", pack.state)
}

/// Returns what the plugin would read right now.
fn content(packs: &PackStore) -> String {
    let pack = packs.current(&plugin(), REGION).expect("installed");
    fs::read_to_string(pack.dir.join("data.txt")).expect("read")
}

#[tokio::test]
async fn data_is_installed_right_away_but_a_new_application_is_only_announced() {
    let mut fixture = Fixture::new().await;
    let updater = fixture.updater();
    assert_eq!(updater.status().release, None);
    assert_eq!(data(&updater), "none, none, Missing");

    fixture.offer_app("1.1.0", "version 1.1.0");
    fixture.offer_pack(REGION, "10", "ten");
    // Nobody here uses this one, so it is not downloaded.
    fixture.offer_pack("elsewhere", "10", "another ten");
    check(&updater).await.expect("check");

    let status = updater.status();
    let release = status.release.expect("known now");
    assert!(release.update_available);
    assert_eq!(release.core_version, "1.1.0");
    let page = format!(
        "{}/v1/apps/sample-app/download/{}",
        fixture.server.url,
        current_platform()
    );
    assert_eq!(status.download_url, Some(page));
    assert_eq!(status.activity, Activity::Idle);
    assert!(status.last_checked.is_some());
    assert_eq!(status.last_error, None);
    assert_eq!(data(&updater), "10, 10, Current");
    assert_eq!(content(&fixture.packs()), "ten");
    assert_eq!(
        fixture.server.requests(),
        [MANIFEST.to_owned(), path_of("default-10")]
    );
    assert_eq!(fixture.unfinished_downloads(), 0);
    fixture.assert_untouched();

    // The next check has nothing to download.
    check(&updater).await.expect("check");
    assert_eq!(fixture.server.requests(), [MANIFEST]);
}

#[tokio::test]
async fn an_update_waits_for_the_end_of_the_application() {
    let mut fixture = Fixture::new().await;
    let updater = fixture.updater();
    fixture.offer_app("1.0.0", "the same version");
    let error = install(&updater).await.unwrap_err();
    assert!(matches!(error, UpdateError::UpToDate), "{error}");
    assert_eq!(updater.status().last_error, None, "nothing is wrong");
    assert!(!updater.relaunch([]).expect("nothing to start"));

    fixture.offer_app("1.1.0", "version 1.1.0");
    let progress = Mutex::new(Vec::new());
    let version = updater
        .install_update(&CancellationToken::new(), |now| {
            progress.lock().unwrap().push(now);
        })
        .await
        .expect("install");
    assert_eq!(version, "1.1.0");
    let progress = progress.into_inner().unwrap();
    assert_eq!(progress.first().map(DownloadProgress::percent), Some(0));
    assert_eq!(progress.last().map(DownloadProgress::percent), Some(100));
    assert_eq!(updater.status().restart_needed.as_deref(), Some("1.1.0"));
    assert_eq!(*fixture.program.started.lock().unwrap(), []);

    let error = install(&updater).await.unwrap_err();
    assert!(matches!(error, UpdateError::RestartNeeded(version) if version == "1.1.0"));

    assert!(updater.relaunch(["--flag".into()]).expect("start"));
    assert!(!updater.relaunch([]).expect("only once"));
    let started = ("version 1.1.0".to_owned(), vec!["--flag".into()]);
    assert_eq!(*fixture.program.started.lock().unwrap(), [started]);

    // The old file goes away at the next start.
    assert_eq!(fixture.program_files().len(), 2);
    let _next = fixture.updater();
    let program = ("sample-app.exe".to_owned(), "version 1.1.0".to_owned());
    assert_eq!(fixture.program_files(), [program]);
}

#[tokio::test]
async fn the_previous_version_comes_back_if_the_new_one_does_not_start() {
    let mut fixture = Fixture::new().await;
    fixture.offer_app("1.1.0", DOES_NOT_START);
    let updater = fixture.updater();
    install(&updater).await.expect("install");
    let error = updater.relaunch(["--flag".into()]).unwrap_err();
    assert!(matches!(error, UpdateError::DoesNotStart(_)), "{error}");
    let started = ("version 1.0.0".to_owned(), vec!["--flag".into()]);
    assert_eq!(*fixture.program.started.lock().unwrap(), [started]);
    assert_eq!(fixture.program_files().len(), 1);
}

#[tokio::test]
async fn a_check_does_not_delete_the_way_back() {
    let mut fixture = Fixture::new().await;
    fixture.offer_app("1.1.0", DOES_NOT_START);
    let updater = fixture.updater();
    install(&updater).await.expect("install");
    // The application goes on for a while, and so do its checks.
    check(&updater).await.expect("check");
    let error = updater.relaunch([]).unwrap_err();
    assert!(matches!(error, UpdateError::DoesNotStart(_)), "{error}");
    let started = ("version 1.0.0".to_owned(), vec![]);
    assert_eq!(*fixture.program.started.lock().unwrap(), [started]);
    let program = [("sample-app.exe".to_owned(), "version 1.0.0".to_owned())];
    assert_eq!(fixture.program_files(), program);

    // Without an update that waits, a check deletes what could not be deleted at the start.
    let old = fixture.dir.path().join("sample-app.exe.old");
    fs::write(old, "version 0.9.0").expect("write");
    check(&updater).await.expect("check");
    assert_eq!(fixture.program_files(), program);
}

#[tokio::test]
async fn the_last_good_version_is_never_deleted() {
    let mut fixture = Fixture::new().await;
    fixture.offer_app("1.1.0", "version 1.1.0");
    let updater = fixture.updater();
    install(&updater).await.expect("install");
    // Something is in the way, so the new version does not start and the old one cannot go back.
    let executable = fixture.program.path.clone();
    fs::remove_file(&executable).expect("remove");
    fs::create_dir_all(executable.join("full")).expect("block");
    let error = updater.relaunch([]).unwrap_err();
    assert!(matches!(error, UpdateError::Release(_)), "{error}");
    check(&updater).await.expect("check");
    let old = ("sample-app.exe.old".to_owned(), "version 1.0.0".to_owned());
    assert_eq!(fixture.program_files(), [old]);
}

#[tokio::test]
async fn other_files_than_the_promised_one_are_never_installed() {
    let mut fixture = Fixture::new().await;
    fixture.offer_app("1.1.0", "version 1.1.0");
    fixture.offer_pack(REGION, "10", "ten");
    let updater = fixture.updater();
    let good = b"version 1.1.0";
    let bad = [
        ("same size", Reply::File(b"version 6.6.6".to_vec())),
        ("too short", Reply::File(good[..5].to_vec())),
        ("too long", Reply::File([&good[..], b"!"].concat())),
        ("endless", Reply::Endless(good.to_vec())),
        ("missing", Reply::Error),
    ];
    for (name, reply) in bad {
        fixture.server.set(&path_of("app-1.1.0"), reply.clone());
        fixture.server.set(&path_of("default-10"), reply);
        assert!(install(&updater).await.is_err(), "{name}");
        assert!(updater.status().last_error.is_some(), "{name}");
        assert!(check(&updater).await.is_err(), "{name}");
        fixture.assert_untouched();
        assert_eq!(fixture.packs().current(&plugin(), REGION), None, "{name}");
        assert_eq!(fixture.unfinished_downloads(), 0, "{name}");
        let status = updater.status();
        assert_eq!(status.activity, Activity::Idle, "{name}");
        assert_eq!(status.restart_needed, None, "{name}");
        // Another attempt may work.
        assert_eq!(data(&updater), "none, 10, UpdateAvailable", "{name}");
    }

    fixture
        .server
        .set(&path_of("app-1.1.0"), Reply::File(good.to_vec()));
    install(&updater).await.expect("install");
    assert_eq!(updater.status().last_error, None);
}

#[tokio::test]
async fn files_can_be_on_another_server() {
    let mut fixture = Fixture::new().await;
    let elsewhere = Server::start().await;
    elsewhere.set("/moved", Reply::Redirect("/file".to_owned()));
    elsewhere.set("/file", Reply::File(b"version 1.1.0".to_vec()));
    fixture.offer_app("1.1.0", "version 1.1.0");
    let url = format!("{}/moved", elsewhere.url);
    let artifact = fixture.manifest.downloads.get_mut(&current_platform());
    artifact.expect("offered").url = Some(url.clone());
    fixture.publish();

    let updater = fixture.updater();
    install(&updater).await.expect("install");
    assert_eq!(updater.status().download_url, Some(url));
    assert_eq!(fixture.server.requests(), [MANIFEST]);
    assert_eq!(elsewhere.requests(), ["/moved", "/file"]);
}

#[tokio::test]
async fn servers_cannot_send_downloads_elsewhere_without_encryption() {
    let mut fixture = Fixture::new().await;
    fixture.offer_app("1.1.0", "version 1.1.0");
    let moved = Reply::Redirect("http://downloads.example.com/app".to_owned());
    fixture.server.set(&path_of("app-1.1.0"), moved);
    let error = install(&fixture.updater()).await.unwrap_err();
    assert!(error.to_string().contains("without encryption"), "{error}");
    fixture.assert_untouched();
}

#[tokio::test]
async fn an_update_for_another_platform_does_not_help() {
    let mut fixture = Fixture::new().await;
    fixture.offer_app("1.1.0", "version 1.1.0");
    let artifact = fixture.manifest.downloads.remove(&current_platform());
    let downloads = &mut fixture.manifest.downloads;
    downloads.insert("other-platform".to_owned(), artifact.unwrap());
    fixture.publish();
    let updater = fixture.updater();
    let error = install(&updater).await.unwrap_err();
    assert!(matches!(error, UpdateError::NoDownload(_)), "{error}");
    assert!(updater.status().release.unwrap().update_available);
    assert_eq!(updater.status().download_url, None);
    fixture.assert_untouched();
}

#[tokio::test]
async fn an_old_release_cannot_come_back() {
    let mut fixture = Fixture::new().await;
    let updater = fixture.updater();
    fixture.publish();
    let old = fixture.server.replies.lock().unwrap()[MANIFEST].clone();
    "2026-02-01T12:00:00Z".clone_into(&mut fixture.manifest.generated_at);
    fixture.publish();
    check(&updater).await.expect("newer");
    check(&updater).await.expect("the same one");

    fixture.server.set(MANIFEST, old.clone());
    let went_back = |result| matches!(result, Err(UpdateError::WentBack));
    assert!(went_back(check(&updater).await));
    assert!(
        updater.status().release.is_some(),
        "still knows the newer one"
    );
    let updater = fixture.updater();
    assert!(went_back(check(&updater).await), "after a restart");
    assert_eq!(updater.status().release, None);

    // Better than no updates at all.
    fs::write(fixture.dir.path().join("updates/state.json"), "{").expect("write");
    check(&fixture.updater())
        .await
        .expect("nothing to compare with");
}

#[tokio::test]
async fn releases_of_strangers_are_ignored() {
    let mut fixture = Fixture::new().await;
    let updater = fixture.updater();
    let stranger = SigningKey::from_base64(&SigningKey::generate().unwrap()).unwrap();
    fixture.publish_signed_by(&stranger);
    let error = check(&updater).await.unwrap_err();
    let is_signature =
        |error| matches!(error, UpdateError::Release(ReleaseError::InvalidSignature));
    assert!(is_signature(error));

    // The same server signs the releases of another application with the same key.
    "other-app".clone_into(&mut fixture.manifest.app_id);
    fixture.publish();
    let error = check(&updater).await.unwrap_err();
    assert!(
        matches!(&error, UpdateError::Release(ReleaseError::WrongApp(app)) if app == "other-app"),
        "{error}"
    );
    assert_eq!(updater.status().release, None);

    let too_large = Reply::Endless(vec![b' '; 64 * 1024]);
    fixture.server.set(MANIFEST, too_large);
    let error = check(&updater).await.unwrap_err();
    assert!(matches!(error, UpdateError::AnswerTooLarge), "{error}");
}

#[tokio::test]
async fn a_disabled_updater_never_uses_the_network() {
    let mut fixture = Fixture::new().await;
    fixture.offer_app("1.1.0", "version 1.1.0");
    fixture.offer_pack(REGION, "10", "ten");
    let group = TaskGroup::new();
    let scheduler = Scheduler::new(&group);
    let turned_off = UpdaterConfig {
        enabled: false,
        ..fixture.config()
    };
    let without_server = UpdaterConfig {
        server: None,
        ..fixture.config()
    };
    for config in [turned_off, without_server] {
        let has_server = config.server.is_some();
        let updater = start(config, fixture.packs());
        updater.start(&scheduler).expect("nothing to add");
        updater.set_wanted_version(&plugin(), REGION, "10");
        for result in [check(&updater).await, install(&updater).await.map(drop)] {
            assert!(matches!(result, Err(UpdateError::Disabled)));
        }
        let status = updater.status();
        assert_eq!((status.enabled, status.has_server), (false, has_server));
        assert_eq!(status.last_error, None);
    }
    assert_eq!(scheduler.status().len(), 0);
    assert_eq!(group.shutdown(SOON).await.len(), 0);
    assert_eq!(fixture.server.requests().len(), 0);
}

#[tokio::test]
async fn a_download_stops_when_asked() {
    let mut fixture = Fixture::new().await;
    fixture.offer_app("1.1.0", "version 1.1.0");
    let stalled = Reply::Stall(b"version".to_vec(), 13);
    fixture.server.set(&path_of("app-1.1.0"), stalled);
    let updater = fixture.updater();
    let mut status = updater.subscribe();
    let stop = CancellationToken::new();
    let installing = updater.install_update(&stop, |_| {});
    let watching = async {
        let has_started = |status: &UpdateStatus| {
            matches!(&status.activity, Activity::Downloading { progress, .. }
                if progress.done_bytes == 7 && progress.total_bytes == 13)
        };
        status.wait_for(has_started).await.expect("still there");
        // Meanwhile nothing else can start, but waiting for that can be cancelled as well.
        let second = CancellationToken::new();
        second.cancel();
        let result = updater.check(&second).await;
        assert!(matches!(result, Err(UpdateError::Cancelled)));
        stop.cancel();
    };
    let both = async { tokio::join!(installing, watching).0 };
    let result = timeout(SOON, both).await.expect("stops soon");
    assert!(matches!(result, Err(UpdateError::Cancelled)));
    assert_eq!(updater.status().activity, Activity::Idle);
    assert_eq!(updater.status().last_error, None);
    fixture.assert_untouched();
}

#[tokio::test]
async fn an_update_can_run_as_a_job() {
    let mut fixture = Fixture::new().await;
    fixture.offer_app("1.1.0", "version 1.1.0");
    let stalled = Reply::Stall(b"version".to_vec(), 13);
    fixture.server.set(&path_of("app-1.1.0"), stalled);
    let group = TaskGroup::new();
    let runner = JobRunner::new(&group);
    let lane = runner.lane("updates", LaneConfig::single(WhenBusy::Reject));
    let mut events = runner.subscribe();
    let updater = fixture.updater();
    let job = updater.submit_update(&lane).expect("accepted");
    updater.submit_update(&lane).expect_err("one at a time");
    let progress = async {
        loop {
            if let Some(progress) = events.recv().await.expect("events").progress {
                return progress;
            }
        }
    };
    let progress = timeout(SOON, progress).await.expect("reported");
    assert_eq!(
        (progress.stage.as_str(), progress.fraction),
        ("download", Some(0.0))
    );
    runner.cancel(job.id());
    let outcome = timeout(SOON, job.outcome()).await.expect("stops soon");
    assert!(matches!(outcome, JobOutcome::Cancelled), "{outcome:?}");

    let good = Reply::File(b"version 1.1.0".to_vec());
    fixture.server.set(&path_of("app-1.1.0"), good);
    let job = updater.submit_update(&lane).expect("accepted");
    let outcome = timeout(SOON, job.outcome()).await.expect("ends");
    assert_eq!(outcome.into_result().as_deref(), Some("1.1.0"));
    assert_eq!(group.shutdown(SOON).await.len(), 0);
}

#[tokio::test]
async fn data_that_does_not_fit_is_downloaded_only_once() {
    let mut fixture = Fixture::new().await;
    let packs = fixture.packs().with_check(|pack| {
        let content = fs::read_to_string(pack.dir.join("data.txt"))?;
        let fits = content != "for a newer application";
        fits.then_some(()).ok_or_else(|| "too new".into())
    });
    let updater = start(fixture.config(), packs.clone());
    fixture.offer_pack(REGION, "10", "ten");
    check(&updater).await.expect("fits");
    fixture.offer_pack(REGION, "11", "for a newer application");
    fixture.server.requests();
    let error = check(&updater).await.unwrap_err();
    assert!(error.to_string().contains("too new"), "{error}");
    assert_eq!(fixture.server.requests().len(), 2);

    check(&updater).await.expect("nothing else to do");
    assert_eq!(fixture.server.requests(), [MANIFEST]);
    assert_eq!(data(&updater), "10, 11, Refused");
    let problem = updater.status().data_packs.remove(0).problem;
    assert!(problem.expect("shown").contains("too new"));
    assert_eq!(content(&packs), "ten");

    // The same version was published again without the mistake.
    fixture.offer_pack(REGION, "11", "eleven");
    check(&updater).await.expect("fits");
    assert_eq!(content(&packs), "eleven");
}

#[tokio::test]
async fn one_bad_pack_does_not_stop_the_others() {
    let mut fixture = Fixture::new().await;
    fixture.offer_pack("a-region", "10", "a");
    fixture.offer_pack("b-region", "10", "b");
    fixture.offer_pack("c-region", "10", "c");
    fixture.server.set(&path_of("b-region-10"), Reply::Error);
    let updater = fixture.updater();
    let regions = ["a-region", "b-region", "c-region"];
    let enabled = EnabledPlugin::new(plugin(), "0.3.0");
    updater.set_plugins([regions
        .into_iter()
        .fold(enabled, EnabledPlugin::with_region)]);
    let error = check(&updater).await.unwrap_err();
    assert!(matches!(error, UpdateError::Server(_)), "{error}");
    let installed = updater.status().data_packs.into_iter();
    let installed: Vec<_> = installed.map(|pack| pack.installed.is_some()).collect();
    assert_eq!(installed, [true, false, true]);
}

#[tokio::test]
async fn only_the_wanted_version_is_installed() {
    let mut fixture = Fixture::new().await;
    let updater = fixture.updater();
    fixture.offer_pack(REGION, "11", "eleven");
    updater.set_wanted_version(&plugin(), REGION, " 10 ");
    check(&updater).await.expect("check");
    assert_eq!(data(&updater), "none, 11, Missing");
    fixture.offer_pack(REGION, "10", "ten");
    check(&updater).await.expect("check");
    assert_eq!(content(&fixture.packs()), "ten");

    updater.set_wanted_version(&plugin(), REGION, "11");
    fixture.offer_pack(REGION, "11", "eleven");
    check(&updater).await.expect("check");
    assert_eq!(content(&fixture.packs()), "eleven");

    // Back to the version from before, although the server cannot be reached.
    updater.set_wanted_version(&plugin(), REGION, "10");
    fixture.server.set(MANIFEST, Reply::Error);
    check(&updater).await.expect_err("no server");
    assert_eq!(content(&fixture.packs()), "ten");
    assert_eq!(data(&updater), "10, 11, Current");

    // These are not versions, or not for a plugin that is enabled here.
    for version in ["", "../11", "1 1"] {
        updater.set_wanted_version(&plugin(), REGION, version);
    }
    updater.set_wanted_version(&"other-plugin".parse().unwrap(), REGION, "11");
    updater.set_wanted_version(&plugin(), "../elsewhere", "11");
    check(&updater).await.expect_err("no server");
    assert_eq!(data(&updater), "10, 11, Current");
}

#[tokio::test]
async fn the_background_check_repeats_and_can_be_woken() {
    let mut fixture = Fixture::new().await;
    fixture.offer_pack(REGION, "10", "ten");
    fixture.server.set(MANIFEST, Reply::Error);
    let group = TaskGroup::new();
    let scheduler = Scheduler::new(&group);
    let updater = fixture.updater();
    let retry = BackoffPolicy::fixed(Duration::from_millis(1));
    let schedule = Schedule::every(CHECK_INTERVAL)
        .first_after(Duration::ZERO)
        .retry(retry);
    updater.start_with(&scheduler, schedule).expect("start");
    updater.start(&scheduler).expect_err("already started");

    let mut status = updater.subscribe();
    let failed = |status: &UpdateStatus| status.last_error.is_some();
    timeout(SOON, status.wait_for(failed))
        .await
        .unwrap()
        .unwrap();
    fixture.publish();
    let mut wait_for = async |version| {
        let is_installed = |status: &UpdateStatus| {
            let installed = &status.data_packs[0].installed;
            installed.as_deref() == Some(version)
        };
        let waiting = timeout(SOON, status.wait_for(is_installed));
        waiting.await.expect("soon").expect("still there");
    };
    wait_for("10").await;

    // The next regular check is an hour away.
    fixture.offer_pack(REGION, "11", "eleven");
    updater.set_wanted_version(&plugin(), REGION, "11");
    wait_for("11").await;
    assert_eq!(group.shutdown(SOON).await.len(), 0);
}

#[tokio::test]
async fn settings_that_cannot_work_are_refused() {
    let fixture = Fixture::new().await;
    let refused = |change: fn(&mut UpdaterConfig)| {
        let mut config = fixture.config();
        change(&mut config);
        match Updater::new(config, fixture.packs()) {
            Err(UpdateError::InvalidConfig(name)) => name,
            other => panic!("{other:?}"),
        }
    };
    let server = |config: &mut UpdaterConfig, url: &str| config.server = Some(url.to_owned());
    assert_eq!(refused(|config| config.app_id.clear()), "app_id");
    assert_eq!(
        refused(|config| config.core_version.clear()),
        "core_version"
    );
    assert_eq!(
        refused(|config| config.trusted_keys.clear()),
        "trusted_keys"
    );
    for url in [
        "",
        "releases.example.com",
        "file:///releases",
        "http://releases.example.com",
        "https://releases.example.com:port",
    ] {
        let mut config = fixture.config();
        server(&mut config, url);
        let result = Updater::new(config, fixture.packs());
        assert!(
            matches!(result, Err(UpdateError::InvalidConfig("server"))),
            "{url}"
        );
    }
}

/// The counter is shared, so it shows whether anything runs twice at a time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn checks_do_not_get_mixed_up() {
    let mut fixture = Fixture::new().await;
    fixture.offer_pack(REGION, "10", "ten");
    let running = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&running);
    let packs = fixture.packs().with_check(move |_| {
        assert_eq!(counter.fetch_add(1, Ordering::SeqCst), 0, "one at a time");
        std::thread::sleep(Duration::from_millis(20));
        Ok(())
    });
    let updater = start(fixture.config(), packs);
    let checks: Vec<_> = (0..4)
        .map(|_| {
            let updater = updater.clone();
            tokio::spawn(async move { check(&updater).await })
        })
        .collect();
    for check in checks {
        check.await.expect("no panic").expect("check");
    }
    assert_eq!(running.load(Ordering::SeqCst), 1, "installed once");
}
