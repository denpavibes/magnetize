//! Integration tests for the [`JobManager`] lifecycle engine: pipeline
//! happy paths, concurrency capping, pause/resume, deletion, failure
//! notification, recovery, and status snapshots — all against in-memory
//! trait fakes (no network, no real Transmission).

mod common;

use async_trait::async_trait;
use common::{
    CleanupCall, Harness, Outcome, RaceDownloader, RaceMode, ScriptedBuilder, ScriptedDownloader,
    record, torrent_status, wait_phase,
};
use magnetize::{
    domain::{DiskSpace, DownloadProgress, JobId, JobPhase, Notification, TorrentArtifact},
    error::{MagnetizeError, Result},
    manager::JobManager,
    traits::{Downloader, StateStore, TorrentBuilder},
};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

fn success(name: &str, progress: bool) -> Outcome {
    Outcome::Success {
        file_name: format!("{name}.bin"),
        contents: vec![0xAB; 64],
        progress,
    }
}

fn url(name: &str) -> String {
    format!("https://a.test/{name}")
}

#[tokio::test]
async fn happy_path_reaches_seeding_and_announces() {
    let h = Harness::build(vec![success("model", true)], 2);
    let job = h.manager.enqueue(vec![url("model")], None).await.unwrap();

    let seeded = wait_phase(&h.manager, job.id, JobPhase::Seeding).await;
    assert_eq!(seeded.name, "model.bin");
    assert!(
        seeded
            .magnet_link
            .as_deref()
            .unwrap()
            .starts_with("magnet:?xt=urn:btih:")
    );
    assert!(seeded.torrent_path.as_deref().unwrap().exists());

    // With `with_hash`/`with_fixed_hash` the builder and engine agree on one
    // info hash (without them each fake mints its own — fake-only divergence).
    let calls = h.engine.calls();
    assert!(calls.contains(&"add".to_owned()));
    assert!(calls.iter().any(|call| call.starts_with("verify:")));
    assert_eq!(h.engine.torrent_count(), 1);
    assert_eq!(h.notifier.kinds(), ["started", "ready"]);

    // The seeded record must have been persisted.
    let saved = h.store.load().await.unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].phase, JobPhase::Seeding);
}

#[tokio::test]
async fn mark_seeded_persists_the_full_bundle_size() {
    // Two URLs share one scripted payload; the artifact's full size — not
    // any partial progress tick — must land in the job record and store.
    let h = Harness::build(vec![success("bundle", true)], 2);
    let job = h
        .manager
        .enqueue(vec![url("one"), url("two")], None)
        .await
        .unwrap();
    let seeded = wait_phase(&h.manager, job.id, JobPhase::Seeding).await;
    assert_eq!(seeded.downloaded_bytes, 64);
    assert_eq!(seeded.total_bytes, Some(64));
    // The persisted record carries the same full size.
    let saved = h
        .store
        .load()
        .await
        .unwrap()
        .into_iter()
        .find(|record| record.id == job.id)
        .expect("seeded job persisted");
    assert_eq!(saved.downloaded_bytes, 64);
    assert_eq!(saved.total_bytes, Some(64));
}

#[tokio::test]
async fn mark_seeded_promotes_a_missing_total_to_the_artifact_size() {
    // `success("bundle", false)` emits no progress event at all, so the job
    // record's `total_bytes` stays `None` from enqueue until `mark_seeded`
    // promotes it to the artifact's full size — the None → Some transition.
    let h = Harness::build(vec![success("bundle", false)], 2);
    let job = h
        .manager
        .enqueue(vec![url("one"), url("two")], None)
        .await
        .unwrap();
    let seeded = wait_phase(&h.manager, job.id, JobPhase::Seeding).await;
    assert_eq!(seeded.downloaded_bytes, 64);
    assert_eq!(seeded.total_bytes, Some(64));
    // The persisted record carries the same promoted size.
    let saved = h
        .store
        .load()
        .await
        .unwrap()
        .into_iter()
        .find(|record| record.id == job.id)
        .expect("seeded job persisted");
    assert_eq!(saved.total_bytes, Some(64));
}

#[tokio::test]
async fn single_slot_cap_queues_the_second_job_and_delete_unwinds() {
    let h = Harness::build(vec![Outcome::CancelGate], 1);

    let first = h.manager.enqueue(vec![url("first")], None).await.unwrap();
    wait_phase(&h.manager, first.id, JobPhase::Downloading).await;

    let second = h.manager.enqueue(vec![url("second")], None).await.unwrap();
    // The cap holds: job two is still Queued while job one downloads.
    assert_eq!(
        h.manager.get_job(second.id).await.unwrap().phase,
        JobPhase::Queued
    );

    // Pausing job one releases its permit and settles it in `Paused`.
    h.manager.pause(first.id).await.unwrap();
    wait_phase(&h.manager, first.id, JobPhase::Paused).await;

    // Job two now starts; deleting both workers unwinds cleanly.
    wait_phase(&h.manager, second.id, JobPhase::Downloading).await;
    h.manager.delete(second.id, false).await.unwrap();
    h.manager.delete(first.id, false).await.unwrap();
    assert!(h.manager.get_job(first.id).await.is_none());
    assert!(h.manager.get_job(second.id).await.is_none());
    assert!(h.manager.list_jobs().await.is_empty());
}

#[tokio::test]
async fn pause_and_resume_a_download() {
    let h = Harness::build(vec![Outcome::CancelGate, success("resumed", false)], 2);
    let job = h.manager.enqueue(vec![url("resumed")], None).await.unwrap();
    wait_phase(&h.manager, job.id, JobPhase::Downloading).await;

    let paused = h.manager.pause(job.id).await.unwrap();
    assert_eq!(paused.phase, JobPhase::Paused);

    // Resume re-queues with a fresh token; the second scripted outcome wins.
    let queued = h.manager.resume(job.id).await.unwrap();
    assert_eq!(queued.phase, JobPhase::Queued);
    let seeded = wait_phase(&h.manager, job.id, JobPhase::Seeding).await;
    assert!(seeded.info_hash.is_some());
}

#[tokio::test]
async fn pause_and_resume_a_seeding_job_via_transmission() {
    let h = Harness::build(vec![success("seeder", false)], 2);
    let job = h.manager.enqueue(vec![url("seeder")], None).await.unwrap();
    let seeded = wait_phase(&h.manager, job.id, JobPhase::Seeding).await;
    let hash = seeded.info_hash.clone().unwrap();

    let paused = h.manager.pause(job.id).await.unwrap();
    assert_eq!(paused.phase, JobPhase::Paused);
    assert!(h.engine.calls().contains(&format!("stop:{hash}")));

    let resumed = h.manager.resume(job.id).await.unwrap();
    assert_eq!(resumed.phase, JobPhase::Seeding);
    assert!(h.engine.calls().contains(&format!("start:{hash}")));
}

