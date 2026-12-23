//! Runs the proxy between real clients and servers on this computer.

mod support;

use std::io::Write as _;
use std::time::Duration;

use adjkit_net::capture::{CapturedBody, ExchangeFailure, ObservedExchange};
use adjkit_net::pac::{HostRule, PAC_CONTENT_TYPE};
use adjkit_net::proxy::{ProxyError, ProxyOptions};
use flate2::Compression;
use flate2::write::GzEncoder;
use reqwest::{StatusCode, Version};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{sleep, timeout};

use support::{
    ANY_PORT, Lab, PATIENCE, Server, client, desktop, device, next_exchange, plugin, read_head,
    rude_server, soon,
};

fn gzip(data: &[u8]) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

fn path(exchange: &ObservedExchange) -> &str {
    &exchange.request.path
}

#[tokio::test]
async fn a_registered_host_is_captured_exactly_as_it_was_sent() {
    let server = Server::start().await;
    let mut lab = Lab::start(&server).await;
    let packed = gzip(b"{\"kind\":\"sample\"}");

    for (client, version) in [
        (lab.client(), Version::HTTP_2),
        (lab.client().http1_only(), Version::HTTP_11),
    ] {
        let response = client
            .build()
            .unwrap()
            .post(server.url("/echo?page=2"))
            .header("Content-Encoding", "gzip")
            .header("X-Sample", "1")
            .body(packed.clone())
            .send()
            .await
            .unwrap();

        assert_eq!(response.version(), version);
        assert_eq!(response.headers()["x-sample"], "1");
        assert_eq!(response.headers()["x-version"], "HTTP/2.0");
        assert_eq!(response.headers()["x-host"], server.address.to_string());
        assert_eq!(response.bytes().await.unwrap(), packed);

        let envelope = next_exchange(&mut lab.events).await;
        assert_eq!(envelope.source.listener_id, "desktop");
        let exchange = envelope.exchange;
        assert!(exchange.client.unwrap().ip().is_loopback());
        assert_eq!(exchange.request.method, "POST");
        assert_eq!(exchange.request.host, "127.0.0.1");
        assert_eq!(exchange.request.path, "/echo");
        assert_eq!(exchange.request.query.as_deref(), Some("page=2"));
        assert_eq!(exchange.request.version, format!("{version:?}"));
        assert_eq!(exchange.request.headers.get("X-Sample"), Some("1"));
        assert_eq!(exchange.request.body.bytes(), packed);
        let response = exchange.response.unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(response.body, CapturedBody::complete(packed.clone()));
        assert_eq!(
            response.decoded_body().unwrap().as_ref(),
            b"{\"kind\":\"sample\"}"
        );
    }
}

#[tokio::test]
async fn only_registered_hosts_are_decrypted() {
    let server = Server::start().await;
    let mut lab = Lab::start(&server).await;
    let localhost = format!("https://localhost:{}/", server.address.port());
    let get = async |trusted: &[u8]| {
        // A new client each time, because open connections keep their mode.
        client(lab.listener.local_addr(), trusted)
            .build()
            .unwrap()
            .get(&localhost)
            .send()
            .await
    };

    // The client sees the real certificate, so nobody read the traffic.
    get(&server.certificate).await.unwrap();
    get(lab.ca.certificate_der()).await.unwrap_err();

    // From the next connection on, the proxy answers in the name of the server.
    let rule = HostRule::exact("localhost").unwrap();
    lab.hosts.add(&plugin(), rule.clone());
    get(lab.ca.certificate_der()).await.unwrap();
    get(&server.certificate).await.unwrap_err();

    lab.hosts.remove(&plugin(), &rule);
    get(&server.certificate).await.unwrap();

    assert_eq!(
        next_exchange(&mut lab.events).await.exchange.request.host,
        "localhost"
    );
    assert_eq!(lab.bus.health().total.received, 1);
}

#[tokio::test]
async fn an_open_connection_is_no_longer_captured_when_its_rule_is_gone() {
    let server = Server::start().await;
    let mut lab = Lab::start(&server).await;
    let client = lab.client().build().unwrap();
    client.get(server.url("/first")).send().await.unwrap();
    lab.hosts.withdraw(&plugin());
    client.get(server.url("/second")).send().await.unwrap();
    lab.hosts
        .add(&plugin(), HostRule::exact("127.0.0.1").unwrap());
    client.get(server.url("/third")).send().await.unwrap();

    for expected in ["/first", "/third"] {
        assert_eq!(
            path(&next_exchange(&mut lab.events).await.exchange),
            expected
        );
    }
}

