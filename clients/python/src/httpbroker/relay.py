"""Shared pieces of the Python consumer and provider."""

from __future__ import annotations

import asyncio
import contextlib
import logging
import time
from dataclasses import dataclass, field
from typing import Awaitable, Callable

import pollmux

log = logging.getLogger("httpbroker")

COPY_CHUNK = 64 << 10

# How often a provider refused because its endpoint has another provider
# (409) asks again, without backing off further: it stands by to take over.
CONFLICT_RETRY = 5.0


async def pump(stream: pollmux.Stream, reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
    """Relay a yamux stream and a TCP connection until both directions end.

    Each direction half-closes its destination when its source ends
    (docs/PROTOCOL.md §6.5); an error in either aborts both.
    """

    async def stream_to_tcp():
        while chunk := await stream.read(COPY_CHUNK):
            writer.write(chunk)
            await writer.drain()
        if writer.can_write_eof():
            writer.write_eof()

    async def tcp_to_stream():
        while chunk := await reader.read(COPY_CHUNK):
            await stream.write(chunk)
        await stream.close()

    tasks = [asyncio.create_task(stream_to_tcp()), asyncio.create_task(tcp_to_stream())]
    try:
        done, _ = await asyncio.wait(tasks, return_when=asyncio.FIRST_EXCEPTION)
        for t in done:
            if t.exception() is not None:
                raise t.exception()
    except Exception as e:
        log.debug("relay ended with error: %s", e)
        for t in tasks:
            t.cancel()
        with contextlib.suppress(Exception):
            await stream.reset()
    finally:
        await asyncio.gather(*tasks, return_exceptions=True)
        writer.close()
        with contextlib.suppress(Exception):
            await writer.wait_closed()


@dataclass
class BrokerOptions:
    broker_url: str
    endpoint: str
    auth_token: str | None = None
    prefer_stream: bool = True
    verify: bool = True
    initial_backoff: float = 1.0
    max_backoff: float = 180.0
    extra_meta: dict[str, str] = field(default_factory=dict)


async def reconnect_loop(
    connect: Callable[[], Awaitable[pollmux.Conn]],
    serve: Callable[[pollmux.Conn], Awaitable[None]],
    opts: BrokerOptions,
) -> None:
    """Connect, serve, and reconnect, following pollmux-spec §19.

    A transport failure backs off (doubling up to max_backoff, reset once a
    connection has stayed up 5 s); a session the far side ended while the
    transport was healthy is retried after 0.5 s. A protocol version error
    stops the loop. A provider refused with 409 retries every 5 s.
    """
    backoff = opts.initial_backoff
    while True:
        started = time.monotonic()
        try:
            conn = await connect()
        except pollmux.ProtocolVersionError:
            raise
        except pollmux.ConnectError as e:
            if e.status != 409:
                log.warning("connect to broker failed: %s; retrying in %.1fs", e, backoff)
                await asyncio.sleep(backoff)
                backoff = min(backoff * 2, opts.max_backoff)
                continue
            log.warning("endpoint %r already has another provider; standing by, retrying in %.0fs",
                        opts.endpoint, CONFLICT_RETRY)
            await asyncio.sleep(CONFLICT_RETRY)
            continue
        except Exception as e:
            log.warning("connect to broker failed: %s; retrying in %.1fs", e, backoff)
            await asyncio.sleep(backoff)
            backoff = min(backoff * 2, opts.max_backoff)
            continue
        try:
            await serve(conn)
        finally:
            await conn.close()
        if time.monotonic() - started >= 5:
            backoff = opts.initial_backoff
        if conn.transport_failed.is_set():
            log.warning("broker transport failed; reconnecting in %.1fs", backoff)
            await asyncio.sleep(backoff)
            backoff = min(backoff * 2, opts.max_backoff)
        else:
            log.info("broker ended the session; reconnecting")
            await asyncio.sleep(0.5)
