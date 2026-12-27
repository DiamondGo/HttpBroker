"""Cross-language interoperability of HttpBroker's Go, Python and Rust peers.

Every broker (Go, clients/python, clients/rust) is run with consumers and
providers of every language, in stream and batch poll mode; traffic goes
through a consumer's SOCKS5 port to a local echo server via a provider.
Broker behaviour that clients cannot see through a tunnel (status codes,
redirects, /status, eviction) is checked against each broker over raw HTTP.

Run from the repository root with the clients/python environment:

    clients/python/.venv/bin/pytest interop

The Go binaries and the Rust crate are built from this checkout. Set
INTEROP_IMPLS (e.g. "go,py") to leave out an implementation.
"""

from __future__ import annotations

import asyncio
import http.client
import itertools
import json
import os
import random
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
from contextlib import asynccontextmanager
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parent.parent
TIMEOUT = 60
IMPLS = [i for i in os.environ.get("INTEROP_IMPLS", "go,py,rs").split(",") if i]
MODES = ["stream", "batch"]
PAIRS = list(itertools.product(IMPLS, IMPLS))
PAIR_IDS = [f"{c}-consumer-{p}-provider" for c, p in PAIRS]


def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def wait_port(port: int, timeout: float = 30) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            socket.create_connection(("127.0.0.1", port), timeout=1).close()
            return
        except OSError:
            time.sleep(0.05)
    raise AssertionError(f"nothing listening on {port}")


def eventually(check, timeout: float = 10, what: str = "condition"):
    deadline = time.monotonic() + timeout
    last = None
    while time.monotonic() < deadline:
        try:
            if v := check():
                return v
        except (OSError, AssertionError, http.client.HTTPException) as e:
            last = e
        time.sleep(0.05)
    raise AssertionError(f"{what} not met in {timeout}s (last error: {last!r})")


@pytest.fixture(scope="session")
def bins():
    """Paths of every implementation's executables."""
    out = Path(tempfile.mkdtemp())
    b = {}
    if "go" in IMPLS:
        for name in ("broker", "consumer", "provider"):
            subprocess.run(["go", "build", "-o", str(out / name), f"./cmd/{name}"], cwd=ROOT, check=True)
        b["go"] = out
    if "rs" in IMPLS:
        crate = ROOT / "clients" / "rust"
        subprocess.run(["cargo", "build", "--quiet", "--bin", "httpbroker-rs"], cwd=crate, check=True)
        meta = subprocess.run(["cargo", "metadata", "--format-version=1", "--no-deps"], cwd=crate,
                              check=True, capture_output=True)
        b["rs"] = Path(json.loads(meta.stdout)["target_directory"]) / "debug" / "httpbroker-rs"
    return b


