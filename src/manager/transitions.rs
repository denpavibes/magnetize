//! Record transitions and worker-run bookkeeping for [`JobManager`].
//!
//! Every worker execution is a numbered *run*: a monotonic generation plus
//! its own `CancellationToken`, registered in the shared [`JobTable`]. The
//! guarded transitions here only apply while the calling worker's generation
//! is still the active one (and, for forward transitions, while the token is
//! still live), so a stale, paused, or deleted job's worker can never
//! clobber newer state. Plain [`JobManager::set_phase`] stays unguarded for
//! the control operations (`pause` / `resume`).

use std::sync::atomic::Ordering;

use chrono::Utc;
use tokio_util::sync::CancellationToken;

use super::{JobManager, JobTable, Run};
use crate::{
    domain::{DownloadProgress, JobId, JobPhase, JobRecord, Notification, TorrentArtifact},
    error::MagnetizeError,
};

/// Zeroes the live download speed of a job that just settled into `Paused`,
/// so a paused card keeps its position without a stale rate readout.
fn zero_paused_speed(table: &mut JobTable, job_id: JobId) {
    if let Some(progress) = table.live_progress.get_mut(&job_id) {
        progress.speed_bps = 0;
    }
}

impl JobManager {
    /// Registers a fresh worker run for `job_id`, cancelling any previous
    /// run's token so an old worker unwinds at its next checkpoint.
    pub(crate) async fn register_run(&self, job_id: JobId) -> (u64, CancellationToken) {
        let generation = self.next_generation.fetch_add(1, Ordering::SeqCst);
        let token = CancellationToken::new();
        let mut table = self.table.write().await;
        let replaced = table.runs.insert(
            job_id,
            Run {
                generation,
                token: token.clone(),
            },
        );
        if let Some(previous) = replaced {
            previous.token.cancel();
        }
        (generation, token)
    }

    /// Retires the run bookkeeping when the entry still belongs to this
    /// worker's generation (a resumed job's newer entry is kept).
    pub(crate) async fn finish_run(&self, job_id: JobId, generation: u64) {
        let mut table = self.table.write().await;
        let retired = table
            .runs
            .get(&job_id)
            .is_none_or(|run| run.generation == generation);
        if retired {
            table.runs.remove(&job_id);
        }
    }

    /// True while `generation` is still the active worker run for `job_id`.
    pub(crate) async fn is_current_run(&self, job_id: JobId, generation: u64) -> bool {
        self.table
            .read()
            .await
            .runs
            .get(&job_id)
            .is_some_and(|run| run.generation == generation)
    }

    /// The cancellation token of the job's currently active run, if any.
    pub(crate) async fn token_for(&self, job_id: JobId) -> Option<CancellationToken> {
        self.table
            .read()
            .await
            .runs
            .get(&job_id)
            .map(|run| run.token.clone())
    }

    /// Transitions a job's phase (control path), clearing a stale error on
    /// non-failure phases. Returns `None` when the job was deleted.
    pub(crate) async fn set_phase(&self, job_id: JobId, phase: JobPhase) -> Option<JobRecord> {
        let mut table = self.table.write().await;
        let job = table.jobs.get_mut(&job_id)?;
        job.phase = phase;
        if !matches!(phase, JobPhase::Failed) {
            job.error = None;
        }
        job.updated_at = Utc::now();
        let record = job.clone();
        if phase == JobPhase::Paused {
            zero_paused_speed(&mut table, job_id);
        }
        Some(record)
    }

    /// Worker forward transition: applies only while this generation is the
    /// active run AND its token is still live, so a `pause` that raced the
    /// transition cannot be clobbered back into the forward phase.
    pub(crate) async fn advance(
        &self,
        job_id: JobId,
        generation: u64,
        phase: JobPhase,
    ) -> Option<JobRecord> {
        let mut table = self.table.write().await;
        let run = table.runs.get(&job_id)?;
        if run.generation != generation || run.token.is_cancelled() {
            return None;
        }
        let job = table.jobs.get_mut(&job_id)?;
        job.phase = phase;
        job.error = None;
        job.updated_at = Utc::now();
        Some(job.clone())
    }

