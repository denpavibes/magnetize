use std::path::PathBuf;
use thiserror::Error;

pub type Result<T> = std::result::Result<T, MagnetizeError>;

#[derive(Debug, Error)]
pub enum MagnetizeError {
    #[error("configuration error: {0}")]
    Config(String),

    #[error("invalid input: {0}")]
    InvalidInput(String),

    #[error("filesystem error at '{path}': {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("HTTP download error: {0}")]
    Http(String),

    #[error("torrent build error: {0}")]
    Torrent(String),

    #[error("Transmission RPC error: {0}")]
    Transmission(String),

    #[error("insufficient disk space: required {required_bytes} B, available {available_bytes} B")]
    InsufficientDiskSpace {
        required_bytes: u64,
        available_bytes: u64,
    },

    #[error("job '{0}' not found")]
    NotFound(String),

    #[error("operation cancelled")]
    Cancelled,

    #[error("notification delivery failed: {0}")]
    Notification(String),
}

impl MagnetizeError {
    pub fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_error_variants() {
        let io_err = MagnetizeError::io(
            "/tmp/test",
            std::io::Error::new(std::io::ErrorKind::NotFound, "missing"),
        );
        assert!(io_err.to_string().contains("/tmp/test"));

        let space_err = MagnetizeError::InsufficientDiskSpace {
            required_bytes: 100,
            available_bytes: 50,
        };
        assert_eq!(
            space_err.to_string(),
            "insufficient disk space: required 100 B, available 50 B"
        );
    }
}
