//! The Go programs' YAML configuration files (configs/*.yaml), read the way
//! they read them: docs/vectors/config.json pins that down.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use yaml_rust2::parser::{Event, MarkedEventReceiver, Parser, Tag};
use yaml_rust2::scanner::{Marker, TScalarStyle};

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
    ("transport.poll_interval", Duration, true),
    ("transport.retry_backoff", Duration, true),
    ("transport.coalesce_window", Duration, true),
    ("transport.poll_mode", Str, true),
    ("transport.poll_grace", Duration, true),
    ("transport.upload_stream_preference", Str, true),
    ("transport.upload_probe_timeout", Duration, true),
    ("transport.prefer_websocket", Bool, true),
    ("transport.prefer_resume", Bool, true),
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
    ("tunnel.coalesce_window", Duration, true),
    ("tunnel.poll_buffer_size", Int, true),
    ("tunnel.max_send_bytes", Int, true),
    ("tunnel.high_water_warn", Int, true),
    ("tunnel.poll_mode", Str, true),
    ("tunnel.enable_websocket", Bool, true),
    ("tunnel.enable_resume", Bool, true),
    ("tunnel.resume_grace", Duration, true),
    ("auth.enabled", Bool, true),
    ("auth.token", Str, true),
    ("logging.level", Str, true),
];

const CONSUMER: &[(&str, Kind, bool)] = &[("socks5.listen", Str, true)];
const PROVIDER: &[(&str, Kind, bool)] =
    &[("provider.scrub_headers", Bool, true), ("provider.dial_timeout", Duration, true)];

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

    pub fn int(&self, key: &str) -> i64 {
        match self.values.get(key) {
            Some(Value::Int(i)) => *i,
            _ => 0,
        }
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

const MAX_I64: u64 = 1 << 63;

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
    let mut d: u64 = 0;
    while !s.is_empty() {
        let b = s.as_bytes();
        if !(b[0] == b'.' || b[0].is_ascii_digit()) {
            return Err(bad());
        }
        let i = digits(s);
        let pre = i > 0;
        let mut v: u64 = 0;
        for c in s[..i].bytes() {
            if v > MAX_I64 / 10 {
                return Err(bad());
            }
            v = v * 10 + u64::from(c - b'0');
            if v > MAX_I64 {
                return Err(bad());
            }
        }
        s = &s[i..];
        let (mut f, mut scale, mut post) = (0u64, 1f64, false);
        if let Some(rest) = s.strip_prefix('.') {
            let i = digits(rest);
            post = i > 0;
            let mut overflow = false;
            for c in rest[..i].bytes() {
                if overflow {
                    continue;
                }
                if f > (MAX_I64 - 1) / 10 {
                    overflow = true;
                    continue;
                }
                let y = f * 10 + u64::from(c - b'0');
                if y > MAX_I64 {
                    overflow = true;
                    continue;
                }
                f = y;
                scale *= 10.0;
            }
            s = &rest[i..];
        }
        if !pre && !post {
            return Err(bad());
        }
        let i = s.find(|c: char| c == '.' || c.is_ascii_digit()).unwrap_or(s.len());
        let unit: u64 = match &s[..i] {
            "ns" => 1,
            "us" | "µs" | "μs" => 1_000,
            "ms" => 1_000_000,
            "s" => 1_000_000_000,
            "m" => 60_000_000_000,
            "h" => 3_600_000_000_000,
            _ => return Err(bad()),
        };
        s = &s[i..];
        if v > MAX_I64 / unit {
            return Err(bad());
        }
        v *= unit;
        if f > 0 {
            v += (f as f64 * (unit as f64 / scale)) as u64;
            if v > MAX_I64 {
                return Err(bad());
            }
        }
        d += v;
        if d > MAX_I64 {
            return Err(bad());
        }
    }
    if neg {
        return Ok((d as i64).wrapping_neg());
    }
    i64::try_from(d).map_err(|_| bad())
}

fn digits(s: &str) -> usize {
    s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len())
}

/// time.Duration.Seconds(), computed the same way.
pub fn seconds(ns: i64) -> f64 {
    let (whole, rest) = (ns.unsigned_abs() / 1_000_000_000, ns.unsigned_abs() % 1_000_000_000);
    let s = whole as f64 + rest as f64 / 1e9;
    if ns < 0 { -s } else { s }
}

