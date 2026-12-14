//! In-memory fakes for the [`JobManager`] trait objects, shared by
//! `tests/manager.rs` and `tests/bot.rs`.
//!
//! `#![allow(dead_code)]`: not every fake knob is used by every test crate;
//! this is a test-harness module, not production code.

#![allow(dead_code)]

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use chrono::Utc;
use tempfile::TempDir;
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use magnetize::{
    config::{DownloadConfig, PathsConfig},
    domain::{
        DiskSpace, DownloadProgress, JobId, JobPhase, JobRecord, Notification, TorrentArtifact,
        TorrentStatus, TransmissionState,
    },
    error::{MagnetizeError, Result},
    manager::{JobManager, ManagerConfig},
    traits::{Downloader, Notifier, StateStore, TorrentBuilder, TorrentEngine},
};

/// `StateStore` backed by a plain in-memory vector.
#[derive(Default)]
pub struct MemStore {
    /// Public so recovery/snapshot fixtures can pre-seed state directly.
    pub jobs: Mutex<Vec<JobRecord>>,
}

#[async_trait]
impl StateStore for MemStore {
    async fn load(&self) -> Result<Vec<JobRecord>> {
        Ok(self.jobs.lock().unwrap().clone())
    }

    async fn save(&self, jobs: &[JobRecord]) -> Result<()> {
        *self.jobs.lock().unwrap() = jobs.to_vec();
        Ok(())
    }
}

/// What a single `download_job` invocation should do.
#[derive(Clone)]
pub enum Outcome {
    /// Write `contents` under `downloads_dir`, optionally emitting progress.
    Success {
        file_name: String,
        contents: Vec<u8>,
        progress: bool,
    },
    /// Block until `cancel` fires, then report cancellation.
    CancelGate,
    /// Emit one live-speed progress tick, then park until `cancel` fires and
    /// report cancellation — the job stays `Downloading` with live telemetry.
    ProgressGate { contents: Vec<u8> },
    /// Fail immediately with the given reason.
    Fail(String),
}

/// One recorded `cleanup_staging` invocation, for assertions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CleanupCall {
    pub urls: Vec<String>,
    pub output_name: Option<String>,
}

/// Scripted downloader: pops one `Outcome` per call, repeating the last one
/// when the script is exhausted. Records every `cleanup_staging` call.
pub struct ScriptedDownloader {
    plans: Mutex<Vec<Outcome>>,
    space: Option<DiskSpace>,
    cleanups: Mutex<Vec<CleanupCall>>,
}

impl ScriptedDownloader {
    pub fn new(plans: Vec<Outcome>, space: Option<DiskSpace>) -> Self {
        Self {
            plans: Mutex::new(plans),
            space,
            cleanups: Mutex::new(Vec::new()),
        }
    }

    /// Every `cleanup_staging` invocation recorded so far.
    pub fn cleanup_calls(&self) -> Vec<CleanupCall> {
        self.cleanups.lock().unwrap().clone()
    }
}

#[async_trait]
impl Downloader for ScriptedDownloader {
    async fn download_job(
        &self,
        _urls: &[String],
        _staging_dir: &Path,
        downloads_dir: &Path,
        output_name: Option<&str>,
        cancel: CancellationToken,
        progress_tx: mpsc::Sender<DownloadProgress>,
    ) -> Result<PathBuf> {
        // Guard dropped before any `.await` so the future stays `Send`.
        let plan = {
            let mut plans = self.plans.lock().unwrap();
            if plans.len() <= 1 {
                plans.first().cloned()
            } else {
                Some(plans.remove(0))
            }
        };
        match plan.expect("scripted downloader needs at least one outcome") {
            Outcome::Success {
                file_name,
                contents,
                progress,
            } => {
                let name = output_name.map(str::to_owned).unwrap_or(file_name);
                let path = downloads_dir.join(name);
                std::fs::write(&path, &contents).map_err(|err| MagnetizeError::io(&path, err))?;
                if progress {
                    let _ = progress_tx
                        .send(DownloadProgress {
                            downloaded_bytes: (contents.len() / 2) as u64,
                            total_bytes: Some(contents.len() as u64),
                            speed_bps: 0,
                            completed_files: 0,
                            total_files: 1,
                            current_file_bytes: (contents.len() / 2) as u64,
                            current_file_total: Some(contents.len() as u64),
                        })
                        .await;
                }
                Ok(path)
            }
            Outcome::CancelGate => {
                cancel.cancelled().await;
                Err(MagnetizeError::Cancelled)
            }
            Outcome::ProgressGate { contents } => {
                let half = (contents.len() / 2) as u64;
                let _ = progress_tx
                    .send(DownloadProgress {
                        downloaded_bytes: half,
                        total_bytes: Some(contents.len() as u64),
                        speed_bps: 2 * 1024 * 1024,
                        completed_files: 0,
                        total_files: 1,
                        current_file_bytes: half,
                        current_file_total: Some(contents.len() as u64),
                    })
                    .await;
                cancel.cancelled().await;
                Err(MagnetizeError::Cancelled)
            }
            Outcome::Fail(reason) => Err(MagnetizeError::Http(reason)),
        }
    }

