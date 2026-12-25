//! Uses the client for pages in a real browser: many tabs, the way back, and an application that
//! does not answer.
//!
//! The pages tell the test what they see, and then do what the test answers.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use adjkit_server::{CLIENT_JS, LiveState};
use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{Html, IntoResponse as _, Response};
use axum::routing::{get, post};
use futures_util::StreamExt as _;
use serde_json::json;
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, sleep, timeout_at};
use tokio_util::sync::CancellationToken;

/// For every step, and enough for a busy computer.
const PATIENCE: Duration = Duration::from_secs(120);

const PAGE: &str = r#"<!doctype html>
<title>Page</title>
<script type="module">
  import { connect, request, whileVisible } from "/api/system/client.js";

  const tab = Number(new URLSearchParams(location.search).get("tab"));
  const states = [];
  const newStates = () => states.splice(0).join(" ");

  const actions = {
    wait: () => {},
    open: () => window.open(`/page?tab=${tab + 1}`, "_blank", "noopener"),
    close: () => {
      stop();
      window.close();
    },
    leave: () => (location.href = "/elsewhere"),
    ask: async () => {
      tell("asks");
      const slow = (signal) => request("GET", "/slow", undefined, signal);
      tell(`gets ${await whileVisible(slow)}`);
    },
    stop: () => {
      stop();
      tell(`stops, ${newStates()}`);
    },
  };
  async function tell(text) {
    const answer = await fetch("/tell", { method: "POST", body: `${tab} ${text}` });
    actions[await answer.text()]();
  }

  const stop = connect(
    { value: (value) => tell(`shows ${value}, ${newStates()}`) },
    (state) => {
      states.push(state);
      if (state === "lost") tell("waits");
    },
  );
</script>"#;

const ELSEWHERE: &str = r#"<!doctype html>
<title>Elsewhere</title>
<script type="module">
  await fetch("/tell", { method: "POST", body: "elsewhere" });
  history.back();
</script>"#;

/// An application whose pages talk to the test.
struct App {
    server: Arc<Server>,
    messages: mpsc::UnboundedReceiver<Message>,
    /// What nobody has asked for yet.
    unheard: Vec<Message>,
    url: String,
}

struct Server {
    live: LiveState,
    messages: mpsc::UnboundedSender<Message>,
    open_streams: Arc<AtomicUsize>,
    /// Ends the streams that are open now.
    end: Mutex<CancellationToken>,
    is_down: AtomicBool,
    refused: AtomicUsize,
}

/// The page waits for the answer. If it gives up, the answer is closed.
struct Message {
    text: String,
    answer: Answer,
}

type Answer = oneshot::Sender<&'static str>;

impl App {
    async fn start() -> Self {
        let (sender, messages) = mpsc::unbounded_channel();
        let server = Arc::new(Server {
            live: LiveState::new(),
            messages: sender,
            open_streams: Arc::default(),
            end: Mutex::default(),
            is_down: AtomicBool::new(false),
            refused: AtomicUsize::new(0),
        });
        let script = [(header::CONTENT_TYPE, "text/javascript")];
        let routes = Router::new()
            .route("/page", get(Html(PAGE)))
            .route("/elsewhere", get(Html(ELSEWHERE)))
            .route("/tell", post(tell))
            .route("/slow", get(slow))
            .route("/api/system/client.js", get((script, CLIENT_JS)))
            .route("/api/system/events", get(events))
            .with_state(Arc::clone(&server));
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("free port");
        let url = format!("http://{}", listener.local_addr().expect("address"));
        tokio::spawn(axum::serve(listener, routes).into_future());
        Self {
            server,
            messages,
            unheard: Vec::new(),
            url,
        }
    }

    /// Waits until a page says this.
    async fn hear(&mut self, text: &str) -> Answer {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let found = self.unheard.iter().position(|one| one.text == text);
            if let Some(index) = found {
                return self.unheard.remove(index).answer;
            }
            let Ok(message) = timeout_at(deadline, self.messages.recv()).await else {
                let others: Vec<_> = self.unheard.iter().map(|one| &one.text).collect();
                panic!("no page said {text:?}, but {others:?}");
            };
            self.unheard.push(message.expect("the server runs"));
        }
    }

    /// Waits until a page says this, and answers.
    async fn when(&mut self, text: &str, action: &'static str) {
        let answer = self.hear(text).await;
        answer.send(action).expect("the page waits");
    }

    async fn wait_for_streams(&self, expected: usize) {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let open = self.server.open_streams.load(Ordering::SeqCst);
            if open == expected {
                return;
            }
            assert!(Instant::now() < deadline, "{open} streams are open");
            sleep(Duration::from_millis(20)).await;
        }
    }

    /// Ends all streams, and refuses new ones until this has happened at least once.
    async fn go_down(&mut self, waiting_page: &str) {
        self.server.is_down.store(true, Ordering::SeqCst);
        self.server.end.lock().expect("lock").cancel();
        self.when(waiting_page, "wait").await;
        let deadline = Instant::now() + PATIENCE;
        while self.server.refused.load(Ordering::SeqCst) == 0 {
            assert!(Instant::now() < deadline, "the page does not try again");
            sleep(Duration::from_millis(20)).await;
        }
        *self.server.end.lock().expect("lock") = CancellationToken::new();
        self.server.is_down.store(false, Ordering::SeqCst);
    }
}

