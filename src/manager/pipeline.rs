//! Semaphore-bounded worker pipeline:
//! `Queued -> Downloading -> Hashing -> Seeding`, with `Paused` on
//! cooperative cancellation and `Failed` on unrecoverable errors. Every
//! transition is guarded by the worker's run generation, so a stale worker
//! (paused, resumed, or deleted underneath it) can never clobber newer state.

use std::path::{Path, PathBuf};

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::JobManager;
use crate::domain::{JobId, JobPhase, JobRecord, Notification, TorrentArtifact};
use crate::error::MagnetizeError;

/// Progress messages buffered between the downloader and the job table.
const PROGRESS_BUFFER: usize = 64;

/// Worker entrypoint for one run: waits for a concurrency slot (racing the
/// run's own token so cancelling a queued job exits immediately), executes
/// the pipeline, then retires the run bookkeeping.
pub(super) async fn run(
    manager: JobManager,
    job_id: JobId,
    generation: u64,
    token: CancellationToken,
) {
    worker(manager.clone(), job_id, generation, token).await;
    manager.finish_run(job_id, generation).await;
}

async fn worker(manager: JobManager, job_id: JobId, generation: u64, token: CancellationToken) {
    let acquired = tokio::select! {
        acquired = manager.semaphore.clone().acquire_owned() => acquired,
        _ = token.cancelled() => return,
    };
    let Ok(_permit) = acquired else {
        return;
    };
    if token.is_cancelled() {
        return;
    }
    execute(manager, job_id, generation, token).await;
}

async fn execute(manager: JobManager, job_id: JobId, generation: u64, token: CancellationToken) {
    // Guarded forward transition: a pause that cancelled this run without a
    // subsequent resume must not be clobbered back into `Downloading`.
    let Some(job) = manager
        .advance(job_id, generation, JobPhase::Downloading)
        .await
    else {
        return;
    };
    manager
        .notify(Notification::DownloadStarted {
            job_id,
            name: job.name.clone(),
            urls: job.urls.clone(),
        })
        .await;

    let (progress_tx, mut progress_rx) = mpsc::channel(PROGRESS_BUFFER);
    let consumer = {
        let manager = manager.clone();
        tokio::spawn(async move {
            while let Some(progress) = progress_rx.recv().await {
                manager.apply_progress(job_id, &progress).await;
            }
        })
    };

    let output_name = explicit_output_name(&job);
    let result = manager
        .downloader
        .download_job(
            &job.urls,
            &manager.paths.staging_dir,
            &manager.paths.downloads_dir,
            output_name,
            token.clone(),
            progress_tx,
        )
        .await;
    let _ = consumer.await;

    match result {
        Ok(payload) => {
            hash_and_seed(manager, job_id, generation, payload, &job.urls, output_name).await
        }
        Err(MagnetizeError::Cancelled) => {
            // Deleted jobs stay deleted and resumed jobs keep their new
            // generation; only a still-current worker settles into `Paused`.
            if manager
                .settle_phase(job_id, generation, JobPhase::Paused)
                .await
                .is_some()
            {
                if let Err(err) = manager.persist().await {
                    tracing::warn!(%err, job_id = %job_id, "failed to persist paused job");
                }
            } else if manager.get_job(job_id).await.is_none() {
                // Permanently deleted while downloading: `download_job`
                // already closed its file handles, so this worker owns the
                // staging cleanup that keeps `.part` files from leaking. A
                // resumed job (record still present) keeps its parts.
                manager.cleanup_staging_for(&job.urls, output_name).await;
            }
        }
        Err(err) => fail(manager, job_id, generation, err.to_string()).await,
    }
}