    async fn cleanup_staging(
        &self,
        urls: &[String],
        _staging_dir: &Path,
        output_name: Option<&str>,
    ) -> Result<()> {
        self.cleanups.lock().unwrap().push(CleanupCall {
            urls: urls.to_vec(),
            output_name: output_name.map(str::to_owned),
        });
        Ok(())
    }

    fn available_space(&self, _path: &Path) -> Result<DiskSpace> {
        self.space
            .ok_or_else(|| MagnetizeError::Http("disk probe failed".to_owned()))
    }
}

/// Where the raced payload lands during the finalization-race scenarios.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RaceMode {
    /// One plain file inside `downloads_dir`.
    File,
    /// A multi-file bundle directory inside `downloads_dir`.
    Bundle,
    /// A payload written *outside* `downloads_dir`, so the pipeline's
    /// defense-in-depth guard must refuse to remove it.
    Outside,
}

/// Downloader for the finalization-race scenarios: the first `download_job`
/// writes a real payload into (or beside) `downloads_dir`, signals `written`,
/// then parks until the test releases it — long enough for the job to be
/// deleted underneath. Later calls write immediately, so a follow-up
/// `enqueue` for the same name can prove the payload was removed.
pub struct RaceDownloader {
    name: String,
    contents: Vec<u8>,
    mode: RaceMode,
    written: mpsc::Sender<()>,
    release: Arc<Notify>,
    gated: AtomicBool,
    cleanups: Mutex<Vec<CleanupCall>>,
}

impl RaceDownloader {
    pub fn new(
        name: &str,
        contents: Vec<u8>,
        mode: RaceMode,
        written: mpsc::Sender<()>,
        release: Arc<Notify>,
    ) -> Self {
        Self {
            name: name.to_owned(),
            contents,
            mode,
            written,
            release,
            gated: AtomicBool::new(false),
            cleanups: Mutex::new(Vec::new()),
        }
    }

    /// Every `cleanup_staging` invocation recorded so far.
    pub fn cleanup_calls(&self) -> Vec<CleanupCall> {
        self.cleanups.lock().unwrap().clone()
    }
}

#[async_trait]
impl Downloader for RaceDownloader {
    async fn download_job(
        &self,
        _urls: &[String],
        _staging_dir: &Path,
        downloads_dir: &Path,
        output_name: Option<&str>,
        _cancel: CancellationToken,
        _progress_tx: mpsc::Sender<DownloadProgress>,
    ) -> Result<PathBuf> {
        let name = output_name
            .map(str::to_owned)
            .unwrap_or_else(|| self.name.clone());
        let dest = match self.mode {
            RaceMode::Outside => downloads_dir
                .parent()
                .expect("downloads dir has a parent")
                .join(&name),
            _ => downloads_dir.join(&name),
        };
        match self.mode {
            RaceMode::Bundle => {
                std::fs::create_dir_all(&dest).map_err(|err| MagnetizeError::io(&dest, err))?;
                for member in ["a.bin", "b.bin"] {
                    std::fs::write(dest.join(member), &self.contents)
                        .map_err(|err| MagnetizeError::io(&dest, err))?;
                }
            }
            _ => {
                std::fs::write(&dest, &self.contents)
                    .map_err(|err| MagnetizeError::io(&dest, err))?;
            }
        }
        // The first invocation parks until the test releases it; later ones
        // sail through so a follow-up enqueue can re-create the payload.
        if !self.gated.swap(true, Ordering::SeqCst) {
            let _ = self.written.send(()).await;
            self.release.notified().await;
        }
        Ok(dest)
    }

