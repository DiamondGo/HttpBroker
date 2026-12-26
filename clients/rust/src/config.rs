//! The Go programs' YAML configuration files (configs/*.yaml), read the way
//! they read them: docs/vectors/config.json pins that down.

use std::collections::BTreeMap;

use serde_yaml::Value as Yaml;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Str,
    Bool,
    Int,
    Duration,
}

/// A value read from a config file. Durations are in seconds.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Str(String),
    Bool(bool),
    Int(i64),
    Seconds(f64),
}

impl Value {
    fn zero(kind: Kind) -> Value {
        match kind {
            Kind::Str => Value::Str(String::new()),
            Kind::Bool => Value::Bool(false),
            Kind::Int => Value::Int(0),
            Kind::Duration => Value::Seconds(0.0),
        }
    }

    fn is_zero(&self) -> bool {
        match self {
            Value::Str(s) => s.is_empty(),
            Value::Bool(b) => !b,
            Value::Int(i) => *i == 0,
            Value::Seconds(s) => *s == 0.0,
        }
    }
}

use Kind::{Bool, Duration, Int, Str};

const CLIENT: &[(&str, Kind, bool)] = &[
    ("broker.url", Str, true),
    ("broker.endpoint", Str, true),
    ("broker.insecure_skip_verify", Bool, true),
    ("broker.auth_token", Str, true),
    ("transport.poll_interval", Duration, false),
    ("transport.retry_backoff", Duration, true),
    ("transport.coalesce_window", Duration, false),
    ("transport.poll_mode", Str, true),
    ("transport.poll_grace", Duration, false),
    ("transport.upload_stream_preference", Str, false),
    ("transport.upload_probe_timeout", Duration, false),
    ("transport.prefer_websocket", Bool, false),
    ("transport.prefer_resume", Bool, false),
    ("logging.level", Str, true),
];

const BROKER: &[(&str, Kind, bool)] = &[
    ("server.listen", Str, true),
    ("server.tls.enabled", Bool, true),
    ("server.tls.cert_file", Str, true),
    ("server.tls.key_file", Str, true),
    ("server.status_endpoint_enabled", Bool, true),
    ("server.unauthorized_redirect.enabled", Bool, true),
    ("server.unauthorized_redirect.url", Str, true),
    ("tunnel.poll_timeout", Duration, true),
    ("tunnel.session_timeout", Duration, true),
    ("tunnel.coalesce_window", Duration, false),
    ("tunnel.poll_buffer_size", Int, false),
    ("tunnel.max_send_bytes", Int, false),
    ("tunnel.high_water_warn", Int, false),
    ("tunnel.poll_mode", Str, true),
    ("tunnel.enable_websocket", Bool, false),
    ("tunnel.enable_resume", Bool, false),
    ("tunnel.resume_grace", Duration, false),
    ("auth.enabled", Bool, true),
    ("auth.token", Str, true),
    ("logging.level", Str, true),
];

const CONSUMER: &[(&str, Kind, bool)] = &[("socks5.listen", Str, true)];
const PROVIDER: &[(&str, Kind, bool)] =
    &[("provider.scrub_headers", Bool, false), ("provider.dial_timeout", Duration, true)];

/// Every key of a role's file: its kind and whether this implementation
/// acts on it (the rest are accepted and ignored).
pub fn schema(role: &str) -> Vec<(&'static str, Kind, bool)> {
    match role {
        "broker" => BROKER.to_vec(),
        "consumer" => [CLIENT, CONSUMER].concat(),
        _ => [CLIENT, PROVIDER].concat(),
    }
}

/// A config file's keys for one role.
#[derive(Clone, Debug)]
pub struct Config {
    pub role: String,
    pub values: BTreeMap<String, Value>,
    /// Keys found that are not in the schema.
    pub unknown: Vec<String>,
}

