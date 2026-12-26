"""Cross-language interoperability: the Go broker with Go and Python peers.

Every test runs a Go broker and a consumer/provider pair where at least one
side is the Python client (clients/python), then sends traffic through the
consumer's SOCKS5 port to a local echo server via the provider.

Run from the repository root with the clients/python environment:

    clients/python/.venv/bin/pytest interop

The Go binaries are built from this checkout into a temporary directory.
"""

from __future__ import annotations

import asyncio
import json
import os
import random
import socket
import struct
import subprocess
import sys
import tempfile
import urllib.request
from contextlib import asynccontextmanager
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parent.parent
TIMEOUT = 60


def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


@pytest.fixture(scope="session")
def gobin():
    out = Path(tempfile.mkdtemp())
    for name in ("broker", "consumer", "provider"):
        subprocess.run(["go", "build", "-o", str(out / name), f"./cmd/{name}"], cwd=ROOT, check=True)
    return out


class Harness:
    def __init__(self, gobin: Path, workdir: Path, mode: str, token: str = ""):
        self.gobin, self.workdir, self.mode, self.token = gobin, workdir, mode, token
        self.port = free_port()
        self.url = f"http://127.0.0.1:{self.port}"
        self.procs: list[asyncio.subprocess.Process] = []

    def _config(self, name: str, text: str) -> str:
        path = self.workdir / f"{name}.yaml"
        path.write_text(text)
        return str(path)

    async def _spawn(self, *args: str) -> asyncio.subprocess.Process:
        log = open(self.workdir / f"{Path(args[0]).name}-{len(self.procs)}.log", "wb")
        p = await asyncio.create_subprocess_exec(*args, stdout=log, stderr=subprocess.STDOUT)
        self.procs.append(p)
        return p

    async def start_broker(self) -> None:
        auth = f"auth:\n  enabled: true\n  token: {self.token}\n" if self.token else ""
        cfg = self._config("broker", (
            f"server:\n  listen: \"127.0.0.1:{self.port}\"\n  status_endpoint_enabled: true\n"
            f"tunnel:\n  poll_timeout: 5s\n  session_timeout: 15s\n  poll_mode: {self.mode}\n"
            f"{auth}logging:\n  level: debug\n"
        ))
        await self._spawn(str(self.gobin / "broker"), "-c", cfg)
        await wait_port(self.port)

    def _client_config(self, role: str, extra: str) -> str:
        return self._config(f"go-{role}-{len(self.procs)}", (
            f"broker:\n  url: {self.url}\n  endpoint: ep\n  auth_token: \"{self.token}\"\n"
            f"{extra}transport:\n  poll_interval: 0s\n  retry_backoff: 500ms\n  poll_mode: {self.mode}\n"
            "logging:\n  level: debug\n"
        ))

    async def go_provider(self) -> asyncio.subprocess.Process:
        cfg = self._client_config("provider", "provider:\n  scrub_headers: false\n  dial_timeout: 5s\n")
        return await self._spawn(str(self.gobin / "provider"), "-c", cfg)

    async def go_consumer(self) -> int:
        socks = free_port()
        cfg = self._client_config("consumer", f"socks5:\n  listen: \"127.0.0.1:{socks}\"\n")
        await self._spawn(str(self.gobin / "consumer"), "-c", cfg)
        return socks

    def _py_args(self, role: str) -> list[str]:
        args = [sys.executable, "-m", "httpbroker", role, "--broker-url", self.url,
                "--endpoint", "ep", "--retry-backoff", "0.5", "--log-level", "debug"]
        if self.mode == "batch":
            args.append("--batch")
        return args

    async def py_provider(self) -> asyncio.subprocess.Process:
        env_token = ["--token", self.token] if self.token else []
        return await self._spawn(*self._py_args("provider"), *env_token)

    async def py_consumer(self) -> int:
        socks = free_port()
        env_token = ["--token", self.token] if self.token else []
        await self._spawn(*self._py_args("consumer"), "--socks5-listen", f"127.0.0.1:{socks}", *env_token)
        return socks

    def status(self) -> dict:
        with urllib.request.urlopen(f"{self.url}/status", timeout=2) as r:
            return json.load(r)

    async def wait_endpoint(self, consumers: int) -> None:
        for _ in range(200):
            eps = {e["name"]: e for e in (await asyncio.to_thread(self.status))["endpoints"]}
            ep = eps.get("ep")
            if ep and ep["has_provider"] and ep["consumer_count"] >= consumers:
                return
            await asyncio.sleep(0.05)
        raise AssertionError(f"endpoint not ready: {self.status()}")

    async def stop(self) -> None:
        for p in reversed(self.procs):
            if p.returncode is None:
                p.terminate()
        for p in self.procs:
            try:
                await asyncio.wait_for(p.wait(), 5)
            except asyncio.TimeoutError:
                p.kill()