    async fn cleanup_staging(
        &self,
        urls: &[String],
        _staging_dir: &Path,
        output_name: Option<&str>,
    ) -> Result<()> {
        self.cleanups.lock().unwrap().push(CleanupCall {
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

/// Builder that always (or always not) succeeds, writing a stub `.torrent`.
pub struct ScriptedBuilder {
    fail: Mutex<Option<String>>,
    /// When set, `build` mints this exact info hash so `MockEngine::add_torrent`
    /// (which otherwise mints its own) can be made to agree for assertions.
    hash: Mutex<Option<String>>,
}

impl ScriptedBuilder {
    pub fn ok() -> Self {
        Self {
            fail: Mutex::new(None),
            hash: Mutex::new(None),
        }
    }

    pub fn failing(reason: &str) -> Self {
        Self {
            fail: Mutex::new(Some(reason.to_owned())),
            hash: Mutex::new(None),
        }
    }

    /// Forces every built artifact to carry `hash` as its info hash.
    pub fn with_hash(&self, hash: &str) -> &Self {
        *self.hash.lock().unwrap() = Some(hash.to_owned());
        self
    }
}

#[async_trait]
impl TorrentBuilder for ScriptedBuilder {
    async fn build(
        &self,
        payload_path: &Path,
        torrents_dir: &Path,
        _piece_size_kib: u32,
        _public_ip: Option<&str>,
        _peer_port: u16,
    ) -> Result<TorrentArtifact> {
        if let Some(reason) = self.fail.lock().unwrap().clone() {
            return Err(MagnetizeError::Torrent(reason));
        }
        let info_hash = self
            .hash
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| Uuid::new_v4().simple().to_string());
        let payload_name = payload_path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "payload".to_owned());
        let torrent_path = torrents_dir.join(format!("{payload_name}.torrent"));
        std::fs::write(&torrent_path, b"d8:announce11:127.0.0.1:1ee")
            .map_err(|err| MagnetizeError::io(&torrent_path, err))?;
        let total_size = std::fs::metadata(payload_path)
            .map(|m| m.len())
            .unwrap_or(0);
        Ok(TorrentArtifact {
            info_hash: info_hash.clone(),
            torrent_path: torrent_path.clone(),
            magnet_link: format!("magnet:?xt=urn:btih:{info_hash}"),
            piece_count: 1,
            total_size,
        })
    }
}

/// In-memory fake Transmission daemon with a call log and error injection.
#[derive(Default)]
pub struct MockEngine {
    state: Mutex<EngineState>,
}

#[derive(Default)]
struct EngineState {
    torrents: HashMap<String, Vec<u8>>,
    calls: Vec<String>,
    list: Vec<TorrentStatus>,
    list_error: Option<String>,
    add_error: Option<String>,
    remove_error: Option<String>,
    /// When set, every `add_torrent` returns this hash instead of a fresh one.
    fixed_hash: Option<String>,
}

impl MockEngine {
    pub fn with_list(&self, list: Vec<TorrentStatus>) -> &Self {
        self.state.lock().unwrap().list = list;
        self
    }

    pub fn with_list_error(&self, error: &str) -> &Self {
        self.state.lock().unwrap().list_error = Some(error.to_owned());
        self
    }

    pub fn with_add_error(&self, error: &str) -> &Self {
        self.state.lock().unwrap().add_error = Some(error.to_owned());
        self
    }

    pub fn with_remove_error(&self, error: &str) -> &Self {
        self.state.lock().unwrap().remove_error = Some(error.to_owned());
        self
    }

    /// Makes every `add_torrent` return `hash`, agreeing with a
    /// `ScriptedBuilder::with_hash` fixture.
    pub fn with_fixed_hash(&self, hash: &str) -> &Self {
        self.state.lock().unwrap().fixed_hash = Some(hash.to_owned());
        self
    }

    pub fn calls(&self) -> Vec<String> {
        self.state.lock().unwrap().calls.clone()
    }

    pub fn is_seeded(&self, hash: &str) -> bool {
        self.state.lock().unwrap().torrents.contains_key(hash)
    }

    pub fn torrent_count(&self) -> usize {
        self.state.lock().unwrap().torrents.len()
    }

    /// The `delete_local_data` flag of the last `remove` for `hash`.
    pub fn last_remove(&self, hash: &str) -> Option<bool> {
        let state = self.state.lock().unwrap();
        let needle = format!("remove:{hash}:");
        state
            .calls
            .iter()
            .rev()
            .find(|call| call.starts_with(&needle))
            .map(|call| call.ends_with(":true"))
    }
}

/// A ready-made [`TorrentStatus`] for engine-list fixtures.
pub fn torrent_status(hash: &str) -> TorrentStatus {
    TorrentStatus {
        id: 1,
        hash: hash.to_owned(),
        name: "model.gguf".to_owned(),
        state: TransmissionState::Seeding,
        percent_done: 1.0,
        total_size: 1024,
        uploaded_ever: 2048,
        rate_upload: 0,
        peers_connected: 7,
        error_string: String::new(),
    }
}

#[async_trait]
impl TorrentEngine for MockEngine {
    async fn add_torrent(&self, torrent_bytes: &[u8], _download_dir: &Path) -> Result<String> {
        let mut state = self.state.lock().unwrap();
        state.calls.push("add".to_owned());
        if let Some(error) = state.add_error.clone() {
            return Err(MagnetizeError::Transmission(error));
        }
        let hash = state
            .fixed_hash
            .clone()
            .unwrap_or_else(|| Uuid::new_v4().simple().to_string());
        state.torrents.insert(hash.clone(), torrent_bytes.to_vec());
        Ok(hash)
    }

    async fn list_torrents(&self) -> Result<Vec<TorrentStatus>> {
        let mut state = self.state.lock().unwrap();
        state.calls.push("list".to_owned());
        match state.list_error.clone() {
            Some(error) => Err(MagnetizeError::Transmission(error)),
            None => Ok(state.list.clone()),
        }
    }

    async fn get_torrent(&self, hash: &str) -> Result<Option<TorrentStatus>> {
        self.state.lock().unwrap().calls.push(format!("get:{hash}"));
        Ok(self
            .state
            .lock()
            .unwrap()
            .torrents
            .get(hash)
            .map(|_| torrent_status(hash)))
    }

    async fn start_torrent(&self, hash: &str) -> Result<()> {
        self.state
            .lock()
            .unwrap()
            .calls
            .push(format!("start:{hash}"));
        Ok(())
    }

    async fn stop_torrent(&self, hash: &str) -> Result<()> {
        self.state
            .lock()
            .unwrap()
            .calls
            .push(format!("stop:{hash}"));
        Ok(())
    }

    async fn verify_torrent(&self, hash: &str) -> Result<()> {
        self.state
            .lock()
            .unwrap()
            .calls
            .push(format!("verify:{hash}"));
        Ok(())
    }

    async fn remove_torrent(&self, hash: &str, delete_local_data: bool) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        state
            .calls
            .push(format!("remove:{hash}:{delete_local_data}"));
        if let Some(error) = state.remove_error.clone() {
            return Err(MagnetizeError::Transmission(error));
        }
        state.torrents.remove(hash);
        Ok(())
    }
}

/// Notifier that records every [`Notification`] and can optionally fail.
#[derive(Default)]
pub struct RecordingNotifier {
    events: Mutex<Vec<Notification>>,
    fail: Mutex<bool>,
}

impl RecordingNotifier {
    pub fn failing() -> Self {
        Self {
            events: Mutex::new(Vec::new()),
            fail: Mutex::new(true),
        }
    }

