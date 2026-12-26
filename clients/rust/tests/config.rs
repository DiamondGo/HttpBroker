//! docs/vectors/config.json against the Rust configuration loader.

use std::path::PathBuf;

use httpbroker::config::{self, Value};

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn vectors() -> serde_json::Value {
    let s = std::fs::read_to_string(root().join("docs/vectors/config.json")).unwrap();
    serde_json::from_str(&s).unwrap()
}

fn as_json(v: &Value) -> serde_json::Value {
    match v {
        Value::Str(s) => s.clone().into(),
        Value::Bool(b) => (*b).into(),
        Value::Int(i) => (*i).into(),
        Value::Seconds(s) => (*s).into(),
    }
}

fn same(a: &serde_json::Value, b: &serde_json::Value) -> bool {
    match (a.as_f64(), b.as_f64()) {
        (Some(x), Some(y)) => x == y,
        _ => a == b,
    }
}

#[test]
fn reads_files_like_go() {
    for c in vectors()["files"].as_array().unwrap() {
        let path = root().join(c["path"].as_str().unwrap());
        let cfg = config::load(path.to_str().unwrap(), c["role"].as_str().unwrap()).unwrap();
        let want = c["values"].as_object().unwrap();
        assert_eq!(cfg.values.len(), want.len(), "{}", c["path"]);
        for (k, w) in want {
            let got = as_json(&cfg.values[k]);
            assert!(same(&got, w), "{} {k}: got {got}, want {w}", c["path"]);
        }
    }
}

#[test]
fn refuses_what_go_refuses() {
    for c in vectors()["invalid"].as_array().unwrap() {
        let r = config::parse(c["content"].as_str().unwrap(), c["role"].as_str().unwrap());
        assert!(r.is_err(), "{} parsed", c["name"]);
    }
}

#[test]
fn unknown_and_ignored_keys() {
    let path = root().join("docs/vectors/config/broker-full.yaml");
    let cfg = config::load(path.to_str().unwrap(), "broker").unwrap();
    assert_eq!(cfg.unknown, ["server.not_a_key"]);
    let mut ignored = cfg.ignored();
    ignored.sort();
    assert_eq!(
        ignored,
        [
            "tunnel.coalesce_window",
            "tunnel.enable_resume",
            "tunnel.enable_websocket",
            "tunnel.max_send_bytes",
            "tunnel.poll_buffer_size",
            "tunnel.resume_grace"
        ]
    );
}

#[test]
fn parse_duration() {
    for (s, ns) in [
        ("0", 0),
        ("1.5s", 1_500_000_000),
        ("1m30s", 90_000_000_000),
        ("-2ms", -2_000_000),
        ("500us", 500_000),
        ("3µs", 3_000),
        ("1h2m", 3_720_000_000_000),
        (".5s", 500_000_000),
    ] {
        assert_eq!(config::parse_duration(s), Ok(ns), "{s}");
    }
    for s in ["", "5", "fast", "5 seconds", "1x", ".s", "-"] {
        assert!(config::parse_duration(s).is_err(), "{s}");
    }
}

#[test]
fn scalars_like_go() {
    let mut wrong = Vec::new();
    for c in vectors()["scalars"].as_array().unwrap() {
        let plain = c["plain"].as_str().unwrap();
        let want = (c["type"].as_str().unwrap(), c["value"].as_str().unwrap().to_string());
        let got = config::describe_scalar(plain);
        if got != want {
            wrong.push(format!("{plain:?}: got {got:?}, want {want:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