    /// Worker settle transition after cooperative cancellation: applies only
    /// while this generation is still the active run (deleted and resumed
    /// jobs keep their newer state).
    pub(crate) async fn settle_phase(
        &self,
        job_id: JobId,
        generation: u64,
        phase: JobPhase,
    ) -> Option<JobRecord> {
        let mut table = self.table.write().await;
        if table.runs.get(&job_id)?.generation != generation {
            return None;
        }
        let job = table.jobs.get_mut(&job_id)?;
        job.phase = phase;
        job.error = None;
        job.updated_at = Utc::now();
        let record = job.clone();
        if phase == JobPhase::Paused {
            zero_paused_speed(&mut table, job_id);
        }
        Some(record)
    }

    /// Marks a job as hashing (generation-guarded), optionally renaming it to
    /// the finalized payload's file name once the download completed.
    pub(crate) async fn begin_hashing(
        &self,
        job_id: JobId,
        generation: u64,
        new_name: Option<&str>,
    ) -> Option<JobRecord> {
        let mut table = self.table.write().await;
        let run = table.runs.get(&job_id)?;
        if run.generation != generation || run.token.is_cancelled() {
            return None;
        }
        let job = table.jobs.get_mut(&job_id)?;
        if let Some(name) = new_name {
            job.name = name.to_owned();
        }
        job.phase = JobPhase::Hashing;
        job.error = None;
        job.updated_at = Utc::now();
        let record = job.clone();
        // The download is over: live telemetry ends here.
        table.live_progress.remove(&job_id);
        Some(record)
    }

    /// Marks a job as failed (generation-guarded), keeping the reason.
    pub(crate) async fn mark_failed(
        &self,
        job_id: JobId,
        generation: u64,
        reason: String,
    ) -> Option<JobRecord> {
        let mut table = self.table.write().await;
        let run = table.runs.get(&job_id)?;
        if run.generation != generation || run.token.is_cancelled() {
            return None;
        }
        let job = table.jobs.get_mut(&job_id)?;
        job.phase = JobPhase::Failed;
        job.error = Some(reason);
        job.updated_at = Utc::now();
        let record = job.clone();
        table.live_progress.remove(&job_id);
        Some(record)
    }

    /// Marks a job as seeding with its finished artifact (generation-guarded).
    pub(crate) async fn mark_seeded(
        &self,
        job_id: JobId,
        generation: u64,
        artifact: &TorrentArtifact,
    ) -> Option<JobRecord> {
        let mut table = self.table.write().await;
        let run = table.runs.get(&job_id)?;
        if run.generation != generation || run.token.is_cancelled() {
            return None;
        }
        let job = table.jobs.get_mut(&job_id)?;
        job.phase = JobPhase::Seeding;
        job.info_hash = Some(artifact.info_hash.clone());
        job.torrent_path = Some(artifact.torrent_path.clone());
        job.magnet_link = Some(artifact.magnet_link.clone());
        // The finished artifact is the source of truth for the payload size,
        // so a multi-file bundle's full size lands in `state.json` even when
        // the last progress tick only saw a partial byte count.
        job.downloaded_bytes = artifact.total_size;
        job.total_bytes = Some(artifact.total_size);
        job.error = None;
        job.updated_at = Utc::now();
        let record = job.clone();
        table.live_progress.remove(&job_id);
        Some(record)
    }

    /// Folds downloader progress into the in-memory record (no persist; the
    /// next phase transition writes state) and mirrors the tick into the
    /// live-telemetry table the bot UI renders bars and speeds from — but
    /// only while the tick's worker run is still the active, non-cancelled
    /// generation and the job is `Downloading`, so a late tick from a
    /// paused, cancelled, or superseded worker can never revive a stale
    /// speed or byte counter.
    pub(crate) async fn apply_progress(
        &self,
        job_id: JobId,
        generation: u64,
        progress: &DownloadProgress,
    ) {
        let mut table = self.table.write().await;
        let active = table
            .runs
            .get(&job_id)
            .is_some_and(|run| run.generation == generation && !run.token.is_cancelled());
        let downloading = table
            .jobs
            .get(&job_id)
            .is_some_and(|job| job.phase == JobPhase::Downloading);
        if !active || !downloading {
            return;
        }
        if let Some(job) = table.jobs.get_mut(&job_id) {
            job.downloaded_bytes = progress.downloaded_bytes;
            if progress.total_bytes.is_some() {
                job.total_bytes = progress.total_bytes;
            }
            table.live_progress.insert(job_id, *progress);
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
