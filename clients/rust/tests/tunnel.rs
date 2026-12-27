//! The Rust broker, provider and consumer together, in process.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use httpbroker::consumer::socks_handshake;
use httpbroker::{Broker, BrokerConfig, BrokerOptions, Consumer, Provider};
use pollmux::server::PollMode;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

async fn start_broker(config: BrokerConfig) -> (Arc<Broker>, String, httpbroker::broker::Background) {
    let broker = Broker::new(config).unwrap();
    let background = broker.spawn_background();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = broker.router();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (broker, format!("http://{addr}"), background)
}

async fn echo_server() -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = l.accept().await {
            tokio::spawn(async move {
                let (mut r, mut w) = s.split();
                let _ = tokio::io::copy(&mut r, &mut w).await;
                let _ = w.shutdown().await;
            });
        }
    });
    addr
}

async fn start_consumer(opts: BrokerOptions) -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { Consumer::new(opts).run(l).await });
    addr
}

/// A SOCKS5 CONNECT to `target` through the consumer at `socks`; the reply
/// code and the connection.
async fn socks_connect(socks: SocketAddr, target: SocketAddr) -> (u8, TcpStream) {
    let mut s = TcpStream::connect(socks).await.unwrap();
    s.write_all(&[5, 1, 0]).await.unwrap();
    let mut greet = [0u8; 2];
    s.read_exact(&mut greet).await.unwrap();
    assert_eq!(greet, [5, 0]);
    let SocketAddr::V4(t) = target else { panic!("ipv4 only") };
    let mut req = vec![5, 1, 0, 1];
    req.extend_from_slice(&t.ip().octets());
    req.extend_from_slice(&t.port().to_be_bytes());
    s.write_all(&req).await.unwrap();
    let mut reply = [0u8; 10];
    s.read_exact(&mut reply).await.unwrap();
    (reply[1], s)
}

async fn wait_for(mut f: impl FnMut() -> bool) {
    for _ in 0..200 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("condition not met in 5 s");
}

fn opts(base: &str, endpoint: &str) -> BrokerOptions {
    let mut o = BrokerOptions::new(base, endpoint);
    o.initial_backoff = Duration::from_millis(100);
    o
}

async fn round_trip(socks: SocketAddr, echo: SocketAddr, payload: &[u8]) {
    let (rep, mut s) = socks_connect(socks, echo).await;
    assert_eq!(rep, 0);
    s.write_all(payload).await.unwrap();
    s.shutdown().await.unwrap();
    let mut got = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), s.read_to_end(&mut got)).await.unwrap().unwrap();
    assert_eq!(got, payload);
}

#[tokio::test(flavor = "multi_thread")]
async fn tunnel_in_both_poll_modes() {
    for mode in [PollMode::Stream, PollMode::Batch] {
        let (broker, base, _bg) = start_broker(BrokerConfig { poll_mode: mode, ..BrokerConfig::default() }).await;
        let echo = echo_server().await;
        let provider = opts(&base, "ep");
        tokio::spawn(async move { Provider::new(provider).run().await });
        let socks = start_consumer(opts(&base, "ep")).await;
        wait_for(|| broker.registry().status().first().is_some_and(|e| e.has_provider && e.consumer_count == 1)).await;
        let payload: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        round_trip(socks, echo, &payload).await;
        round_trip(socks, echo, b"second").await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn consumer_before_provider_waits() {
    let (broker, base, _bg) = start_broker(BrokerConfig::default()).await;
    let echo = echo_server().await;
    let socks = start_consumer(opts(&base, "late")).await;
    wait_for(|| broker.registry().status().first().is_some_and(|e| e.consumer_count == 1)).await;
    let pending = tokio::spawn(round_trip(socks, echo, b"waited"));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!pending.is_finished());
    tokio::spawn(async move { Provider::new(opts(&base, "late")).run().await });
    tokio::time::timeout(Duration::from_secs(10), pending).await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn dial_failure_ends_stream_without_data() {
    let (broker, base, _bg) = start_broker(BrokerConfig::default()).await;
    let dead = {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        l.local_addr().unwrap()
    };
    tokio::spawn({
        let base = base.clone();
        async move { Provider::new(opts(&base, "ep")).run().await }
    });
    let socks = start_consumer(opts(&base, "ep")).await;
    wait_for(|| broker.registry().status().first().is_some_and(|e| e.has_provider && e.consumer_count == 1)).await;
    let (rep, mut s) = socks_connect(socks, dead).await;
    assert_eq!(rep, 0);
    let mut got = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), s.read_to_end(&mut got)).await.unwrap().unwrap();
    assert!(got.is_empty());
}