fn underscore_ok(s: &str) -> bool {
    let s = s.strip_prefix(['+', '-']).unwrap_or(s).as_bytes();
    let (mut saw, mut i, mut hex) = (b'^', 0, false);
    if s.len() >= 2 && s[0] == b'0' && matches!(s[1].to_ascii_lowercase(), b'b' | b'o' | b'x') {
        (i, saw, hex) = (2, b'0', s[1].eq_ignore_ascii_case(&b'x'));
    }
    for &c in &s[i..] {
        if c.is_ascii_digit() || hex && c.is_ascii_hexdigit() {
            saw = b'0';
        } else if c == b'_' {
            if saw != b'0' {
                return false;
            }
            saw = b'_';
        } else if saw == b'_' {
            return false;
        } else {
            saw = b'!';
        }
    }
    saw != b'_'
}

/// Go's strconv.ParseUint(s, 0, 64).
pub fn parse_uint(s0: &str) -> Option<u64> {
    let mut s = s0.as_bytes();
    let first = *s.first()?;
    let mut base = 10;
    if first == b'0' {
        match s.get(1).map(u8::to_ascii_lowercase) {
            Some(p @ (b'b' | b'o' | b'x')) if s.len() >= 3 => {
                base = match p {
                    b'b' => 2,
                    b'o' => 8,
                    _ => 16,
                };
                s = &s[2..];
            }
            _ => {
                base = 8;
                s = &s[1..];
            }
        }
    }
    let (mut n, mut underscores) = (0u64, false);
    for &c in s {
        if c == b'_' {
            underscores = true;
            continue;
        }
        let d = (c as char).to_digit(36).filter(|d| *d < base)?;
        n = n.checked_mul(u64::from(base))?.checked_add(u64::from(d))?;
    }
    if underscores && !underscore_ok(s0) {
        return None;
    }
    Some(n)
}

/// Go's strconv.ParseInt(s, 0, 64).
pub fn parse_int(s: &str) -> Option<i64> {
    let (neg, digits) = match s.as_bytes().first() {
        Some(b'-') => (true, &s[1..]),
        Some(b'+') => (false, &s[1..]),
        _ => (false, s),
    };
    let u = parse_uint(digits)?;
    if neg { (u <= MAX_I64).then(|| (u as i64).wrapping_neg()) } else { i64::try_from(u).ok() }
}

/// Go's strconv.FormatFloat(f, 'f', -1, 64).
fn format_float(f: f64) -> String {
    if f.is_nan() {
        "NaN".into()
    } else if f.is_infinite() {
        if f > 0.0 { "+Inf" } else { "-Inf" }.into()
    } else {
        f.to_string()
    }
}

/// A YAML value as yaml.v3 decodes it into Go's map[string]any.
#[derive(Clone, Debug)]
enum Node {
    Null,
    Bool(bool),
    Int(i64),
    Uint(u64),
    Float(f64),
    Str(String),
    Time,
    Seq(Vec<Node>),
    Map(Vec<(String, Node)>),
}

/// `[-+]?(\.[0-9]+|[0-9]+(\.[0-9]*)?)([eE][-+]?[0-9]+)?`, yaml.v3's float syntax.
fn yaml_float(s: &str) -> bool {
    let s = s.strip_prefix(['+', '-']).unwrap_or(s);
    let (mantissa, exp) = match s.find(['e', 'E']) {
        Some(i) => (&s[..i], Some(&s[i + 1..])),
        None => (s, None),
    };
    let (whole, frac) = mantissa.split_once('.').map_or((mantissa, None), |(w, f)| (w, Some(f)));
    let all_digits = |t: &str| t.bytes().all(|c| c.is_ascii_digit());
    let mantissa_ok = match frac {
        None => !whole.is_empty() && all_digits(whole),
        Some(f) if whole.is_empty() => !f.is_empty() && all_digits(f),
        Some(f) => all_digits(whole) && all_digits(f),
    };
    let exp_ok = exp.is_none_or(|e| {
        let e = e.strip_prefix(['+', '-']).unwrap_or(e);
        !e.is_empty() && all_digits(e)
    });
    mantissa_ok && exp_ok
}