#[tokio::test]
async fn requests_without_encryption_follow_the_same_rules() {
    let server = Server::start().await;
    let mut lab = Lab::start(&server).await;
    let client = lab.client().build().unwrap();

    let unregistered = format!("http://localhost:{}/other", server.plain_address.port());
    let response = client.get(unregistered).send().await.unwrap();
    assert_eq!(response.text().await.unwrap(), "hello");
    let response = client
        .post(server.plain_url("/echo"))
        .body("text")
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.headers()["x-host"],
        server.plain_address.to_string()
    );
    assert_eq!(response.text().await.unwrap(), "text");

    // Some clients ask for a tunnel even then. And some GET requests have a body, which is easily
    // lost, because its length is not known in advance.
    let (mut stream, head) = lab.tunnel(server.plain_address).await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    let request = format!(
        "GET /echo HTTP/1.1\r\nHost: {}\r\nConnection: Transfer-Encoding\r\n\
         Transfer-Encoding: chunked\r\n\r\n4\r\ntext\r\n0\r\n\r\n",
        server.plain_address
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let head = read_head(&mut stream).await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    let mut body = [0; 4];
    soon(stream.read_exact(&mut body)).await.unwrap();
    assert_eq!(&body, b"text");

    for method in ["POST", "GET"] {
        let exchange = next_exchange(&mut lab.events).await.exchange;
        assert_eq!(exchange.request.method, method);
        assert_eq!(exchange.request.host, "127.0.0.1");
        assert_eq!(exchange.request.body, CapturedBody::complete("text"));
    }
}

#[tokio::test]
async fn unknown_protocols_reach_a_registered_host_unchanged() {
    let server = Server::start().await;
    let lab = Lab::start(&server).await;
    let echo = TcpListener::bind(ANY_PORT).await.unwrap();
    let (mut client, _) = lab.tunnel(echo.local_addr().unwrap()).await;

    client.write_all(b"\x00\x01binary").await.unwrap();
    let (mut stream, _) = soon(echo.accept()).await.unwrap();
    let mut received = [0; 8];
    soon(stream.read_exact(&mut received)).await.unwrap();
    assert_eq!(&received, b"\x00\x01binary");
    stream.write_all(b"\xff").await.unwrap();
    assert_eq!(soon(client.read_u8()).await.unwrap(), 0xff);
}

#[tokio::test]
async fn the_proxy_has_its_own_pages() {
    let server = Server::start().await;
    let lab = Lab::start(&server).await;
    let proxy = lab.listener.local_addr();
    let through_proxy = lab.client().build().unwrap();
    let direct = reqwest::Client::builder().no_proxy().build().unwrap();

    // Over HTTPS, the health check also shows that the client trusts the CA.
    let http1 = lab.client().http1_only().build().unwrap();
    for (client, base) in [
        (&through_proxy, "http://adjutant-kit.invalid".to_owned()),
        (&through_proxy, "https://adjutant-kit.invalid".to_owned()),
        (&http1, "https://adjutant-kit.invalid".to_owned()),
        (&direct, format!("http://{proxy}")),
    ] {
        let get = async |path: &str| client.get(format!("{base}{path}")).send().await.unwrap();

        let health = get("/health").await;
        assert_eq!(health.status(), StatusCode::OK);
        for (header, value) in [
            ("cache-control", "no-store"),
            ("x-content-type-options", "nosniff"),
            ("cross-origin-resource-policy", "same-origin"),
        ] {
            assert_eq!(health.headers()[header], value);
        }
        if health.version() == Version::HTTP_11 {
            assert_eq!(health.headers()["connection"], "close");
        }
        assert_eq!(health.text().await.unwrap(), "{\"ok\":true}");
        let unknown = get("/health/more").await;
        assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
        assert_eq!(unknown.text().await.unwrap(), "{\"ok\":false}");

        let certificate = get("/ca.crt").await;
        assert_eq!(
            certificate.headers()["content-type"],
            "application/x-x509-ca-cert"
        );
        assert_eq!(certificate.bytes().await.unwrap(), lab.ca.certificate_der());

        let script = get("/proxy.pac").await;
        assert_eq!(script.headers()["content-type"], PAC_CONTENT_TYPE);
        assert_eq!(script.text().await.unwrap(), lab.hosts.pac_script(proxy));
    }
    // A website whose name leads to this computer does not get them.
    let request = direct.get(format!("http://{proxy}/proxy.pac"));
    let request = request.header("Host", "website.example.com");
    let response = request.send().await.unwrap();
    assert_eq!(response.status(), StatusCode::MISDIRECTED_REQUEST);
    assert_eq!(lab.bus.health().total.received, 0);
}

