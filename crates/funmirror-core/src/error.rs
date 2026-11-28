//! Error types for `funmirror-core`.

use thiserror::Error;

/// Result alias for `funmirror-core`.
pub type Result<T> = std::result::Result<T, MirrorError>;

/// Errors returned by mirroring, platform API, git transport, or state operations.
#[derive(Debug, Error)]
pub enum MirrorError {
    /// Unknown or unsupported hosting platform name.
    #[error("unknown platform: {0:?}")]
    InvalidPlatform(String),

    /// Invalid configuration or incompatible option combination.
    #[error("{0}")]
    InvalidConfig(String),

    /// A platform does not implement the requested release operation.
    #[error("{0}")]
    ReleasesUnsupported(String),

    /// HTTP transport error.
    #[error("http error: {0}")]
    Http(#[from] reqwest::Error),

    /// Unexpected non-success HTTP response from a hosting platform API.
    #[error("{platform} API error ({status}): {message}")]
    Api {
        platform: String,
        status: u16,
        message: String,
    },

    /// A `git` subprocess failed or timed out.
    #[error("git command failed ({cmd}): {stderr}")]
    Git {
        cmd: String,
        status: Option<i32>,
        stderr: String,
    },

    /// Filesystem I/O error.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    /// JSON serialization or deserialization error.
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    /// Miscellaneous runtime error.
    #[error("{0}")]
    Other(String),
}
