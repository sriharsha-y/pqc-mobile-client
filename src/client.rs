use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reqwest::header::{HeaderName, HeaderValue};
use reqwest::redirect::Policy;
use tokio::sync::Semaphore;

use crate::config::{DnsResolver, PqcConfig, RedirectPolicy};
use crate::error::PqcError;
use crate::tls::build_tls_config;
use crate::types::{BodyProvider, HttpMethod, HttpRequest};
use bytes::Bytes;
use futures_core::Stream;
use std::future::Future;
use std::pin::Pin;
use std::task::Poll;
use tokio::sync::OwnedSemaphorePermit;

/// Sized for cell handover: absorbs one SYN retry, still fails fast.
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Plain = bare reqwest client (default). Cached = RFC 9111 middleware wrap
/// (only when `cache` feature + `enable_cache` are on). TLS/PQC/pinning are
/// identical either way.
enum HttpBackend {
    Plain(reqwest::Client),
    #[cfg(feature = "cache")]
    Cached(reqwest_middleware::ClientWithMiddleware),
}

/// Per-host concurrency gate. The map grows on first contact with a new
/// host and lives for the client's lifetime. The `Mutex` is only held to
/// look up or insert a per-host `Semaphore` — `acquire_owned` is awaited
/// outside the lock so no `.await` happens across the critical section.
struct PerHostInflight {
    cap: u32,
    map: Mutex<HashMap<String, Arc<Semaphore>>>,
}

/// The HTTPS client exposed to Kotlin / Swift via UniFFI.
///
/// Holds a single client with PQC TLS configured. Construct once per process
/// (it owns the connection pool); calling `request` is cheap.
#[derive(uniffi::Object)]
pub struct PqcHttpClient {
    inner: HttpBackend,
    default_timeout: Option<Duration>,
    /// Global in-flight cap (OkHttp `Dispatcher.maxRequests` parity).
    /// `None` when the consumer disabled the global gate.
    global_inflight: Option<Arc<Semaphore>>,
    /// Per-host in-flight cap (OkHttp `Dispatcher.maxRequestsPerHost`
    /// parity). `None` when the consumer disabled the per-host gate.
    per_host_inflight: Option<PerHostInflight>,
    // Held alongside the middleware's copy so clear_cache / cache_size_bytes
    // reach the same store. None when caching is off.
    #[cfg(feature = "cache")]
    cache_manager: Option<crate::cache::PqcStreamingCacheManager>,
    /// The TLS session store, which records each handshake's key-exchange
    /// group for `PqcResponse` (see `tls::KxRecorder`).
    kx_recorder: Arc<crate::tls::KxRecorder>,
    /// `PqcConfig.require_post_quantum`: turns a refused handshake into
    /// `PqUnavailable` (see `is_pq_refusal`).
    pq_required: bool,
}

#[uniffi::export]
impl PqcHttpClient {
    /// Returns `PqcError` (not panic) so consumers surface bad config —
    /// e.g. malformed base64 in pinned_domains — as a typed error.
    #[uniffi::constructor]
    pub fn new(config: PqcConfig) -> Result<Self, PqcError> {
        let kx_recorder = Arc::new(crate::tls::KxRecorder::default());
        let tls = build_tls_config(&config, kx_recorder.clone())?;

        let mut builder = reqwest::Client::builder()
            .use_preconfigured_tls(tls)
            .cookie_store(config.enable_cookies)
            // Attaches reqwest's TlsInfo (negotiated TLS version) to each
            // response; see PqcResponse::tls_version.
            .tls_info(true)
            .gzip(true)
            .brotli(true)
            // Reuse idle connections so a burst doesn't pay a PQ TLS 1.3
            // handshake per call. 5 min idle window matches OkHttp's
            // ConnectionPool (keepAliveDuration = 5 minutes); reqwest's own
            // default is 90s, URLSession is system-managed. The hybrid
            // X25519MLKEM768 handshake adds ~2.2 KB of keyshare on top of
            // a classical TLS 1.3 handshake, so making reuse worthwhile is
            // more battery-relevant for us than for a classical client.
            // Dead-idle-socket risk on cell↔wifi handover is handled by
            // hyper refusing connections it knows are broken plus the
            // HTTP/2 keep-alive PING wired below.
            .pool_idle_timeout(Duration::from_secs(300))
            // Cap idle sockets per host to match OkHttp's ConnectionPool
            // (maxIdleConnections = 5). reqwest defaults to usize::MAX, which
            // on HTTP/1.1 lets a burst leave hundreds of idle sockets — each
            // having paid a full PQ handshake — sitting in the pool. iOS
            // URLSession caps in-flight per host at 6; the parity number is 5.
            .pool_max_idle_per_host(5)
            // Dead-peer detection: HTTP/2 keep-alive PING ONLY while streams
            // are open, never on an idle pooled connection. Crucial for
            // cellular battery — sending SO_KEEPALIVE probes on an otherwise
            // idle socket wakes the modem and prevents it from dropping to
            // IDLE (the LTE RRC inactivity timer is 10–60s on most networks,
            // typically 20s, and SO_KEEPALIVE resets it on every probe).
            // OkHttp and URLSession both leave SO_KEEPALIVE OFF for the same
            // reason; Go fixed the same battery bug (see golang/go#48622).
            //
            // 60s interval / 20s timeout: a stuck h2 connection fails after
            // ~80s instead of hanging for the full request timeout.
            .http2_keep_alive_interval(Duration::from_secs(60))
            .http2_keep_alive_timeout(Duration::from_secs(20))
            .http2_keep_alive_while_idle(false);

        builder = builder.connect_timeout(
            config
                .connect_timeout_ms
                .map(Duration::from_millis)
                .unwrap_or(DEFAULT_CONNECT_TIMEOUT),
        );

        if let Some(timeout_ms) = config.default_timeout_ms {
            builder = builder.timeout(Duration::from_millis(timeout_ms));
        }

        // Per-read idle timeout — reqwest resets the timer after every
        // successful read, so this kills a stalled stream without burning
        // the total request budget. Mirrors OkHttp's readTimeout.
        if let Some(t) = config.read_idle_timeout_ms {
            builder = builder.read_timeout(Duration::from_millis(t));
        }

        if let Some(ref ua) = config.user_agent {
            builder = builder.user_agent(ua.clone());
        }

        // DNS resolver — opt-in hickory for Happy Eyeballs (v4/v6 race);
        // System (getaddrinfo) otherwise.
        //
        // Set EXPLICITLY in both directions: reqwest turns hickory ON by
        // default whenever its `hickory-dns` feature is compiled in (which it
        // always is here, so the runtime toggle is real). Only ever calling
        // `hickory_dns(true)` therefore made hickory the de-facto default
        // (v0.10.0 to v0.12.0), which bypasses Android Private DNS and, on an
        // app without ACCESS_NETWORK_STATE, falls back to Google Public DNS.
        builder = builder.hickory_dns(matches!(config.dns_resolver, Some(DnsResolver::Hickory)));

        // Optional debug proxy so tools like Charles/Burp can see Rust-stack
        // traffic. reqwest coerces a bare host:port to http://; only an
        // unparseable value errors. MITM still needs the CA OS-trusted +
        // pinning off — see PqcConfig::proxy_url.
        //
        // Without one, connect directly. reqwest otherwise falls back to its
        // "system" proxy, which (the `system-proxy` feature being off) means
        // the HTTP_PROXY / HTTPS_PROXY / ALL_PROXY env vars: process-wide
        // state any linked SDK can set, and which would route every request
        // through a host the app never configured. `proxy()` already turns
        // that fallback off, so only the `None` arm needs `no_proxy()`.
        builder = match config.proxy_url {
            Some(ref proxy) => {
                builder.proxy(reqwest::Proxy::all(proxy).map_err(|_| PqcError::InvalidRequest)?)
            }
            None => builder.no_proxy(),
        };

        // No Referer on redirects. reqwest adds one by default, holding the
        // full previous URL (query string included) even when the redirect
        // goes to another origin, so a token in a query parameter would leak
        // to the redirect target. OkHttp never adds a Referer; an API client
        // has no use for one.
        builder = builder.referer(false);

        // HTTPS only, for requests AND redirects: reqwest rejects an
        // `http://` request URL, and refuses to follow any redirect to a
        // non-https URL whatever the redirect policy (so `Limited` can't
        // downgrade to cleartext either). A plain-HTTP hop would carry no PQ
        // protection, no pinning and no authentication. Only the request URL
        // is checked, so an `http://` proxy_url still works (HTTPS goes
        // through it via CONNECT). Both cases surface as InvalidRequest; see
        // `map_reqwest_err`.
        builder = builder.https_only(true);

        builder = builder.redirect(match config.redirect_policy {
            RedirectPolicy::NoRedirects {} => Policy::none(),
            RedirectPolicy::SameOriginOnly {} => Policy::custom(|attempt| {
                // attempt.url() = destination; attempt.previous() = chain.
                // First entry is the original request URL.
                let previous = attempt.previous().first();
                let same_origin = match previous {
                    Some(prev) => {
                        attempt.url().scheme() == prev.scheme()
                            && attempt.url().host_str() == prev.host_str()
                            && attempt.url().port_or_known_default() == prev.port_or_known_default()
                    }
                    None => true,
                };
                if !same_origin {
                    attempt.stop()
                } else if attempt.previous().len() < 10 {
                    attempt.follow()
                } else {
                    attempt.error("too many redirects")
                }
            }),
            RedirectPolicy::Limited { max } => Policy::limited(max.into()),
        });

        // Build failures here are residual wiring errors (DNS/proxy init);
        // TLS was already validated above. Map to InvalidRequest per the
        // constructor doc.
        let client = builder.build().map_err(|_| PqcError::InvalidRequest)?;

        let default_timeout = config.default_timeout_ms.map(Duration::from_millis);

        let global_inflight = config
            .max_inflight_total
            .map(|n| Arc::new(Semaphore::new(n as usize)));
        let per_host_inflight = config.max_inflight_per_host.map(|n| PerHostInflight {
            cap: n,
            map: Mutex::new(HashMap::new()),
        });

        #[cfg(feature = "cache")]
        {
            // `enable_cache` builds the cache layer; a missing tier (e.g.
            // Android with no `cache_dir`) logs and falls back to no caching
            // rather than failing the constructor.
            let cache_manager = if config.enable_cache {
                let m = crate::cache::PqcStreamingCacheManager::new(&config);
                if m.is_none() {
                    log::warn!(
                        "pqc cache: enable_cache=true but no usable tier \
                         (set cache_dir for a persistent cache); caching disabled"
                    );
                }
                m
            } else {
                None
            };
            let inner = match &cache_manager {
                Some(m) => {
                    HttpBackend::Cached(crate::cache::build_cached_client(client, m.clone()))
                }
                None => HttpBackend::Plain(client),
            };
            // Tail of the function when `cache` is compiled in (the
            // `cfg(not)` block below is stripped away).
            Ok(Self {
                inner,
                default_timeout,
                global_inflight,
                per_host_inflight,
                cache_manager,
                kx_recorder,
                pq_required: config.require_post_quantum,
            })
        }

        #[cfg(not(feature = "cache"))]
        {
            // Fail loud: asking for caching in a build that didn't compile it
            // in is a misconfiguration, not a silent no-op.
            if config.enable_cache {
                return Err(PqcError::InvalidRequest);
            }
            Ok(Self {
                inner: HttpBackend::Plain(client),
                default_timeout,
                global_inflight,
                per_host_inflight,
                kx_recorder,
                pq_required: config.require_post_quantum,
            })
        }
    }
}

