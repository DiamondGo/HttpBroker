//! httpbroker-rs {consumer,provider,broker} ...

use std::net::SocketAddr;

use axum::serve::ListenerExt;
use std::process::ExitCode;
use std::time::Duration;

use httpbroker::{Broker, BrokerConfig, BrokerOptions, Consumer, Provider};
use pollmux::UploadPreference;
use pollmux::server::PollMode;

const USAGE: &str = "usage: httpbroker-rs {consumer,provider,broker} [flags]

common:
  -c, --config FILE        YAML config file in the Go programs' format (configs/*.yaml);
                           flags override it
  --token T                bearer token (default $HTTPBROKER_TOKEN); broker: require it
  --[no-]batch             clients: do not ask for streamed download; broker: batch polling only
  --log-level L            error, warn, info, debug or trace (default info)
consumer and provider:
  --broker-url URL         broker base URL, e.g. http://host:8080
  --endpoint NAME
  --[no-]insecure-skip-verify
  --retry-backoff SECS     initial reconnect backoff (default 1)
  --socks5-listen H:P      consumer: SOCKS5 listen address (default 127.0.0.1:1080)
  --dial-timeout SECS      provider: target dial timeout (default 10)
  --[no-]scrub-headers     provider: strip proxy headers from HTTP requests
broker:
  --listen H:P             default :8080
  --poll-timeout SECS      default 30
  --session-timeout SECS   default 60, at least 2x poll timeout
  --[no-]status            serve GET /status
  --redirect-url URL       answer unauthorized and unknown requests with 302 here
  --tls-cert FILE          serve HTTPS (with --tls-key)
  --tls-key FILE";

/// Command-line flags; None where a flag was not given, so the config file
/// or the default applies.
#[derive(Debug, Default)]
struct Flags {
    role: String,
    config: Option<String>,
    token: Option<String>,
    batch: Option<bool>,
    log_level: Option<String>,
    broker_url: Option<String>,
    endpoint: Option<String>,
    insecure_skip_verify: Option<bool>,
    retry_backoff: Option<f64>,
    socks5_listen: Option<String>,
    dial_timeout: Option<f64>,
    scrub_headers: Option<bool>,
    listen: Option<String>,
    poll_timeout: Option<f64>,
    session_timeout: Option<f64>,
    status: Option<bool>,
    redirect_url: Option<String>,
    tls_cert: Option<String>,
    tls_key: Option<String>,
}

/// The settings a program runs with: flags, then the config file, then the
/// defaults.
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
    scrub_headers: bool,
    listen: String,
    poll_timeout: f64,
    session_timeout: f64,
    status: bool,
    redirect_url: String,
    tls_cert: Option<String>,
    tls_key: Option<String>,
    /// pollmux tuning from the config file: broker, then client keys.
    /// Zero means pollmux's default.
    coalesce_window: f64,
    poll_buffer_size: usize,
    max_send_bytes: usize,
    high_water_warn: usize,
    enable_websocket: bool,
    enable_resume: bool,
    resume_grace: f64,
    poll_interval: f64,
    poll_grace: f64,
    upload_stream_preference: UploadPreference,
    upload_probe_timeout: f64,
    prefer_websocket: bool,
    prefer_resume: bool,
}

fn parse_flags(argv: impl IntoIterator<Item = String>) -> Result<Flags, String> {
    let mut a = Flags::default();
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
            "c" | "config" => a.config = Some(value()?),
            "token" => a.token = Some(value()?),
            "batch" => a.batch = Some(true),
            "no-batch" => a.batch = Some(false),
            "log-level" => a.log_level = Some(value()?),
            "broker-url" => a.broker_url = Some(value()?),
            "endpoint" => a.endpoint = Some(value()?),
            "insecure-skip-verify" => a.insecure_skip_verify = Some(true),
            "no-insecure-skip-verify" => a.insecure_skip_verify = Some(false),
            "retry-backoff" => a.retry_backoff = Some(secs(value()?)?),
            "socks5-listen" => a.socks5_listen = Some(value()?),
            "dial-timeout" => a.dial_timeout = Some(secs(value()?)?),
            "scrub-headers" => a.scrub_headers = Some(true),
            "no-scrub-headers" => a.scrub_headers = Some(false),
            "listen" => a.listen = Some(value()?),
            "poll-timeout" => a.poll_timeout = Some(secs(value()?)?),
            "session-timeout" => a.session_timeout = Some(secs(value()?)?),
            "status" => a.status = Some(true),
            "no-status" => a.status = Some(false),
            "redirect-url" => a.redirect_url = Some(value()?),
            "tls-cert" => a.tls_cert = Some(value()?),
            "tls-key" => a.tls_key = Some(value()?),
            _ => return Err(format!("unknown flag {name}")),
        }
    }
    match a.role.as_str() {
        "broker" | "consumer" | "provider" => Ok(a),
        "" => Err("missing role".into()),
        r => Err(format!("unknown role {r:?}")),
    }
}