class Cluster:
    """One broker and the clients attached to it, as child processes."""

    def __init__(self, bins: dict, workdir: Path, broker: str, mode: str, token: str = "",
                 redirect_url: str = "", config_files: bool = False, tunnel: str = ""):
        """With config_files, the Python and Rust programs read the same YAML
        config files as the Go ones instead of flags. tunnel is extra broker
        tunnel: keys, which also implies config files."""
        self.bins, self.workdir, self.broker, self.mode = bins, workdir, broker, mode
        self.token, self.redirect_url, self.tunnel = token, redirect_url, tunnel
        self.config_files = config_files or bool(tunnel)
        self.port = free_port()
        self.url = f"http://127.0.0.1:{self.port}"
        # Where clients reach the broker; a proxy may sit in between.
        self.client_url = self.url
        self.procs: list[subprocess.Popen] = []
        workdir.mkdir(parents=True, exist_ok=True)

    def _spawn(self, name: str, args: list[str]) -> subprocess.Popen:
        log = open(self.workdir / f"{len(self.procs):02d}-{name}.log", "wb")
        p = subprocess.Popen(args, stdout=log, stderr=subprocess.STDOUT, cwd=ROOT)
        log.close()
        self.procs.append(p)
        return p

    def _config(self, name: str, text: str) -> str:
        path = self.workdir / f"{len(self.procs):02d}-{name}.yaml"
        path.write_text(text)
        return str(path)

    def _native(self, impl: str) -> list[str]:
        if impl == "py":
            return [sys.executable, "-m", "httpbroker"]
        return [str(self.bins["rs"])]

    def start_broker(self) -> None:
        name = f"{self.broker}-broker"
        if self.broker == "go" or self.config_files:
            auth = f"auth:\n  enabled: true\n  token: {self.token}\n" if self.token else ""
            redirect = (f"  unauthorized_redirect:\n    enabled: true\n    url: \"{self.redirect_url}\"\n"
                        if self.redirect_url else "")
            cfg = self._config(name, (
                f"server:\n  listen: \"127.0.0.1:{self.port}\"\n  status_endpoint_enabled: true\n{redirect}"
                f"tunnel:\n  poll_timeout: 5s\n  session_timeout: 15s\n  poll_mode: {self.mode}\n{self.tunnel}"
                f"{auth}logging:\n  level: debug\n"
            ))
            cmd = [str(self.bins["go"] / "broker")] if self.broker == "go" else [*self._native(self.broker), "broker"]
            self._spawn(name, [*cmd, "-c", cfg])
        else:
            args = [*self._native(self.broker), "broker", "--listen", f"127.0.0.1:{self.port}", "--status",
                    "--poll-timeout", "5", "--session-timeout", "15", "--log-level", "debug"]
            if self.mode == "batch":
                args.append("--batch")
            if self.token:
                args += ["--token", self.token]
            if self.redirect_url:
                args += ["--redirect-url", self.redirect_url]
            self._spawn(name, args)
        wait_port(self.port)

    def _go_client(self, role: str, endpoint: str, extra: str, transport: str = "",
                   impl: str = "go") -> subprocess.Popen:
        name = f"{impl}-{role}-{endpoint}"
        cfg = self._config(name, (
            f"broker:\n  url: {self.client_url}\n  endpoint: {endpoint}\n  auth_token: \"{self.token}\"\n"
            f"{extra}transport:\n  poll_interval: 0s\n  retry_backoff: 500ms\n  poll_mode: {self.mode}\n"
            f"{transport}logging:\n  level: debug\n"
        ))
        cmd = [str(self.bins["go"] / role)] if impl == "go" else [*self._native(impl), role]
        return self._spawn(name, [*cmd, "-c", cfg])

    def _native_client(self, impl: str, role: str, endpoint: str, extra: list[str]) -> subprocess.Popen:
        args = [*self._native(impl), role, "--broker-url", self.client_url, "--endpoint", endpoint,
                "--retry-backoff", "0.5", "--log-level", "debug", *extra]
        if self.mode == "batch":
            args.append("--batch")
        if self.token:
            args += ["--token", self.token]
        return self._spawn(f"{impl}-{role}-{endpoint}", args)

    def provider(self, impl: str, endpoint: str = "ep", transport: str = "") -> subprocess.Popen:
        if impl == "go" or self.config_files:
            return self._go_client("provider", endpoint, "provider:\n  scrub_headers: false\n  dial_timeout: 5s\n",
                                   transport, impl)
        return self._native_client(impl, "provider", endpoint, ["--dial-timeout", "5"])

    def consumer(self, impl: str, endpoint: str = "ep", transport: str = "") -> int:
        """Starts a consumer; its SOCKS5 port, once listening."""
        socks = free_port()
        if impl == "go" or self.config_files:
            self._go_client("consumer", endpoint, f"socks5:\n  listen: \"127.0.0.1:{socks}\"\n", transport, impl)
        else:
            self._native_client(impl, "consumer", endpoint, ["--socks5-listen", f"127.0.0.1:{socks}"])
        wait_port(socks)
        return socks

    def request(self, method: str, path: str, body: bytes | str | None = None,
                headers: dict | None = None) -> tuple[int, dict, bytes]:
        c = http.client.HTTPConnection("127.0.0.1", self.port, timeout=10)
        try:
            c.request(method, path, body=body, headers=headers or {})
            r = c.getresponse()
            return r.status, {k.lower(): v for k, v in r.getheaders()}, r.read()
        finally:
            c.close()

    def connect(self, meta: dict | None, token: str | None = None) -> tuple[int, dict]:
        req = {"protocol_version": 1}
        if meta is not None:
            req["meta"] = meta
        headers = {"Content-Type": "application/json"}
        if token is None:
            token = self.token
        if token:
            headers["Authorization"] = f"Bearer {token}"
        status, _, body = self.request("POST", "/tunnel/connect", json.dumps(req), headers)
        return status, (json.loads(body) if status == 200 else {})

    def status(self) -> dict:
        status, _, body = self.request("GET", "/status")
        assert status == 200, status
        return json.loads(body)

    def endpoint(self, name: str) -> dict:
        return {e["name"]: e for e in self.status()["endpoints"]}.get(name, {})

    def wait_endpoint(self, name: str = "ep", consumers: int = 1, provider: bool = True) -> None:
        def ready():
            ep = self.endpoint(name)
            return ep.get("has_provider", False) >= provider and ep.get("consumer_count", 0) >= consumers

        eventually(ready, 20, f"endpoint {name} with {consumers} consumer(s)")

    def stop(self) -> None:
        for p in reversed(self.procs):
            if p.poll() is None:
                p.terminate()
        for p in self.procs:
            try:
                p.wait(5)
            except subprocess.TimeoutExpired:
                p.kill()
                p.wait()


