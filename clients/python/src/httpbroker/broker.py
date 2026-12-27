"""HttpBroker broker: pairs consumers and providers by endpoint (docs/PROTOCOL.md)."""

from __future__ import annotations

import asyncio
import contextlib
import hmac
import logging
import ssl
import time
from dataclasses import dataclass
from typing import Any

import pollmux
from aiohttp import web
from pollmux.server import (
    DEFAULT_RESUME_GRACE,
    MAX_RESUME_GRACE,
    DisconnectReason,
    Hooks,
    Server,
    ServerConfig,
    ServerSession,
    StatusError,
)

from . import __version__, tunnelproto

log = logging.getLogger("httpbroker.broker")

MAX_ENDPOINTS = 1024
BROKEN_POLL_GRACE = 5.0
FAST_REAPER_INTERVAL = 2.0
# How long a resumable provider must have had nothing attached before a new
# stream towards it is logged at info as stalled; a healthy pure-batch
# provider is detached for a round trip plus its poll_interval after every
# idle poll, so this stays well above that.
PROVIDER_DETACHED_NOTICE = 5.0
COPY_CHUNK = 64 << 10


class EndpointLimit(Exception):
    pass


class DuplicateProvider(Exception):
    pass


class Endpoint:
    def __init__(self, name: str) -> None:
        self.name = name
        self.provider: ServerSession | None = None
        self.provider_yamux: pollmux.Session | None = None
        self.consumers: dict[str, ServerSession] = {}
        self.consumer_yamux: dict[str, pollmux.Session] = {}
        self.waiters = 0
        self._changed = asyncio.Event()
        # Provider sessions replaced by their own reconnect whose cleanup has
        # not run yet; that cleanup must not touch the endpoint.
        self.replaced: set[str] = set()

    def notify(self) -> None:
        self._changed.set()
        self._changed = asyncio.Event()

    def empty(self) -> bool:
        return (
            self.provider is None
            and not self.consumers
            and not self.consumer_yamux
            and self.waiters == 0
            and not self.replaced
        )


class Registry:
    """Which endpoint has a provider and which consumers are attached; a view
    derived from the pollmux session hooks."""

    def __init__(self) -> None:
        self.endpoints: dict[str, Endpoint] = {}

    def get_or_create(self, name: str) -> Endpoint:
        ep = self.endpoints.get(name)
        if ep is None:
            if len(self.endpoints) >= MAX_ENDPOINTS:
                raise EndpointLimit(f"endpoint limit of {MAX_ENDPOINTS} reached")
            ep = self.endpoints[name] = Endpoint(name)
        return ep

    def _delete_if_empty(self, ep: Endpoint) -> None:
        if ep.empty() and self.endpoints.get(ep.name) is ep:
            del self.endpoints[ep.name]

    def add_consumer(self, name: str, s: ServerSession) -> None:
        self.get_or_create(name).consumers[s.id] = s

    def provider_conflict(self, name: str, provider_id: str) -> bool:
        """Whether a provider declaring provider_id would be refused: the
        endpoint has a provider and it is not the same process reconnecting
        (§5.1)."""
        ep = self.endpoints.get(name)
        if ep is None or ep.provider is None:
            return False
        return not provider_id or ep.provider.meta.get(tunnelproto.META_PROVIDER_ID) != provider_id

    def set_provider(
        self, name: str, s: ServerSession, ys: pollmux.Session
    ) -> tuple[ServerSession, pollmux.Session] | None:
        """Register s as the endpoint's provider. A provider with the same
        provider_id is replaced and returned for the caller to close;
        consumers stay attached."""
        ep = self.get_or_create(name)
        replaced = None
        if ep.provider is not None:
            if self.provider_conflict(name, s.meta.get(tunnelproto.META_PROVIDER_ID, "")):
                raise DuplicateProvider(f"endpoint {name!r} already has a provider")
            replaced = (ep.provider, ep.provider_yamux)
            ep.replaced.add(ep.provider.id)
        ep.provider, ep.provider_yamux = s, ys
        ep.notify()
        return replaced

    def remove_provider(self, name: str, session_id: str) -> list[pollmux.Session]:
        """Clear the endpoint's provider if it is still session_id's, and
        return the consumer yamux sessions to close (§5.2)."""
        ep = self.endpoints.get(name)
        if ep is None:
            return []
        if session_id in ep.replaced:
            ep.replaced.discard(session_id)
            self._delete_if_empty(ep)
            return []
        if ep.provider is not None and ep.provider.id != session_id:
            return []
        ep.provider = ep.provider_yamux = None
        closing = list(ep.consumer_yamux.values())
        ep.consumer_yamux.clear()
        ep.consumers.clear()
        self._delete_if_empty(ep)
        ep.notify()
        return closing

    def forget(self, session_id: str, role: str, name: str) -> None:
        ep = self.endpoints.get(name)
        if ep is None:
            return
        if role == tunnelproto.ROLE_PROVIDER:
            if ep.provider is not None and ep.provider.id == session_id:
                ep.provider = ep.provider_yamux = None
        else:
            ep.consumers.pop(session_id, None)
        self._delete_if_empty(ep)

    def register_consumer_yamux(self, name: str, session_id: str, ys: pollmux.Session) -> None:
        ep = self.endpoints.get(name)
        if ep is not None:
            ep.consumer_yamux[session_id] = ys

    def unregister_consumer_yamux(self, name: str, session_id: str) -> None:
        ep = self.endpoints.get(name)
        if ep is not None:
            ep.consumer_yamux.pop(session_id, None)
            self._delete_if_empty(ep)

    async def wait_for_provider(self, name: str, consumer: pollmux.Session) -> pollmux.Session | None:
        """The endpoint's provider yamux session, waiting for one without a
        timeout (§5.3); None once the consumer's session has ended."""
        ep = self.endpoints.get(name)
        if ep is not None and ep.provider_yamux is not None:
            return ep.provider_yamux
        try:
            ep = self.get_or_create(name)
        except EndpointLimit:
            return None
        ep.waiters += 1
        gone = asyncio.ensure_future(consumer.wait_closed())
        try:
            while ep.provider_yamux is None:
                if consumer.closed:
                    return None
                changed = asyncio.ensure_future(ep._changed.wait())
                try:
                    await asyncio.wait({changed, gone}, return_when=asyncio.FIRST_COMPLETED)
                finally:
                    changed.cancel()
            return ep.provider_yamux
        finally:
            gone.cancel()
            ep.waiters -= 1
            self._delete_if_empty(ep)