#[tokio::test]
async fn delete_seeding_job_keeps_local_data_when_false() {
    let h = Harness::build(vec![success("kept", false)], 2);
    let job = h.manager.enqueue(vec![url("kept")], None).await.unwrap();
    let seeded = wait_phase(&h.manager, job.id, JobPhase::Seeding).await;
    let hash = seeded.info_hash.clone().unwrap();
    let torrent_path = seeded.torrent_path.clone().unwrap();

    h.manager.delete(job.id, false).await.unwrap();
    assert_eq!(h.engine.last_remove(&hash), Some(false));
    assert!(torrent_path.exists());
    assert!(!h.engine.is_seeded(&hash));
    assert!(h.manager.list_jobs().await.is_empty());
}

#[tokio::test]
async fn delete_seeding_job_removes_local_data_when_true() {
    let h = Harness::build(vec![success("purged", false)], 2);
    let job = h.manager.enqueue(vec![url("purged")], None).await.unwrap();
    let seeded = wait_phase(&h.manager, job.id, JobPhase::Seeding).await;
    let hash = seeded.info_hash.clone().unwrap();
    let torrent_path = seeded.torrent_path.clone().unwrap();

    h.manager.delete(job.id, true).await.unwrap();
    assert_eq!(h.engine.last_remove(&hash), Some(true));
    assert!(!torrent_path.exists());
}

#[tokio::test]
async fn downloader_failure_marks_failed_and_notifies() {
    let h = Harness::build(vec![Outcome::Fail("connection dropped".to_owned())], 2);
    let job = h.manager.enqueue(vec![url("broken")], None).await.unwrap();

    let failed = wait_phase(&h.manager, job.id, JobPhase::Failed).await;
    assert!(
        failed
            .error
            .as_deref()
            .unwrap()
            .contains("connection dropped")
    );
    assert_eq!(h.notifier.kinds(), ["started", "failed"]);
    match &h.notifier.events()[1] {
        Notification::DownloadFailed { reason, .. } => {
            assert!(reason.contains("connection dropped"));
        }
        other => panic!("expected DownloadFailed, got {other:?}"),
    }
}

#[tokio::test]
async fn torrent_build_failure_marks_failed() {
    let h = Harness::build_with(
        vec![success("unbuildable", false)],
        2,
        ScriptedBuilder::failing("piece hash mismatch"),
        None,
        false,
    );
    let job = h
        .manager
        .enqueue(vec![url("unbuildable")], None)
        .await
        .unwrap();
    let failed = wait_phase(&h.manager, job.id, JobPhase::Failed).await;
    assert!(
        failed
            .error
            .as_deref()
            .unwrap()
            .contains("piece hash mismatch")
    );
    assert_eq!(h.notifier.kinds(), ["started", "failed"]);
}

#[tokio::test]
async fn transmission_add_failure_marks_failed() {
    let h = Harness::build(vec![success("rpc-dead", false)], 2);
    h.engine.with_add_error("daemon says no");
    let job = h
        .manager
        .enqueue(vec![url("rpc-dead")], None)
        .await
        .unwrap();
    let failed = wait_phase(&h.manager, job.id, JobPhase::Failed).await;
    assert!(failed.error.as_deref().unwrap().contains("daemon says no"));
}

#[tokio::test]
async fn notifier_failure_is_tolerated() {
    let h = Harness::build_with(
        vec![success("quiet", false)],
        2,
        ScriptedBuilder::ok(),
        None,
        true,
    );
    let job = h.manager.enqueue(vec![url("quiet")], None).await.unwrap();
    // Every notification errors on delivery, yet the pipeline still seeds.
    let seeded = wait_phase(&h.manager, job.id, JobPhase::Seeding).await;
    assert!(seeded.info_hash.is_some());
    assert_eq!(h.notifier.kinds(), ["started", "ready"]);
}

#[tokio::test]
async fn recover_demotes_stale_phases_to_paused() {
    let h = Harness::build(vec![], 2);
    let stale = record(Uuid::new_v4(), "stale.bin", JobPhase::Downloading);
    let seeded = record(Uuid::new_v4(), "seeded.bin", JobPhase::Seeding);
    *h.store.jobs.lock().unwrap() = vec![stale.clone(), seeded.clone()];

    h.manager.recover().await.unwrap();
    let jobs = h.manager.list_jobs().await;
    assert_eq!(jobs.len(), 2);
    let restored_stale = jobs.iter().find(|job| job.id == stale.id).unwrap();
    assert_eq!(restored_stale.phase, JobPhase::Paused);
    let restored_seeded = jobs.iter().find(|job| job.id == seeded.id).unwrap();
    assert_eq!(restored_seeded.phase, JobPhase::Seeding);
    // Recovery persisted the demotion.
    let saved = h.store.load().await.unwrap();
    assert!(
        saved
            .iter()
            .any(|job| job.id == stale.id && job.phase == JobPhase::Paused)
    );
}

#[tokio::test]
async fn snapshot_joins_jobs_torrents_and_disk() {
    let h = Harness::build(vec![success("visible", false)], 2);
    let job = h.manager.enqueue(vec![url("visible")], None).await.unwrap();
    let seeded = wait_phase(&h.manager, job.id, JobPhase::Seeding).await;

    let hash = seeded.info_hash.clone().unwrap();
    h.engine.with_list(vec![torrent_status(&hash)]);
    let snapshot = h.manager.status_snapshot().await;
    assert_eq!(snapshot.jobs.len(), 1);
    assert_eq!(snapshot.torrents.len(), 1);
    assert_eq!(snapshot.torrents[0].hash, hash);
    assert!(snapshot.torrents_error.is_none());
    assert_eq!(snapshot.disk.unwrap().available_bytes, 10 * 1024 * 1024);
}

#[tokio::test]
async fn snapshot_captures_rpc_and_disk_failures() {
    let h = Harness::build_with(vec![], 2, ScriptedBuilder::ok(), None, false);
    h.engine.with_list_error("connection refused");
    let snapshot = h.manager.status_snapshot().await;
    assert!(snapshot.torrents.is_empty());
    assert!(
        snapshot
            .torrents_error
            .unwrap()
            .contains("connection refused")
    );
    // No configured disk space => the probe failure is captured, not fatal.
    assert!(snapshot.disk.is_none());
}

#[tokio::test]
async fn queued_job_under_a_full_semaphore_can_be_cancelled_and_deleted() {
    // One slot occupied by a gate-blocked job; the second sits Queued.
    let h = Harness::build(vec![Outcome::CancelGate], 1);
    let first = h.manager.enqueue(vec![url("first")], None).await.unwrap();
    wait_phase(&h.manager, first.id, JobPhase::Downloading).await;
    let second = h.manager.enqueue(vec![url("second")], None).await.unwrap();

    // Cancelling a Queued job (no worker holding it) settles it in Paused.
    h.manager.pause(second.id).await.unwrap();
    wait_phase(&h.manager, second.id, JobPhase::Paused).await;
    // Deleting it while still queued unwinds cleanly.
    h.manager.delete(second.id, false).await.unwrap();
    assert!(h.manager.get_job(second.id).await.is_none());
    assert!(h.manager.get_job(first.id).await.is_some());
}

