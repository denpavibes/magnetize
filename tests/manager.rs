//! Integration tests for the [`JobManager`] lifecycle engine: pipeline
//! happy paths, concurrency capping, pause/resume, deletion, failure
//! notification, recovery, and status snapshots — all against in-memory
//! trait fakes (no network, no real Transmission).

mod common;

use common::{Harness, Outcome, ScriptedBuilder, record, torrent_status, wait_phase};
use magnetize::{
    domain::{JobPhase, Notification},
    traits::StateStore,
};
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

    // The fake builder and fake engine each mint their own hash (the real
    // Transmission agrees with the builder, so this divergence is fake-only).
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
