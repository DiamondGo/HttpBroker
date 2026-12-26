//! Pieces shared by the consumer, provider and broker.

use std::future::Future;
use std::time::{Duration, Instant};

use pollmux::yamux::Stream;
use pollmux::{Conn, Connector, Error, UploadPreference};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::scrub::Scrubber;
use crate::tunnelproto;

/// How often a provider refused because its endpoint has another provider
/// (409) asks again, without backing off further: it stands by to take over.
const CONFLICT_RETRY: Duration = Duration::from_secs(5);

/// How a consumer or provider reaches the broker.
#[derive(Debug, Clone)]
pub struct BrokerOptions {
    pub broker_url: String,
    pub endpoint: String,
    pub auth_token: Option<String>,
    pub prefer_stream: bool,
    pub accept_invalid_certs: bool,
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
    /// pollmux's transport settings; zero durations mean its defaults.
    pub poll_interval: Duration,
    pub coalesce_window: Duration,
    pub poll_grace: Duration,
    pub upload_stream_preference: UploadPreference,
    pub upload_probe_timeout: Duration,
    pub prefer_websocket: bool,
    pub prefer_resume: bool,
}

impl BrokerOptions {
    pub fn new(broker_url: impl Into<String>, endpoint: impl Into<String>) -> BrokerOptions {
        BrokerOptions {
            broker_url: broker_url.into(),
            endpoint: endpoint.into(),
            auth_token: None,
            prefer_stream: true,
            accept_invalid_certs: false,
            initial_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(180),
            poll_interval: Duration::from_millis(50),
            coalesce_window: Duration::ZERO,
            poll_grace: Duration::ZERO,
            upload_stream_preference: UploadPreference::Auto,
            upload_probe_timeout: Duration::ZERO,
            prefer_websocket: false,
            prefer_resume: false,
        }
    }

    pub(crate) async fn connect(&self, role: &str, extra: &[(&str, &str)]) -> Result<Conn, Error> {
        log::info!("connecting to broker {} as {role} for {:?}", self.broker_url, self.endpoint);
        let mut c = Connector::new(&self.broker_url)
            .prefer_stream(self.prefer_stream)
            .upload_stream_preference(self.upload_stream_preference)
            .prefer_websocket(self.prefer_websocket)
            .prefer_resume(self.prefer_resume)
            .poll_interval(self.poll_interval)
            .danger_accept_invalid_certs(self.accept_invalid_certs);
        if !self.coalesce_window.is_zero() {
            c = c.coalesce_window(self.coalesce_window);
        }
        if !self.poll_grace.is_zero() {
            c = c.poll_grace(self.poll_grace);
        }
        if !self.upload_probe_timeout.is_zero() {
            c = c.upload_probe_timeout(self.upload_probe_timeout);
        }
        for (k, v) in tunnelproto::meta(role, &self.endpoint) {
            c = c.meta(k, v);
        }
        for (k, v) in extra {
            c = c.meta(*k, *v);
        }
        if let Some(t) = &self.auth_token {
            c = c.auth_token(t);
        }
        let conn = c.connect().await?;
        log::info!(
            "connected to broker as {role}: session {}, transport {}, resumable {}",
            conn.session_id(),
            conn.transport(),
            conn.resumable()
        );
        Ok(conn)
    }
}