async fn http(base: &str, req: &str) -> String {
    let addr = base.trim_start_matches("http://");
    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    s.read_to_end(&mut out).await.unwrap();
    String::from_utf8_lossy(&out).into_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn auth_status_and_fallback() {
    let (_broker, base, _bg) = start_broker(BrokerConfig {
        auth_token: Some("sekrit".into()),
        status_endpoint: true,
        ..BrokerConfig::default()
    })
    .await;
    let body = r#"{"protocol_version":1,"meta":{"role":"consumer","endpoint":"e"}}"#;
    let connect = |auth: &str| {
        format!(
            "POST /tunnel/connect HTTP/1.1\r\nHost: x\r\nConnection: close\r\n{auth}Content-Length: {}\r\n\r\n{body}",
            body.len()
        )
    };
    let r = http(&base, &connect("")).await;
    assert!(r.starts_with("HTTP/1.1 401"), "{r}");
    assert!(r.ends_with("{\"error\":\"unauthorized\"}\n"), "{r}");
    let r = http(&base, &connect("Authorization: Bearer sekrit\r\n")).await;
    assert!(r.starts_with("HTTP/1.1 200"), "{r}");
    let r = http(&base, "GET /status HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").await;
    assert!(r.starts_with("HTTP/1.1 200") && r.contains("\"consumer_count\":1"), "{r}");
    let r = http(&base, "GET /nope HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").await;
    assert!(r.starts_with("HTTP/1.1 404"), "{r}");
    let r = http(&base, "GET /tunnel/connect HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").await;
    assert!(r.starts_with("HTTP/1.1 405"), "{r}");
}

#[tokio::test]
async fn socks_handshake_rejects_bind() {
    let (mut a, mut b) = tokio::io::duplex(64);
    let client = tokio::spawn(async move {
        a.write_all(&[5, 1, 0, 5, 2, 0, 1, 127, 0, 0, 1, 0, 80]).await.unwrap();
        let mut out = vec![0u8; 12];
        a.read_exact(&mut out).await.unwrap();
        out
    });
    assert_eq!(socks_handshake(&mut b).await.unwrap(), None);
    assert_eq!(client.await.unwrap()[3], 7);
}

/// Relays TCP to the broker and can drop every relayed connection at once.
struct KillProxy {
    url: String,
    conns: Arc<std::sync::Mutex<Vec<tokio::task::AbortHandle>>>,
}

impl KillProxy {
    async fn start(backend: &str) -> KillProxy {
        let backend = backend.trim_start_matches("http://").to_string();
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        let conns: Arc<std::sync::Mutex<Vec<tokio::task::AbortHandle>>> = Arc::default();
        let c = conns.clone();
        tokio::spawn(async move {
            while let Ok((mut front, _)) = l.accept().await {
                let backend = backend.clone();
                let t = tokio::spawn(async move {
                    if let Ok(mut back) = TcpStream::connect(&backend).await {
                        let _ = tokio::io::copy_bidirectional(&mut front, &mut back).await;
                    }
                });
                c.lock().unwrap().push(t.abort_handle());
            }
        });
        KillProxy { url, conns }
    }

    fn kill_all(&self) {
        for t in self.conns.lock().unwrap().drain(..) {
            t.abort();
        }
    }
}

/// (websocket, prefer_stream, upload preference) for both clients.
const RESUMABLE: &[(bool, bool, pollmux::UploadPreference)] = &[
    (true, false, pollmux::UploadPreference::Auto),
    (false, true, pollmux::UploadPreference::Stream),
    (false, true, pollmux::UploadPreference::Batch),
    (false, false, pollmux::UploadPreference::Batch),
];

/// A stream through the tunnel survives every transport being cut, over
/// WebSocket and each resumable poll transport.
#[tokio::test(flavor = "multi_thread")]
async fn resumable_tunnel_survives_kills() {
    for &(ws, stream, upload) in RESUMABLE {
        let (broker, base, _bg) = start_broker(BrokerConfig {
            enable_websocket: true,
            enable_resume: true,
            resume_grace: Duration::from_secs(10),
            ..BrokerConfig::default()
        })
        .await;
        let proxy = KillProxy::start(&base).await;
        let echo = echo_server().await;
        let o = |ep: &str| {
            let mut o = opts(&proxy.url, ep);
            o.prefer_websocket = ws;
            o.prefer_stream = stream;
            o.upload_stream_preference = upload;
            o.prefer_resume = true;
            o.poll_grace = Duration::from_millis(500);
            o
        };
        let provider = o("ep");
        let pt = tokio::spawn(async move { Provider::new(provider).run().await });
        let socks = start_consumer(o("ep")).await;
        wait_for(|| {
            broker.registry().status().first().is_some_and(|e| {
                e.has_provider && e.provider_resumable && e.consumer_count == 1 && e.resumable_consumer_count == 1
            })
        })
        .await;
        let ids: Vec<String> = broker.server.sessions().iter().map(|s| s.id().to_string()).collect();
        let stream_upload = upload == pollmux::UploadPreference::Stream;
        for s in broker.server.sessions() {
            assert_eq!(
                (s.websocket(), !ws && s.stream_download(), !ws && s.stream_upload()),
                (ws, stream, stream_upload),
                "negotiated transport of {}",
                s.id()
            );
        }

        let (rep, s) = socks_connect(socks, echo).await;
        assert_eq!(rep, 0);
        let (mut r, mut w) = s.into_split();
        let want: Vec<u8> = (0..2_000_000u32).map(|i| (i * 7 % 251) as u8).collect();
        let n = want.len();
        let reader = tokio::spawn(async move {
            let mut got = vec![0; n];
            r.read_exact(&mut got).await.map(|_| got)
        });
        for (i, chunk) in want.chunks(64 << 10).enumerate() {
            w.write_all(chunk).await.unwrap();
            if i % 8 == 7 {
                proxy.kill_all();
            }
        }
        let got = tokio::time::timeout(Duration::from_secs(60), reader)
            .await
            .unwrap_or_else(|_| panic!("ws={ws} stream={stream} upload={upload:?}: echo stalled"))
            .unwrap()
            .unwrap();
        assert!(got == want, "ws={ws} stream={stream} upload={upload:?}: echo differs");
        let now: Vec<String> = broker.server.sessions().iter().map(|s| s.id().to_string()).collect();
        assert_eq!(ids, now, "ws={ws} stream={stream} upload={upload:?}: sessions were replaced");
        round_trip(socks, echo, b"after").await;
        pt.abort();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn websocket_and_resume_need_the_token() {
    let (_broker, base, _bg) = start_broker(BrokerConfig {
        auth_token: Some("sekrit".into()),
        enable_websocket: true,
        enable_resume: true,
        ..BrokerConfig::default()
    })
    .await;
    let r = http(
        &base,
        "GET /tunnel/abc/ws HTTP/1.1\r\nHost: x\r\nConnection: Upgrade, close\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
    )
    .await;
    assert!(r.starts_with("HTTP/1.1 401"), "{r}");
    let r =
        http(&base, "POST /tunnel/abc/resume HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Length: 2\r\n\r\n{}")
            .await;
    assert!(r.starts_with("HTTP/1.1 401"), "{r}");
}

/// A request rejected before its handler reads the body (a 401 from the
/// token check) is answered once the late-arriving body has been drained,
/// as Go's net/http does, so a client that writes its whole body before
/// reading — a proxy streaming requests, say — gets the answer, not a reset.
#[tokio::test(flavor = "multi_thread")]
async fn early_answers_survive_a_late_body() {
    let (_broker, base, _bg) = start_broker(BrokerConfig {
        auth_token: Some("sekrit".into()),
        enable_resume: true,
        ..BrokerConfig::default()
    })
    .await;
    for (path, want) in [("/tunnel/abc/resume", "401"), ("/tunnel/abc/poll", "401")] {
        let mut s = TcpStream::connect(base.trim_start_matches("http://")).await.unwrap();
        let head = format!("POST {path} HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n");
        s.write_all(head.as_bytes()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        for part in [&b"2\r\n{}\r\n"[..], b"0\r\n\r\n"] {
            s.write_all(part).await.unwrap_or_else(|e| panic!("{path}: write: {e}"));
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let mut buf = [0u8; 64];
        let n = s.read(&mut buf).await.unwrap();
        let line = String::from_utf8_lossy(&buf[..n]).to_string();
        assert!(line.starts_with(&format!("HTTP/1.1 {want}")), "{path}: {line}");
    }
}