async def wait_port(port: int) -> None:
    for _ in range(200):
        try:
            _, w = await asyncio.open_connection("127.0.0.1", port)
            w.close()
            return
        except OSError:
            await asyncio.sleep(0.05)
    raise AssertionError(f"nothing listening on {port}")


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


PAIRS = [("go", "py"), ("py", "go"), ("py", "py")]


def run(gobin, tmp_path, mode, body, token=""):
    async def main():
        h = Harness(gobin, tmp_path, mode, token)
        try:
            await h.start_broker()
            await asyncio.wait_for(body(h), TIMEOUT)
        finally:
            await h.stop()

    asyncio.run(main())


async def start_pair(h: Harness, consumer: str, provider: str) -> int:
    h.provider = await (h.go_provider() if provider == "go" else h.py_provider())
    socks = await (h.go_consumer() if consumer == "go" else h.py_consumer())
    await h.wait_endpoint(consumers=1)
    await wait_port(socks)
    return socks


@pytest.mark.parametrize("mode", ["stream", "batch"])
@pytest.mark.parametrize("consumer,provider", PAIRS, ids=[f"{c}-consumer-{p}-provider" for c, p in PAIRS])
def test_tunnel(gobin, tmp_path, consumer, provider, mode):
    async def body(h):
        socks = await start_pair(h, consumer, provider)
        async with echo_server() as echo:
            await round_trip(socks, echo, 1)
            await asyncio.gather(*(round_trip(socks, echo, n) for n in (1000, 300_000, 2_000_000)))

    run(gobin, tmp_path, mode, body)


HALF_CLOSE_PAIRS = [("py", "go"), ("py", "py")]


@pytest.mark.parametrize("mode", ["stream", "batch"])
@pytest.mark.parametrize(
    "consumer,provider", HALF_CLOSE_PAIRS, ids=[f"{c}-consumer-{p}-provider" for c, p in HALF_CLOSE_PAIRS]
)
def test_half_close(gobin, tmp_path, consumer, provider, mode):
    """§6.5. The Go consumer does not pass a client's half-close on, so only
    the Python consumer is tested here."""

    async def body(h):
        socks = await start_pair(h, consumer, provider)
        async with echo_server() as echo:
            await asyncio.gather(*(round_trip(socks, echo, n, half_close=True) for n in (1, 300_000)))

    run(gobin, tmp_path, mode, body)


@pytest.mark.parametrize("consumer,provider", PAIRS, ids=[f"{c}-consumer-{p}-provider" for c, p in PAIRS])
def test_dial_failure_ends_stream_without_data(gobin, tmp_path, consumer, provider):
    async def body(h):
        socks = await start_pair(h, consumer, provider)
        reader, writer = await socks_connect(socks, "127.0.0.1", free_port())
        assert await asyncio.wait_for(reader.read(), 10) == b""
        writer.close()

    run(gobin, tmp_path, "stream", body)


@pytest.mark.parametrize("consumer", ["go", "py"])
def test_provider_replacement(gobin, tmp_path, consumer):
    """§5.2: the provider leaving ends consumer sessions; they reconnect."""

    async def body(h):
        socks = await start_pair(h, consumer, "py")
        async with echo_server() as echo:
            await round_trip(socks, echo, 10_000)
            h.provider.terminate()
            await h.provider.wait()
            await h.py_provider()
            await h.wait_endpoint(consumers=1)
            for _ in range(100):
                try:
                    await round_trip(socks, echo, 10_000)
                    return
                except (AssertionError, ConnectionError, asyncio.IncompleteReadError):
                    await asyncio.sleep(0.2)
            await round_trip(socks, echo, 10_000)

    run(gobin, tmp_path, "stream", body)


def test_auth(gobin, tmp_path):
    async def body(h):
        socks = await start_pair(h, "py", "py")
        async with echo_server() as echo:
            await round_trip(socks, echo, 10_000)

    run(gobin, tmp_path, "stream", body, token="s3cret")
