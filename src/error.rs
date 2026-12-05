use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error, uniffi::Error)]
#[uniffi(flat_error)]
pub enum PqcError {
    #[error("network error")]
    Network,
    #[error("TLS error")]
    Tls,
    #[error("request timed out")]
    Timeout,
    #[error("invalid request")]
    InvalidRequest,
    #[error("certificate pinning failure")]
    PinningFailure,
    #[error("trust verification failure")]
    TrustVerification,
    /// Only with `PqcConfig.require_post_quantum`: the server could not agree
    /// a post-quantum key exchange over TLS 1.3 (it refused the handshake or
    /// chose TLS 1.2), so no request was sent. Not retryable.
    #[error("post-quantum key exchange unavailable")]
    PqUnavailable,
}
