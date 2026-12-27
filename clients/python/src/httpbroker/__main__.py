"""python -m httpbroker {consumer,provider,broker} ..."""

from __future__ import annotations

import argparse
import asyncio
import logging
import os
import ssl

import pollmux

from . import config
from .consumer import Consumer
from .provider import Provider
from .relay import BrokerOptions

log = logging.getLogger("httpbroker")


def split_listen(addr: str) -> tuple[str, int]:
    host, _, port = addr.rpartition(":")
    return host.strip("[]") or "0.0.0.0", int(port)


def pick(flag, file, default):
    """A flag if given, else the config file's value unless it is the zero
    value (which a missing key reads as), else the default."""
    if flag is not None:
        return flag
    return default if file in ("", 0, False) else file


def pick_secs(flag, file: float, default: float) -> float:
    """pick for durations: a negative file value also means the default."""
    if flag is not None:
        return flag
    return file if file > 0 else default


def main() -> None:
    p = argparse.ArgumentParser(prog="httpbroker")
    p.add_argument("role", choices=["consumer", "provider", "broker"])
    p.add_argument("-c", "--config", help="YAML config file in the Go programs' format (configs/*.yaml); "
                   "flags override it")
    p.add_argument("--token", help="bearer token (default $HTTPBROKER_TOKEN); broker: require it")
    p.add_argument("--batch", action=argparse.BooleanOptionalAction,
                   help="clients: do not ask for streamed download; broker: offer batch polling only")
    p.add_argument("--log-level")
    c = p.add_argument_group("consumer and provider")
    c.add_argument("--broker-url")
    c.add_argument("--endpoint")
    c.add_argument("--insecure-skip-verify", action=argparse.BooleanOptionalAction)
    c.add_argument("--retry-backoff", type=float, help="initial reconnect backoff, seconds (default 1)")
    c.add_argument("--socks5-listen", help="consumer: SOCKS5 listen host:port (default 127.0.0.1:1080)")
    c.add_argument("--dial-timeout", type=float, help="provider: target dial timeout, seconds (default 10)")
    c.add_argument("--scrub-headers", action=argparse.BooleanOptionalAction,
                   help="provider: strip proxy headers from HTTP requests")
    b = p.add_argument_group("broker")
    b.add_argument("--listen", help="host:port to listen on (default :8080)")
    b.add_argument("--poll-timeout", type=float, help="long-poll timeout, seconds (default 30)")
    b.add_argument("--session-timeout", type=float,
                   help="idle session timeout, seconds, at least 2x poll timeout (default 60)")
    b.add_argument("--status", action=argparse.BooleanOptionalAction, help="serve GET /status")
    b.add_argument("--redirect-url", help="answer unauthorized and unknown requests with 302 here")
    b.add_argument("--tls-cert", help="serve HTTPS with this certificate (with --tls-key)")
    b.add_argument("--tls-key")
    a = p.parse_args()

    cfg: dict = {k: config.ZERO[t] for k, t in config.SCHEMA[a.role].items()}
    unknown: list[str] = []
    if a.config:
        try:
            cfg, unknown = config.load(a.config, a.role)
        except (OSError, config.ConfigError) as e:
            p.error(f"config {a.config}: {e}")
    try:
        level = config.log_level(pick(a.log_level, cfg["logging.level"], "info"))
    except config.ConfigError as e:
        p.error(str(e))
    logging.basicConfig(level=level.upper(), format="%(asctime)s %(levelname)s %(name)s: %(message)s")
    if unknown:
        log.warning("config %s: unknown keys ignored: %s", a.config, ", ".join(unknown))

    if a.role == "broker":
        app = _broker(p, a, cfg)
    else:
        try:
            batch = pick(a.batch, config.poll_mode(cfg, "transport.poll_mode") == "batch", False)
        except config.ConfigError as e:
            p.error(str(e))
        broker_url = pick(a.broker_url, cfg["broker.url"], "")
        endpoint = pick(a.endpoint, cfg["broker.endpoint"], "")
        if not broker_url or not endpoint:
            p.error(f"{a.role} needs --broker-url and --endpoint (or broker.url and broker.endpoint)")
        if a.retry_backoff is not None and a.retry_backoff <= 0:
            p.error("--retry-backoff must be positive")
        upload = cfg["transport.upload_stream_preference"]
        try:
            pollmux.parse_upload_preference(upload)
        except ValueError:
            p.error(f'transport.upload_stream_preference must be "", "stream" or "batch", got {upload!r}')
        opts = BrokerOptions(
            broker_url=broker_url,
            endpoint=endpoint,
            auth_token=pick(a.token, cfg["broker.auth_token"], os.environ.get("HTTPBROKER_TOKEN")),
            prefer_stream=not batch,
            verify=not pick(a.insecure_skip_verify, cfg["broker.insecure_skip_verify"], False),
            initial_backoff=pick_secs(a.retry_backoff, cfg["transport.retry_backoff"], 1.0),
            poll_interval=pick_secs(None, cfg["transport.poll_interval"], 0.05),
            coalesce_window=max(0.0, cfg["transport.coalesce_window"]),
            poll_grace=max(0.0, cfg["transport.poll_grace"]),
            upload_stream_preference=upload,
            upload_probe_timeout=max(0.0, cfg["transport.upload_probe_timeout"]),
            prefer_websocket=cfg["transport.prefer_websocket"],
            prefer_resume=cfg["transport.prefer_resume"],
        )
        log.info("%s for endpoint %r via %s, %s poll mode, upload %s, websocket %s, resume %s", a.role,
                 endpoint, broker_url, "batch" if batch else "stream", upload or "auto",
                 str(opts.prefer_websocket).lower(), str(opts.prefer_resume).lower())
        if a.role == "provider":
            app = Provider(
                opts,
                dial_timeout=pick_secs(a.dial_timeout, cfg["provider.dial_timeout"], 10.0),
                scrub_headers=pick(a.scrub_headers, cfg["provider.scrub_headers"], False),
            ).run()
        else:
            host, port = split_listen(pick(a.socks5_listen, cfg["socks5.listen"], "127.0.0.1:1080"))
            app = Consumer(opts, listen_host=host, listen_port=port).run()
    try:
        asyncio.run(app)
    except KeyboardInterrupt:
        pass


