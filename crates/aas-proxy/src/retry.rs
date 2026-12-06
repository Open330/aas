//! Upstream fetch with retry (port of `fetchUpstreamWithRetry` from `proxy/server.ts`).
//!
//! Backends transiently reject with overload/rate errors. HTTP-level failures (network errors,
//! 429/5xx) are universal and retried here; provider-specific body cases (z.ai's 200-with-1305)
//! are delegated to `BackendAdapter::is_retryable`. Retries use exponential backoff + jitter.

use crate::types::{BackendAdapter, UpstreamRequest};
use std::time::Duration;

/// HTTP statuses worth retrying (transient overload / transport).
pub const RETRYABLE_STATUS: [u16; 6] = [408, 429, 500, 502, 503, 504];

/// HTTP statuses never worth retrying — the request itself is invalid or auth is wrong.
pub const FATAL_STATUS: [u16; 7] = [400, 401, 403, 404, 405, 410, 422];

/// Distinguish a transient thrown fetch error (network timeout, DNS hiccup, connection reset) from
/// a permanent one (invalid URL, auth/permission). We err on the side of retrying.
pub fn is_retryable_fetch_error(msg: &str) -> bool {
    let m = msg.to_lowercase();
    !(m.contains("auth")
        || m.contains("forbidden")
        || m.contains("invalid url")
        || m.contains("invalid api key")
        || m.contains("cert")
        || m.contains("hostname"))
}

/// Happy-path check: return the streaming body untouched (no body read) when the response is OK and
/// either it is an event-stream or the backend has no body-level retry hook. Mirrors asx's
/// `res.ok && (ct.includes('event-stream') || !backend?.isRetryable)`.
pub fn should_return_stream(ok: bool, content_type: &str, backend_has_is_retryable: bool) -> bool {
    ok && (content_type.contains("event-stream") || !backend_has_is_retryable)
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum BodyDecision {
    /// Fatal HTTP status — return the error, never retry.
    Fatal,
    /// Retryable and attempts remain — continue the loop.
    Retry,
    /// Non-retryable (or out of attempts) — return the error.
    GiveUp,
}

/// Decide what to do after reading a non-stream / error body.
pub fn classify_body(
    status: u16,
    backend_retryable: bool,
    attempt: u32,
    retries: u32,
) -> BodyDecision {
    if FATAL_STATUS.contains(&status) {
        return BodyDecision::Fatal;
    }
    let retryable = RETRYABLE_STATUS.contains(&status) || backend_retryable;
    if attempt < retries && retryable {
        BodyDecision::Retry
    } else {
        BodyDecision::GiveUp
    }
}

/// `min(30_000, 500 * 2^(attempt-1)) + jitter`. `attempt` is 1-based (only called on retries).
pub fn backoff_ms(attempt: u32, jitter: u64) -> u64 {
    let base = std::cmp::min(30_000u64, 500u64.saturating_mul(1u64 << (attempt - 1)));
    base + jitter
}

/// Jitter in 0..500 without `Math.random` — derived from a fresh v4 UUID (determinism not required).
fn jitter() -> u64 {
    let b = uuid::Uuid::new_v4().into_bytes();
    (u16::from_le_bytes([b[0], b[1]]) as u64) % 500
}

/// Outcome of the upstream fetch. `Stream` carries an unread response body ready to be piped;
/// `Error` carries a status + already-consumed body detail.
pub enum UpstreamOutcome {
    Stream(reqwest::Response),
    Error { status: u16, detail: String },
}

pub(crate) const MAX_RETRIES: u32 = 4;

/// How long one attempt may take to connect and receive the response headers.
///
/// Only the wait for headers is bounded here. A deadline that also covered the body (as
/// `RequestBuilder::timeout` does) cut long streams off partway through, so the body is bounded by
/// [`STREAM_IDLE_TIMEOUT`] between reads instead.
#[cfg(not(test))]
pub(crate) const HEADER_TIMEOUT: Duration = Duration::from_secs(120);
#[cfg(test)]
pub(crate) const HEADER_TIMEOUT: Duration = Duration::from_millis(1500);

/// How long the upstream may go without sending a byte once the response has started. Set on the
/// client (`ClientBuilder::read_timeout`), so it restarts after every read and a stream may run
/// for as long as it keeps producing.
#[cfg(not(test))]
pub(crate) const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
#[cfg(test)]
pub(crate) const STREAM_IDLE_TIMEOUT: Duration = Duration::from_millis(1500);

/// How long a buffered (error or non-event-stream) body may take to arrive in full. Unlike a
/// relayed stream, nothing reaches the client until it is complete, so it keeps a total deadline.
/// An error from a status that is never retried (401 among them) gets a short one, so a renewal
/// is not held up by an upstream that sends headers and then stalls.
#[cfg(not(test))]
const BUFFERED_BODY_TIMEOUT: Duration = Duration::from_secs(120);
#[cfg(test)]
const BUFFERED_BODY_TIMEOUT: Duration = Duration::from_millis(1500);
#[cfg(not(test))]
const ERROR_BODY_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(test)]
const ERROR_BODY_TIMEOUT: Duration = Duration::from_millis(500);

