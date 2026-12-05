use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use rustls::client::{
    ClientSessionMemoryCache, ClientSessionStore, Resumption, Tls12ClientSessionValue,
    Tls13ClientSessionValue,
};
use rustls::crypto::aws_lc_rs::ALL_KX_GROUPS;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, NamedGroup, SupportedProtocolVersion};
use rustls_platform_verifier::BuilderVerifierExt;

use crate::config::PqcConfig;
use crate::error::PqcError;
use crate::pinning::{decode_domain_pins, PinningVerifier};

/// Build a rustls `ClientConfig` for the PQC hybrid handshake.
///
/// - Default (`require_post_quantum = false`): rustls's aws-lc-rs provider
///   ([`pq_crypto_provider`]), whose group list starts with `X25519MLKEM768`.
///   On first contact the `ClientHello` carries `X25519MLKEM768` and classical
///   `X25519` key shares, so a PQ-capable peer negotiates the hybrid and
///   anything else falls back to classical. TLS 1.2 stays enabled.
/// - Strict (`require_post_quantum = true`): TLS 1.3 only, and only PQ groups
///   ([`strict_pq_crypto_provider`]). A server that can't do a PQ key exchange
///   fails the handshake (`PqcError::PqUnavailable`) instead of downgrading.
/// - Both record each handshake's group in `recorder` (see [`KxRecorder`]),
///   which is also what keeps later handshakes leading with a PQ share.
/// - Cert chain validation defers to the platform trust store via
///   `rustls-platform-verifier` (iOS Security framework / Android KeyStore),
///   so MDM-distributed enterprise roots, captive portals, and OS revocation
///   continue to work.
/// - When `pinned_domains` is non-empty, wraps the platform verifier in a
///   `PinningVerifier` that additionally enforces a per-host SPKI pin from the
///   chain (hosts with no matching entry stay unpinned).
pub fn build_tls_config(
    cfg: &PqcConfig,
    recorder: Arc<KxRecorder>,
) -> Result<ClientConfig, PqcError> {
    let (provider, versions): (_, &[&SupportedProtocolVersion]) = if cfg.require_post_quantum {
        (strict_pq_crypto_provider(), &[&rustls::version::TLS13])
    } else {
        (pq_crypto_provider(), rustls::DEFAULT_VERSIONS)
    };
    let provider = Arc::new(provider);

    // builder_with_provider consumes the provider, but the pinning branch
    // also needs it to share the same crypto stack. Arc::clone is a
    // refcount bump, not a deep copy.
    let builder = ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(versions)
        .map_err(|_| PqcError::Tls)?;

    let tls = if cfg.pinned_domains.is_empty() {
        // No pinning: just the platform verifier. In rustls-platform-verifier
        // 0.7, `with_platform_verifier()` returns Result (it loads the system
        // trust store eagerly and can fail) — propagate as Tls.
        builder
            .with_platform_verifier()
            .map_err(|_| PqcError::Tls)?
            .with_no_client_auth()
    } else {
        // Wrap the platform verifier (chain still validates against the
        // system store) and additionally require an SPKI pin match.
        // The inner verifier MUST share rustls's CryptoProvider — in 0.7 the
        // provider is a required `Verifier::new()` argument (was a separate
        // `.with_provider()` call in 0.5). Returns Result.
        let inner: Arc<dyn rustls::client::danger::ServerCertVerifier> = Arc::new(
            rustls_platform_verifier::Verifier::new(provider.clone()).map_err(|_| PqcError::Tls)?,
        );
        let domains = decode_domain_pins(&cfg.pinned_domains)?;
        // Same signature algorithms as the handshake, for the intermediate-pin
        // path check.
        let pinning = Arc::new(PinningVerifier::new(
            inner,
            domains,
            provider.signature_verification_algorithms,
        ));

        builder
            .dangerous()
            .with_custom_certificate_verifier(pinning)
            .with_no_client_auth()
    };

    // ALPN must be set explicitly: reqwest's use_preconfigured_tls does
    // NOT inject it into a caller-supplied ClientConfig, so without this
    // the server falls back to HTTP/1.1 and the http2 flag is a lie.
    // h2 first per RFC 7301 ordering.
    let mut tls = tls;
    tls.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    // Same in-memory session cache rustls uses by default (256 servers),
    // wrapped to record the negotiated group.
    tls.resumption = Resumption::store(recorder);
    Ok(tls)
}

/// The crypto provider every client uses: rustls's aws-lc-rs provider. Since
/// rustls 0.23.48 its key-exchange groups are, in order, `X25519MLKEM768`,
/// `secp384r1`, `X25519`, `secp256r1` — PQ hybrid first, independent of crate
/// features. The `pq_group_is_first_preference` test pins that ordering so a
/// future rustls change that demotes the hybrid fails CI instead of silently
/// shipping classical-first handshakes.
pub fn pq_crypto_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::aws_lc_rs::default_provider()
}

