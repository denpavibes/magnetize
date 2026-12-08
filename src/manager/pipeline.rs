//! Semaphore-bounded worker pipeline:
//! `Queued -> Downloading -> Hashing -> Seeding`, with `Paused` on
//! cooperative cancellation and `Failed` on unrecoverable errors.

use std::path::PathBuf;

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::JobManager;
use crate::domain::{JobId, JobPhase, JobRecord, Notification, TorrentArtifact};
use crate::error::MagnetizeError;

/// Progress messages buffered between the downloader and the job table.
const PROGRESS_BUFFER: usize = 64;

/// Worker entrypoint: waits for a concurrency slot (racing the job's token so
/// cancelling a queued job exits immediately), then runs the pipeline while
/// holding one permit for its entire lifetime.
pub(super) async fn run(manager: JobManager, job_id: JobId) {
    let Some(token) = manager.token_for(job_id).await else {
        return;
    };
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
    execute(manager, job_id, token).await;
}

async fn execute(manager: JobManager, job_id: JobId, token: CancellationToken) {
    let Some(job) = manager.set_phase(job_id, JobPhase::Downloading).await else {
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
        Ok(payload) => hash_and_seed(manager, job_id, payload).await,
        Err(MagnetizeError::Cancelled) => {
            // Deleted jobs stay deleted; survivors settle in `Paused`.
            if manager.get_job(job_id).await.is_some() {
                manager.set_phase(job_id, JobPhase::Paused).await;
                if let Err(err) = manager.persist().await {
                    tracing::warn!(%err, job_id = %job_id, "failed to persist paused job");
                }
            }
        }
        Err(err) => fail(manager, job_id, err.to_string()).await,
    }
}

/// Hashing + Transmission handoff: build the `.torrent`, add it to the
/// daemon, verify it, then mark the job `Seeding` and announce it.
async fn hash_and_seed(manager: JobManager, job_id: JobId, payload: PathBuf) {
    let renamed = payload
        .file_name()
        .map(|name| name.to_string_lossy().into_owned());
    if manager
        .begin_hashing(job_id, renamed.as_deref())
        .await
        .is_none()
    {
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
        let bytes = tokio::fs::read(&artifact.torrent_path)
            .await
            .map_err(|err| MagnetizeError::io(&artifact.torrent_path, err))?;
        let hash = manager
            .engine
            .add_torrent(&bytes, &manager.paths.downloads_dir)
            .await?;
        manager.engine.verify_torrent(&hash).await?;
        Ok::<TorrentArtifact, MagnetizeError>(artifact)
    }
    .await;

    match seeded {
        Ok(artifact) => {
            if let Some(record) = manager.mark_seeded(job_id, &artifact).await {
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
        }
        Err(err) => fail(manager, job_id, err.to_string()).await,
    }
}

async fn fail(manager: JobManager, job_id: JobId, reason: String) {
    let Some(record) = manager.mark_failed(job_id, reason.clone()).await else {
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
fn explicit_output_name(job: &JobRecord) -> Option<&str> {
    let derived = super::input::derive_name(&job.urls, job.id);
    (job.name != derived).then_some(job.name.as_str())
}
