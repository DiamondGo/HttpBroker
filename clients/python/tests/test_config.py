"""docs/vectors/config.json against the Python configuration loader."""

import json
from pathlib import Path

import pytest

from httpbroker import config

ROOT = Path(__file__).resolve().parents[3]
VECTORS = json.loads((ROOT / "docs" / "vectors" / "config.json").read_text())


@pytest.mark.parametrize("c", VECTORS["files"], ids=lambda c: c["path"])
def test_reads_files_like_go(c):
    values, _ = config.load(str(ROOT / c["path"]), c["role"])
    assert values == c["values"]


@pytest.mark.parametrize("c", VECTORS["invalid"], ids=lambda c: c["name"])
def test_refuses_what_go_refuses(c, tmp_path):
    path = tmp_path / "c.yaml"
    path.write_text(c["content"])
    with pytest.raises(config.ConfigError):
        config.load(str(path), c["role"])


def test_unknown_and_ignored_keys():
    values, unknown = config.load(str(ROOT / "docs/vectors/config/broker-full.yaml"), "broker")
    assert unknown == ["server.not_a_key"]
    assert config.ignored(values, "broker") == [
        "tunnel.coalesce_window", "tunnel.enable_resume", "tunnel.enable_websocket",
        "tunnel.max_send_bytes", "tunnel.poll_buffer_size", "tunnel.resume_grace",
    ]


@pytest.mark.parametrize("s,ns", [
    ("0", 0), ("1.5s", 1_500_000_000), ("1m30s", 90_000_000_000), ("-2ms", -2_000_000),
    ("500us", 500_000), ("3µs", 3_000), ("1h2m", 3_720_000_000_000), (".5s", 500_000_000),
])
def test_parse_duration(s, ns):
    assert config.parse_duration(s) == ns


@pytest.mark.parametrize("s", ["", "5", "fast", "5 seconds", "1x", ".s", "-"])
def test_parse_duration_rejects(s):
    with pytest.raises(config.ConfigError):
        config.parse_duration(s)
