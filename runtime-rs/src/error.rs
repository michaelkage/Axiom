use thiserror::Error;

pub type RuntimeResult<T> = Result<T, RuntimeError>;

#[derive(Debug, Error)]
pub enum RuntimeError {
    #[error("invalid job contract: {0}")]
    InvalidContract(String),
    #[error("invalid state transition: {from} -> {to}")]
    InvalidTransition { from: String, to: String },
    #[error("job already exists with a different contract")]
    IdempotencyConflict,
    #[error("job not found")]
    JobNotFound,
    #[error("lease is missing, expired, or fenced by a newer worker")]
    LeaseLost,
    #[error("operation was cancelled")]
    Cancelled,
    #[error("verification proof is invalid or does not match the sealed output")]
    InvalidProof,
    #[error("integrity check failed: {0}")]
    Integrity(String),
    #[error("storage error: {0}")]
    Storage(#[from] rusqlite::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("serialization error: {0}")]
    Serialization(#[from] serde_json::Error),
    #[error("cryptographic operation failed")]
    Crypto,
}
