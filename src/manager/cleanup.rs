//! Filesystem cleanup for jobs deleted before they ever reached Transmission:
//! staged `.part` leftovers and finalized payloads orphaned by a concurrent
//! delete during the download-to-hashing handoff. All of it is best-effort —
//! the record is already gone, so a cleanup failure must only log, never
//! resurrect an error from `delete` or turn a cancel into a `Failed` job.

use std::{io::ErrorKind, path::Path};

use super::JobManager;
use crate::domain::JobId;

impl JobManager {
    /// Best-effort removal of a deleted job's staging root (its `.part`
    /// leftovers), keyed by the same `(urls, output_name)` tuple the worker
    /// used. Failures are logged, never fatal.
    pub(crate) async fn cleanup_staging_for(&self, urls: &[String], output_name: Option<&str>) {
        if let Err(err) = self
            .downloader
            .cleanup_staging(urls, &self.paths.staging_dir, output_name)
            .await
        {
            tracing::warn!(%err, "staging cleanup after delete failed");
        }
    }

    /// Removes a finalized payload whose job was deleted before hashing could
    /// claim it: a still-present record (a resumed job) keeps its payload, a
    /// gone record means nobody will ever finalize or seed it again.
    pub(crate) async fn orphan_if_deleted(
        &self,
        job_id: JobId,
        payload: &Path,
        urls: &[String],
        output_name: Option<&str>,
    ) {
        if self.get_job(job_id).await.is_some() {
            return;
        }
        self.discard_payload(payload).await;
        self.cleanup_staging_for(urls, output_name).await;
    }

    /// Best-effort removal of an orphaned payload inside `downloads_dir`: a
    /// single file via `remove_file`, a multi-URL bundle directory via
    /// `remove_dir_all`, tolerating `ErrorKind::NotFound`. Defense in depth:
    /// anything that is not a strict child of `downloads_dir` is refused.
    async fn discard_payload(&self, payload: &Path) {
        let downloads_dir = &self.paths.downloads_dir;
        if payload == downloads_dir || !payload.starts_with(downloads_dir) {
            tracing::warn!(
                path = %payload.display(),
                "payload outside downloads dir; refusing to remove"
            );
            return;
        }
        let removed = match tokio::fs::remove_file(payload).await {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
            Err(err) if err.kind() == ErrorKind::IsADirectory => {
                tokio::fs::remove_dir_all(payload).await
            }
            Err(err) => Err(err),
        };
        if let Err(err) = removed {
            tracing::warn!(%err, path = %payload.display(), "orphaned payload removal failed");
        }
    }
}