@asynccontextmanager
async def echo_server():
    """Echo everything; after EOF, half-close back."""
    writers = set()

    async def handle(reader, writer):
        writers.add(writer)
        try:
            while chunk := await reader.read(65536):
                writer.write(chunk)
                await writer.drain()
            writer.write_eof()
        except ConnectionError:
            pass
        finally:
            writer.close()
            writers.discard(writer)

    server = await asyncio.start_server(handle, "127.0.0.1", 0)
    try:
        yield server.sockets[0].getsockname()[1]
    finally:
        server.close()
        for w in list(writers):
            w.close()


async def socks_connect(socks_port: int, host: str, port: int):
    reader, writer = await asyncio.open_connection("127.0.0.1", socks_port)
    writer.write(bytes([5, 1, 0]))
    assert await reader.readexactly(2) == bytes([5, 0])
    writer.write(bytes([5, 1, 0, 1]) + socket.inet_aton(host) + struct.pack(">H", port))
    reply = await reader.readexactly(10)
    assert reply[1] == 0, f"SOCKS5 reply {reply.hex()}"
    return reader, writer


async def round_trip(socks_port: int, echo_port: int, size: int, half_close: bool = False) -> None:
    """Send size bytes and expect them echoed back.

    With half_close, shut down the write side after sending and expect the
    echo followed by end of stream: the half-close must cross the tunnel and
    come back.
    """
    data = random.Random(size).randbytes(size)
    reader, writer = await socks_connect(socks_port, "127.0.0.1", echo_port)

    async def send():
        for i in range(0, size, 50000):
            writer.write(data[i : i + 50000])
            await writer.drain()
        if half_close:
            writer.write_eof()

    async def recv():
        if not half_close:
            return await reader.readexactly(size)
        got = bytearray()
        while chunk := await reader.read(65536):
            got += chunk
        return bytes(got)

    try:
        _, got = await asyncio.gather(send(), recv())
    finally:
        writer.close()
    assert len(got) == size and got == data


async def round_trip_eventually(socks: int, echo: int, size: int, timeout: float = 20) -> None:
    deadline = time.monotonic() + timeout
    while True:
        try:
            await asyncio.wait_for(round_trip(socks, echo, size), 5)
            return
        except (AssertionError, ConnectionError, asyncio.IncompleteReadError, asyncio.TimeoutError):
            if time.monotonic() > deadline:
                raise
            await asyncio.sleep(0.2)


def run(coro_fn, *args) -> None:
    asyncio.run(asyncio.wait_for(coro_fn(*args), TIMEOUT))


# --- The matrix: every broker, every consumer, every provider ---------------


@pytest.fixture(scope="module", params=list(itertools.product(IMPLS, MODES)),
                ids=[f"{b}-broker-{m}" for b, m in itertools.product(IMPLS, MODES)])
def cluster(request, bins, tmp_path_factory):
    """A broker with one provider per language, each on its own endpoint,
    and one consumer per language for each endpoint."""
    broker, mode = request.param
    c = Cluster(bins, tmp_path_factory.mktemp(f"{broker}-{mode}"), broker, mode)
    try:
        c.start_broker()
        for p in IMPLS:
            c.provider(p, endpoint=f"ep-{p}")
        c.socks = {(cons, p): c.consumer(cons, endpoint=f"ep-{p}") for cons, p in PAIRS}
        for p in IMPLS:
            c.wait_endpoint(f"ep-{p}", consumers=len(IMPLS))
        yield c
    finally:
        c.stop()