impl Config {
    /// Every key at its zero value: running without a file.
    pub fn empty(role: &str) -> Config {
        let values = schema(role).into_iter().map(|(k, kind, _)| (k.to_string(), Value::zero(kind))).collect();
        Config { role: role.into(), values, unknown: Vec::new() }
    }

    pub fn str(&self, key: &str) -> &str {
        match self.values.get(key) {
            Some(Value::Str(s)) => s,
            _ => "",
        }
    }

    pub fn bool(&self, key: &str) -> bool {
        matches!(self.values.get(key), Some(Value::Bool(true)))
    }

    pub fn seconds(&self, key: &str) -> f64 {
        match self.values.get(key) {
            Some(Value::Seconds(s)) => *s,
            _ => 0.0,
        }
    }

    /// Keys set to something other than their zero value that this
    /// implementation does not act on.
    pub fn ignored(&self) -> Vec<String> {
        schema(&self.role)
            .into_iter()
            .filter(|(k, _, supported)| !supported && self.values.get(*k).is_some_and(|v| !v.is_zero()))
            .map(|(k, _, _)| k.to_string())
            .collect()
    }

    /// `stream` or `batch` from a poll_mode key; empty means stream.
    pub fn poll_mode(&self, key: &str) -> Result<&'static str, String> {
        match self.str(key) {
            "" | "stream" => Ok("stream"),
            "batch" => Ok("batch"),
            m => Err(format!("{key} must be 'stream' or 'batch', got {m:?}")),
        }
    }
}

/// logging.level as the Go programs accept it, mapped to the levels here.
pub fn log_level(level: &str) -> Result<&'static str, String> {
    match level.to_ascii_lowercase().as_str() {
        "" | "info" => Ok("info"),
        "debug" => Ok("debug"),
        "warn" | "warning" => Ok("warn"),
        "error" | "dpanic" | "panic" | "fatal" => Ok("error"),
        _ => Err(format!("invalid logging.level {level:?} (want debug, info, warn or error)")),
    }
}

/// Go's time.ParseDuration, in nanoseconds.
pub fn parse_duration(orig: &str) -> Result<i64, String> {
    let bad = || format!("invalid duration {orig:?}");
    let (neg, mut s) = match orig.as_bytes().first() {
        Some(b'-') => (true, &orig[1..]),
        Some(b'+') => (false, &orig[1..]),
        _ => (false, orig),
    };
    if s == "0" {
        return Ok(0);
    }
    if s.is_empty() {
        return Err(bad());
    }
    let mut total: i128 = 0;
    while !s.is_empty() {
        let num_end = s.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(s.len());
        let (num, rest) = s.split_at(num_end);
        if num.is_empty() || num == "." || num.matches('.').count() > 1 {
            return Err(bad());
        }
        let unit_end = rest.find(|c: char| c.is_ascii_digit() || c == '.').unwrap_or(rest.len());
        let (unit, rest) = rest.split_at(unit_end);
        let scale: i128 = match unit {
            "ns" => 1,
            "us" | "µs" | "μs" => 1_000,
            "ms" => 1_000_000,
            "s" => 1_000_000_000,
            "m" => 60_000_000_000,
            "h" => 3_600_000_000_000,
            _ => return Err(bad()),
        };
        let (whole, frac) = num.split_once('.').unwrap_or((num, ""));
        let whole: i128 = if whole.is_empty() { 0 } else { whole.parse().map_err(|_| bad())? };
        total += whole * scale;
        if !frac.is_empty() {
            let f: i128 = frac.parse().map_err(|_| bad())?;
            total += f * scale / 10i128.pow(frac.len() as u32);
        }
        s = rest;
    }
    let total = if neg { -total } else { total };
    i64::try_from(total).map_err(|_| bad())
}

/// time.Duration.Seconds(), computed the same way.
pub fn seconds(ns: i64) -> f64 {
    let (whole, rest) = (ns.unsigned_abs() / 1_000_000_000, ns.unsigned_abs() % 1_000_000_000);
    let s = whole as f64 + rest as f64 / 1e9;
    if ns < 0 { -s } else { s }
}