async fn ask_test(server: &Server, text: String) -> &'static str {
    let (answer, answered) = oneshot::channel();
    // Without a test there is nobody to answer.
    let _ = server.messages.send(Message { text, answer });
    answered.await.unwrap_or_default()
}

async fn tell(State(server): State<Arc<Server>>, text: String) -> &'static str {
    ask_test(&server, text).await
}

async fn slow(State(server): State<Arc<Server>>) -> &'static str {
    ask_test(&server, "slow request".to_owned()).await
}

async fn events(State(server): State<Arc<Server>>) -> Response {
    if server.is_down.load(Ordering::SeqCst) {
        server.refused.fetch_add(1, Ordering::SeqCst);
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let end = server.end.lock().expect("lock").clone();
    let open = OpenStream::new(&server.open_streams);
    server.live.events(None, end).map(|body| {
        let content = body.into_data_stream();
        Body::from_stream(content.inspect(move |_| {
            let _is_open = &open;
        }))
    })
}

/// Counts until it is dropped, which is when the page is gone.
struct OpenStream(Arc<AtomicUsize>);

impl OpenStream {
    fn new(count: &Arc<AtomicUsize>) -> Self {
        count.fetch_add(1, Ordering::SeqCst);
        Self(Arc::clone(count))
    }
}

impl Drop for OpenStream {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A browser without a window, and with a profile of its own.
struct Browser {
    process: Child,
    profile: TempDir,
}

impl Browser {
    fn open(program: &Path, url: &str) -> Self {
        let profile = tempfile::tempdir().expect("tempdir");
        let process = Command::new(program)
            .arg(format!("--user-data-dir={}", profile.path().display()))
            .args([
                "--headless=new",
                // Pages may open tabs although nobody clicks.
                "--disable-popup-blocking",
                "--no-first-run",
                "--no-default-browser-check",
                "--disable-background-networking",
                "--disable-component-update",
                "--disable-extensions",
                "--disable-sync",
                // Some systems would ask for a password.
                "--password-store=basic",
                "--use-mock-keychain",
                url,
            ])
            // Containers and some distributions refuse what the sandbox needs. The browser only
            // loads the pages of this test.
            .args(cfg!(target_os = "linux").then_some("--no-sandbox"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("the browser starts");
        Self { process, profile }
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
        // Its other processes notice that a moment later. Until then, they use the profile.
        for _ in 0..100 {
            if fs::remove_dir_all(self.profile.path()).is_ok() {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

fn find_browser() -> Option<PathBuf> {
    let programs: &[&str] = if cfg!(windows) {
        &[
            r"C:\Program Files\Google\Chrome\Application\chrome.exe",
            r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
        ]
    } else if cfg!(target_os = "macos") {
        &[
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/Applications/Chromium.app/Contents/MacOS/Chromium",
            "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
        ]
    } else {
        &[
            "/usr/bin/google-chrome",
            "/usr/bin/chromium",
            "/usr/bin/chromium-browser",
            "/usr/bin/microsoft-edge",
        ]
    };
    let mut programs = programs.iter().map(PathBuf::from);
    programs.find(|program| program.exists())
}

#[tokio::test]
async fn pages_are_only_connected_while_somebody_looks() {
    let Some(browser) = find_browser() else {
        let is_ci = std::env::var_os("CI").is_some();
        assert!(!is_ci, "this test needs Chrome, Chromium, or Edge");
        return;
    };
    let mut app = App::start().await;
    app.server
        .live
        .publish("host", &json!({ "run_id": "first" }));
    app.server.live.publish("value", "one");
    let _browser = Browser::open(&browser, &format!("{}/page?tab=1", app.url));

    // Every tab hides the one before. With a stream each, the seventh would not even load.
    for tab in 1..10 {
        app.when(&format!("{tab} shows one, connecting live"), "open")
            .await;
    }
    app.when("10 shows one, connecting live", "wait").await;
    app.wait_for_streams(1).await;

    // A page that comes back shows what has changed, and never that something is wrong.
    app.server.live.publish("value", "two");
    app.when("10 shows two, ", "close").await;
    app.when("9 shows two, paused connecting live", "leave")
        .await;
    let answer = app.hear("elsewhere").await;
    app.wait_for_streams(0).await;
    answer.send("").expect("the page waits");
    app.when("9 shows two, paused connecting live", "wait")
        .await;

    app.go_down("9 waits").await;
    app.when("9 shows two, lost live", "ask").await;

    // A request that takes long ends when the page disappears, and starts again later.
    let mut slow = app.hear("slow request").await;
    app.when("9 asks", "open").await;
    app.when("10 shows two, connecting live", "wait").await;
    slow.closed().await;
    app.server.live.publish("value", "three");
    app.when("10 shows three, ", "close").await;
    app.when("9 shows three, paused connecting live", "wait")
        .await;
    app.when("slow request", r#""an answer""#).await;
    app.when("9 gets an answer", "wait").await;

    // After a restart, there may be a new version of the page.
    app.server
        .live
        .publish("host", &json!({ "run_id": "second" }));
    app.when("9 shows three, connecting live", "stop").await;
    app.when("9 stops, ", "wait").await;
    app.wait_for_streams(0).await;
    let unheard: Vec<_> = app.unheard.iter().map(|one| &one.text).collect();
    assert_eq!(unheard, Vec::<&String>::new());
}