impl PqcHttpClient {
    /// The key exchange behind a response: its group name and whether that
    /// group is post-quantum. Both `None` when no connection was used (cache
    /// hit). TLS 1.2 is never PQ here (the group isn't recorded for it);
    /// for TLS 1.3 the group is the latest handshake with the final URL's
    /// host, from the session store.
    fn key_exchange_of(
        &self,
        tls_version: Option<&'static str>,
        final_url: &str,
    ) -> (Option<String>, Option<bool>) {
        match tls_version {
            None => (None, None),
            Some(TLS_1_3) => {
                let group = reqwest::Url::parse(final_url)
                    .ok()
                    .and_then(|u| u.host_str().map(str::to_owned))
                    .and_then(|host| self.kx_recorder.group_for(&host));
                match group {
                    Some(g) => (
                        Some(crate::tls::group_name(g)),
                        Some(crate::tls::is_pq_group(g)),
                    ),
                    None => (None, None),
                }
            }
            Some(_) => (None, Some(false)),
        }
    }
}

const TLS_1_3: &str = "TLSv1.3";

/// The negotiated TLS version from reqwest's `TlsInfo` (present because the
/// client enables `tls_info`), as `"TLSv1.3"` / `"TLSv1.2"`.
pub(crate) fn tls_version_of(resp: &reqwest::Response) -> Option<&'static str> {
    use reqwest::tls::Version;
    let version = resp
        .extensions()
        .get::<reqwest::tls::TlsInfo>()?
        .version()?;
    if version == Version::TLS_1_3 {
        Some(TLS_1_3)
    } else if version == Version::TLS_1_2 {
        Some("TLSv1.2")
    } else {
        None
    }
}

/// The handshake failures that, under `require_post_quantum`, mean the
/// server can't agree a PQ key exchange over TLS 1.3:
/// - a `handshake_failure` alert: the server found no group in common (what
///   a classical-only TLS 1.3 server sends; verified against github.com);
/// - `insufficient_security` / `protocol_version` alerts, the other answers
///   RFC 8446 allows for "nothing acceptable";
/// - the server choosing TLS 1.2, which strict mode doesn't offer.
///
/// A connection reset before any alert stays `Network`: it can't be told
/// apart from a network fault.
pub(crate) fn is_pq_refusal(e: &reqwest::Error) -> bool {
    use rustls::{AlertDescription as A, Error as R, PeerIncompatible as P};
    error_chain(e).any(|cause| {
        matches!(
            as_rustls_error(cause),
            Some(
                R::AlertReceived(
                    A::HandshakeFailure | A::InsufficientSecurity | A::ProtocolVersion
                ) | R::PeerIncompatible(P::ServerTlsVersionIsDisabledByOurConfig)
            )
        )
    })
}

