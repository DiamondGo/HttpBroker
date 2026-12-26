"""HttpBroker consumer: a local SOCKS5 server tunnelling through the broker."""

from __future__ import annotations

import asyncio
import contextlib
import ipaddress
import logging
import struct

import pollmux

from . import tunnelproto
from .relay import BrokerOptions, pump, reconnect_loop

log = logging.getLogger("httpbroker.consumer")

SOCKS_VERSION = 5
CMD_CONNECT = 1
ATYP_IPV4 = 1
ATYP_DOMAIN = 3
ATYP_IPV6 = 4
REP_SUCCESS = 0
REP_GENERAL_FAILURE = 1
REP_COMMAND_NOT_SUPPORTED = 7
REP_ADDRESS_NOT_SUPPORTED = 8


def socks_reply(rep: int) -> bytes:
    return struct.pack(">BBBB4sH", SOCKS_VERSION, rep, 0, ATYP_IPV4, bytes(4), 0)


async def socks_handshake(reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> str | None:
    """Run a no-auth SOCKS5 CONNECT handshake and return the target, or None."""
    ver, nmethods = await reader.readexactly(2)
    methods = await reader.readexactly(nmethods)
    if ver != SOCKS_VERSION or 0 not in methods:
        writer.write(bytes([SOCKS_VERSION, 0xFF]))
        return None
    writer.write(bytes([SOCKS_VERSION, 0]))
    ver, cmd, _, atyp = await reader.readexactly(4)
    if atyp == ATYP_IPV4:
        host = str(ipaddress.IPv4Address(await reader.readexactly(4)))
    elif atyp == ATYP_IPV6:
        host = str(ipaddress.IPv6Address(await reader.readexactly(16)))
    elif atyp == ATYP_DOMAIN:
        n = (await reader.readexactly(1))[0]
        host = (await reader.readexactly(n)).decode()
    else:
        writer.write(socks_reply(REP_ADDRESS_NOT_SUPPORTED))
        return None
    (port,) = struct.unpack(">H", await reader.readexactly(2))
    if cmd != CMD_CONNECT:
        writer.write(socks_reply(REP_COMMAND_NOT_SUPPORTED))
        return None
    return tunnelproto.join_host_port(host, port)


class Consumer:
    def __init__(self, opts: BrokerOptions, listen_host: str = "127.0.0.1", listen_port: int = 1080) -> None:
        self.opts = opts
        self.listen_host = listen_host
        self.listen_port = listen_port
        self._session: pollmux.Session | None = None
        self._session_ready = asyncio.Event()
        self.server: asyncio.Server | None = None

    async def _connect(self) -> pollmux.Conn:
        o = self.opts
        log.info("connecting to broker %s as consumer for %r", o.broker_url, o.endpoint)
        return await pollmux.Connector(
            o.broker_url,
            auth_token=o.auth_token,
            meta={**o.extra_meta, **tunnelproto.meta(tunnelproto.ROLE_CONSUMER, o.endpoint)},
            prefer_stream=o.prefer_stream,
            verify=o.verify,
        ).connect()

    async def _serve(self, conn: pollmux.Conn) -> None:
        # The consumer opens streams towards the broker (§4).
        sess = pollmux.client_session(conn)
        self._session = sess
        self._session_ready.set()
        log.info("yamux session established, serving SOCKS5 for %r", self.opts.endpoint)
        try:
            await sess.wait_closed()
        finally:
            self._session_ready.clear()
            self._session = None
            await sess.close()

    async def open(self, target: str) -> pollmux.Stream:
        """Open a tunnel stream to target, waiting for a broker session."""
        header = tunnelproto.encode_target(target)
        while True:
            await self._session_ready.wait()
            sess = self._session
            try:
                st = await sess.open_stream()
            except pollmux.SessionClosed:
                await asyncio.sleep(0.1)
                continue
            await st.write(header)
            return st

    async def _handle_socks(self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        try:
            target = await socks_handshake(reader, writer)
            if target is None:
                writer.close()
                return
            try:
                st = await self.open(target)
            except Exception as e:
                log.error("failed to open tunnel stream to %s: %s", target, e)
                writer.write(socks_reply(REP_GENERAL_FAILURE))
                writer.close()
                return
            # Success is reported before the provider dials (§6.2).
            writer.write(socks_reply(REP_SUCCESS))
            await writer.drain()
            log.debug("opened tunnel stream to %s", target)
        except (asyncio.IncompleteReadError, ConnectionError, tunnelproto.TargetTooLong) as e:
            log.debug("SOCKS5 handshake failed: %s", e)
            writer.close()
            return
        await pump(st, reader, writer)

    async def run(self) -> None:
        self.server = await asyncio.start_server(self._handle_socks, self.listen_host, self.listen_port)
        log.info("SOCKS5 listener on %s", ", ".join(str(s.getsockname()) for s in self.server.sockets))
        async with self.server:
            await reconnect_loop(self._connect, self._serve, self.opts)
