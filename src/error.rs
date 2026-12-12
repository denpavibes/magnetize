use std::path::PathBuf;
use thiserror::Error;

pub type Result<T> = std::result::Result<T, MagnetizeError>;

/// Formats a byte count with binary steps and SI-ish unit labels.
pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// Renders the required/available sides of an [`MagnetizeError::InsufficientDiskSpace`]
/// in human-readable units. When both sides round to the *same* label (e.g. 3.1 GB
/// vs 3.1 GB) yet the requirement still exceeds what is available, the shortfall is
/// appended so the message never reads as a contradiction.
fn disk_space_summary(required_bytes: u64, available_bytes: u64) -> String {
    let required = human_bytes(required_bytes);
    let available = human_bytes(available_bytes);
    if required == available && required_bytes > available_bytes {
        format!(
            "required {required}, available {available} (short by {})",
            human_bytes(required_bytes.saturating_sub(available_bytes))
        )
    } else {
        format!("required {required}, available {available}")
    }
}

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

    #[error(
        "insufficient disk space: {}",
        disk_space_summary(*required_bytes, *available_bytes)
    )]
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

    #[test]
    fn disk_space_error_keeps_small_byte_values_raw() {
        let err = MagnetizeError::InsufficientDiskSpace {
            required_bytes: 512,
            available_bytes: 128,
        };
        assert_eq!(
            err.to_string(),
            "insufficient disk space: required 512 B, available 128 B"
        );
    }

    #[test]
    fn disk_space_error_formats_distinct_sizes_human_readable() {
        let err = MagnetizeError::InsufficientDiskSpace {
            required_bytes: 5_200_000_000,
            available_bytes: 2_000_000_000,
        };
        assert_eq!(
            err.to_string(),
            "insufficient disk space: required 4.8 GB, available 1.9 GB"
        );
    }

    #[test]
    fn disk_space_error_appends_shortfall_when_rounded_sizes_collide() {
        let err = MagnetizeError::InsufficientDiskSpace {
            required_bytes: 3_342_311_424,
            available_bytes: 3_288_141_824,
        };
        assert_eq!(
            err.to_string(),
            "insufficient disk space: required 3.1 GB, available 3.1 GB (short by 51.7 MB)"
        );
    }

    #[test]
    fn human_bytes_scales_with_binary_steps() {
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(1024), "1.0 KB");
        assert_eq!(human_bytes(1536), "1.5 KB");
        assert_eq!(human_bytes(1024 * 1024), "1.0 MB");
        assert_eq!(human_bytes(u64::MAX), "16777216.0 TB");
    }
}