/// `cause` as a `rustls::Error`, also looking inside `io::Error`s. hyper
/// surfaces a handshake failure as `io::Error(Other, io::Error(InvalidData,
/// rustls::Error))`, and `io::Error::source()` skips its payload (it returns
/// the payload's own source), so a plain `source()` walk never reaches the
/// rustls error. Unwrap the payloads instead, a bounded number of layers.
fn as_rustls_error<'a>(cause: &'a (dyn std::error::Error + 'static)) -> Option<&'a rustls::Error> {
    let mut current = cause;
    for _ in 0..4 {
        if let Some(rustls_err) = current.downcast_ref::<rustls::Error>() {
            return Some(rustls_err);
        }
        current = current.downcast_ref::<std::io::Error>()?.get_ref()?;
    }
    None
}

/// `e` and its `source()` chain.
fn error_chain<'a>(
    e: &'a reqwest::Error,
) -> impl Iterator<Item = &'a (dyn std::error::Error + 'static)> {
    std::iter::successors(Some(e as &(dyn std::error::Error + 'static)), |err| {
        err.source()
    })
}

// `async_runtime = "tokio"` makes UniFFI drive these exports on a real tokio
// runtime; without it reqwest/hyper panic ("there is no reactor running")
// when called through the FFI bridge (tests mask it via #[tokio::test]).
#[uniffi::export(async_runtime = "tokio")]
impl PqcHttpClient {
    pub async fn request(&self, req: HttpRequest) -> Result<Arc<PqcResponse>, PqcError> {
        // Concurrency gates — acquired before cache lookup OR network send,
        // and held until this function returns (after the body is fully
        // consumed). Cache hits count too, matching OkHttp's Dispatcher,
        // because OkHttp counts Calls, not network sockets.
        //
        // Global first, then per-host: a request "in flight" includes time
        // queued waiting for the per-host gate. Acquisition is `.await` —
        // queued requests park, never spin.
        let _global_permit = match &self.global_inflight {
            Some(s) => Some(
                s.clone()
                    .acquire_owned()
                    .await
                    .map_err(|_| PqcError::Network)?,
            ),
            None => None,
        };
        let _host_permit = match &self.per_host_inflight {
            Some(ph) => {
                // Host key matches OkHttp: URL host only (no port, no scheme).
                // A parse failure here would also fail in reqwest below, but
                // we surface it now so the permit isn't held while we discover
                // the URL is invalid.
                let host = reqwest::Url::parse(&req.url)
                    .map_err(|_| PqcError::InvalidRequest)?
                    .host_str()
                    .unwrap_or_default()
                    .to_owned();
                let sem = {
                    let mut m = ph.map.lock().expect("per-host inflight map poisoned");
                    m.entry(host)
                        .or_insert_with(|| Arc::new(Semaphore::new(ph.cap as usize)))
                        .clone()
                };
                Some(sem.acquire_owned().await.map_err(|_| PqcError::Network)?)
            }
            None => None,
        };

        let method = match req.method {
            HttpMethod::Get => reqwest::Method::GET,
            HttpMethod::Post => reqwest::Method::POST,
            HttpMethod::Put => reqwest::Method::PUT,
            HttpMethod::Delete => reqwest::Method::DELETE,
            HttpMethod::Patch => reqwest::Method::PATCH,
            HttpMethod::Head => reqwest::Method::HEAD,
            HttpMethod::Options => reqwest::Method::OPTIONS,
        };

        let timeout_ms = req
            .timeout_ms
            .or(self.default_timeout.map(|d| d.as_millis() as u64));
        let body = req.body;
        let body_stream = req.body_stream.clone();
        let body_stream_length = req.body_stream_length;

        // Mutually exclusive: caller must pick exactly one (or neither).
        // Mixing them would silently drop the stream — fail loud instead.
        if body.is_some() && body_stream.is_some() {
            return Err(PqcError::InvalidRequest);
        }

        // The two backends share the same header/body/timeout surface but
        // have distinct RequestBuilder types, so a macro fills both without
        // drift.
        macro_rules! build_request {
            ($rb:expr) => {{
                let mut b = $rb;
                for (k, values) in &req.headers {
                    let name =
                        HeaderName::try_from(k.as_str()).map_err(|_| PqcError::InvalidRequest)?;
                    for v in values {
                        let value = HeaderValue::try_from(v.as_str())
                            .map_err(|_| PqcError::InvalidRequest)?;
                        b = b.header(name.clone(), value);
                    }
                }
                if let Some(body) = body {
                    b = b.body(body);
                } else if let Some(provider) = body_stream.clone() {
                    // Streaming upload: pull chunks via `BodyProvider`
                    // and feed them to reqwest::Body::wrap_stream. Each
                    // foreign call runs on `spawn_blocking` so the FFI
                    // (potentially blocking) read doesn't park a tokio
                    // worker.
                    let s = body_provider_stream(provider);
                    let reqwest_body = reqwest::Body::wrap_stream(s);
                    b = b.body(reqwest_body);
                    if let Some(len) = body_stream_length {
                        // Known length → Content-Length header, no
                        // chunked encoding. Matches URLSession with
                        // httpBodyStream when the consumer sets a
                        // length, and OkHttp's contentLength() != -1.
                        b = b.header("content-length", len.to_string());
                    }
                }
                if let Some(t) = timeout_ms {
                    b = b.timeout(Duration::from_millis(t));
                }
                b
            }};
        }

        // Each arm yields the response plus the post-redirect URL it came
        // from. `resp.url()` is only trustworthy on the Plain path — the cache
        // layer loses it (see `cache::capture_response_url`), so the cached
        // arm reads the middleware-filled slot, falling back to the request
        // URL on a cache hit (no redirect re-resolution happens there).
        //
        // The TLS version comes along the same way (None on a cache hit,
        // where no connection was used).
        let (resp, final_url, tls_version) = match &self.inner {
            HttpBackend::Plain(c) => {
                let resp = build_request!(c.request(method, &req.url))
                    .send()
                    .await
                    .map_err(|e| {
                        if self.pq_required && is_pq_refusal(&e) {
                            log_failure_chain(|| error_chain(&e));
                            PqcError::PqUnavailable
                        } else {
                            map_reqwest_err(&e)
                        }
                    })?;
                let final_url = resp.url().to_string();
                let tls_version = tls_version_of(&resp);
                (resp, final_url, tls_version)
            }
            #[cfg(feature = "cache")]
            HttpBackend::Cached(c) => {
                let slot = crate::cache::RequestSlot::new();
                let resp = build_request!(c.request(method, &req.url).with_extension(slot.clone()))
                    .send()
                    .await
                    // Prefer the classification made below the cache layer,
                    // where the error was still typed (see RequestSlot).
                    .map_err(|e| {
                        slot.take_error(self.pq_required)
                            .unwrap_or_else(|| map_middleware_err(e))
                    })?;
                let tls_version = slot.take_tls_version();
                let final_url = slot.take_url().unwrap_or_else(|| req.url.clone());
                (resp, final_url, tls_version)
            }
        };

        let (key_exchange_group, post_quantum) = self.key_exchange_of(tls_version, &final_url);

        let status = resp.status().as_u16();
        // Map to the ALPN id the API documents ("h2", "http/1.1"); the
        // Version Debug string ("HTTP/2.0") would break consumer equality.
        let negotiated_protocol = match resp.version() {
            reqwest::Version::HTTP_09 => "http/0.9".to_string(),
            reqwest::Version::HTTP_10 => "http/1.0".to_string(),
            reqwest::Version::HTTP_11 => "http/1.1".to_string(),
            reqwest::Version::HTTP_2 => "h2".to_string(),
            reqwest::Version::HTTP_3 => "h3".to_string(),
            other => format!("{:?}", other),
        };

        let mut headers: HashMap<String, Vec<String>> = HashMap::new();
        for (k, v) in resp.headers() {
            // Non-UTF8 header bytes (legacy Latin-1 Set-Cookie, RFC 2231
            // filenames) make to_str() fail; lossy-decode so the value
            // round-trips visibly instead of silently dropping.
            let s = match v.to_str() {
                Ok(s) => s.to_string(),
                Err(_) => String::from_utf8_lossy(v.as_bytes()).into_owned(),
            };
            headers.entry(k.as_str().to_string()).or_default().push(s);
        }

        // Return a PqcResponse handle. The body is NOT drained here —
        // consumers pull via async `read_chunk()` / `bytes()`. Permits
        // release on `cancel()` (eager) or Drop (fallback), matching
        // OkHttp's "in-flight until response.close()" lifecycle.
        Ok(Arc::new(PqcResponse {
            status,
            final_url,
            headers,
            negotiated_protocol,
            tls_version: tls_version.map(str::to_owned),
            key_exchange_group,
            post_quantum,
            cancelled: AtomicBool::new(false),
            body: tokio::sync::Mutex::new(Some(resp)),
            permits: Mutex::new(Some((_global_permit, _host_permit))),
        }))
    }

    /// Clear all cached responses. Best-effort and non-throwing, mirroring
    /// `URLCache.removeAllCachedResponses` / OkHttp `Cache.evictAll`. Also the
    /// recommended logout / session-end hook so cached responses don't outlive
    /// a session. A no-op when caching is disabled or the `cache` feature was
    /// not compiled in.
    pub async fn clear_cache(&self) {
        #[cfg(feature = "cache")]
        if let Some(m) = &self.cache_manager {
            m.clear().await;
        }
    }

    /// Total bytes in the on-disk cache, for a "Clear cache (X MB)"
    /// affordance. Returns `0` when caching is disabled or absent.
    pub async fn cache_size_bytes(&self) -> u64 {
        #[cfg(feature = "cache")]
        if let Some(m) = &self.cache_manager {
            return m.size().await;
        }
        0
    }
}

/// Streaming HTTP response handle. Returned by [`PqcHttpClient::request`]
/// as soon as the response head (status, headers) has been received —
/// the body is pulled on demand via [`PqcResponse::read_chunk`] or
/// drained whole via [`PqcResponse::bytes`].
///
/// Matches the streaming default of OkHttp's `ResponseBody` and
/// URLSession's `URLSession.bytes(for:)`. The buffered convenience
/// (`bytes()`) mirrors `body.bytes()` / `data(for:)`.
///
/// # Concurrency
///
/// `&self` methods can be called concurrently; an internal async mutex
/// serializes body reads. Only one reader at a time makes progress
/// (chunks have to come out in order), but headers/status are pre-
/// captured so those getters never block.
///
/// # Lifecycle
///
/// The connection and the inflight semaphore permits live inside
/// this object. Reading the body to the end (`read_chunk` returning
/// `None`, or `bytes` returning), a body error, or `cancel()` releases
/// the permits immediately — a foreign wrapper that outlives the body
/// (Android Kotlin Cleaner) does NOT stall the gates; `Drop` is the
/// fallback for a response abandoned before its body was read.
///
/// # Cancellation note
///
/// UniFFI 0.29 does not propagate foreign-runtime cancellation
/// (Swift `Task.cancel()`, Kotlin coroutine cancel) into Rust
/// (mozilla/uniffi-rs#2771). Consumers who want to abort an in-flight
/// body read must call [`PqcResponse::cancel`] explicitly — it's
/// synchronous, so iOS `URLProtocol.stopLoading` and OkHttp
/// `Source.close()` can call it without `Task { … }` or `runBlocking`.
#[derive(uniffi::Object)]
pub struct PqcResponse {
    status: u16,
    headers: HashMap<String, Vec<String>>,
    final_url: String,
    negotiated_protocol: String,
    tls_version: Option<String>,
    key_exchange_group: Option<String>,
    post_quantum: Option<bool>,
    /// Set by `cancel()`. Read by `read_chunk` / `bytes` before AND
    /// after the chunk await so a cancel that races a mid-flight read
    /// is observed at the next await point: the in-flight chunk
    /// completes (reqwest::Response::chunk isn't externally
    /// cancellable), then the response is dropped and `Ok(None)` /
    /// empty bytes returned. Modeled on OkHttp's `Call.cancel()`,
    /// which also doesn't synchronously interrupt a mid-read socket
    /// (square/okhttp#3680).
    cancelled: AtomicBool,
    /// The live response. Wrapped in `tokio::sync::Mutex` so multiple
    /// `&self` callers serialize on body reads (UniFFI Object methods
    /// must take `&self`). `Option` so consume-style operations
    /// (`bytes`, `cancel`) can `take()` it.
    body: tokio::sync::Mutex<Option<reqwest::Response>>,
    /// Inflight semaphore permits, wrapped so `cancel()` (`&self`)
    /// can `take()` them — without this they only released on `Drop`,
    /// which the Android Kotlin Cleaner runs GC-paced. Sync mutex
    /// because `cancel()` is sync and permit release does no I/O.
    permits: Mutex<Option<(Option<OwnedSemaphorePermit>, Option<OwnedSemaphorePermit>)>>,
}

// Manual Debug: `body` holds `reqwest::Response` (not Debug).
impl std::fmt::Debug for PqcResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PqcResponse")
            .field("status", &self.status)
            .field("final_url", &self.final_url)
            .field("negotiated_protocol", &self.negotiated_protocol)
            .field("headers_len", &self.headers.len())
            .field(
                "body_consumed",
                &self.body.try_lock().map(|g| g.is_none()).ok(),
            )
            .finish()
    }
}

