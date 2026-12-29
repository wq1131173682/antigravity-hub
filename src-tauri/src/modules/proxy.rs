use std::sync::{Mutex, RwLock};
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::watch;
use serde::Serialize;
use reqwest::Client;
use once_cell::sync::Lazy;
use rand::seq::SliceRandom;

use tracing::{info, warn, error};
use super::request_log::{Observed, Trace};

/// Cached models list response, refreshed every 60 seconds
static MODELS_CACHE: once_cell::sync::Lazy<std::sync::Mutex<Option<(String, std::time::Instant)>>> = once_cell::sync::Lazy::new(|| std::sync::Mutex::new(None));
const MODELS_CACHE_TTL_SECS: u64 = 60;

/// Drop the cached `/v1/models` response.
///
/// Must be called whenever the advertised model list changes (platform added,
/// renamed or deleted; model added, renamed, deleted or imported). Without it a
/// client that just created a model would keep receiving the previous list —and
/// the `<platform>:<model>` ids it advertises — for up to a minute.
pub fn invalidate_models_cache() {
    if let Ok(mut cache) = MODELS_CACHE.lock() {
        *cache = None;
    }
}

/// Initial retry budget for one proxied request, in seconds.
///
/// This is a *floor*, not a hard cap: when every candidate key is merely
/// cooling down from an upstream 429, the deadline is extended (see the
/// empty-candidate branch in `forward_with_retry`) so a recoverable
/// account-level rate limit is waited out instead of being reported as a
/// hard failure.
const RETRY_BUDGET_BASE_SECS: i64 = 60;

/// Hard ceiling for the extended retry budget, measured from the moment the
/// request arrived. Bounds how long a client may be held waiting for a
/// rate-limited key pool to recover. Anchored to the request start (never to
/// "now") so repeated extensions cannot push it forward forever.
const RETRY_BUDGET_MAX_SECS: i64 = 180;

/// Slack added when extending the deadline to cover a known cooldown expiry,
/// so the retry lands just after the cooldown lifts rather than exactly on it.
const RETRY_BUDGET_GRACE_SECS: i64 = 2;

/// Helper: build an HTTP error response without `.unwrap()`.
/// Returns an axum Response with the given status code and body text.
fn error_response(status: u16, body: String) -> axum::response::Response {
    axum::response::Response::builder()
        .status(status)
        .body(axum::body::Body::from(body))
        // If builder() itself fails (e.g., invalid status code), fall back to 500.
        .unwrap_or_else(|_| {
            axum::response::Response::new(axum::body::Body::from(
                format!("Internal error (status={})", status),
            ))
        })
}

/// Like `error_response`, but advertises how long the client should wait and
/// emits an OpenAI-compatible JSON error object.
///
/// Used for the "all keys cooling down" case: the request was not misrouted and
/// the proxy is not broken, the upstream is throttling the account. Clients that
/// understand `Retry-After` (most OpenAI-compatible SDKs) back off cleanly
/// instead of treating it as a hard failure, and the JSON shape matches what
/// those SDKs parse for `error.message` / `error.code`.
fn error_response_with_retry_after(
    status: u16,
    message: String,
    retry_after_secs: u64,
) -> axum::response::Response {
    let payload = serde_json::json!({
        "error": {
            "message": message,
            "type": "rate_limit_error",
            "code": "upstream_rate_limited",
            "retry_after": retry_after_secs,
        }
    });
    axum::response::Response::builder()
        .status(status)
        .header("retry-after", retry_after_secs.to_string())
        .header("content-type", "application/json")
        .body(axum::body::Body::from(payload.to_string()))
        .unwrap_or_else(|_| {
            axum::response::Response::new(axum::body::Body::from(
                format!("Internal error (status={})", status),
            ))
        })
}

/// Shared HTTP client for LLM API calls.
///
/// The total timeout is a generous 1 hour (3600s). It MUST NOT be a short
/// wall-clock cap like 300s: reqwest's `.timeout()` bounds the ENTIRE request
/// including streaming body reads, and relays such as Agnes buffer the full
/// response before streaming it out. A single generation (long reasoning +
/// web_search + tool calls) can legitimately exceed 5 minutes —a 300s cap
/// aborts the stream mid-response, which surfaced as "conversation got
/// interrupted after a few minutes". Genuinely dead streams are still caught
/// by the idle timeouts in `transform_stream_to_responses` (first-chunk /
/// inter-chunk) and by this total cap as a last resort.
/// Wrapped in RwLock so the proxy URL can be changed at runtime.
/// Default: direct connection (no proxy).
static PROXY_CLIENT: Lazy<RwLock<Client>> = Lazy::new(|| {
    RwLock::new(build_http_client(None))
});

/// Build an HTTP client with an optional proxy URL.
/// When `proxy_url` is None or empty, direct connection is used.
fn build_http_client(proxy_url: Option<&str>) -> Client {
    let mut builder = Client::builder()
        // Overall backstop for streaming responses (kept generous so long
        // generations are not cut off). Per-connection stalls are handled by
        // connect_timeout / tcp_keepalive below.
        .timeout(std::time::Duration::from_secs(3600))
        // Bound connection establishment so a dead/black-holed upstream fails
        // fast instead of hanging the whole request (which surfaced as
        // "second conversation gets no response, needs several retries" —the
        // client reused a stale pooled socket and blocked until the client's
        // own timeout).
        .connect_timeout(std::time::Duration::from_secs(20))
        // Detect dead upstream sockets that silently dropped the connection.
        .tcp_keepalive(Some(std::time::Duration::from_secs(60)))
        // Do NOT reuse idle pooled connections. Many upstream gateways close
        // keep-alive connections after a short idle window; a pooled socket
        // that the server already closed causes the next request to hang until
        // TCP timeout / RST. A fresh connection per request is a negligible
        // cost next to a multi-second LLM generation and eliminates the entire
        // stale-connection class of hangs.
        .pool_max_idle_per_host(0);
    if let Some(url) = proxy_url {
        if !url.is_empty() {
            match reqwest::Proxy::all(url) {
                Ok(proxy) => {
                    info!("Using upstream proxy: {}", url);
                    builder = builder.proxy(proxy);
                }
                Err(e) => {
                    warn!("Invalid proxy URL '{}': {}, falling back to direct connection", url, e);
                }
            }
        }
    }
    builder.build().unwrap_or_else(|e| {
        // Never panic here: this runs while the caller holds the PROXY_CLIENT
        // write lock, and a panic would poison it for every later reader.
        warn!("Failed to build HTTP client ({}), falling back to a default client", e);
        Client::new()
    })
}

/// Initialize the proxy client from config (called on app startup).
/// Overwrites the current client with one built from the given proxy URL.
pub fn init_proxy_client(proxy_url: Option<String>) {
    let mut guard = PROXY_CLIENT.write().unwrap_or_else(|e| e.into_inner());
    *guard = build_http_client(proxy_url.as_deref());
}

/// Update the proxy client at runtime with a new proxy URL.
/// When `proxy_url` is None or empty, reverts to direct connection.
/// The proxy server does NOT need to be restarted —the new client is used
/// immediately for subsequent requests.
pub fn update_proxy_client(proxy_url: Option<String>) {
    info!("Updating proxy client, proxy_url={:?}", proxy_url);
    let mut guard = PROXY_CLIENT.write().unwrap_or_else(|e| e.into_inner());
    *guard = build_http_client(proxy_url.as_deref());
}

/// Proxy server status
#[derive(Debug, Clone, Serialize)]
pub struct ProxyStatus {
    pub running: bool,
    pub port: u16,
    pub host: String,
}

static PROXY_RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static PROXY_PORT: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(5343);
static PROXY_HOST: once_cell::sync::Lazy<std::sync::Mutex<String>> =
    once_cell::sync::Lazy::new(|| std::sync::Mutex::new("127.0.0.1".to_string()));
static SHUTDOWN_TX: Mutex<Option<watch::Sender<bool>>> = Mutex::new(None);

/// Initialize proxy port from config (called on app startup)
pub fn init_proxy_port(port: u16) {
    PROXY_PORT.store(port, std::sync::atomic::Ordering::Relaxed);
}

/// Initialize proxy host from config (called on app startup)
pub fn init_proxy_host(host: String) {
    if let Ok(mut h) = PROXY_HOST.lock() {
        *h = host;
    }
}

/// Set the proxy port at runtime (persisted to config separately)
pub fn set_proxy_port_static(port: u16) {
    info!("PROXY_PORT static set to {}", port);
    PROXY_PORT.store(port, std::sync::atomic::Ordering::Relaxed);
}

/// Set the proxy host at runtime (persisted to config separately)
pub fn set_proxy_host_static(host: String) {
    if let Ok(mut h) = PROXY_HOST.lock() {
        info!("PROXY_HOST static set to {}", host);
        *h = host;
    }
}

/// Start the proxy server using the current PROXY_PORT and PROXY_HOST static values
pub async fn start_proxy() -> Result<(), String> {
    let port = PROXY_PORT.load(std::sync::atomic::Ordering::Relaxed);
    let host = PROXY_HOST.lock().unwrap_or_else(|e| e.into_inner()).clone();
    info!("start_proxy called, host={}, port={}", host, port);

    if PROXY_RUNNING.load(std::sync::atomic::Ordering::Relaxed) {
        return Err("Proxy is already running".to_string());
    }
    info!("start_proxy: not already running, proceeding...");

    let (tx, rx) = watch::channel(false);
    {
        info!("start_proxy: acquiring SHUTDOWN_TX lock...");
        let mut lock = SHUTDOWN_TX.lock().map_err(|e| format!("Failed to lock shutdown: {}", e))?;
        info!("start_proxy: SHUTDOWN_TX lock acquired");
        *lock = Some(tx);
    }
    info!("start_proxy: shutdown channel set up");

    info!("Starting proxy server on port {}", port);

    info!("start_proxy: creating router...");
    let app = create_router();
    info!("start_proxy: router created");

    info!("start_proxy: binding to {}:{}...", host, port);
    let listener = tokio::net::TcpListener::bind(format!("{}:{}", host, port))
        .await
        .map_err(|e| format!("Failed to bind to {}:{}: {}", host, port, e))?;
    info!("start_proxy: bound successfully to {}:{}", host, port);

    PROXY_RUNNING.store(true, std::sync::atomic::Ordering::Relaxed);
    info!("Proxy server listening on {}:{}", host, port);

    // Run the server with graceful shutdown
    info!("start_proxy: spawning axum server...");
    tokio::spawn(async move {
        info!("axum server task started");
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                info!("graceful shutdown listener started");
                let mut rx = rx;
                loop {
                    // `Err` means every sender is gone (the shutdown channel
                    // was replaced or dropped) — the server can no longer be
                    // stopped by anyone, so stop it now. `.ok()` used to
                    // swallow it and spin this loop at 100% CPU forever.
                    if rx.changed().await.is_err() {
                        info!("shutdown channel closed, stopping proxy");
                        break;
                    }
                    if *rx.borrow() {
                        info!("shutdown signal received, breaking");
                        break;
                    }
                }
            })
            .await
            .ok();
        info!("Proxy server stopped");
        PROXY_RUNNING.store(false, std::sync::atomic::Ordering::Relaxed);
    });
    info!("start_proxy: axum server spawned, returning Ok");

    Ok(())
}

/// Stop the proxy server
pub fn stop_proxy() -> Result<(), String> {
    let mut lock = match SHUTDOWN_TX.lock() {
        Ok(l) => l,
        Err(poisoned) => {
            // If poisoned, recover by taking the inner value
            poisoned.into_inner()
        }
    };
    if let Some(tx) = lock.take() {
        tx.send(true).map_err(|_| "Failed to send shutdown signal".to_string())?;
        PROXY_RUNNING.store(false, std::sync::atomic::Ordering::Relaxed);
        info!("Proxy shutdown signal sent");
        Ok(())
    } else {
        Err("Proxy was not running".to_string())
    }
}

/// Get proxy status
pub fn get_proxy_status() -> ProxyStatus {
    let host = PROXY_HOST.lock()
        .map(|h| h.clone())
        .unwrap_or_else(|e| e.into_inner().clone());
    ProxyStatus {
        running: PROXY_RUNNING.load(std::sync::atomic::Ordering::Relaxed),
        port: PROXY_PORT.load(std::sync::atomic::Ordering::Relaxed),
        host,
    }
}

/// Create the Axum router with proxy handler
fn create_router() -> axum::Router {
    axum::Router::new()
        .route("/*path", axum::routing::any(proxy_handler))
}

/// Detect a request body that is actually an ENTIRE HTTP/1.1 message
/// (request line + headers) instead of a JSON payload, and extract the
/// embedded JSON body (the part after the header/body separator).
///
/// Some agent clients (e.g. WorkBuddy's session-opening probe request,
/// identified by headers such as `X-Agent-Intent: cr`) send their first
/// request with the full HTTP message text as the POST body. Forwarding that
/// raw text upstream produces 400 "invalid arguments". This function recovers
/// the real JSON payload so the proxy can process it normally.
///
/// Header/body separators handled (in priority order):
///   - `"\r\n\r\n"` —standard HTTP/1.1
///   - `"\n\n"` —LF-only
///   - a SINGLE `"\r\n"` / `"\n"` between the last header and the JSON payload.
///     Some SDKs (WorkBuddy among them) emit the body immediately after the
///     final header with only one line break instead of the required blank
///     line. Without recovering the JSON in that case the request was silently
///     answered with `200 OK` (treated as a liveness probe) and the real chat
///     message was dropped —which surfaced as "the first conversation stops
///     immediately with no output".
///
/// Returns `Some(inner_json_bytes)` when the body looks like an HTTP request
/// text and its embedded payload is valid JSON; `None` otherwise (so a genuine
/// headers-only probe is left for the caller to acknowledge with 200).
fn extract_json_from_http_text(body: &[u8]) -> Option<Vec<u8>> {
    let text = std::str::from_utf8(body).ok()?;
    let first_line = text.lines().next()?;

    // Request line must look like: "METHOD target HTTP/1.x"
    let is_http_request_line = first_line.starts_with("POST ")
        || first_line.starts_with("GET ")
        || first_line.starts_with("PUT ")
        || first_line.starts_with("PATCH ")
        || first_line.starts_with("DELETE ")
        || first_line.starts_with("OPTIONS ");
    if !is_http_request_line {
        return None;
    }

    // Locate where the JSON body begins.
    let body_start: usize = if let Some(pos) = text.find("\r\n\r\n") {
        // Standard HTTP/1.1: blank line terminates the header block.
        pos + 4
    } else if let Some(pos) = text.find("\n\n") {
        pos + 2
    } else {
        // No blank-line separator. Some clients join the final header and the
        // JSON payload with a single CRLF/LF. Fall back to the first '{', which
        // marks the start of the embedded JSON object.
        text.find('{')?
    };

    let inner = text[body_start..].trim();
    if inner.is_empty() {
        return None;
    }

    // Embedded payload must be valid JSON —otherwise we don't touch the body.
    serde_json::from_str::<serde_json::Value>(inner).ok()?;
    Some(inner.as_bytes().to_vec())
}

/// Detect whether the body is an entire HTTP/1.1 request message text
/// (request line + headers), even if it carries no message payload.
///
/// WorkBuddy's session-opening probe sends only the request line + headers
/// as the POST body (no `\r\n\r\n` separator, no JSON payload). We must not
/// hard-reject that —it is a liveness/session probe, not a real chat call.
fn looks_like_http_request_text(body: &[u8]) -> bool {
    let Some(text) = std::str::from_utf8(body).ok() else {
        return false;
    };
    let Some(first_line) = text.lines().next() else {
        return false;
    };
    ["POST ", "GET ", "PUT ", "PATCH ", "DELETE ", "OPTIONS ", "HEAD "]
        .iter()
        .any(|m| first_line.starts_with(m))
}

/// SSE keepalive interval for transparent streaming pass-through.
///
/// When the proxy streams upstream SSE chunks directly to a chat client
/// (Chat Completions path, no Responses API translation), the proxy does
/// nothing else on the wire. If the upstream is slow (e.g. reasoning models
/// before the first tool call, or anything that buffers upstream), the
/// client's SSE implementation will eventually give up on an idle connection
/// and close it —surfacing as "the assistant's response cut off mid-stream".
///
/// To prevent that, we wrap the upstream `bytes_stream` with a keepalive
/// stream (`SseKeepaliveStream`) that periodically emits an SSE comment frame
/// (`": ping\n\n"`). SSE comments are ignored by every compliant SSE client
/// and keep the underlying TCP socket live.
///
/// CRITICAL: the comment is injected ONLY at a complete SSE event boundary
/// (`\n\n`). Injecting it while the upstream is mid `data:` frame —exactly
/// what happens during a tool-call reasoning gap —would terminate that frame
/// early and hand the client truncated JSON, aborting the conversation ("cut
/// off after a tool call"). When the stream is silent inside a partial frame,
/// the wrapper stays quiet and lets the upstream finish the event.
///
/// Default: 25 seconds. Most SSE implementations tolerate 30-60s of silence;
/// staying well under that ceiling keeps us safe across browsers, Electron's
/// `EventSource`, and `fetch`+ReadableStream consumers while not polluting
/// the wire with unnecessary frames.
const SSE_KEEPALIVE_INTERVAL_SECS: u64 = 25;

/// SSE keepalive frame. A line beginning with `:` is an SSE comment and is
/// silently discarded by every compliant client.
const SSE_KEEPALIVE_BYTES: &[u8] = b": ping\n\n";

/// Upper bound on a response we are willing to buffer in memory to read its
/// `usage` block. Anything bigger is relayed as a raw stream instead (usage is
/// then not counted) — a 60 MB base64 image response should never be copied
/// into the proxy's heap just to look at three numbers.
const MAX_BUFFERED_RESPONSE_BYTES: u64 = 16 * 1024 * 1024;

/// Monotonic request counter so proxy logs can be correlated: how many
/// requests actually reached the proxy vs. how many the client believes it
/// sent. Each incoming HTTP request through `proxy_handler` —/// `forward_with_retry` gets one sequential id.
static REQ_SEQ: AtomicU64 = AtomicU64::new(0);

