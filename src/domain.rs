use std::fmt;
use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub type JobId = Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobPhase {
    Queued,
    Downloading,
    Paused,
    Hashing,
    Seeding,
    Failed,
}

impl fmt::Display for JobPhase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            Self::Queued => "queued",
            Self::Downloading => "downloading",
            Self::Paused => "paused",
            Self::Hashing => "hashing",
            Self::Seeding => "seeding",
            Self::Failed => "failed",
        };
        f.write_str(label)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadProgress {
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub speed_bps: u64,
    /// Bundle members fully completed before the file being streamed — the
    /// 0-based index of the active file while a download is in flight.
    pub completed_files: usize,
    /// Total number of URLs in the job (always at least 1).
    pub total_files: usize,
    /// Bytes written so far for the file being streamed.
    pub current_file_bytes: u64,
    /// Known total of the file being streamed (`None` when chunked/unknown).
    pub current_file_total: Option<u64>,
}

impl DownloadProgress {
    pub fn percent(&self) -> Option<f64> {
        let total = self.total_bytes?;
        if total == 0 {
            return Some(100.0);
        }
        Some(((self.downloaded_bytes as f64 / total as f64) * 100.0).min(100.0))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobRecord {
    pub id: JobId,
    pub name: String,
    pub urls: Vec<String>,
    pub phase: JobPhase,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub info_hash: Option<String>,
    pub torrent_path: Option<PathBuf>,
    pub magnet_link: Option<String>,
    pub error: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TorrentArtifact {
    pub info_hash: String,
    pub torrent_path: PathBuf,
    pub magnet_link: String,
    pub piece_count: usize,
    pub total_size: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransmissionState {
    Stopped,
    CheckWait,
    Checking,
    DownloadWait,
    Downloading,
    SeedWait,
    Seeding,
    Unknown(i64),
}

#[derive(Debug, Clone, PartialEq)]
pub struct TorrentStatus {
    pub id: i64,
    pub hash: String,
    pub name: String,
    pub state: TransmissionState,
    pub percent_done: f64,
    pub total_size: u64,
    pub uploaded_ever: u64,
    pub rate_upload: u64,
    pub peers_connected: i64,
    pub error_string: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskSpace {
    pub available_bytes: u64,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notification {
    DownloadStarted {
        job_id: JobId,
        name: String,
        urls: Vec<String>,
    },
    DownloadFailed {
        job_id: JobId,
        name: String,
        reason: String,
    },
    TorrentReady {
        job_id: JobId,
        name: String,
        magnet_link: String,
        torrent_path: PathBuf,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_phase_displays_lowercase_labels() {
        assert_eq!(JobPhase::Queued.to_string(), "queued");
        assert_eq!(JobPhase::Downloading.to_string(), "downloading");
        assert_eq!(JobPhase::Paused.to_string(), "paused");
        assert_eq!(JobPhase::Hashing.to_string(), "hashing");
        assert_eq!(JobPhase::Seeding.to_string(), "seeding");
        assert_eq!(JobPhase::Failed.to_string(), "failed");
    }

    #[test]
    fn download_progress_calculates_percentage() {
        let half = DownloadProgress {
            downloaded_bytes: 50,
            total_bytes: Some(100),
            speed_bps: 1024,
            completed_files: 0,
            total_files: 1,
            current_file_bytes: 50,
            current_file_total: Some(100),
        };
        assert_eq!(half.percent(), Some(50.0));

        let unknown = DownloadProgress {
            downloaded_bytes: 50,
            total_bytes: None,
            speed_bps: 0,
            completed_files: 1,
            total_files: 3,
            current_file_bytes: 50,
            current_file_total: None,
        };
        assert_eq!(unknown.percent(), None);

        let empty = DownloadProgress {
            downloaded_bytes: 0,
            total_bytes: Some(0),
            speed_bps: 0,
            completed_files: 0,
            total_files: 1,
            current_file_bytes: 0,
            current_file_total: Some(0),
        };
        assert_eq!(empty.percent(), Some(100.0));
    }

    #[test]
    fn job_record_round_trips_json() {
        let now = Utc::now();
        let record = JobRecord {
            id: Uuid::new_v4(),
            name: "model.gguf".to_string(),
            urls: vec!["https://example.com/model.gguf".to_string()],
            phase: JobPhase::Queued,
            downloaded_bytes: 0,
            total_bytes: Some(1024),
            info_hash: None,
            torrent_path: None,
            magnet_link: None,
            error: None,
            created_at: now,
            updated_at: now,
        };

        let json = serde_json::to_string(&record).expect("serialize job record");
        let parsed: JobRecord = serde_json::from_str(&json).expect("deserialize job record");
        assert_eq!(parsed, record);
    }
}
