//! The short-lived in-process proxy server (port of `proxy/server.ts`).
//!
//! ```text
//!   agent wire ─[agent.parse_request]─▶ COMMON ─[backend.build_request]─▶ upstream
//!   upstream ─[backend.parse_stream_chunk]─▶ COMMON ─[agent.format_stream_chunk]─▶ agent wire
//! ```

use crate::adapters::{pick_agent, pick_backend};
use crate::models::{backend_choices_for, refresh_backend_choices};
use crate::retry::{
    fetch_passthrough_with_retry_budget, fetch_upstream_with_retry_budget, UpstreamOutcome,
    MAX_RETRIES,
};
use crate::sse::{SseFramer, ToolAccumulator};
use crate::types::{
    AgentAdapter, BackendAdapter, CommonEvent, CommonResponse, CommonToolCall, StreamCtx,
};
use axum::{
    body::Body,
    extract::{Request, State},
    http::{header::AUTHORIZATION, Method, StatusCode},
    response::{IntoResponse, Json, Response},
    Router,
};
use bytes::Bytes;
use futures_util::{FutureExt, StreamExt};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use tokio::sync::{mpsc, oneshot, Semaphore};

const MAX_REQUEST_BODY_BYTES: usize = 16 * 1024 * 1024;
const MAX_IN_FLIGHT_REQUESTS: usize = 32;

/// Credential passed to the backend (raw stored secret preferred over an extracted api key).
#[derive(Clone, Default)]
pub struct Credential {
    pub raw: Option<String>,
    pub api_key: Option<String>,
}

/// Fetch a fresh copy of one of the proxy's credentials after the upstream rejected it with 401.
///
/// Called with the credential's position: 0 for `target_credential`, then the fallbacks in
/// order. Returns the credential as the store holds it now (refreshing it first if it has
/// expired), or `None` when there is nothing newer to try. Calls are serialized by the proxy.
pub type CredentialRefresher = Arc<
    dyn Fn(usize) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<Credential>> + Send>>
        + Send
        + Sync,
>;

pub struct ProxyStartOptions {
    /// frontend wire (the agent binary talks TO the proxy).
    pub source_provider: String,
    /// backend (real upstream the proxy calls).
    pub target_provider: String,
    pub target_credential: Credential,
    /// Ordered credentials for the same provider and endpoint. HTTP 429 advances the pool.
    pub fallback_credentials: Vec<Credential>,
    /// API host for the backend account, for providers that run several (Kimi). `None` = default.
    pub target_endpoint: Option<String>,
    pub tmp_dir: Option<PathBuf>,
    pub port: Option<u16>,
    /// Renews a credential the upstream rejected with 401. `None`: a 401 is returned to the agent
    /// as is, and the session has to be restarted once the token expires.
    pub credential_refresher: Option<CredentialRefresher>,
}

pub struct ProxyHandle {
    pub url: String,
    pub port: u16,
    /// Per-run bearer/API-key token required by every proxy route.
    pub auth_token: String,
    state: Arc<ProxyState>,
    shutdown: Option<oneshot::Sender<()>>,
    join: Option<tokio::task::JoinHandle<()>>,
}

impl ProxyHandle {
    /// The position of the account that gave the last answer: 0 for `target_credential`, then the
    /// fallbacks in order. `None` if nothing was answered.
    pub fn answered(&self) -> Option<usize> {
        let answered = self.state.answered.load(Ordering::SeqCst);
        (answered != NOBODY).then_some(answered)
    }

    /// How many accounts, in order, the upstream said are out of quota; with no fallback always 0.
    pub fn spent(&self) -> usize {
        self.state.credential_index.load(Ordering::SeqCst)
    }

    pub async fn stop(mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(join) = self.join.take() {
            let _ = join.await;
        }
    }
}

/// No account has answered yet.
const NOBODY: usize = usize::MAX;

struct ProxyState {
    agent: Option<Arc<dyn AgentAdapter>>,
    backend: Option<Arc<dyn BackendAdapter>>,
    /// The backend account's API host, for providers whose catalog is host-specific.
    backend_endpoint: Option<String>,
    agent_provider: String,
    backend_provider: String,
    /// Replaced in place when [`CredentialRefresher`] renews one, so later requests use it too.
    credentials: std::sync::RwLock<Vec<String>>,
    credential_index: AtomicUsize,
    /// See [`ProxyHandle::answered`].
    answered: AtomicUsize,
    refresher: Option<CredentialRefresher>,
    /// The renewal in flight for each account. OAuth refresh tokens are often single-use, so
    /// concurrent 401s on one account share a single renewal instead of each starting one.
    renewals: std::sync::Mutex<std::collections::HashMap<usize, PendingRenewal>>,
    failover: bool,
    client: reqwest::Client,
    auth_token: String,
    request_slots: Arc<Semaphore>,
}

