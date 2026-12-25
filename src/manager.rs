//! [`JobManager`]: concurrency-bounded orchestration of download jobs.
//!
//! Owns the in-memory job table, the per-job worker-run registry (a
//! monotonic generation plus a `CancellationToken` each), the semaphore
//! bounding concurrent pipelines, and the persistence policy. Worker
//! execution lives in [`pipeline`]; pause/resume/delete in [`controls`];
//! record transitions and run bookkeeping in [`transitions`]; staging and
//! payload cleanup for deleted jobs in [`cleanup`]. Lock guards
//! are never held across `.await` points, and `persist` serializes its
//! snapshot + save so a late worker write cannot resurrect a deleted job.

use std::{
    collections::HashMap,
    sync::{Arc, atomic::AtomicU64},
};

use chrono::Utc;
use tokio::sync::{RwLock, Semaphore};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    config::{DownloadConfig, PathsConfig},
    domain::{DiskSpace, DownloadProgress, JobId, JobPhase, JobRecord, TorrentStatus},
    error::Result,
    traits::{Downloader, Notifier, StateStore, TorrentBuilder, TorrentEngine},
};

mod cleanup;
mod controls;
mod input;
mod pipeline;
mod transitions;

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
    /// Live in-memory download telemetry per job (in-flight only; absent for
    /// queued, paused-forever, failed, and seeding jobs).
    pub progress: HashMap<JobId, DownloadProgress>,
}

/// The shared mutable job state: the record table, one active worker run per
/// job, and the live download progress per in-flight job, guarded by a single
/// lock so transitions and deletions serialize.
pub(crate) struct JobTable {
    pub(crate) jobs: HashMap<JobId, JobRecord>,
    pub(crate) runs: HashMap<JobId, Run>,
    pub(crate) live_progress: HashMap<JobId, DownloadProgress>,
}

/// One worker execution for a single job.
pub(crate) struct Run {
    pub(crate) generation: u64,
    pub(crate) token: CancellationToken,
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
    table: Arc<RwLock<JobTable>>,
    persist_lock: Arc<tokio::sync::Mutex<()>>,
    next_generation: Arc<AtomicU64>,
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
            table: Arc::new(RwLock::new(JobTable {
                jobs: HashMap::new(),
                runs: HashMap::new(),
                live_progress: HashMap::new(),
            })),
            persist_lock: Arc::new(tokio::sync::Mutex::new(())),
            next_generation: Arc::new(AtomicU64::new(0)),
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
            let mut table = self.table.write().await;
            for mut record in records {
                if matches!(
                    record.phase,
                    JobPhase::Queued | JobPhase::Downloading | JobPhase::Hashing
                ) {
                    record.phase = JobPhase::Paused;
                    record.updated_at = now;
                    changed = true;
                }
                table.jobs.insert(record.id, record);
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
        self.enqueue_with(urls, output_name, JobPhase::Queued).await
    }

    /// Like [`enqueue`](Self::enqueue), but the job lands in `Paused`, unspawned.
    pub async fn enqueue_paused(
        &self,
        urls: Vec<String>,
        output_name: Option<String>,
    ) -> Result<JobRecord> {
        self.enqueue_with(urls, output_name, JobPhase::Paused).await
    }

    async fn enqueue_with(
        &self,
        urls: Vec<String>,
        output_name: Option<String>,
        phase: JobPhase,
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
            phase,
            downloaded_bytes: 0,
            total_bytes: None,
            info_hash: None,
            torrent_path: None,
            magnet_link: None,
            error: None,
            created_at: now,
            updated_at: now,
        };
        // The run is registered before the record becomes visible in
        // `table.jobs` and before `persist().await` yields, so a concurrent
        // reader never sees the job without its run; a `Paused` enqueue
        // registers no run and spawns no worker.
        let mut run = None;
        if phase == JobPhase::Queued {
            run = Some(self.register_run(id).await);
        }
        self.table.write().await.jobs.insert(id, record.clone());
        if let Err(err) = self.persist().await {
            let mut table = self.table.write().await;
            table.jobs.remove(&id);
            table.runs.remove(&id);
            return Err(err);
        }
        if let Some((generation, token)) = run {
            tokio::spawn(pipeline::run(self.clone(), id, generation, token));
        }
        Ok(record)
    }

    pub async fn get_job(&self, job_id: JobId) -> Option<JobRecord> {
        self.table.read().await.jobs.get(&job_id).cloned()
    }

    /// The live in-memory download telemetry for a job, if a progress tick
    /// has been reported and the job has not since settled into hashing,
    /// seeding, failed, or been deleted. Purely in-memory: never persisted.
    pub async fn get_progress(&self, job_id: JobId) -> Option<DownloadProgress> {
        self.table.read().await.live_progress.get(&job_id).copied()
    }

    /// Best-effort live Transmission status lookup for a single torrent hash.
    pub async fn get_torrent(&self, info_hash: &str) -> Option<TorrentStatus> {
        self.engine.get_torrent(info_hash).await.ok().flatten()
    }

    /// All jobs ordered by creation time.
    pub async fn list_jobs(&self) -> Vec<JobRecord> {
        self.sorted_jobs().await
    }

    /// Joins the job table with a live Transmission listing (errors captured
    /// as text) and a free-disk probe of `downloads_dir` (off the async
    /// runtime, since `statvfs` blocks).
    pub async fn status_snapshot(&self) -> StatusSnapshot {
        // One scoped read: the sorted jobs and the live telemetry share a
        // consistent snapshot, and the guard drops before the engine round-trip.
        let (jobs, progress) = {
            let table = self.table.read().await;
            let mut jobs: Vec<JobRecord> = table.jobs.values().cloned().collect();
            jobs.sort_by_key(|job| job.created_at);
            (jobs, table.live_progress.clone())
        };
        let (torrents, torrents_error) = match self.engine.list_torrents().await {
            Ok(torrents) => (torrents, None),
            Err(err) => (Vec::new(), Some(err.to_string())),
        };
        let downloader = Arc::clone(&self.downloader);
        let downloads_dir = self.paths.downloads_dir.clone();
        let disk =
            tokio::task::spawn_blocking(move || downloader.available_space(&downloads_dir).ok())
                .await
                .ok()
                .flatten();
        StatusSnapshot {
            jobs,
            torrents,
            torrents_error,
            disk,
            progress,
        }
    }

    /// Cancels every active worker token so in-flight pipelines unwind at
    /// their next cancellation checkpoint (graceful shutdown).
    pub async fn shutdown(&self) {
        let table = self.table.write().await;
        for run in table.runs.values() {
            run.token.cancel();
        }
    }

    // ---- crate-internal helpers shared with `pipeline` and `controls` ----

    /// Snapshots the whole job table (sorted by creation time) and saves it.
    /// Serialized by `persist_lock` so a late save cannot resurrect a deleted record.
    pub(crate) async fn persist(&self) -> Result<()> {
        let _guard = self.persist_lock.lock().await;
        let jobs = {
            let table = self.table.read().await;
            let mut jobs: Vec<JobRecord> = table.jobs.values().cloned().collect();
            jobs.sort_by_key(|job| job.created_at);
            jobs
        };
        self.store.save(&jobs).await
    }

    async fn sorted_jobs(&self) -> Vec<JobRecord> {
        let table = self.table.read().await;
        let mut jobs: Vec<JobRecord> = table.jobs.values().cloned().collect();
        jobs.sort_by_key(|job| job.created_at);
        jobs
    }
}