async fn read_buffered_body(res: reqwest::Response, status: u16) -> String {
    let limit = if FATAL_STATUS.contains(&status) {
        ERROR_BODY_TIMEOUT
    } else {
        BUFFERED_BODY_TIMEOUT
    };
    match tokio::time::timeout(limit, res.text()).await {
        Ok(text) => text.unwrap_or_default(),
        Err(_) => format!(
            "upstream body did not complete within {}s",
            limit.as_secs_f32()
        ),
    }
}

/// Send one attempt, giving up if the headers do not arrive within [`HEADER_TIMEOUT`].
async fn send_with_header_timeout(
    req: reqwest::RequestBuilder,
) -> Result<reqwest::Response, String> {
    match tokio::time::timeout(HEADER_TIMEOUT, req.send()).await {
        Ok(Ok(res)) => Ok(res),
        Ok(Err(error)) => Err(error.to_string()),
        Err(_) => Err(format!(
            "upstream sent no response headers within {}s",
            HEADER_TIMEOUT.as_secs_f32()
        )),
    }
}

/// Passthrough relay fetch. Retries the same transport and status classes as
/// [`fetch_upstream_with_retry`], but never reads the body: the response is handed back whatever
/// its content type, so the caller can relay it to the client byte for byte. A non-retryable
/// status (including 4xx) is returned as-is so the client sees the upstream's own error.
pub async fn fetch_passthrough_with_retry(
    client: &reqwest::Client,
    up: &UpstreamRequest,
) -> anyhow::Result<reqwest::Response> {
    fetch_passthrough_with_retry_budget(client, up, MAX_RETRIES).await
}

pub(crate) async fn fetch_passthrough_with_retry_budget(
    client: &reqwest::Client,
    up: &UpstreamRequest,
    retries: u32,
) -> anyhow::Result<reqwest::Response> {
    let mut last_error = String::new();

    for attempt in 0..=retries {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(backoff_ms(attempt, jitter()))).await;
        }
        let mut req = client.post(&up.url);
        for (k, v) in &up.headers {
            req = req.header(k.as_str(), v.as_str());
        }
        match send_with_header_timeout(req.body(up.body.clone())).await {
            Ok(res) => {
                let status = res.status().as_u16();
                if attempt < retries && RETRYABLE_STATUS.contains(&status) {
                    last_error = format!("upstream status {status}");
                    continue;
                }
                return Ok(res);
            }
            Err(error) => {
                last_error = error;
                if attempt < retries && is_retryable_fetch_error(&last_error) {
                    continue;
                }
                break;
            }
        }
    }

    Err(anyhow::anyhow!(if last_error.is_empty() {
        "upstream fetch failed".to_string()
    } else {
        last_error
    }))
}

pub async fn fetch_upstream_with_retry(
    client: &reqwest::Client,
    up: &UpstreamRequest,
    backend: &dyn BackendAdapter,
) -> anyhow::Result<UpstreamOutcome> {
    fetch_upstream_with_retry_budget(client, up, backend, MAX_RETRIES).await
}

pub(crate) async fn fetch_upstream_with_retry_budget(
    client: &reqwest::Client,
    up: &UpstreamRequest,
    backend: &dyn BackendAdapter,
    retries: u32,
) -> anyhow::Result<UpstreamOutcome> {
    let mut last_text = String::new();
    let mut last_status: Option<u16> = None;

    for attempt in 0..=retries {
        if attempt > 0 {
            let ms = backoff_ms(attempt, jitter());
            tokio::time::sleep(Duration::from_millis(ms)).await;
        }
        let mut req = client.post(&up.url);
        for (k, v) in &up.headers {
            req = req.header(k.as_str(), v.as_str());
        }
        let res = match send_with_header_timeout(req.body(up.body.clone())).await {
            Ok(r) => r,
            Err(e) => {
                last_text = e;
                if !is_retryable_fetch_error(&last_text) {
                    break;
                }
                continue;
            }
        };
        let status = res.status().as_u16();
        last_status = Some(status);
        let ok = res.status().is_success();
        let ct = res
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        if should_return_stream(ok, &ct, backend.has_is_retryable()) {
            return Ok(UpstreamOutcome::Stream(res));
        }
        let text = read_buffered_body(res, status).await;
        last_text = text.clone();
        let backend_retryable = backend.is_retryable(status, &text);
        match classify_body(status, backend_retryable, attempt, retries) {
            BodyDecision::Retry => continue,
            _ => {
                return Ok(UpstreamOutcome::Error {
                    status,
                    detail: text,
                })
            }
        }
    }

    match last_status {
        Some(status) => Ok(UpstreamOutcome::Error {
            status,
            detail: last_text,
        }),
        None => Err(anyhow::anyhow!(if last_text.is_empty() {
            "upstream fetch failed".to_string()
        } else {
            last_text
        })),
    }
}