#[tokio::test]
async fn deleting_a_downloading_job_never_resurrects_it() {
    let h = Harness::build(vec![Outcome::CancelGate], 2);
    let job = h
        .manager
        .enqueue(vec![url("in-flight")], None)
        .await
        .unwrap();
    wait_phase(&h.manager, job.id, JobPhase::Downloading).await;

    h.manager.delete(job.id, false).await.unwrap();
    // Give the unwinding worker time to hit its cancel checkpoint and try
    // (illegally) to settle or persist the deleted record.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(h.manager.get_job(job.id).await.is_none());
    assert!(h.manager.list_jobs().await.is_empty());
    let saved = h.store.load().await.unwrap();
    assert!(
        saved.is_empty(),
        "deleted job resurrected in state: {saved:?}"
    );
}

#[tokio::test]
async fn rapid_pause_then_resume_is_not_clobbered_by_the_old_worker() {
    let h = Harness::build(vec![Outcome::CancelGate, success("raced", false)], 2);
    let job = h.manager.enqueue(vec![url("raced")], None).await.unwrap();
    wait_phase(&h.manager, job.id, JobPhase::Downloading).await;

    // Pause and resume back-to-back: the old worker unwinds late and must
    // not settle the job back into Paused over the fresh run.
    h.manager.pause(job.id).await.unwrap();
    h.manager.resume(job.id).await.unwrap();
    let seeded = wait_phase(&h.manager, job.id, JobPhase::Seeding).await;
    assert!(seeded.info_hash.is_some());
    tokio::time::sleep(Duration::from_millis(200)).await;
    let final_job = h.manager.get_job(job.id).await.unwrap();
    assert_eq!(final_job.phase, JobPhase::Seeding);
}

#[tokio::test]
async fn delete_all_tolerates_a_missing_torrent_file() {
    let h = Harness::build(vec![success("ghost", false)], 2);
    let job = h.manager.enqueue(vec![url("ghost")], None).await.unwrap();
    let seeded = wait_phase(&h.manager, job.id, JobPhase::Seeding).await;
    let hash = seeded.info_hash.clone().unwrap();
    // Remove the `.torrent` behind the record's back, then delete with local
    // data: the unlink must tolerate NotFound.
    std::fs::remove_file(seeded.torrent_path.clone().unwrap()).unwrap();
    h.manager.delete(job.id, true).await.unwrap();
    assert_eq!(h.engine.last_remove(&hash), Some(true));
    assert!(h.manager.list_jobs().await.is_empty());
}

#[tokio::test]
async fn delete_restores_the_record_when_torrent_removal_fails() {
    let h = Harness::build(vec![success("stubborn", false)], 2);
    let job = h
        .manager
        .enqueue(vec![url("stubborn")], None)
        .await
        .unwrap();
    wait_phase(&h.manager, job.id, JobPhase::Seeding).await;
    h.engine.with_remove_error("daemon busy");

    let err = h.manager.delete(job.id, false).await.unwrap_err();
    assert!(err.to_string().contains("daemon busy"), "{err}");
    // The record was restored, so memory and state.json stay in sync.
    let restored = h.manager.get_job(job.id).await.expect("record restored");
    assert_eq!(restored.phase, JobPhase::Seeding);
    let saved = h.store.load().await.unwrap();
    assert_eq!(saved.len(), 1);
}

#[tokio::test]
async fn recover_covers_every_phase() {
    let h = Harness::build(vec![], 2);
    let phases = [
        JobPhase::Queued,
        JobPhase::Downloading,
        JobPhase::Hashing,
        JobPhase::Paused,
        JobPhase::Failed,
        JobPhase::Seeding,
    ];
    let records: Vec<_> = phases
        .iter()
        .enumerate()
        .map(|(index, phase)| record(Uuid::new_v4(), &format!("job-{index}.bin"), *phase))
        .collect();
    *h.store.jobs.lock().unwrap() = records.clone();

    h.manager.recover().await.unwrap();
    let jobs = h.manager.list_jobs().await;
    assert_eq!(jobs.len(), phases.len());
    for (index, phase) in phases.iter().enumerate() {
        let restored = jobs
            .iter()
            .find(|job| job.id == records[index].id)
            .expect("record recovered");
        let expected = match phase {
            JobPhase::Queued | JobPhase::Downloading | JobPhase::Hashing => JobPhase::Paused,
            other => *other,
        };
        assert_eq!(restored.phase, expected, "{}", records[index].name);
    }
}

#[tokio::test]
async fn seeded_job_carries_the_agreed_info_hash() {
    // Builder and engine agree on one fixed hash, so the record's info hash,
    // the magnet link, and the daemon's torrent key all line up.
    let hash = "abcdef0123456789abcdef0123456789abcdef01";
    let builder = ScriptedBuilder::ok();
    builder.with_hash(hash);
    let h = Harness::build_with(vec![success("agreed", false)], 2, builder, None, false);
    h.engine.with_fixed_hash(hash);
    let job = h.manager.enqueue(vec![url("agreed")], None).await.unwrap();
    let seeded = wait_phase(&h.manager, job.id, JobPhase::Seeding).await;
    assert_eq!(seeded.info_hash.as_deref(), Some(hash));
    let expected_magnet = format!("magnet:?xt=urn:btih:{hash}");
    assert_eq!(
        seeded.magnet_link.as_deref(),
        Some(expected_magnet.as_str())
    );
    assert!(h.engine.is_seeded(hash));

    // Deleting the seeded job removes exactly that daemon torrent.
    h.manager.delete(job.id, false).await.unwrap();
    assert_eq!(h.engine.last_remove(hash), Some(false));
    assert!(!h.engine.is_seeded(hash));
}

#[tokio::test]
async fn control_error_branches_report_not_found_and_invalid_phase() {
    let h = Harness::build(vec![success("ctrl", false)], 2);
    // Unknown job: every control path reports not-found.
    let ghost = Uuid::new_v4();
    let not_found = ghost.simple().to_string();
    for result in [
        h.manager.pause(ghost).await.map(|_| ()),
        h.manager.resume(ghost).await.map(|_| ()),
        h.manager.delete(ghost, false).await,
    ] {
        let err = result.unwrap_err();
        assert!(err.to_string().contains(&not_found), "{err}");
    }

    // A Seeding job cannot be resumed (it has no download to re-queue);
    // pausing it stops the torrent; re-pausing is a no-op success.
    let job = h.manager.enqueue(vec![url("ctrl")], None).await.unwrap();
    wait_phase(&h.manager, job.id, JobPhase::Seeding).await;
    let refused = h.manager.resume(job.id).await.unwrap_err();
    assert!(
        refused
            .to_string()
            .contains("cannot resume a 'seeding' job")
    );
    let paused = h.manager.pause(job.id).await.unwrap();
    assert_eq!(paused.phase, JobPhase::Paused);
    let again = h.manager.pause(job.id).await.unwrap();
    assert_eq!(again.phase, JobPhase::Paused);
}

#[tokio::test]
async fn pause_error_branches_cover_failed_and_hashless_seeding() {
    let h = Harness::build(vec![], 2);
    // Recovery keeps `Failed` and `Seeding` as-is, so both can be driven
    // straight into their erroring pause branches.
    let failed = record(Uuid::new_v4(), "failed.bin", JobPhase::Failed);
    let hashless = record(Uuid::new_v4(), "hashless.bin", JobPhase::Seeding);
    *h.store.jobs.lock().unwrap() = vec![failed.clone(), hashless.clone()];
    h.manager.recover().await.unwrap();

    let err = h.manager.pause(failed.id).await.unwrap_err();
    assert!(
        err.to_string().contains("cannot pause a 'failed' job"),
        "{err}"
    );
    let err = h.manager.pause(hashless.id).await.unwrap_err();
    assert!(
        err.to_string().contains("seeding job carries no info hash"),
        "{err}"
    );
}