    pub fn events(&self) -> Vec<Notification> {
        self.events.lock().unwrap().clone()
    }

    /// One short label per notification, for order assertions.
    pub fn kinds(&self) -> Vec<&'static str> {
        self.events()
            .iter()
            .map(|event| match event {
                Notification::DownloadStarted { .. } => "started",
                Notification::DownloadFailed { .. } => "failed",
                Notification::TorrentReady { .. } => "ready",
            })
            .collect()
    }
}

#[async_trait]
impl Notifier for RecordingNotifier {
    async fn notify(&self, notification: Notification) -> Result<()> {
        self.events.lock().unwrap().push(notification);
        if *self.fail.lock().unwrap() {
            return Err(MagnetizeError::Notification(
                "telegram says down".to_owned(),
            ));
        }
        Ok(())
    }
}

/// Wired-up manager plus every fake needed to drive and inspect it.
pub struct Harness {
    pub dirs: TempDir,
    pub store: Arc<MemStore>,
    pub downloader: Arc<dyn Downloader>,
    pub builder: Arc<dyn TorrentBuilder>,
    pub engine: Arc<MockEngine>,
    pub notifier: Arc<RecordingNotifier>,
    pub manager: JobManager,
}

impl Harness {
    pub fn build(plans: Vec<Outcome>, max_concurrent: usize) -> Self {
        let space = Some(DiskSpace {
            available_bytes: 10 * 1024 * 1024,
            total_bytes: 100 * 1024 * 1024,
        });
        Self::build_with(plans, max_concurrent, ScriptedBuilder::ok(), space, false)
    }