fn scalar_string(v: &Yaml) -> Option<String> {
    match v {
        Yaml::String(s) => Some(s.clone()),
        Yaml::Bool(b) => Some(if *b { "1" } else { "0" }.into()),
        Yaml::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// mapstructure's weakly typed decoding, which viper uses.
fn convert(key: &str, kind: Kind, v: &Yaml) -> Result<Value, String> {
    let bad = || format!("{key}: cannot read {v:?} as {kind:?}");
    match kind {
        Kind::Str => scalar_string(v).map(Value::Str).ok_or_else(bad),
        Kind::Bool => match v {
            Yaml::Bool(b) => Ok(Value::Bool(*b)),
            Yaml::Number(n) => Ok(Value::Bool(n.as_f64().is_some_and(|f| f != 0.0))),
            Yaml::String(s) => match s.as_str() {
                "1" | "t" | "T" | "TRUE" | "true" | "True" => Ok(Value::Bool(true)),
                "" | "0" | "f" | "F" | "FALSE" | "false" | "False" => Ok(Value::Bool(false)),
                _ => Err(bad()),
            },
            _ => Err(bad()),
        },
        Kind::Int => match v {
            Yaml::Bool(b) => Ok(Value::Int(i64::from(*b))),
            Yaml::Number(n) => n.as_i64().map(Value::Int).ok_or_else(bad),
            Yaml::String(s) => s.parse().map(Value::Int).map_err(|_| bad()),
            _ => Err(bad()),
        },
        Kind::Duration => match v {
            Yaml::Number(n) => n.as_i64().map(|ns| Value::Seconds(seconds(ns))).ok_or_else(bad),
            Yaml::String(s) => {
                parse_duration(s).map(|ns| Value::Seconds(seconds(ns))).map_err(|e| format!("{key}: {e}"))
            }
            _ => Err(bad()),
        },
    }
}

fn flatten(prefix: &str, node: &serde_yaml::Mapping, out: &mut BTreeMap<String, Yaml>) {
    for (k, v) in node {
        let name = scalar_string(k).unwrap_or_default().to_lowercase();
        let key = if prefix.is_empty() { name } else { format!("{prefix}.{name}") };
        match v {
            Yaml::Mapping(m) => flatten(&key, m, out),
            _ => {
                out.insert(key, v.clone());
            }
        }
    }
}

/// Parses a config file's content for a role.
pub fn parse(content: &str, role: &str) -> Result<Config, String> {
    let doc: Yaml = serde_yaml::from_str(content).map_err(|e| e.to_string())?;
    let mut flat = BTreeMap::new();
    match &doc {
        Yaml::Null => {}
        Yaml::Mapping(m) => flatten("", m, &mut flat),
        _ => return Err("the top level must be a mapping".into()),
    }
    let schema = schema(role);
    let mut sections = std::collections::BTreeSet::new();
    for (k, _, _) in &schema {
        let mut parts: Vec<&str> = k.split('.').collect();
        while parts.len() > 1 {
            parts.pop();
            sections.insert(parts.join("."));
        }
    }
    let mut values = BTreeMap::new();
    for (key, kind, _) in &schema {
        let v = match flat.get(*key) {
            None | Some(Yaml::Null) => Value::zero(*kind),
            Some(v) => convert(key, *kind, v)?,
        };
        values.insert(key.to_string(), v);
    }
    for (key, v) in &flat {
        if sections.contains(key) && !v.is_null() {
            return Err(format!("{key}: expected a mapping"));
        }
    }
    let unknown = flat.keys().filter(|k| !values.contains_key(*k) && !sections.contains(*k)).cloned().collect();
    Ok(Config { role: role.into(), values, unknown })
}

/// Reads a config file for a role.
pub fn load(path: &str, role: &str) -> Result<Config, String> {
    let content = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
    parse(&content, role).map_err(|e| format!("{path}: {e}"))
}