#[uniffi::export]
impl PqcResponse {
    /// HTTP status code (e.g. 200, 404, 503).
    pub fn status(&self) -> u16 {
        self.status
    }

    /// Response headers. Multi-valued headers (`Set-Cookie`, `Vary`,
    /// `Link`) appear with all values intact — never collapsed.
    pub fn headers(&self) -> HashMap<String, Vec<String>> {
        self.headers.clone()
    }

    /// The URL the body actually came from, after any followed
    /// redirects. Equals the request URL when no redirect occurred.
    /// Lets callers detect a redirect they refused (see
    /// `RedirectPolicy`) — mirrors OkHttp `Response.request().url()`
    /// and `URLResponse.url`.
    pub fn final_url(&self) -> String {
        self.final_url.clone()
    }

    /// The negotiated ALPN protocol (`"h2"`, `"http/1.1"`, etc.).
    /// Useful for logging / observability; the consumer never has to
    /// branch on this.
    pub fn negotiated_protocol(&self) -> String {
        self.negotiated_protocol.clone()
    }

    /// The TLS version of the connection this response came over:
    /// `"TLSv1.3"` or `"TLSv1.2"`. `None` for a response served from the
    /// cache.
    pub fn tls_version(&self) -> Option<String> {
        self.tls_version.clone()
    }

