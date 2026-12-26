//! HttpBroker broker: pairs consumers and providers by endpoint (docs/PROTOCOL.md).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use pollmux::server::{
    Application, ConnectRequest, DisconnectReason, PollMode, Server, ServerConfig, ServerSession, SessionHandle,
    StatusError,
};
use pollmux::yamux::{Session, Stream};
use serde_json::json;
use tokio::io::AsyncWriteExt;
use tokio::sync::Notify;

use crate::relay;
use crate::tunnelproto;

pub const MAX_ENDPOINTS: usize = 1024;
const BROKEN_POLL_GRACE: Duration = Duration::from_secs(5);
const FAST_REAPER_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Default)]
struct Endpoint {
    provider: Option<(SessionHandle, Session)>,
    consumers: HashMap<String, SessionHandle>,
    consumer_yamux: HashMap<String, Session>,
    waiters: usize,
    changed: Arc<Notify>,
    /// Provider sessions replaced by their own reconnect whose cleanup has
    /// not run yet; that cleanup must not touch the endpoint.
    replaced: HashSet<String>,
}

impl Endpoint {
    fn is_empty(&self) -> bool {
        self.provider.is_none()
            && self.consumers.is_empty()
            && self.consumer_yamux.is_empty()
            && self.waiters == 0
            && self.replaced.is_empty()
    }

    fn provider_conflict(&self, provider_id: &str) -> bool {
        self.provider.as_ref().is_some_and(|(s, _)| {
            provider_id.is_empty()
                || s.meta().get(tunnelproto::META_PROVIDER_ID).map(String::as_str) != Some(provider_id)
        })
    }
}

/// Which endpoint has a provider and which consumers are attached; a view
/// derived from the pollmux session hooks.
#[derive(Default)]
pub struct Registry {
    endpoints: Mutex<HashMap<String, Endpoint>>,
}

fn get_or_create<'a>(map: &'a mut HashMap<String, Endpoint>, name: &str) -> Result<&'a mut Endpoint, String> {
    if !map.contains_key(name) && map.len() >= MAX_ENDPOINTS {
        return Err(format!("endpoint limit of {MAX_ENDPOINTS} reached"));
    }
    Ok(map.entry(name.to_string()).or_default())
}

fn delete_if_empty(map: &mut HashMap<String, Endpoint>, name: &str) {
    if map.get(name).is_some_and(Endpoint::is_empty) {
        map.remove(name);
    }
}

struct Waiter<'a> {
    registry: &'a Registry,
    name: &'a str,
}

impl Drop for Waiter<'_> {
    fn drop(&mut self) {
        let mut map = self.registry.lock();
        if let Some(ep) = map.get_mut(self.name) {
            ep.waiters -= 1;
        }
        delete_if_empty(&mut map, self.name);
    }
}

/// One endpoint as `GET /status` reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointStatus {
    pub name: String,
    pub has_provider: bool,
    pub consumer_count: usize,
}

impl Registry {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, Endpoint>> {
        self.endpoints.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn add_consumer(&self, name: &str, s: SessionHandle) -> Result<(), String> {
        get_or_create(&mut self.lock(), name)?.consumers.insert(s.id().to_string(), s);
        Ok(())
    }

    /// Whether a provider declaring `provider_id` would be refused: the
    /// endpoint has a provider and it is not the same process reconnecting
    /// (§5.1).
    fn provider_conflict(&self, name: &str, provider_id: &str) -> bool {
        self.lock().get(name).is_some_and(|ep| ep.provider_conflict(provider_id))
    }

    /// Registers `s` as the endpoint's provider. A provider with the same
    /// provider_id is replaced and returned for the caller to close;
    /// consumers stay attached.
    fn set_provider(
        &self,
        name: &str,
        s: SessionHandle,
        ys: Session,
    ) -> Result<Option<(SessionHandle, Session)>, String> {
        let provider_id = s.meta().get(tunnelproto::META_PROVIDER_ID).cloned().unwrap_or_default();
        let mut map = self.lock();
        let ep = get_or_create(&mut map, name)?;
        if ep.provider_conflict(&provider_id) {
            return Err(format!("endpoint {name:?} already has a provider"));
        }
        let replaced = ep.provider.replace((s, ys));
        if let Some((old, _)) = &replaced {
            ep.replaced.insert(old.id().to_string());
        }
        ep.changed.notify_waiters();
        Ok(replaced)
    }