/// `targetCredential?.raw || targetCredential?.apiKey || ''` (empty string treated as falsy).
fn pick_cred(c: &Credential) -> String {
    if let Some(raw) = c.raw.as_ref().filter(|s| !s.is_empty()) {
        return raw.clone();
    }
    if let Some(k) = c.api_key.as_ref().filter(|s| !s.is_empty()) {
        return k.clone();
    }
    String::new()
}

/// How long a request waits for a credential renewal, including its turn behind other renewals.
/// The renewal itself runs on as a task when a request stops waiting: it still publishes its
/// result for later requests, and stays the one renewal of that account until it ends.
#[cfg(not(test))]
const RENEWAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
#[cfg(test)]
const RENEWAL_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1500);

type PendingRenewal =
    futures_util::future::Shared<futures_util::future::BoxFuture<'static, Option<String>>>;

impl ProxyState {
    fn credential(&self, index: usize) -> Option<String> {
        self.credentials
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .get(index)
            .cloned()
    }

    /// A credential to retry with after `rejected` (at `index`) got a 401, or `None` to give up.
    /// Joins the account's renewal if one is in flight, and uses an already-renewed credential
    /// without renewing again.
    async fn renewed_credential(self: &Arc<Self>, index: usize, rejected: &str) -> Option<String> {
        let current = self.credential(index)?;
        if current != rejected {
            return Some(current);
        }
        let pending = self.pending_renewal(index, rejected)?;
        tokio::time::timeout(RENEWAL_TIMEOUT, pending)
            .await
            .ok()
            .flatten()
    }

    fn pending_renewal(self: &Arc<Self>, index: usize, rejected: &str) -> Option<PendingRenewal> {
        let refresher = self.refresher.clone()?;
        // Lock order: `renewals`, then `credentials`. The task publishes and removes its entry
        // under `renewals` too, so a credential read here is never older than the entry state.
        let mut renewals = self.renewals.lock().unwrap_or_else(|p| p.into_inner());
        let current = self.credential(index)?;
        if current != rejected {
            return Some(futures_util::future::ready(Some(current)).boxed().shared());
        }
        if let Some(pending) = renewals.get(&index) {
            return Some(pending.clone());
        }
        let state = Arc::clone(self);
        let rejected = rejected.to_string();
        let task = tokio::spawn(async move {
            // A refresher that panics must not leave its entry behind, or every later 401 on
            // this account would join a renewal that already failed.
            let renewed =
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| refresher(index))) {
                    Ok(call) => std::panic::AssertUnwindSafe(call)
                        .catch_unwind()
                        .await
                        .ok()
                        .flatten(),
                    Err(_) => None,
                };
            let fresh = renewed
                .map(|c| pick_cred(&c))
                .filter(|fresh| !fresh.is_empty() && *fresh != rejected);
            // Publish and retire the entry in one step under `renewals`. Only this task removes
            // the entry, and a new one is created only when none exists, so it is still ours.
            let mut renewals = state.renewals.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(fresh) = &fresh {
                if let Some(slot) = state
                    .credentials
                    .write()
                    .unwrap_or_else(|p| p.into_inner())
                    .get_mut(index)
                {
                    *slot = fresh.clone();
                }
            }
            renewals.remove(&index);
            fresh
        });
        let pending: PendingRenewal = task.map(|joined| joined.ok().flatten()).boxed().shared();
        renewals.insert(index, pending.clone());
        Some(pending)
    }
}