#[tokio::test]
async fn filtered_requests_are_forwarded_but_not_captured() {
    let server = Server::start().await;
    let options = ProxyOptions::default().with_capture_filter(|request| {
        assert_eq!((request.method, request.host), ("GET", "127.0.0.1"));
        !request.path.starts_with("/static/")
    });
    let mut lab = Lab::with_options(&server, options).await;
    let client = lab.client().build().unwrap();
    for name in ["/static/image?size=2", "/items"] {
        let response = client.get(server.url(name)).send().await.unwrap();
        assert_eq!(response.text().await.unwrap(), "hello");
    }
    assert_eq!(
        path(&next_exchange(&mut lab.events).await.exchange),
        "/items"
    );
}

#[tokio::test]
async fn large_bodies_arrive_completely_but_are_captured_in_part() {
    let server = Server::start().await;
    let options = ProxyOptions::default().with_max_captured_body(1_000);
    let mut lab = Lab::with_options(&server, options).await;
    let client = lab.client().build().unwrap();

    for (len, is_truncated) in [(1_000, false), (1_001, true), (300_000, true)] {
        let body: Vec<u8> = (0..=u8::MAX).cycle().take(len).collect();
        let response = client
            .post(server.url("/echo"))
            .body(body.clone())
            .send()
            .await
            .unwrap();
        assert!(response.bytes().await.unwrap() == body);

        let exchange = next_exchange(&mut lab.events).await.exchange;
        for captured in [&exchange.request.body, &exchange.response.unwrap().body] {
            assert_eq!(captured.is_truncated(), is_truncated, "{len}");
            assert!(captured.bytes() == &body[..1_000]);
        }
    }
}

#[tokio::test]
async fn large_headers_pass_in_both_directions() {
    let server = Server::start().await;
    let lab = Lab::start(&server).await;
    let value = "x".repeat(100_000);
    for client in [lab.client(), lab.client().http1_only()] {
        let request = client.build().unwrap().get(server.url("/echo"));
        let response = request.header("x-large", &value).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.headers()["x-large"] == value);
    }
}

#[tokio::test]
async fn failing_servers_are_reported_to_the_client_and_the_capture() {
    let server = Server::start().await;
    let mut lab = Lab::start(&server).await;
    let client = lab.client().build().unwrap();
    // The first one ends the connection during the TLS handshake.
    let silent = rude_server(b"").await;

    for (url, failure) in [
        (format!("https://{silent}/"), ExchangeFailure::Unreachable),
        (format!("http://{silent}/"), ExchangeFailure::Interrupted),
    ] {
        let response = client.get(url).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let text = response.text().await.unwrap();
        assert!(text.contains(&failure.to_string()), "{text}");
        let exchange = next_exchange(&mut lab.events).await.exchange;
        assert_eq!(exchange.response, Err(failure));
    }

    let response = client.get(server.url("/")).send().await.unwrap();
    assert_eq!(response.text().await.unwrap(), "hello");
}

