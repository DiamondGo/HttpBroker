//! httpbroker-rs {consumer,provider,broker} ...

use std::net::SocketAddr;
use std::process::ExitCode;
use std::time::Duration;

use httpbroker::{Broker, BrokerConfig, BrokerOptions, Consumer, Provider};
use pollmux::server::PollMode;

const USAGE: &str = "usage: httpbroker-rs {consumer,provider,broker} [flags]

common:
  --token T                bearer token (default $HTTPBROKER_TOKEN); broker: require it
  --batch                  clients: do not ask for streamed download; broker: batch polling only
  --log-level L            error, warn, info, debug or trace (default info)
consumer and provider:
  --broker-url URL         broker base URL, e.g. http://host:8080
  --endpoint NAME
  --insecure-skip-verify
  --retry-backoff SECS     initial reconnect backoff (default 1)
  --socks5-listen H:P      consumer: SOCKS5 listen address (default 127.0.0.1:1080)
  --dial-timeout SECS      provider: target dial timeout (default 10)
broker:
  --listen H:P             default :8080
  --poll-timeout SECS      default 30
  --session-timeout SECS   default 60, at least 2x poll timeout
  --status                 serve GET /status
  --redirect-url URL       answer unauthorized and unknown requests with 302 here
  --tls-cert FILE          serve HTTPS (with --tls-key)
  --tls-key FILE";

#[derive(Debug, Default)]
struct Args {
    role: String,
    token: Option<String>,
    batch: bool,
    log_level: String,
    broker_url: Option<String>,
    endpoint: Option<String>,
    insecure_skip_verify: bool,
    retry_backoff: f64,
    socks5_listen: String,
    dial_timeout: f64,
    listen: String,
    poll_timeout: f64,
    session_timeout: f64,
    status: bool,
    redirect_url: String,
    tls_cert: Option<String>,
    tls_key: Option<String>,
}

fn parse_args(argv: impl IntoIterator<Item = String>) -> Result<Args, String> {
    let mut a = Args {
        token: std::env::var("HTTPBROKER_TOKEN").ok().filter(|t| !t.is_empty()),
        log_level: "info".into(),
        retry_backoff: 1.0,
        socks5_listen: "127.0.0.1:1080".into(),
        dial_timeout: 10.0,
        listen: ":8080".into(),
        poll_timeout: 30.0,
        session_timeout: 60.0,
        ..Args::default()
    };
    let mut it = argv.into_iter();
    while let Some(arg) = it.next() {
        if !arg.starts_with('-') {
            if !a.role.is_empty() {
                return Err(format!("unexpected argument {arg:?}"));
            }
            a.role = arg;
            continue;
        }
        let (name, inline) = match arg.split_once('=') {
            Some((n, v)) => (n.to_string(), Some(v.to_string())),
            None => (arg.clone(), None),
        };
        let mut value = || inline.clone().or_else(|| it.next()).ok_or_else(|| format!("{name} needs a value"));
        let secs = |v: String| -> Result<f64, String> {
            v.parse::<f64>()
                .ok()
                .filter(|s| s.is_finite() && *s > 0.0)
                .ok_or_else(|| format!("{name}: bad seconds {v:?}"))
        };
        match name.trim_start_matches('-') {
            "h" | "help" => return Err(String::new()),
            "token" => a.token = Some(value()?),
            "batch" => a.batch = true,
            "log-level" => a.log_level = value()?,
            "broker-url" => a.broker_url = Some(value()?),
            "endpoint" => a.endpoint = Some(value()?),
            "insecure-skip-verify" => a.insecure_skip_verify = true,
            "retry-backoff" => a.retry_backoff = secs(value()?)?,
            "socks5-listen" => a.socks5_listen = value()?,
            "dial-timeout" => a.dial_timeout = secs(value()?)?,
            "listen" => a.listen = value()?,
            "poll-timeout" => a.poll_timeout = secs(value()?)?,
            "session-timeout" => a.session_timeout = secs(value()?)?,
            "status" => a.status = true,
            "redirect-url" => a.redirect_url = value()?,
            "tls-cert" => a.tls_cert = Some(value()?),
            "tls-key" => a.tls_key = Some(value()?),
            _ => return Err(format!("unknown flag {name}")),
        }
    }
    match a.role.as_str() {
        "broker" => {
            if a.tls_cert.is_some() != a.tls_key.is_some() {
                return Err("--tls-cert and --tls-key go together".into());
            }
        }
        "consumer" | "provider" => {
            if a.broker_url.is_none() || a.endpoint.is_none() {
                return Err(format!("{} needs --broker-url and --endpoint", a.role));
            }
        }
        "" => return Err("missing role".into()),
        r => return Err(format!("unknown role {r:?}")),
    }
    Ok(a)
}

/// `:8080` listens on all interfaces, like Go's net.Listen.
fn listen_addr(s: &str) -> Result<SocketAddr, String> {
    let full = if s.starts_with(':') { format!("0.0.0.0{s}") } else { s.to_string() };
    full.parse().map_err(|e| format!("bad listen address {s:?}: {e}"))
}

struct StderrLogger;

impl log::Log for StderrLogger {
    fn enabled(&self, _: &log::Metadata) -> bool {
        true
    }
    fn log(&self, r: &log::Record) {
        if self.enabled(r.metadata()) {
            eprintln!("{} {:5} {}: {}", unix_time(), r.level(), r.target(), r.args());
        }
    }
    fn flush(&self) {}
}