/// Connect, serve, and reconnect, following pollmux-spec §19.
///
/// `serve` returns whether the transport failed. A failure backs off
/// (doubling up to max_backoff, reset once a connection has stayed up 5 s);
/// a session the far side ended while the transport was healthy is retried
/// after 0.5 s, and a provider refused with 409 every 5 s. A protocol version
/// mismatch stops the loop.
pub async fn reconnect_loop<C, CF, S, SF>(opts: &BrokerOptions, mut connect: C, mut serve: S) -> Error
where
    C: FnMut() -> CF,
    CF: Future<Output = Result<Conn, Error>>,
    S: FnMut(Conn) -> SF,
    SF: Future<Output = bool>,
{
    let mut backoff = opts.initial_backoff;
    loop {
        let started = Instant::now();
        let conn = match connect().await {
            Ok(c) => c,
            Err(e @ Error::ProtocolVersion(_)) => return e,
            Err(Error::Connect { status: 409, .. }) => {
                log::warn!(
                    "endpoint {:?} already has another provider; standing by, retrying in {CONFLICT_RETRY:?}",
                    opts.endpoint
                );
                tokio::time::sleep(CONFLICT_RETRY).await;
                continue;
            }
            Err(e) => {
                log::warn!("connect to broker failed: {e}; retrying in {backoff:?}");
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(opts.max_backoff);
                continue;
            }
        };
        let failed = serve(conn).await;
        if started.elapsed() >= Duration::from_secs(5) {
            backoff = opts.initial_backoff;
        }
        if failed {
            log::warn!("broker transport failed; reconnecting in {backoff:?}");
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(opts.max_backoff);
        } else {
            log::info!("broker ended the session; reconnecting");
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
}

/// Copies until `src` ends, then half-closes `dst` (§6.5).
async fn copy_then_shutdown<R, W>(src: &mut R, dst: &mut W) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    tokio::io::copy_buf(&mut tokio::io::BufReader::with_capacity(32 << 10, src), dst).await?;
    dst.shutdown().await
}

async fn copy_scrubbed_then_shutdown<R, W>(src: &mut R, dst: &mut W) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut scrubber = Scrubber::default();
    let (mut buf, mut out) = (vec![0u8; 32 << 10], Vec::new());
    loop {
        let n = src.read(&mut buf).await?;
        if n == 0 {
            scrubber.finish(&mut out);
        } else {
            scrubber.feed(&buf[..n], &mut out);
        }
        dst.write_all(&out).await?;
        out.clear();
        if n == 0 {
            return dst.shutdown().await;
        }
    }
}

/// Relays a yamux stream and a TCP connection until both directions have
/// ended. Each direction half-closes its destination when its source ends;
/// an error in either resets the stream.
/// With `scrub`, proxy headers are stripped from HTTP requests towards the
/// target (the provider's scrub_headers).
pub async fn pump(st: Stream, tcp: TcpStream, scrub: bool) {
    let (mut sr, mut sw) = tokio::io::split(st);
    let (mut tr, mut tw) = tcp.into_split();
    let to_target = async {
        if scrub {
            copy_scrubbed_then_shutdown(&mut sr, &mut tw).await
        } else {
            copy_then_shutdown(&mut sr, &mut tw).await
        }
    };
    let res = tokio::try_join!(to_target, copy_then_shutdown(&mut tr, &mut sw));
    let st = sr.unsplit(sw);
    if let Err(e) = res {
        log::debug!("relay ended with error: {e}");
        st.reset();
    }
}

/// Relays two yamux streams until both directions have ended; an error in
/// either resets both.
pub async fn bridge(a: Stream, b: Stream) {
    let (mut ar, mut aw) = tokio::io::split(a);
    let (mut br, mut bw) = tokio::io::split(b);
    let res = tokio::try_join!(copy_then_shutdown(&mut ar, &mut bw), copy_then_shutdown(&mut br, &mut aw));
    let (a, b) = (ar.unsplit(aw), br.unsplit(bw));
    if let Err(e) = res {
        log::debug!("bridge ended with error: {e}");
        a.reset();
        b.reset();
    }
}

/// Ends a stream without data: half-close, then let the peer finish its
/// side before the stream is dropped, so the end is a FIN rather than a
/// reset.
pub async fn close_without_data(mut st: Stream) {
    if st.shutdown().await.is_err() {
        return;
    }
    let mut sink = [0u8; 4096];
    let drain = async { while matches!(st.read(&mut sink).await, Ok(n) if n > 0) {} };
    let _ = tokio::time::timeout(Duration::from_secs(30), drain).await;
}