/// Adapt an upstream byte stream into one that emits periodic SSE comment
/// frames whenever the upstream stays silent for `keepalive_secs`.
///
/// - Every `Ok(bytes)` from the upstream is forwarded unchanged AND resets
///   the keepalive timer (so a chatty stream never gets a spurious ping
///   tacked onto the middle of a real chunk).
/// - If the upstream stays idle for `keepalive_secs`, an SSE comment frame
///   is yielded instead so the client never sees a "no bytes for too long"
///   gap on the socket.
/// - Upstream errors and end-of-stream are passed through verbatim —we
///   never fabricate success or stretch a dead stream past its real end.
///
/// The `Sleep` is held behind `Pin<Box<_>>` because `tokio::time::Sleep` is
/// not `Unpin` and the only way to call its `poll` / `reset` methods is
/// through a `Pin<&mut Sleep>`. Box-pinning keeps the wrapper itself
/// `Unpin`, so callers can construct it on the stack and pass it straight
/// to `Body::from_stream`.
pub(crate) struct SseKeepaliveStream<S, E> {
    inner: S,
    next_ping_at: std::pin::Pin<Box<tokio::time::Sleep>>,
    keepalive_secs: u64,
    /// Request tag echoed in the end-of-stream summary log.
    tag: String,
    /// Payload bytes relayed downstream (keepalive comments excluded).
    bytes_relayed: u64,
    /// Upstream chunks relayed downstream.
    chunks_relayed: u64,
    /// Keepalive comment frames injected.
    pings_sent: u64,
    /// Last two relayed bytes, used to detect whether we are sitting on a
    /// complete SSE event boundary (`\n\n` / `\r\n`). A keepalive comment may
    /// ONLY be injected at a boundary; injecting it mid partial `data:` frame
    /// would terminate that frame early and hand the client truncated JSON
    /// (e.g. a tool_call), surfacing as "conversation cut off after a tool
    /// call". Initialized to `\n\n` so the very start of the stream is treated
    /// as a boundary.
    trailing: [u8; 2],
    /// E is only used in the Stream impl bound; the field keeps the struct
    /// generic over the upstream error type without affecting layout.
    _phantom: std::marker::PhantomData<E>,
}

impl<S, E> SseKeepaliveStream<S, E> {
    pub(crate) fn new(inner: S, keepalive_secs: u64, tag: impl Into<String>) -> Self {
        let now = tokio::time::Instant::now();
        let sleep = tokio::time::sleep_until(
            now + std::time::Duration::from_secs(keepalive_secs),
        );
        Self {
            inner,
            next_ping_at: Box::pin(sleep),
            keepalive_secs,
            tag: tag.into(),
            bytes_relayed: 0,
            chunks_relayed: 0,
            pings_sent: 0,
            trailing: *b"\n\n",
            _phantom: std::marker::PhantomData,
        }
    }

    /// Update the trailing-2-bytes window with the last bytes of `bytes`,
    /// tracking across chunk boundaries so we always know whether the relayed
    /// stream ends on a complete SSE event delimiter.
    fn update_trailing(&mut self, bytes: &[u8]) {
        let len = bytes.len();
        if len >= 2 {
            self.trailing = [bytes[len - 2], bytes[len - 1]];
        } else if len == 1 {
            self.trailing = [self.trailing[1], bytes[0]];
        }
        // len == 0: window unchanged
    }

    /// True when the relayed stream is sitting on a complete SSE event
    /// boundary, i.e. safe to inject a `: ping` comment frame.
    fn at_event_boundary(&self) -> bool {
        self.trailing == [b'\n', b'\n'] || self.trailing == [b'\r', b'\n']
    }
}

// Explicit Unpin impl: every field is Unpin when S is Unpin
// (`Pin<Box<...>>`, primitives, String, PhantomData are all unconditionally
// Unpin), so the struct is Unpin. Pinning is only needed for the upstream
// future inside `next_ping_at`, which is already Box-pinned. Without this
// explicit marker the generic <S, E> form can fail to expose Unpin to the
// Stream::poll_next signature (`Pin<&mut Self>` needs Self: Unpin to take
// `&mut *self`).
impl<S, E> Unpin for SseKeepaliveStream<S, E> where S: Unpin {}

impl<S, E> futures::Stream for SseKeepaliveStream<S, E>
where
    S: futures::Stream<Item = Result<bytes::Bytes, E>> + Unpin,
    E: std::error::Error + Send + Sync + 'static,
{
    type Item = Result<bytes::Bytes, Box<dyn std::error::Error + Send + Sync + 'static>>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        use std::future::Future;
        // SAFETY: we never move out of `inner` or `next_ping_at`; both fields
        // are pinned through `&mut *self`.
        let me = &mut *self;

        // Data path —try upstream first. Real data always wins so a chunk
        // never gets a comment frame glued to its tail.
        match std::pin::Pin::new(&mut me.inner).poll_next(cx) {
            std::task::Poll::Ready(Some(Ok(bytes))) => {
                // Receipt of real data fully resets the keepalive timer so
                // that subsequent silence is measured from "now", not from
                // some earlier quiet period.
                let now = tokio::time::Instant::now();
                let pinned = me.next_ping_at.as_mut();
                pinned.reset(now + std::time::Duration::from_secs(me.keepalive_secs));
                me.bytes_relayed += bytes.len() as u64;
                me.chunks_relayed += 1;
                me.update_trailing(&bytes);
                return std::task::Poll::Ready(Some(Ok(bytes)));
            }
            std::task::Poll::Ready(Some(Err(e))) => {
                warn!(
                    "{} pass-through stream error after {} bytes / {} chunks: {}",
                    me.tag, me.bytes_relayed, me.chunks_relayed, e
                );
                return std::task::Poll::Ready(Some(Err(Box::new(e))));
            }
            std::task::Poll::Ready(None) => {
                // End-of-stream summary. This is the only visibility into the
                // pass-through path (the bytes are relayed verbatim, never
                // parsed), so it is what distinguishes "the upstream sent no
                // content" from "the client did not render what we relayed"
                // when a reply appears to be missing.
                if !me.tag.is_empty() {
                    info!(
                        "{} pass-through stream finished: relayed {} bytes in {} chunks, {} keepalive pings{}",
                        me.tag,
                        me.bytes_relayed,
                        me.chunks_relayed,
                        me.pings_sent,
                        if me.bytes_relayed == 0 {
                            " => EMPTY upstream body (client will show no reply)"
                        } else {
                            ""
                        }
                    );
                }
                return std::task::Poll::Ready(None);
            }
            std::task::Poll::Pending => {}
        }

        // Keepalive path —only reached when the upstream produced no data
        // this call. If the silence has lasted long enough, inject a comment
        // frame AND re-arm —but ONLY when we are sitting on a complete SSE
        // event boundary.
        if me.next_ping_at.as_mut().as_mut().poll(cx).is_ready() {
            if me.at_event_boundary() {
                // Safe to inject: the stream is between complete events, so the
                // comment's trailing blank line cannot prematurely terminate a
                // partial `data:` frame (which would hand the client truncated
                // JSON and abort the conversation mid tool-call).
                let now = tokio::time::Instant::now();
                me.next_ping_at.as_mut().reset(now + std::time::Duration::from_secs(me.keepalive_secs));
                me.pings_sent += 1;
                // `: ping\n\n` ends on a blank line, so we stay at a boundary.
                me.trailing = *b"\n\n";
                return std::task::Poll::Ready(Some(Ok(bytes::Bytes::from_static(
                    SSE_KEEPALIVE_BYTES,
                ))));
            } else {
                // Upstream went silent in the MIDDLE of a partial `data:` frame
                // (very common during tool-call reasoning gaps). Do NOT inject a
                // comment here —re-arm and keep waiting for the upstream to
                // finish the event first. If the stream is genuinely dead, the
                // client's own timeout ends it; we must not fabricate a frame
                // that corrupts the partial one we already relayed.
                let now = tokio::time::Instant::now();
                me.next_ping_at.as_mut().reset(now + std::time::Duration::from_secs(me.keepalive_secs));
                // `reset` re-registers the timer but does NOT store a waker
                // (the previous one was consumed when it fired). Polling once
                // more hands the timer the current waker — without it the
                // re-armed timer would fire silently and the stream would
                // never be woken for the next keepalive.
                let _ = me.next_ping_at.as_mut().as_mut().poll(cx);
                return std::task::Poll::Pending;
            }
        }

        std::task::Poll::Pending
    }
}

/// Handle `/v1/models` requests —return the models configured in Antigravity Hub
/// in OpenAI-compatible format.
///
/// Every id is namespaced as `<platform_prefix>:<model_name>` so that a single
/// unified `/v1` endpoint can address the models of every platform, and two
/// platforms offering the same model name stay distinguishable. The raw name is
/// kept in the extra `model` field, and `owned_by` carries the platform prefix
/// (it used to carry the opaque platform UUID, which clients cannot use).
///
/// OpenAI format:
/// ```json
/// {
///   "object": "list",
///   "data": [
///     {
///       "id": "sensenova:deepseek-v4-flash",
///       "object": "model",
///       "created": 1234567890,
///       "owned_by": "sensenova",
///       "model": "deepseek-v4-flash"
///     }
///   ]
/// }
/// ```
fn handle_models_request(platform_filter: Option<&str>) -> axum::response::Response {
    use crate::modules::config;
    use crate::modules::model_manager;
    // Cache only the global (prefix-agnostic) list. Per-platform filtered lists
    // are computed fresh so a cached global list is never served for a
    // platform-scoped request.
    let is_global = platform_filter.is_none();
    if is_global {
        let cache = MODELS_CACHE.lock().unwrap();
        if let Some((ref cached_body, ref cached_at)) = *cache {
            if cached_at.elapsed().as_secs() < MODELS_CACHE_TTL_SECS {
                return axum::response::Response::builder()
                    .status(200)
                    .header("content-type", "application/json")
                    .header("x-cache", "HIT")
                    .body(axum::body::Body::from(cached_body.clone()))
                    .unwrap_or_else(|_| {
                        axum::response::Response::new(axum::body::Body::from("{\"error\":\"internal error\"}"))
                    });
            }
        }
    }
    let mut data: Vec<serde_json::Value> = Vec::new();
    match config::load_app_config() {
        Ok(cfg) => {
            info!("handle_models_request: loaded config with {} platforms", cfg.platforms.len());
            for platform in &cfg.platforms {
                // When a platform prefix is supplied (e.g. /sensenova/v1/models),
                // return only that platform's models. Otherwise return all.
                if let Some(filter) = platform_filter {
                    if platform.path_prefix != filter {
                        continue;
                    }
                }
                match model_manager::list_models(&platform.id) {
                    Ok(models) => {
                        info!("handle_models_request: platform '{}' has {} models", platform.id, models.len());
                        for model in &models {
                            // Pass-through first: a value on the local record
                            // (from upstream or typed by hand) always wins.
                            // Only a missing field falls back to the gateway
                            // rule file, so an unknown model still omits it.
                            let (rule_input, rule_output) =
                                super::model_specs::lookup(&model.model_name);
                            let max_input_tokens = model.max_input_tokens.or(rule_input);
                            let max_output_tokens = model.max_output_tokens.or(rule_output);
                            let mut entry = serde_json::json!({
                                "id": namespaced_model_id(&platform.path_prefix, &model.model_name),
                                "object": "model",
                                "created": model.created_at,
                                "owned_by": platform.path_prefix,
                                "model": model.model_name,
                            });
                            if let Some(ctx) = max_input_tokens {
                                entry["max_input_tokens"] = serde_json::json!(ctx);
                            }
                            if let Some(out) = max_output_tokens {
                                entry["max_output_tokens"] = serde_json::json!(out);
                            }
                            data.push(entry);
                        }
                    }
                    Err(e) => {
                        warn!("handle_models_request: list_models error for platform '{}': {}", platform.id, e);
                    }
                }
            }
        }
        Err(e) => {
            warn!("handle_models_request: load_app_config failed: {}", e);
        }
    }
    info!("handle_models_request: returning {} models total", data.len());
    let response_body = serde_json::json!({
        "object": "list",
        "data": data,
    });
    let body_str = serde_json::to_string(&response_body).unwrap_or_else(|_| "{\"error\":\"internal error\"}".to_string());
    // Update cache only for the global list.
    if is_global {
        let mut cache = MODELS_CACHE.lock().unwrap();
        *cache = Some((body_str.clone(), std::time::Instant::now()));
    }
    axum::response::Response::builder()
        .status(200)
        .header("content-type", "application/json")
        .header("x-cache", "MISS")
        .body(axum::body::Body::from(body_str))
        .unwrap_or_else(|_| {
            axum::response::Response::new(axum::body::Body::from("{\"error\":\"internal error\"}"))
        })
}


/// Result of refreshing models from upstream (full-sync variant)
#[derive(Debug, Clone, Serialize)]
pub struct RefreshModelsResult {
    pub updated: Vec<String>,
    pub created: Vec<String>,
    pub total_upstream: usize,
    pub total_local_before: usize,
    pub message: String,
}

/// A single model as reported by the upstream `/v1/models` endpoint,
/// WITHOUT importing it. Used by the selective-import flow.
#[derive(Debug, Clone, Serialize)]
pub struct UpstreamModelInfo {
    pub model_name: String,
    pub display_name: String,
    pub max_input_tokens: Option<u64>,
    pub max_output_tokens: Option<u64>,
    /// Whether a local model with this name already exists for the platform.
    pub already_imported: bool,
    pub source_path: Option<String>,
}

/// Result of a selective model import.
#[derive(Debug, Clone, Serialize)]
pub struct ImportModelsResult {
    pub imported: Vec<String>,
    pub skipped: Vec<String>,
    pub message: String,
}

fn origin_path(base: &str, path: &str) -> Result<String, String> {
    let mut url = url::Url::parse(base).map_err(|e| e.to_string())?;
    url.set_path(path);
    url.set_query(None);
    url.set_fragment(None);
    Ok(url.to_string())
}

pub async fn get_upstream_usage(platform_id: &str, key_id: &str) -> Result<serde_json::Value, String> {
    let cfg = crate::modules::config::load_app_config()?;
    let platform = cfg.platforms.iter().find(|p| p.id == platform_id).ok_or("Platform not found")?;
    let key = crate::modules::keystore::list_keys(platform_id)?.into_iter()
        .find(|k| k.id == key_id && k.is_active()).ok_or("No active key")?;
    let root = origin_path(&platform.base_url, "/usage")?;
    let mut urls = vec![root, deduplicate_url_path(&platform.base_url, "/usage")];
    urls.dedup();
    fetch_json(urls, &key.key_value, false).await
}

async fn fetch_upstream_model_list(platform_id: &str) -> Result<Vec<UpstreamModelInfo>, String> {
    use crate::modules::config;
    use crate::modules::keystore;

    // Load platform info
    let cfg = config::load_app_config()?;
    let platform = cfg.platforms.iter()
        .find(|p| p.id == platform_id)
        .ok_or_else(|| format!("Platform not found: {}", platform_id))?;

    // Get an active API key
    let keys = keystore::list_keys(platform_id)?;
    let active_key = keys.iter()
        .find(|k| k.is_active())
        .map(|k| k.key_value.clone())
        .ok_or_else(|| format!(
            "No active API keys available for platform '{}'. Please add at least one active API key first.",
            platform.name
        ))?;

    discover_models(platform, &active_key).await
}

async fn discover_models(platform: &crate::models::Platform, key: &str) -> Result<Vec<UpstreamModelInfo>, String> {
    use futures::StreamExt;
    let mut defaults = vec![
        deduplicate_url_path(&platform.base_url, "/v1/models"),
        deduplicate_url_path(&platform.base_url, "/models"),
    ];
    defaults.dedup();
    let mut sources = vec![(None, defaults)];
    for path in &platform.model_paths {
        let url = origin_path(&platform.base_url, &format!("{path}/models"))?;
        if url != sources[0].1[0] {
            sources.push((Some(path.clone()), vec![url]));
        }
    }
    // Buffered preserves configuration order even when a later root responds first.
    let mut requests = futures::stream::iter(sources.into_iter().map(|(path, urls)| async move {
        (path, fetch_json(urls, key, true).await)
    })).buffered(4);
    let mut seen = std::collections::HashSet::new();
    let mut models = Vec::new();
    let mut errors = Vec::new();
    while let Some((path, response)) = requests.next().await {
        match response {
            Ok(body) => {
                for model in parse_models(&body, path) {
                    if seen.insert(model.model_name.clone()) {
                        models.push(model);
                    }
                }
            }
            Err(e) => {
                warn!("Model discovery failed: {}", e);
                errors.push(e);
            }
        }
    }
    if models.is_empty() && !errors.is_empty() {
        return Err(errors.join("\n"));
    }
    Ok(models)
}

async fn fetch_json(url_candidates: Vec<String>, active_key: &str, expect_models: bool) -> Result<serde_json::Value, String> {
    let client = PROXY_CLIENT.read().unwrap_or_else(|e| e.into_inner()).clone();
    let mut errors = Vec::new();
    for url in &url_candidates {
        match client.get(url)
            .header("Authorization", format!("Bearer {}", active_key))
            .header("Content-Type", "application/json")
            .timeout(std::time::Duration::from_secs(15))
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => match resp.json::<serde_json::Value>().await {
                Ok(json) if !expect_models || model_array(&json).is_some() => return Ok(json),
                Ok(_) => errors.push(format!("{url}: expected a model list")),
                Err(e) => errors.push(format!("{url}: {e}")),
            },
            Ok(resp) => errors.push(format!("{url}: HTTP {}", resp.status())),
            Err(e) => errors.push(format!("{url}: {e}")),
        }
    }
    Err(errors.join("\n"))
}

fn model_array(body: &serde_json::Value) -> Option<&Vec<serde_json::Value>> {
    body.get("data").and_then(|d| d.as_array()).or_else(|| body.as_array())
}

fn parse_models(body: &serde_json::Value, source_path: Option<String>) -> Vec<UpstreamModelInfo> {
    let Some(upstream_models) = model_array(body) else { return Vec::new() };
    let mut result = Vec::new();
    for upstream_model in upstream_models {
        let model_id = upstream_model.get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("");

        if model_id.is_empty() {
            continue;
        }

        let display_name = upstream_model.get("display_name")
            .or_else(|| upstream_model.get("name"))
            .and_then(|v| v.as_str())
            .unwrap_or(model_id)
            .to_string();

        // Try to extract context window (input) from various field names.
        // sensenova uses `context_length`; OpenAI-compat uses
        // `max_input_tokens` / `max_input_length` / `context_window`.
        let max_input_tokens = upstream_model.get("max_input_tokens")
            .or_else(|| upstream_model.get("max_input_length"))
            .or_else(|| upstream_model.get("context_window"))
            .or_else(|| upstream_model.get("max_context_length"))
            .or_else(|| upstream_model.get("context_length"))
            .and_then(|v| v.as_u64());

        // Try to extract max output tokens. sensenova uses `max_output_length`;
        // OpenAI-compat usually does not expose it in /v1/models.
        let max_output_tokens = upstream_model.get("max_output_tokens")
            .or_else(|| upstream_model.get("max_output_length"))
            .and_then(|v| v.as_u64());

        result.push(UpstreamModelInfo {
            model_name: model_id.to_owned(),
            display_name,
            max_input_tokens,
            max_output_tokens,
            already_imported: false,
            source_path: source_path.clone(),
        });
    }
    result
}

