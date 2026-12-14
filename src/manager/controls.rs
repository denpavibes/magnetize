//! Pause / resume / delete control operations on [`JobManager`].

use std::path::Path;

use crate::{
    domain::{JobId, JobPhase, JobRecord},
    error::{MagnetizeError, Result},
};

use super::JobManager;

impl JobManager {
    /// Pauses a `Queued` or `Downloading` job by cancelling its worker token,
    /// or a `Seeding` job by stopping its Transmission torrent. Pausing an
    /// already-paused job is a no-op success; `Hashing`/`Failed` jobs refuse.
    pub async fn pause(&self, job_id: JobId) -> Result<JobRecord> {
        let job = self
            .get_job(job_id)
            .await
            .ok_or_else(|| Self::not_found(job_id))?;
        match job.phase {
            JobPhase::Queued | JobPhase::Downloading => {
                if let Some(token) = self.token_for(job_id).await {
                    token.cancel();
                }
            }
            JobPhase::Paused => return Ok(job),
            JobPhase::Seeding => {
                let hash = job.info_hash.as_deref().ok_or_else(|| {
                    MagnetizeError::InvalidInput("seeding job carries no info hash".to_owned())
                })?;
                self.engine.stop_torrent(hash).await?;
            }
            JobPhase::Hashing | JobPhase::Failed => {
                return Err(MagnetizeError::InvalidInput(format!(
                    "cannot pause a '{phase}' job",
                    phase = job.phase
                )));
            }
        }
        let record = self
            .set_phase(job_id, JobPhase::Paused)
            .await
            .ok_or_else(|| Self::not_found(job_id))?;
        self.persist().await?;
        Ok(record)
    }

    /// Resumes a `Paused` or `Failed` job: with an info hash it restarts the
    /// Transmission torrent directly; without one it re-queues the download
    /// pipeline (deterministic `.part` resume).
    pub async fn resume(&self, job_id: JobId) -> Result<JobRecord> {
        let job = self
            .get_job(job_id)
            .await
            .ok_or_else(|| Self::not_found(job_id))?;
        match (job.phase, job.info_hash.clone()) {
            (JobPhase::Paused | JobPhase::Failed, Some(hash)) => {
                self.engine.start_torrent(&hash).await?;
                let record = self
                    .set_phase(job_id, JobPhase::Seeding)
                    .await
                    .ok_or_else(|| Self::not_found(job_id))?;
                self.persist().await?;
                Ok(record)
            }
            (JobPhase::Paused | JobPhase::Failed, None) => {
                let record = self
                    .set_phase(job_id, JobPhase::Queued)
                    .await
                    .ok_or_else(|| Self::not_found(job_id))?;
                self.persist().await?;
                // Fresh run: the pause cancelled the previous token, and the
                // old worker must not clobber this job while it unwinds.
                let (generation, token) = self.register_run(job_id).await;
                tokio::spawn(super::pipeline::run(
                    self.clone(),
                    job_id,
                    generation,
                    token,
                ));
                Ok(record)
            }
            (phase, _) => Err(MagnetizeError::InvalidInput(format!(
                "cannot resume a '{phase}' job",
            ))),
        }
    }

    /// Deletes a job: the in-memory record and its run go first so an
    /// exiting worker cannot resurrect the deleted job, then the Transmission
    /// torrent is removed (optionally with local data) and the `.torrent`
    /// file unlinked when requested. On a remove/unlink failure the record
    /// is restored, so memory, `state.json`, and the daemon cannot desync.
    pub async fn delete(&self, job_id: JobId, delete_local_data: bool) -> Result<()> {
        let record = {
            let mut table = self.table.write().await;
            let record = table
                .jobs
                .remove(&job_id)
                .ok_or_else(|| Self::not_found(job_id))?;
            if let Some(run) = table.runs.remove(&job_id) {
                run.token.cancel();
            }
            table.live_progress.remove(&job_id);
            record
        };
        // A pre-seeding job (no info hash yet) has no torrent to keep: once
        // the record is gone, its staged `.part` files are pure garbage.
        // Jobs whose worker already unwound (`Paused`, `Failed`, or `Queued`
        // before its worker started) need the cleanup here; an actively
        // running worker (`Downloading`/`Hashing`) cleans up itself after
        // cancellation, closing the finalization race in `pipeline`.
        if record.info_hash.is_none()
            && matches!(
                record.phase,
                JobPhase::Paused | JobPhase::Failed | JobPhase::Queued
            )
        {
            let output_name = super::pipeline::explicit_output_name(&record);
            self.cleanup_staging_for(&record.urls, output_name).await;
        }
        if let Some(hash) = record.info_hash.as_deref() {
            if let Err(err) = self.engine.remove_torrent(hash, delete_local_data).await {
                self.table.write().await.jobs.insert(job_id, record);
                return Err(err);
            }
        }
        if delete_local_data {
            if let Some(path) = record.torrent_path.as_deref() {
                if let Err(err) = remove_torrent_file(path).await {
                    self.table.write().await.jobs.insert(job_id, record);
                    return Err(err);
                }
            }
        }
        self.persist().await?;
        Ok(())
    }

    /// Atomic pre-seeding cancel for the bot's cancel flow: under a single
    /// table write the record is removed only while it still carries no info
    /// hash, so a torrent that finished (and persisted) meanwhile can never
    /// be deleted through this path. Returns `None`, record untouched, once
    /// the torrent exists.
    pub async fn cancel_pre_seeding(&self, job_id: JobId) -> Result<Option<JobRecord>> {
        let record = {
            let mut table = self.table.write().await;
            if !table
                .jobs
                .get(&job_id)
                .is_some_and(|record| record.info_hash.is_none())
            {
                return Ok(None);
            }
            let Some(record) = table.jobs.remove(&job_id) else {
                return Ok(None);
            };
            if let Some(run) = table.runs.remove(&job_id) {
                run.token.cancel();
            }
            table.live_progress.remove(&job_id);
            record
        };
        // Same staging policy as `delete`: an already-unwound worker's job
        // cleans up here; an active one purges after its cancellation unwinds.
        if matches!(
            record.phase,
            JobPhase::Paused | JobPhase::Failed | JobPhase::Queued
        ) {
            let output_name = super::pipeline::explicit_output_name(&record);
            self.cleanup_staging_for(&record.urls, output_name).await;
        }
        self.persist().await?;
        Ok(Some(record))
    }
}

/// Removes a generated `.torrent` file, tolerating a missing one.
async fn remove_torrent_file(path: &Path) -> Result<()> {
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(MagnetizeError::io(path, err)),
    }
}
