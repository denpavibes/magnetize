//! Pause / resume / delete control operations on [`JobManager`].

use std::path::Path;

use tokio_util::sync::CancellationToken;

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
                // Fresh token: a pause cancelled the previous one and the
                // worker must not exit on the stale signal.
                self.tokens
                    .write()
                    .await
                    .insert(job_id, CancellationToken::new());
                tokio::spawn(super::pipeline::run(self.clone(), job_id));
                Ok(record)
            }
            (phase, _) => Err(MagnetizeError::InvalidInput(format!(
                "cannot resume a '{phase}' job",
            ))),
        }
    }

    /// Deletes a job: the in-memory record and its token go first so an
    /// exiting worker cannot resurrect the deleted job, then the Transmission
    /// torrent is removed (optionally with local data) and the `.torrent`
    /// file unlinked when requested.
    pub async fn delete(&self, job_id: JobId, delete_local_data: bool) -> Result<()> {
        let record = self
            .jobs
            .write()
            .await
            .remove(&job_id)
            .ok_or_else(|| Self::not_found(job_id))?;
        if let Some(token) = self.tokens.write().await.remove(&job_id) {
            token.cancel();
        }
        if let Some(hash) = record.info_hash.as_deref() {
            self.engine.remove_torrent(hash, delete_local_data).await?;
        }
        if delete_local_data {
            if let Some(path) = record.torrent_path.as_deref() {
                remove_torrent_file(path).await?;
            }
        }
        self.persist().await?;
        Ok(())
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