    /// The key exchange the TLS handshake used, by IANA name, e.g.
    /// `"X25519MLKEM768"` (post-quantum hybrid) or `"x25519"` (classical).
    /// `None` for a cache hit, and for TLS 1.2, where it isn't recorded.
    /// It is the group of the latest handshake with this response's host,
    /// which is this connection's except when several connections to the
    /// same host negotiated differently.
    pub fn key_exchange_group(&self) -> Option<String> {
        self.key_exchange_group.clone()
    }

    /// Whether the connection used a post-quantum key exchange: `Some(true)`
    /// for a PQ group, `Some(false)` for a classical one or TLS 1.2, `None`
    /// when unknown (cache hit). With `require_post_quantum` this is always
    /// `Some(true)` or `None`.
    pub fn is_post_quantum(&self) -> Option<bool> {
        self.post_quantum
    }

    /// Abort the body stream and release the underlying connection.
    /// Idempotent — a second call is a no-op. Synchronous so iOS
    /// `URLProtocol.stopLoading` and OkHttp `Source.close()` can call
    /// it directly, without wrapping in `Task { … }` or `runBlocking`.
    ///
    /// If a `read_chunk`/`bytes` await is in flight when `cancel` is
    /// called, the body mutex is contended and the in-flight chunk
    /// completes normally; the post-await cancelled check then drops
    /// the response and returns `Ok(None)` / empty bytes. This matches
    /// OkHttp `Call.cancel()`, which also doesn't synchronously
    /// interrupt a mid-read socket — interruption is best-effort.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        // Eagerly release the inflight permits — Drop is GC-paced on Android.
        self.release_permits();
        // If no reader holds the body mutex right now, drop the
        // response immediately so the connection returns to the pool.
        // If a reader IS holding it, try_lock fails — the reader will
        // observe `cancelled` after its current chunk finishes and
        // take care of the drop itself.
        if let Ok(mut guard) = self.body.try_lock() {
            *guard = None;
        }
    }
}

impl PqcResponse {
    /// Give back the global and per-host in-flight permits. Called on every
    /// terminal path (EOF, body error, `bytes()` done, `cancel()`), so the
    /// next queued request can start even while the caller still holds this
    /// object. Idempotent: the permits are `take()`n once; `Drop` remains
    /// the fallback. A poisoned lock (a panic while held) still releases.
    fn release_permits(&self) {
        let mut permits = self
            .permits
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        permits.take();
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl PqcResponse {
    /// Pull the next chunk of the body. Returns `Ok(None)` when the
    /// body has been fully consumed (EOF) or `cancel()` has been
    /// called. Chunks arrive in network order and are not bounded in
    /// size — typically 16 KB to 64 KB for HTTP/2, larger for HTTP/1.1.
    pub async fn read_chunk(&self) -> Result<Option<Vec<u8>>, PqcError> {
        // Pre-await cancel check — short-circuits without taking the
        // mutex when cancel ran before this call.
        if self.cancelled.load(Ordering::Acquire) {
            return Ok(None);
        }
        let mut guard = self.body.lock().await;
        let resp = match guard.as_mut() {
            Some(r) => r,
            None => return Ok(None),
        };
        let result = resp.chunk().await;
        // Post-await cancel check — if cancel raced this read, drop
        // whatever we got and report EOF.
        if self.cancelled.load(Ordering::Acquire) {
            *guard = None;
            return Ok(None);
        }
        match result {
            Ok(Some(b)) => Ok(Some(b.to_vec())),
            Ok(None) => {
                // EOF — drop the live response so the connection
                // returns to the pool promptly instead of waiting for
                // the PqcResponse to be dropped, and free the in-flight
                // slots: the request is over (OkHttp likewise ends a
                // call when its body is exhausted).
                *guard = None;
                self.release_permits();
                Ok(None)
            }
            Err(e) => {
                *guard = None;
                self.release_permits();
                Err(map_midbody_err(e))
            }
        }
    }

    /// Drain the entire body to a `Vec<u8>` (the buffered convenience,
    /// mirroring OkHttp `body.bytes()` and URLSession `data(for:)`).
    /// Internally consumes the response — subsequent `read_chunk`
    /// calls return `Ok(None)`. Returns empty if `cancel()` has been
    /// called.
    pub async fn bytes(&self) -> Result<Vec<u8>, PqcError> {
        if self.cancelled.load(Ordering::Acquire) {
            return Ok(Vec::new());
        }
        let mut guard = self.body.lock().await;
        let resp = match guard.take() {
            Some(r) => r,
            None => return Ok(Vec::new()),
        };
        let result = resp.bytes().await;
        // The body is fully read (or failed): the request is over, so free
        // its in-flight slots now rather than when the caller drops this
        // object (GC-paced on Android).
        self.release_permits();
        if self.cancelled.load(Ordering::Acquire) {
            return Ok(Vec::new());
        }
        match result {
            Ok(b) => Ok(b.to_vec()),
            Err(e) => Err(map_midbody_err(e)),
        }
    }
}

/// Map a mid-body reqwest error to a `PqcError`. Mid-body means the
/// handshake already succeeded, so the rustls classifier doesn't apply
/// — only `Timeout` and `Network` are reachable from here. Used by
/// `PqcResponse::read_chunk` and `bytes` so the classification policy
/// lives in one place; adding a new mid-body error variant (e.g.
/// ConnectionReset) only needs to update this helper.
fn map_midbody_err(e: reqwest::Error) -> PqcError {
    if e.is_timeout() {
        PqcError::Timeout
    } else {
        PqcError::Network
    }
}

/// Map a cached-backend send error to a `PqcError`. The `Middleware` arm
/// carries http-cache's anyhow-boxed transport error, so the chain walk is
/// required: without it, a pinning/trust failure gets downgraded to the
/// retryable `Network`.
#[cfg(feature = "cache")]
fn map_middleware_err(e: reqwest_middleware::Error) -> PqcError {
    match e {
        reqwest_middleware::Error::Reqwest(e) => map_reqwest_err(&e),
        reqwest_middleware::Error::Middleware(e) => {
            log_failure_chain(|| e.chain());
            classify_err_chain(e.chain())
        }
    }
}

/// Typed-downcast classifier — a `rustls::Error` anywhere in the chain wins
/// (pinning / trust / TLS), reqwest timeout maps to `Timeout`, else `Network`.
#[cfg(feature = "cache")]
fn classify_err_chain<'a>(
    chain: impl Iterator<Item = &'a (dyn std::error::Error + 'static)>,
) -> PqcError {
    for cause in chain {
        if let Some(rustls_err) = as_rustls_error(cause) {
            return classify_rustls_error(rustls_err);
        }
        if let Some(req_err) = cause.downcast_ref::<reqwest::Error>() {
            if req_err.is_timeout() {
                return PqcError::Timeout;
            }
            if is_refused_request(req_err) {
                return PqcError::InvalidRequest;
            }
        }
    }
    PqcError::Network
}

/// Errors that no retry can fix, so they must not surface as the retryable
/// `Network`: a request reqwest refused to send (builder error, e.g. an
/// `http://` URL under `https_only`), or a redirect it refused to follow (a
/// non-https destination, or the redirect limit).
fn is_refused_request(e: &reqwest::Error) -> bool {
    e.is_builder() || e.is_redirect()
}

