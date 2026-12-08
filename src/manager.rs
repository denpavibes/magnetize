//! [`JobManager`]: concurrency-bounded orchestration of download jobs.
//!
//! Owns the in-memory job table, the per-job `CancellationToken` map, the
//! semaphore bounding concurrent pipelines, and the persistence policy.
//! Worker execution lives in [`pipeline`]; pause/resume/delete in [`controls`].
//! Lock guards are never held across `.await` points.

use std::{collections::HashMap, sync::Arc};

use chrono::Utc;
use tokio::sync::{RwLock, Semaphore};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    config::{DownloadConfig, PathsConfig},
    domain::{
        DiskSpace, DownloadProgress, JobId, JobPhase, JobRecord, Notification, TorrentArtifact,
        TorrentStatus,
    },
    error::{MagnetizeError, Result},
    traits::{Downloader, Notifier, StateStore, TorrentBuilder, TorrentEngine},
};

mod controls;
mod input;
mod pipeline;

use input::{derive_name, validate_output_name, validate_urls};

/// Immutable configuration slice handed to [`JobManager::new`].
#[derive(Debug, Clone)]
pub struct ManagerConfig {
    pub paths: PathsConfig,
    pub download: DownloadConfig,
    pub peer_port: u16,
    pub public_ip: Option<String>,
}

/// A point-in-time view of jobs, live Transmission torrents, and local disk.
#[derive(Debug, Clone)]
pub struct StatusSnapshot {
    pub jobs: Vec<JobRecord>,
    pub torrents: Vec<TorrentStatus>,
    pub torrents_error: Option<String>,
    pub disk: Option<DiskSpace>,
}

/// Cloneable handle around the shared job table and the I/O trait objects.
#[derive(Clone)]
pub struct JobManager {
    store: Arc<dyn StateStore>,
    downloader: Arc<dyn Downloader>,
    builder: Arc<dyn TorrentBuilder>,
    engine: Arc<dyn TorrentEngine>,
    notifier: Arc<dyn Notifier>,
    paths: PathsConfig,
    download: DownloadConfig,
    peer_port: u16,
    public_ip: Option<String>,
    semaphore: Arc<Semaphore>,
    jobs: Arc<RwLock<HashMap<JobId, JobRecord>>>,
    tokens: Arc<RwLock<HashMap<JobId, CancellationToken>>>,
}

