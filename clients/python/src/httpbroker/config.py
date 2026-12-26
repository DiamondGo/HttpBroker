"""The Go programs' YAML configuration files (configs/*.yaml), read the way
they read them: docs/vectors/config.json pins that down."""

from __future__ import annotations

import decimal
import math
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
_MAX_I64 = 1 << 63


class ConfigError(ValueError):
    pass


def parse_duration(orig: str) -> int:
    """Go's time.ParseDuration, in nanoseconds."""
    bad = ConfigError(f"invalid duration {orig!r}")
    s, neg = orig, False
    if s[:1] in ("-", "+") and s:
        neg, s = s[0] == "-", s[1:]
    if s == "0":
        return 0
    if not s:
        raise bad
    d = 0
    while s:
        if not (s[0] == "." or s[0].isdigit() and s[0].isascii()):
            raise bad
        i = _digits(s)
        pre = i > 0
        v = 0
        for c in s[:i]:
            v = v * 10 + ord(c) - 48
            if v > _MAX_I64:
                raise bad
        s = s[i:]
        f, scale, post = 0, 1.0, False
        if s[:1] == ".":
            s = s[1:]
            i = _digits(s)
            post = i > 0
            overflow = False
            for c in s[:i]:
                if overflow:
                    continue
                if f > (_MAX_I64 - 1) // 10:
                    overflow = True
                    continue
                y = f * 10 + ord(c) - 48
                if y > _MAX_I64:
                    overflow = True
                    continue
                f, scale = y, scale * 10
            s = s[i:]
        if not pre and not post:
            raise bad
        i = 0
        while i < len(s) and not (s[i] == "." or "0" <= s[i] <= "9"):
            i += 1
        unit = _UNITS.get(s[:i])
        if unit is None:
            raise bad
        s = s[i:]
        if v > _MAX_I64 // unit:
            raise bad
        v *= unit
        if f > 0:
            v += int(float(f) * (float(unit) / scale))
            if v > _MAX_I64:
                raise bad
        d += v
        if d > _MAX_I64:
            raise bad
    if neg:
        return -d
    if d > _MAX_I64 - 1:
        raise bad
    return d


def _digits(s: str) -> int:
    i = 0
    while i < len(s) and "0" <= s[i] <= "9":
        i += 1
    return i


def seconds(ns: int) -> float:
    """time.Duration.Seconds(), computed the same way."""
    whole, rest = divmod(abs(ns), 1_000_000_000)
    return (1 if ns >= 0 else -1) * (whole + rest / 1e9)


def _underscore_ok(s: str) -> bool:
    saw, i = "^", 0
    if s[:1] in ("+", "-") and s:
        s = s[1:]
    hexa = False
    if len(s) >= 2 and s[0] == "0" and s[1].lower() in "box":
        i, saw, hexa = 2, "0", s[1].lower() == "x"
    for c in s[i:]:
        if "0" <= c <= "9" or hexa and "a" <= c.lower() <= "f":
            saw = "0"
        elif c == "_":
            if saw != "0":
                return False
            saw = "_"
        elif saw == "_":
            return False
        else:
            saw = "!"
    return saw != "_"


def parse_uint(s0: str) -> int | None:
    """Go's strconv.ParseUint(s, 0, 64)."""
    s, base = s0, 10
    if not s:
        return None
    if s[0] == "0":
        if len(s) >= 3 and s[1].lower() in "box":
            base, s = {"b": 2, "o": 8, "x": 16}[s[1].lower()], s[2:]
        else:
            base, s = 8, s[1:]
    n, underscores = 0, False
    for c in s:
        if c == "_":
            underscores = True
            continue
        d = int(c, 36) if c.isascii() and c.isalnum() else 99
        if d >= base:
            return None
        n = n * base + d
    if underscores and not _underscore_ok(s0) or n >= 1 << 64:
        return None
    return n


