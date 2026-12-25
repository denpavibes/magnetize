//! Semaphore-bounded worker pipeline:
//! `Queued -> Downloading -> Hashing -> Seeding`, with `Paused` on
//! cooperative cancellation and `Failed` on unrecoverable errors. Every
//! transition is guarded by the worker's run generation, so a stale worker
//! (paused, resumed, or deleted underneath it) can never clobber newer state.

use std::path::{Path, PathBuf};

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::JobManager;
use super::cleanup::orphan_cleanup;
use crate::domain::{JobId, JobPhase, JobRecord, Notification, TorrentArtifact};
use crate::error::MagnetizeError;

/// Progress messages buffered between the downloader and the job table.
const PROGRESS_BUFFER: usize = 64;

/// A failed `hash_and_seed` handoff: the error (boxed — `MagnetizeError` is
/// a large enum) plus the artifact and hash the run had already created (each
/// `Some` once the step that produces it has succeeded), so the deleted-job
/// cleanup knows exactly what to undo.
type SeedFailure = (Box<MagnetizeError>, Option<TorrentArtifact>, Option<String>);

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
                manager.apply_progress(job_id, generation, &progress).await;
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
            settle_cancelled(&manager, job_id, generation, &job.urls, output_name).await;
        }
        Err(err) => {
            fail(&manager, job_id, generation, err.to_string()).await;
            // A non-`Cancelled` failure on a job deleted underneath: `fail`
            // found no record to mark, so this worker owns the staging
            // cleanup that keeps `.part` files from leaking.
            if manager.get_job(job_id).await.is_none() {
                manager.cleanup_staging_for(&job.urls, output_name).await;
            }
        }
    }
}

/// The `Cancelled` settlement: a still-current worker settles into `Paused`,
/// while a job permanently deleted underneath it leaves this worker owning
/// the staging cleanup that keeps `.part` files from leaking.
async fn settle_cancelled(
    manager: &JobManager,
    job_id: JobId,
    generation: u64,
    urls: &[String],
    output_name: Option<&str>,
) {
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
        // staging cleanup. A resumed job (record still present) keeps
        // its parts.
        manager.cleanup_staging_for(urls, output_name).await;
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

    let seeded = seed_payload(manager.clone(), job_id, generation, &payload).await;

    match seeded {
        Ok((artifact, hash)) => {
            announce_seeded(&manager, job_id, generation, &artifact, &hash).await
        }
        // A failed handoff: settle the record first (a no-op when the run is
        // stale), then — only when the job was deleted underneath — undo
        // whatever the run had already created.
        Err((err, artifact, hash)) => {
            fail(&manager, job_id, generation, err.to_string()).await;
            if manager.get_job(job_id).await.is_none() {
                manager
                    .cleanup_deleted_hash_run(
                        job_id,
                        &payload,
                        artifact.as_ref(),
                        hash.as_deref(),
                        urls,
                        output_name,
                    )
                    .await;
            }
        }
    }
}

/// The successful handoff: mark the job `Seeding`, persist it, and announce
/// the torrent. A job deleted mid-hash (the race the pre-add guard can miss)
/// gets best-effort cleanup so no torrent or `.torrent` file survives it.
async fn announce_seeded(
    manager: &JobManager,
    job_id: JobId,
    generation: u64,
    artifact: &TorrentArtifact,
    hash: &str,
) {
    match manager.mark_seeded(job_id, generation, artifact).await {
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
        None => orphan_cleanup(manager, hash, artifact).await,
    }
}

/// Builds the `.torrent`, adds it to the daemon, and verifies it. A failed
/// handoff returns the error plus the artifact and hash the run had already
/// created (see [`SeedFailure`]), so the deleted-job cleanup knows exactly
/// what to undo.
async fn seed_payload(
    manager: JobManager,
    job_id: JobId,
    generation: u64,
    payload: &Path,
) -> std::result::Result<(TorrentArtifact, String), SeedFailure> {
    let built = manager
        .builder
        .build(
            payload,
            &manager.paths.torrents_dir,
            manager.download.piece_size_kib,
            manager.public_ip.as_deref(),
            manager.peer_port,
        )
        .await;
    let artifact = match built {
        Ok(artifact) => artifact,
        Err(err) => return Err((Box::new(err), None, None)),
    };
    // The job may have been deleted or resumed while the builder ran:
    // bail before `add_torrent` so neither the daemon nor `torrents_dir`
    // keeps an orphan (a stale `mark_failed` is a no-op — the run entry
    // is gone or carries a newer generation).
    if !manager.is_current_run(job_id, generation).await {
        return Err((Box::new(MagnetizeError::Cancelled), Some(artifact), None));
    }
    let torrent_path = artifact.torrent_path.clone();
    let bytes = match tokio::fs::read(&torrent_path).await {
        Ok(bytes) => bytes,
        Err(err) => {
            return Err((
                Box::new(MagnetizeError::io(&torrent_path, err)),
                Some(artifact),
                None,
            ));
        }
    };
    let hash = match manager
        .engine
        .add_torrent(&bytes, &manager.paths.downloads_dir)
        .await
    {
        Ok(hash) => hash,
        Err(err) => return Err((Box::new(err), Some(artifact), None)),
    };
    if let Err(err) = manager.engine.verify_torrent(&hash).await {
        return Err((Box::new(err), Some(artifact), Some(hash)));
    }
    Ok((artifact, hash))
}

async fn fail(manager: &JobManager, job_id: JobId, generation: u64, reason: String) {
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