    /// Clears the endpoint's provider if it is still `session_id`'s and
    /// returns the consumer yamux sessions to close (§5.2).
    fn remove_provider(&self, name: &str, session_id: &str) -> Vec<Session> {
        let mut map = self.lock();
        let Some(ep) = map.get_mut(name) else { return Vec::new() };
        if ep.replaced.remove(session_id) {
            delete_if_empty(&mut map, name);
            return Vec::new();
        }
        if ep.provider.as_ref().is_some_and(|(s, _)| s.id() != session_id) {
            return Vec::new();
        }
        ep.provider = None;
        let closing = ep.consumer_yamux.drain().map(|(_, ys)| ys).collect();
        ep.consumers.clear();
        ep.changed.notify_waiters();
        delete_if_empty(&mut map, name);
        closing
    }

    fn forget(&self, session_id: &str, role: &str, name: &str) {
        let mut map = self.lock();
        let Some(ep) = map.get_mut(name) else { return };
        if role == tunnelproto::ROLE_PROVIDER {
            if ep.provider.as_ref().is_some_and(|(s, _)| s.id() == session_id) {
                ep.provider = None;
            }
        } else {
            ep.consumers.remove(session_id);
        }
        delete_if_empty(&mut map, name);
    }

    fn register_consumer_yamux(&self, name: &str, session_id: &str, ys: Session) {
        if let Some(ep) = self.lock().get_mut(name) {
            ep.consumer_yamux.insert(session_id.to_string(), ys);
        }
    }

    fn unregister_consumer_yamux(&self, name: &str, session_id: &str) {
        let mut map = self.lock();
        if let Some(ep) = map.get_mut(name) {
            ep.consumer_yamux.remove(session_id);
        }
        delete_if_empty(&mut map, name);
    }

    fn provider_yamux(&self, name: &str) -> Option<Session> {
        self.lock().get(name).and_then(|ep| ep.provider.as_ref().map(|(_, ys)| ys.clone()))
    }

    pub fn has_provider(&self, name: &str) -> bool {
        self.lock().get(name).is_some_and(|ep| ep.provider.is_some())
    }

    /// The endpoint's provider yamux session, waiting for one without a
    /// timeout (§5.3); `None` once the consumer's session has ended.
    async fn wait_for_provider(&self, name: &str, consumer: &Session) -> Option<Session> {
        let changed = {
            let mut map = self.lock();
            let ep = get_or_create(&mut map, name).ok()?;
            if let Some((_, ys)) = &ep.provider {
                return Some(ys.clone());
            }
            ep.waiters += 1;
            ep.changed.clone()
        };
        let _waiter = Waiter { registry: self, name };
        loop {
            let notified = changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(ys) = self.provider_yamux(name) {
                return Some(ys);
            }
            if consumer.is_closed() {
                return None;
            }
            tokio::select! {
                () = notified => {}
                () = consumer.closed() => return None,
            }
        }
    }

