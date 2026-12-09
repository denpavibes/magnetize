//! Filesystem cleanup for jobs deleted before they ever reached Transmission:
//! staged `.part` leftovers, finalized payloads orphaned by a concurrent
//! delete during the download-to-hashing handoff, and the hashing run's own
//! artifacts. All of it is best-effort — the record is already gone, so a
//! cleanup failure must only log, never resurrect an error from `delete` or
//! turn a cancel into a `Failed` job.

use std::{
    io::ErrorKind,
    path::{Component, Path},
};

use super::JobManager;
use crate::domain::{JobId, TorrentArtifact};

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

    /// Best-effort undo of a failed `hash_and_seed` run whose job was deleted
    /// underneath: drop the torrent the daemon had already accepted (with its
    /// local data), unlink the `.torrent` file the builder wrote, and — when
    /// `add_torrent` had not yet succeeded — discard the orphaned payload and
    /// its staging root.
    pub(super) async fn cleanup_deleted_hash_run(
        &self,
        job_id: JobId,
        payload: &Path,
        artifact: Option<&TorrentArtifact>,
        hash: Option<&str>,
        urls: &[String],
        output_name: Option<&str>,
    ) {
        match (artifact, hash) {
            (Some(artifact), Some(hash)) => orphan_cleanup(self, hash, artifact).await,
            (Some(artifact), None) => discard_torrent_file(&artifact.torrent_path).await,
            (None, _) => {}
        }
        if hash.is_none() {
            self.orphan_if_deleted(job_id, payload, urls, output_name)
                .await;
        }
    }

    /// Best-effort removal of an orphaned payload inside `downloads_dir`: a
    /// single file via `remove_file`, a multi-URL bundle directory via
    /// `remove_dir_all`, tolerating `ErrorKind::NotFound`. Defense in depth:
    /// anything that is not a single direct child of `downloads_dir` is
    /// refused, so a lexical `..` cannot alias the parent or a sibling.
    async fn discard_payload(&self, payload: &Path) {
        let downloads_dir = &self.paths.downloads_dir;
        if !is_direct_child(downloads_dir, payload) {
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

/// Best-effort removal of a torrent whose job was deleted mid-hash: drop it
/// from the daemon and unlink the `.torrent`, logging (never failing) on
/// cleanup errors.
pub(super) async fn orphan_cleanup(manager: &JobManager, hash: &str, artifact: &TorrentArtifact) {
    if let Err(err) = manager.engine.remove_torrent(hash, true).await {
        tracing::warn!(%err, %hash, "orphaned torrent removal failed");
    }
    discard_torrent_file(&artifact.torrent_path).await;
}

/// Best-effort unlink of a `.torrent` whose job is gone (deleted mid-build or
/// resumed out from under a stale run): tolerates `ErrorKind::NotFound` and
/// only logs other failures — cleanup must never turn a cancel into an error.
pub(super) async fn discard_torrent_file(path: &Path) {
    match tokio::fs::remove_file(path).await {
        Ok(()) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => {
            tracing::warn!(%err, path = %path.display(), "orphaned .torrent unlink failed");
        }
    }
}

/// True when `candidate` is exactly one `Normal` component below `parent`.
/// `strip_prefix` is purely lexical, so `parent` itself, `parent/.`,
/// `parent/..`, `parent/../sibling`, and `parent/sub/..` must all be
/// rejected: only a single literal child name is a safe removal target.
fn is_direct_child(parent: &Path, candidate: &Path) -> bool {
    let Ok(rest) = candidate.strip_prefix(parent) else {
        return false;
    };
    let mut components = rest.components();
    matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::is_direct_child;

    #[test]
    fn is_direct_child_rejects_dotdot_traversals() {
        let dir = Path::new("/downloads");
        assert!(is_direct_child(dir, &dir.join("job.bin")));
        assert!(!is_direct_child(dir, dir));
        assert!(!is_direct_child(dir, &dir.join(".")));
        assert!(!is_direct_child(dir, &dir.join("..")));
        assert!(!is_direct_child(dir, &dir.join("../sibling")));
        assert!(!is_direct_child(dir, &dir.join("sub/..")));
    }
}
