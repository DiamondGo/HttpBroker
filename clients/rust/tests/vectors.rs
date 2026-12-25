//! docs/vectors, the language-neutral test vectors of docs/PROTOCOL.md.

use std::collections::BTreeMap;
use std::path::PathBuf;

use httpbroker::tunnelproto;
use serde_json::Value;

fn load(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../docs/vectors").join(name);
    serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap()
}

fn cases<'a>(v: &'a Value, key: &str) -> &'a Vec<Value> {
    v[key].as_array().unwrap()
}

#[test]
fn stream_header_encode() {
    let v = load("stream_header.json");
    for c in cases(&v, "encode") {
        let name = c["name"].as_str().unwrap();
        let got = tunnelproto::encode_target(c["target"].as_str().unwrap());
        if c["error"].as_bool() == Some(true) {
            assert!(got.is_err(), "{name}: expected an error");
        } else {
            assert_eq!(hex::encode(got.unwrap()), c["hex"].as_str().unwrap(), "{name}");
        }
    }
}

#[tokio::test]
async fn stream_header_decode() {
    let v = load("stream_header.json");
    for c in cases(&v, "decode") {
        let name = c["name"].as_str().unwrap();
        let bytes = hex::decode(c["hex"].as_str().unwrap()).unwrap();
        let mut r = bytes.as_slice();
        let got = tunnelproto::read_target(&mut r).await;
        if c["error"].as_bool() == Some(true) {
            assert!(got.is_err(), "{name}: expected an error");
            continue;
        }
        assert_eq!(got.unwrap(), c["target"].as_str().unwrap_or_default(), "{name}");
        assert_eq!(hex::encode(r), c["remaining_hex"].as_str().unwrap_or_default(), "{name}");
    }
}

#[test]
fn connect_meta() {
    let v = load("connect_meta.json");
    for c in cases(&v, "cases") {
        let name = c["name"].as_str().unwrap();
        let meta: BTreeMap<String, String> = match &c["meta"] {
            Value::Null => BTreeMap::new(),
            m => serde_json::from_value(m.clone()).unwrap(),
        };
        let ok = tunnelproto::validate_meta(&meta).is_ok();
        assert_eq!(ok, c["status"].as_u64() == Some(200), "{name}");
    }
}