pub async fn start_proxy(options: ProxyStartOptions) -> anyhow::Result<ProxyHandle> {
    let agent_provider = options.source_provider.to_lowercase();
    let backend_provider = options.target_provider.to_lowercase();
    let cred = pick_cred(&options.target_credential);
    let auth_token = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );

    let client = reqwest::Client::builder()
        .read_timeout(crate::retry::STREAM_IDLE_TIMEOUT)
        .build()?;
    if !cred.is_empty() {
        let _ = refresh_backend_choices(
            &client,
            &backend_provider,
            &cred,
            options.target_endpoint.as_deref(),
        )
        .await;
    }

    let failover = !options.fallback_credentials.is_empty();
    let mut credentials = vec![cred];
    credentials.extend(options.fallback_credentials.iter().map(pick_cred));
    if credentials.iter().any(String::is_empty) && failover {
        anyhow::bail!("Fallback requires nonempty credentials");
    }
    let state = Arc::new(ProxyState {
        agent: pick_agent(&agent_provider),
        backend: pick_backend(&backend_provider, options.target_endpoint.as_deref()),
        backend_endpoint: options.target_endpoint.clone(),
        agent_provider,
        backend_provider,
        credentials: std::sync::RwLock::new(credentials),
        credential_index: AtomicUsize::new(0),
        answered: AtomicUsize::new(NOBODY),
        refresher: options.credential_refresher.clone(),
        renewals: std::sync::Mutex::new(std::collections::HashMap::new()),
        failover,
        client,
        auth_token: auth_token.clone(),
        request_slots: Arc::new(Semaphore::new(MAX_IN_FLIGHT_REQUESTS)),
    });

    let app = Router::new().fallback(handle).with_state(state.clone());

    // Bind and KEEP the listener (avoids asx's free-port race). port 0 -> OS picks a free port,
    // unless the caller pinned one.
    let bind_port = options.port.unwrap_or(0);
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", bind_port)).await?;
    let port = listener.local_addr()?.port();
    let url = format!("http://127.0.0.1:{port}");

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let join = tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = shutdown_rx.await;
            })
            .await;
    });

    Ok(ProxyHandle {
        url,
        port,
        auth_token,
        state,
        shutdown: Some(shutdown_tx),
        join: Some(join),
    })
}

pub(crate) fn is_inference(method: &Method, path: &str) -> bool {
    if method != Method::POST {
        return false;
    }
    let path = path.trim_end_matches('/');
    [
        "/responses",
        "/messages",
        "/chat/completions",
        "/completions",
    ]
    .iter()
    .any(|endpoint| path.ends_with(endpoint))
}

pub(crate) fn is_count_tokens(method: &Method, path: &str) -> bool {
    method == Method::POST
        && path
            .trim_end_matches('/')
            .ends_with("/messages/count_tokens")
}

pub(crate) fn is_models(method: &Method, path: &str) -> bool {
    method == Method::GET && path.trim_end_matches('/').ends_with("/models")
}

fn content_chars(value: &Value) -> usize {
    match value {
        Value::String(text) => text.chars().count(),
        Value::Array(items) => items
            .iter()
            .map(|item| match item {
                Value::String(text) => text.chars().count(),
                Value::Object(object) => object
                    .get("text")
                    .or_else(|| object.get("content"))
                    .and_then(Value::as_str)
                    .map(|text| text.chars().count())
                    .unwrap_or_else(|| item.to_string().chars().count()),
                _ => 0,
            })
            .sum(),
        Value::Object(_) => value.to_string().chars().count(),
        _ => 0,
    }
}

/// Stable local approximation for Anthropic's token-counting endpoint. It is used for context
/// meters and pre-flight gates only; inference/billing always remains upstream-authoritative.
pub(crate) fn estimate_anthropic_input_tokens(raw: &[u8]) -> usize {
    if raw.is_empty() {
        return 0;
    }
    let Ok(body) = serde_json::from_slice::<Value>(raw) else {
        return raw.len().div_ceil(4).max(1);
    };
    let mut chars = body.get("system").map(content_chars).unwrap_or(0);
    chars += body
        .get("messages")
        .and_then(Value::as_array)
        .map(|messages| {
            messages
                .iter()
                .map(|message| message.get("content").map(content_chars).unwrap_or(0))
                .sum::<usize>()
        })
        .unwrap_or(0);
    chars += body
        .get("tools")
        .and_then(Value::as_array)
        .map(|tools| Value::Array(tools.clone()).to_string().chars().count())
        .unwrap_or(0);
    chars.div_ceil(4).max(1)
}

fn json_response(status: StatusCode, value: Value) -> Response {
    (status, Json(value)).into_response()
}

fn is_authorized(req: &Request, expected: &str) -> bool {
    let bearer = req
        .headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    let api_key = req.headers().get("x-api-key").and_then(|v| v.to_str().ok());
    bearer == Some(expected) || api_key == Some(expected)
}