def parse_int(s: str) -> int | None:
    """Go's strconv.ParseInt(s, 0, 64)."""
    neg = s[:1] == "-"
    u = parse_uint(s[1:] if s[:1] in ("+", "-") else s)
    if u is None or u > _MAX_I64 - (0 if neg else 1):
        return None
    return -u if neg else u


def format_float(f: float) -> str:
    """Go's strconv.FormatFloat(f, 'f', -1, 64)."""
    if math.isnan(f):
        return "NaN"
    if math.isinf(f):
        return "+Inf" if f > 0 else "-Inf"
    out = format(decimal.Decimal(repr(f)), "f")
    return out.rstrip("0").rstrip(".") if "." in out else out


class _Time:
    """A YAML timestamp, which no config field accepts."""


_FLOAT = re.compile(r"[-+]?(\.[0-9]+|[0-9]+(\.[0-9]*)?)([eE][-+]?[0-9]+)?")
_DOT_FLOAT = re.compile(r"\.[0-9](_?[0-9])*([eE][-+]?[0-9]+)?")
_TIMESTAMP = re.compile(r"([0-9]{4})-([0-9]{1,2})-([0-9]{1,2})"
                        r"(?:[Tt]([0-9]{1,2}):([0-9]{1,2}):([0-9]{1,2})(?:\.[0-9]+)?(?:Z|[+-][0-9]{2}:[0-9]{2})"
                        r"| ([0-9]{1,2}):([0-9]{1,2}):([0-9]{1,2})(?:\.[0-9]+)?)?")
_DAYS = [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]


def _timestamp(s: str) -> bool:
    """Whether yaml.v3 reads a plain scalar as a timestamp (time.Parse with
    its four layouts)."""
    m = _TIMESTAMP.fullmatch(s)
    if not m:
        return False
    y, mo, d = (int(g) for g in m.groups()[:3])
    h, mi, sec = (int(g or 0) for g in (m.group(4) or m.group(7), m.group(5) or m.group(8),
                                        m.group(6) or m.group(9)))
    leap = y % 4 == 0 and (y % 100 != 0 or y % 400 == 0)
    return (1 <= mo <= 12 and 1 <= d <= _DAYS[mo - 1] + (mo == 2 and leap)
            and h < 24 and mi < 60 and sec < 60)
_PLAIN = {
    "~": None, "null": None, "Null": None, "NULL": None, "": None,
    "true": True, "True": True, "TRUE": True, "false": False, "False": False, "FALSE": False,
    **dict.fromkeys([".inf", ".Inf", ".INF", "+.inf", "+.Inf", "+.INF"], math.inf),
    **dict.fromkeys(["-.inf", "-.Inf", "-.INF"], -math.inf),
    **dict.fromkeys([".nan", ".NaN", ".NAN"], math.nan),
}


def _float(s: str) -> float | None:
    f = float(s)
    return None if math.isinf(f) else f


def resolve(s: str) -> Any:
    """A plain scalar's value, by yaml.v3's rules (which the Go programs use):
    YAML 1.2 booleans and nulls, Go integer literals (0755 is octal), floats,
    timestamps; anything else is a string."""
    if s in _PLAIN:
        return _PLAIN[s]
    c = s[:1]
    if c == "." and _DOT_FLOAT.fullmatch(s):
        return _float(s.replace("_", ""))
    if c in ("+", "-") or "0" <= c <= "9":
        if "0" <= c <= "9" and _timestamp(s):
            return _Time()
        plain = s.replace("_", "")
        for parse in (parse_int, parse_uint):
            if (n := parse(plain)) is not None:
                return n
        if _FLOAT.fullmatch(plain) and (f := _float(plain)) is not None:
            return f
    return s


class _Loader(yaml.SafeLoader):
    """Tags plain scalars _PLAIN_TAG, for resolve() to read."""

    yaml_implicit_resolvers: dict = {}


_PLAIN_TAG = "!httpbroker/plain"
_STR_TAG = "tag:yaml.org,2002:str"
_Loader.add_implicit_resolver(_PLAIN_TAG, re.compile(r".*", re.S), None)
_Loader.add_implicit_resolver(_PLAIN_TAG, re.compile(r""), [""])