/// List models available on the upstream WITHOUT importing them.
/// Each entry is marked `already_imported` when a local model with the same
/// name and source exists, so the UI can pre-check / gray out existing models.
pub async fn list_upstream_models(platform_id: &str) -> Result<Vec<UpstreamModelInfo>, String> {
    let upstream = fetch_upstream_model_list(platform_id).await?;
    let local_models = crate::modules::model_manager::list_models(platform_id)?;
    let mut result = upstream;
    for model in &mut result {
        model.already_imported = local_models.iter().any(|m| {
            m.model_name == model.model_name && m.source_path == model.source_path
        });
    }
    Ok(result)
}

/// Import ONLY the selected model names from the upstream list.
/// Reimporting a moved model changes only its source, preserving quotas and associations.
pub async fn import_models(platform_id: &str, model_names: Vec<String>) -> Result<ImportModelsResult, String> {
    use crate::modules::model_manager;

    let upstream = fetch_upstream_model_list(platform_id).await?;
    let local_models = model_manager::list_models(platform_id)?;

    let mut imported = Vec::new();
    let mut skipped = Vec::new();

    for model_name in &model_names {
        let Some(model) = upstream.iter().find(|m| &m.model_name == model_name) else {
            skipped.push(model_name.clone());
            continue;
        };
        if imported.contains(model_name) {
            skipped.push(model_name.clone());
            continue;
        }

        if let Some(local) = local_models.iter().find(|m| &m.model_name == model_name) {
            if local.source_path == model.source_path {
                skipped.push(model_name.clone());
            } else {
                model_manager::update_model(
                    &local.id, None, None, None, None, None, None,
                    Some(model.source_path.clone()),
                )?;
                imported.push(model_name.clone());
            }
            continue;
        }
        model_manager::add_model(
            platform_id.to_string(),
            model_name.clone(),
            model.display_name.clone(),
            Some(50000),  // per_day: default
            Some(100000), // per_month: default
            model.max_input_tokens,
            model.max_output_tokens,
            model.source_path.clone(),
        )?;
        imported.push(model_name.clone());
    }

    let message = if imported.is_empty() {
        format!("No new models imported ({} skipped: existing or unavailable)", skipped.len())
    } else {
        format!("Imported {} model(s): {}", imported.len(), imported.join(", "))
    };

    Ok(ImportModelsResult {
        imported,
        skipped,
        message,
    })
}

/// Fetch model information from the upstream API for a given platform.
/// (Full-sync variant: auto-creates every upstream model. The UI now prefers
/// the selective-import flow via list_upstream_models + import_models.)
pub async fn refresh_models_from_upstream(platform_id: &str) -> Result<RefreshModelsResult, String> {
    use crate::modules::model_manager;

    let upstream = fetch_upstream_model_list(platform_id).await?;
    let mut updated: Vec<String> = Vec::new();
    let mut created: Vec<String> = Vec::new();
    let total_upstream = upstream.len();

    let local_models = model_manager::list_models(platform_id)?;
    let total_local_before = local_models.len();

    for UpstreamModelInfo { model_name: model_id, display_name, max_input_tokens, max_output_tokens, source_path, .. } in upstream {
        // Find matching local model by model_name
        if let Some(local) = local_models.iter().find(|m| m.model_name == model_id) {
            let mut needs_update = false;
            let mut updates = Vec::new();
            if let Some(ctx) = max_input_tokens {
                if local.max_input_tokens != Some(ctx) {
                    updates.push(("max_input_tokens", ctx));
                    needs_update = true;
                }
            }
            if let Some(out) = max_output_tokens {
                if local.max_output_tokens != Some(out) {
                    updates.push(("max_output_tokens", out));
                    needs_update = true;
                }
            }
            if source_path != local.source_path {
                needs_update = true;
                updated.push(format!("{}:source", local.model_name));
            }
            if needs_update {
                let new_input = updates.iter().find(|(f, _)| f == &"max_input_tokens").map(|(_, v)| Some(*v));
                let new_output = updates.iter().find(|(f, _)| f == &"max_output_tokens").map(|(_, v)| Some(*v));
                model_manager::update_model(
                    &local.id, None, None, None, None,
                    new_input, new_output, Some(source_path),
                )?;
                for (field, val) in &updates {
                    updated.push(format!("{}:{}={}", local.model_name, field, val));
                }
                info!("Updated model '{}': {:?}", local.model_name, updates);
            }
        } else {
            // Auto-create new model from upstream with reasonable defaults
            model_manager::add_model(
                platform_id.to_string(),
                model_id.clone(),
                display_name,
                Some(50000),  // per_day: default
                Some(100000), // per_month: default
                max_input_tokens,
                max_output_tokens,
                source_path,
            )?;
            created.push(model_id.clone());
            info!("Auto-created model '{}' from upstream (context: {:?})", model_id, max_input_tokens);
        }
    }

    let message = {
        let mut parts = Vec::new();
        if !created.is_empty() {
            parts.push(format!("Created {} new models: {}", created.len(), created.join(", ")));
        }
        if !updated.is_empty() {
            parts.push(format!("Updated context size for {} models: {}", updated.len(), updated.join(", ")));
        }
        if created.is_empty() && updated.is_empty() {
            parts.push(format!("All {} upstream models already in sync ({} local models)", total_upstream, total_local_before));
        }
        parts.join("\n")
    };

    Ok(RefreshModelsResult {
        updated,
        created,
        total_upstream,
        total_local_before,
        message,
    })
}

/// Test a model by sending a minimal chat completion request.
/// Returns the model status (reachable, response time, etc.).
#[derive(Debug, Clone, Serialize)]
pub struct TestModelResult {
    pub success: bool,
    pub latency_ms: u64,
    pub model_name: String,
    pub message: String,
}

/// Send a minimal chat completion request to test if a model is working.
/// Uses a short "Hi" prompt with max_tokens=1 for minimal cost.
pub async fn test_model(
    platform_id: &str,
    model_name: &str,
) -> Result<TestModelResult, String> {
    use crate::modules::config;
    use crate::modules::keystore;

    let cfg = config::load_app_config()?;
    let platform = cfg.platforms.iter()
        .find(|p| p.id == platform_id)
        .ok_or_else(|| format!("Platform not found: {}", platform_id))?;

    // Get an active API key
    let keys = keystore::list_keys(platform_id)?;
    let active_key = keys.iter()
        .find(|k| k.is_active())
        .map(|k| k.key_value.clone())
        .ok_or_else(|| format!(
            "No active API keys available for platform '{}'. Please add at least one active API key first.",
            platform.name
        ))?;

    let model = resolve_model(platform_id, Some(model_name));
    let url = model_url(platform, model.as_ref(), "/v1/chat/completions")?;

    let request_body = serde_json::json!({
        "model": model_name,
        "messages": [{"role": "user", "content": "Hi"}],
        "max_tokens": 1,
        "stream": false,
    });

    let client = PROXY_CLIENT.read().unwrap_or_else(|e| e.into_inner()).clone();
    let start = std::time::Instant::now();

    let resp = client.post(&url)
        .header("Authorization", format!("Bearer {}", active_key))
        .header("Content-Type", "application/json")
        .timeout(std::time::Duration::from_secs(30))
        .json(&request_body)
        .send()
        .await
        .map_err(|e| format!("Connection failed: {}", e))?;

    let latency_ms = start.elapsed().as_millis() as u64;
    let status = resp.status();

    if status.is_success() {
        let body: serde_json::Value = resp.json().await
            .map_err(|e| format!("Failed to parse response: {}", e))?;

        let model_used = body.get("model")
            .and_then(|v| v.as_str())
            .unwrap_or(model_name);

        let finish = body.pointer("/choices/0/finish_reason")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");

        Ok(TestModelResult {
            success: true,
            latency_ms,
            model_name: model_used.to_string(),
            message: format!(
                "Model '{}' responded in {}ms (finish_reason: {})",
                model_used, latency_ms, finish
            ),
        })
    } else if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        Ok(TestModelResult {
            success: false,
            latency_ms,
            model_name: model_name.to_string(),
            message: format!(
                "Authentication failed (HTTP {}). Check your API key.",
                status.as_u16()
            ),
        })
    } else if status == reqwest::StatusCode::NOT_FOUND {
        Ok(TestModelResult {
            success: false,
            latency_ms,
            model_name: model_name.to_string(),
            message: format!(
                "Model '{}' not found (HTTP 404). The model may not exist or is unavailable.",
                model_name
            ),
        })
    } else {
        // Read error body for more details
        let error_body = resp.text().await.unwrap_or_else(|_| "(unreadable)".to_string());
        Ok(TestModelResult {
            success: false,
            latency_ms,
            model_name: model_name.to_string(),
            message: format!(
                "HTTP {}: {}",
                status.as_u16(),
                error_body.chars().take(200).collect::<String>()
            ),
        })
    }
}


/// Handle all incoming proxy requests.
///
/// Two routing modes are supported:
///
/// 1. **Platform-prefixed** — `/{path_prefix}/v1/chat/completions`. The first
///    path segment picks the platform; the rest is forwarded as-is.
/// 2. **Unified** — `/v1/chat/completions` with `"model": "<path_prefix>:<model>"`.
///    The id's namespace picks the platform, so a single base URL reaches
///    every model of every configured platform. A bare model name is accepted
///    too, but only when exactly one platform defines that model.
async fn proxy_handler(
    method: axum::http::Method,
    uri: axum::http::Uri,
    headers: axum::http::HeaderMap,
    body: axum::body::Body,
) -> axum::response::Response {
    let started = std::time::Instant::now();
    let path = uri.path().trim_start_matches('/');

    // Model discovery is prefix-agnostic: serve the global model list for
    // /v1/models (or /models) whether or not a platform prefix is present, so
    // OpenAI-compatible clients can always discover available models. This is
    // handled before platform resolution so the no-prefix 404 below does not
    // break discovery. `/v1/v1/models` is included because some clients (DSH
    // among them) double the version prefix.
    if path == "v1/models"
        || path == "v1/models/"
        || path == "models"
        || path == "v1/v1/models"
        || path == "v1/v1/models/"
    {
        info!("Intercepting model discovery request (prefix-agnostic): /{}", path);
        return handle_models_request(None);
    }

    // Split path into platform prefix and remaining API path
    let (first_seg, remaining_path) = match path.split_once('/') {
        Some((prefix, rest)) => (prefix.to_string(), format!("/{}", rest)),
        None => (path.to_string(), String::new()),
    };

    // ── Routing table: one config read for the whole request ──
    // Platform lookup, namespace resolution and base-URL overrides all need the
    // platform list. Reading `gui_config.json` separately for each would hit the
    // disk up to three times per proxied request.
    let app_config = match crate::modules::config::load_app_config() {
        Ok(cfg) => cfg,
        Err(e) => {
            error!("Failed to load configuration while routing: {}", e);
            return error_response(500, format!("Failed to load configuration: {}", e));
        }
    };
    let routing = RoutingTable::new(&app_config);

    if path.trim_end_matches('/') == "usage" && method == axum::http::Method::GET {
        use axum::response::IntoResponse;
        let filter = url::form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes())
            .find(|(key, _)| key == "platform").map(|(_, value)| value);
        let mut stats = crate::modules::token_stats::get_platform_summary();
        let data: Vec<_> = app_config.platforms.iter()
            .filter(|p| filter.as_ref().is_none_or(|prefix| prefix == &p.path_prefix))
            .map(|p| serde_json::json!({
                "platform": p.path_prefix,
                "name": p.name,
                "usage": stats.remove(&p.id).unwrap_or_default(),
            })).collect();
        if filter.is_some() && data.is_empty() {
            return error_response(404, "Unknown platform".to_owned());
        }
        return axum::Json(serde_json::json!({"data": data})).into_response();
    }

    // Look up the platform by path_prefix.
    //
    // `None` no longer means "misrouted" unconditionally: when the first
    // segment is an API version segment (v1, v2, v1beta, ...) the request is a
    // UNIFIED request whose platform is chosen by the body's `model` field.
    // Anything else without a matching platform is still refused loudly —
    // silently falling back to the first configured platform used to route a
    // request into the wrong key pool (e.g. glm-5.2 sent without its
    // /sensenova prefix hitting a different platform's keys).
    let path_platform = match routing.platform_by_prefix(&first_seg) {
        Some(platform) => Some(platform),
        None if is_version_segment(&first_seg) => None,
        None => {
            warn!(
                "No platform matches prefix '{}' - refusing request (use /<platform>/... or a unified /v1 request with a namespaced model id)",
                first_seg
            );
            return error_response(
                404,
                format!(
                    "Unknown platform prefix: '{}'. Use '/{{platform}}/v1/...' or the unified \
                     '/v1/...' with a model id of the form '<platform>:<model>'. \
                     List the available ids at GET /v1/models.",
                    first_seg
                ),
            );
        }
    };

    // Platform-scoped model list: /<prefix>/v1/models returns that platform's
    // models only. The unified /v1/models case was answered above.
    if path_platform.is_some() {
        if let Some(desc) = normalize_models_path(&remaining_path) {
            info!("Intercepting model list request ({:?}), returning configured models", desc);
            return handle_models_request(Some(&first_seg));
        }
    }

    // Read the full body once for parsing and forwarding. This happens before
    // routing completes because a unified request derives its platform from the
    // body. The early returns above are body-less by design.
    let body_bytes = match axum::body::to_bytes(body, 10 * 1024 * 1024).await {
        Ok(b) => b,
        Err(e) => {
            error!(
                "Failed to read request body (likely dead keep-alive connection from client - client must reconnect): {}",
                e
            );
            return error_response(400, format!("Failed to read body: {}", e));
        }
    };

    // ── Malformed body defense (compat for HTTP-text-body clients) ──
    // Some clients send their first request with the ENTIRE HTTP/1.1 message
    // (request line + headers) as the POST body instead of a JSON payload.
    // `sanitize_request_body` recovers the embedded JSON, acknowledges bare
    // session probes, or rejects unparseable bodies instead of proxying
    // garbage upstream.
    // Sanitise the body and take the model name from the same parse — the
    // bytes are forwarded untouched unless a namespace has to be stripped.
    let (body_bytes, model_ref) = match sanitize_request_body(body_bytes) {
        Ok(parsed) => parsed,
        Err(resp) => return *resp,
    };

    // ── Routing: which platform, which base URL, which upstream path ──
    let route = match path_platform {
        Some(platform) => {
            // Prefixed path: the platform is fixed by the path, so a namespaced
            // model id must agree with it (mismatch is a misconfiguration, not
            // something to guess around).
            let (upstream_model, strip_namespace) = match model_ref.as_deref() {
                None => (None, false),
                Some(model) => match routing.split_namespace(model) {
                    Some((prefix, bare)) if prefix == first_seg => (Some(bare), true),
                    Some((prefix, _)) => {
                        warn!(
                            "Model id '{}' names platform '{}' but the path routes to '{}'",
                            model, prefix, first_seg
                        );
                        return error_response(
                            400,
                            format!(
                                "Model id '{}' names platform '{}' but this path routes to '{}'. \
                                 Either drop the namespace or use the '/{}/v1/...' path.",
                                model, prefix, first_seg, prefix
                            ),
                        );
                    }
                    None => (Some(model.to_string()), false),
                },
            };
            Route {
                platform_prefix: first_seg.clone(),
                platform_id: platform.id.clone(),
                platform_name: platform.name.clone(),
                platform,
                auto_switch: app_config.auto_switch,
                target_path: remaining_path,
                upstream_model,
                strip_namespace,
            }
        }
        None => match routing.resolve_unified(model_ref.as_deref().unwrap_or(""), path) {
            Ok(route) => route,
            Err((status, message)) => return error_response(status, message),
        },
    };

    // ── Pure pass-through mode ──
    // The proxy does NOT rewrite request/response bodies or protocol formats.
    // Its only jobs are: route by platform prefix (or by the model namespace),
    // inject a rotated API key, track quota/token stats, and relay the response
    // (with SSE keepalive) untouched. Requests to /v1/responses etc. are
    // forwarded as-is; whether an upstream supports them is the upstream's
    // business.

    let model = resolve_model(&route.platform_id, route.upstream_model.as_deref());
    let mut target_url_str = match model_url(route.platform, model.as_ref(), &route.target_path) {
        Ok(url) => url,
        Err(e) => return error_response(400, e),
    };
    // Preserve query parameters from the original request (e.g., ?video_id=xxx)
    if let Some(query) = uri.query() {
        if !query.is_empty() {
            target_url_str.push('?');
            target_url_str.push_str(query);
        }
    }
    let target_url = match url::Url::parse(&target_url_str) {
        Ok(u) => u,
        Err(e) => {
            error!("Invalid target URL {}: {}", target_url_str, e);
            return error_response(500, format!("Invalid target URL: {}", e));
        }
    };

    // Strip the `<platform>:` namespace before forwarding: upstreams only know
    // their own bare model ids.
    let body_bytes = match (&route.upstream_model, route.strip_namespace) {
        (Some(bare), true) => rewrite_model_field(body_bytes, bare),
        _ => body_bytes,
    };

    // Early-flush (immediate 200 + SSE headers) is used only on the sensenova
    // pass-through path (WorkBuddy): that upstream can take seconds before its
    // first byte, so we must return one byte immediately to stop the client's
    // SSE reader from giving up on the first send. Note: key rotation now
    // completes BEFORE committing the 200 (see forward_with_retry), so a
    // throttled key no longer breaks the conversation.
    let wants_early_flush = route.platform_prefix == "sensenova"
        && (target_url.path().contains("/chat/completions")
            || target_url.path().contains("/v1/messages")
            || target_url.path().contains("/completions"));

    // Try forwarding the request with key rotation
    let client = PROXY_CLIENT.read().unwrap_or_else(|e| e.into_inner()).clone();
    let mut trace = route.upstream_model.as_deref().map(|name| {
        Trace::new(started, &route.platform_id, name, &route.target_path)
    });
    let result = forward_with_retry(
        client,
        &method,
        &target_url,
        &headers,
        body_bytes,
        &route.platform_id,
        &route.platform_prefix,
        &route.platform_name,
        route.auto_switch,
        route.upstream_model.clone(),
        model.map(|m| m.id),
        wants_early_flush,
        &mut trace,
    )
    .await;

    let response = match result {
        Ok(response) => response,
        Err(ProxyFailure::RateLimited { retry_after, message }) => {
            // The upstream answered (429) and the key pool is cooling down, so
            // this is "try again shortly" - NOT a proxy fault. 503 + Retry-After
            // is what OpenAI-compatible clients understand and back off on;
            // the old blanket 502 told them the proxy itself was broken.
            warn!(
                "Upstream rate limit for {}: {} (retry after {}s)",
                target_url_str, message, retry_after
            );
            error_response_with_retry_after(503, message, retry_after)
        }
        Err(ProxyFailure::Other(e)) => {
            error!("Proxy error for {}: {}", target_url_str, e);
            error_response(502, format!("Proxy error: {}", e))
        }
    };
    // Streaming bodies own their trace until EOF, error or cancellation.
    if let Some(t) = &mut trace {
        t.finish(response.status().as_u16());
    }
    response
}

