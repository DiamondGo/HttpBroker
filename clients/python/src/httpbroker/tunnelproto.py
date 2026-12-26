"""HttpBroker's application protocol on top of pollmux (docs/PROTOCOL.md)."""

from __future__ import annotations

META_ROLE = "role"
META_ENDPOINT = "endpoint"
ROLE_CONSUMER = "consumer"
ROLE_PROVIDER = "provider"

MAX_ENDPOINT_NAME_LEN = 128
MAX_TARGET_LEN = 255


class TargetTooLong(ValueError):
    pass


def meta(role: str, endpoint: str) -> dict[str, str]:
    return {META_ROLE: role, META_ENDPOINT: endpoint}


def encode_target(target: str) -> bytes:
    """The stream header for target: one length byte, then the address (§6.1)."""
    raw = target.encode()
    if len(raw) > MAX_TARGET_LEN:
        raise TargetTooLong(f"target address too long ({len(raw)} bytes, max {MAX_TARGET_LEN}): {target}")
    return bytes([len(raw)]) + raw


async def read_target(stream) -> str:
    """Read exactly one stream header from a pollmux.Stream."""
    n = (await stream.readexactly(1))[0]
    return (await stream.readexactly(n)).decode() if n else ""


def join_host_port(host: str, port: int) -> str:
    """Go's net.JoinHostPort: brackets around IPv6 literals."""
    return f"[{host}]:{port}" if ":" in host else f"{host}:{port}"


def split_host_port(target: str) -> tuple[str, int]:
    host, sep, port = target.rpartition(":")
    if not sep or not port.isdigit():
        raise ValueError(f"invalid target {target!r}")
    if host.startswith("[") and host.endswith("]"):
        host = host[1:-1]
    return host, int(port)
