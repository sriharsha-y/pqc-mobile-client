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
}