/// Resolved routing target for one incoming proxy request.
struct Route<'a> {
    /// Platform path prefix — also the namespace used in `/v1/models` ids.
    platform_prefix: String,
    platform_id: String,
    /// Platform display name, carried along for the key-switch event so the
    /// retry loop never re-reads gui_config.json just to learn it.
    platform_name: String,
    platform: &'a crate::models::Platform,
    auto_switch: bool,
    /// Path forwarded upstream, e.g. "/v1/chat/completions".
    target_path: String,
    /// Bare model name (namespace stripped) used for forwarding and quota.
    upstream_model: Option<String>,
    /// Whether `upstream_model` came from a namespaced id and the body's
    /// `model` field therefore has to be rewritten before forwarding.
    strip_namespace: bool,
}

/// An immutable snapshot of the platform list for one request.
///
/// Built from an already-loaded `AppConfig`, so platform lookup, namespace
/// splitting and base-URL overrides all work off the same read of
/// `gui_config.json` instead of loading it repeatedly inside a single request.
struct RoutingTable<'a> {
    config: &'a crate::models::AppConfig,
}

impl<'a> RoutingTable<'a> {
    fn new(config: &'a crate::models::AppConfig) -> Self {
        Self { config }
    }

    /// Find a platform by its path prefix.
    fn platform_by_prefix(&self, prefix: &str) -> Option<&'a crate::models::Platform> {
        self.config.platforms.iter().find(|p| p.path_prefix == prefix)
    }

    /// Split `<platform_prefix>:<model_name>` when the leading segment is a
    /// configured platform.
    ///
    /// Returns `None` for bare model names, so an id that merely happens to
    /// contain a colon is passed through untouched.
    fn split_namespace(&self, model: &str) -> Option<(String, String)> {
        let (prefix, bare) = model.split_once(':')?;
        if prefix.is_empty() || bare.is_empty() {
            return None;
        }
        // An unknown prefix means the id is not namespaced after all.
        self.platform_by_prefix(prefix)?;
        Some((prefix.to_string(), bare.to_string()))
    }

    /// Resolve the platform for a UNIFIED request (no platform path prefix).
    ///
    /// The request body's `model` decides:
    ///   - `<path_prefix>:<model>` → that platform, namespace stripped;
    ///   - `<model>` alone → the single platform that defines it (ambiguous
    ///     names are rejected with the candidate list rather than guessed).
    fn resolve_unified(&self, requested_model: &str, full_path: &str) -> Result<Route<'a>, (u16, String)> {
        let model = requested_model.trim();
        if model.is_empty() {
            return Err((
                400,
                format!(
                    "Unified request to '/{}' has no 'model' field. Send a model id of the form \
                     '<platform>:<model>' (list them at GET /v1/models).",
                    full_path
                ),
            ));
        }

        let (prefix, bare, namespaced) = match self.split_namespace(model) {
            Some((prefix, bare)) => (prefix, bare, true),
            None => {
                // Bare model name: only unambiguous when one platform owns it.
                // `all_models()` loads models.json once instead of once per
                // platform (list_models would re-read and re-parse the file
                // each time).
                let models = crate::modules::model_manager::all_models().map_err(|e| (500, e))?;
                let mut owners: Vec<String> = Vec::new();
                for platform in &self.config.platforms {
                    let owns = models
                        .iter()
                        .any(|m| m.platform_id == platform.id && m.model_name == model);
                    if owns {
                        owners.push(platform.path_prefix.clone());
                    }
                }
                match owners.len() {
                    0 => {
                        return Err((
                            404,
                            format!(
                                "Model '{}' is not configured on any platform. Call GET /v1/models \
                                 to list the available ids ('<platform>:<model>').",
                                model
                            ),
                        ));
                    }
                    1 => (owners.remove(0), model.to_string(), false),
                    _ => {
                        // Spell out the concrete ids the client can send instead
                        // of a generic template — the candidates are already known.
                        let candidates: Vec<String> = owners
                            .iter()
                            .map(|prefix| namespaced_model_id(prefix, model))
                            .collect();
                        return Err((
                            400,
                            format!(
                                "Model '{}' exists on several platforms ({}). Use a namespaced id \
                                 instead: {}.",
                                model,
                                owners.join(", "),
                                candidates.join(" or ")
                            ),
                        ));
                    }
                }
            }
        };

        let platform = self.platform_by_prefix(&prefix).ok_or_else(|| {
            (
                500,
                format!("Platform '{}' disappeared while routing the request", prefix),
            )
        })?;

        Ok(Route {
            platform_prefix: prefix,
            platform_id: platform.id.clone(),
            platform_name: platform.name.clone(),
            platform,
            auto_switch: self.config.auto_switch,
            target_path: format!("/{}", full_path),
            upstream_model: Some(bare),
            strip_namespace: namespaced,
        })
    }
}

/// Build the public model id advertised by `/v1/models`: `<prefix>:<model>`.
///
/// The colon is deliberate — model names routinely contain hyphens
/// (`deepseek-v4-flash`), so a hyphen separator could not be split reliably.
fn namespaced_model_id(platform_prefix: &str, model_name: &str) -> String {
    format!("{}:{}", platform_prefix, model_name)
}

/// True for API version path segments: `v1`, `v2`, `v1beta`, ...
/// Requires a digit straight after the `v`, so an ordinary path segment such as
/// `videos` is NOT mistaken for a unified API root.
fn is_version_segment(seg: &str) -> bool {
    let bytes = seg.as_bytes();
    if bytes.len() < 2 || bytes[0] != b'v' || !bytes[1].is_ascii_digit() {
        return false;
    }
    bytes[1..].iter().all(|b| b.is_ascii_digit() || b.is_ascii_alphabetic())
}

/// Recover a usable JSON body from what clients actually send.
///
/// Returns `Ok(bytes)` when the body is JSON (or empty) or an embedded JSON
/// payload was recovered from an HTTP-text body, and `Err(response)` when the
/// caller must answer immediately: a bare HTTP-text session probe is
/// acknowledged with 200, an unparseable payload is rejected with 400.
///
/// The error response is boxed because an `axum::response::Response` is large
/// enough to trip `clippy::result_large_err` on every `Ok` path.
fn sanitize_request_body(
    body_bytes: axum::body::Bytes,
) -> Result<(axum::body::Bytes, Option<String>), Box<axum::response::Response>> {
    if body_bytes.is_empty() {
        return Ok((body_bytes, None));
    }
    // One parse does double duty: it validates the body AND yields the model
    // name, so a 10 MB request body is no longer deserialized twice (three
    // times when the namespace had to be stripped).
    if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&body_bytes) {
        let model = value
            .get("model")
            .and_then(|v| v.as_str())
            .map(String::from);
        return Ok((body_bytes, model));
    }
    if let Some(inner) = extract_json_from_http_text(&body_bytes) {
        info!(
            "Extracted embedded JSON from HTTP request text body ({} -> {} bytes)",
            body_bytes.len(),
            inner.len()
        );
        let bytes: axum::body::Bytes = inner.into();
        let model = serde_json::from_slice::<serde_json::Value>(&bytes)
            .ok()
            .and_then(|v| v.get("model").and_then(|m| m.as_str()).map(String::from));
        return Ok((bytes, model));
    }
    if looks_like_http_request_text(&body_bytes) {
        // HTTP request-line text but no recoverable embedded JSON payload.
        // This is typically WorkBuddy's session-opening probe (request line +
        // headers only). Acknowledging with 200 lets the client proceed to the
        // real chat request instead of failing the connection outright.
        let preview: String = String::from_utf8_lossy(&body_bytes).chars().take(200).collect();
        info!("HTTP-text body without embedded JSON (session probe), acknowledging: {}", preview);
        return Err(Box::new(error_response(200, String::new())));
    }
    let preview: String = String::from_utf8_lossy(&body_bytes).chars().take(200).collect();
    warn!("Rejecting request with non-JSON, non-HTTP-text body: {}", preview);
    Err(Box::new(error_response(
        400,
        format!(
            "Request body must be valid JSON. Received unparseable payload (first 200 chars): {}",
            preview
        ),
    )))
}

/// Replace the `model` field of a JSON body in place, keeping every other field
/// byte-for-byte equivalent. Returns the input unchanged when the body is not a
/// JSON object or has no `model` field.
fn rewrite_model_field(body: axum::body::Bytes, bare_model: &str) -> axum::body::Bytes {
    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(&body) else {
        return body;
    };
    let Some(obj) = value.as_object_mut() else {
        return body;
    };
    if !obj.contains_key("model") {
        return body;
    }
    obj.insert(
        "model".to_string(),
        serde_json::Value::String(bare_model.to_string()),
    );
    match serde_json::to_vec(&value) {
        Ok(bytes) => bytes.into(),
        Err(_) => body,
    }
}

/// Resolve the effective base URL for a given target path from the platform's
/// path-specific overrides.
///
/// E.g., if the platform's base_url is "https://apihub.agnes-ai.com/v1" and
/// there is an override for path "/agnesapi" with base_url
/// "https://apihub.agnes-ai.com", then requests to "/agnesapi/..." use the
/// override (without /v1). The overrides are passed in rather than re-read from
/// the config, so one request loads the config exactly once.
fn resolve_base_url(
    overrides: &[crate::models::platform::PathOverride],
    target_path: &str,
    default_base_url: &str,
) -> String {
    for override_entry in overrides {
        // Match if target_path starts with the override prefix
        if target_path == override_entry.path_prefix
            || target_path.starts_with(&format!("{}/", override_entry.path_prefix))
        {
            info!(
                "Using base URL override for path prefix '{}': '{}' (override '{}')",
                override_entry.path_prefix,
                override_entry.base_url,
                default_base_url
            );
            return override_entry.base_url.clone();
        }
    }
    default_base_url.to_string()
}

// NOTE: `get_first_platform` was removed. Requests without a platform prefix now
// return 404 (see proxy_handler) instead of silently falling back to the first
// configured platform, which caused silent cross-platform key-pool misrouting.

/// Deduplicate overlapping version-like path segments between base_url and target_path.
/// Normalize a path to check if it's a models endpoint, handling variants:
/// - "/v1/models" -> Some("v1/models")
/// - "/models" -> Some("models")
/// - "/v1/v1/models" -> Some("v1/models") (deduplicated)
/// - "/v1/models/" -> Some("v1/models")
///
/// Returns None for non-models paths.
fn normalize_models_path(path: &str) -> Option<&str> {
    let p = path.trim_end_matches('/');
    // Exact matches
    if p == "/v1/models" || p == "/models" {
        return Some(p);
    }
    // Handle duplicate v1 prefix: /v1/v1/models -> treat as /v1/models
    if p == "/v1/v1/models" {
        return Some("/v1/models");
    }
    None
}

/// e.g., base_url="https://api.sensenova.com/v1", target_path="/v1/chat/completions"
///       —"https://api.sensenova.com/v1/chat/completions" (not /v1/v1/...)
/// If target_path does not start with a version prefix, or the prefixes differ,
/// the raw concatenation is returned unchanged.
fn deduplicate_url_path(base_url: &str, target_path: &str) -> String {
    let base = base_url.trim_end_matches('/');
    // If target_path is empty, just return the base URL
    let path = target_path.trim_start_matches('/');
    if path.is_empty() {
        return base.to_string();
    }

    if let Some((first_seg, rest_path)) = path.split_once('/') {
        // Same rule as the router's `is_version_segment` (digits, optionally
        // followed by an alphabetic suffix such as `beta`): the two used to
        // disagree, so a `/v1beta/...` target was accepted by the router but
        // never deduplicated here and got concatenated twice.
        let is_version = is_version_segment(first_seg);

        if is_version && base.ends_with(&format!("/{}", first_seg)) {
            return format!("{}/{}", base, rest_path);
        }

        // Gemini's OpenAI-compatibility layer: base_url ends with
        // "/v1beta/openai" and exposes endpoints DIRECTLY under that root
        // (e.g. /v1beta/openai/chat/completions). The proxy maps
        // /v1/responses —/v1/chat/completions, so without this rule the
        // target would become "/v1beta/openai/v1/chat/completions", which
        // Gemini rejects with HTTP 404. When the base ends with "/openai",
        // drop the leading version segment from the target path.
        if is_version && base.ends_with("/openai") {
            return format!("{}/{}", base, rest_path);
        }
    }

    format!("{}/{}", base, path)
}

/// Get key IDs to try for a platform+model combination.
///
/// Resolution order:
///   1. If a key_model_map entry exists for the given `model_id`, use it.
///   2. Otherwise, fall back to every active key on the platform (sorted by sort_order).
///
/// `model_id` is the already-resolved internal id (see `resolve_model`) so
/// this function never touches disk itself. Note that `key_model_map` returns
/// ALL associated key IDs regardless of keystore status, so the mapped ids are
/// intersected with the active set to exclude manually-disabled keys.
fn get_candidate_keys(platform_id: &str, model_id: Option<&str>) -> Vec<String> {
    // Build candidate set: explicit mapping wins, otherwise fall back to all active keys.
    // NOTE: key_model_map returns ALL associated key IDs regardless of keystore status,
    // so we must intersect with active keys to exclude manually-disabled ones.
    if let Some(mid) = model_id {
        match crate::modules::key_model_map::get_keys_for_model(mid) {
            Ok(ids) if !ids.is_empty() => {
                // Filter out keys that are disabled in the keystore (manually disabled)
                let active_ids = list_active_key_ids(platform_id);
                let active_set: std::collections::HashSet<&String> = active_ids.iter().collect();
                ids.into_iter().filter(|id| active_set.contains(id)).collect()
            }
            _ => list_active_key_ids(platform_id),
        }
    } else {
        list_active_key_ids(platform_id)
    }
}

fn resolve_model(platform_id: &str, model_name: Option<&str>) -> Option<crate::models::Model> {
    let name = model_name?;
    crate::modules::model_manager::list_models(platform_id)
        .ok()?.into_iter().find(|m| m.model_name == name)
}

fn model_url(
    platform: &crate::models::Platform,
    model: Option<&crate::models::Model>,
    path: &str,
) -> Result<String, String> {
    let base = resolve_base_url(&platform.base_url_overrides, path, &platform.base_url);
    if let Some(root) = model.and_then(|m| m.source_path.as_ref()) {
        if base == platform.base_url && path.starts_with("/v1/") {
            if !platform.model_paths.contains(root) {
                return Err(format!("Model path {root} was removed. Refresh the platform models."));
            }
            return origin_path(&base, &format!("{root}/{}", &path[4..]));
        }
    }
    Ok(deduplicate_url_path(&base, path))
}

fn get_keys_to_try(candidates: &[String], model_id: Option<&str>) -> Vec<String> {
    // Skip keys whose quota window is already exceeded or currently in cooldown
    // (e.g. rate-limited by a recent 429 —see `record_429`).
    //
    // Candidate order is preserved here: the load-balancing shuffle happens
    // ONCE per request (`rotation_order` in `forward_with_retry`). Re-shuffling
    // on every attempt made `key_idx = (attempt-1) % len` land on a different
    // random key each round, which made the "retry the same key with backoff,
    // rotate only after N errors" policy below unreachable.
    if let Some(mid) = model_id {
        crate::modules::quota_window::filter_available_keys(candidates, mid, "")
    } else {
        candidates.to_vec()
    }
}

/// Helper: return IDs of every active key on a platform, preserving sort_order.
fn list_active_key_ids(platform_id: &str) -> Vec<String> {
    crate::modules::keystore::list_keys(platform_id)
        .map(|keys| {
            keys.into_iter()
                .filter(|k| k.is_active())
                .map(|k| k.id)
                .collect()
        })
        .unwrap_or_default()
}

/// Failure modes of `forward_with_retry`.
///
/// Previously every failure collapsed into a `String` that `proxy_handler`
/// reported as HTTP 502 "Proxy error". That made a *rate-limited but healthy*
/// key pool indistinguishable from a broken upstream: clients saw
/// `502 No active API keys available`, which is both the wrong status (the
/// upstream answered, it just said 429) and the wrong diagnosis (keys exist and
/// are about to recover). Splitting the type lets the handler answer 503 with a
/// `Retry-After` header for the throttling case and keep 502 for genuine faults.
enum ProxyFailure {
    /// Upstream returned 429 for every candidate key; the pool is cooling down.
    /// `retry_after` is seconds until the earliest key becomes usable again.
    RateLimited { retry_after: u64, message: String },
    /// Transport failure, upstream 5xx, missing configuration, ...
    Other(String),
}

impl From<String> for ProxyFailure {
    fn from(e: String) -> Self {
        ProxyFailure::Other(e)
    }
}

/// Build the `RateLimited` failure for a fully-cooling-down key pool.
fn rate_limited_failure(
    candidate_count: usize,
    earliest_expiry: i64,
    request_started_at: i64,
) -> ProxyFailure {
    let now = chrono::Utc::now().timestamp();
    let retry_after = (earliest_expiry - now).max(1) as u64;
    ProxyFailure::RateLimited {
        retry_after,
        message: format!(
            "Upstream rate limit (HTTP 429) on all {} key(s) for this platform. \
             Every key is cooling down and the pool should recover in ~{}s \
             (retried for {}s). This is upstream throttling of the account, \
             not a missing or disabled key — retry after the indicated delay.",
            candidate_count,
            retry_after,
            (now - request_started_at).max(0)
        ),
    }
}

/// Emit the "key switched" event the UI listens to.
///
/// Shared by the 429 and 5xx rotation paths (they carried the same ~30 lines),
/// and fed from the `Route` so nothing re-reads gui_config.json for the name.
fn announce_key_rotation(
    platform_id: &str,
    platform_name: &str,
    model_identifier: &str,
    key_id: &str,
    next_key_id: &str,
    reason: String,
) {
    crate::modules::log_bridge::emit_key_switched(crate::modules::log_bridge::KeySwitchedPayload {
        platform_id: platform_id.to_string(),
        platform_name: platform_name.to_string(),
        model_name: model_identifier.to_string(),
        disabled_key_id: key_id.to_string(),
        next_key_id: next_key_id.to_string(),
        reason,
        disabled_until: 0,
    });
}