    pub fn status(&self) -> Vec<EndpointStatus> {
        let mut out: Vec<_> = self
            .lock()
            .iter()
            .map(|(name, ep)| EndpointStatus {
                name: name.clone(),
                has_provider: ep.provider.is_some(),
                consumer_count: ep.consumers.len(),
            })
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }
}

/// The broker as a pollmux application.
pub struct BrokerApp {
    registry: Arc<Registry>,
    broken_polls: Mutex<HashMap<String, Instant>>,
}

fn role_endpoint(meta: &BTreeMap<String, String>) -> (String, String) {
    let get = |k| meta.get(k).cloned().unwrap_or_default();
    (get(tunnelproto::META_ROLE), get(tunnelproto::META_ENDPOINT))
}

impl Application for BrokerApp {
    async fn authenticate(
        &self,
        _headers: &HeaderMap,
        request: &ConnectRequest,
    ) -> Result<BTreeMap<String, String>, StatusError> {
        let (role, endpoint) = tunnelproto::validate_meta(&request.meta).map_err(|e| StatusError::new(400, e))?;
        let provider_id = request.meta.get(tunnelproto::META_PROVIDER_ID).map(String::as_str).unwrap_or_default();
        if role == tunnelproto::ROLE_PROVIDER && self.registry.provider_conflict(&endpoint, provider_id) {
            return Err(StatusError::new(409, format!("endpoint {endpoint:?} already has a provider")));
        }
        Ok(BTreeMap::new())
    }

    async fn on_connect(&self, session: ServerSession) -> Result<(), String> {
        let (role, endpoint) = role_endpoint(session.meta());
        let id = session.id().to_string();
        let registry = self.registry.clone();
        if role == tunnelproto::ROLE_PROVIDER {
            tokio::spawn(handle_provider(registry, session, endpoint.clone()));
        } else {
            registry.add_consumer(&endpoint, session.handle())?;
            tokio::spawn(handle_consumer(registry, session, endpoint.clone()));
        }
        log::info!("session created {id} role={role} endpoint={endpoint:?}");
        Ok(())
    }

    fn on_poll_dropped(&self, session: &SessionHandle) {
        if !session.is_closed() {
            self.broken_polls.lock().unwrap_or_else(|e| e.into_inner()).insert(session.id().into(), Instant::now());
        }
    }