async def _copy(src: pollmux.Stream, dst: pollmux.Stream) -> None:
    """Copy until src ends, then half-close dst (§6.5)."""
    while chunk := await src.read(COPY_CHUNK):
        await dst.write(chunk)
    await dst.close()


async def bridge(a: pollmux.Stream, b: pollmux.Stream) -> None:
    """Relay two yamux streams until both directions have ended; an error in
    either resets both."""
    tasks = [asyncio.create_task(_copy(a, b)), asyncio.create_task(_copy(b, a))]
    try:
        done, _ = await asyncio.wait(tasks, return_when=asyncio.FIRST_EXCEPTION)
        for t in done:
            if t.exception() is not None:
                raise t.exception()
    except Exception as e:
        log.debug("bridge ended with error: %s", e)
        for t in tasks:
            t.cancel()
        for st in (a, b):
            with contextlib.suppress(Exception):
                await st.reset()
    finally:
        await asyncio.gather(*tasks, return_exceptions=True)


@dataclass
class BrokerConfig:
    poll_mode: str = "stream"
    poll_timeout: float = 30.0
    session_timeout: float = 60.0
    # Zero means pollmux's default, for this and the sizes below.
    coalesce_window: float = 0.0
    poll_buffer_bytes: int = 0
    max_send_bytes: int = 0
    # Logs once when a session buffers this many bytes; 0 disables it.
    high_water_warn: int = 0
    enable_websocket: bool = False
    enable_resume: bool = False
    # Zero means pollmux's default (30 s); at most 5 min.
    resume_grace: float = 0.0
    auth_token: str = ""
    status_endpoint: bool = False
    redirect_url: str = ""
    version: str = f"py-{__version__}"


def build_redirect_url(configured: str, request: web.Request) -> str:
    """The Go broker's buildRedirectURL: a path or a full URL as is, a bare
    host prefixed with the request's scheme."""
    if not configured:
        return "/"
    if configured.startswith(("/", "http://", "https://")):
        return configured
    scheme = "https" if request.secure else "http"
    proto = request.headers.get("X-Forwarded-Proto", "").lower()
    if proto in ("http", "https"):
        scheme = proto
    return f"{scheme}://{configured}"