/// `PqcError` is flat by design, so the underlying cause is otherwise lost.
/// Log the full source chain at debug level (visible with the `android-logs`
/// feature, or any `log` backend at Debug) so a `Network` / `Tls` result can
/// be diagnosed. Request URLs are redacted from every cause: query strings can
/// carry tokens. `chain` is a factory because the walk happens twice (collect
/// URLs, then format).
fn log_failure_chain<'a, I>(chain: impl Fn() -> I)
where
    I: Iterator<Item = &'a (dyn std::error::Error + 'static)>,
{
    if log::log_enabled!(log::Level::Debug) {
        log::debug!("pqc request failed: {}", describe_failure_chain(chain));
    }
}

/// The redacted, `<-`-joined cause chain `log_failure_chain` logs.
fn describe_failure_chain<'a, I>(chain: impl Fn() -> I) -> String
where
    I: Iterator<Item = &'a (dyn std::error::Error + 'static)>,
{
    let urls: Vec<String> = chain()
        .filter_map(|err| err.downcast_ref::<reqwest::Error>())
        .filter_map(|err| err.url().map(|u| u.to_string()))
        .collect();
    chain()
        .map(|err| {
            let msg = urls
                .iter()
                .fold(err.to_string(), |msg, u| msg.replace(u.as_str(), "<url>"));
            // Causes that carry a URL only as text (e.g. http-cache's
            // stringified "Cache error: … for url (…)") have no typed URL to
            // match above, so also scrub any remaining http(s):// token.
            scrub_urls(&msg)
        })
        .collect::<Vec<_>>()
        .join(" <- ")
}

/// Replace every `http://…` / `https://…` token in `msg` with `<url>`. A
/// token ends at whitespace or a closing delimiter (`)`, `]`, `>`, quotes,
/// `,`), which covers reqwest's "for url (…)" formatting.
fn scrub_urls(msg: &str) -> String {
    let mut out = String::with_capacity(msg.len());
    let mut rest = msg;
    loop {
        let next = ["https://", "http://"]
            .iter()
            .filter_map(|scheme| rest.find(scheme))
            .min();
        let Some(start) = next else {
            out.push_str(rest);
            return out;
        };
        out.push_str(&rest[..start]);
        out.push_str("<url>");
        let tail = &rest[start..];
        let end = tail
            .find(|ch: char| ch.is_whitespace() || matches!(ch, ')' | ']' | '>' | '"' | '\'' | ','))
            .unwrap_or(tail.len());
        rest = &tail[end..];
    }
}

/// Classify a `reqwest::Error` so callers can tell a transient blip (retry)
/// from a pinning/trust/TLS failure (don't retry). Pass 1 typed-downcasts to
/// `&rustls::Error`; pass 2 is a defense-in-depth substring fallback for the
/// pinning marker when typed access is unavailable.
pub(crate) fn map_reqwest_err(e: &reqwest::Error) -> PqcError {
    let url_str = e.url().map(|u| u.to_string());

    let chain = || {
        std::iter::successors(Some(e as &(dyn std::error::Error + 'static)), |err| {
            err.source()
        })
    };

    log_failure_chain(chain);

    if e.is_timeout() {
        return PqcError::Timeout;
    }

    // Pass 1: typed downcast. `rustls::Error` is the authoritative shape.
    for err in chain() {
        if let Some(rustls_err) = as_rustls_error(err) {
            return classify_rustls_error(rustls_err);
        }
    }

    // After the typed rustls pass (a TLS/trust/pinning cause always wins):
    // refused requests and redirects are caller-visible, non-retryable.
    if is_refused_request(e) {
        return PqcError::InvalidRequest;
    }

    // Pass 2: substring fallback for the pinning marker and any rustls error
    // surfaced only via reqwest's wrapping. The outer reqwest Display embeds
    // the request URL — strip it first so it can't contaminate the match.
    for err in chain() {
        let mut msg = err.to_string();
        if let Some(ref u) = url_str {
            msg = msg.replace(u, "");
        }
        let lower = msg.to_lowercase();
        if lower.contains("pinning failure") {
            return PqcError::PinningFailure;
        }
        if lower.contains("certificate") || lower.contains("certificateerror") {
            return PqcError::TrustVerification;
        }
        if lower.contains("handshake") || lower.contains(" tls ") || lower.starts_with("tls ") {
            return PqcError::Tls;
        }
    }
    PqcError::Network
}

/// Map a `rustls::Error` to a `PqcError`. `rustls::Error` is
/// `#[non_exhaustive]`, so re-audit on every rustls minor bump — a new
/// trust-failure variant would silently fall into `Tls` here.
fn classify_rustls_error(e: &rustls::Error) -> PqcError {
    use rustls::Error as R;
    match e {
        R::InvalidCertificate(_) | R::InvalidCertRevocationList(_) => PqcError::TrustVerification,

        // PinningVerifier emits General("certificate pinning failure: ...");
        // a future stack might wrap it as Other.
        R::General(msg) if msg.to_lowercase().contains("pinning failure") => {
            PqcError::PinningFailure
        }
        R::Other(other) if other.to_string().to_lowercase().contains("pinning failure") => {
            PqcError::PinningFailure
        }
        R::General(_) | R::Other(_) => PqcError::Tls,

        // Handshake-time TLS failures (AlertReceived / PeerIncompatible /
        // PeerMisbehaved lack "tls"/"handshake" in Display, so the substring
        // path would mis-read them as Network — keep them typed).
        R::AlertReceived(_)
        | R::PeerIncompatible(_)
        | R::PeerMisbehaved(_)
        | R::InappropriateMessage { .. }
        | R::InappropriateHandshakeMessage { .. }
        | R::InvalidEncryptedClientHello(_)
        | R::InvalidMessage(_)
        | R::NoCertificatesPresented
        | R::UnsupportedNameType
        | R::DecryptError
        | R::EncryptError
        | R::PeerSentOversizedRecord
        | R::NoApplicationProtocol
        | R::BadMaxFragmentSize
        | R::HandshakeNotComplete
        | R::FailedToGetCurrentTime
        | R::FailedToGetRandomBytes
        | R::InconsistentKeys(_) => PqcError::Tls,

        _ => PqcError::Tls,
    }
}

/// Adapter from a foreign-implemented `BodyProvider` to the
/// `Stream<Item = Result<Bytes>>` shape `reqwest::Body::wrap_stream`
/// expects.
///
/// Each `next_chunk` call runs on `tokio::task::spawn_blocking` so a
/// blocking foreign read (file I/O, okio.Pipe read, InputStream read)
/// doesn't park a tokio worker. The `JoinHandle` futures are stored
/// per-poll so cancellation drops them naturally and the next poll
/// starts a fresh blocking task.
///
/// Empty `Some(vec)` is treated as EOF, matching the `BodyProvider`
/// doc contract — lets foreign code signal end-of-stream without
/// keeping an extra flag.
struct BodyProviderStream {
    provider: Arc<dyn BodyProvider>,
    pending: Option<tokio::task::JoinHandle<Result<Option<Vec<u8>>, PqcError>>>,
    done: bool,
}

impl Stream for BodyProviderStream {
    type Item = Result<Bytes, std::io::Error>;

    fn poll_next(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Option<Self::Item>> {
        if self.done {
            return Poll::Ready(None);
        }
        // Kick off a blocking next_chunk call if none in flight.
        if self.pending.is_none() {
            let provider = Arc::clone(&self.provider);
            let handle = tokio::task::spawn_blocking(move || provider.next_chunk());
            self.pending = Some(handle);
        }
        // Poll the in-flight handle.
        let handle = self.pending.as_mut().expect("pending set above");
        match Pin::new(handle).poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(Ok(Some(c)))) if !c.is_empty() => {
                self.pending = None;
                Poll::Ready(Some(Ok(Bytes::from(c))))
            }
            Poll::Ready(Ok(Ok(_))) => {
                // None or empty Vec → EOF.
                self.done = true;
                self.pending = None;
                Poll::Ready(None)
            }
            Poll::Ready(Ok(Err(_))) => {
                // BodyProvider returned PqcError — abort the upload.
                self.done = true;
                self.pending = None;
                Poll::Ready(Some(Err(std::io::Error::other(
                    "body provider returned error",
                ))))
            }
            Poll::Ready(Err(join_err)) => {
                // spawn_blocking task panicked. Surface to reqwest as
                // an IO error so the request fails cleanly.
                self.done = true;
                self.pending = None;
                Poll::Ready(Some(Err(std::io::Error::other(format!(
                    "body provider task panicked: {join_err}"
                )))))
            }
        }
    }
}

