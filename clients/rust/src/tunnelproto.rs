//! HttpBroker's application protocol on top of pollmux (docs/PROTOCOL.md).

use std::collections::BTreeMap;

use tokio::io::{AsyncRead, AsyncReadExt};

pub const META_ROLE: &str = "role";
pub const META_ENDPOINT: &str = "endpoint";
pub const META_PROVIDER_ID: &str = "provider_id";
pub const ROLE_CONSUMER: &str = "consumer";
pub const ROLE_PROVIDER: &str = "provider";

pub const MAX_ENDPOINT_NAME_LEN: usize = 128;
pub const MAX_PROVIDER_ID_LEN: usize = 64;
pub const MAX_TARGET_LEN: usize = 255;

/// The connect meta a client with `role` declares (§3).
pub fn meta(role: &str, endpoint: &str) -> BTreeMap<String, String> {
    BTreeMap::from([(META_ROLE.into(), role.into()), (META_ENDPOINT.into(), endpoint.into())])
}

/// The broker's check of connect meta (§3): the declared role and endpoint,
/// or why the connect gets 400.
pub fn validate_meta(meta: &BTreeMap<String, String>) -> Result<(String, String), String> {
    let role = meta.get(META_ROLE).map(String::as_str).unwrap_or_default();
    let endpoint = meta.get(META_ENDPOINT).map(String::as_str).unwrap_or_default();
    if role.is_empty() || endpoint.is_empty() {
        return Err("meta must carry both role and endpoint".into());
    }
    if role != ROLE_CONSUMER && role != ROLE_PROVIDER {
        return Err(format!("role must be 'consumer' or 'provider', got {role:?}"));
    }
    if endpoint.len() > MAX_ENDPOINT_NAME_LEN {
        return Err(format!("endpoint name too long ({} bytes, max {MAX_ENDPOINT_NAME_LEN})", endpoint.len()));
    }
    let provider_id = meta.get(META_PROVIDER_ID).map(String::as_str).unwrap_or_default();
    if role == ROLE_PROVIDER && provider_id.len() > MAX_PROVIDER_ID_LEN {
        return Err(format!("provider_id too long ({} bytes, max {MAX_PROVIDER_ID_LEN})", provider_id.len()));
    }
    Ok((role.into(), endpoint.into()))
}

/// A random provider_id. A provider draws one per process and sends it on
/// every connect, so the broker can tell its own reconnect from a second
/// provider for the same endpoint.
pub fn new_provider_id() -> String {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).expect("system random source unavailable");
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// The stream header for `target`: one length byte, then the address (§6.1).
/// A target longer than 255 bytes is refused, never truncated.
pub fn encode_target(target: &str) -> Result<Vec<u8>, String> {
    let raw = target.as_bytes();
    if raw.len() > MAX_TARGET_LEN {
        return Err(format!("target address too long ({} bytes, max {MAX_TARGET_LEN}): {target}", raw.len()));
    }
    let mut out = Vec::with_capacity(1 + raw.len());
    out.push(raw.len() as u8);
    out.extend_from_slice(raw);
    Ok(out)
}

/// Reads exactly one stream header, leaving the payload unread.
pub async fn read_target<R: AsyncRead + Unpin>(r: &mut R) -> std::io::Result<String> {
    let n = r.read_u8().await?;
    let mut target = vec![0u8; n as usize];
    r.read_exact(&mut target).await?;
    Ok(String::from_utf8_lossy(&target).into_owned())
}

/// Go's net.JoinHostPort: brackets around IPv6 literals.
pub fn join_host_port(host: &str, port: u16) -> String {
    if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") }
}