/// Forward request with automatic key rotation on 429/500.
/// Tracks quota per (model_id, key_id).
#[allow(clippy::too_many_arguments)]
async fn forward_with_retry(
    client: Client,
    method: &axum::http::Method,
    target_url: &url::Url,
    original_headers: &axum::http::HeaderMap,
    body_bytes: axum::body::Bytes,
    platform_id: &str,
    platform_prefix: &str,
    platform_name: &str,
    auto_switch: bool,
    model_name: Option<String>,
    model_id: Option<String>,
    // When true, a 2xx streaming response is committed with an immediate
    // `: connected` SSE comment (sensenova / WorkBuddy early-flush path).
    // Key rotation on 429/5xx happens *before* committing, so a throttled key
    // no longer breaks the conversation.
    early_flush_mode: bool,
    trace: &mut Option<Trace>,
) -> Result<axum::response::Response, ProxyFailure> {
    // Sequential id for this incoming request (one per proxy_handler call).
    let req_id = REQ_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
    // ── Retry strategy: time-budget loop ──
    // Old design: fixed attempt count (max_retries=5) with ZERO backoff on the
    // multi-key 429 path, so a transient platform-wide 429 (sensenova 429s every
    // key at once, then self-heals ~10s later) was burned through in
    // milliseconds and reported as "All keys exhausted" before the cooldown
    // window even expired. Now we retry until a time budget elapses, waiting out
    // 429 cooldowns so transient blips recover into a short delay instead of a 502.
    //
    // The budget is a floor that can be EXTENDED (up to RETRY_BUDGET_MAX_SECS
    // from request start) when every candidate key is cooling down. A flat 60s
    // budget used to give up while the soonest cooldown was still ~30s away,
    // producing a bogus "No active API keys available" for a pool that was
    // merely rate-limited and about to recover.
    let request_started_at = chrono::Utc::now().timestamp();
    // The time budget is ALWAYS present: it only bounds how long we may keep
    // retrying. `auto_switch` decides whether we may rotate to another key, and
    // nothing else — it used to remove the budget entirely, so switching
    // "auto switch" off also killed same-key retries and made any single 429
    // surface as a 503 claiming the whole pool was rate-limited.
    let mut retry_deadline: Option<i64> = Some(request_started_at + RETRY_BUDGET_BASE_SECS);
    // Set when we give up specifically because the whole key pool was cooling
    // down. Lets the caller report an accurate status (503 + Retry-After)
    // instead of the generic 502 that means "the upstream call failed".
    let mut rate_limited_until: Option<i64> = None;
    // Accumulates the most recent failure reason; read only when the retry
    // budget is exhausted (all other paths `continue` or `break` past writes).
    #[allow(unused_assignments)]
    let mut last_error = String::new();
    let mut attempt: u32 = 0;
    // How many consecutive errors we've had on the CURRENT key before rotating.
    // Incremented on each 429/5xx from the active key; reset to 0 on success or
    // when we switch to a different key. Rotation only happens after this count
    // reaches the number of available keys, so we exhaust retries on one key
    // before moving to the next —this avoids "blitzing" every key in rapid
    // succession, which is exactly what triggers account-level rate limits.
    let mut current_key_errors: u32 = 0;

    let model_identifier = model_name.clone().unwrap_or_else(|| "unknown".to_string());

    // Tracker key for quota/cooldown state. An unregistered model has no id, so
    // derive a stable synthetic one: with `None` the cooldown and quota filters
    // were skipped entirely (a key that had just 429'd was retried at once) and
    // nothing was ever counted.
    let state_model_id: String = model_id
        .clone()
        .unwrap_or_else(|| format!("unregistered:{}", model_identifier));

    // Pre-load key values into a map to avoid repeated list_keys calls
    let key_value_map: std::collections::HashMap<String, String> = {
        let keys = crate::modules::keystore::list_keys(platform_id)?;
        keys.into_iter().map(|k| (k.id, k.key_value)).collect()
    };

    // Candidate key set (independent of cooldown/quota filtering) —kept so we
    // can tell the difference between "no keys at all" and "all keys temporarily
    // rate-limited" when `get_keys_to_try` returns empty mid-retry.
    let candidates = get_candidate_keys(platform_id, model_id.as_deref());

    // Load balancing: shuffle the ORDER once per request. Rotating through one
    // fixed order keeps the attempt → key mapping deterministic, which is what
    // the per-key error budget relies on.
    let mut rotation_order = candidates.clone();
    {
        let mut rng = rand::thread_rng();
        rotation_order.shuffle(&mut rng);
    }
    // With auto-switch off the request stays on ONE key: rotating on 429/5xx is
    // exactly what that switch disables. Truncating here (rather than skipping
    // the rotation branch) also keeps the retry/backoff math consistent.
    if !auto_switch {
        rotation_order.truncate(1);
    }
    // Last key we actually sent with, so the per-key error counter can be reset
    // on a real switch (by id — the index is not stable when the candidate set
    // shrinks as keys enter cooldown).
    let mut current_key_id: Option<String> = None;

    loop {
        attempt += 1;
        // Refresh keys_to_try each iteration so keys entering cooldown (429) or
        // disabled by a 500 on a previous attempt are excluded.
        let keys_to_try = get_keys_to_try(&rotation_order, Some(state_model_id.as_str()));

        if keys_to_try.is_empty() {
            // Every candidate key is in a 429 cooldown or has an exceeded quota
            // window. If a cooldown is pending, wait for the earliest one to
            // expire and retry —this is what turns a transient multi-key 429
            // into a short delay instead of a hard failure.
            let mut waited = false;
            // `state_model_id` (never `model_id`): an unregistered model gets a
            // synthetic tracker id, so it must be honoured here too.
            if let Some(expiry) =
                crate::modules::quota_window::earliest_cooldown_expiry(&candidates, &state_model_id)
            {
                let now = chrono::Utc::now().timestamp();
                if expiry > now {
                    // Record the soonest moment the pool can recover, even
                    // if we end up not waiting for it — the caller uses it
                    // for the Retry-After header on the 503 below.
                    rate_limited_until = Some(expiry);
                    // Wait for the FULL cooldown rather than a truncated
                    // slice: the previous clamp(1, 30) capped the sleep at
                    // 30s while cooldowns can reach 30s *plus* elapsed
                    // retry time, so a "wait" could expire before the key
                    // actually became available and burn an attempt.
                    let wait = (expiry - now + RETRY_BUDGET_GRACE_SECS).max(1) as u64;
                    // Extend the budget to cover this cooldown when the
                    // remaining budget is too short, bounded by
                    // RETRY_BUDGET_MAX_SECS measured from request start.
                    if let Some(deadline) = retry_deadline.as_mut() {
                        let needed = now + wait as i64;
                        let hard_cap = request_started_at + RETRY_BUDGET_MAX_SECS;
                        if *deadline < needed && needed <= hard_cap {
                            info!(
                                "[req {}] extending retry budget to {}s (from request start) to wait out 429 cooldown (attempt {})",
                                req_id,
                                needed - request_started_at,
                                attempt
                            );
                            *deadline = needed;
                        }
                    }
                    let budget_left = retry_deadline
                        .map(|d| d - chrono::Utc::now().timestamp())
                        .unwrap_or(0);
                    // Only wait if it fits within the (possibly extended)
                    // retry budget.
                    if budget_left > 0 && (budget_left as u64) >= wait {
                        warn!(
                            "[req {}] all keys rate-limited (429 cooldown), waiting {}s before retry (attempt {})",
                            req_id, wait, attempt
                        );
                        tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
                        waited = true;
                    }
                }
            }
            if !waited {
                // Distinguish the two genuinely different situations:
                //  - every key is merely cooling down from an upstream 429 →
                //    the pool is fine, the upstream is throttling this account;
                //  - keys exist but are excluded for a non-cooldown reason
                //    (quota window exceeded) or there are no keys at all.
                return if let Some(until) = rate_limited_until {
                    Err(rate_limited_failure(
                        candidates.len(),
                        until,
                        request_started_at,
                    ))
                } else {
                    Err(ProxyFailure::Other(format!(
                        "No usable API keys for platform '{}': all {} candidate key(s) are over their quota window. \
                         Raise the model's quota limits or add another key.",
                        platform_prefix,
                        candidates.len()
                    )))
                };
            }
            continue;
        }

        // Pick the next key: rotate through the request's fixed order and let
        // the candidate set shrink as keys enter cooldown.
        let key_idx = ((attempt as usize) - 1) % keys_to_try.len();
        let key_id = &keys_to_try[key_idx];
        // Reset the per-key error counter only when we actually switch key —
        // compared by id, because the same index can point at a different key
        // once the candidate list shrinks (and the reverse).
        if current_key_id.as_deref() != Some(key_id.as_str()) {
            current_key_errors = 0;
            current_key_id = Some(key_id.clone());
        }

        // Look up key value from pre-loaded map (avoids file I/O per retry)
        let api_key_value = match key_value_map.get(key_id) {
            Some(val) => val.clone(),
            None => {
                // The candidate list was read after the key map, so a hit here
                // means the key was deleted mid-flight. `continue` would spin:
                // the candidate list is rebuilt per attempt and would keep
                // returning the same missing id without ever awaiting. Fail
                // fast instead.
                last_error = format!("Key '{}' is missing from the keystore", key_id);
                warn!("{}", last_error);
                break;
            }
        };

        // Build the forwarded request
        let mut req_builder = client.request(method.clone(), target_url.as_str());

        // Forward all headers except Host, Authorization, Content-Length, and
        // Content-Type.
        //
        // Content-Type is re-added explicitly below, so it must NOT also be
        // copied here: sending the header twice (e.g. two
        // "Content-Type: application/json" lines) makes Mistral's edge gateway
        // mis-parse the request body as a JSON-encoded string, returning
        // HTTP 422 "model_attributes_type / Input should be a valid dictionary
        // or object to extract fields from" —which surfaced as Mistral
        // conversations failing with "unexpected status 422" through the proxy
        // while the in-app test (single Content-Type) worked fine.
        for (key, value) in original_headers.iter() {
            // `HeaderName::as_str()` is already lowercase, so the previous
            // `to_lowercase()` allocated a String per header per attempt on the
            // request hot path for nothing.
            if !matches!(
                key.as_str(),
                "host" | "authorization" | "content-length" | "content-type"
            ) {
                req_builder = req_builder.header(key.clone(), value.clone());
            }
        }

        // Set the managed API key
        req_builder = req_builder.header("Authorization", format!("Bearer {}", api_key_value));
        // Keep Content-Type from original request
        if let Some(ct) = original_headers.get("content-type") {
            req_builder = req_builder.header("Content-Type", ct.clone());
        }

        // Add the full body
        req_builder = req_builder.body(body_bytes.clone());

        if let Some(t) = trace.as_mut() {
            t.record.key_id = Some(key_id.clone());
            t.record.attempts += 1;
            t.record.upstream_status = None;
        }

        // Send the request (non-streaming, or streaming with retry loop)
        let resp = match req_builder.send().await {
            Ok(r) => r,
            Err(e) => {
                last_error = format!("Request failed: {}", e);
                current_key_errors += 1;
                let budget_left =
                    retry_deadline.map(|d| d - chrono::Utc::now().timestamp()).unwrap_or(0);
                if budget_left > 0 {
                    // Back off before retrying. Without a sleep this re-sent in a
                    // tight loop (a closed port / DNS failure returns in
                    // milliseconds), burning the whole budget in thousands of
                    // attempts.
                    let base_backoff = 2_u64.pow(std::cmp::min(current_key_errors, 5));
                    let jitter = rand::random::<u64>() % (base_backoff.max(1));
                    let backoff_secs = std::cmp::min(budget_left as u64, base_backoff + jitter);
                    info!(
                        "Connection error, retrying in {}s (budget left {}s): {}",
                        backoff_secs, budget_left, e
                    );
                    tokio::time::sleep(std::time::Duration::from_secs(backoff_secs)).await;
                    continue;
                }
                // A transport failure, not a rate limit: drop any 429 recovery
                // time carried over from an earlier cooldown wait so the caller
                // reports the real cause (502) instead of a stale 503.
                rate_limited_until = None;
                break;
            }
        };

        let status = resp.status();
        if let Some(t) = trace.as_mut() {
            t.record.upstream_status = Some(status.as_u16());
        }
        info!("[req {}] upstream responded status={} (key[{}]={})", req_id, status, key_idx, key_id);

        // 429: rate limited. Use compatible rotation: retry the same key with
        // exponential backoff + jitter first; only rotate to the next key after
        // the per-key error budget is exhausted. This prevents "blitzing" every
        // key in rapid succession, which is exactly what triggers account-level
        // rate limits on providers like SenseNova.
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            let _ = crate::modules::quota_window::record_429_error(key_id, &state_model_id, platform_id);
            current_key_errors += 1;
            warn!("429 from {}, key[{}]={}, model={} (consecutive errors on this key: {})",
                target_url, key_idx, key_id, model_identifier, current_key_errors);
            last_error = "Rate limited (429)".to_string();
            let budget_left =
                retry_deadline.map(|d| d - chrono::Utc::now().timestamp()).unwrap_or(0);
            // Budget exhausted: stop retrying. Record the pool's recovery time so
            // the caller classifies this as an upstream rate limit (503 +
            // Retry-After) instead of a generic 502 proxy error.
            if budget_left <= 0 {
                rate_limited_until = crate::modules::quota_window::earliest_cooldown_expiry(
                    &candidates,
                    &state_model_id,
                )
                .or_else(|| Some(chrono::Utc::now().timestamp() + 1));
                break;
            }
            let num_keys = keys_to_try.len();
            // If we've hit the rotation threshold (errors >= number of keys),
            // switch to the next key. Otherwise, retry the same key with
            // exponential backoff + jitter. A single-key pool never rotates:
            // `(idx + 1) % 1` would point at the key that was just limited.
            if num_keys > 1 && current_key_errors >= num_keys as u32 {
                // Rotation: emit event and move to next key.
                if let Some(next_key_id) = keys_to_try.get((key_idx + 1) % num_keys) {
                    announce_key_rotation(
                        platform_id,
                        platform_name,
                        &model_identifier,
                        key_id,
                        next_key_id,
                        format!(
                            "Rate limited (429) - exhausted {} retries on key, rotating",
                            num_keys
                        ),
                    );
                }
                info!(
                    "429 from key[{}]={}, rotating to next key after {} consecutive errors (attempt {})",
                    key_idx, key_id, current_key_errors, attempt
                );
                current_key_errors = 0;
                // Brief backoff before hitting the next key.
                let backoff = std::cmp::min(budget_left as u64, 1);
                if backoff > 0 {
                    tokio::time::sleep(std::time::Duration::from_secs(backoff)).await;
                }
                continue;
            }
            // Retry same key with exponential backoff + jitter.
            let base_backoff = 2_u64.pow(std::cmp::min(current_key_errors, 5));
            // Add jitter: random 0~50% of base_backoff to avoid synchronized retries.
            let jitter = rand::random::<u64>() % (base_backoff.max(1));
            let backoff_secs = std::cmp::min(budget_left as u64, base_backoff + jitter);
            info!("429 from key[{}]={}, retrying same key in {}s (error #{}, attempt {})",
                key_idx, key_id, backoff_secs, current_key_errors, attempt);
            tokio::time::sleep(std::time::Duration::from_secs(backoff_secs)).await;
            continue;
        }

        let is_error = status.is_server_error();

        if is_error {
            let key_label = format!("key[{}]", key_idx);
            warn!("{} from {}, {}={}, model={}",
                status, target_url, key_label, key_id, model_identifier);

            // Record the server error so the key enters a short cooldown and
            // `filter_available_keys` can deprioritize it on the next attempt.
            // `record_500` is the tracker's only backoff setter on the 5xx path;
            // without this call the cooldown/reason fields stayed at their
            // defaults forever, so a key that kept returning 5xx was retried in
            // place instead of being rotated away.
            let _ = crate::modules::quota_window::record_500_error(key_id, &state_model_id, platform_id);
            // NEVER disable keys —only rotate or retry with backoff.
            // Keys are a precious resource; disabling them on transient server
            // errors would leave the proxy unable to serve requests until the
            // user manually re-enables them.
            //
            // Compatible rotation: retry same key with backoff + jitter first,
            // only rotate after exhausting per-key retry budget.
            current_key_errors += 1;
            let budget_left =
                retry_deadline.map(|d| d - chrono::Utc::now().timestamp()).unwrap_or(0);
            let num_keys = keys_to_try.len();

            // Emit key-switched event only when actually rotating (and never
            // for a single-key pool, where the "next" key would be itself).
            if num_keys > 1 && current_key_errors >= num_keys as u32 && budget_left > 0 {
                if let Some(next_key_id) = keys_to_try.get((key_idx + 1) % num_keys) {
                    announce_key_rotation(
                        platform_id,
                        platform_name,
                        &model_identifier,
                        key_id,
                        next_key_id,
                        format!(
                            "Server error {} - exhausted {} retries, rotating",
                            status.as_u16(),
                            num_keys
                        ),
                    );
                }
                info!(
                    "{} from key[{}]={}, rotating to next key after {} consecutive errors (attempt {})",
                    status, key_idx, key_id, current_key_errors, attempt
                );
                current_key_errors = 0;
                let backoff = std::cmp::min(budget_left as u64, 1);
                if backoff > 0 {
                    tokio::time::sleep(std::time::Duration::from_secs(backoff)).await;
                }
                continue;
            }

            last_error = format!("HTTP {} from upstream", status);
            if budget_left <= 0 {
                // Last failure was a 5xx, not a rate limit: clear any 429
                // recovery time left over from an earlier cooldown wait, or a
                // legit 502 would be reported as a 503.
                rate_limited_until = None;
                break;
            }
            // Retry same key with exponential backoff + jitter.
            let base_backoff = 2_u64.pow(std::cmp::min(current_key_errors, 5));
            let jitter = rand::random::<u64>() % (base_backoff.max(1));
            let backoff_secs = std::cmp::min(budget_left as u64, base_backoff + jitter);
            info!("{} from key[{}]={}, retrying same key in {}s (error #{}, attempt {})",
                status, key_idx, key_id, backoff_secs, current_key_errors, attempt);
            tokio::time::sleep(std::time::Duration::from_secs(backoff_secs)).await;
            continue;
        }

        // Success case - record the API call and reset per-key error counter.
        // IMPORTANT: only 2xx responses count toward the quota windows.
        // 4xx errors (401/403/404 etc.) must NOT be counted — doing so would
        // inflate usage and eventually make filter_available_keys exclude the
        // key, causing conversations to fail with "No active API keys" for no
        // apparent reason (a key hitting repeated 404s would be "used up").
        if status.is_success() {
            let _ = crate::modules::quota_window::record_api_call(key_id, &state_model_id, platform_id);
        }

        // Capture response headers before consuming body.
        // IMPORTANT: Filter out `content-length` because the proxy may transform
        // the response body (e.g., Responses API translation), which changes the
        // body size. Keeping the original content-length causes the client to hang
        // waiting for bytes that will never arrive. axum sets the correct
        // content-length automatically when the body is a fixed-size buffer.
        let response_headers: Vec<(String, String)> = resp.headers().iter()
            .filter(|(key, _)| {
                // `HeaderName::as_str()` is already lowercase.
                !matches!(key.as_str(), "transfer-encoding" | "content-length")
            })
            .map(|(key, value)| (key.as_str().to_string(), value.to_str().unwrap_or("").to_string()))
            .collect();

        // Detect streaming responses so we don't break token-by-token delivery
        // to the client. OpenAI / Anthropic streaming uses `text/event-stream`;
        // non-streaming responses use `application/json` (or no content-type).
        let is_streaming = response_headers.iter().any(|(k, v)| {
            k == "content-type" && v.to_ascii_lowercase().contains("text/event-stream")
        });

        let mut response_builder = axum::response::Response::builder().status(status);
        for (key, value) in &response_headers {
            response_builder = response_builder.header(key.as_str(), value.as_str());
        }

        if is_streaming {
            // Prevent downstream HTTP stacks or reverse proxies from holding
            // SSE frames in their output buffers (surfaces as "reply only
            // rendered after a subsequent request flushes the buffer").
            response_builder = response_builder.header("cache-control", "no-cache, no-transform");
            response_builder = response_builder.header("x-accel-buffering", "no");
            // Force connection close after streaming response so that the client
            // (WorkBuddy / Codex CLI / any SSE consumer) opens a fresh TCP
            // connection for the next request.  Without this, hyper/axum may
            // leave the connection in an ambiguous state after a chunked
            // transfer-encoding stream ends —the client reuses it via HTTP/1.1
            // keep-alive and hits "error reading a body from connection" on the
            // next request, which surfaces as "second message gets no reply".
            // Empirically this pattern repeats multiple times per day (see log
            // entries at 17:29:26 and 17:42:38 on 2026-08-12).
            response_builder = response_builder.header("connection", "close");

            // Pure pass-through streaming (OpenAI SDKs, ChatGPT Work, Codex CLI
            // against native-Responses upstreams, generic clients, etc.). The
            // body is relayed byte-for-byte; only transport-level care is taken:
            //
            // Wrap the upstream with `SseKeepaliveStream` so the downstream
            // client never sees a gap wider than `SSE_KEEPALIVE_INTERVAL_SECS`
            // seconds, even when the upstream model is reasoning before its
            // first tool call. Without this, clients that use
            // `fetch().getReader()` time out on idle SSE connections and
            // truncate the response mid-stream —surfacing as "the assistant's
            // reply cut off after a tool call".
            let upstream = Observed::new(resp.bytes_stream(), trace.take(), status.as_u16(), true);
            // Early-flush mode (sensenova / WorkBuddy): prepend an immediate
            // SSE comment so the client's reader never sees an idle socket and
            // abandons the first send. This branch is reached only AFTER a 2xx
            // is obtained, so key rotation on 429/5xx happens before we commit.
            // Both arms below produce the same `Chain<Iter<_>, _>` type so the
            // `if`/`else` type-checks; the non-early arm just chains an empty
            // head stream.
            let head: Vec<Result<bytes::Bytes, reqwest::Error>> = if early_flush_mode {
                vec![Ok(bytes::Bytes::from_static(b": connected\n\n"))]
            } else {
                Vec::new()
            };
            let wrapped = futures::StreamExt::chain(
                futures::stream::iter(head),
                upstream,
            );
            let body = axum::body::Body::from_stream(
                SseKeepaliveStream::new(
                    wrapped,
                    SSE_KEEPALIVE_INTERVAL_SECS,
                    format!("[req {}]", req_id),
                )
            );
            return response_builder
                .body(body)
                .map_err(|e| ProxyFailure::Other(format!("Failed to build response: {}", e)));
        }

        // A very large non-streaming body (images/audio as base64, big batch
        // results) would be buffered whole just to read `usage`. Above this
        // size relay it as a raw stream and skip usage counting — an unbounded
        // in-memory copy is the one failure mode a pass-through proxy must not
        // have.
        let oversized = resp
            .content_length()
            .map(|len| len > MAX_BUFFERED_RESPONSE_BYTES)
            .unwrap_or(false);
        if oversized {
            info!(
                "[req {}] response is {} bytes (> {}), relaying as a raw stream without usage parsing",
                req_id,
                resp.content_length().unwrap_or(0),
                MAX_BUFFERED_RESPONSE_BYTES
            );
            return response_builder
                .body(axum::body::Body::from_stream(Observed::new(
                    resp.bytes_stream(), trace.take(), status.as_u16(), false,
                )))
                .map_err(|e| ProxyFailure::Other(format!("Failed to build response: {}", e)));
        }

        // Non-streaming: buffer the body so we can inspect `usage` before
        // forwarding to the client. This adds one round-trip of latency
        // (wait for full response) but is required to count tokens.
        let body_bytes = match resp.bytes().await {
            Ok(b) => b,
            Err(e) => {
                return Err(ProxyFailure::Other(format!(
                    "Failed to read upstream response: {}",
                    e
                )));
            }
        };

        if let Some(t) = trace.as_mut() {
            t.json(&body_bytes);
        }

        // Pure pass-through: the body is forwarded byte-for-byte.
        let body = axum::body::Body::from(body_bytes);
        return response_builder
            .body(body)
            .map_err(|e| ProxyFailure::Other(format!("Failed to build response: {}", e)));
    }

    // Budget exhausted. If the reason was a cooling-down key pool, report it as
    // a rate limit (503 + Retry-After) rather than a generic proxy failure.
    if let Some(until) = rate_limited_until {
        return Err(rate_limited_failure(
            candidates.len(),
            until,
            request_started_at,
        ));
    }
    Err(ProxyFailure::Other(format!(
        "All keys exhausted for platform '{}': {}",
        platform_prefix, last_error
    )))
}