/// Groups offered when `require_post_quantum` is on. Only the first sends a
/// key share; the others are listed so a server that supports one of them
/// (and not X25519MLKEM768) can still negotiate PQ via a HelloRetryRequest.
/// - `X25519MLKEM768` (0x11EC): RFC 10024's recommended hybrid.
/// - `SecP256r1MLKEM768` (0x11EB): the NIST-curve hybrid from the same RFC.
/// - `MLKEM1024` (0x0202): pure ML-KEM, the CNSA 2.0 parameter set.
pub const STRICT_PQ_GROUPS: [NamedGroup; 3] = [
    NamedGroup::X25519MLKEM768,
    NamedGroup::secp256r1MLKEM768,
    NamedGroup::MLKEM1024,
];

/// The provider for strict mode: [`pq_crypto_provider`] with its groups
/// replaced by [`STRICT_PQ_GROUPS`], so no classical group can be negotiated.
pub fn strict_pq_crypto_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::CryptoProvider {
        // Looked up by name so this list can't drift from STRICT_PQ_GROUPS
        // (a group missing from the provider would be dropped, which the
        // strict_provider_offers_only_pq_groups test catches).
        kx_groups: STRICT_PQ_GROUPS
            .iter()
            .filter_map(|name| ALL_KX_GROUPS.iter().find(|g| g.name() == *name).copied())
            .collect(),
        ..pq_crypto_provider()
    }
}

/// Whether `group` is a post-quantum key exchange (hybrid or pure ML-KEM).
/// 0x11ED is SecP384r1MLKEM1024 (RFC 10024), which rustls 0.23 can't
/// negotiate yet but a later version will.
pub fn is_pq_group(group: NamedGroup) -> bool {
    matches!(
        group,
        NamedGroup::X25519MLKEM768
            | NamedGroup::secp256r1MLKEM768
            | NamedGroup::MLKEM512
            | NamedGroup::MLKEM768
            | NamedGroup::MLKEM1024
    ) || u16::from(group) == 0x11ED
}

/// The IANA registry name of `group` (e.g. `X25519MLKEM768`, `x25519`), or
/// `0x....` for one this crate doesn't know.
pub fn group_name(group: NamedGroup) -> String {
    match u16::from(group) {
        0x0017 => "secp256r1",
        0x0018 => "secp384r1",
        0x0019 => "secp521r1",
        0x001d => "x25519",
        0x001e => "x448",
        0x0200 => "MLKEM512",
        0x0201 => "MLKEM768",
        0x0202 => "MLKEM1024",
        0x11eb => "SecP256r1MLKEM768",
        0x11ec => "X25519MLKEM768",
        0x11ed => "SecP384r1MLKEM1024",
        other => return format!("0x{other:04x}"),
    }
    .to_string()
}

/// rustls's in-memory session cache, wrapped to do two things with the
/// group rustls reports at the end of every TLS 1.3 handshake
/// (`set_kx_hint`, called only after the server's Finished has verified, so
/// an attacker can't plant a value):
///
/// 1. Remember it per server name, so a response can report the group of
///    the connection it came from ([`KxRecorder::group_for`]).
/// 2. Only hand PQ groups back as the "start with this group next time"
///    hint. rustls otherwise leads every later handshake to that host with
///    whatever it negotiated last, so one classical handshake (say, an old
///    backend behind a load balancer) would make the client offer only
///    X25519 to that host for the rest of the process, even once the server
///    supports PQ. Without a hint, rustls starts with X25519MLKEM768 and
///    still sends the X25519 share alongside it, so classical servers pay no
///    extra round trip.
///
/// The map holds one entry per server name contacted, like the per-host
/// in-flight gate.
#[derive(Debug)]
pub struct KxRecorder {
    sessions: ClientSessionMemoryCache,
    groups: Mutex<HashMap<String, NamedGroup>>,
}

impl Default for KxRecorder {
    fn default() -> Self {
        Self {
            sessions: ClientSessionMemoryCache::new(256),
            groups: Mutex::new(HashMap::new()),
        }
    }
}

impl KxRecorder {
    /// The group of the most recent TLS 1.3 handshake with `host` (a URL
    /// host: name, IPv4, or bracketed IPv6). Exact while one connection
    /// serves the host (the HTTP/2 norm); with several HTTP/1.1 connections
    /// it is the latest one's. `None` before any TLS 1.3 handshake.
    pub fn group_for(&self, host: &str) -> Option<NamedGroup> {
        let key = normalise_host(host);
        self.groups.lock().ok()?.get(&key).copied()
    }
}