def _value(node: yaml.Node, path: str, open_nodes: set[int]) -> Any:
    """A node's value as yaml.v3 decodes it into Go's map[string]any."""
    if isinstance(node, yaml.ScalarNode):
        if node.style is not None or node.tag == _STR_TAG:
            return node.value
        return resolve(node.value)
    if id(node) in open_nodes:
        raise ConfigError(f"{path or 'document'}: anchor value contains itself")
    open_nodes.add(id(node))
    try:
        if isinstance(node, yaml.SequenceNode):
            return [_value(n, path, open_nodes) for n in node.value]
        out: dict[str, Any] = {}
        merged: dict[str, Any] = {}
        for k, v in node.value:
            if not isinstance(k, yaml.ScalarNode):
                raise ConfigError(f"{path}: mapping keys must be scalars")
            if k.style is None and k.value == "<<":
                sources = v.value if isinstance(v, yaml.SequenceNode) else [v]
                for src in sources:
                    val = _value(src, path, open_nodes)
                    if not isinstance(val, dict):
                        raise ConfigError(f"{path}: merge (<<) needs mappings")
                    for mk, mv in val.items():
                        merged.setdefault(mk, mv)
                continue
            key = k.value
            if key in out:
                raise ConfigError(f"{path}{key}: mapping key already defined")
            out[key] = _value(v, f"{path}{key}.", open_nodes)
        return {**merged, **out}
    finally:
        open_nodes.discard(id(node))


def _convert(key: str, kind: str, v: Any) -> Any:
    """mapstructure's weakly typed decoding, which viper uses."""
    bad = ConfigError(f"{key}: cannot read {v!r} as {kind}")
    if kind == STR:
        if isinstance(v, bool):
            return "1" if v else "0"
        if isinstance(v, int):
            return str(v)
        if isinstance(v, float):
            return format_float(v)
        if isinstance(v, str):
            return v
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
    if kind == DUR and isinstance(v, str):
        try:
            return seconds(parse_duration(v))
        except ConfigError:
            raise ConfigError(f"{key}: invalid duration {v!r}") from None
    if isinstance(v, bool):
        n = int(v)
    elif isinstance(v, int):
        n = v - (1 << 64) if v >= _MAX_I64 else v
    elif isinstance(v, float):
        if not (math.isfinite(v) and -_MAX_I64 <= v < _MAX_I64):
            raise ConfigError(f"{key}: {v!r} is out of range")
        n = int(v)
    elif isinstance(v, str):
        parsed = parse_int(v or "0")
        if parsed is None:
            raise bad
        n = parsed
    else:
        raise bad
    return seconds(n) if kind == DUR else n


ZERO = {STR: "", BOOL: False, INT: 0, DUR: 0}


def load(path: str, role: str) -> tuple[dict[str, Any], list[str]]:
    """Every key of role's schema read from path (its zero value if absent),
    and the keys found that are not in the schema."""
    with open(path, encoding="utf-8") as f:
        return parse(f.read(), role, path)


def parse(content: str, role: str, name: str = "config") -> tuple[dict[str, Any], list[str]]:
    try:
        node = next(yaml.compose_all(content, Loader=_Loader), None)
    except yaml.YAMLError as e:
        raise ConfigError(f"{name}: {e}") from None
    doc = None if node is None else _value(node, "", set())
    if doc is None:
        doc = {}
    if not isinstance(doc, dict):
        raise ConfigError(f"{name}: the top level must be a mapping")
    flat: dict[str, Any] = {}

    def walk(prefix: str, node: dict) -> None:
        for k, v in node.items():
            key = f"{prefix}{k.lower()}"
            if isinstance(v, dict):
                walk(key + ".", v)
            else:
                flat.setdefault(key, v)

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
        parts = key.split(".")
        for field in (".".join(parts[:i]) for i in range(1, len(parts))):
            if field in schema:
                raise ConfigError(f"{field}: expected a value, got a mapping")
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
