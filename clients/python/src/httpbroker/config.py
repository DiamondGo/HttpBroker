"""The Go programs' YAML configuration files (configs/*.yaml), read the way
they read them: docs/vectors/config.json pins that down."""

from __future__ import annotations

import re
from typing import Any

import yaml

STR, BOOL, INT, DUR = "str", "bool", "int", "duration"

_CLIENT = {
    "broker.url": STR,
    "broker.endpoint": STR,
    "broker.insecure_skip_verify": BOOL,
    "broker.auth_token": STR,
    "transport.poll_interval": DUR,
    "transport.retry_backoff": DUR,
    "transport.coalesce_window": DUR,
    "transport.poll_mode": STR,
    "transport.poll_grace": DUR,
    "transport.upload_stream_preference": STR,
    "transport.upload_probe_timeout": DUR,
    "transport.prefer_websocket": BOOL,
    "transport.prefer_resume": BOOL,
    "logging.level": STR,
}

SCHEMA: dict[str, dict[str, str]] = {
    "broker": {
        "server.listen": STR,
        "server.tls.enabled": BOOL,
        "server.tls.cert_file": STR,
        "server.tls.key_file": STR,
        "server.status_endpoint_enabled": BOOL,
        "server.unauthorized_redirect.enabled": BOOL,
        "server.unauthorized_redirect.url": STR,
        "tunnel.poll_timeout": DUR,
        "tunnel.session_timeout": DUR,
        "tunnel.coalesce_window": DUR,
        "tunnel.poll_buffer_size": INT,
        "tunnel.max_send_bytes": INT,
        "tunnel.high_water_warn": INT,
        "tunnel.poll_mode": STR,
        "tunnel.enable_websocket": BOOL,
        "tunnel.enable_resume": BOOL,
        "tunnel.resume_grace": DUR,
        "auth.enabled": BOOL,
        "auth.token": STR,
        "logging.level": STR,
    },
    "consumer": {**_CLIENT, "socks5.listen": STR},
    "provider": {**_CLIENT, "provider.scrub_headers": BOOL, "provider.dial_timeout": DUR},
}

# Keys this implementation reads; the rest are accepted and ignored.
SUPPORTED: dict[str, set[str]] = {
    "broker": {
        "server.listen", "server.tls.enabled", "server.tls.cert_file", "server.tls.key_file",
        "server.status_endpoint_enabled", "server.unauthorized_redirect.enabled",
        "server.unauthorized_redirect.url", "tunnel.poll_timeout", "tunnel.session_timeout",
        "tunnel.poll_mode", "auth.enabled", "auth.token", "logging.level",
    },
    "consumer": {
        "broker.url", "broker.endpoint", "broker.insecure_skip_verify", "broker.auth_token",
        "transport.retry_backoff", "transport.poll_mode", "logging.level", "socks5.listen",
    },
    "provider": {
        "broker.url", "broker.endpoint", "broker.insecure_skip_verify", "broker.auth_token",
        "transport.retry_backoff", "transport.poll_mode", "logging.level", "provider.dial_timeout",
    },
}

LOG_LEVELS = {"debug", "info", "warn", "warning", "error", "dpanic", "panic", "fatal"}

_UNITS = {"ns": 1, "us": 1_000, "µs": 1_000, "μs": 1_000, "ms": 1_000_000,
          "s": 1_000_000_000, "m": 60_000_000_000, "h": 3_600_000_000_000}
_COMPONENT = re.compile(r"([0-9]*(?:\.[0-9]*)?)([a-zµμ]+)")


class ConfigError(ValueError):
    pass


def parse_duration(s: str) -> int:
    """Go's time.ParseDuration, in nanoseconds."""
    orig, sign = s, 1
    if s[:1] in "+-" and s:
        sign, s = (-1 if s[0] == "-" else 1), s[1:]
    if s == "0":
        return 0
    if not s:
        raise ConfigError(f"invalid duration {orig!r}")
    total, pos = 0, 0
    while pos < len(s):
        m = _COMPONENT.match(s, pos)
        if not m or m.group(1) in ("", ".") or m.group(2) not in _UNITS:
            raise ConfigError(f"invalid duration {orig!r}")
        whole, _, frac = m.group(1).partition(".")
        unit = _UNITS[m.group(2)]
        total += int(whole or 0) * unit
        if frac:
            total += int(frac) * unit // 10 ** len(frac)
        pos = m.end()
    return sign * total