@pytest.mark.parametrize("consumer,provider", PAIRS, ids=PAIR_IDS)
def test_tunnel(cluster, consumer, provider):
    async def body():
        socks = cluster.socks[(consumer, provider)]
        async with echo_server() as echo:
            await round_trip(socks, echo, 1)
            await asyncio.gather(*(round_trip(socks, echo, n) for n in (1000, 300_000, 2_000_000)))

    run(body)


@pytest.mark.parametrize("consumer,provider", PAIRS, ids=PAIR_IDS)
def test_half_close(cluster, consumer, provider):
    """§6.5: a client's half-close crosses the tunnel and the reply still arrives."""

    async def body():
        socks = cluster.socks[(consumer, provider)]
        async with echo_server() as echo:
            await asyncio.gather(*(round_trip(socks, echo, n, half_close=True) for n in (1, 300_000)))

    run(body)


@pytest.mark.parametrize("consumer,provider", PAIRS, ids=PAIR_IDS)
def test_dial_failure_ends_stream_without_data(cluster, consumer, provider):
    """§6.4: a target the provider cannot reach ends the stream with no data."""

    async def body():
        reader, writer = await socks_connect(cluster.socks[(consumer, provider)], "127.0.0.1", free_port())
        assert await asyncio.wait_for(reader.read(), 15) == b""
        writer.close()

    run(body)


# --- Broker behaviour, per broker ------------------------------------------


@pytest.fixture
def make_cluster(bins, tmp_path):
    made = []

    def make(broker: str, mode: str = "stream", **kw) -> Cluster:
        c = Cluster(bins, tmp_path / f"{broker}-{len(made)}", broker, mode, **kw)
        made.append(c)
        c.start_broker()
        return c

    yield make
    for c in made:
        c.stop()


def eviction_bound(broker: str) -> float:
    """How long a broker may take to evict a client that died mid-poll: the
    5 s grace plus a 2 s reaper tick, and for Go a 10 s heartbeat too, as Go
    pollmux only notices a dropped stream poll when it next writes."""
    return 20 if broker == "go" else 10


def _next(impl: str, k: int = 1) -> str:
    return IMPLS[(IMPLS.index(impl) + k) % len(IMPLS)]


@pytest.mark.parametrize("broker", IMPLS)
@pytest.mark.parametrize("consumer", IMPLS)
def test_provider_replacement(make_cluster, broker, consumer):
    """§5.2: the provider leaving ends consumer sessions; they reconnect to
    the next provider, here of another language."""
    c = make_cluster(broker)
    first = c.provider(_next(consumer))
    socks = c.consumer(consumer)
    c.wait_endpoint()

    async def body():
        async with echo_server() as echo:
            await round_trip(socks, echo, 10_000)
            first.terminate()
            first.wait(5)
            eventually(lambda: not c.endpoint("ep").get("has_provider"), eviction_bound(broker), "provider gone")
            c.provider(_next(consumer, 2))
            c.wait_endpoint()
            await round_trip_eventually(socks, echo, 10_000)

    run(body)


@pytest.mark.parametrize("broker", IMPLS)
@pytest.mark.parametrize("consumer", IMPLS)
def test_consumer_before_provider(make_cluster, broker, consumer):
    """§5.3: a stream opened before any provider waits for one."""
    c = make_cluster(broker)
    socks = c.consumer(consumer)
    c.wait_endpoint(provider=False)

    async def body():
        async with echo_server() as echo:
            pending = asyncio.create_task(round_trip(socks, echo, 10_000))
            await asyncio.sleep(1)
            assert not pending.done()
            c.provider(_next(consumer))
            await asyncio.wait_for(pending, 20)

    run(body)


@pytest.mark.parametrize("broker", IMPLS)
@pytest.mark.parametrize("impl", IMPLS)
def test_auth_tunnel(make_cluster, broker, impl):
    c = make_cluster(broker, token="s3cret")
    c.provider(impl)
    socks = c.consumer(_next(impl))
    c.wait_endpoint()

    async def body():
        async with echo_server() as echo:
            await round_trip(socks, echo, 10_000)

    run(body)