#[tokio::test]
async fn an_answer_that_breaks_off_is_not_passed_off_as_complete() {
    let server = Server::start().await;
    let mut lab = Lab::start(&server).await;
    let address = rude_server(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nbeginning").await;
    let response = lab
        .client()
        .build()
        .unwrap()
        .get(format!("http://{address}/"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response.bytes().await.unwrap_err();

    let exchange = next_exchange(&mut lab.events).await.exchange;
    assert_eq!(
        exchange.response.unwrap().body,
        CapturedBody::truncated("beginning")
    );
}

#[tokio::test]
async fn a_body_that_ends_with_the_connection_is_complete() {
    let server = Server::start().await;
    let mut lab = Lab::start(&server).await;
    let address = rude_server(b"HTTP/1.0 200 OK\r\n\r\nold").await;
    let client = lab.client().build().unwrap();
    let response = client.get(format!("http://{address}/")).send().await;
    let response = response.unwrap();
    assert_eq!(response.version(), Version::HTTP_11);
    assert_eq!(response.text().await.unwrap(), "old");

    let exchange = next_exchange(&mut lab.events).await.exchange;
    assert_eq!(
        exchange.response.unwrap().body,
        CapturedBody::complete("old")
    );
}

#[tokio::test]
async fn a_tunnel_to_a_dead_server_is_refused() {
    let server = Server::start().await;
    let lab = Lab::start(&server).await;
    lab.hosts.withdraw(&plugin());
    // Nobody listens on the port of a connection, and no other program can take it.
    let connection = TcpStream::connect(server.plain_address).await.unwrap();
    let (_, head) = lab.tunnel(connection.local_addr().unwrap()).await;
    assert!(head.starts_with("HTTP/1.1 502"), "{head}");
}

#[tokio::test]
async fn servers_on_this_computer_are_out_of_reach() {
    let server = Server::start().await;
    let lab = Lab::strict(&server, ProxyOptions::default()).await;
    let client = lab.client().build().unwrap();
    let (port, plain_port) = (server.address.port(), server.plain_address.port());

    // One of these hosts is registered and the other is not.
    for host in ["127.0.0.1", "localhost"] {
        let urls = [
            format!("http://{host}:{plain_port}/"),
            format!("https://{host}:{port}/"),
        ];
        for url in urls {
            // Without a response, the tunnel was refused.
            if let Ok(response) = client.get(&url).send().await {
                assert_eq!(response.status(), StatusCode::BAD_GATEWAY, "{url}");
            }
        }
    }
    let request = client.get(server.plain_url("/socket"));
    let request = request.header("Connection", "upgrade");
    let response = request.header("Upgrade", "sample").send().await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);

    // Neither a tunnel to an unregistered host nor an unknown protocol gets through.
    let silent = TcpListener::bind(ANY_PORT).await.unwrap();
    let target = silent.local_addr().unwrap();
    let (mut tunnel, _) = lab.tunnel(target).await;
    tunnel.write_all(b"\x00\x01binary").await.unwrap();
    assert_eq!(soon(tunnel.read(&mut [0; 1])).await.unwrap(), 0);
    lab.hosts.withdraw(&plugin());
    let (_, head) = lab.tunnel(target).await;
    assert!(head.starts_with("HTTP/1.1 502"), "{head}");
    for _ in 0..2 {
        let (mut stream, _) = soon(silent.accept()).await.unwrap();
        assert_eq!(soon(stream.read(&mut [0; 1])).await.unwrap(), 0);
    }
}

#[tokio::test]
async fn a_client_that_leaves_early_is_captured_too() {
    let server = Server::start().await;
    let mut lab = Lab::start(&server).await;
    for client in [lab.client(), lab.client().http1_only()] {
        let request = client.build().unwrap().get(server.url("/slow")).send();
        let request = tokio::spawn(request);
        soon(server.arrived.notified()).await;
        request.abort();
        let exchange = next_exchange(&mut lab.events).await.exchange;
        assert_eq!(exchange.response, Err(ExchangeFailure::Abandoned));
    }
}

#[tokio::test]
async fn connections_can_switch_to_another_protocol() {
    let server = Server::start().await;
    let mut lab = Lab::start(&server).await;
    let mut socket = lab
        .client()
        .http1_only()
        .build()
        .unwrap()
        .get(server.url("/socket"))
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .send()
        .await
        .unwrap()
        .upgrade()
        .await
        .unwrap();
    for _ in 0..2 {
        socket.write_all(b"ping").await.unwrap();
        let mut answer = [0; 4];
        soon(socket.read_exact(&mut answer)).await.unwrap();
        assert_eq!(&answer, b"PING");
    }
    let exchange = next_exchange(&mut lab.events).await.exchange;
    assert_eq!(exchange.response.unwrap().status, 101);
}

#[tokio::test]
async fn every_listener_has_its_own_identity() {
    let server = Server::start().await;
    let mut lab = Lab::start(&server).await;
    let first = lab.proxy.listen(ANY_PORT, device("device-01")).await;
    let second = lab.proxy.listen(ANY_PORT, device("device-02")).await;
    let (first, second) = (first.unwrap(), second.unwrap());
    let get = async |proxy, path: &str| {
        let client = client(proxy, lab.ca.certificate_der()).build().unwrap();
        client.get(server.url(path)).send().await.unwrap();
    };
    tokio::join!(
        get(first.local_addr(), "/device-01"),
        get(second.local_addr(), "/device-02"),
    );

    let mut last_sequence = 0;
    for _ in 0..2 {
        let envelope = next_exchange(&mut lab.events).await;
        let id = envelope.source.device_id.unwrap();
        assert_eq!(path(&envelope.exchange), format!("/{id}"));
        assert!(envelope.source.sequence > last_sequence);
        last_sequence = envelope.source.sequence;
    }

    // One can stop without the other.
    let stopped = first.local_addr();
    soon(first.stop()).await;
    TcpListener::bind(stopped).await.unwrap();
    get(second.local_addr(), "/device-02").await;
}

#[tokio::test]
async fn a_port_in_use_is_a_clear_error() {
    let server = Server::start().await;
    let lab = Lab::start(&server).await;
    let taken = lab.listener.local_addr();
    let Err(ProxyError::Listen { address, source }) = lab.proxy.listen(taken, desktop()).await
    else {
        panic!("two listeners share a port");
    };
    assert_eq!(address, taken);
    assert_eq!(source.kind(), std::io::ErrorKind::AddrInUse);
}

#[tokio::test]
async fn running_requests_may_finish_when_the_proxy_stops() {
    let server = Server::start().await;
    let options = ProxyOptions::default().with_shutdown_grace(PATIENCE);
    let lab = Lab::with_options(&server, options).await;
    let mut requests = Vec::new();
    for client in [lab.client(), lab.client().http1_only()] {
        let request = client.build().unwrap().get(server.url("/slow")).send();
        requests.push(tokio::spawn(async { request.await?.text().await }));
        soon(server.arrived.notified()).await;
    }

    let address = lab.listener.local_addr();
    let shutdown = tokio::spawn(lab.proxy.shutdown());
    let is_free = async {
        while TcpListener::bind(address).await.is_err() {
            sleep(Duration::from_millis(5)).await;
        }
    };
    timeout(Duration::from_secs(2), is_free)
        .await
        .expect("the port stays in use while requests are still running");
    sleep(Duration::from_millis(50)).await;
    assert!(!shutdown.is_finished());

    // `/slow` waits for this signal already, so both requests get it.
    server.release.notify_waiters();
    for request in requests {
        assert_eq!(request.await.unwrap().unwrap(), "done");
    }
    soon(shutdown).await.unwrap();
}

#[tokio::test]
async fn idle_connections_do_not_delay_the_end() {
    let server = Server::start().await;
    let options = ProxyOptions::default().with_shutdown_grace(PATIENCE);
    let lab = Lab::with_options(&server, options).await;
    let tunneled = format!("https://localhost:{}/", server.address.port());
    let clients = [
        (lab.client(), server.url("/")),
        (lab.client().http1_only(), server.url("/")),
        (
            client(lab.listener.local_addr(), &server.certificate),
            tunneled,
        ),
    ];
    let mut open = Vec::new();
    for (client, url) in clients {
        let client = client.build().unwrap();
        client.get(url).send().await.unwrap().text().await.unwrap();
        open.push(client);
    }
    // One client has sent nothing, one is in front of its handshake, and one inside of it.
    let silent = TcpStream::connect(lab.listener.local_addr()).await.unwrap();
    let waiting = lab.tunnel(server.address).await;
    let mut greeting = lab.tunnel(server.address).await;
    greeting.0.write_all(b"\x16\x03\x01").await.unwrap();

    timeout(Duration::from_secs(2), lab.proxy.shutdown())
        .await
        .expect("an idle connection used up the grace period");
    drop((open, silent, waiting, greeting));
}

#[tokio::test]
async fn requests_that_take_too_long_are_ended() {
    let server = Server::start().await;
    let options = ProxyOptions::default().with_shutdown_grace(Duration::from_millis(50));
    let mut lab = Lab::with_options(&server, options).await;
    let mut requests = Vec::new();
    for client in [lab.client(), lab.client().http1_only()] {
        let request = client.build().unwrap().get(server.url("/slow")).send();
        requests.push(tokio::spawn(request));
        soon(server.arrived.notified()).await;
    }

    soon(lab.proxy.shutdown()).await;
    for request in requests {
        request.await.unwrap().unwrap_err();
        let exchange = next_exchange(&mut lab.events).await.exchange;
        assert_eq!(exchange.response, Err(ExchangeFailure::Abandoned));
    }
}
