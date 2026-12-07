use thiserror::Error;

/// Errors returned by C-Two HTTP client and TLS operations.
#[derive(Debug, Error)]
pub enum HttpError {
    #[error(transparent)]
    ForkedProcess(#[from] c2_config::ForkedProcessError),

    /// The logical call owner rejected a local guard. Preserve code and details
    /// for the caller's canonical conversion; this is never a transport failure.
    #[error("HTTP local call rejected: {0}")]
    LocalCallRejected(#[source] c2_error::C2Error),

    /// Invalid local request configuration.
    #[error("HTTP invalid request: {0}")]
    InvalidInput(String),

    /// HTTP 500 — body contains serialized CCError bytes.
    #[error("CRM method error")]
    CrmError(c2_mem::BudgetedBuffer),

    /// Received bounded HTTP control error body.
    #[error("HTTP {0}: {1:?}")]
    ResponseError(u16, Vec<u8>),

    /// Network / connection errors.
    #[error("HTTP request error: {0}")]
    Request(#[source] reqwest::Error),

    /// Local transport/runtime errors without a reqwest source.
    #[error("HTTP transport error: {0}")]
    Transport(String),

    /// Remote HTTP errors, or a canonical local response protocol violation
    /// paired with the actual received status (including 200/500).
    #[error("HTTP {0}: {1}")]
    ServerError(u16, String),
}
