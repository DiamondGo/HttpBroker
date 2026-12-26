"""python -m httpbroker {consumer,provider,broker} ..."""

from __future__ import annotations

import argparse
import asyncio
import logging
import os
import ssl

from . import config
from .consumer import Consumer
from .provider import Provider
from .relay import BrokerOptions

log = logging.getLogger("httpbroker")


def split_listen(addr: str) -> tuple[str, int]:
    host, _, port = addr.rpartition(":")
    return host.strip("[]") or "0.0.0.0", int(port)


def first(*values):
    """The first value that is set: a flag, then the config file, then the default."""
    for v in values:
        if v not in (None, "", 0, 0.0):
            return v
    return values[-1]


def main() -> None:
    p = argparse.ArgumentParser(prog="httpbroker")
    p.add_argument("role", choices=["consumer", "provider", "broker"])
    p.add_argument("-c", "--config", help="YAML config file in the Go programs' format (configs/*.yaml); "
                   "flags override it")
    p.add_argument("--token", help="bearer token (default $HTTPBROKER_TOKEN); broker: require it")
    p.add_argument("--batch", action="store_true",
                   help="clients: do not ask for streamed download; broker: offer batch polling only")
    p.add_argument("--log-level")
    c = p.add_argument_group("consumer and provider")
    c.add_argument("--broker-url")
    c.add_argument("--endpoint")
    c.add_argument("--insecure-skip-verify", action="store_true")
    c.add_argument("--retry-backoff", type=float, help="initial reconnect backoff, seconds (default 1)")
    c.add_argument("--socks5-listen", help="consumer: SOCKS5 listen host:port (default 127.0.0.1:1080)")
    c.add_argument("--dial-timeout", type=float, help="provider: target dial timeout, seconds (default 10)")
    b = p.add_argument_group("broker")
    b.add_argument("--listen", help="host:port to listen on (default :8080)")
    b.add_argument("--poll-timeout", type=float, help="long-poll timeout, seconds (default 30)")
    b.add_argument("--session-timeout", type=float,
                   help="idle session timeout, seconds, at least 2x poll timeout (default 60)")
    b.add_argument("--status", action="store_true", help="serve GET /status")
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
        level = config.log_level(first(a.log_level, cfg["logging.level"], "info"))
    except config.ConfigError as e:
        p.error(str(e))
    logging.basicConfig(level=level.upper(), format="%(asctime)s %(levelname)s %(name)s: %(message)s")
    if unknown:
        log.warning("config %s: unknown keys ignored: %s", a.config, ", ".join(unknown))
    if ignored := config.ignored(cfg, a.role):
        log.info("config %s: not supported by the Python implementation, ignored: %s",
                 a.config, ", ".join(ignored))

    if a.role == "broker":
        app = _broker(p, a, cfg)
    else:
        try:
            batch = a.batch or config.poll_mode(cfg, "transport.poll_mode") == "batch"
        except config.ConfigError as e:
            p.error(str(e))
        broker_url = first(a.broker_url, cfg["broker.url"], "")
        endpoint = first(a.endpoint, cfg["broker.endpoint"], "")
        if not broker_url or not endpoint:
            p.error(f"{a.role} needs --broker-url and --endpoint (or broker.url and broker.endpoint)")
        opts = BrokerOptions(
            broker_url=broker_url,
            endpoint=endpoint,
            auth_token=first(a.token, cfg["broker.auth_token"], os.environ.get("HTTPBROKER_TOKEN"), None),
            prefer_stream=not batch,
            verify=not (a.insecure_skip_verify or cfg["broker.insecure_skip_verify"]),
            initial_backoff=first(a.retry_backoff, cfg["transport.retry_backoff"], 1.0),
        )
        if a.role == "provider":
            app = Provider(opts, dial_timeout=first(a.dial_timeout, cfg["provider.dial_timeout"], 10.0)).run()
        else:
            host, port = split_listen(first(a.socks5_listen, cfg["socks5.listen"], "127.0.0.1:1080"))
            app = Consumer(opts, listen_host=host, listen_port=port).run()
    try:
        asyncio.run(app)
    except KeyboardInterrupt:
        pass


def _broker(p: argparse.ArgumentParser, a: argparse.Namespace, cfg: dict):
    from .broker import Broker, BrokerConfig, serve

    cert = first(a.tls_cert, cfg["server.tls.cert_file"] if cfg["server.tls.enabled"] else "", "")
    key = first(a.tls_key, cfg["server.tls.key_file"] if cfg["server.tls.enabled"] else "", "")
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
        broker = Broker(BrokerConfig(
            poll_mode="batch" if a.batch else config.poll_mode(cfg, "tunnel.poll_mode"),
            poll_timeout=first(a.poll_timeout, cfg["tunnel.poll_timeout"], 30.0),
            session_timeout=first(a.session_timeout, cfg["tunnel.session_timeout"], 60.0),
            auth_token=first(a.token, token, os.environ.get("HTTPBROKER_TOKEN"), ""),
            status_endpoint=a.status or cfg["server.status_endpoint_enabled"],
            redirect_url=first(a.redirect_url, redirect, ""),
        ))
    except ValueError as e:
        p.error(str(e))
    host, port = split_listen(first(a.listen, cfg["server.listen"], ":8080"))
    return serve(broker, host, port, ctx)


if __name__ == "__main__":
    main()