impl JobManager {
    pub fn new(
        store: Arc<dyn StateStore>,
        downloader: Arc<dyn Downloader>,
        builder: Arc<dyn TorrentBuilder>,
        engine: Arc<dyn TorrentEngine>,
        notifier: Arc<dyn Notifier>,
        config: ManagerConfig,
    ) -> Self {
        let permits = config.download.max_concurrent.max(1);
        Self {
            store,
            downloader,
            builder,
            engine,
            notifier,
            paths: config.paths,
            download: config.download,
            peer_port: config.peer_port,
            public_ip: config.public_ip,
            semaphore: Arc::new(Semaphore::new(permits)),
            jobs: Arc::new(RwLock::new(HashMap::new())),
            tokens: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// Startup recovery: rehydrate persisted records, demoting stale in-flight
    /// phases (`Queued`/`Downloading`/`Hashing`) to `Paused` so nothing
    /// resumes unattended and no worker is resurrected.
    pub async fn recover(&self) -> Result<()> {
        let records = self.store.load().await?;
        let now = Utc::now();
        let mut changed = false;
        {
            let mut jobs = self.jobs.write().await;
            for mut record in records {
                if matches!(
                    record.phase,
                    JobPhase::Queued | JobPhase::Downloading | JobPhase::Hashing
                ) {
                    record.phase = JobPhase::Paused;
                    record.updated_at = now;
                    changed = true;
                }
                jobs.insert(record.id, record);
            }
        }
        if changed {
            self.persist().await?;
        }
        Ok(())
    }

    /// Validates the URLs (and optional output name), registers the job as
    /// `Queued`, persists, and spawns its worker pipeline.
    pub async fn enqueue(
        &self,
        urls: Vec<String>,
        output_name: Option<String>,
    ) -> Result<JobRecord> {
        validate_urls(&urls)?;
        let id = Uuid::new_v4();
        let name = match output_name {
            Some(name) => validate_output_name(&name)?,
            None => derive_name(&urls, id),
        };
        let now = Utc::now();
        let record = JobRecord {
            id,
            name,
            urls,
            phase: JobPhase::Queued,
            downloaded_bytes: 0,
            total_bytes: None,
            info_hash: None,
            torrent_path: None,
            magnet_link: None,
            error: None,
            created_at: now,
            updated_at: now,
        };
        {
            self.jobs.write().await.insert(id, record.clone());
            self.tokens
                .write()
                .await
                .insert(id, CancellationToken::new());
        }
        if let Err(err) = self.persist().await {
            self.jobs.write().await.remove(&id);
            self.tokens.write().await.remove(&id);
            return Err(err);
        }
        tokio::spawn(pipeline::run(self.clone(), id));
        Ok(record)
    }

    pub async fn get_job(&self, job_id: JobId) -> Option<JobRecord> {
        self.jobs.read().await.get(&job_id).cloned()
    }

    /// All jobs ordered by creation time.
    pub async fn list_jobs(&self) -> Vec<JobRecord> {
        self.sorted_jobs().await
    }

    /// Joins the job table with a live Transmission listing (errors captured
    /// as text) and a free-disk probe of `downloads_dir`.
    pub async fn status_snapshot(&self) -> StatusSnapshot {
        let jobs = self.sorted_jobs().await;
        let (torrents, torrents_error) = match self.engine.list_torrents().await {
            Ok(torrents) => (torrents, None),
            Err(err) => (Vec::new(), Some(err.to_string())),
        };
        let disk = self
            .downloader
            .available_space(&self.paths.downloads_dir)
            .ok();
        StatusSnapshot {
            jobs,
            torrents,
            torrents_error,
            disk,
        }
    }

    /// Cancels every active worker token so in-flight pipelines unwind at
    /// their next cancellation checkpoint (graceful shutdown).
    pub async fn shutdown(&self) {
        for token in self.tokens.write().await.values() {
            token.cancel();
        }
    }

    // ---- crate-internal helpers shared with `pipeline` and `controls` ----

    pub(crate) async fn token_for(&self, job_id: JobId) -> Option<CancellationToken> {
        self.tokens.read().await.get(&job_id).cloned()
    }

    /// Snapshots the whole job table (sorted by creation time) and saves it.
    pub(crate) async fn persist(&self) -> Result<()> {
        let jobs = {
            let mut jobs: Vec<JobRecord> = self.jobs.read().await.values().cloned().collect();
            jobs.sort_by_key(|job| job.created_at);
            jobs
        };
        self.store.save(&jobs).await
    }

    async fn sorted_jobs(&self) -> Vec<JobRecord> {
        let mut jobs: Vec<JobRecord> = self.jobs.read().await.values().cloned().collect();
        jobs.sort_by_key(|job| job.created_at);
        jobs
    }

    /// Transitions a job's phase, clearing a stale error on non-failure
    /// phases. Returns `None` when the job was deleted mid-flight.
    pub(crate) async fn set_phase(&self, job_id: JobId, phase: JobPhase) -> Option<JobRecord> {
        let mut jobs = self.jobs.write().await;
        let job = jobs.get_mut(&job_id)?;
        job.phase = phase;
        if !matches!(phase, JobPhase::Failed) {
            job.error = None;
        }
        job.updated_at = Utc::now();
        Some(job.clone())
    }

    /// Marks a job as hashing, optionally renaming it to the finalized
    /// payload's file name once the download completed.
    pub(crate) async fn begin_hashing(
        &self,
        job_id: JobId,
        new_name: Option<&str>,
    ) -> Option<JobRecord> {
        let mut jobs = self.jobs.write().await;
        let job = jobs.get_mut(&job_id)?;
        if let Some(name) = new_name {
            job.name = name.to_owned();
        }
        job.phase = JobPhase::Hashing;
        job.error = None;
        job.updated_at = Utc::now();
        Some(job.clone())
    }

    pub(crate) async fn mark_failed(&self, job_id: JobId, reason: String) -> Option<JobRecord> {
        let mut jobs = self.jobs.write().await;
        let job = jobs.get_mut(&job_id)?;
        job.phase = JobPhase::Failed;
        job.error = Some(reason);
        job.updated_at = Utc::now();
        Some(job.clone())
    }

    pub(crate) async fn mark_seeded(
        &self,
        job_id: JobId,
        artifact: &TorrentArtifact,
    ) -> Option<JobRecord> {
        let mut jobs = self.jobs.write().await;
        let job = jobs.get_mut(&job_id)?;
        job.phase = JobPhase::Seeding;
        job.info_hash = Some(artifact.info_hash.clone());
        job.torrent_path = Some(artifact.torrent_path.clone());
        job.magnet_link = Some(artifact.magnet_link.clone());
        job.error = None;
        job.updated_at = Utc::now();
        Some(job.clone())
    }

    /// Folds downloader progress into the in-memory record (no persist; the
    /// next phase transition writes state).
    pub(crate) async fn apply_progress(&self, job_id: JobId, progress: &DownloadProgress) {
        let mut jobs = self.jobs.write().await;
        if let Some(job) = jobs.get_mut(&job_id) {
            job.downloaded_bytes = progress.downloaded_bytes;
            if progress.total_bytes.is_some() {
                job.total_bytes = progress.total_bytes;
            }
        }
    }

    /// Best-effort notification: delivery failures are logged, never fatal.
    pub(crate) async fn notify(&self, notification: Notification) {
        if let Err(err) = self.notifier.notify(notification).await {
            tracing::warn!(%err, "notification delivery failed");
        }
    }

    pub(crate) fn not_found(job_id: JobId) -> MagnetizeError {
        MagnetizeError::NotFound(job_id.simple().to_string())
    }
}