/// Hashing + Transmission handoff: build the `.torrent`, add it to the
/// daemon, verify it, then mark the job `Seeding` and announce it.
async fn hash_and_seed(
    manager: JobManager,
    job_id: JobId,
    generation: u64,
    payload: PathBuf,
    urls: &[String],
    output_name: Option<&str>,
) {
    let renamed = payload
        .file_name()
        .map(|name| name.to_string_lossy().into_owned());
    let began = manager
        .begin_hashing(job_id, generation, renamed.as_deref())
        .await;
    if began.is_none() {
        // Deleted (or paused out from under a completed download) right
        // before hashing: if the record is gone, the finalized payload has
        // no owner left to seed it.
        manager
            .orphan_if_deleted(job_id, &payload, urls, output_name)
            .await;
        return;
    }

    let seeded = async {
        let artifact = manager
            .builder
            .build(
                &payload,
                &manager.paths.torrents_dir,
                manager.download.piece_size_kib,
                manager.public_ip.as_deref(),
                manager.peer_port,
            )
            .await?;
        // The job may have been deleted or resumed while the builder ran:
        // unlink the freshly written `.torrent` and bail before
        // `add_torrent`, so neither the daemon nor `torrents_dir` keeps an
        // orphan (a stale `mark_failed` is a no-op — the run entry is gone
        // or carries a newer generation). A deleted job also orphaned its
        // finalized payload in `downloads_dir`.
        if !manager.is_current_run(job_id, generation).await {
            discard_torrent_file(&artifact.torrent_path).await;
            manager
                .orphan_if_deleted(job_id, &payload, urls, output_name)
                .await;
            return Err(MagnetizeError::Cancelled);
        }
        let bytes = tokio::fs::read(&artifact.torrent_path)
            .await
            .map_err(|err| MagnetizeError::io(&artifact.torrent_path, err))?;
        let hash = manager
            .engine
            .add_torrent(&bytes, &manager.paths.downloads_dir)
            .await?;
        manager.engine.verify_torrent(&hash).await?;
        Ok::<(TorrentArtifact, String), MagnetizeError>((artifact, hash))
    }
    .await;

    match seeded {
        Ok((artifact, hash)) => {
            match manager.mark_seeded(job_id, generation, &artifact).await {
                Some(record) => {
                    if let Err(err) = manager.persist().await {
                        tracing::warn!(%err, job_id = %job_id, "failed to persist seeded job");
                    }
                    manager
                        .notify(Notification::TorrentReady {
                            job_id,
                            name: record.name.clone(),
                            magnet_link: artifact.magnet_link.clone(),
                            torrent_path: artifact.torrent_path.clone(),
                        })
                        .await;
                }
                // Deleted mid-hash (the race the pre-add guard can miss):
                // best-effort cleanup so no torrent or `.torrent` file
                // survives the job.
                None => orphan_cleanup(&manager, &hash, &artifact).await,
            }
        }
        Err(err) => fail(manager, job_id, generation, err.to_string()).await,
    }
}

/// Best-effort removal of a torrent whose job was deleted mid-hash: drop it
/// from the daemon and unlink the `.torrent`, logging (never failing) on
/// cleanup errors.
async fn orphan_cleanup(manager: &JobManager, hash: &str, artifact: &TorrentArtifact) {
    if let Err(err) = manager.engine.remove_torrent(hash, true).await {
        tracing::warn!(%err, %hash, "orphaned torrent removal failed");
    }
    discard_torrent_file(&artifact.torrent_path).await;
}

/// Best-effort unlink of a `.torrent` whose job is gone (deleted mid-build or
/// resumed out from under a stale run): tolerates `ErrorKind::NotFound` and
/// only logs other failures — cleanup must never turn a cancel into an error.
async fn discard_torrent_file(path: &Path) {
    match tokio::fs::remove_file(path).await {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            tracing::warn!(%err, path = %path.display(), "orphaned .torrent unlink failed");
        }
    }
}

async fn fail(manager: JobManager, job_id: JobId, generation: u64, reason: String) {
    let Some(record) = manager
        .mark_failed(job_id, generation, reason.clone())
        .await
    else {
        return;
    };
    if let Err(err) = manager.persist().await {
        tracing::warn!(%err, job_id = %job_id, "failed to persist failed job");
    }
    manager
        .notify(Notification::DownloadFailed {
            job_id,
            name: record.name,
            reason,
        })
        .await;
}

/// The `output_name` the downloader should honor: an explicitly requested
/// name differs from the deterministic URL-derived fallback. Replaying it on
/// resume keeps the SHA-1-keyed staging root (and thus `.part` files) stable.
pub(super) fn explicit_output_name(job: &JobRecord) -> Option<&str> {
    let derived = super::input::derive_name(&job.urls, job.id);
    (job.name != derived).then_some(job.name.as_str())
}