fn unix_time() -> String {
    let d = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    format!("{}.{:03}", d.as_secs(), d.subsec_millis())
}

async fn shutdown_signal() {
    let ctrl_c = tokio::signal::ctrl_c();
    #[cfg(unix)]
    {
        let mut term = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(s) => s,
            Err(_) => {
                let _ = ctrl_c.await;
                return;
            }
        };
        tokio::select! {
            _ = ctrl_c => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = ctrl_c.await;
}

async fn run_broker(a: Args) -> Result<(), String> {
    let addr = listen_addr(&a.listen)?;
    let broker = Broker::new(BrokerConfig {
        poll_mode: if a.batch { PollMode::Batch } else { PollMode::Stream },
        poll_timeout: Duration::from_secs_f64(a.poll_timeout),
        session_timeout: Duration::from_secs_f64(a.session_timeout),
        auth_token: a.token,
        status_endpoint: a.status,
        redirect_url: a.redirect_url,
        tls: a.tls_cert.is_some(),
        ..BrokerConfig::default()
    })?;
    let _background = broker.spawn_background();
    let router = broker.router();
    if let (Some(cert), Some(key)) = (&a.tls_cert, &a.tls_key) {
        let tls = axum_server::tls_rustls::RustlsConfig::from_pem_file(cert, key)
            .await
            .map_err(|e| format!("loading TLS certificate: {e}"))?;
        let handle = axum_server::Handle::new();
        let h = handle.clone();
        tokio::spawn(async move {
            shutdown_signal().await;
            h.graceful_shutdown(Some(Duration::from_secs(5)));
        });
        log::info!("broker listening on https://{addr}");
        axum_server::bind_rustls(addr, tls)
            .handle(handle)
            .serve(router.into_make_service())
            .await
            .map_err(|e| e.to_string())?;
    } else {
        let listener = tokio::net::TcpListener::bind(addr).await.map_err(|e| format!("listen {addr}: {e}"))?;
        log::info!("broker listening on http://{}", listener.local_addr().map_err(|e| e.to_string())?);
        let b = broker.clone();
        axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                shutdown_signal().await;
                b.server.close_all();
            })
            .await
            .map_err(|e| e.to_string())?;
    }
    broker.server.close_all();
    Ok(())
}

async fn run(a: Args) -> Result<(), String> {
    if a.role == "broker" {
        return run_broker(a).await;
    }
    let mut opts = BrokerOptions::new(a.broker_url.unwrap_or_default(), a.endpoint.unwrap_or_default());
    opts.auth_token = a.token;
    opts.prefer_stream = !a.batch;
    opts.accept_invalid_certs = a.insecure_skip_verify;
    opts.initial_backoff = Duration::from_secs_f64(a.retry_backoff);
    let err = if a.role == "provider" {
        let mut p = Provider::new(opts);
        p.dial_timeout = Duration::from_secs_f64(a.dial_timeout);
        tokio::select! {
            e = p.run() => e,
            () = shutdown_signal() => return Ok(()),
        }
    } else {
        let listener = tokio::net::TcpListener::bind(&a.socks5_listen)
            .await
            .map_err(|e| format!("listen {}: {e}", a.socks5_listen))?;
        let c = Consumer::new(opts);
        tokio::select! {
            e = c.run(listener) => e,
            () = shutdown_signal() => return Ok(()),
        }
    };
    Err(err.to_string())
}

fn main() -> ExitCode {
    let a = match parse_args(std::env::args().skip(1)) {
        Ok(a) => a,
        Err(e) => {
            if !e.is_empty() {
                eprintln!("httpbroker-rs: {e}");
            }
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    let level = match a.log_level.to_ascii_lowercase().as_str() {
        "error" => log::LevelFilter::Error,
        "warn" | "warning" => log::LevelFilter::Warn,
        "debug" => log::LevelFilter::Debug,
        "trace" => log::LevelFilter::Trace,
        _ => log::LevelFilter::Info,
    };
    let _ = log::set_logger(&StderrLogger);
    log::set_max_level(level);
    let rt = match tokio::runtime::Runtime::new() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("httpbroker-rs: {e}");
            return ExitCode::FAILURE;
        }
    };
    match rt.block_on(run(a)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            log::error!("{e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &str) -> Result<Args, String> {
        parse_args(s.split_whitespace().map(String::from))
    }

    #[test]
    fn parses_broker_flags() {
        let a = args("broker --listen 127.0.0.1:9 --status --batch --poll-timeout=5 --session-timeout 15").unwrap();
        assert_eq!(a.listen, "127.0.0.1:9");
        assert!(a.status && a.batch);
        assert_eq!((a.poll_timeout, a.session_timeout), (5.0, 15.0));
    }

    #[test]
    fn clients_need_url_and_endpoint() {
        assert!(args("consumer --endpoint e").is_err());
        assert!(args("provider --broker-url http://x --endpoint e").is_ok());
        assert!(args("nope").is_err());
        assert!(args("broker --tls-cert c").is_err());
        assert!(args("broker --poll-timeout 0").is_err());
    }

    #[test]
    fn listen_addresses() {
        assert_eq!(listen_addr(":8080").unwrap().to_string(), "0.0.0.0:8080");
        assert_eq!(listen_addr("[::1]:9").unwrap().to_string(), "[::1]:9");
    }
}
