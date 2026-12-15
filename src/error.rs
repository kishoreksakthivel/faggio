use thiserror::Error;

/// Structured errors returned by the `faggio` core library.
#[derive(Debug, Error)]
pub enum FaggioError {
    /// Filesystem or operating system I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// JSON serialization or deserialization error.
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    /// Requested repository hash is not present in the registry.
    #[error("repository not registered: {0}")]
    RepoNotRegistered(String),

    /// Invalid or unresolvable path relative to repository root.
    #[error("invalid path: {0}")]
    InvalidPath(String),

    /// File extension or target language is not supported.
    #[error("unsupported language: {0}")]
    UnsupportedLanguage(String),

    /// Parser initialization or execution failure.
    #[error("parse failure: {0}")]
    ParseFailure(String),

    /// Source content or path could not be decoded as valid UTF-8.
    #[error("invalid UTF-8: {0}")]
    InvalidUtf8(String),

    /// SQLite database or query error.
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    /// Graph indexing or traversal error.
    #[error("graph error: {0}")]
    GraphError(String),
}