/// A flag if given, else the config file's value unless it is empty (which
/// a missing key reads as), else the default.
fn pick(flag: Option<String>, file: &str, default: &str) -> String {
    flag.unwrap_or_else(|| if file.is_empty() { default } else { file }.to_string())
}

fn pick_secs(flag: Option<f64>, file: f64, default: f64) -> f64 {
    flag.or_else(|| (file > 0.0).then_some(file)).unwrap_or(default)
}

/// Messages about the config file, logged once logging is set up.
type Notes = Vec<(log::Level, String)>;

fn resolve(f: Flags, cfg: &httpbroker::config::Config, notes: &mut Notes) -> Result<Args, String> {
    let env_token = std::env::var("HTTPBROKER_TOKEN").ok().filter(|t| !t.is_empty());
    let log_level = match f.log_level {
        Some(l) => l,
        None => httpbroker::config::log_level(cfg.str("logging.level"))?.to_string(),
    };
    let mut a = Args { role: f.role.clone(), log_level, ..Args::default() };
    if f.role == "broker" {
        let tls_on = cfg.bool("server.tls.enabled");
        let from_file = |k: &str| if tls_on { cfg.str(k) } else { "" };
        a.tls_cert = Some(pick(f.tls_cert, from_file("server.tls.cert_file"), "")).filter(|s| !s.is_empty());
        a.tls_key = Some(pick(f.tls_key, from_file("server.tls.key_file"), "")).filter(|s| !s.is_empty());
        if tls_on && (a.tls_cert.is_none() || a.tls_key.is_none()) {
            return Err("TLS is enabled but tls.cert_file/tls.key_file are not both set".into());
        }
        if a.tls_cert.is_some() != a.tls_key.is_some() {
            return Err("--tls-cert and --tls-key go together".into());
        }
        a.listen = pick(f.listen, cfg.str("server.listen"), ":8080");
        a.poll_timeout = pick_secs(f.poll_timeout, cfg.seconds("tunnel.poll_timeout"), 30.0);
        a.session_timeout = pick_secs(f.session_timeout, cfg.seconds("tunnel.session_timeout"), 60.0);
        a.status = f.status.unwrap_or(cfg.bool("server.status_endpoint_enabled"));
        a.batch = f.batch.unwrap_or(cfg.poll_mode("tunnel.poll_mode")? == "batch");
        let redirect = if cfg.bool("server.unauthorized_redirect.enabled") {
            cfg.str("server.unauthorized_redirect.url")
        } else {
            ""
        };
        a.redirect_url = pick(f.redirect_url, redirect, "");
        let token = if cfg.bool("auth.enabled") { cfg.str("auth.token") } else { "" };
        if cfg.bool("auth.enabled") && token.is_empty() {
            notes.push((log::Level::Warn, "auth enabled but no token configured; authentication is off".into()));
        }
        a.token = Some(pick(f.token, token, env_token.as_deref().unwrap_or(""))).filter(|s| !s.is_empty());
        a.coalesce_window = cfg.seconds("tunnel.coalesce_window").max(0.0);
        a.poll_buffer_size = cfg.int("tunnel.poll_buffer_size").max(0) as usize;
        a.max_send_bytes = cfg.int("tunnel.max_send_bytes").max(0) as usize;
        a.high_water_warn = cfg.int("tunnel.high_water_warn").max(0) as usize;
        a.enable_websocket = cfg.bool("tunnel.enable_websocket");
        a.enable_resume = cfg.bool("tunnel.enable_resume");
        a.resume_grace = cfg.seconds("tunnel.resume_grace");
        if a.resume_grace < 0.0 {
            return Err(format!(
                "tunnel.resume_grace={}s must not be negative (omit it or set 0 for the default)",
                a.resume_grace
            ));
        }
        return Ok(a);
    }
    a.broker_url = Some(pick(f.broker_url, cfg.str("broker.url"), "")).filter(|s| !s.is_empty());
    a.endpoint = Some(pick(f.endpoint, cfg.str("broker.endpoint"), "")).filter(|s| !s.is_empty());
    if a.broker_url.is_none() || a.endpoint.is_none() {
        return Err(format!("{} needs --broker-url and --endpoint (or broker.url and broker.endpoint)", f.role));
    }
    a.token =
        Some(pick(f.token, cfg.str("broker.auth_token"), env_token.as_deref().unwrap_or(""))).filter(|s| !s.is_empty());
    a.insecure_skip_verify = f.insecure_skip_verify.unwrap_or(cfg.bool("broker.insecure_skip_verify"));
    a.batch = f.batch.unwrap_or(cfg.poll_mode("transport.poll_mode")? == "batch");
    a.retry_backoff = pick_secs(f.retry_backoff, cfg.seconds("transport.retry_backoff"), 1.0);
    a.socks5_listen = pick(f.socks5_listen, cfg.str("socks5.listen"), "127.0.0.1:1080");
    a.dial_timeout = pick_secs(f.dial_timeout, cfg.seconds("provider.dial_timeout"), 10.0);
    a.scrub_headers = f.scrub_headers.unwrap_or(cfg.bool("provider.scrub_headers"));
    a.poll_interval = pick_secs(None, cfg.seconds("transport.poll_interval"), 0.05);
    a.coalesce_window = cfg.seconds("transport.coalesce_window").max(0.0);
    a.poll_grace = cfg.seconds("transport.poll_grace").max(0.0);
    a.upload_stream_preference = cfg.str("transport.upload_stream_preference").parse().map_err(|_| {
        format!(
            "transport.upload_stream_preference must be \"\", \"stream\" or \"batch\", got {:?}",
            cfg.str("transport.upload_stream_preference")
        )
    })?;
    a.upload_probe_timeout = cfg.seconds("transport.upload_probe_timeout").max(0.0);
    a.prefer_websocket = cfg.bool("transport.prefer_websocket");
    a.prefer_resume = cfg.bool("transport.prefer_resume");
    Ok(a)
}