@pytest.mark.parametrize("broker", IMPLS)
@pytest.mark.parametrize("mode", ["stream", "batch"])
def test_config_files(make_cluster, broker, mode):
    """Every program started from a config file in the Go programs' format,
    with auth and redirect, each role in a different language."""
    c = make_cluster(broker, mode, token="s3cret", redirect_url="/away", config_files=True)
    c.provider(_next(broker))
    socks = c.consumer(_next(broker, 2))
    c.wait_endpoint()
    status, headers, _ = c.request("POST", "/tunnel/connect", "{}")
    assert (status, headers.get("location")) == (302, "/away")
    req = {"protocol_version": 1, "prefer_stream_mode": True,
           "meta": {"role": "consumer", "endpoint": "probe"}}
    status, _, body = c.request("POST", "/tunnel/connect", json.dumps(req),
                                {"Content-Type": "application/json", "Authorization": "Bearer s3cret"})
    assert status == 200, body
    hello = json.loads(body)
    assert (hello["poll_mode"], hello["limits"]["poll_timeout_ms"]) == (mode, 5000)
    native_logs = [*c.workdir.glob("*-[pr][ys]-consumer-*.log"), *c.workdir.glob("*-[pr][ys]-provider-*.log")]
    assert native_logs
    for log in native_logs:
        assert f"{mode} poll mode" in log.read_text(), log.name

    async def body():
        async with echo_server() as echo:
            await round_trip(socks, echo, 100_000)

    run(body)


@pytest.mark.parametrize("broker", IMPLS)
def test_auth_http(make_cluster, broker):
    """§2: the token guards /tunnel; failures get the Go broker's 401."""
    c = make_cluster(broker, token="s3cret")
    meta = {"role": "consumer", "endpoint": "ep"}
    for token in ("", "wrong", "s3cret-longer"):
        status, headers, body = c.request("POST", "/tunnel/connect", json.dumps({"protocol_version": 1, "meta": meta}),
                                          {"Authorization": f"Bearer {token}"} if token else {})
        assert (status, body) == (401, b'{"error":"unauthorized"}\n'), token
        assert headers["content-type"].startswith("text/plain")
    status, _, _ = c.request("POST", "/tunnel/abc/poll")
    assert status == 401
    status, _, _ = c.request("DELETE", "/tunnel/abc")
    assert status == 401
    assert c.connect(meta)[0] == 200
    status, _, _ = c.request("DELETE", "/tunnel/0123", headers={"Authorization": "Bearer s3cret"})
    assert status == 404
    assert c.request("GET", "/tunnel/connect")[0] == 405
    assert c.request("GET", "/nope")[0] == 404
    assert c.request("GET", "/status")[0] == 200


@pytest.mark.parametrize("broker", IMPLS)
def test_redirect(make_cluster, broker):
    """Unauthorized and unknown requests are redirected when configured."""
    c = make_cluster(broker, token="s3cret", redirect_url="www.example.com")
    status, headers, _ = c.request("POST", "/tunnel/connect", "{}")
    assert (status, headers.get("location")) == (302, "http://www.example.com")
    status, headers, _ = c.request("GET", "/elsewhere", headers={"X-Forwarded-Proto": "https"})
    assert (status, headers.get("location")) == (302, "https://www.example.com")
    c2 = make_cluster(broker, redirect_url="/landing")
    status, headers, _ = c2.request("GET", "/elsewhere")
    assert (status, headers.get("location")) == (302, "/landing")
    c3 = make_cluster(broker, redirect_url="https://example.org/x")
    status, headers, _ = c3.request("GET", "/")
    assert (status, headers.get("location")) == (302, "https://example.org/x")


@pytest.mark.parametrize("broker", IMPLS)
def test_connect_meta_vectors(make_cluster, broker):
    """docs/vectors/connect_meta.json against the running broker."""
    c = make_cluster(broker)
    cases = json.loads((ROOT / "docs" / "vectors" / "connect_meta.json").read_text())["cases"]
    for case in cases:
        assert c.connect(case["meta"])[0] == case["status"], case["name"]


