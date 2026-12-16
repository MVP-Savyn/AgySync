use std::path::PathBuf;
use thiserror::Error;

pub type Result<T> = std::result::Result<T, AgySyncError>;

#[derive(Debug, Error)]
pub enum AgySyncError {
    #[error("I/O error at {path}: {source}")]
    IoPath {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Configuration error: {0}")]
    Config(String),

    #[error("TOML serialization/deserialization error: {0}")]
    Toml(String),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("Invalid JSON detected after path mapping in {path}: {reason}")]
    InvalidJsonAfterMapping { path: PathBuf, reason: String },

    #[error("Invalid regex pattern '{pattern}': {source}")]
    InvalidRegex {
        pattern: String,
        #[source]
        source: regex::Error,
    },

    #[error("Sync lock is currently held by another process: {0}")]
    LockBusy(PathBuf),

    #[error("Git operation failed: {0}")]
    Git(String),

    #[error("Authentication error: {0}")]
    Auth(String),

    #[error("Hooks error: {0}")]
    Hook(String),

    #[error("SQLite sync error: {0}")]
    Sqlite(String),

    #[error("Project bundle/transfer error: {0}")]
    Transfer(String),
}

impl AgySyncError {
    pub fn io_path(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::IoPath {
            path: path.into(),
            source,
        }
    }
}
