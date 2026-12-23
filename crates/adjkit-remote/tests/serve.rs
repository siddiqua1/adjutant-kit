//! Tests how the server ends.

use std::sync::Arc;
use std::time::Duration;

use adjkit_remote::serve;
use axum::Router;
use axum::routing::get;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio::time::{Instant, timeout};
use tokio_util::sync::CancellationToken;

/// Asks for `path` and returns the connection once the server works on the answer.
async fn ask(address: std::net::SocketAddr, path: &str, has_started: &Notify) -> TcpStream {
    let mut stream = TcpStream::connect(address).await.expect("connect");
    let request = format!("GET {path} HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await.expect("send");
    has_started.notified().await;
    stream
}

#[tokio::test]
async fn requests_end_before_the_server_does() {
    let (has_started, may_end) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let (started, end) = (Arc::clone(&has_started), Arc::clone(&may_end));
    let slow = async move || {
        started.notify_one();
        end.notified().await;
        "done"
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listen");
    let address = listener.local_addr().expect("address");
    let stop = CancellationToken::new();
    let router = Router::new().route("/slow", get(slow));
    let mut server = tokio::spawn(serve(listener, router, stop.clone()));
    let mut stream = ask(address, "/slow", &has_started).await;

    stop.cancel();
    let early = timeout(Duration::from_millis(50), &mut server).await;
    assert!(early.is_err(), "the request is not done yet");
    TcpListener::bind(address)
        .await
        .expect("new requests may go elsewhere");
    may_end.notify_one();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).await.expect("read");
    assert!(answer.ends_with("done"), "{answer}");
    let result = timeout(Duration::from_secs(5), server).await;
    result.expect("ends").expect("no panic").expect("no error");
}

#[tokio::test(start_paused = true)]
async fn a_stuck_request_does_not_hold_up_the_end() {
    let has_started = Arc::new(Notify::new());
    let started = Arc::clone(&has_started);
    let stuck = async move || {
        started.notify_one();
        std::future::pending::<()>().await;
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listen");
    let address = listener.local_addr().expect("address");
    let stop = CancellationToken::new();
    let router = Router::new().route("/stuck", get(stuck));
    let server = tokio::spawn(serve(listener, router, stop.clone()));
    let _stream = ask(address, "/stuck", &has_started).await;

    let start = Instant::now();
    stop.cancel();
    server.await.expect("no panic").expect("no error");
    assert_eq!(start.elapsed().as_secs(), 10);
}