// ---------------------------------------------------------------------------
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_json_from_http_text_crlf() {
        // Test fixture (original Chinese comments lost to encoding damage)
        let raw = b"POST http://192.168.9.193:5343/sensenova/v1/chat/completions HTTP/1.1\r\nAccept: application/json\r\nContent-Type: application/json\r\nx-stainless-lang: js\r\nX-Conversation-ID: abc123\r\n\r\n{\"model\":\"sensenova-6.8-flash-lite\",\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}";
        let inner = extract_json_from_http_text(raw).expect("should extract embedded JSON");
        let v: serde_json::Value = serde_json::from_slice(&inner).expect("embedded payload must be valid JSON");
        assert_eq!(v["model"], "sensenova-6.8-flash-lite");
        assert_eq!(v["messages"][0]["role"], "user");
    }

    #[test]
    fn test_extract_json_from_http_text_lf() {
        // LF-only line ending
        let raw = b"POST /v1/chat/completions HTTP/1.1\nHost: localhost\nContent-Type: application/json\n\n{\"model\":\"gpt-4\"}";
        let inner = extract_json_from_http_text(raw).expect("should extract");
        let v: serde_json::Value = serde_json::from_slice(&inner).unwrap();
        assert_eq!(v["model"], "gpt-4");
    }

    #[test]
    fn test_extract_json_from_http_text_single_crlf_no_blank_line() {
        // Test fixture (original Chinese comments lost to encoding damage)
        let raw = b"POST /wb/v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\n{\"model\":\"sensenova-6.8-flash-lite\",\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}";
        let inner = extract_json_from_http_text(raw).expect("single-CRLF JSON must be extracted");
        let v: serde_json::Value = serde_json::from_slice(&inner).expect("embedded payload must be valid JSON");
        assert_eq!(v["model"], "sensenova-6.8-flash-lite");
        assert_eq!(v["messages"][0]["role"], "user");
    }

    #[test]
    fn test_extract_json_from_http_text_single_lf_no_blank_line() {
        // Test fixture (original Chinese comments lost to encoding damage)
        let raw = b"POST /v1/chat/completions HTTP/1.1\nHost: localhost\nContent-Type: application/json\n{\"model\":\"gpt-4\"}";
        let inner = extract_json_from_http_text(raw).expect("single-LF JSON must be extracted");
        let v: serde_json::Value = serde_json::from_slice(&inner).unwrap();
        assert_eq!(v["model"], "gpt-4");
    }

    #[test]
    fn test_extract_json_from_http_text_headers_only_still_none() {
        // Test fixture (original Chinese comments lost to encoding damage)
        let raw = b"POST http://x HTTP/1.1\r\nContent-Type: application/json";
        assert!(extract_json_from_http_text(raw).is_none(), "headers-only probe must not match");
    }

    #[test]
    fn test_extract_json_from_http_text_returns_none_for_normal_json() {
        let json = br#"{"model":"sensenova-6.8-flash-lite","messages":[]}"#;
        assert!(extract_json_from_http_text(json).is_none(), "normal JSON must not match");
    }

    #[test]
    fn test_extract_json_from_http_text_returns_none_for_plain_text() {
        let plain = b"hello world, this is not an http request";
        assert!(extract_json_from_http_text(plain).is_none());
    }

    #[test]
    fn test_extract_json_from_http_text_returns_none_for_bad_inner_json() {
        // HTTP request text with a malformed (non-JSON) embedded payload must not be treated as JSON
        let raw = b"POST http://x HTTP/1.1\r\nContent-Type: application/json\r\n\r\n{not-json}";
        assert!(extract_json_from_http_text(raw).is_none());
    }

    #[test]
    fn test_extract_json_from_http_text_returns_none_without_header_sep() {
        let raw = b"POST http://x HTTP/1.1\r\nContent-Type: application/json";
        assert!(extract_json_from_http_text(raw).is_none(), "no blank line separator");
        // But looks_like_http_request_text still recognizes it as HTTP text
        assert!(looks_like_http_request_text(raw), "must still be detected as HTTP request text");
    }

    // ---------------------------------------------------------------------

    #[test]
    fn test_looks_like_http_request_text_full() {
        let raw = b"POST http://192.168.9.193:5343/sensenova/v1/chat/completions HTTP/1.1\r\nAccept: application/json\r\nContent-Type: application/json\r\nx-stainless-lang: js\r\n\r\n{\"model\":\"test\"}";
        assert!(looks_like_http_request_text(raw), "full HTTP request with JSON body");
    }

    #[test]
    fn test_looks_like_http_request_text_headers_only() {
        // WorkBuddy session probe: headers only, no blank line, no body
        let raw = b"POST http://192.168.9.193:5343/sensenova/v1/chat/completions HTTP/1.1\r\nAccept: application/json\r\nContent-Type: application/json";
        assert!(looks_like_http_request_text(raw), "headers-only probe must be detected");
    }

    #[test]
    fn test_looks_like_http_request_text_plain_text_returns_false() {
        assert!(!looks_like_http_request_text(b"hello world"));
    }

    #[test]
    fn test_looks_like_http_request_text_valid_json_returns_false() {
        assert!(!looks_like_http_request_text(br#"{"model":"test"}"#), "pure JSON must not match");
    }

    #[test]
    fn test_looks_like_http_request_text_empty_returns_false() {
        assert!(!looks_like_http_request_text(b""), "empty body must not match");
    }

    #[test]
    fn test_looks_like_http_request_text_get_method() {
        assert!(looks_like_http_request_text(b"GET /v1/models HTTP/1.1\r\nHost: localhost"), "GET must be detected");
    }

    // --- End-to-end reproduction: WorkBuddy first request ---
    // WorkBuddy opens a conversation by sending its first chat request as an
    // HTTP-text body (the full HTTP/1.1 message as the POST body). If the
    // embedded JSON is NOT separated from the headers by a blank line (some
    // SDKs emit a single CRLF instead), the extractor returns None and the
    // request is answered with 200 empty —i.e. silently dropped as a liveness
    // probe —which makes the first conversation "stop" with no output.
    #[tokio::test]
    async fn test_workbuddy_first_request_single_crlf_not_dropped_as_probe() {
        // `ABV_DATA_DIR` is process-wide, so any test that sets it has to hold
        // this lock — otherwise a concurrently running test overwrites the data
        // dir mid-request and this one sees the wrong platform list.
        let _guard = unified_routing_lock().lock().await;

        // Redirect the data dir to a temp location so we never touch the real
        // config / keys on disk.
        let tmp = std::env::temp_dir()
            .join(format!("abv_wb_test_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&tmp).unwrap();
        std::env::set_var("ABV_DATA_DIR", &tmp);
        invalidate_models_cache();

        // Spin up a mock upstream that returns a small SSE chat stream.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            async fn handle(_req: axum::http::Request<axum::body::Body>) -> axum::response::Response {
                let sse = concat!(
                    "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hello\"},\"finish_reason\":null}]}\n\n",
                    "data: [DONE]\n\n",
                );
                axum::response::Response::builder()
                    .status(200)
                    .header("content-type", "text/event-stream")
                    .body(axum::body::Body::from(sse))
                    .unwrap()
            }
            let app = axum::Router::new()
                .route("/v1/chat/completions", axum::routing::post(handle));
            let _ = axum::serve(listener, app).await;
        });
        // Give the mock upstream a moment to start accepting connections.
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;

        // Write a minimal platform config + one active key into the temp data dir.
        let config = serde_json::json!({
            "language": "zh",
            "theme": "system",
            "proxy_port": 8080,
            "proxy_host": "127.0.0.1",
            "auto_switch": false,
            "platforms": [{
                "id": "wb",
                "name": "WorkBuddy",
                "base_url": format!("http://127.0.0.1:{}", upstream_port),
                "path_prefix": "wb",
                "sort_order": 0,
                "created_at": 0,
                "base_url_overrides": [],
                "default_model": null
            }]
        });
        std::fs::write(tmp.join("gui_config.json"), serde_json::to_string_pretty(&config).unwrap()).unwrap();
        let keys = serde_json::json!({
            "keys": [{
                "id": "k1", "platform_id": "wb", "name": "k1",
                "key_value": "sk-test", "status": "active", "sort_order": 0, "created_at": 0
            }],
            "rotation_index": {}
        });
        std::fs::write(tmp.join("api_keys.json"), serde_json::to_string_pretty(&keys).unwrap()).unwrap();

        // WorkBuddy-style first request: HTTP-text body with a SINGLE CRLF
        // between the last header and the JSON (no blank-line separator).
        let raw = b"POST /wb/v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\n{\"model\":\"sensenova-6.8-flash-lite\",\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}";
        let uri = axum::http::Uri::from_static("http://127.0.0.1:8080/wb/v1/chat/completions");
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/json"),
        );
        let resp = proxy_handler(
            axum::http::Method::POST,
            uri,
            headers,
            axum::body::Body::from(raw.to_vec()),
        ).await;

        let status = resp.status();
        let body_bytes = axum::body::to_bytes(resp.into_body(), 10 * 1024 * 1024).await.unwrap();
        let body_str = String::from_utf8_lossy(&body_bytes);
        println!("WB-TEST status={} body={}", status, body_str);
        assert_eq!(status, 200, "real first WorkBuddy message must be forwarded, not answered 200 empty as a probe");
        assert!(body_str.contains("hello"), "response must contain the upstream SSE content, got: {}", body_str);
    }

    // ---------------------------------------------------------------------
    // SseKeepaliveStream tests
    //
    // These tests deliberately use `start_paused = true` so we can fast-
    // forward `tokio` virtual time and observe keepalive behaviour without
    // making tests slow.
    // ---------------------------------------------------------------------

    /// A constant-rate upstream never lets the keepalive timer fire. The
    /// wrapped stream must therefore emit no `: ping` frames —proving that
    /// the keepalive wrapper doesn't pollute chatty streams.
    #[tokio::test(start_paused = true)]
    async fn test_sse_keepalive_no_ping_on_chatty_stream() {
        use bytes::Bytes;
        use futures::StreamExt;

        // 10 chunks, 100 ms apart —total 900 ms. Keepalive = 1 s.
        let upstream = futures::stream::unfold(0u32, |i| async move {
            if i >= 10 {
                return None;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            Some((
                Ok::<bytes::Bytes, reqwest::Error>(Bytes::from(format!("chunk{}", i))),
                i + 1,
            ))
        });
        let upstream = Box::pin(upstream);
        let mut kept = SseKeepaliveStream::new(upstream, 1, "[test]");

        let mut combined = String::new();
        while let Some(b) = kept.next().await {
            combined.push_str(std::str::from_utf8(&b.unwrap()).unwrap());
        }

        assert!(
            !combined.contains(": ping"),
            "chatty stream must never receive a keepalive, got: {:?}",
            combined
        );
        for i in 0..10 {
            assert!(
                combined.contains(&format!("chunk{}", i)),
                "all upstream chunks must be forwarded in order, missing chunk{} in {:?}",
                i,
                combined
            );
        }
    }

    /// When the upstream stays silent past the keepalive interval, the
    /// wrapper must insert an SSE comment frame so the downstream socket
    /// stays alive. The upstream itself never ends (it's the
    /// `pending()` stream), so we'd never see anything without this.
    #[tokio::test(start_paused = true)]
    async fn test_sse_keepalive_emits_ping_when_idle() {
        use bytes::Bytes;
        use futures::StreamExt;

        // Upstream that immediately ends after the first chunk. We then
        // expect keepalive frames to fire from second poll onward.
        let upstream = futures::stream::iter(vec![
            Ok::<_, reqwest::Error>(Bytes::from_static(b"data: hi\n\n")),
        ]);
        let upstream = Box::pin(upstream);

        // Wrap a never-ending "no data" stream instead, so the keepalive
        // path is actually exercised. Mix: first chunk from a finite iter,
        // then forever-pending.
        let mut kept = SseKeepaliveStream::new(upstream, 1, "[test]");

        // Pull the first chunk (the "hi" data).
        let first = kept
            .next()
            .await
            .expect("first item present")
            .expect("no error");
        assert_eq!(&first[..], b"data: hi\n\n");

        // The iterator is exhausted —the wrapper must propagate end-of-
        // stream verbatim rather than fabricate keepalives past the real
        // end of the upstream.
        let second = kept.next().await;
        assert!(
            second.is_none(),
            "after upstream end the wrapper must close, not pad with pings, got {:?}",
            second
        );
    }

    /// When the upstream is truly silent (no first chunk, no end), the
    /// keepalive timer MUST fire and inject a `: ping` frame.
    #[tokio::test(start_paused = true)]
    async fn test_sse_keepalive_pings_on_permanently_idle_stream() {
        use bytes::Bytes;
        use futures::StreamExt;

        // Forever-silent upstream.
        let upstream = futures::stream::pending::<Result<Bytes, reqwest::Error>>();
        let upstream = Box::pin(upstream);

        // Keepalive = 1 s. Timeout = 3 s. We should observe ~2 pings.
        let mut kept = SseKeepaliveStream::new(upstream, 1, "[test]");
        let got = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            kept.next(),
        )
        .await
        .expect("must not exceed 3s")
        .expect("some chunk")
        .expect("no error");
        assert_eq!(&got[..], b": ping\n\n");
        // Second iteration would also be a ping, but we only need to prove
        // the keepalive fires at all when the upstream is silent.
    }

    /// A keepalive comment must NEVER be injected in the middle of a partial
    /// SSE `data:` frame. If the upstream streams `data: {...` and then goes
    /// silent (a reasoning/thinking gap before the tool_call args complete),
    /// injecting `: ping\n\n` would terminate the dangling frame and hand the
    /// client truncated JSON —which is exactly the "conversation cut off
    /// after a tool call" bug. The wrapper must stay silent until the event
    /// boundary is reached.
    #[tokio::test(start_paused = true)]
    async fn test_sse_keepalive_no_ping_mid_frame() {
        use bytes::Bytes;
        use futures::StreamExt;

        // Upstream sends a PARTIAL data frame (no trailing \n\n) then goes silent.
        let upstream = Box::pin(
            futures::stream::iter(vec![
                Ok::<_, reqwest::Error>(Bytes::from_static(
                    b"data: {\"tool_calls\":[{\"function\":{\"arguments\":\"",
                )),
            ])
            .chain(futures::stream::pending::<Result<Bytes, reqwest::Error>>()),
        );
        let mut kept = SseKeepaliveStream::new(upstream, 1, "[test]");

        // First poll returns the partial frame verbatim.
        let first = kept
            .next()
            .await
            .expect("partial frame present")
            .expect("no error");
        assert_eq!(
            &first[..],
            b"data: {\"tool_calls\":[{\"function\":{\"arguments\":\""
        );

        // Advance well past the keepalive interval. Because we are NOT at an
        // event boundary, NO keepalive may be emitted; the wrapper must keep
        // waiting for the upstream to finish the event.
        let within_window = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            kept.next(),
        )
        .await;
        assert!(
            within_window.is_err(),
            "must NOT inject keepalive mid partial SSE frame (got: {:?})",
            within_window
        );
    }

    /// When the upstream completes the partial frame (ends it with `\n\n`)
    /// and then goes idle, the keepalive is allowed to fire again —proving
    /// the boundary detection correctly re-arms after a completed event.
    #[tokio::test(start_paused = true)]
    async fn test_sse_keepalive_pings_after_frame_completes() {
        use bytes::Bytes;
        use futures::StreamExt;

        let upstream = Box::pin(
            futures::stream::iter(vec![
                Ok::<_, reqwest::Error>(Bytes::from_static(
                    b"data: {\"tool_calls\":[{\"function\":{\"arguments\":\"x\"}}]}\n\n",
                )),
            ])
            .chain(futures::stream::pending::<Result<Bytes, reqwest::Error>>()),
        );
        let mut kept = SseKeepaliveStream::new(upstream, 1, "[test]");

        // First poll returns the now-complete event verbatim.
        let first = kept
            .next()
            .await
            .expect("frame present")
            .expect("no error");
        assert!(first.ends_with(b"\n\n"), "complete event forwarded as-is");

        // After the boundary, idle —keepalive must fire.
        let got = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            kept.next(),
        )
        .await
        .expect("keepalive must fire once at a boundary")
        .expect("some chunk")
        .expect("no error");
        assert_eq!(&got[..], b": ping\n\n");
    }

    /// Ping bytes constant never drifts; downstream clients depend on the
    /// exact `: ping` shape (otherwise some SSE parsers misclassify it).
    #[test]
    fn test_sse_keepalive_bytes_constant() {
        assert_eq!(SSE_KEEPALIVE_BYTES, b": ping\n\n");
    }

    /// Regression: the 5xx branch of `forward_with_retry` must record the
    /// error so the key enters a cooldown. Previously only the 429 branch
    /// recorded anything, so `record_500_error` was dead code on the hot path
    /// and a key returning 5xx was retried in place forever.
    ///
    /// This asserts the tracker contract the proxy relies on: after a 5xx is
    /// recorded, the key is unavailable (cooldown active) and carries a
    /// reason, and it becomes available again once the cooldown expires.
    #[test]
    fn test_record_500_error_puts_key_into_cooldown() {
        use crate::modules::quota_window::{ModelKeyTracker, UsageWindow};

        let mut tracker = ModelKeyTracker {
            key_id: "k".into(),
            model_id: "m".into(),
            platform_id: "p".into(),
            day: UsageWindow::new(),
            month: UsageWindow::new(),
            consecutive_429: 0,
            consecutive_500: 0,
            last_429_time: 0,
            last_500_time: 0,
            disabled_until: None,
            disabled_reason: None,
        };

        assert!(tracker.is_available(), "fresh tracker starts available");

        tracker.record_500();

        assert_eq!(tracker.consecutive_500, 1, "the 5xx must be counted");
        assert!(
            !tracker.is_available(),
            "a recorded 5xx must put the key in cooldown so the proxy rotates away"
        );
        assert!(
            tracker.disabled_until.is_some(),
            "cooldown expiry must be set for `earliest_cooldown_expiry` to wait on"
        );
        assert!(
            tracker.disabled_reason.as_deref().unwrap_or("").contains("Server error"),
            "cooldown must carry a human-readable reason, got {:?}",
            tracker.disabled_reason
        );

        // A success clears the error state again.
        tracker.record_success();
        assert_eq!(tracker.consecutive_500, 0);
    }

    /// Regression: a pool that is merely cooling down from upstream 429s must
    /// be reported as a rate limit (503 + Retry-After), not as "no keys".
    ///
    /// Previously every failure became `Err(String)` → HTTP 502
    /// "Proxy error: No active API keys available", which told clients the
    /// proxy was broken and that no key existed, when in fact four keys existed
    /// and were about to recover.
    #[test]
    fn test_rate_limited_failure_reports_503_semantics() {
        let now = chrono::Utc::now().timestamp();
        // Pool recovers 30s from now; the request has already been retrying 12s.
        let failure = rate_limited_failure(4, now + 30, now - 12);

        match failure {
            ProxyFailure::RateLimited { retry_after, message } => {
                assert!(
                    (29..=30).contains(&retry_after),
                    "retry_after must be the seconds until the earliest key recovers, got {}",
                    retry_after
                );
                assert!(
                    message.contains("429") && message.contains("4 key"),
                    "message must name the upstream status and the key count, got {:?}",
                    message
                );
                assert!(
                    !message.contains("No active API keys"),
                    "a cooling-down pool must NOT be described as having no keys, got {:?}",
                    message
                );
            }
            ProxyFailure::Other(e) => panic!("expected RateLimited, got Other({:?})", e),
        }
    }

    /// A cooldown that has already expired must still yield a sane, positive
    /// `Retry-After` rather than 0 (which some clients read as "retry now").
    #[test]
    fn test_rate_limited_failure_clamps_expired_cooldown() {
        let now = chrono::Utc::now().timestamp();
        let failure = rate_limited_failure(1, now - 5, now - 60);
        match failure {
            ProxyFailure::RateLimited { retry_after, .. } => {
                assert_eq!(retry_after, 1, "an already-expired cooldown clamps to 1s");
            }
            ProxyFailure::Other(e) => panic!("expected RateLimited, got Other({:?})", e),
        }
    }

    /// The 503 body must be a parseable OpenAI-compatible error object with a
    /// matching `Retry-After` header — clients read `error.message`/`error.code`
    /// and back off on the header.
    #[tokio::test]
    async fn test_rate_limited_response_is_openai_shaped_json() {
        let resp = error_response_with_retry_after(503, "throttled".to_string(), 42);
        assert_eq!(resp.status(), 503);
        assert_eq!(
            resp.headers().get("retry-after").unwrap().to_str().unwrap(),
            "42"
        );
        assert_eq!(
            resp.headers().get("content-type").unwrap().to_str().unwrap(),
            "application/json"
        );

        let body = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body)
            .expect("503 body must be valid JSON, not plain text");
        assert_eq!(json["error"]["type"], "rate_limit_error");
        assert_eq!(json["error"]["code"], "upstream_rate_limited");
        assert_eq!(json["error"]["retry_after"], 42);
        assert_eq!(json["error"]["message"], "throttled");
    }

    /// The retry budget must be extensible up to the hard ceiling, so a 30s
    /// cooldown is waited out instead of being abandoned at the 60s floor.
    #[test]
    fn test_retry_budget_extension_is_bounded_by_hard_cap() {
        let request_started_at = 1_000_000_i64;
        let base_deadline = request_started_at + RETRY_BUDGET_BASE_SECS;
        let hard_cap = request_started_at + RETRY_BUDGET_MAX_SECS;

        // A cooldown needing 90s total fits under the 180s cap → deadline moves.
        let needed = request_started_at + 90;
        assert!(needed <= hard_cap, "90s must be inside the cap");
        assert!(base_deadline < needed, "the 60s floor must be too short here");

        // A cooldown needing 300s exceeds the cap → deadline must NOT move.
        let too_far = request_started_at + 300;
        assert!(too_far > hard_cap, "300s must exceed the cap");

        // Compile-time invariants: the extension window must be strictly wider
        // than the floor, otherwise extending the deadline is meaningless.
        const _: () = assert!(RETRY_BUDGET_MAX_SECS > RETRY_BUDGET_BASE_SECS);
        assert_eq!(RETRY_BUDGET_BASE_SECS, 60);
        assert_eq!(RETRY_BUDGET_MAX_SECS, 180);
    }

    // -----------------------------------------------------------------------
    // Unified `/v1` routing (namespace parsing, version segments, body rewrite)
    // -----------------------------------------------------------------------

    #[test]
    fn test_namespaced_model_id_uses_colon() {
        // A hyphens-only separator would be ambiguous here: is the platform
        // "sensenova" or "sensenova-deepseek"? The colon removes the question.
        assert_eq!(
            namespaced_model_id("sensenova", "deepseek-v4-flash"),
            "sensenova:deepseek-v4-flash"
        );
        assert_eq!(
            namespaced_model_id("glm", "glm-5.2"),
            "glm:glm-5.2"
        );
    }

    #[test]
    fn test_is_version_segment() {
        for yes in ["v1", "v2", "v10", "v1beta", "v1alpha2"] {
            assert!(is_version_segment(yes), "{} must be a version segment", yes);
        }
        // A real platform prefix must never be mistaken for a unified API root.
        for no in ["videos", "v", "vx", "sensenova", "api", "", "V1"] {
            assert!(!is_version_segment(no), "{} must NOT be a version segment", no);
        }
    }

    #[test]
    fn test_rewrite_model_field_strips_namespace_only_model() {
        let body = bytes::Bytes::from_static(
            br#"{"model":"sensenova:deepseek-v4-flash","messages":[{"role":"user","content":"hi"}],"stream":true}"#,
        );
        let out = rewrite_model_field(body, "deepseek-v4-flash");
        let json: serde_json::Value = serde_json::from_slice(&out).expect("must stay valid JSON");
        assert_eq!(json["model"], "deepseek-v4-flash");
        // Everything else is preserved verbatim.
        assert_eq!(json["stream"], true);
        assert_eq!(json["messages"][0]["content"], "hi");
    }

    #[test]
    fn test_rewrite_model_field_leaves_other_bodies_alone() {
        // Not JSON at all → returned unchanged (the streaming/HTTP-text paths
        // must never be corrupted by the rewrite).
        let raw = bytes::Bytes::from_static(b"not json");
        assert_eq!(rewrite_model_field(raw.clone(), "x"), raw);

        // Valid JSON without a `model` field → unchanged, no field invented.
        let no_model = bytes::Bytes::from_static(br#"{"input":"hello"}"#);
        let out = rewrite_model_field(no_model.clone(), "x");
        assert_eq!(out, no_model);

        // A JSON array (not an object) → unchanged.
        let array = bytes::Bytes::from_static(br#"[1,2,3]"#);
        assert_eq!(rewrite_model_field(array.clone(), "x"), array);
    }

    #[test]
    fn test_sanitize_request_body_passes_json_and_recovers_http_text() {
        // Plain JSON passes through untouched, and the model name comes back
        // from the same parse (no second deserialization in the handler).
        let json = bytes::Bytes::from_static(br#"{"model":"x","messages":[]}"#);
        let (out, model) = sanitize_request_body(json.clone()).expect("valid JSON must pass");
        assert_eq!(out, json);
        assert_eq!(model.as_deref(), Some("x"));

        // Empty body stays empty (GET-style requests reach the upstream as-is).
        let empty = bytes::Bytes::new();
        let (out, model) = sanitize_request_body(empty).expect("empty body must pass");
        assert!(out.is_empty());
        assert!(model.is_none());

        // An HTTP-text body with an embedded JSON payload is unwrapped.
        let http_text = bytes::Bytes::from_static(
            b"POST http://192.168.9.193:5343/sensenova/v1/chat/completions HTTP/1.1\r\nContent-Type: application/json\r\n\r\n{\"model\":\"sensenova-6.8-flash-lite\",\"messages\":[]}",
        );
        let (recovered, model) =
            sanitize_request_body(http_text).expect("embedded JSON must be recovered");
        let v: serde_json::Value = serde_json::from_slice(&recovered).expect("must be JSON");
        assert_eq!(v["model"], "sensenova-6.8-flash-lite");
        assert_eq!(model.as_deref(), Some("sensenova-6.8-flash-lite"));
    }

    #[test]
    fn test_sanitize_request_body_rejects_garbage_and_acks_probe() {
        // Unparseable, non-HTTP payload → 400.
        let garbage = bytes::Bytes::from_static(b"}{ this is not json");
        let resp = sanitize_request_body(garbage).expect_err("garbage must be rejected");
        assert_eq!(resp.status().as_u16(), 400);

        // Headers-only probe → 200 with an empty body, so the client continues.
        let probe = bytes::Bytes::from_static(b"POST /v1/chat/completions HTTP/1.1\r\nAccept: */*");
        let resp = sanitize_request_body(probe).expect_err("probe must be acknowledged");
        assert_eq!(resp.status().as_u16(), 200);
    }

    // ---------------------------------------------------------------------
    // End-to-end: unified `/v1` routing through the real proxy_handler
    //
    // These drive the actual handler against a mock upstream, so they prove the
    // whole path (path parsing → body model namespace → upstream URL → forwarded
    // body.model → response relay) rather than just the helpers.
    // ---------------------------------------------------------------------

    /// Spin up a mock upstream that echoes back the request it received, plus a
    /// temp data dir configured with two platforms that both offer a model with
    /// the SAME bare name (`shared-model`) — the exact case the namespace solves.
    ///
    /// Returns (data_dir, upstream_port). The caller is responsible for setting
    /// `ABV_DATA_DIR`; tests in one process share process env, so they are
    /// serialised by the `unified_routing_lock` mutex below.
    async fn setup_unified_test_env(tag: &str) -> (std::path::PathBuf, u16) {
        let tmp = std::env::temp_dir().join(format!(
            "abv_unified_{}_{}",
            tag,
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&tmp).unwrap();

        // Mock upstream: replies with the model it was asked for, so the test
        // can assert the namespace was stripped before forwarding.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            async fn handle(req: axum::http::Request<axum::body::Body>) -> axum::response::Response {
                let path = req.uri().path().to_string();
                let body = axum::body::to_bytes(req.into_body(), 1024 * 1024)
                    .await
                    .unwrap_or_default();
                let parsed: serde_json::Value =
                    serde_json::from_slice(&body).unwrap_or(serde_json::json!({}));
                let model = parsed
                    .get("model")
                    .and_then(|v| v.as_str())
                    .unwrap_or("<none>")
                    .to_string();
                let payload = serde_json::json!({
                    "path": path,
                    "model": model,
                    "messages": parsed.get("messages").cloned().unwrap_or(serde_json::json!(null)),
                });
                axum::response::Response::builder()
                    .status(200)
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(payload.to_string()))
                    .unwrap()
            }
            let app = axum::Router::new()
                .route("/v1/chat/completions", axum::routing::post(handle))
                .route("/v1/responses", axum::routing::post(|| async {
                    let events = futures::stream::iter([": ping\n\n", TEXT_EVENT, USAGE_EVENT]);
                    let chunks = futures::StreamExt::then(events, |event| async move {
                        if event == TEXT_EVENT {
                            tokio::time::sleep(std::time::Duration::from_millis(40)).await;
                        }
                        Ok::<_, std::convert::Infallible>(event)
                    });
                    axum::response::Response::builder()
                        .header("content-type", "text/event-stream")
                        .body(axum::body::Body::from_stream(chunks)).unwrap()
                }))
                .route("/v1/models", axum::routing::get(|| async {
                    axum::Json(serde_json::json!({"data": [{"id": "shared-model"}]}))
                }))
                .route("/extra/v2/models", axum::routing::get(|| async {
                    axum::Json(serde_json::json!([{"id": "shared-model"}, {"id": "extra-model"}]))
                }))
                .route("/extra/v2/chat/completions", axum::routing::post(handle))
                .route("/usage", axum::routing::get(|headers: axum::http::HeaderMap| async move {
                    assert_eq!(headers["authorization"], "Bearer sk-glm");
                    axum::Json(serde_json::json!({"remaining": 42}))
                }));
            let _ = axum::serve(listener, app).await;
        });
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;

        let config = serde_json::json!({
            "language": "zh",
            "theme": "system",
            "proxy_port": 8080,
            "proxy_host": "127.0.0.1",
            "auto_switch": false,
            "platforms": [
                {
                    "id": "p-sensenova",
                    "name": "SenseNova",
                    "base_url": format!("http://127.0.0.1:{}", port),
                    "path_prefix": "sensenova",
                    "sort_order": 0,
                    "created_at": 0,
                    "base_url_overrides": []
                },
                {
                    "id": "p-glm",
                    "name": "GLM",
                    "base_url": format!("http://127.0.0.1:{}", port),
                    "path_prefix": "glm",
                    "sort_order": 1,
                    "created_at": 0,
                    "base_url_overrides": []
                }
            ]
        });
        std::fs::write(
            tmp.join("gui_config.json"),
            serde_json::to_string_pretty(&config).unwrap(),
        )
        .unwrap();

        let keys = serde_json::json!({
            "keys": [
                {
                    "id": "k-sn", "platform_id": "p-sensenova", "name": "sn",
                    "key_value": "sk-sn", "status": "active", "sort_order": 0, "created_at": 0
                },
                {
                    "id": "k-glm", "platform_id": "p-glm", "name": "glm",
                    "key_value": "sk-glm", "status": "active", "sort_order": 0, "created_at": 0
                }
            ],
            "rotation_index": {}
        });
        std::fs::write(
            tmp.join("api_keys.json"),
            serde_json::to_string_pretty(&keys).unwrap(),
        )
        .unwrap();

        // `shared-model` exists on BOTH platforms; the per-platform unique names
        // exist on exactly one.
        let models = serde_json::json!({
            "models": [
                {
                    "id": "m-sn-shared", "platform_id": "p-sensenova",
                    "model_name": "shared-model", "display_name": "Shared (SN)",
                    "per_day": 10000, "per_month": 100000,
                    "sort_order": 0, "created_at": 0,
                    "max_input_tokens": 1000000
                },
                {
                    "id": "m-glm-shared", "platform_id": "p-glm",
                    "model_name": "shared-model", "display_name": "Shared (GLM)",
                    "per_day": 10000, "per_month": 100000,
                    "sort_order": 1, "created_at": 0,
                    "max_input_tokens": 128000
                },
                {
                    "id": "m-sn-unique", "platform_id": "p-sensenova",
                    "model_name": "sn-only-model", "display_name": "SN only",
                    "per_day": 10000, "per_month": 100000,
                    "sort_order": 2, "created_at": 0,
                    "max_input_tokens": 65536
                }
            ]
        });
        std::fs::write(
            tmp.join("models.json"),
            serde_json::to_string_pretty(&models).unwrap(),
        )
        .unwrap();

        std::env::set_var("ABV_DATA_DIR", &tmp);
        invalidate_models_cache();
        (tmp, port)
    }

    /// A single shared lock: these tests mutate the process-wide
    /// `ABV_DATA_DIR`, so they must not overlap.
    fn unified_routing_lock() -> &'static tokio::sync::Mutex<()> {
        static LOCK: once_cell::sync::Lazy<tokio::sync::Mutex<()>> =
            once_cell::sync::Lazy::new(|| tokio::sync::Mutex::new(()));
        &LOCK
    }

    async fn post_json(
        path: &str,
        body: serde_json::Value,
    ) -> (u16, String) {
        let uri = axum::http::Uri::from_maybe_shared(format!("http://127.0.0.1:8080{}", path))
            .expect("valid uri");
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/json"),
        );
        let resp = proxy_handler(
            axum::http::Method::POST,
            uri,
            headers,
            axum::body::Body::from(body.to_string()),
        )
        .await;
        let status = resp.status().as_u16();
        let bytes = axum::body::to_bytes(resp.into_body(), 10 * 1024 * 1024)
            .await
            .unwrap_or_default();
        (status, String::from_utf8_lossy(&bytes).to_string())
    }

    async fn get_models(path: &str) -> (u16, serde_json::Value, String) {
        let uri = axum::http::Uri::from_maybe_shared(format!("http://127.0.0.1:8080{}", path))
            .expect("valid uri");
        let resp = proxy_handler(
            axum::http::Method::GET,
            uri,
            axum::http::HeaderMap::new(),
            axum::body::Body::empty(),
        )
        .await;
        let status = resp.status().as_u16();
        let cache = resp
            .headers()
            .get("x-cache")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let bytes = axum::body::to_bytes(resp.into_body(), 10 * 1024 * 1024)
            .await
            .unwrap_or_default();
        let text = String::from_utf8_lossy(&bytes).to_string();
        let json = serde_json::from_str(&text).unwrap_or(serde_json::json!(null));
        (status, json, cache)
    }

    const TEXT_EVENT: &str = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"hello\"}\n\n";
    const USAGE_EVENT: &str = "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":25,\"input_tokens_details\":{\"cached_tokens\":8},\"output_tokens\":5}}}\n\n";

    #[tokio::test]
    async fn stream_is_unchanged_and_recorded_once_after_completion() {
        let _guard = unified_routing_lock().lock().await;
        let (_tmp, _) = setup_unified_test_env("record").await;
        let before = crate::modules::token_stats::history(None);
        let (status, body) = post_json("/v1/responses", serde_json::json!({
            "model":"glm:shared-model", "stream":true, "input":"private prompt"
        })).await;
        assert_eq!(status, 200);
        assert_eq!(body, format!(": ping\n\n{TEXT_EVENT}{USAGE_EVENT}"));
        let after = crate::modules::token_stats::history(before.records.first().map(|r| r.id.as_str()));
        assert_eq!(after.records.len(), 1);
        assert_eq!(after.aggregate.total_tokens - before.aggregate.total_tokens, 30);
        let r = &after.records[0];
        assert_eq!(r.model, "shared-model");
        assert_eq!(r.key_id.as_deref(), Some("k-glm"));
        assert!(r.streaming && !r.interrupted);
        assert_eq!(r.cached_tokens, Some(8));
        assert!(r.first_ms.unwrap() >= 35 && r.first_ms.unwrap() <= r.duration_ms);
        let json = serde_json::to_string(r).unwrap();
        assert!(!json.contains("private prompt") && !json.contains("hello") && !json.contains("sk-glm"));
    }

    #[tokio::test]
    async fn multiple_model_paths_import_and_forward() {
        let _guard = unified_routing_lock().lock().await;
        let (_tmp, _) = setup_unified_test_env("paths").await;
        let mut cfg = crate::modules::config::load_app_config().unwrap();
        cfg.platforms[1].model_paths = vec!["/missing".into(), "/extra/v2".into()];
        crate::modules::config::save_app_config(&cfg).unwrap();
        let existing = crate::modules::model_manager::add_model(
            "p-glm".into(), "extra-model".into(), "Extra".into(),
            Some(123), None, None, None, None,
        ).unwrap();
        let models = list_upstream_models("p-glm").await.unwrap();
        assert_eq!(models.len(), 2);
        assert!(models[0].source_path.is_none());
        assert_eq!(models[1].source_path.as_deref(), Some("/extra/v2"));
        assert!(!models[1].already_imported);
        import_models("p-glm", vec!["extra-model".into()]).await.unwrap();
        let moved = resolve_model("p-glm", Some("extra-model")).unwrap();
        assert_eq!(existing.id, moved.id);
        assert_eq!(moved.per_day, 123);
        for path in ["/v1/chat/completions", "/glm/v1/chat/completions"] {
            let (status, body) = post_json(path, serde_json::json!({"model":"glm:extra-model"})).await;
            assert_eq!(status, 200, "{body}");
            let echo: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(echo["path"], "/extra/v2/chat/completions");
            assert_eq!(echo["model"], "extra-model");
        }
    }

    #[tokio::test]
    async fn usage_local_and_upstream() {
        let _guard = unified_routing_lock().lock().await;
        let (_tmp, _) = setup_unified_test_env("usage").await;
        let (status, body, _) = get_models("/usage").await;
        assert_eq!(status, 200);
        assert_eq!(body["data"].as_array().unwrap().len(), 2);
        assert!(!body.to_string().contains("sk-glm"));
        let (_, body, _) = get_models("/usage?platform=glm").await;
        assert_eq!(body["data"].as_array().unwrap().len(), 1);
        assert_eq!(body["data"][0]["platform"], "glm");
        assert!(body["data"][0]["usage"]["total_tokens"].is_number());
        assert_eq!(get_models("/usage?platform=bad").await.0, 404);
        assert!(get_upstream_usage("p-glm", "k-sn").await.is_err());
        let upstream = get_upstream_usage("p-glm", "k-glm").await.unwrap();
        assert_eq!(upstream["remaining"], 42);
    }

    /// The unified `/v1/chat/completions` route must work with a namespaced
    /// model id, and must strip the namespace before forwarding upstream.
    #[tokio::test]
    async fn test_unified_v1_chat_routes_by_model_namespace() {
        let _guard = unified_routing_lock().lock().await;
        let (_tmp, _port) = setup_unified_test_env("chat").await;

        let (status, body) = post_json(
            "/v1/chat/completions",
            serde_json::json!({
                "model": "sensenova:shared-model",
                "messages": [{"role": "user", "content": "hi"}]
            }),
        )
        .await;
        assert_eq!(status, 200, "unified request must be routed, body={}", body);
        let echoed: serde_json::Value = serde_json::from_str(&body).expect("upstream JSON");
        assert_eq!(
            echoed["model"], "shared-model",
            "the '<platform>:' namespace must be stripped before forwarding"
        );
        assert_eq!(echoed["path"], "/v1/chat/completions");
        assert_eq!(echoed["messages"][0]["content"], "hi");
    }

    /// A bare, unambiguous model name is accepted on the unified route.
    #[tokio::test]
    async fn test_unified_v1_accepts_unambiguous_bare_model() {
        let _guard = unified_routing_lock().lock().await;
        let (_tmp, _port) = setup_unified_test_env("bare").await;

        let (status, body) = post_json(
            "/v1/chat/completions",
            serde_json::json!({
                "model": "sn-only-model",
                "messages": [{"role": "user", "content": "hi"}]
            }),
        )
        .await;
        assert_eq!(status, 200, "unambiguous bare model must route, body={}", body);
        let echoed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(echoed["model"], "sn-only-model");
    }

    /// A bare model name owned by two platforms must be refused (not guessed).
    #[tokio::test]
    async fn test_unified_v1_rejects_ambiguous_bare_model() {
        let _guard = unified_routing_lock().lock().await;
        let (_tmp, _port) = setup_unified_test_env("ambig").await;

        let (status, body) = post_json(
            "/v1/chat/completions",
            serde_json::json!({
                "model": "shared-model",
                "messages": [{"role": "user", "content": "hi"}]
            }),
        )
        .await;
        assert_eq!(status, 400, "ambiguous name must be rejected, body={}", body);
        assert!(
            body.contains("sensenova") && body.contains("glm"),
            "the error must name both candidate platforms, got: {}",
            body
        );
        assert!(
            body.contains("sensenova:shared-model"),
            "the error should show the namespaced form to use, got: {}",
            body
        );
    }

    /// An unknown model on the unified route is a 404 that points at /v1/models.
    #[tokio::test]
    async fn test_unified_v1_unknown_model_is_404() {
        let _guard = unified_routing_lock().lock().await;
        let (_tmp, _port) = setup_unified_test_env("unknown").await;

        let (status, body) = post_json(
            "/v1/chat/completions",
            serde_json::json!({"model": "nope:nothing", "messages": []}),
        )
        .await;
        assert_eq!(status, 404, "unknown model must 404, body={}", body);
        assert!(body.contains("/v1/models"), "error must point at discovery, got: {}", body);
    }

    /// `/v1/models` advertises `<platform>:<model>` ids for EVERY platform, and
    /// keeps the bare name in a separate field.
    #[tokio::test]
    async fn test_models_endpoint_namespaces_ids_across_platforms() {
        let _guard = unified_routing_lock().lock().await;
        let (_tmp, _port) = setup_unified_test_env("models").await;

        let (status, json, _cache) = get_models("/v1/models").await;
        assert_eq!(status, 200);
        let data = json["data"].as_array().expect("data array");
        assert_eq!(data.len(), 3, "all three models must be listed, got {:?}", data);

        let ids: Vec<&str> = data.iter().filter_map(|m| m["id"].as_str()).collect();
        assert!(ids.contains(&"sensenova:shared-model"), "ids: {:?}", ids);
        assert!(ids.contains(&"glm:shared-model"), "ids: {:?}", ids);
        assert!(ids.contains(&"sensenova:sn-only-model"), "ids: {:?}", ids);
        assert!(
            !ids.contains(&"shared-model"),
            "a bare id must never be advertised, ids: {:?}",
            ids
        );

        // The raw name stays available and `owned_by` is usable (not a UUID).
        let sn_shared = data
            .iter()
            .find(|m| m["id"] == "sensenova:shared-model")
            .expect("sensenova:shared-model present");
        assert_eq!(sn_shared["model"], "shared-model");
        assert_eq!(sn_shared["owned_by"], "sensenova");
        assert_eq!(sn_shared["max_input_tokens"], 1000000);
    }

    /// The legacy `/<platform>/v1/models` path still returns only that
    /// platform's models (backwards compatibility).
    #[tokio::test]
    async fn test_platform_scoped_models_endpoint_still_works() {
        let _guard = unified_routing_lock().lock().await;
        let (_tmp, _port) = setup_unified_test_env("scoped").await;

        let (status, json, _cache) = get_models("/glm/v1/models").await;
        assert_eq!(status, 200);
        let data = json["data"].as_array().expect("data array");
        assert_eq!(data.len(), 1, "only GLM's model, got {:?}", data);
        assert_eq!(data[0]["id"], "glm:shared-model");
    }

    /// The legacy prefixed chat path must still work with a BARE model name.
    #[tokio::test]
    async fn test_prefixed_path_still_accepts_bare_model() {
        let _guard = unified_routing_lock().lock().await;
        let (_tmp, _port) = setup_unified_test_env("prefix").await;

        let (status, body) = post_json(
            "/glm/v1/chat/completions",
            serde_json::json!({
                "model": "shared-model",
                "messages": [{"role": "user", "content": "hi"}]
            }),
        )
        .await;
        assert_eq!(status, 200, "prefixed path must keep working, body={}", body);
        let echoed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(echoed["model"], "shared-model");
    }

    /// A namespaced id on the prefixed path is accepted when it agrees, and
    /// rejected when it contradicts the path (rather than silently rerouting).
    #[tokio::test]
    async fn test_prefixed_path_namespace_agreement() {
        let _guard = unified_routing_lock().lock().await;
        let (_tmp, _port) = setup_unified_test_env("agree").await;

        // Agrees → forwarded with the namespace stripped.
        let (status, body) = post_json(
            "/glm/v1/chat/completions",
            serde_json::json!({
                "model": "glm:shared-model",
                "messages": [{"role": "user", "content": "hi"}]
            }),
        )
        .await;
        assert_eq!(status, 200, "agreeing namespace must work, body={}", body);
        let echoed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(echoed["model"], "shared-model");

        // Contradicts → 400, and the message names both.
        let (status, body) = post_json(
            "/glm/v1/chat/completions",
            serde_json::json!({
                "model": "sensenova:shared-model",
                "messages": [{"role": "user", "content": "hi"}]
            }),
        )
        .await;
        assert_eq!(status, 400, "contradicting namespace must be refused, body={}", body);
        assert!(body.contains("sensenova") && body.contains("glm"), "got: {}", body);
    }

    /// The model list cache must be served on the second call, and invalidated
    /// when the advertised set changes.
    #[tokio::test]
    async fn test_models_cache_hit_and_invalidation() {
        let _guard = unified_routing_lock().lock().await;
        let (_tmp, _port) = setup_unified_test_env("cache").await;

        let (_, first, cache1) = get_models("/v1/models").await;
        assert_eq!(cache1, "MISS", "first call must populate the cache");

        let (_, second, cache2) = get_models("/v1/models").await;
        assert_eq!(cache2, "HIT", "second call must be served from the cache");
        assert_eq!(first, second, "cached payload must equal the computed one");

        // Adding a model must invalidate immediately, not after the 60s TTL.
        crate::modules::model_manager::add_model(
            "p-glm".to_string(),
            "brand-new-model".to_string(),
            "Brand New".to_string(),
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        invalidate_models_cache();

        let (_, third, cache3) = get_models("/v1/models").await;
        assert_eq!(cache3, "MISS", "invalidated cache must recompute");
        let ids: Vec<&str> = third["data"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m["id"].as_str())
            .collect();
        assert!(
            ids.contains(&"glm:brand-new-model"),
            "the new model must appear as a namespaced id, ids: {:?}",
            ids
        );
    }

    /// A path whose first segment is neither a platform nor a version must 404
    /// with guidance, instead of silently using the first platform.
    #[tokio::test]
    async fn test_unknown_prefix_is_refused_not_guessed() {
        let _guard = unified_routing_lock().lock().await;
        let (_tmp, _port) = setup_unified_test_env("noprefix").await;

        let (status, body) = post_json(
            "/definitely-not-a-platform/v1/chat/completions",
            serde_json::json!({"model": "shared-model", "messages": []}),
        )
        .await;
        assert_eq!(status, 404, "unknown prefix must be refused, body={}", body);
        assert!(body.contains("/v1/models"), "error must point at discovery, got: {}", body);
    }

    /// Full-stack check: the router that `create_router()` builds must serve a
    /// unified `/v1` request over real HTTP (not just an in-process handler
    /// call). Verifies the route glob `/*path` plus axum's body handling, and
    /// that a client-visible `x-cache` header appears on `/v1/models`.
    #[tokio::test]
    async fn test_unified_entry_over_real_http() {
        let _guard = unified_routing_lock().lock().await;
        let (_tmp, _port) = setup_unified_test_env("http").await;

        // Bind the REAL production router on an ephemeral port.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        let app = create_router();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;

        let client = PROXY_CLIENT.read().unwrap_or_else(|e| e.into_inner()).clone();
        let base = format!("http://{}", proxy_addr);

        // 1. Model discovery lists namespaced ids for every platform.
        let resp = client
            .get(format!("{}/v1/models", base))
            .send()
            .await
            .expect("GET /v1/models must connect");
        assert_eq!(resp.status(), 200);
        assert_eq!(
            resp.headers().get("x-cache").and_then(|v| v.to_str().ok()),
            Some("MISS"),
            "the models endpoint must advertise its cache state"
        );
        let body: serde_json::Value = resp.json().await.expect("JSON body");
        let ids: Vec<&str> = body["data"]
            .as_array()
            .expect("data array")
            .iter()
            .filter_map(|m| m["id"].as_str())
            .collect();
        assert!(ids.contains(&"sensenova:shared-model"), "ids: {:?}", ids);
        assert!(ids.contains(&"glm:shared-model"), "ids: {:?}", ids);

        // 2. Unified chat: the model namespace selects the platform end to end.
        let resp = client
            .post(format!("{}/v1/chat/completions", base))
            .header("content-type", "application/json")
            .body(r#"{"model":"glm:shared-model","messages":[{"role":"user","content":"ping"}]}"#)
            .send()
            .await
            .expect("POST /v1/chat/completions must connect");
        assert_eq!(resp.status(), 200);
        let echoed: serde_json::Value = resp.json().await.expect("JSON body");
        assert_eq!(
            echoed["model"], "shared-model",
            "the namespace must be stripped before the upstream sees the body"
        );
        assert_eq!(echoed["messages"][0]["content"], "ping");

        // 3. A bare ambiguous name is refused over HTTP too (400, not 500).
        let resp = client
            .post(format!("{}/v1/chat/completions", base))
            .header("content-type", "application/json")
            .body(r#"{"model":"shared-model","messages":[]}"#)
            .send()
            .await
            .expect("ambiguous request must still get a response");
        assert_eq!(resp.status(), 400);
        let text = resp.text().await.unwrap_or_default();
        assert!(
            text.contains("sensenova:shared-model") && text.contains("glm:shared-model"),
            "the error must list both concrete ids to use, got: {}",
            text
        );

        // 4. Legacy prefixed path keeps working over HTTP.
        let resp = client
            .post(format!("{}/sensenova/v1/chat/completions", base))
            .header("content-type", "application/json")
            .body(r#"{"model":"sn-only-model","messages":[]}"#)
            .send()
            .await
            .expect("legacy path must connect");
        assert_eq!(resp.status(), 200, "legacy /<prefix>/v1 must keep working");
    }
}