class Broker:
    def __init__(self, config: BrokerConfig | None = None) -> None:
        self.config = config or BrokerConfig()
        c = self.config
        if c.resume_grace > MAX_RESUME_GRACE:
            raise ValueError(
                f"tunnel.resume_grace={c.resume_grace}s exceeds the maximum of {MAX_RESUME_GRACE:.0f}s"
            )
        d = ServerConfig()
        self.resume_grace = c.resume_grace or DEFAULT_RESUME_GRACE
        pcfg = ServerConfig(
            poll_mode=c.poll_mode,
            poll_timeout=c.poll_timeout,
            session_timeout=c.session_timeout,
            coalesce_window=c.coalesce_window or d.coalesce_window,
            poll_buffer_bytes=c.poll_buffer_bytes or d.poll_buffer_bytes,
            max_send_bytes=c.max_send_bytes or d.max_send_bytes,
            high_water_warn=c.high_water_warn,
            enable_websocket=c.enable_websocket,
            enable_resume=c.enable_resume,
            resume_grace=self.resume_grace,
        )
        pcfg.check()
        self.registry = Registry()
        self.server = Server(
            pcfg,
            Hooks(
                authenticate=self._authenticate,
                on_connect=self._on_connect,
                on_poll_dropped=self._on_poll_dropped,
                on_disconnect=self._on_disconnect,
            ),
        )
        self._tasks: set[asyncio.Task] = set()
        self._broken_polls: dict[str, float] = {}
        self._reaper: asyncio.Task | None = None

    # ---- HTTP ----

    def app(self) -> web.Application:
        app = web.Application(middlewares=[self._auth_middleware])
        app.router.add_post("/tunnel/connect", self.server.connect_handler)
        app.router.add_post("/tunnel/{id}/poll", self.server.poll_handler)
        app.router.add_get("/tunnel/{id}/ws", self.server.websocket_handler)
        app.router.add_post("/tunnel/{id}/resume", self.server.resume_handler)
        app.router.add_delete("/tunnel/{id}", self.server.delete_handler)
        if self.config.status_endpoint:
            app.router.add_get("/status", self._status)
        app.on_startup.append(self._on_startup)
        app.on_cleanup.append(self._on_cleanup)
        return app

    async def _on_startup(self, _app: web.Application) -> None:
        self.server.start()
        self._reaper = asyncio.create_task(self._reap_loop(), name="httpbroker-reaper")

    async def _on_cleanup(self, _app: web.Application) -> None:
        if self._reaper is not None:
            self._reaper.cancel()
            with contextlib.suppress(asyncio.CancelledError):
                await self._reaper
        await self.server.stop()
        for t in list(self._tasks):
            t.cancel()
        await asyncio.gather(*self._tasks, return_exceptions=True)

    def _authorized(self, request: web.Request) -> bool:
        token = self.config.auth_token
        if not token:
            return True
        header = request.headers.get("Authorization", "")
        if not header.startswith("Bearer ") or not header[len("Bearer ") :]:
            return False
        return hmac.compare_digest(header[len("Bearer ") :].encode(), token.encode())

    @web.middleware
    async def _auth_middleware(self, request: web.Request, handler: Any) -> web.StreamResponse:
        redirect = self.config.redirect_url
        exc = request.match_info.http_exception
        if exc is not None:
            if isinstance(exc, web.HTTPNotFound) and redirect:
                raise web.HTTPFound(build_redirect_url(redirect, request))
            raise exc
        if request.path.startswith("/tunnel/") and not self._authorized(request):
            if redirect:
                raise web.HTTPFound(build_redirect_url(redirect, request))
            return web.Response(
                status=401, text='{"error":"unauthorized"}\n', content_type="text/plain", charset="utf-8"
            )
        return await handler(request)

    def _on_poll_dropped(self, s: ServerSession) -> None:
        # A resumable session's transport dropping is what resume is for;
        # pollmux's sweeper retires it once its grace runs out.
        if not s.closed and not s.resumable:
            self._broken_polls[s.id] = time.monotonic()

    def sweep_broken_polls(self) -> None:
        """§8: evict a session whose poll connection dropped and that has
        had nothing attached for BROKEN_POLL_GRACE."""
        now = time.monotonic()
        for sid, at in list(self._broken_polls.items()):
            if now - at < BROKEN_POLL_GRACE:
                continue
            del self._broken_polls[sid]
            s = self.server.get(sid)
            if s is None or s.closed or s.resumable:
                continue
            if self.server.close_if_idle(s, DisconnectReason.SERVER_CLOSE):
                log.info(
                    "evicted session %s (%s %r) whose poll connection dropped",
                    sid,
                    s.meta.get(tunnelproto.META_ROLE),
                    s.meta.get(tunnelproto.META_ENDPOINT),
                )

    async def _reap_loop(self) -> None:
        while True:
            await asyncio.sleep(FAST_REAPER_INTERVAL)
            self.sweep_broken_polls()

    async def _status(self, _request: web.Request) -> web.Response:
        now = asyncio.get_running_loop().time()
        endpoints = []
        for ep in sorted(self.registry.endpoints.values(), key=lambda e: e.name):
            deadline = ep.provider.resume_deadline if ep.provider is not None else None
            e: dict[str, Any] = {
                "name": ep.name,
                "has_provider": ep.provider is not None,
                "consumer_count": len(ep.consumers),
                "provider_resumable": ep.provider is not None and ep.provider.resumable,
                "provider_detached": deadline is not None,
                "resumable_consumer_count": sum(1 for c in ep.consumers.values() if c.resumable),
            }
            if deadline is not None:
                e["provider_resume_grace_left"] = go_duration_ms(max(0.0, deadline - now))
            endpoints.append(e)
        sessions = self.server.sessions()
        resumable = [s for s in sessions if s.resumable]
        return web.json_response(
            {
                "version": self.config.version,
                "endpoints": endpoints,
                "total_sessions": len(sessions),
                "resumable_sessions": len(resumable),
                "detached_resumable_sessions": sum(1 for s in resumable if s.resume_deadline is not None),
            }
        )

    # ---- pollmux hooks ----

    async def _authenticate(self, _request: web.Request, req: dict[str, Any]) -> None:
        meta = req.get("meta") or {}
        try:
            role, endpoint = tunnelproto.validate_meta(meta)
        except ValueError as e:
            raise StatusError(400, str(e)) from None
        if role == tunnelproto.ROLE_PROVIDER and self.registry.provider_conflict(
            endpoint, meta.get(tunnelproto.META_PROVIDER_ID, "")
        ):
            raise StatusError(409, f"endpoint {endpoint!r} already has a provider")

    def _spawn(self, coro) -> None:
        t = asyncio.create_task(coro)
        self._tasks.add(t)
        t.add_done_callback(self._tasks.discard)

    async def _on_connect(self, s: ServerSession, meta: dict[str, str]) -> None:
        role, endpoint = meta[tunnelproto.META_ROLE], meta[tunnelproto.META_ENDPOINT]
        if role == tunnelproto.ROLE_PROVIDER:
            self._spawn(self._handle_provider(s, endpoint))
        else:
            self.registry.add_consumer(endpoint, s)
            self._spawn(self._handle_consumer(s, endpoint))
        if s.websocket:
            transport = "websocket"
        else:
            mode = lambda streamed: "stream" if streamed else "batch"  # noqa: E731
            transport = f"download {mode(s.stream_download)} upload {mode(s.stream_upload)}"
        log.info(
            "session created %s role=%s endpoint=%r transport=%s resumable=%s",
            s.id, role, endpoint, transport, str(s.resumable).lower(),
        )

    def _on_disconnect(self, s: ServerSession, reason: DisconnectReason) -> None:
        role, endpoint = s.meta.get(tunnelproto.META_ROLE, ""), s.meta.get(tunnelproto.META_ENDPOINT, "")
        self.registry.forget(s.id, role, endpoint)
        self._broken_polls.pop(s.id, None)
        log.info("session ended %s role=%s endpoint=%r reason=%s", s.id, role, endpoint, reason.value)

    # ---- relay ----

    async def _handle_provider(self, s: ServerSession, endpoint: str) -> None:
        # The broker opens streams towards the provider (§4).
        ys = pollmux.client_session(s)
        try:
            replaced = self.registry.set_provider(endpoint, s, ys)
        except (DuplicateProvider, EndpointLimit) as e:
            log.error("failed to register provider %s: %s", s.id, e)
            await ys.close()
            return
        if replaced is not None:
            old, old_ys = replaced
            # Its own handler then finds itself no longer registered and
            # leaves the consumers alone (remove_provider checks the session).
            await old_ys.close()
            await old.close()
            log.info("provider %s reconnected for %r; replaced session %s", s.id, endpoint, old.id)
        log.info("provider %s registered for %r", s.id, endpoint)
        try:
            await ys.wait_closed()
        finally:
            await ys.close()
            for cys in self.registry.remove_provider(endpoint, s.id):
                await cys.close()
            log.info("provider %s for %r disconnected; closed its consumers", s.id, endpoint)

    async def _handle_consumer(self, s: ServerSession, endpoint: str) -> None:
        # Consumers open streams towards the broker (§4).
        ys = pollmux.server_session(s)
        self.registry.register_consumer_yamux(endpoint, s.id, ys)
        if self.registry.endpoints.get(endpoint) is None or self.registry.endpoints[endpoint].provider is None:
            log.warning("consumer %s for %r has no provider yet; its streams wait for one", s.id, endpoint)
        try:
            while True:
                try:
                    st = await ys.accept_stream()
                except pollmux.SessionClosed:
                    return
                self._spawn(self._bridge_stream(st, endpoint, ys))
        finally:
            await ys.close()
            self.registry.unregister_consumer_yamux(endpoint, s.id)

    async def _bridge_stream(self, cst: pollmux.Stream, endpoint: str, consumer: pollmux.Session) -> None:
        try:
            target = await tunnelproto.read_target(cst)
        except Exception as e:
            log.error("failed to read target from consumer stream: %s", e)
            with contextlib.suppress(Exception):
                await cst.close()
            return
        pys = await self.registry.wait_for_provider(endpoint, consumer)
        if pys is None:
            log.debug("consumer session ended while waiting for a provider; dropping stream to %s", target)
            with contextlib.suppress(Exception):
                await cst.close()
            return
        # Opening succeeds at once even while a resumable provider is
        # detached, but nothing moves until it resumes, so a new request can
        # wait up to the resume grace.
        self._log_detached_provider(endpoint, target)
        try:
            pst = await pys.open_stream()
            await pst.write(tunnelproto.encode_target(target))
        except Exception as e:
            log.error("failed to open stream to provider for %s: %s", target, e)
            with contextlib.suppress(Exception):
                await cst.close()
            return
        await bridge(cst, pst)

    def _log_detached_provider(self, endpoint: str, target: str) -> None:
        ep = self.registry.endpoints.get(endpoint)
        deadline = ep.provider.resume_deadline if ep is not None and ep.provider is not None else None
        if deadline is None:
            return
        left = max(0.0, deadline - asyncio.get_running_loop().time())
        if self.resume_grace - left >= PROVIDER_DETACHED_NOTICE:
            log.info(
                "provider transport is detached; stream will stall until it resumes "
                "(endpoint=%r target=%s resume_grace_left=%s)", endpoint, target, go_duration_ms(left),
            )
        else:
            log.debug(
                "provider has no transport attached; stream waits for its next poll or resume "
                "(endpoint=%r target=%s resume_grace_left=%s)", endpoint, target, go_duration_ms(left),
            )


def go_duration_ms(seconds: float) -> str:
    """Go's time.Duration.String() of a duration truncated to milliseconds."""
    ms = int(seconds * 1000)
    if ms == 0:
        return "0s"
    if ms < 1000:
        return f"{ms}ms"
    h, m, sec, frac = ms // 3_600_000, ms // 60_000 % 60, ms // 1000 % 60, ms % 1000
    out = f"{h}h" if h else ""
    if h or m:
        out += f"{m}m"
    out += str(sec)
    if frac:
        out += f".{frac:03d}".rstrip("0")
    return out + "s"


async def serve(broker: Broker, host: str, port: int, ssl_context: ssl.SSLContext | None = None) -> None:
    runner = web.AppRunner(broker.app(), handler_cancellation=True, access_log=None)
    await runner.setup()
    site = web.TCPSite(runner, host, port, ssl_context=ssl_context)
    await site.start()
    log.info("broker listening on %s:%d", host, port)
    try:
        await asyncio.Event().wait()
    finally:
        await runner.cleanup()
