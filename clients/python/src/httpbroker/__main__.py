"""python -m httpbroker {consumer,provider,broker} ..."""

from __future__ import annotations

import argparse
import asyncio
import logging
import os
import ssl

from .consumer import Consumer
from .provider import Provider
from .relay import BrokerOptions


def split_listen(addr: str) -> tuple[str, int]:
    host, _, port = addr.rpartition(":")
    return host.strip("[]") or "0.0.0.0", int(port)


def main() -> None:
    p = argparse.ArgumentParser(prog="httpbroker")
    p.add_argument("role", choices=["consumer", "provider", "broker"])
    p.add_argument("--token", default=os.environ.get("HTTPBROKER_TOKEN"),
                   help="bearer token (default $HTTPBROKER_TOKEN); broker: require it")
    p.add_argument("--batch", action="store_true",
                   help="clients: do not ask for streamed download; broker: offer batch polling only")
    p.add_argument("--log-level", default="info")
    c = p.add_argument_group("consumer and provider")
    c.add_argument("--broker-url")
    c.add_argument("--endpoint")
    c.add_argument("--insecure-skip-verify", action="store_true")
    c.add_argument("--retry-backoff", type=float, default=1.0, help="initial reconnect backoff, seconds")
    c.add_argument("--socks5-listen", default="127.0.0.1:1080", help="consumer: SOCKS5 listen host:port")
    c.add_argument("--dial-timeout", type=float, default=10.0, help="provider: target dial timeout, seconds")
    b = p.add_argument_group("broker")
    b.add_argument("--listen", default=":8080", help="host:port to listen on")
    b.add_argument("--poll-timeout", type=float, default=30.0, help="long-poll timeout, seconds")
    b.add_argument("--session-timeout", type=float, default=60.0,
                   help="idle session timeout, seconds (at least 2x poll timeout)")
    b.add_argument("--status", action="store_true", help="serve GET /status")
    b.add_argument("--redirect-url", default="", help="answer unauthorized and unknown requests with 302 here")
    b.add_argument("--tls-cert", help="serve HTTPS with this certificate (with --tls-key)")
    b.add_argument("--tls-key")
    a = p.parse_args()
    logging.basicConfig(level=a.log_level.upper(), format="%(asctime)s %(levelname)s %(name)s: %(message)s")

    if a.role == "broker":
        app = _broker(p, a)
    else:
        if not a.broker_url or not a.endpoint:
            p.error(f"{a.role} needs --broker-url and --endpoint")
        opts = BrokerOptions(
            broker_url=a.broker_url,
            endpoint=a.endpoint,
            auth_token=a.token,
            prefer_stream=not a.batch,
            verify=not a.insecure_skip_verify,
            initial_backoff=a.retry_backoff,
        )
        if a.role == "provider":
            app = Provider(opts, dial_timeout=a.dial_timeout).run()
        else:
            host, port = split_listen(a.socks5_listen)
            app = Consumer(opts, listen_host=host, listen_port=port).run()
    try:
        asyncio.run(app)
    except KeyboardInterrupt:
        pass


def _broker(p: argparse.ArgumentParser, a: argparse.Namespace):
    from .broker import Broker, BrokerConfig, serve

    if bool(a.tls_cert) != bool(a.tls_key):
        p.error("--tls-cert and --tls-key go together")
    ctx = None
    if a.tls_cert:
        ctx = ssl.create_default_context(ssl.Purpose.CLIENT_AUTH)
        ctx.load_cert_chain(a.tls_cert, a.tls_key)
    try:
        broker = Broker(BrokerConfig(
            poll_mode="batch" if a.batch else "stream",
            poll_timeout=a.poll_timeout,
            session_timeout=a.session_timeout,
            auth_token=a.token or "",
            status_endpoint=a.status,
            redirect_url=a.redirect_url,
        ))
    except ValueError as e:
        p.error(str(e))
    host, port = split_listen(a.listen)
    return serve(broker, host, port, ctx)


if __name__ == "__main__":
    main()