/// Same key for a URL host and a rustls `ServerName`: lower case, IPv6
/// brackets stripped.
fn normalise_host(host: &str) -> String {
    host.trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase()
}

impl ClientSessionStore for KxRecorder {
    fn set_kx_hint(&self, server_name: ServerName<'static>, group: NamedGroup) {
        if let Ok(mut groups) = self.groups.lock() {
            groups.insert(normalise_host(&server_name.to_str()), group);
        }
        self.sessions.set_kx_hint(server_name, group)
    }

    fn kx_hint(&self, server_name: &ServerName<'_>) -> Option<NamedGroup> {
        self.sessions
            .kx_hint(server_name)
            .filter(|group| is_pq_group(*group))
    }

    fn set_tls12_session(&self, server_name: ServerName<'static>, value: Tls12ClientSessionValue) {
        self.sessions.set_tls12_session(server_name, value)
    }

    fn tls12_session(&self, server_name: &ServerName<'_>) -> Option<Tls12ClientSessionValue> {
        self.sessions.tls12_session(server_name)
    }

    fn remove_tls12_session(&self, server_name: &ServerName<'static>) {
        self.sessions.remove_tls12_session(server_name)
    }

    fn insert_tls13_ticket(
        &self,
        server_name: ServerName<'static>,
        value: Tls13ClientSessionValue,
    ) {
        self.sessions.insert_tls13_ticket(server_name, value)
    }

    fn take_tls13_ticket(
        &self,
        server_name: &ServerName<'static>,
    ) -> Option<Tls13ClientSessionValue> {
        self.sessions.take_tls13_ticket(server_name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pq_group_is_first_preference() {
        let groups: Vec<NamedGroup> = pq_crypto_provider()
            .kx_groups
            .iter()
            .map(|g| g.name())
            .collect();
        assert_eq!(
            groups.first(),
            Some(&NamedGroup::X25519MLKEM768),
            "X25519MLKEM768 must be the first-preference group, got {groups:?}"
        );
        // Classical fallbacks must still be offered, or non-PQ servers break.
        assert!(groups.contains(&NamedGroup::X25519), "got {groups:?}");
    }

    /// Strict mode must not be able to negotiate any classical group, and
    /// must lead with the RFC 10024 recommended hybrid.
    #[test]
    fn strict_provider_offers_only_pq_groups() {
        let groups: Vec<NamedGroup> = strict_pq_crypto_provider()
            .kx_groups
            .iter()
            .map(|g| g.name())
            .collect();
        assert_eq!(groups, STRICT_PQ_GROUPS.to_vec());
        assert!(groups.iter().all(|g| is_pq_group(*g)), "got {groups:?}");
    }

    #[test]
    fn group_names_follow_iana() {
        assert_eq!(group_name(NamedGroup::X25519MLKEM768), "X25519MLKEM768");
        assert_eq!(
            group_name(NamedGroup::secp256r1MLKEM768),
            "SecP256r1MLKEM768"
        );
        assert_eq!(group_name(NamedGroup::X25519), "x25519");
        assert_eq!(group_name(NamedGroup::from(0x11ED)), "SecP384r1MLKEM1024");
        assert_eq!(group_name(NamedGroup::from(0x1234)), "0x1234");
        assert!(is_pq_group(NamedGroup::from(0x11ED)));
        assert!(!is_pq_group(NamedGroup::X25519));
        assert!(!is_pq_group(NamedGroup::secp384r1));
    }

    /// The recorder reports every group, but only hands PQ groups back as
    /// the next-handshake hint.
    #[test]
    fn recorder_reports_all_groups_but_hints_only_pq() {
        let recorder = KxRecorder::default();
        let classical = ServerName::try_from("classic.example").unwrap();
        let hybrid = ServerName::try_from("PQ.example").unwrap();
        let v6 = ServerName::try_from("::1").unwrap();
        recorder.set_kx_hint(classical.clone(), NamedGroup::X25519);
        recorder.set_kx_hint(hybrid.clone(), NamedGroup::X25519MLKEM768);
        recorder.set_kx_hint(v6.clone(), NamedGroup::MLKEM1024);

        assert_eq!(
            recorder.group_for("classic.example"),
            Some(NamedGroup::X25519)
        );
        assert_eq!(
            recorder.kx_hint(&classical),
            None,
            "classical hint must be dropped"
        );
        assert_eq!(
            recorder.group_for("pq.example"),
            Some(NamedGroup::X25519MLKEM768)
        );
        assert_eq!(recorder.kx_hint(&hybrid), Some(NamedGroup::X25519MLKEM768));
        assert_eq!(recorder.group_for("[::1]"), Some(NamedGroup::MLKEM1024));
        assert_eq!(recorder.group_for("unseen.example"), None);
    }
}