    fn on_disconnect(&self, session: &SessionHandle, reason: DisconnectReason) {
        let (role, endpoint) = role_endpoint(session.meta());
        self.registry.forget(session.id(), &role, &endpoint);
        self.broken_polls.lock().unwrap_or_else(|e| e.into_inner()).remove(session.id());
        log::info!("session ended {} role={role} endpoint={endpoint:?} reason={reason:?}", session.id());
    }
}

async fn handle_provider(registry: Arc<Registry>, session: ServerSession, endpoint: String) {
    let handle = session.handle();
    // The broker opens streams towards the provider (§4).
    let ys = Session::client(session);
    match registry.set_provider(&endpoint, handle.clone(), ys.clone()) {
        Err(e) => {
            log::error!("failed to register provider {}: {e}", handle.id());
            ys.close().await;
            handle.close();
            return;
        }
        Ok(Some((old, old_ys))) => {
            // Its own task then finds itself no longer registered and leaves
            // the consumers alone (remove_provider checks the session).
            old_ys.close().await;
            old.close();
            log::info!("provider {} reconnected for {endpoint:?}; replaced session {}", handle.id(), old.id());
        }
        Ok(None) => {}
    }
    log::info!("provider {} registered for {endpoint:?}", handle.id());
    ys.closed().await;
    ys.close().await;
    handle.close();
    for cys in registry.remove_provider(&endpoint, handle.id()) {
        cys.close().await;
    }
    log::info!("provider {} for {endpoint:?} disconnected; closed its consumers", handle.id());
}

async fn handle_consumer(registry: Arc<Registry>, session: ServerSession, endpoint: String) {
    let handle = session.handle();
    // Consumers open streams towards the broker (§4).
    let ys = Session::server(session);
    registry.register_consumer_yamux(&endpoint, handle.id(), ys.clone());
    if !registry.has_provider(&endpoint) {
        log::warn!("consumer {} for {endpoint:?} has no provider yet; its streams wait for one", handle.id());
    }
    while let Ok(st) = ys.accept_stream().await {
        tokio::spawn(bridge_stream(registry.clone(), st, endpoint.clone(), ys.clone()));
    }
    ys.close().await;
    handle.close();
    registry.unregister_consumer_yamux(&endpoint, handle.id());
}

async fn bridge_stream(registry: Arc<Registry>, mut cst: Stream, endpoint: String, consumer: Session) {
    let target = match tunnelproto::read_target(&mut cst).await {
        Ok(t) => t,
        Err(e) => {
            log::error!("failed to read target from consumer stream: {e}");
            relay::close_without_data(cst).await;
            return;
        }
    };
    let Some(pys) = registry.wait_for_provider(&endpoint, &consumer).await else {
        log::debug!("consumer session ended while waiting for a provider; dropping stream to {target}");
        return;
    };
    drop(consumer);
    let mut pst = match pys.open_stream().await {
        Ok(st) => st,
        Err(e) => {
            log::error!("failed to open stream to provider for {target}: {e}");
            relay::close_without_data(cst).await;
            return;
        }
    };
    let header = tunnelproto::encode_target(&target).unwrap_or_default();
    if let Err(e) = pst.write_all(&header).await {
        log::error!("failed to write target to provider stream for {target}: {e}");
        pst.reset();
        relay::close_without_data(cst).await;
        return;
    }
    relay::bridge(cst, pst).await;
}

/// Broker settings beyond pollmux's.
#[derive(Debug, Clone)]
pub struct BrokerConfig {
    pub poll_mode: PollMode,
    pub poll_timeout: Duration,
    pub session_timeout: Duration,
    pub auth_token: Option<String>,
    pub status_endpoint: bool,
    pub redirect_url: String,
    /// Whether the broker serves HTTPS, for building redirect URLs.
    pub tls: bool,
    pub version: String,
}

impl Default for BrokerConfig {
    fn default() -> Self {
        BrokerConfig {
            poll_mode: PollMode::Stream,
            poll_timeout: Duration::from_secs(30),
            session_timeout: Duration::from_secs(60),
            auth_token: None,
            status_endpoint: false,
            redirect_url: String::new(),
            tls: false,
            version: concat!("rs-", env!("CARGO_PKG_VERSION")).into(),
        }
    }
}

/// The Go broker's buildRedirectURL: a path or a full URL as is, a bare host
/// prefixed with the request's scheme.
pub fn build_redirect_url(configured: &str, tls: bool, headers: &HeaderMap) -> String {
    if configured.is_empty() {
        return "/".into();
    }
    if configured.starts_with('/') || configured.starts_with("http://") || configured.starts_with("https://") {
        return configured.into();
    }
    let mut scheme = if tls { "https" } else { "http" };
    let proto = headers.get("x-forwarded-proto").and_then(|v| v.to_str().ok()).unwrap_or_default();
    if proto.eq_ignore_ascii_case("http") {
        scheme = "http";
    } else if proto.eq_ignore_ascii_case("https") {
        scheme = "https";
    }
    format!("{scheme}://{configured}")
}

fn redirect(location: &str) -> Response {
    match HeaderValue::from_str(location) {
        Ok(v) => (StatusCode::FOUND, [(header::LOCATION, v)]).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

pub struct Broker {
    pub config: BrokerConfig,
    pub server: Server<BrokerApp>,
}

impl Broker {
    pub fn new(config: BrokerConfig) -> Result<Arc<Broker>, String> {
        let pcfg = ServerConfig {
            poll_mode: config.poll_mode,
            poll_timeout: config.poll_timeout,
            session_timeout: config.session_timeout,
            ..ServerConfig::default()
        };
        let app = BrokerApp { registry: Arc::new(Registry::default()), broken_polls: Mutex::new(HashMap::new()) };
        Ok(Arc::new(Broker { config, server: Server::new(pcfg, app)? }))
    }

    pub fn registry(&self) -> &Registry {
        &self.server.app().registry
    }

    /// The broker's routes: pollmux under /tunnel behind the token check,
    /// /status if enabled, and 404 or the redirect for everything else.
    pub fn router(self: &Arc<Self>) -> Router {
        let tunnel =
            self.server.router("/tunnel").route_layer(middleware::from_fn_with_state(self.clone(), auth_middleware));
        let mut router = Router::new().merge(tunnel);
        if self.config.status_endpoint {
            router = router.route("/status", get(status).with_state(self.clone()));
        }
        let b = self.clone();
        router.fallback(move |headers: HeaderMap| async move {
            if b.config.redirect_url.is_empty() {
                (StatusCode::NOT_FOUND, "404 page not found\n").into_response()
            } else {
                redirect(&build_redirect_url(&b.config.redirect_url, b.config.tls, &headers))
            }
        })
    }

    fn authorized(&self, headers: &HeaderMap) -> bool {
        let Some(token) = self.config.auth_token.as_deref().filter(|t| !t.is_empty()) else {
            return true;
        };
        let presented = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .unwrap_or_default();
        !presented.is_empty() && constant_time_eq(presented.as_bytes(), token.as_bytes())
    }

    /// §8: evicts a session whose poll connection dropped and that has had
    /// nothing attached for 5 s.
    pub fn sweep_broken_polls(&self) {
        let now = Instant::now();
        let due: Vec<String> = {
            let mut broken = self.server.app().broken_polls.lock().unwrap_or_else(|e| e.into_inner());
            let due: Vec<String> =
                broken.iter().filter(|(_, at)| now - **at >= BROKEN_POLL_GRACE).map(|(id, _)| id.clone()).collect();
            for id in &due {
                broken.remove(id);
            }
            due
        };
        for id in due {
            let Some(s) = self.server.get(&id) else { continue };
            if !s.is_closed() && self.server.close_if_idle(&s, DisconnectReason::ServerClose) {
                let (role, endpoint) = role_endpoint(s.meta());
                log::info!("evicted session {id} ({role} {endpoint:?}) whose poll connection dropped");
            }
        }
    }

    /// Runs pollmux's sweeper and the broken-poll reaper until dropped.
    pub fn spawn_background(self: &Arc<Self>) -> Background {
        let b = self.clone();
        let reaper = tokio::spawn(async move {
            let mut tick = tokio::time::interval(FAST_REAPER_INTERVAL);
            loop {
                tick.tick().await;
                b.sweep_broken_polls();
            }
        });
        Background { _sweeper: self.server.spawn_sweeper(), reaper }
    }
}

/// The broker's background tasks; stopped when dropped.
pub struct Background {
    _sweeper: pollmux::server::SweeperGuard,
    reaper: tokio::task::JoinHandle<()>,
}

impl Drop for Background {
    fn drop(&mut self) {
        self.reaper.abort();
    }
}

/// Whether `req` reaches a /tunnel handler rather than the 405 answer, which
/// the Go broker gives before checking the token.
fn method_routed(req: &Request) -> bool {
    let path = req.uri().path();
    if path == "/tunnel/connect" || path.ends_with("/poll") {
        req.method() == Method::POST
    } else {
        req.method() == Method::DELETE
    }
}

async fn auth_middleware(State(b): State<Arc<Broker>>, req: Request, next: Next) -> Response {
    if !method_routed(&req) || b.authorized(req.headers()) {
        return next.run(req).await;
    }
    if !b.config.redirect_url.is_empty() {
        return redirect(&build_redirect_url(&b.config.redirect_url, b.config.tls, req.headers()));
    }
    (
        StatusCode::UNAUTHORIZED,
        [(header::CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8"))],
        "{\"error\":\"unauthorized\"}\n",
    )
        .into_response()
}

async fn status(State(b): State<Arc<Broker>>) -> Response {
    let endpoints: Vec<_> = b
        .registry()
        .status()
        .into_iter()
        .map(|e| {
            json!({
                "name": e.name,
                "has_provider": e.has_provider,
                "consumer_count": e.consumer_count,
                "provider_resumable": false,
                "provider_detached": false,
                "resumable_consumer_count": 0,
            })
        })
        .collect();
    let body = json!({
        "version": b.config.version,
        "endpoints": endpoints,
        "total_sessions": b.server.sessions().len(),
        "resumable_sessions": 0,
        "detached_resumable_sessions": 0,
    });
    ([(header::CONTENT_TYPE, HeaderValue::from_static("application/json"))], body.to_string()).into_response()
}