@pytest.mark.parametrize("broker", IMPLS)
def test_status(make_cluster, broker):
    c = make_cluster(broker)
    assert c.connect({"role": "consumer", "endpoint": "a"})[0] == 200
    assert c.connect({"role": "consumer", "endpoint": "a"})[0] == 200
    assert c.connect({"role": "provider", "endpoint": "b"})[0] == 200
    s = c.status()
    assert isinstance(s["version"], str) and s["version"]
    assert s["total_sessions"] == 3
    assert s["resumable_sessions"] == 0 and s["detached_resumable_sessions"] == 0
    eps = {e["name"]: e for e in s["endpoints"]}
    assert set(eps) == {"a", "b"}
    for e in eps.values():
        assert e["provider_resumable"] is False and e["provider_detached"] is False
        assert e["resumable_consumer_count"] == 0
    assert (eps["a"]["has_provider"], eps["a"]["consumer_count"]) == (False, 2)
    assert (eps["b"]["has_provider"], eps["b"]["consumer_count"]) == (True, 0)


@pytest.mark.parametrize("broker", IMPLS)
def test_duplicate_provider_refused(make_cluster, broker):
    """§5.1: a second provider for an endpoint is refused with 409, whether
    it declares no provider_id or a different one; the first stays."""
    c = make_cluster(broker)
    first = c.connect({"role": "provider", "endpoint": "ep", "provider_id": "a"})[1]["session_id"]
    eventually(lambda: c.endpoint("ep").get("has_provider"), 5, "provider registered")
    assert c.connect({"role": "provider", "endpoint": "ep"})[0] == 409
    assert c.connect({"role": "provider", "endpoint": "ep", "provider_id": "b"})[0] == 409
    assert c.connect({"role": "provider", "endpoint": "ep", "provider_id": "x" * 65})[0] == 400
    assert c.request("POST", f"/tunnel/{first}/poll", b"", {"X-Send-Only": "true"})[0] == 200
    assert c.status()["total_sessions"] == 1


@pytest.mark.parametrize("broker", IMPLS)
def test_provider_reconnect_takes_over(make_cluster, broker):
    """§5.1: a provider reconnecting with its provider_id replaces its old
    session; consumers stay attached."""
    c = make_cluster(broker)
    meta = {"role": "provider", "endpoint": "ep", "provider_id": "a"}
    old = c.connect(meta)[1]["session_id"]
    consumer = c.connect({"role": "consumer", "endpoint": "ep"})[1]["session_id"]
    eventually(lambda: c.endpoint("ep").get("has_provider"), 5, "provider registered")
    status, body = c.connect(meta)
    assert status == 200
    send_only = {"X-Send-Only": "true"}
    eventually(lambda: c.request("POST", f"/tunnel/{old}/poll", b"", send_only)[0] == 410, 5, "old session closed")
    assert c.request("POST", f"/tunnel/{body['session_id']}/poll", b"", send_only)[0] == 200
    assert c.request("POST", f"/tunnel/{consumer}/poll", b"", send_only)[0] == 200
    ep = c.endpoint("ep")
    assert ep.get("has_provider") and ep.get("consumer_count") == 1


@pytest.mark.parametrize("standby", IMPLS)
def test_standby_provider_takes_over(make_cluster, standby):
    """A second provider for an endpoint stands by on 409 and serves once
    the first is gone. Broker, first provider and standby differ in language."""
    c = make_cluster(_next(standby))
    first = c.provider(_next(standby, 2))
    socks = c.consumer(standby)
    c.wait_endpoint()
    c.provider(standby)

    async def body():
        async with echo_server() as echo:
            await round_trip(socks, echo, 10_000)
            time.sleep(1)
            assert c.status()["total_sessions"] == 2
            first.terminate()
            first.wait(5)
            await round_trip_eventually(socks, echo, 10_000, timeout=eviction_bound(c.broker) + 15)

    run(body)


@pytest.mark.parametrize("broker", IMPLS)
def test_endpoint_limit(make_cluster, broker):
    """§5.1: at most 1024 endpoints; a consumer for one more gets 500."""
    c = make_cluster(broker)
    for i in range(1024):
        assert c.connect({"role": "consumer", "endpoint": f"e{i}"})[0] == 200, i
    assert c.connect({"role": "consumer", "endpoint": "one-too-many"})[0] == 500
    assert c.connect({"role": "consumer", "endpoint": "e0"})[0] == 200