#[tokio::test]
async fn unlink_failure_restores_the_record() {
    let h = Harness::build(vec![], 2);
    // A Seeding record whose `.torrent` path is actually a directory: the
    // unlink fails with something other than NotFound, so the record must
    // come back and the error must propagate.
    let dir = h.torrents_dir().join("not-a-file.torrent");
    std::fs::create_dir(&dir).unwrap();
    let mut seeded = record(Uuid::new_v4(), "stubborn.bin", JobPhase::Seeding);
    seeded.info_hash = Some("feedface".to_owned());
    seeded.torrent_path = Some(dir);
    *h.store.jobs.lock().unwrap() = vec![seeded.clone()];
    h.manager.recover().await.unwrap();

    let err = h.manager.delete(seeded.id, true).await.unwrap_err();
    assert!(err.to_string().contains("not-a-file.torrent"), "{err}");
    let restored = h.manager.get_job(seeded.id).await.expect("record restored");
    assert_eq!(restored.phase, JobPhase::Seeding);
}

/// Emits two live-speed ticks at the start of a download, then parks until
/// the test releases it — a sampling window for `get_progress` while the
/// job is `Downloading` (pause / delete / failure / completion scenarios).
struct TelemetryGate {
    entered: mpsc::Sender<()>,
    release: Arc<Notify>,
    fail: bool,
}

#[async_trait]
impl Downloader for TelemetryGate {
    async fn download_job(
        &self,
        _urls: &[String],
        _staging_dir: &Path,
        downloads_dir: &Path,
        output_name: Option<&str>,
        _cancel: CancellationToken,
        progress_tx: mpsc::Sender<DownloadProgress>,
    ) -> Result<PathBuf> {
        for bytes in [16u64, 32] {
            progress_tx
                .send(DownloadProgress {
                    downloaded_bytes: bytes,
                    total_bytes: Some(64),
                    speed_bps: 1024,
                    completed_files: 0,
                    total_files: 1,
                    current_file_bytes: bytes,
                    current_file_total: Some(64),
                })
                .await
                .ok();
        }
        let _ = self.entered.send(()).await;
        self.release.notified().await;
        if self.fail {
            return Err(MagnetizeError::Http("telemetry gate failed".to_owned()));
        }
        let name = output_name
            .map(str::to_owned)
            .unwrap_or("model.bin".to_owned());
        let path = downloads_dir.join(name);
        std::fs::write(&path, vec![0xAB; 64]).map_err(|err| MagnetizeError::io(&path, err))?;
        Ok(path)
    }

    async fn cleanup_staging(
        &self,
        _urls: &[String],
        _staging_dir: &Path,
        _output_name: Option<&str>,
    ) -> Result<()> {
        Ok(())
    }

    fn available_space(&self, _path: &Path) -> Result<DiskSpace> {
        Ok(DiskSpace {
            available_bytes: 10 * 1024 * 1024,
            total_bytes: 100 * 1024 * 1024,
        })
    }
}