/// `\.[0-9](_?[0-9])*([eE][-+]?[0-9]+)?`: what strconv.ParseFloat takes
/// from a scalar starting with a dot.
fn dot_float(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() < 2 || !b[1].is_ascii_digit() {
        return false;
    }
    let mut i = 2;
    while i < b.len() {
        if b[i].is_ascii_digit() {
            i += 1;
        } else if b[i] == b'_' && b.get(i + 1).is_some_and(u8::is_ascii_digit) {
            i += 2;
        } else {
            break;
        }
    }
    if i == b.len() {
        return true;
    }
    if !matches!(b[i], b'e' | b'E') {
        return false;
    }
    let e = s[i + 1..].strip_prefix(['+', '-']).unwrap_or(&s[i + 1..]);
    !e.is_empty() && e.bytes().all(|c| c.is_ascii_digit())
}

fn finite(s: &str) -> Option<f64> {
    s.parse::<f64>().ok().filter(|f| f.is_finite())
}

fn number(s: &str, min: usize, max: usize) -> Option<(u32, &str)> {
    let n = digits(s);
    (min..=max).contains(&n).then(|| (s[..n].parse().unwrap(), &s[n..]))
}

fn clock(s: &str) -> Option<&str> {
    let (h, s) = number(s, 1, 2)?;
    let (m, s) = number(s.strip_prefix(':')?, 1, 2)?;
    let (sec, s) = number(s.strip_prefix(':')?, 1, 2)?;
    if h > 23 || m > 59 || sec > 59 {
        return None;
    }
    match s.strip_prefix('.') {
        Some(f) if digits(f) > 0 => Some(&f[digits(f)..]),
        Some(_) => None,
        None => Some(s),
    }
}