@pytest.mark.parametrize("broker", IMPLS)
def test_broken_poll_evicted(make_cluster, broker):
    """§8: a session whose poll connection dropped is evicted by the
    broken-poll reaper, not left to the 15 s idle timeout."""
    c = make_cluster(broker)
    sid = c.connect({"role": "consumer", "endpoint": "ep"})[1]["session_id"]
    s = socket.create_connection(("127.0.0.1", c.port))
    s.sendall(f"POST /tunnel/{sid}/poll HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\n\r\n".encode())
    time.sleep(0.5)
    s.close()
    eventually(lambda: c.status()["total_sessions"] == 0, eviction_bound(broker), "broken-poll eviction")


@pytest.mark.parametrize("broker", [b for b in IMPLS if b != "go"])
def test_go_clients_fall_back_from_websocket_and_resume(make_cluster, broker):
    """Brokers that offer neither WebSocket nor resume still serve Go
    clients configured to ask for them."""
    if "go" not in IMPLS:
        pytest.skip("needs the Go clients")
    c = make_cluster(broker)
    ask = "  prefer_websocket: true\n  prefer_resume: true\n"
    c.provider("go", transport=ask)
    socks = c.consumer("go", transport=ask)
    c.wait_endpoint()

    async def body():
        async with echo_server() as echo:
            await round_trip(socks, echo, 300_000)

    run(body)


# --- WebSocket and resumable sessions ----------------------------------------


class KillProxy:
    """Relays TCP to the broker and can cut every relayed connection at
    once, as a CDN's connection-age cutoff does."""

    def __init__(self, backend_port: int):
        self.backend = backend_port
        self.listener = socket.create_server(("127.0.0.1", 0))
        self.port = self.listener.getsockname()[1]
        self.lock = threading.Lock()
        self.conns: set[socket.socket] = set()
        self.cuts = 0
        threading.Thread(target=self._accept, daemon=True).start()

    def _accept(self) -> None:
        while True:
            try:
                front, _ = self.listener.accept()
            except OSError:
                return
            try:
                back = socket.create_connection(("127.0.0.1", self.backend))
            except OSError:
                front.close()
                continue
            with self.lock:
                self.conns |= {front, back}
            for a, b in ((front, back), (back, front)):
                threading.Thread(target=self._pump, args=(a, b), daemon=True).start()

    def _pump(self, src: socket.socket, dst: socket.socket) -> None:
        try:
            while data := src.recv(65536):
                dst.sendall(data)
            dst.shutdown(socket.SHUT_WR)
        except OSError:
            for s in (src, dst):
                self._drop(s)

    @staticmethod
    def _reset(s: socket.socket) -> None:
        # shutdown first: close alone neither wakes the other pump thread
        # blocked in recv on s nor sends the RST while that recv holds it.
        try:
            s.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
            s.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass
        s.close()

    def _drop(self, s: socket.socket) -> None:
        with self.lock:
            self.conns.discard(s)
        self._reset(s)

    def kill_all(self) -> None:
        with self.lock:
            conns, self.conns = self.conns, set()
            self.cuts += 1
        for s in conns:
            self._reset(s)

    def close(self) -> None:
        self.listener.close()
        self.kill_all()


RESUME_BROKER = "  enable_websocket: true\n  enable_resume: true\n  resume_grace: 20s\n"
# The clients' transport: keys, and the poll mode they run in.
RESUME_TRANSPORTS = {
    "websocket": ("stream", "  prefer_websocket: true\n  prefer_resume: true\n"),
    "stream": ("stream", "  upload_stream_preference: stream\n  prefer_resume: true\n  poll_grace: 2s\n"),
    "stream-download": ("stream", "  upload_stream_preference: batch\n  prefer_resume: true\n  poll_grace: 2s\n"),
    "batch": ("batch", "  upload_stream_preference: batch\n  prefer_resume: true\n"),
}
RESUME_IMPLS = [i for i in IMPLS if i in os.environ.get("INTEROP_RESUME_IMPLS", "go,py,rs").split(",")]
RESUME_CASES = [(b, c, p) for b in RESUME_IMPLS for c in RESUME_IMPLS for p in RESUME_IMPLS
                if len({b, c, p}) > 1 or b == c == p]


