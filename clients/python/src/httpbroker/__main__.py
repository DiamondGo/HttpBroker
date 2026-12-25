"""python -m httpbroker {consumer,provider} ..."""

from __future__ import annotations

import argparse
import asyncio
import logging
import os

from .consumer import Consumer
from .provider import Provider
from .relay import BrokerOptions


def main() -> None:
    p = argparse.ArgumentParser(prog="httpbroker")
    p.add_argument("role", choices=["consumer", "provider"])
    p.add_argument("--broker-url", required=True)
    p.add_argument("--endpoint", required=True)
    p.add_argument("--token", default=os.environ.get("HTTPBROKER_TOKEN"),
                   help="bearer token (default $HTTPBROKER_TOKEN)")
    p.add_argument("--batch", action="store_true", help="do not ask for streamed download")
    p.add_argument("--insecure-skip-verify", action="store_true")
    p.add_argument("--retry-backoff", type=float, default=1.0, help="initial reconnect backoff, seconds")
    p.add_argument("--socks5-listen", default="127.0.0.1:1080", help="consumer: SOCKS5 listen host:port")
    p.add_argument("--dial-timeout", type=float, default=10.0, help="provider: target dial timeout, seconds")
    p.add_argument("--log-level", default="info")
    a = p.parse_args()
    logging.basicConfig(level=a.log_level.upper(), format="%(asctime)s %(levelname)s %(name)s: %(message)s")

    opts = BrokerOptions(
        broker_url=a.broker_url,
        endpoint=a.endpoint,
        auth_token=a.token,
        prefer_stream=not a.batch,
        verify=not a.insecure_skip_verify,
        initial_backoff=a.retry_backoff,
    )
    if a.role == "provider":
        app = Provider(opts, dial_timeout=a.dial_timeout)
    else:
        host, _, port = a.socks5_listen.rpartition(":")
        app = Consumer(opts, listen_host=host.strip("[]") or "0.0.0.0", listen_port=int(port))
    try:
        asyncio.run(app.run())
    except KeyboardInterrupt:
        pass


if __name__ == "__main__":
    main()