fn body_provider_stream(provider: Arc<dyn BodyProvider>) -> BodyProviderStream {
    BodyProviderStream {
        provider,
        pending: None,
        done: false,
    }
}

impl Drop for BodyProviderStream {
    /// Signal the foreign-side `BodyProvider` to release any resources
    /// it's holding (file descriptors, writer threads, okio.Pipe
    /// buffers). Triggers when:
    ///   - The reqwest upload completes normally → reqwest drops the
    ///     wrapped Body → we drop here.
    ///   - The request errors before consuming all chunks (TLS
    ///     handshake failure, semaphore unavailable, malformed URL).
    ///   - The caller drops the PqcResponse mid-upload.
    ///
    /// Without this, the Android `OkHttpBodyProviderAdapter` writer
    /// thread would block forever on `sink.write()` once the 256 KiB
    /// pipe buffer filled, leaking one daemon thread + the caller's
    /// RequestBody (often a FileInputStream) per failed upload —
    /// observable on a retry loop against a failing host.
    /// `cancel()` is required to be idempotent and synchronous; we
    /// don't await anything.
    fn drop(&mut self) {
        self.provider.cancel();
    }
}

#[cfg(test)]
mod tests {
    /// The debug log of a failed request must never contain the request URL:
    /// query strings carry tokens. Offline: connection refused on port 1.
    #[tokio::test]
    async fn failure_chain_redacts_request_url() {
        use super::describe_failure_chain;
        // The crate builds reqwest with `rustls-no-provider`, so a bare
        // `Client::new()` panics; give it our provider like `new()` does.
        let tls = rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
            crate::tls::pq_crypto_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(rustls::RootCertStore::empty())
        .with_no_client_auth();
        let err = reqwest::Client::builder()
            .use_preconfigured_tls(tls)
            .build()
            .unwrap()
            .get("http://127.0.0.1:1/v1/accounts?access_token=SECRET123")
            .send()
            .await
            .expect_err("nothing listens on port 1");
        assert!(err.url().is_some(), "fixture must carry a URL to redact");
        let text = describe_failure_chain(|| {
            std::iter::successors(Some(&err as &(dyn std::error::Error + 'static)), |e| {
                e.source()
            })
        });
        assert!(!text.contains("SECRET123"), "token leaked into: {text}");
        assert!(!text.contains("/v1/accounts"), "path leaked into: {text}");
        assert!(
            text.contains("<url>"),
            "expected redaction marker in: {text}"
        );
    }

    /// `https_only`: a plain-HTTP URL is refused before any connection is
    /// made, as the typed, non-retryable InvalidRequest (not Network).
    /// Offline: nothing is contacted.
    #[tokio::test]
    async fn plain_http_request_is_refused_as_invalid_request() {
        use crate::types::{HttpMethod, HttpRequest};
        let client = PqcHttpClient::new(config_with_proxy(None)).unwrap();
        let result = client
            .request(HttpRequest {
                method: HttpMethod::Get,
                url: "http://127.0.0.1:1/".to_string(),
                headers: std::collections::HashMap::new(),
                body: None,
                body_stream: None,
                body_stream_length: None,
                timeout_ms: None,
            })
            .await;
        assert!(
            matches!(result, Err(PqcError::InvalidRequest)),
            "http:// must be refused as InvalidRequest, got {:?}",
            result.map(|r| r.status())
        );
    }

    /// URLs that appear only as text (no typed reqwest::Error to read them
    /// from) are scrubbed too — e.g. http-cache's stringified errors.
    #[test]
    fn failure_chain_scrubs_textual_urls() {
        use super::describe_failure_chain;
        let err = std::io::Error::other(
            "Cache error: error following redirect for url (http://example.com/x?t=SECRET1) \
             then https://other.example/y?k=SECRET2, done",
        );
        let text =
            describe_failure_chain(|| std::iter::once(&err as &(dyn std::error::Error + 'static)));
        assert!(!text.contains("SECRET"), "leaked: {text}");
        assert_eq!(
            text,
            "Cache error: error following redirect for url (<url>) then <url>, done"
        );
    }

    /// The cached backend must keep error types: http-cache stringifies
    /// transport errors, so classification happens in the innermost
    /// middleware. Offline: an http:// URL is refused by `https_only` below
    /// the cache layer and must come back as InvalidRequest, not Network.
    #[cfg(feature = "cache")]
    #[tokio::test]
    async fn cached_backend_keeps_typed_error() {
        use crate::types::{HttpMethod, HttpRequest};
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = config_with_proxy(None);
        cfg.enable_cache = true;
        cfg.cache_dir = Some(dir.path().to_string_lossy().into_owned());
        let client = PqcHttpClient::new(cfg).unwrap();
        let result = client
            .request(HttpRequest {
                method: HttpMethod::Get,
                url: "http://127.0.0.1:1/".to_string(),
                headers: std::collections::HashMap::new(),
                body: None,
                body_stream: None,
                body_stream_length: None,
                timeout_ms: None,
            })
            .await;
        assert!(
            matches!(result, Err(PqcError::InvalidRequest)),
            "cached backend lost the error type: {:?}",
            result.map(|r| r.status())
        );
    }

    /// hyper wraps a handshake failure in two `io::Error` layers whose
    /// `source()` skips the payload; the rustls error must still be found.
    #[test]
    fn rustls_error_found_inside_nested_io_errors() {
        let rustls_err = rustls::Error::AlertReceived(rustls::AlertDescription::HandshakeFailure);
        let inner = std::io::Error::new(std::io::ErrorKind::InvalidData, rustls_err.clone());
        let outer = std::io::Error::other(inner);
        assert!(
            std::error::Error::source(&outer).is_none(),
            "premise: io::Error::source() hides the payload"
        );
        assert_eq!(crate::client::as_rustls_error(&outer), Some(&rustls_err));
        assert_eq!(
            crate::client::as_rustls_error(&std::io::Error::other("plain")),
            None,
            "a non-rustls io::Error has no rustls cause"
        );
    }

    /// Guard the pinning marker substring against drift (a rename would
    /// silently downgrade PinningFailure to Network).
    #[test]
    fn pinning_error_message_substring_stable() {
        let msg =
            "certificate pinning failure: no certificate in the chain matched any configured pin"
                .to_string();
        assert!(msg.to_lowercase().contains("pinning failure"));
    }

    /// A URL containing "certificate" must not misclassify a network failure
    /// as TrustVerification — tests the URL-stripping branch.
    #[test]
    fn url_substring_does_not_contaminate_classification() {
        let url = "https://api.example.com/v1/certificates/list";
        let msg = format!(
            "error sending request for url ({}): connection refused",
            url
        );
        let stripped = msg.replace(url, "");
        let lower = stripped.to_lowercase();
        assert!(!lower.contains("certificate"));
        assert!(!lower.contains("pinning failure"));
    }

    /// Alerts lack "tls"/"handshake" in Display; the typed path must still
    /// classify them as Tls, not Network.
    #[test]
    fn rustls_alert_classified_as_tls_not_network() {
        use super::classify_rustls_error;
        use rustls::AlertDescription;
        let err = rustls::Error::AlertReceived(AlertDescription::ProtocolVersion);
        assert!(matches!(
            classify_rustls_error(&err),
            crate::error::PqcError::Tls
        ));
    }

    #[test]
    fn rustls_invalid_certificate_classified_as_trust_verification() {
        use super::classify_rustls_error;
        use rustls::CertificateError;
        let err = rustls::Error::InvalidCertificate(CertificateError::Expired);
        assert!(matches!(
            classify_rustls_error(&err),
            crate::error::PqcError::TrustVerification
        ));
    }

    #[test]
    fn rustls_general_with_pinning_marker_classified_as_pinning() {
        use super::classify_rustls_error;
        // pinning.rs emits General(String), not Other — regression guard for
        // the General arm.
        let err = rustls::Error::General(
            "certificate pinning failure: no certificate in the chain matched any configured pin"
                .to_string(),
        );
        assert!(matches!(
            classify_rustls_error(&err),
            crate::error::PqcError::PinningFailure
        ));
    }

    #[test]
    fn rustls_general_without_marker_classified_as_tls() {
        use super::classify_rustls_error;
        let err = rustls::Error::General("some unrelated handshake failure".to_string());
        assert!(matches!(
            classify_rustls_error(&err),
            crate::error::PqcError::Tls
        ));
    }

    #[test]
    fn rustls_other_with_pinning_marker_classified_as_pinning() {
        use super::classify_rustls_error;
        // Defensive: a future stack could wrap our marker as Other(...).
        let inner: Box<dyn std::error::Error + Send + Sync + 'static> =
            "certificate pinning failure: no certificate in the chain matched any configured pin"
                .into();
        let err = rustls::Error::Other(rustls::OtherError(std::sync::Arc::from(inner)));
        assert!(matches!(
            classify_rustls_error(&err),
            crate::error::PqcError::PinningFailure
        ));
    }

    // ---- Cached-backend error classification (classify_err_chain) ----
    // Regression guard: on the cached path, http-cache boxes the send error
    // into a Middleware(anyhow) whose chain carries the rustls error. The
    // chain walker must surface the security signal, NOT downgrade to Network.

    /// A rustls pinning failure anywhere in the chain → PinningFailure.
    #[cfg(feature = "cache")]
    #[test]
    fn middleware_chain_pinning_failure_not_downgraded() {
        use super::classify_err_chain;
        let err = rustls::Error::General(
            "certificate pinning failure: no certificate in the chain matched any configured pin"
                .to_string(),
        );
        let chain = std::iter::once(&err as &(dyn std::error::Error + 'static));
        assert!(matches!(
            classify_err_chain(chain),
            crate::error::PqcError::PinningFailure
        ));
    }

    /// A rustls invalid-certificate error in the chain → TrustVerification.
    #[cfg(feature = "cache")]
    #[test]
    fn middleware_chain_trust_failure_not_downgraded() {
        use super::classify_err_chain;
        let err = rustls::Error::InvalidCertificate(rustls::CertificateError::Expired);
        let chain = std::iter::once(&err as &(dyn std::error::Error + 'static));
        assert!(matches!(
            classify_err_chain(chain),
            crate::error::PqcError::TrustVerification
        ));
    }

    /// A non-rustls, non-timeout error still falls back to Network.
    #[cfg(feature = "cache")]
    #[test]
    fn middleware_chain_other_error_is_network() {
        use super::classify_err_chain;
        let err = std::io::Error::other("cache write failed");
        let chain = std::iter::once(&err as &(dyn std::error::Error + 'static));
        assert!(matches!(
            classify_err_chain(chain),
            crate::error::PqcError::Network
        ));
    }

    // ---- proxy_url constructor wiring ----
    // These build a real client (sync, no network — the TLS config loads the
    // platform trust store offline) to cover the `Proxy::all(..).map_err(..)`
    // branch in `new`. End-to-end routing through a proxy is exercised by the
    // `proxy_routes_traffic_through_local_connect_proxy` smoke test.

    use crate::config::{PqcConfig, RedirectPolicy};
    use crate::error::PqcError;
    use crate::PqcHttpClient;

    /// Minimal config with one overridable proxy_url. Pinning empty (no
    /// network needed to build the verifier).
    fn config_with_proxy(proxy_url: Option<&str>) -> PqcConfig {
        PqcConfig {
            pinned_domains: vec![],
            default_timeout_ms: None,
            connect_timeout_ms: None,
            read_idle_timeout_ms: None,
            enable_cookies: false,
            user_agent: None,
            dns_resolver: None,
            proxy_url: proxy_url.map(str::to_owned),
            redirect_policy: RedirectPolicy::SameOriginOnly {},
            max_inflight_total: None,
            max_inflight_per_host: None,
            enable_cache: false,
            cache_dir: None,
            max_cache_bytes: None,
            max_memory_cache_bytes: None,
            require_post_quantum: false,
        }
    }

    #[test]
    fn proxy_url_none_constructs() {
        assert!(PqcHttpClient::new(config_with_proxy(None)).is_ok());
    }

    #[test]
    fn proxy_url_valid_constructs() {
        assert!(PqcHttpClient::new(config_with_proxy(Some("http://127.0.0.1:8888"))).is_ok());
    }

    /// reqwest coerces a bare host:port to `http://host:port`, so this is a
    /// successful construction — documents the lenient parsing the field doc
    /// promises.
    #[test]
    fn proxy_url_bare_host_port_constructs() {
        assert!(PqcHttpClient::new(config_with_proxy(Some("127.0.0.1:8888"))).is_ok());
    }

    /// A genuinely unparseable proxy URL (empty host) is bad config and must
    /// surface as InvalidRequest from the constructor, not silently no-op.
    #[test]
    fn proxy_url_malformed_rejected() {
        // `PqcHttpClient` has no Debug, so match instead of expect_err.
        let result = PqcHttpClient::new(config_with_proxy(Some("http://")));
        assert!(
            matches!(result, Err(PqcError::InvalidRequest)),
            "empty-host proxy URL must be rejected as InvalidRequest"
        );
    }
}