    pub fn build_with(
        plans: Vec<Outcome>,
        max_concurrent: usize,
        builder: ScriptedBuilder,
        space: Option<DiskSpace>,
        failing_notifier: bool,
    ) -> Self {
        Self::build_with_builder(
            plans,
            max_concurrent,
            Arc::new(builder),
            space,
            failing_notifier,
        )
    }

    /// As [`Harness::build_with`], but accepts any [`TorrentBuilder`] fake
    /// (e.g. a gated builder that parks mid-`build`) instead of the scripted one.
    pub fn build_with_builder(
        plans: Vec<Outcome>,
        max_concurrent: usize,
        builder: Arc<dyn TorrentBuilder>,
        space: Option<DiskSpace>,
        failing_notifier: bool,
    ) -> Self {
        Self::assemble(
            max_concurrent,
            builder,
            failing_notifier,
            Arc::new(ScriptedDownloader::new(plans, space)),
        )
    }

    /// As [`Harness::build_with_builder`], but accepts any [`Downloader`]
    /// fake (e.g. the finalization-race downloader) instead of the scripted one.
    pub fn build_with_downloader(downloader: Arc<dyn Downloader>) -> Self {
        Self::assemble(2, Arc::new(ScriptedBuilder::ok()), false, downloader)
    }

    /// As [`Harness::build_with_downloader`], but with an explicit builder and
    /// concurrency cap, for tests that need to drive both knobs at once.
    pub fn build_with_parts(
        downloader: Arc<dyn Downloader>,
        builder: Arc<dyn TorrentBuilder>,
        max_concurrent: usize,
    ) -> Self {
        Self::assemble(max_concurrent, builder, false, downloader)
    }

    /// Shared wiring: fresh temp dirs, in-memory store, engine, notifier, and
    /// the [`JobManager`] under test.
    fn assemble(
        max_concurrent: usize,
        builder: Arc<dyn TorrentBuilder>,
        failing_notifier: bool,
        downloader: Arc<dyn Downloader>,
    ) -> Self {
        let dirs = TempDir::new().expect("tempdir");
        let paths = PathsConfig {
            torrents_dir: dirs.path().join("torrents"),
            downloads_dir: dirs.path().join("downloads"),
            staging_dir: dirs.path().join("staging"),
            state_file: dirs.path().join("state.json"),
        };
        for dir in [
            &paths.torrents_dir,
            &paths.downloads_dir,
            &paths.staging_dir,
        ] {
            std::fs::create_dir_all(dir).expect("create dir");
        }
        let store = Arc::new(MemStore::default());
        let engine = Arc::new(MockEngine::default());
        let notifier = Arc::new(if failing_notifier {
            RecordingNotifier::failing()
        } else {
            RecordingNotifier::default()
        });
        let manager = JobManager::new(
            store.clone(),
            downloader.clone(),
            builder.clone(),
            engine.clone(),
            notifier.clone(),
            ManagerConfig {
                paths,
                download: DownloadConfig {
                    piece_size_kib: 16,
                    max_concurrent,
                    min_free_space_mb: 0,
                    retry_attempts: 1,
                },
                peer_port: 51413,
                public_ip: Some("203.0.113.7".to_owned()),
            },
        );
        Self {
            dirs,
            store,
            downloader,
            builder,
            engine,
            notifier,
            manager,
        }
    }

    /// Convenience: `downloads_dir` of the harness.
    pub fn downloads_dir(&self) -> PathBuf {
        self.dirs.path().join("downloads")
    }

    /// Convenience: `torrents_dir` of the harness.
    pub fn torrents_dir(&self) -> PathBuf {
        self.dirs.path().join("torrents")
    }
}

/// Builds a bare [`JobRecord`] for recovery/snapshot fixtures.
pub fn record(id: Uuid, name: &str, phase: JobPhase) -> JobRecord {
    let now = Utc::now();
    JobRecord {
        id,
        name: name.to_owned(),
        urls: vec![format!("https://a.test/{name}")],
        phase,
        downloaded_bytes: 0,
        total_bytes: None,
        info_hash: None,
        torrent_path: None,
        magnet_link: None,
        error: None,
        created_at: now,
        updated_at: now,
    }
}

/// Polls until the job reaches `phase`, panicking after ~5 seconds.
pub async fn wait_phase(manager: &JobManager, job_id: JobId, phase: JobPhase) -> JobRecord {
    for _ in 0..200 {
        if let Some(job) = manager.get_job(job_id).await {
            if job.phase == phase {
                return job;
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("job {job_id} never reached {phase}");
}