def _broker(p: argparse.ArgumentParser, a: argparse.Namespace, cfg: dict):
    from .broker import Broker, BrokerConfig, serve

    cert = pick(a.tls_cert, cfg["server.tls.cert_file"] if cfg["server.tls.enabled"] else "", "")
    key = pick(a.tls_key, cfg["server.tls.key_file"] if cfg["server.tls.enabled"] else "", "")
    if cfg["server.tls.enabled"] and not (cert and key):
        p.error("TLS is enabled but tls.cert_file/tls.key_file are not both set")
    if bool(cert) != bool(key):
        p.error("--tls-cert and --tls-key go together")
    ctx = None
    if cert:
        ctx = ssl.create_default_context(ssl.Purpose.CLIENT_AUTH)
        ctx.load_cert_chain(cert, key)
    redirect = cfg["server.unauthorized_redirect.url"] if cfg["server.unauthorized_redirect.enabled"] else ""
    token = cfg["auth.token"] if cfg["auth.enabled"] else ""
    if cfg["auth.enabled"] and not token:
        log.warning("auth enabled but no token configured; authentication is off")
    try:
        mode = config.poll_mode(cfg, "tunnel.poll_mode")
        if a.batch is not None:
            mode = "batch" if a.batch else "stream"
        if cfg["tunnel.resume_grace"] < 0:
            raise ValueError(f"tunnel.resume_grace={cfg['tunnel.resume_grace']}s must not be negative "
                             "(omit it or set 0 for the default)")
        broker = Broker(BrokerConfig(
            poll_mode=mode,
            poll_timeout=pick(a.poll_timeout, cfg["tunnel.poll_timeout"], 30.0),
            session_timeout=pick(a.session_timeout, cfg["tunnel.session_timeout"], 60.0),
            coalesce_window=max(0.0, cfg["tunnel.coalesce_window"]),
            poll_buffer_bytes=max(0, cfg["tunnel.poll_buffer_size"]),
            max_send_bytes=max(0, cfg["tunnel.max_send_bytes"]),
            high_water_warn=max(0, cfg["tunnel.high_water_warn"]),
            enable_websocket=cfg["tunnel.enable_websocket"],
            enable_resume=cfg["tunnel.enable_resume"],
            resume_grace=cfg["tunnel.resume_grace"],
            auth_token=pick(a.token, token, os.environ.get("HTTPBROKER_TOKEN") or ""),
            status_endpoint=pick(a.status, cfg["server.status_endpoint_enabled"], False),
            redirect_url=pick(a.redirect_url, redirect, ""),
        ))
    except ValueError as e:
        p.error(str(e))
    host, port = split_listen(pick(a.listen, cfg["server.listen"], ":8080"))
    return serve(broker, host, port, ctx)


if __name__ == "__main__":
    main()