async fn handle(State(st): State<Arc<ProxyState>>, req: Request) -> Response {
    if !is_authorized(&req, &st.auth_token) {
        return json_response(
            StatusCode::UNAUTHORIZED,
            json!({ "error": { "message": "invalid or missing proxy authorization" } }),
        );
    }

    let method = req.method().clone();
    let path = req.uri().path().to_string();

    if is_models(&method, &path) {
        let choices = backend_choices_for(&st.backend_provider, st.backend_endpoint.as_deref());
        let body = match &st.agent {
            Some(a) => a.format_models(&choices),
            None => {
                let data: Vec<Value> = choices
                    .iter()
                    .map(|m| json!({ "id": m.id, "object": "model", "created": 0, "owned_by": format!("aas-{}", st.backend_provider) }))
                    .collect();
                json!({ "object": "list", "data": data })
            }
        };
        return json_response(StatusCode::OK, body);
    }

    if is_count_tokens(&method, &path) {
        let body = match axum::body::to_bytes(req.into_body(), MAX_REQUEST_BODY_BYTES).await {
            Ok(body) => body,
            Err(_) => {
                return json_response(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    json!({ "error": { "message": format!("request body exceeds {MAX_REQUEST_BODY_BYTES} bytes") } }),
                )
            }
        };
        return json_response(
            StatusCode::OK,
            json!({ "input_tokens": estimate_anthropic_input_tokens(&body) }),
        );
    }

    // Non-inference startup checkpoints (auth/status/billing). Real auth is the backend cred.
    if !is_inference(&method, &path) {
        return json_response(
            StatusCode::OK,
            json!({ "ok": true, "authenticated": true, "via": "aas-proxy" }),
        );
    }

    let (agent, backend) = match (&st.agent, &st.backend) {
        (Some(a), Some(b)) => (a.clone(), b.clone()),
        (None, _) => {
            return json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": { "message": format!("no agent adapter for '{}'", st.agent_provider) } }),
            )
        }
        (_, None) => {
            return json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": { "message": format!("no backend adapter for '{}'", st.backend_provider) } }),
            )
        }
    };

    let request_slot = match st.request_slots.clone().try_acquire_owned() {
        Ok(permit) => permit,
        Err(_) => {
            return json_response(
                StatusCode::TOO_MANY_REQUESTS,
                json!({ "error": { "message": "too many concurrent proxy requests" } }),
            )
        }
    };

    let body_bytes = match axum::body::to_bytes(req.into_body(), MAX_REQUEST_BODY_BYTES).await {
        Ok(b) => b,
        Err(_) => {
            return json_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                json!({ "error": { "message": format!("request body exceeds {MAX_REQUEST_BODY_BYTES} bytes") } }),
            )
        }
    };
    let body_json: Value = match serde_json::from_slice(&body_bytes) {
        Ok(value) => value,
        Err(e) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                json!({ "error": { "message": format!("invalid JSON request body: {e}") } }),
            )
        }
    };

    let common = agent.parse_request(&path, &body_json);
    // Each account is attempted once in failover mode. A 429 retires it for this
    // proxy session, so subsequent requests cannot violate its Retry-After gate.
    // No CLI restart or replay after response streaming has begun.
    let retries = if st.failover { 0 } else { MAX_RETRIES };
    // A 401 renews that account's credential and retries; a second 401 on the same account is the
    // upstream's answer. Tracked per account, so failing over does not spend another account's
    // renewal. A renewed credential gets a fresh retry budget.
    let mut renewed: Vec<usize> = Vec::new();
    let outcome = loop {
        let index = st.credential_index.load(Ordering::SeqCst);
        let Some(cred) = st.credential(index) else {
            return json_response(
                StatusCode::TOO_MANY_REQUESTS,
                json!({ "error": { "message": "aas fallback accounts exhausted; start a new session after quota recovers" } }),
            );
        };
        if let Some(up) = backend.passthrough(&st.agent_provider, &body_json, &cred) {
            match fetch_passthrough_with_retry_budget(&st.client, &up, retries).await {
                Ok(res) if st.failover && res.status().as_u16() == 429 => {
                    st.credential_index.fetch_max(index + 1, Ordering::SeqCst);
                    continue;
                }
                Ok(res) if res.status().as_u16() == 401 && !renewed.contains(&index) => {
                    renewed.push(index);
                    if st.renewed_credential(index, &cred).await.is_some() {
                        continue;
                    }
                    return relay_upstream(res, request_slot);
                }
                Ok(res) => {
                    if res.status().is_success() {
                        st.answered.store(index, Ordering::SeqCst);
                    }
                    return relay_upstream(res, request_slot);
                }
                Err(e) => {
                    return json_response(
                        StatusCode::BAD_GATEWAY,
                        json!({ "error": { "message": e.to_string() } }),
                    )
                }
            }
        }
        let up = backend.build_request(&common, &cred);
        match fetch_upstream_with_retry_budget(&st.client, &up, backend.as_ref(), retries).await {
            Ok(UpstreamOutcome::Error { status: 429, .. }) if st.failover => {
                st.credential_index.fetch_max(index + 1, Ordering::SeqCst);
            }
            Ok(outcome @ UpstreamOutcome::Error { status: 401, .. })
                if !renewed.contains(&index) =>
            {
                renewed.push(index);
                if st.renewed_credential(index, &cred).await.is_none() {
                    break outcome;
                }
            }
            Ok(outcome) => {
                if matches!(outcome, UpstreamOutcome::Stream(_)) {
                    st.answered.store(index, Ordering::SeqCst);
                }
                break outcome;
            }
            Err(e) => {
                return json_response(
                    StatusCode::BAD_GATEWAY,
                    json!({ "error": { "message": e.to_string() } }),
                )
            }
        }
    };

    let req_id = short_id();
    let ctx = StreamCtx::new(
        format!("chatcmpl-aas-{req_id}"),
        now_secs(),
        common.model.clone(),
        common.tool_namespaces.clone(),
    );

    match outcome {
        UpstreamOutcome::Error { status, detail } => {
            let detail300: String = detail.chars().take(300).collect();
            let msg = format!(
                "[aas-proxy] backend {} error {}: {}",
                st.backend_provider, status, detail300
            );
            let status = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
            json_response(status, json!({ "error": { "message": msg } }))
        }
        UpstreamOutcome::Stream(res) => {
            if common.stream {
                let (tx, rx) = mpsc::channel::<Bytes>(64);
                let agent2 = agent.clone();
                let backend2 = backend.clone();
                tokio::spawn(async move {
                    let _request_slot = request_slot;
                    stream_producer(res, agent2, backend2, ctx, tx).await;
                });
                let body = channel_body(rx);
                build_stream_response(&agent, body)
            } else {
                accumulate_non_stream(res, agent.as_ref(), backend.as_ref(), &common).await
            }
        }
    }
}

