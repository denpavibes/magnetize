use std::path::{Path, PathBuf};

use async_trait::async_trait;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::domain::{
    DiskSpace, DownloadProgress, JobRecord, Notification, TorrentArtifact, TorrentStatus,
};
use crate::error::Result;

/// Persists in-flight and paused job metadata atomically across restarts.
#[async_trait]
pub trait StateStore: Send + Sync {
    async fn load(&self) -> Result<Vec<JobRecord>>;
    async fn save(&self, jobs: &[JobRecord]) -> Result<()>;
}

/// Downloads single or multi-URL payloads with `.part` resume and cancellation.
#[async_trait]
pub trait Downloader: Send + Sync {
    async fn download_job(
        &self,
        urls: &[String],
        staging_dir: &Path,
        downloads_dir: &Path,
        output_name: Option<&str>,
        cancel: CancellationToken,
        progress_tx: mpsc::Sender<DownloadProgress>,
    ) -> Result<PathBuf>;

    /// Deterministically removes a job's staging root (its `<index>.part`
    /// leftovers) using the same staging-key derivation as [`Self::download_job`],
    /// tolerating a root that is already gone.
    async fn cleanup_staging(
        &self,
        urls: &[String],
        staging_dir: &Path,
        output_name: Option<&str>,
    ) -> Result<()>;

    fn available_space(&self, path: &Path) -> Result<DiskSpace>;
}

/// Builds a trackerless v1 `.torrent` file and magnet URI from a staged payload.
#[async_trait]
pub trait TorrentBuilder: Send + Sync {
    async fn build(
        &self,
        payload_path: &Path,
        torrents_dir: &Path,
        piece_size_kib: u32,
        public_ip: Option<&str>,
        peer_port: u16,
    ) -> Result<TorrentArtifact>;
}

/// Controls a Transmission daemon over its JSON-RPC endpoint.
#[async_trait]
pub trait TorrentEngine: Send + Sync {
    async fn add_torrent(&self, torrent_bytes: &[u8], download_dir: &Path) -> Result<String>;
    async fn list_torrents(&self) -> Result<Vec<TorrentStatus>>;
    async fn get_torrent(&self, hash: &str) -> Result<Option<TorrentStatus>>;
    async fn start_torrent(&self, hash: &str) -> Result<()>;
    async fn stop_torrent(&self, hash: &str) -> Result<()>;
    async fn verify_torrent(&self, hash: &str) -> Result<()>;
    async fn remove_torrent(&self, hash: &str, delete_local_data: bool) -> Result<()>;
}

/// Dispatches lifecycle alerts (start, failure, torrent ready + document).
#[async_trait]
pub trait Notifier: Send + Sync {
    async fn notify(&self, notification: Notification) -> Result<()>;
}