def seconds(ns: int) -> float:
    """time.Duration.Seconds(), computed the same way."""
    whole, rest = divmod(abs(ns), 1_000_000_000)
    return (1 if ns >= 0 else -1) * (whole + rest / 1e9)


def _convert(key: str, kind: str, v: Any) -> Any:
    """mapstructure's weakly typed decoding, which viper uses."""
    bad = ConfigError(f"{key}: cannot read {v!r} as {kind}")
    if kind == STR:
        if isinstance(v, bool):
            return "1" if v else "0"
        if isinstance(v, (str, int, float)):
            return str(v)
        raise bad
    if kind == BOOL:
        if isinstance(v, bool):
            return v
        if isinstance(v, (int, float)):
            return v != 0
        if isinstance(v, str):
            if v in ("1", "t", "T", "TRUE", "true", "True"):
                return True
            if v in ("", "0", "f", "F", "FALSE", "false", "False"):
                return False
        raise bad
    if kind == INT:
        if isinstance(v, bool):
            return int(v)
        if isinstance(v, int):
            return v
        if isinstance(v, str):
            try:
                return int(v, 0)
            except ValueError:
                raise bad from None
        raise bad
    if isinstance(v, bool):
        raise bad
    if isinstance(v, int):
        return seconds(v)
    if isinstance(v, str):
        try:
            return seconds(parse_duration(v))
        except ConfigError:
            raise ConfigError(f"{key}: invalid duration {v!r}") from None
    raise bad


ZERO = {STR: "", BOOL: False, INT: 0, DUR: 0}


def load(path: str, role: str) -> tuple[dict[str, Any], list[str]]:
    """Every key of role's schema read from path (its zero value if absent),
    and the keys found that are not in the schema."""
    with open(path, encoding="utf-8") as f:
        try:
            doc = yaml.safe_load(f)
        except yaml.YAMLError as e:
            raise ConfigError(f"{path}: {e}") from None
    if doc is None:
        doc = {}
    if not isinstance(doc, dict):
        raise ConfigError(f"{path}: the top level must be a mapping")
    flat: dict[str, Any] = {}

    def walk(prefix: str, node: dict) -> None:
        for k, v in node.items():
            key = f"{prefix}{str(k).lower()}"
            if isinstance(v, dict):
                walk(key + ".", v)
            else:
                flat[key] = v

    walk("", doc)
    schema = SCHEMA[role]
    sections = {k.rsplit(".", 1)[0] for k in schema} | {k.split(".")[0] for k in schema}
    out: dict[str, Any] = {}
    for key, kind in schema.items():
        v = flat.get(key)
        out[key] = ZERO[kind] if v is None else _convert(key, kind, v)
    for key, v in flat.items():
        if key in sections and v is not None:
            raise ConfigError(f"{key}: expected a mapping, got {v!r}")
    unknown = sorted(k for k in flat if k not in schema and k not in sections)
    return out, unknown


def ignored(values: dict[str, Any], role: str) -> list[str]:
    """Keys set to something other than their zero value that this
    implementation does not act on."""
    return sorted(k for k, v in values.items() if k not in SUPPORTED[role] and v != ZERO[SCHEMA[role][k]])


def poll_mode(values: dict[str, Any], key: str) -> str:
    mode = values[key]
    if mode not in ("", "stream", "batch"):
        raise ConfigError(f"{key} must be 'stream' or 'batch', got {mode!r}")
    return mode or "stream"


def log_level(level: str) -> str:
    if level == "":
        return "info"
    if level.lower() not in LOG_LEVELS:
        raise ConfigError(f"invalid logging.level {level!r} (want debug, info, warn or error)")
    return {"warning": "warn", "dpanic": "error", "panic": "error", "fatal": "error"}.get(
        level.lower(), level.lower())