fn parse_args(argv: impl IntoIterator<Item = String>) -> Result<(Args, Notes), String> {
    let f = parse_flags(argv)?;
    let mut notes = Notes::new();
    let cfg = match &f.config {
        Some(path) => {
            let cfg = httpbroker::config::load(path, &f.role)?;
            if !cfg.unknown.is_empty() {
                notes.push((
                    log::Level::Warn,
                    format!("config {path}: unknown keys ignored: {}", cfg.unknown.join(", ")),
                ));
            }
            let ignored = cfg.ignored();
            if !ignored.is_empty() {
                notes.push((
                    log::Level::Info,
                    format!("config {path}: not supported by the Rust implementation, ignored: {}", ignored.join(", ")),
                ));
            }
            cfg
        }
        None => httpbroker::config::Config::empty(&f.role),
    };
    let a = resolve(f, &cfg, &mut notes)?;
    Ok((a, notes))
}

/// `:8080` listens on all interfaces, like Go's net.Listen; host names are
/// resolved.
async fn listen_addr(s: &str) -> Result<SocketAddr, String> {
    let full = if s.starts_with(':') { format!("0.0.0.0{s}") } else { s.to_string() };
    let mut addrs = tokio::net::lookup_host(&full).await.map_err(|e| format!("bad listen address {s:?}: {e}"))?;
    addrs.next().ok_or_else(|| format!("bad listen address {s:?}: no addresses"))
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
    let addr = listen_addr(&a.listen).await?;
    let broker = Broker::new(BrokerConfig {
        poll_mode: if a.batch { PollMode::Batch } else { PollMode::Stream },
        poll_timeout: Duration::from_secs_f64(a.poll_timeout),
        session_timeout: Duration::from_secs_f64(a.session_timeout),
        auth_token: a.token,
        status_endpoint: a.status,
        redirect_url: a.redirect_url,
        tls: a.tls_cert.is_some(),
        coalesce_window: Duration::from_secs_f64(a.coalesce_window),
        poll_buffer_bytes: a.poll_buffer_size,
        max_send_bytes: a.max_send_bytes,
        high_water_warn: a.high_water_warn,
        enable_websocket: a.enable_websocket,
        enable_resume: a.enable_resume,
        resume_grace: Duration::from_secs_f64(a.resume_grace),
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
        let acceptor = axum_server::tls_rustls::RustlsAcceptor::new(tls).acceptor(axum_server::accept::NoDelayAcceptor);
        axum_server::bind(addr)
            .acceptor(acceptor)
            .handle(handle)
            .serve(router.into_make_service())
            .await
            .map_err(|e| e.to_string())?;
    } else {
        let listener = tokio::net::TcpListener::bind(addr).await.map_err(|e| format!("listen {addr}: {e}"))?;
        log::info!("broker listening on http://{}", listener.local_addr().map_err(|e| e.to_string())?);
        // As Go's net/http does: with Nagle on, each flushed WebSocket message
        // or stream frame can wait out the peer's delayed ACK.
        let listener = listener.tap_io(|tcp| {
            let _ = tcp.set_nodelay(true);
        });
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
    opts.poll_interval = Duration::from_secs_f64(a.poll_interval);
    opts.coalesce_window = Duration::from_secs_f64(a.coalesce_window);
    opts.poll_grace = Duration::from_secs_f64(a.poll_grace);
    opts.upload_stream_preference = a.upload_stream_preference;
    opts.upload_probe_timeout = Duration::from_secs_f64(a.upload_probe_timeout);
    opts.prefer_websocket = a.prefer_websocket;
    opts.prefer_resume = a.prefer_resume;
    log::info!(
        "{} for endpoint {:?} via {}, {} poll mode, upload {:?}, websocket {}, resume {}",
        a.role,
        opts.endpoint,
        opts.broker_url,
        if a.batch { "batch" } else { "stream" },
        a.upload_stream_preference,
        a.prefer_websocket,
        a.prefer_resume
    );
    let err = if a.role == "provider" {
        let mut p = Provider::new(opts);
        p.dial_timeout = Duration::from_secs_f64(a.dial_timeout);
        p.scrub_headers = a.scrub_headers;
        tokio::select! {
            e = p.run() => e,
            () = shutdown_signal() => return Ok(()),
        }
    } else {
        let listener = tokio::net::TcpListener::bind(listen_addr(&a.socks5_listen).await?)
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
    let (a, notes) = match parse_args(std::env::args().skip(1)) {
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
    for (l, msg) in notes {
        log::log!(l, "{msg}");
    }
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
        parse_args(s.split_whitespace().map(String::from)).map(|(a, _)| a)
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

    fn write_config(name: &str, body: &str) -> String {
        let path = std::env::temp_dir().join(format!("httpbroker-rs-test-{}-{name}.yaml", std::process::id()));
        std::fs::write(&path, body).unwrap();
        path.to_string_lossy().into_owned()
    }

    #[test]
    fn broker_config_file_then_flags() {
        let path = write_config(
            "broker",
            "server:\n  listen: \"127.0.0.1:47913\"\n  status_endpoint_enabled: true\n  unauthorized_redirect:\n    enabled: true\n    url: www.gov.cn\ntunnel:\n  poll_timeout: 45s\n  session_timeout: 2m\n  enable_resume: true\nauth:\n  enabled: true\n  token: tok\n",
        );
        let (a, notes) = parse_args(["broker", "-c", &path].map(String::from)).unwrap();
        assert_eq!(a.listen, "127.0.0.1:47913");
        assert!(a.status && !a.batch);
        assert_eq!((a.poll_timeout, a.session_timeout), (45.0, 120.0));
        assert_eq!(a.redirect_url, "www.gov.cn");
        assert_eq!(a.token.as_deref(), Some("tok"));
        assert!(a.enable_resume && !a.enable_websocket);
        assert!(notes.is_empty(), "{notes:?}");
        let a = args(&format!("broker --config={path} --listen :9 --poll-timeout 5 --token t2")).unwrap();
        assert_eq!((a.listen.as_str(), a.poll_timeout, a.token.as_deref()), (":9", 5.0, Some("t2")));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn client_config_file() {
        let path = write_config(
            "consumer",
            "broker:\n  url: https://b.example/access\n  endpoint: theft\n  auth_token: tok\nsocks5:\n  listen: \":3128\"\ntransport:\n  retry_backoff: 5s\n  poll_mode: batch\n",
        );
        let a = args(&format!("consumer -c {path}")).unwrap();
        assert_eq!(a.broker_url.as_deref(), Some("https://b.example/access"));
        assert_eq!(a.endpoint.as_deref(), Some("theft"));
        assert_eq!((a.socks5_listen.as_str(), a.retry_backoff, a.batch), (":3128", 5.0, true));
        assert_eq!(a.token.as_deref(), Some("tok"));
        assert!(
            args(&format!("provider -c {path} --endpoint other")).is_ok_and(|a| a.endpoint.as_deref() == Some("other"))
        );
        std::fs::remove_file(path).unwrap();
        assert!(args("consumer -c /nonexistent/x.yaml").is_err());
    }

    #[tokio::test]
    async fn listen_addresses() {
        assert_eq!(listen_addr(":8080").await.unwrap().to_string(), "0.0.0.0:8080");
        assert_eq!(listen_addr("[::1]:9").await.unwrap().to_string(), "[::1]:9");
        assert!(listen_addr("localhost:1080").await.unwrap().ip().is_loopback());
        assert!(listen_addr("1080").await.is_err());
    }

    #[test]
    fn flags_override_config_booleans() {
        let path = write_config("bools", "server:\n  status_endpoint_enabled: true\ntunnel:\n  poll_mode: batch\n");
        let a = args(&format!("broker -c {path}")).unwrap();
        assert!(a.status && a.batch);
        let a = args(&format!("broker -c {path} --no-status --no-batch")).unwrap();
        assert!(!a.status && !a.batch);
        std::fs::remove_file(path).unwrap();
    }
}