/// Polls until the job reports live telemetry, panicking after ~5 seconds.
async fn wait_progress(manager: &JobManager, job_id: JobId) -> DownloadProgress {
    for _ in 0..200 {
        if let Some(progress) = manager.get_progress(job_id).await {
            return progress;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("job {job_id} never reported live progress");
}

fn telemetry_harness(fail: bool) -> (Harness, mpsc::Receiver<()>, Arc<Notify>) {
    telemetry_harness_with(fail, Arc::new(ScriptedBuilder::ok()))
}

/// As [`telemetry_harness`], but with an explicit builder fake (e.g. a
/// gated builder that parks mid-`build`) instead of the scripted one.
fn telemetry_harness_with(
    fail: bool,
    builder: Arc<dyn TorrentBuilder>,
) -> (Harness, mpsc::Receiver<()>, Arc<Notify>) {
    let (entered_tx, entered_rx) = mpsc::channel(1);
    let release = Arc::new(Notify::new());
    let gate = Arc::new(TelemetryGate {
        entered: entered_tx,
        release: Arc::clone(&release),
        fail,
    });
    let h = Harness::build_with_parts(gate, builder, 2);
    (h, entered_rx, release)
}

#[tokio::test]
async fn live_progress_is_sampled_during_download_and_cleared_on_seeding() {
    let (h, mut entered_rx, release) = telemetry_harness(false);
    let job = h.manager.enqueue(vec![url("model")], None).await.unwrap();
    wait_phase(&h.manager, job.id, JobPhase::Downloading).await;
    entered_rx.recv().await.expect("downloader parked");

    // The last tick is live: the snapshot mirrors the telemetry table.
    let progress = wait_progress(&h.manager, job.id).await;
    assert_eq!(progress.downloaded_bytes, 32);
    assert_eq!(progress.speed_bps, 1024);
    assert!(
        h.manager
            .status_snapshot()
            .await
            .progress
            .contains_key(&job.id)
    );

    // Seeding ends the telemetry: the live table entry is removed.
    release.notify_one();
    wait_phase(&h.manager, job.id, JobPhase::Seeding).await;
    assert!(h.manager.get_progress(job.id).await.is_none());
    assert!(h.manager.status_snapshot().await.progress.is_empty());
}

#[tokio::test]
async fn pause_zeroes_the_live_speed_without_losing_position() {
    let (h, mut entered_rx, release) = telemetry_harness(false);
    let job = h.manager.enqueue(vec![url("model")], None).await.unwrap();
    wait_phase(&h.manager, job.id, JobPhase::Downloading).await;
    entered_rx.recv().await.expect("downloader parked");
    wait_progress(&h.manager, job.id).await;

    // Pausing keeps the position but pins the speed to zero on the transition.
    h.manager.pause(job.id).await.unwrap();
    let paused = h
        .manager
        .get_progress(job.id)
        .await
        .expect("telemetry survives the pause");
    assert_eq!(paused.speed_bps, 0);
    assert_eq!(paused.downloaded_bytes, 32);

    // The unwinding worker settles into `Paused` without reviving the rate.
    release.notify_one();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let paused = h
        .manager
        .get_progress(job.id)
        .await
        .expect("telemetry still there");
    assert_eq!(paused.speed_bps, 0);
    assert_eq!(
        h.manager.get_job(job.id).await.expect("job").phase,
        JobPhase::Paused
    );
}

#[tokio::test]
async fn a_failed_job_clears_its_live_telemetry() {
    let (h, mut entered_rx, release) = telemetry_harness(true);
    let job = h.manager.enqueue(vec![url("model")], None).await.unwrap();
    wait_phase(&h.manager, job.id, JobPhase::Downloading).await;
    entered_rx.recv().await.expect("downloader parked");
    wait_progress(&h.manager, job.id).await;

    release.notify_one();
    wait_phase(&h.manager, job.id, JobPhase::Failed).await;
    assert!(h.manager.get_progress(job.id).await.is_none());
    assert!(h.manager.status_snapshot().await.progress.is_empty());
}

#[tokio::test]
async fn delete_clears_the_live_telemetry() {
    let (h, mut entered_rx, release) = telemetry_harness(false);
    let job = h.manager.enqueue(vec![url("model")], None).await.unwrap();
    wait_phase(&h.manager, job.id, JobPhase::Downloading).await;
    entered_rx.recv().await.expect("downloader parked");
    wait_progress(&h.manager, job.id).await;

    h.manager.delete(job.id, true).await.unwrap();
    assert!(h.manager.get_progress(job.id).await.is_none());

    // The parked worker unwinds without resurrecting anything.
    release.notify_one();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(h.manager.get_progress(job.id).await.is_none());
    assert!(h.manager.get_job(job.id).await.is_none());
}

/// A fixed telemetry tick at the given speed — the stale-worker fixture's
/// only payload.
fn tick(speed: u64) -> DownloadProgress {
    DownloadProgress {
        downloaded_bytes: 32,
        total_bytes: Some(64),
        speed_bps: speed,
        completed_files: 0,
        total_files: 1,
        current_file_bytes: 32,
        current_file_total: Some(64),
    }
}

/// Emits one live tick, parks until released, then emits a second tick —
/// landing *after* the test paused the job — before unwinding on the
/// already-cancelled token: the stale-worker scenario the `apply_progress`
/// generation guard defends against.
struct LateTickGate {
    entered: mpsc::Sender<()>,
    release: Arc<Notify>,
}

#[async_trait]
impl Downloader for LateTickGate {
    async fn download_job(
        &self,
        _urls: &[String],
        _staging_dir: &Path,
        _downloads_dir: &Path,
        _output_name: Option<&str>,
        cancel: CancellationToken,
        progress_tx: mpsc::Sender<DownloadProgress>,
    ) -> Result<PathBuf> {
        progress_tx.send(tick(1024)).await.ok();
        let _ = self.entered.send(()).await;
        self.release.notified().await;
        // The late tick: the run's token is already cancelled by now.
        progress_tx.send(tick(4096)).await.ok();
        cancel.cancelled().await;
        Err(MagnetizeError::Cancelled)
    }

    async fn cleanup_staging(
        &self,
        _urls: &[String],
        _staging_dir: &Path,
        _output_name: Option<&str>,
    ) -> Result<()> {
        Ok(())
    }

    fn available_space(&self, _path: &Path) -> Result<DiskSpace> {
        Ok(DiskSpace {
            available_bytes: 10 * 1024 * 1024,
            total_bytes: 100 * 1024 * 1024,
        })
    }
}

#[tokio::test]
async fn a_late_tick_after_a_pause_cannot_revive_the_speed() {
    let (entered_tx, mut entered_rx) = mpsc::channel(1);
    let release = Arc::new(Notify::new());
    let dl = Arc::new(LateTickGate {
        entered: entered_tx,
        release: Arc::clone(&release),
    });
    let h = Harness::build_with_parts(dl, Arc::new(ScriptedBuilder::ok()), 2);
    let job = h.manager.enqueue(vec![url("late")], None).await.unwrap();
    wait_phase(&h.manager, job.id, JobPhase::Downloading).await;
    entered_rx.recv().await.expect("downloader parked");
    let progress = wait_progress(&h.manager, job.id).await;
    assert_eq!(progress.speed_bps, 1024);

    // Pause: the run's token cancels and the speed is pinned to zero.
    h.manager.pause(job.id).await.unwrap();
    let paused = h
        .manager
        .get_progress(job.id)
        .await
        .expect("telemetry survives the pause");
    assert_eq!(paused.speed_bps, 0);

    // Release: the downloader emits its late tick from the cancelled run,
    // then unwinds — the stale tick must not revive the speed or bytes.
    release.notify_one();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let paused = h
        .manager
        .get_progress(job.id)
        .await
        .expect("telemetry still there");
    assert_eq!(paused.speed_bps, 0, "a stale tick revived the speed");
    assert_eq!(paused.downloaded_bytes, 32);
    assert_eq!(
        h.manager.get_job(job.id).await.expect("job").phase,
        JobPhase::Paused
    );
}

#[tokio::test]
async fn entering_hashing_clears_the_live_telemetry() {
    let (entered_tx, mut builder_rx) = mpsc::channel(1);
    let (built_tx, mut built_rx) = mpsc::channel(1);
    let builder_release = Arc::new(Notify::new());
    let builder = Arc::new(GatedBuilder {
        entered: entered_tx,
        built: built_tx,
        release: builder_release.clone(),
        fail: None,
    });
    let (h, mut entered_rx, release) = telemetry_harness_with(false, builder);
    let job = h.manager.enqueue(vec![url("model")], None).await.unwrap();
    wait_phase(&h.manager, job.id, JobPhase::Downloading).await;
    entered_rx.recv().await.expect("downloader parked");
    wait_progress(&h.manager, job.id).await;

    // The download completes and the pipeline enters `Hashing`: the live
    // telemetry entry is removed with the transition.
    release.notify_one();
    wait_phase(&h.manager, job.id, JobPhase::Hashing).await;
    builder_rx.recv().await.expect("builder parked in build");
    assert!(h.manager.get_progress(job.id).await.is_none());
    assert!(h.manager.status_snapshot().await.progress.is_empty());

    // Let the builder finish so the test tears down a settled pipeline.
    builder_release.notify_one();
    built_rx.recv().await.expect("builder wrote the .torrent");
    wait_phase(&h.manager, job.id, JobPhase::Seeding).await;
}

#[tokio::test]
async fn cancel_pre_seeding_clears_the_live_telemetry() {
    let (h, mut entered_rx, release) = telemetry_harness(false);
    let job = h.manager.enqueue(vec![url("model")], None).await.unwrap();
    wait_phase(&h.manager, job.id, JobPhase::Downloading).await;
    entered_rx.recv().await.expect("downloader parked");
    wait_progress(&h.manager, job.id).await;

    // The atomic cancel removes the record — and its live telemetry.
    let cancelled = h
        .manager
        .cancel_pre_seeding(job.id)
        .await
        .expect("cancel ok")
        .expect("job was still pre-seeding");
    assert_eq!(cancelled.phase, JobPhase::Downloading);
    assert!(h.manager.get_progress(job.id).await.is_none());

    // The unwinding worker must not resurrect the telemetry.
    release.notify_one();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(h.manager.get_progress(job.id).await.is_none());
    assert!(h.manager.get_job(job.id).await.is_none());
}

/// A builder that parks inside `build` until released by the test, so a job
/// can be deleted mid-hash and the pre-`add_torrent` cancel guard exercised.
struct GatedBuilder {
    entered: mpsc::Sender<()>,
    built: mpsc::Sender<()>,
    release: Arc<Notify>,
    /// When set, `build` fails with this reason after the gate releases —
    /// exercising a deleted job whose hashing run fails before `add_torrent`.
    fail: Option<String>,
}

#[async_trait]
impl TorrentBuilder for GatedBuilder {
    async fn build(
        &self,
        payload_path: &Path,
        torrents_dir: &Path,
        _piece_size_kib: u32,
        _public_ip: Option<&str>,
        _peer_port: u16,
    ) -> Result<TorrentArtifact> {
        let _ = self.entered.send(()).await;
        self.release.notified().await;
        if let Some(reason) = &self.fail {
            return Err(MagnetizeError::Torrent(reason.clone()));
        }
        let info_hash = Uuid::new_v4().simple().to_string();
        let payload_name = payload_path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "payload".to_owned());
        let torrent_path = torrents_dir.join(format!("{payload_name}.torrent"));
        std::fs::write(&torrent_path, b"stub torrent")
            .map_err(|err| MagnetizeError::io(&torrent_path, err))?;
        // Signal *after* the write, so the test knows the file is on disk.
        let _ = self.built.send(()).await;
        Ok(TorrentArtifact {
            info_hash,
            torrent_path,
            magnet_link: "magnet:?xt=urn:btih:stub".to_owned(),
            piece_count: 1,
            total_size: 0,
        })
    }
}

#[tokio::test]
async fn delete_during_torrent_build_unlinks_the_orphan() {
    let (entered_tx, mut entered_rx) = mpsc::channel(1);
    let (built_tx, mut built_rx) = mpsc::channel(1);
    let release = Arc::new(Notify::new());
    let h = Harness::build_with_builder(
        vec![success("ghosted", false)],
        2,
        Arc::new(GatedBuilder {
            entered: entered_tx,
            built: built_tx,
            release: Arc::clone(&release),
            fail: None,
        }),
        None,
        false,
    );
    let job = h.manager.enqueue(vec![url("ghosted")], None).await.unwrap();
    wait_phase(&h.manager, job.id, JobPhase::Hashing).await;
    entered_rx.recv().await.expect("builder parked in build");

    // Delete mid-build, then let the builder finish writing the `.torrent`.
    h.manager.delete(job.id, false).await.unwrap();
    release.notify_one();
    built_rx.recv().await.expect("builder wrote the .torrent");

    // The unwinding run must unlink the `.torrent` file it wrote and discard
    // the finalized payload its deleted job can no longer seed.
    let payload = h.downloads_dir().join("ghosted.bin");
    let mut cleaned = false;
    for _ in 0..200 {
        let entries = std::fs::read_dir(h.torrents_dir()).expect("readable torrents dir");
        if entries.count() == 0 && !payload.exists() {
            cleaned = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        cleaned,
        "the cancelled run orphaned a .torrent file or payload"
    );
    assert!(
        !payload.exists(),
        "the orphaned payload was discarded with the job"
    );
    // The stale run never reached `add_torrent`, and the delete stuck.
    assert_eq!(h.engine.torrent_count(), 0);
    assert!(!h.engine.calls().iter().any(|call| call == "add"));
    assert!(h.manager.get_job(job.id).await.is_none());
    assert!(h.store.load().await.unwrap().is_empty());
}

// ---- Phase 7: pre-seeding cancel cleanup & finalization race ----

#[tokio::test]
async fn pause_preserves_staging_so_resume_can_replay_parts() {
    let dl = Arc::new(ScriptedDownloader::new(vec![Outcome::CancelGate], None));
    let h = Harness::build_with_downloader(dl.clone());
    let job = h
        .manager
        .enqueue(vec![url("resumable")], None)
        .await
        .unwrap();
    wait_phase(&h.manager, job.id, JobPhase::Downloading).await;

    h.manager.pause(job.id).await.unwrap();
    wait_phase(&h.manager, job.id, JobPhase::Paused).await;
    // Let the unwinding worker settle: a pause must never clean staging,
    // so the `.part` files survive for a byte-offset resume.
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(dl.cleanup_calls().is_empty(), "pause kept the .part files");
}

#[tokio::test]
async fn deleting_a_paused_preseeding_job_cleans_staging() {
    let dl = Arc::new(ScriptedDownloader::new(vec![Outcome::CancelGate], None));
    let h = Harness::build_with_downloader(dl.clone());
    let job = h.manager.enqueue(vec![url("staged")], None).await.unwrap();
    wait_phase(&h.manager, job.id, JobPhase::Downloading).await;
    h.manager.pause(job.id).await.unwrap();
    wait_phase(&h.manager, job.id, JobPhase::Paused).await;

    h.manager.delete(job.id, false).await.unwrap();

    assert!(h.manager.get_job(job.id).await.is_none());
    assert_eq!(
        dl.cleanup_calls(),
        [CleanupCall {
            urls: vec![url("staged")],
            output_name: None,
        }],
        "delete of an idle pre-seeding job cleaned staging"
    );
}

#[tokio::test]
async fn deleting_a_failed_preseeding_job_cleans_staging() {
    let dl = Arc::new(ScriptedDownloader::new(
        vec![Outcome::Fail("dropped".to_owned())],
        None,
    ));
    let h = Harness::build_with_downloader(dl.clone());
    let job = h.manager.enqueue(vec![url("flaky")], None).await.unwrap();
    wait_phase(&h.manager, job.id, JobPhase::Failed).await;

    h.manager.delete(job.id, true).await.unwrap();

    assert!(h.manager.get_job(job.id).await.is_none());
    assert_eq!(
        dl.cleanup_calls(),
        [CleanupCall {
            urls: vec![url("flaky")],
            output_name: None,
        }],
        "delete of a failed pre-seeding job cleaned staging"
    );
}

#[tokio::test]
async fn deleting_a_downloading_job_cleans_staging_when_the_worker_unwinds() {
    let dl = Arc::new(ScriptedDownloader::new(vec![Outcome::CancelGate], None));
    let h = Harness::build_with_downloader(dl.clone());
    let job = h.manager.enqueue(vec![url("racing")], None).await.unwrap();
    wait_phase(&h.manager, job.id, JobPhase::Downloading).await;

    // Delete while the worker is parked: the delete itself must not clean up
    // (the worker may still hold open handles) — the unwinding worker does.
    h.manager.delete(job.id, false).await.unwrap();
    assert!(h.manager.get_job(job.id).await.is_none());

    let mut cleaned = false;
    for _ in 0..200 {
        if !dl.cleanup_calls().is_empty() {
            cleaned = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(cleaned, "the unwinding worker cleaned staging");
    assert_eq!(
        dl.cleanup_calls(),
        [CleanupCall {
            urls: vec![url("racing")],
            output_name: None,
        }]
    );
}

#[tokio::test]
async fn finalization_race_single_file_payload_is_removed() {
    let (written_tx, mut written_rx) = mpsc::channel(1);
    let release = Arc::new(Notify::new());
    let dl = Arc::new(RaceDownloader::new(
        "race.bin",
        vec![7; 32],
        RaceMode::File,
        written_tx,
        release.clone(),
    ));
    let h = Harness::build_with_downloader(dl.clone());
    let job = h
        .manager
        .enqueue(vec![url("race")], Some("race.bin".to_owned()))
        .await
        .unwrap();

    wait_phase(&h.manager, job.id, JobPhase::Downloading).await;
    written_rx.recv().await.expect("payload written");
    // Delete while the payload is parked inside `download_job`, i.e. just
    // before the hashing handoff — the classic finalization race.
    h.manager.delete(job.id, false).await.unwrap();
    release.notify_one();

    // The unwinding worker must remove the orphaned payload...
    let payload = h.downloads_dir().join("race.bin");
    let mut removed = false;
    for _ in 0..200 {
        if !payload.exists() {
            removed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(removed, "orphaned payload survived the race");
    assert_eq!(
        dl.cleanup_calls(),
        [CleanupCall {
            urls: vec![url("race")],
            output_name: Some("race.bin".to_owned()),
        }]
    );

    // ...so a follow-up enqueue of the same name cannot collide on
    // finalize with "destination already exists".
    let again = h
        .manager
        .enqueue(vec![url("race")], Some("race.bin".to_owned()))
        .await
        .unwrap();
    let seeded = wait_phase(&h.manager, again.id, JobPhase::Seeding).await;
    assert!(seeded.info_hash.is_some());
    assert!(payload.exists(), "re-enqueue re-created the payload");
}

#[tokio::test]
async fn finalization_race_bundle_directory_is_removed() {
    let (written_tx, mut written_rx) = mpsc::channel(1);
    let release = Arc::new(Notify::new());
    let dl = Arc::new(RaceDownloader::new(
        "race-bundle",
        vec![5; 16],
        RaceMode::Bundle,
        written_tx,
        release.clone(),
    ));
    let h = Harness::build_with_downloader(dl.clone());
    let job = h
        .manager
        .enqueue(vec![url("race-bundle")], None)
        .await
        .unwrap();

    wait_phase(&h.manager, job.id, JobPhase::Downloading).await;
    written_rx.recv().await.expect("bundle written");
    let bundle = h.downloads_dir().join("race-bundle");
    assert!(bundle.is_dir(), "bundle directory materialized");
    assert!(bundle.join("a.bin").exists());

    h.manager.delete(job.id, false).await.unwrap();
    release.notify_one();

    // A multi-URL payload is a directory: removal must fall back to
    // `remove_dir_all` after `remove_file` reports `IsADirectory`.
    let mut removed = false;
    for _ in 0..200 {
        if !bundle.exists() {
            removed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(removed, "orphaned bundle survived the race");
    assert_eq!(
        dl.cleanup_calls(),
        [CleanupCall {
            urls: vec![url("race-bundle")],
            output_name: None,
        }]
    );
}

#[tokio::test]
async fn finalization_race_guard_refuses_payload_outside_downloads() {
    let (written_tx, mut written_rx) = mpsc::channel(1);
    let release = Arc::new(Notify::new());
    let dl = Arc::new(RaceDownloader::new(
        "escape.bin",
        vec![9; 16],
        RaceMode::Outside,
        written_tx,
        release.clone(),
    ));
    let h = Harness::build_with_downloader(dl.clone());
    let job = h.manager.enqueue(vec![url("escape")], None).await.unwrap();

    wait_phase(&h.manager, job.id, JobPhase::Downloading).await;
    written_rx.recv().await.expect("payload written");
    // The payload lives beside (not inside) `downloads_dir`.
    let outside = h.dirs.path().join("escape.bin");
    assert!(outside.exists());

    h.manager.delete(job.id, false).await.unwrap();
    release.notify_one();

    // Poll for the staging cleanup, which runs *after* the payload guard:
    // once it lands, the guard branch has definitely been evaluated.
    let mut cleaned = false;
    for _ in 0..200 {
        if !dl.cleanup_calls().is_empty() {
            cleaned = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(cleaned, "guard path never reached cleanup_staging");
    // Defense in depth: a payload outside `downloads_dir` is refused.
    assert!(outside.exists(), "guard removed a payload it should refuse");
    assert_eq!(dl.cleanup_calls().len(), 1);
}

/// Downloader that parks inside `download_job` until released, then fails
/// with a non-`Cancelled` error — reproducing a delete that races an
/// unwinding failure, where `delete` itself only cleans idle phases and the
/// pipeline's `Err` arm owns the staging cleanup.
struct FailGateDownloader {
    entered: mpsc::Sender<()>,
    release: Arc<Notify>,
    cleanups: Mutex<Vec<CleanupCall>>,
}

impl FailGateDownloader {
    /// Every `cleanup_staging` invocation recorded so far.
    fn cleanup_calls(&self) -> Vec<CleanupCall> {
        self.cleanups.lock().expect("cleanup lock").clone()
    }
}

#[async_trait]
impl Downloader for FailGateDownloader {
    async fn download_job(
        &self,
        _urls: &[String],
        _staging_dir: &Path,
        _downloads_dir: &Path,
        _output_name: Option<&str>,
        _cancel: CancellationToken,
        _progress_tx: mpsc::Sender<DownloadProgress>,
    ) -> Result<PathBuf> {
        let _ = self.entered.send(()).await;
        self.release.notified().await;
        Err(MagnetizeError::Http("connection dropped".to_owned()))
    }

    async fn cleanup_staging(
        &self,
        urls: &[String],
        _staging_dir: &Path,
        output_name: Option<&str>,
    ) -> Result<()> {
        self.cleanups
            .lock()
            .expect("cleanup lock")
            .push(CleanupCall {
                urls: urls.to_vec(),
                output_name: output_name.map(str::to_owned),
            });
        Ok(())
    }

    fn available_space(&self, _path: &Path) -> Result<DiskSpace> {
        Ok(DiskSpace {
            available_bytes: 10 * 1024 * 1024,
            total_bytes: 100 * 1024 * 1024,
        })
    }
}

#[tokio::test]
async fn deleting_a_downloading_job_whose_download_fails_cleans_staging() {
    let (entered_tx, mut entered_rx) = mpsc::channel(1);
    let release = Arc::new(Notify::new());
    let dl = Arc::new(FailGateDownloader {
        entered: entered_tx,
        release: Arc::clone(&release),
        cleanups: Mutex::new(Vec::new()),
    });
    let h = Harness::build_with_downloader(dl.clone());
    let job = h
        .manager
        .enqueue(vec![url("failgate")], None)
        .await
        .unwrap();
    wait_phase(&h.manager, job.id, JobPhase::Downloading).await;
    entered_rx.recv().await.expect("downloader parked");

    // Delete while parked, then let the downloader fail with a non-`Cancelled`
    // error: `delete` only cleans idle phases, so the unwinding worker owns
    // the staging cleanup.
    h.manager.delete(job.id, false).await.unwrap();
    release.notify_one();

    let mut cleaned = false;
    for _ in 0..200 {
        if !dl.cleanup_calls().is_empty() {
            cleaned = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(cleaned, "the failing worker cleaned staging");
    assert_eq!(
        dl.cleanup_calls(),
        [CleanupCall {
            urls: vec![url("failgate")],
            output_name: None,
        }]
    );
    // The failure never resurrected the deleted job.
    assert!(h.manager.get_job(job.id).await.is_none());
    assert!(h.store.load().await.unwrap().is_empty());
}

#[tokio::test]
async fn deleting_a_hashing_job_whose_build_fails_discards_the_payload() {
    let (entered_tx, mut entered_rx) = mpsc::channel(1);
    let (built_tx, _built_rx) = mpsc::channel(1);
    let release = Arc::new(Notify::new());
    let dl = Arc::new(ScriptedDownloader::new(
        vec![success("hashfail", false)],
        None,
    ));
    let h = Harness::build_with_parts(
        dl.clone(),
        Arc::new(GatedBuilder {
            entered: entered_tx,
            built: built_tx,
            release: Arc::clone(&release),
            fail: Some("piece walk died".to_owned()),
        }),
        2,
    );
    let job = h
        .manager
        .enqueue(vec![url("hashfail")], None)
        .await
        .unwrap();
    wait_phase(&h.manager, job.id, JobPhase::Hashing).await;
    entered_rx.recv().await.expect("builder parked in build");

    // Delete while parked, then let `build` fail: no artifact or hash exists
    // yet, so the unwinding worker must discard the finalized payload and
    // the staging root on its way out.
    h.manager.delete(job.id, false).await.unwrap();
    release.notify_one();

    let payload = h.downloads_dir().join("hashfail.bin");
    let mut cleaned = false;
    for _ in 0..200 {
        if !dl.cleanup_calls().is_empty() {
            cleaned = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(cleaned, "the unwinding worker cleaned staging");
    assert!(!payload.exists(), "the orphaned payload was discarded");
    assert_eq!(
        dl.cleanup_calls(),
        [CleanupCall {
            urls: vec![url("hashfail")],
            output_name: None,
        }]
    );
    assert!(h.manager.get_job(job.id).await.is_none());
    assert!(!h.engine.calls().iter().any(|call| call == "add"));
}

#[tokio::test]
async fn deleting_a_queued_job_cleans_staging() {
    let dl = Arc::new(ScriptedDownloader::new(vec![Outcome::CancelGate], None));
    let h = Harness::build_with_parts(dl.clone(), Arc::new(ScriptedBuilder::ok()), 1);
    let first = h.manager.enqueue(vec![url("first")], None).await.unwrap();
    wait_phase(&h.manager, first.id, JobPhase::Downloading).await;
    let second = h.manager.enqueue(vec![url("second")], None).await.unwrap();
    // The single-slot cap holds job two in `Queued` behind a parked worker.
    assert_eq!(
        h.manager.get_job(second.id).await.unwrap().phase,
        JobPhase::Queued
    );

    // A `Queued` delete is an idle-phase delete: `delete` itself reclaims the
    // staging root synchronously, since the parked worker never runs the
    // pipeline to clean up after itself.
    h.manager.delete(second.id, false).await.unwrap();
    assert!(h.manager.get_job(second.id).await.is_none());
    assert_eq!(
        dl.cleanup_calls(),
        [CleanupCall {
            urls: vec![url("second")],
            output_name: None,
        }]
    );
    // The cap-holder is still downloading.
    assert_eq!(
        h.manager.get_job(first.id).await.unwrap().phase,
        JobPhase::Downloading
    );
}

// ---- Phase 14: enqueue_paused, resume, and never-started cancel/delete ----

#[tokio::test]
async fn enqueue_paused_starts_no_worker_and_persists_paused() {
    // `space: None` makes the pipeline's disk pre-flight fail: a job that
    // spawned a worker would settle in `Failed`, so one that *stays*
    // `Paused` proves neither the downloader nor the disk probe ran.
    let dl = Arc::new(ScriptedDownloader::new(vec![Outcome::CancelGate], None));
    let h = Harness::build_with_downloader(dl.clone());
    let job = h
        .manager
        .enqueue_paused(vec![url("sleeper")], Some("sleeper.bin".to_owned()))
        .await
        .unwrap();

    assert_eq!(job.phase, JobPhase::Paused);
    assert!(job.info_hash.is_none());
    assert_eq!(job.downloaded_bytes, 0);
    assert!(job.total_bytes.is_none());

    // No worker was spawned: the record stays `Paused` and nothing touched
    // the downloader, the disk probe, or Transmission.
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        h.manager.get_job(job.id).await.expect("job").phase,
        JobPhase::Paused
    );
    assert!(h.engine.calls().is_empty());
    assert!(dl.cleanup_calls().is_empty());

    // The paused record is durable: it round-trips through the store.
    let saved = h.store.load().await.unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].id, job.id);
    assert_eq!(saved[0].phase, JobPhase::Paused);
}

#[tokio::test]
async fn resume_from_enqueue_paused_runs_the_pipeline_end_to_end() {
    let dl = Arc::new(ScriptedDownloader::new(
        vec![success("woken", false)],
        Some(DiskSpace {
            available_bytes: 10 * 1024 * 1024,
            total_bytes: 100 * 1024 * 1024,
        }),
    ));
    let h = Harness::build_with_downloader(dl);
    let job = h
        .manager
        .enqueue_paused(vec![url("woken")], None)
        .await
        .unwrap();
    assert_eq!(job.phase, JobPhase::Paused);

    // The pre-seeding resume path: a fresh run is registered and the
    // pipeline replays from the (empty) staging root to `Seeding`.
    let queued = h.manager.resume(job.id).await.unwrap();
    assert_eq!(queued.phase, JobPhase::Queued);
    let seeded = wait_phase(&h.manager, job.id, JobPhase::Seeding).await;
    assert!(seeded.info_hash.is_some());
    // The finalized payload landed in the downloads directory.
    assert!(h.downloads_dir().join("woken.bin").exists());
}

#[tokio::test]
async fn recover_keeps_a_never_started_paused_job() {
    let h = Harness::build(vec![Outcome::CancelGate], 2);
    let job = h
        .manager
        .enqueue_paused(vec![url("dream")], None)
        .await
        .unwrap();
    assert_eq!(job.phase, JobPhase::Paused);

    // Recovery rewrites `Queued`/`Downloading`/`Hashing` to `Paused` but
    // never starts a worker: the never-started record survives untouched.
    h.manager.recover().await.unwrap();
    let restored = h.manager.get_job(job.id).await.expect("job");
    assert_eq!(restored.phase, JobPhase::Paused);
    assert!(h.engine.calls().is_empty());
}

#[tokio::test]
async fn cancel_and_delete_a_never_started_paused_job() {
    // A never-started paused job has no staging directory, yet both cancel
    // paths still run the staging cleanup — which is idempotent on a
    // missing root (the real downloader tolerates `NotFound`).
    let dl = Arc::new(ScriptedDownloader::new(vec![Outcome::CancelGate], None));
    let h = Harness::build_with_downloader(dl.clone());

    let first = h
        .manager
        .enqueue_paused(vec![url("never")], None)
        .await
        .unwrap();
    let cancelled = h
        .manager
        .cancel_pre_seeding(first.id)
        .await
        .expect("cancel ok")
        .expect("job was still pre-seeding");
    assert_eq!(cancelled.phase, JobPhase::Paused);
    assert!(h.manager.get_job(first.id).await.is_none());
    assert_eq!(
        dl.cleanup_calls(),
        [CleanupCall {
            urls: vec![url("never")],
            output_name: None,
        }]
    );

    let second = h
        .manager
        .enqueue_paused(vec![url("never2")], None)
        .await
        .unwrap();
    h.manager.delete(second.id, false).await.unwrap();
    assert!(h.manager.get_job(second.id).await.is_none());
    assert_eq!(dl.cleanup_calls().len(), 2);
    assert!(h.store.load().await.unwrap().is_empty());
}