def websocket_logged(log: Path) -> bool:
    """Whether a client's log says it connected over WebSocket."""
    text = log.read_text(errors="replace")
    return '"transport":"websocket"' in text or "transport websocket" in text


def resumes_logged(c: Cluster) -> int:
    return sum(log.read_text(errors="replace").count("session resumed") for log in c.workdir.glob("*.log"))


@pytest.mark.parametrize("transport", list(RESUME_TRANSPORTS))
@pytest.mark.parametrize("broker,consumer,provider", RESUME_CASES,
                         ids=[f"{b}-broker-{c}-consumer-{p}-provider" for b, c, p in RESUME_CASES])
def test_resumable_tunnel_survives_cuts(make_cluster, broker, consumer, provider, transport):
    """With WebSocket and resume on everywhere, a stream through the tunnel
    survives every connection to the broker being cut, repeatedly: both
    sessions resume and keep their ids."""
    mode, keys = RESUME_TRANSPORTS[transport]
    c = make_cluster(broker, mode, tunnel=RESUME_BROKER)
    proxy = KillProxy(c.port)
    c.client_url = f"http://127.0.0.1:{proxy.port}"
    try:
        c.provider(provider, transport=keys)
        socks = c.consumer(consumer, transport=keys)

        def resumable():
            ep = c.endpoint("ep")
            return ep.get("provider_resumable") and ep.get("resumable_consumer_count") == 1

        eventually(resumable, 20, "both sessions resumable")
        before = c.status()
        assert before["total_sessions"] == before["resumable_sessions"] == 2, before
        async def body():
            async with echo_server() as echo:
                # Until a stream has gone through, a client may still be
                # dialing its first transport, which no resume covers.
                await round_trip_eventually(socks, echo, 1000)
                size, piece = 3_000_000, 50_000
                data = random.Random(7).randbytes(size)
                reader, writer = await socks_connect(socks, "127.0.0.1", echo)

                async def send():
                    for n, i in enumerate(range(0, size, piece)):
                        writer.write(data[i : i + piece])
                        await writer.drain()
                        if n % 15 == 14:
                            proxy.kill_all()

                try:
                    _, got = await asyncio.gather(send(), reader.readexactly(size))
                finally:
                    writer.close()
                assert got == data
                await round_trip(socks, echo, 10_000)

        run(body)
        assert proxy.cuts >= 3
        # Only now has every client surely logged its transport: a client
        # logs it once its connect returns, after the broker counts it.
        clients = [*c.workdir.glob("*-provider-*.log"), *c.workdir.glob("*-consumer-*.log")]
        assert len(clients) == 2, clients
        for log in clients:
            assert websocket_logged(log) == (transport == "websocket"), f"{log.name}: wrong transport"
        after = c.status()
        assert after["total_sessions"] == 2 and after["resumable_sessions"] == 2, after
        eventually(lambda: resumes_logged(c) > 0, 5, "a resume in the logs")
    finally:
        proxy.close()


@pytest.mark.parametrize("broker", RESUME_IMPLS)
def test_websocket_and_resume_need_the_token(make_cluster, broker):
    c = make_cluster(broker, token="s3cret", tunnel=RESUME_BROKER)
    status, _, _ = c.request("GET", "/tunnel/abc/ws", headers={
        "Connection": "Upgrade", "Upgrade": "websocket", "Sec-WebSocket-Version": "13",
        "Sec-WebSocket-Key": "dGhlIHNhbXBsZSBub25jZQ=="})
    assert status == 401
    status, _, _ = c.request("POST", "/tunnel/abc/resume", "{}")
    assert status == 401
    req = {"protocol_version": 1, "prefer_websocket": True, "prefer_resume": True,
           "meta": {"role": "consumer", "endpoint": "ep"}}
    status, _, body = c.request("POST", "/tunnel/connect", json.dumps(req),
                                {"Content-Type": "application/json", "Authorization": "Bearer s3cret"})
    assert status == 200, body
    hello = json.loads(body)
    assert (hello["transport"], hello["resumable"]) == ("websocket", True), hello