/// Whether yaml.v3 reads a plain scalar as a timestamp (time.Parse with
/// its four layouts).
fn timestamp(s: &str) -> bool {
    let date = || {
        let (y, s) = number(s, 4, 4)?;
        let (m, s) = number(s.strip_prefix('-')?, 1, 2)?;
        let (d, s) = number(s.strip_prefix('-')?, 1, 2)?;
        let leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
        let days = [31, if leap { 29 } else { 28 }, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
        ((1..=12).contains(&m) && d >= 1 && d <= days[m as usize - 1]).then_some(s)
    };
    let Some(rest) = date() else { return false };
    if rest.is_empty() {
        return true;
    }
    if let Some(t) = rest.strip_prefix(' ') {
        return clock(t) == Some("");
    }
    let Some(t) = rest.strip_prefix(['T', 't']) else { return false };
    match clock(t) {
        Some("Z") => true,
        Some(z) => {
            let z = z.as_bytes();
            z.len() == 6
                && matches!(z[0], b'+' | b'-')
                && z[1..3].iter().all(u8::is_ascii_digit)
                && z[3] == b':'
                && z[4..6].iter().all(u8::is_ascii_digit)
        }
        None => false,
    }
}

/// A plain scalar's value, by yaml.v3's rules (which the Go programs use):
/// YAML 1.2 booleans and nulls, Go integer literals (0755 is octal), floats,
/// timestamps; anything else is a string.
fn resolve(s: &str) -> Node {
    match s {
        "" | "~" | "null" | "Null" | "NULL" => return Node::Null,
        "true" | "True" | "TRUE" => return Node::Bool(true),
        "false" | "False" | "FALSE" => return Node::Bool(false),
        ".inf" | ".Inf" | ".INF" | "+.inf" | "+.Inf" | "+.INF" => return Node::Float(f64::INFINITY),
        "-.inf" | "-.Inf" | "-.INF" => return Node::Float(f64::NEG_INFINITY),
        ".nan" | ".NaN" | ".NAN" => return Node::Float(f64::NAN),
        _ => {}
    }
    let first = s.as_bytes()[0];
    if first == b'.'
        && dot_float(s)
        && let Some(f) = finite(&s.replace('_', ""))
    {
        return Node::Float(f);
    }
    if first == b'+' || first == b'-' || first.is_ascii_digit() {
        if first.is_ascii_digit() && timestamp(s) {
            return Node::Time;
        }
        let plain = s.replace('_', "");
        if let Some(i) = parse_int(&plain) {
            return Node::Int(i);
        }
        if let Some(u) = parse_uint(&plain) {
            return Node::Uint(u);
        }
        if yaml_float(&plain)
            && let Some(f) = finite(&plain)
        {
            return Node::Float(f);
        }
    }
    Node::Str(s.into())
}

/// How a plain scalar decodes, as docs/vectors/config.json describes it:
/// its type and its value as text.
#[doc(hidden)]
pub fn describe_scalar(plain: &str) -> (&'static str, String) {
    match resolve(plain) {
        Node::Null => ("null", String::new()),
        Node::Bool(b) => ("bool", b.to_string()),
        Node::Int(i) => ("int", i.to_string()),
        Node::Uint(u) => ("uint", u.to_string()),
        Node::Float(f) => ("float", format_float(f)),
        Node::Str(s) => ("string", s),
        Node::Time => ("timestamp", String::new()),
        Node::Seq(_) | Node::Map(_) => unreachable!("a scalar resolves to a scalar"),
    }
}

#[derive(Default)]
struct Events(Vec<Event>);

impl MarkedEventReceiver for Events {
    fn on_event(&mut self, ev: Event, _: Marker) {
        self.0.push(ev);
    }
}

struct Builder {
    events: std::vec::IntoIter<Event>,
    anchors: HashMap<usize, Node>,
    open: HashSet<usize>,
}

fn is_str_tag(tag: &Option<Tag>) -> bool {
    tag.as_ref().is_some_and(|t| t.suffix == "str" && (t.handle == "!!" || t.handle == "tag:yaml.org,2002:"))
}

impl Builder {
    fn next(&mut self) -> Result<Event, String> {
        self.events.next().ok_or_else(|| "unexpected end of YAML".into())
    }

    fn node(&mut self, ev: Event, path: &str) -> Result<Node, String> {
        let (anchor, node) = match ev {
            Event::Scalar(v, style, anchor, tag) => {
                let n = if style == TScalarStyle::Plain && !is_str_tag(&tag) { resolve(&v) } else { Node::Str(v) };
                (anchor, n)
            }
            Event::Alias(id) => {
                if self.open.contains(&id) {
                    return Err(format!("{path}: anchor value contains itself"));
                }
                return self.anchors.get(&id).cloned().ok_or_else(|| format!("{path}: unknown alias"));
            }
            Event::SequenceStart(anchor, _) => {
                self.open.insert(anchor);
                let mut items = Vec::new();
                loop {
                    match self.next()? {
                        Event::SequenceEnd => break,
                        ev => items.push(self.node(ev, path)?),
                    }
                }
                self.open.remove(&anchor);
                (anchor, Node::Seq(items))
            }
            Event::MappingStart(anchor, _) => {
                self.open.insert(anchor);
                let n = self.mapping(path)?;
                self.open.remove(&anchor);
                (anchor, n)
            }
            ev => return Err(format!("unexpected YAML event {ev:?}")),
        };
        if anchor > 0 {
            self.anchors.insert(anchor, node.clone());
        }
        Ok(node)
    }

    fn mapping(&mut self, path: &str) -> Result<Node, String> {
        let mut out: Vec<(String, Node)> = Vec::new();
        let mut merged: Vec<(String, Node)> = Vec::new();
        loop {
            let (key, plain) = match self.next()? {
                Event::MappingEnd => break,
                Event::Scalar(k, style, _, _) => (k, style == TScalarStyle::Plain),
                _ => return Err(format!("{path}: mapping keys must be scalars")),
            };
            let ev = self.next()?;
            let value = self.node(ev, &format!("{path}{key}."))?;
            if plain && key == "<<" {
                let sources = match value {
                    Node::Seq(items) => items,
                    v => vec![v],
                };
                for src in sources {
                    let Node::Map(entries) = src else { return Err(format!("{path}: merge (<<) needs mappings")) };
                    for (k, v) in entries {
                        if !merged.iter().any(|(m, _)| *m == k) {
                            merged.push((k, v));
                        }
                    }
                }
                continue;
            }
            if out.iter().any(|(k, _)| *k == key) {
                return Err(format!("{path}{key}: mapping key already defined"));
            }
            out.push((key, value));
        }
        merged.retain(|(k, _)| !out.iter().any(|(o, _)| o == k));
        merged.extend(out);
        Ok(Node::Map(merged))
    }
}

/// The first document, as yaml.v3 decodes it.
fn document(content: &str) -> Result<Node, String> {
    let mut events = Events::default();
    Parser::new_from_str(content).load(&mut events, false).map_err(|e| e.to_string())?;
    let mut b = Builder { events: events.0.into_iter(), anchors: HashMap::new(), open: HashSet::new() };
    loop {
        match b.next()? {
            Event::StreamStart | Event::DocumentStart | Event::Nothing => {}
            Event::DocumentEnd | Event::StreamEnd => return Ok(Node::Null),
            ev => return b.node(ev, ""),
        }
    }
}

/// mapstructure's weakly typed decoding, which viper uses.
fn convert(key: &str, kind: Kind, v: &Node) -> Result<Value, String> {
    let bad = || format!("{key}: cannot read {v:?} as {kind:?}");
    match kind {
        Kind::Str => match v {
            Node::Str(s) => Ok(s.clone()),
            Node::Bool(b) => Ok(if *b { "1" } else { "0" }.into()),
            Node::Int(i) => Ok(i.to_string()),
            Node::Uint(u) => Ok(u.to_string()),
            Node::Float(f) => Ok(format_float(*f)),
            _ => Err(bad()),
        }
        .map(Value::Str),
        Kind::Bool => match v {
            Node::Bool(b) => Ok(*b),
            Node::Int(i) => Ok(*i != 0),
            Node::Uint(u) => Ok(*u != 0),
            Node::Float(f) => Ok(*f != 0.0),
            Node::Str(s) => match s.as_str() {
                "1" | "t" | "T" | "TRUE" | "true" | "True" => Ok(true),
                "" | "0" | "f" | "F" | "FALSE" | "false" | "False" => Ok(false),
                _ => Err(bad()),
            },
            _ => Err(bad()),
        }
        .map(Value::Bool),
        Kind::Int | Kind::Duration => {
            if let (Kind::Duration, Node::Str(s)) = (kind, v) {
                return parse_duration(s).map(|ns| Value::Seconds(seconds(ns))).map_err(|e| format!("{key}: {e}"));
            }
            let n = match v {
                Node::Bool(b) => i64::from(*b),
                Node::Int(i) => *i,
                Node::Uint(u) => *u as i64,
                Node::Float(f) if f.is_finite() && *f >= -(MAX_I64 as f64) && *f < MAX_I64 as f64 => *f as i64,
                Node::Float(_) => return Err(format!("{key}: {v:?} is out of range")),
                Node::Str(s) => parse_int(if s.is_empty() { "0" } else { s }).ok_or_else(bad)?,
                _ => return Err(bad()),
            };
            Ok(if kind == Kind::Int { Value::Int(n) } else { Value::Seconds(seconds(n)) })
        }
    }
}

fn flatten(prefix: &str, node: &[(String, Node)], out: &mut BTreeMap<String, Node>) {
    for (k, v) in node {
        let name = k.to_lowercase();
        let key = if prefix.is_empty() { name } else { format!("{prefix}.{name}") };
        match v {
            Node::Map(m) => flatten(&key, m, out),
            _ => {
                out.entry(key).or_insert_with(|| v.clone());
            }
        }
    }
}

/// Parses a config file's content for a role.
pub fn parse(content: &str, role: &str) -> Result<Config, String> {
    let mut flat = BTreeMap::new();
    match document(content)? {
        Node::Null => {}
        Node::Map(m) => flatten("", &m, &mut flat),
        _ => return Err("the top level must be a mapping".into()),
    }
    let schema = schema(role);
    let mut sections = BTreeSet::new();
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
            None | Some(Node::Null) => Value::zero(*kind),
            Some(v) => convert(key, *kind, v)?,
        };
        values.insert(key.to_string(), v);
    }
    for (key, v) in &flat {
        if sections.contains(key) && !matches!(v, Node::Null) {
            return Err(format!("{key}: expected a mapping"));
        }
        let mut field = key.as_str();
        while let Some((parent, _)) = field.rsplit_once('.') {
            if values.contains_key(parent) {
                return Err(format!("{parent}: expected a value, got a mapping"));
            }
            field = parent;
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
