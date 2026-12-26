"""HttpBroker provider: dials targets on behalf of consumers (docs/PROTOCOL.md)."""

from __future__ import annotations

import asyncio
import contextlib
import logging

import pollmux

from . import tunnelproto
from .relay import BrokerOptions, pump, reconnect_loop

log = logging.getLogger("httpbroker.provider")


class Provider:
    def __init__(self, opts: BrokerOptions, dial_timeout: float = 10.0) -> None:
        self.opts = opts
        self.dial_timeout = dial_timeout
        self.provider_id = tunnelproto.new_provider_id()

    async def _connect(self) -> pollmux.Conn:
        o = self.opts
        log.info("connecting to broker %s as provider for %r", o.broker_url, o.endpoint)
        return await pollmux.Connector(
            o.broker_url,
            auth_token=o.auth_token,
            meta={**o.extra_meta, **tunnelproto.meta(tunnelproto.ROLE_PROVIDER, o.endpoint),
                  tunnelproto.META_PROVIDER_ID: self.provider_id},
            prefer_stream=o.prefer_stream,
            verify=o.verify,
        ).connect()

    async def _serve(self, conn: pollmux.Conn) -> None:
        # The broker opens streams towards the provider (§4).
        sess = pollmux.server_session(conn)
        log.info("connected to broker, accepting streams for %r", self.opts.endpoint)
        handlers: set[asyncio.Task] = set()
        try:
            while True:
                try:
                    st = await sess.accept_stream()
                except pollmux.SessionClosed:
                    return
                t = asyncio.create_task(self.handle(st))
                handlers.add(t)
                t.add_done_callback(handlers.discard)
        finally:
            for t in handlers:
                t.cancel()
            await sess.close()

    async def handle(self, st: pollmux.Stream) -> None:
        try:
            target = await tunnelproto.read_target(st)
        except Exception as e:
            log.error("failed to read target from stream: %s", e)
            await st.close()
            return
        try:
            host, port = tunnelproto.split_host_port(target)
            reader, writer = await asyncio.wait_for(
                asyncio.open_connection(host, port), self.dial_timeout
            )
        except Exception as e:
            # A failed dial ends the stream with no data (§6.4).
            log.error("failed to dial %s: %s", target, e)
            with contextlib.suppress(Exception):
                await st.close()
            return
        log.debug("handling stream to %s", target)
        await pump(st, reader, writer)

    async def run(self) -> None:
        await reconnect_loop(self._connect, self._serve, self.opts)
