"""docs/vectors against the Python implementation."""

import asyncio
import json
import struct
from pathlib import Path

import pytest

from httpbroker import tunnelproto
from httpbroker.consumer import socks_handshake

VECTORS = Path(__file__).resolve().parents[3] / "docs" / "vectors"
HEADER = json.loads((VECTORS / "stream_header.json").read_text())


@pytest.mark.parametrize("c", HEADER["encode"], ids=lambda c: c["name"])
def test_encode_target(c):
    if c.get("error"):
        with pytest.raises(tunnelproto.TargetTooLong):
            tunnelproto.encode_target(c["target"])
    else:
        assert tunnelproto.encode_target(c["target"]).hex() == c["hex"]


class BytesStream:
    def __init__(self, data):
        self.data = bytearray(data)

    async def readexactly(self, n):
        if len(self.data) < n:
            raise EOFError
        out = bytes(self.data[:n])
        del self.data[:n]
        return out


@pytest.mark.parametrize("c", HEADER["decode"], ids=lambda c: c["name"])
def test_read_target(c):
    st = BytesStream(bytes.fromhex(c["hex"]))
    if c.get("error"):
        with pytest.raises(EOFError):
            asyncio.run(tunnelproto.read_target(st))
        return
    assert asyncio.run(tunnelproto.read_target(st)) == c.get("target", "")
    assert bytes(st.data).hex() == c.get("remaining_hex", "")


def test_meta_is_valid():
    cases = {c["name"]: c for c in json.loads((VECTORS / "connect_meta.json").read_text())["cases"]}
    for role in (tunnelproto.ROLE_CONSUMER, tunnelproto.ROLE_PROVIDER):
        assert cases[role]["meta"] == tunnelproto.meta(role, "ep1")
        assert cases[role]["status"] == 200


@pytest.mark.parametrize(
    "host,port,target",
    [("example.com", 443, "example.com:443"), ("192.0.2.1", 80, "192.0.2.1:80"),
     ("2001:db8::1", 8443, "[2001:db8::1]:8443")],
)
def test_host_port(host, port, target):
    assert tunnelproto.join_host_port(host, port) == target
    assert tunnelproto.split_host_port(target) == (host, port)


@pytest.mark.parametrize(
    "atyp,addr,target",
    [(1, bytes([192, 0, 2, 1]), "192.0.2.1:80"),
     (3, bytes([11]) + b"example.com", "example.com:80"),
     (4, bytes.fromhex("20010db8000000000000000000000001"), "[2001:db8::1]:80")],
)
def test_socks_handshake(atyp, addr, target):
    async def main():
        reader = asyncio.StreamReader()
        reader.feed_data(bytes([5, 1, 0]) + bytes([5, 1, 0, atyp]) + addr + struct.pack(">H", 80))
        written = bytearray()

        class W:
            def write(self, b):
                written.extend(b)

        assert await socks_handshake(reader, W()) == target
        assert bytes(written) == bytes([5, 0])

    asyncio.run(main())


@pytest.mark.parametrize(
    "c", json.loads((VECTORS / "connect_meta.json").read_text())["cases"], ids=lambda c: c["name"]
)
def test_validate_meta(c):
    meta = c["meta"] or {}
    if c["status"] == 200:
        assert tunnelproto.validate_meta(meta) == (meta["role"], meta["endpoint"])
    else:
        with pytest.raises(ValueError):
            tunnelproto.validate_meta(meta)