/// Relay an upstream response to the client untouched: same status, same content type, same bytes.
/// The in-flight permit rides along with the body stream so the slot is held until the relay ends.
fn relay_upstream(res: reqwest::Response, slot: tokio::sync::OwnedSemaphorePermit) -> Response {
    let status = StatusCode::from_u16(res.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut builder = Response::builder().status(status);
    for name in [
        reqwest::header::CONTENT_TYPE,
        reqwest::header::CACHE_CONTROL,
    ] {
        if let Some(value) = res.headers().get(&name).and_then(|v| v.to_str().ok()) {
            builder = builder.header(name.as_str(), value);
        }
    }
    let stream = res.bytes_stream().map(move |chunk| {
        // Keep the permit alive for the lifetime of the relay.
        let _slot = &slot;
        chunk.map_err(std::io::Error::other)
    });
    builder
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// Build a 200 streaming response using the agent's SSE headers.
fn build_stream_response(agent: &Arc<dyn AgentAdapter>, body: Body) -> Response {
    let mut resp = Response::builder().status(StatusCode::OK);
    for (k, v) in agent.stream_headers() {
        resp = resp.header(k, v);
    }
    resp.body(body)
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// Wrap an mpsc receiver of Bytes as an axum streaming body.
fn channel_body(rx: mpsc::Receiver<Bytes>) -> Body {
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv()
            .await
            .map(|b| (Ok::<Bytes, std::convert::Infallible>(b), rx))
    });
    Body::from_stream(stream)
}

/// Flush accumulated tool calls into formatted chunks and clear the accumulator.
fn flush_tools(
    agent: &dyn AgentAdapter,
    ctx: &mut StreamCtx,
    acc: &mut ToolAccumulator,
) -> Vec<String> {
    let chunks: Vec<String> = acc
        .list()
        .iter()
        .map(|t| agent.format_stream_chunk(t, ctx))
        .collect();
    acc.clear();
    chunks
}

/// Buffer tool fragments until a successful terminal event.
pub(crate) fn process_event(
    agent: &dyn AgentAdapter,
    ctx: &mut StreamCtx,
    acc: &mut ToolAccumulator,
    ev: &CommonEvent,
) -> Vec<String> {
    match ev {
        CommonEvent::ToolCallDelta { .. } => {
            acc.push(ev);
            Vec::new()
        }
        CommonEvent::Done { .. } => {
            let mut out = flush_tools(agent, ctx, acc);
            out.push(agent.format_stream_chunk(ev, ctx));
            out
        }
        CommonEvent::Error { .. } => {
            acc.clear();
            vec![agent.format_stream_chunk(ev, ctx)]
        }
        _ => vec![agent.format_stream_chunk(ev, ctx)],
    }
}

const UNEXPECTED_EOF: &str = "upstream stream ended unexpectedly";
const INTERRUPTED_STREAM: &str = "upstream stream interrupted";

async fn stream_producer(
    res: reqwest::Response,
    agent: Arc<dyn AgentAdapter>,
    backend: Arc<dyn BackendAdapter>,
    mut ctx: StreamCtx,
    tx: mpsc::Sender<Bytes>,
) {
    let mut framer = SseFramer::new();
    let mut acc = ToolAccumulator::new();
    let mut body = std::pin::pin!(res.bytes_stream());

    let failure = loop {
        let next = tokio::select! {
            _ = tx.closed() => return,
            chunk = body.next() => chunk,
        };
        let blocks = match &next {
            Some(Ok(bytes)) => framer.feed(bytes),
            Some(Err(_)) => break INTERRUPTED_STREAM,
            None => framer.finish(),
        };
        for block in blocks {
            for ev in backend.parse_stream_chunk(&block) {
                for chunk in process_event(agent.as_ref(), &mut ctx, &mut acc, &ev) {
                    if tx.send(Bytes::from(chunk)).await.is_err() {
                        return;
                    }
                }
                if matches!(ev, CommonEvent::Done { .. } | CommonEvent::Error { .. }) {
                    return;
                }
            }
        }
        if next.is_none() {
            break UNEXPECTED_EOF;
        }
    };

    let event = CommonEvent::Error {
        message: failure.to_string(),
    };
    let chunk = agent.format_stream_chunk(&event, &mut ctx);
    let _ = tx.send(Bytes::from(chunk)).await;
}

fn upstream_stream_error(message: &str) -> Response {
    json_response(
        StatusCode::BAD_GATEWAY,
        json!({ "error": { "message": message } }),
    )
}

/// Accumulate a transformed upstream stream into one response after successful completion.
async fn accumulate_non_stream(
    res: reqwest::Response,
    agent: &dyn AgentAdapter,
    backend: &dyn BackendAdapter,
    common: &crate::types::CommonRequest,
) -> Response {
    let mut text = String::new();
    let mut acc = ToolAccumulator::new();
    let mut framer = SseFramer::new();
    let mut body = std::pin::pin!(res.bytes_stream());

    let finish_reason = 'body: loop {
        let next = body.next().await;
        let blocks = match &next {
            Some(Ok(bytes)) => framer.feed(bytes),
            Some(Err(_)) => return upstream_stream_error(INTERRUPTED_STREAM),
            None => framer.finish(),
        };
        for block in blocks {
            for ev in backend.parse_stream_chunk(&block) {
                match ev {
                    CommonEvent::Text { text: delta } => text.push_str(&delta),
                    CommonEvent::ToolCallDelta { .. } => acc.push(&ev),
                    CommonEvent::Done { finish_reason } => break 'body finish_reason,
                    CommonEvent::Error { message } => return upstream_stream_error(&message),
                    CommonEvent::ToolCall { .. } => {}
                }
            }
        }
        if next.is_none() {
            return upstream_stream_error(UNEXPECTED_EOF);
        }
    };
    let tool_calls: Vec<CommonToolCall> = acc
        .list()
        .into_iter()
        .filter_map(|ev| match ev {
            CommonEvent::ToolCall {
                id,
                name,
                arguments,
            } => Some(CommonToolCall {
                id,
                name,
                arguments,
            }),
            _ => None,
        })
        .collect();
    let resp = CommonResponse {
        text,
        tool_calls,
        finish_reason,
    };
    json_response(StatusCode::OK, agent.format_response(&resp, common))
}

fn short_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..8].to_string()
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}
