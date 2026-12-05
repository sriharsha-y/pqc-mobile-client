//! `proxy_url = None` must connect directly, ignoring the proxy environment
//! variables. Its own test binary (own process) because it sets
//! `HTTPS_PROXY`, which is process-global and would leak into other tests.
//! Offline: the "proxy" is a local listener and the target never resolves.

use pqc_client::{HttpMethod, HttpRequest, PqcConfig, PqcError, PqcHttpClient, RedirectPolicy};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;

/// `.invalid` never resolves (RFC 6761), so a direct attempt fails at DNS,
/// while a proxied one reaches the listener as a CONNECT.
const TARGET: &str = "https://pqc-env-proxy-test.invalid/";

fn config() -> PqcConfig {
    PqcConfig {
        pinned_domains: vec![],
        default_timeout_ms: Some(5_000),
        connect_timeout_ms: None,
        read_idle_timeout_ms: None,
        enable_cookies: false,
        user_agent: None,
        dns_resolver: None,
        proxy_url: None,
        redirect_policy: RedirectPolicy::NoRedirects {},
        max_inflight_total: None,
        max_inflight_per_host: None,
        enable_cache: false,
        cache_dir: None,
        max_cache_bytes: None,
        max_memory_cache_bytes: None,
        require_post_quantum: false,
    }
}

#[tokio::test]
async fn proxy_env_vars_are_ignored_without_proxy_url() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = format!("http://{}", listener.local_addr().unwrap());
    let connections = Arc::new(AtomicUsize::new(0));
    let counter = connections.clone();
    tokio::spawn(async move {
        // Count and drop: a proxied request then fails fast, which is fine.
        while let Ok((_stream, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
        }
    });

    // Set before any client is built (reqwest reads the env at build time).
    for var in ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"] {
        std::env::set_var(var, &proxy);
    }
    for var in ["NO_PROXY", "no_proxy"] {
        std::env::remove_var(var);
    }

    // Control: a stock reqwest client does honour the variable, so the
    // setup above really would divert traffic if we didn't opt out.
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(rustls::RootCertStore::empty())
        .with_no_client_auth();
    let stock = reqwest::Client::builder()
        .use_preconfigured_tls(tls)
        .build()
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(5), stock.get(TARGET).send()).await;
    assert_eq!(
        connections.load(Ordering::SeqCst),
        1,
        "control: stock reqwest should have dialled the env proxy"
    );

    let client = PqcHttpClient::new(config()).expect("client should construct");
    let err = client
        .request(HttpRequest {
            method: HttpMethod::Get,
            url: TARGET.to_string(),
            headers: HashMap::new(),
            body: None,
            body_stream: None,
            body_stream_length: None,
            timeout_ms: None,
        })
        .await
        .expect_err(".invalid host must not resolve");
    assert!(
        matches!(err, PqcError::Network),
        "direct attempt should fail at DNS (Network), got {err:?}"
    );
    assert_eq!(
        connections.load(Ordering::SeqCst),
        1,
        "PqcHttpClient must not dial the env proxy when proxy_url is None"
    );
}
