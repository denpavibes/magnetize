use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use tokio::fs;
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

use crate::domain::JobRecord;
use crate::error::{MagnetizeError, Result};
use crate::traits::StateStore;

/// Persists job records as pretty JSON with atomic write-and-rename semantics.
pub struct JsonStateStore {
    path: PathBuf,
}

impl JsonStateStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn file_name(&self) -> &str {
        self.path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("state")
    }

    fn temp_path(&self) -> PathBuf {
        self.path
            .with_file_name(format!(".{}.tmp.{}", self.file_name(), Uuid::new_v4()))
    }

    fn corrupt_path(&self) -> PathBuf {
        let unix_ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|ts| ts.as_secs())
            .unwrap_or_default();
        self.path
            .with_file_name(format!("{}.corrupt.{unix_ts}", self.file_name()))
    }
}

/// Writes `json` to `tmp`, syncs it, then atomically renames over `final_path`.
async fn write_sync_and_rename(tmp: &Path, final_path: &Path, json: &[u8]) -> Result<()> {
    let mut file = fs::File::create(tmp)
        .await
        .map_err(|err| MagnetizeError::io(tmp, err))?;
    file.write_all(json)
        .await
        .map_err(|err| MagnetizeError::io(tmp, err))?;
    file.flush()
        .await
        .map_err(|err| MagnetizeError::io(tmp, err))?;
    file.sync_all()
        .await
        .map_err(|err| MagnetizeError::io(tmp, err))?;
    drop(file);
    fs::rename(tmp, final_path)
        .await
        .map_err(|err| MagnetizeError::io(final_path, err))
}

#[async_trait]
impl StateStore for JsonStateStore {
    async fn load(&self) -> Result<Vec<JobRecord>> {
        let bytes = match fs::read(&self.path).await {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(MagnetizeError::io(&self.path, err)),
        };
        match serde_json::from_slice::<Vec<JobRecord>>(&bytes) {
            Ok(jobs) => Ok(jobs),
            Err(err) => {
                let backup = self.corrupt_path();
                tracing::warn!(
                    path = %self.path.display(),
                    backup = %backup.display(),
                    error = %err,
                    "state file is corrupt; preserving evidence and starting fresh"
                );
                fs::rename(&self.path, &backup)
                    .await
                    .map_err(|rename_err| MagnetizeError::io(&self.path, rename_err))?;
                Ok(Vec::new())
            }
        }
    }

    async fn save(&self, jobs: &[JobRecord]) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)
                .await
                .map_err(|err| MagnetizeError::io(parent, err))?;
        }
        let json = serde_json::to_vec_pretty(jobs).map_err(|err| {
            MagnetizeError::Config(format!("failed to serialize job state: {err}"))
        })?;
        let tmp = self.temp_path();
        if let Err(err) = write_sync_and_rename(&tmp, &self.path, &json).await {
            let _ = fs::remove_file(&tmp).await;
            return Err(err);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use tempfile::TempDir;
    use uuid::Uuid;

    use super::*;
    use crate::domain::JobPhase;

    fn sample_record(name: &str) -> JobRecord {
        let now = Utc::now();
        JobRecord {
            id: Uuid::new_v4(),
            name: name.to_string(),
            urls: vec![format!("https://example.com/{name}")],
            phase: JobPhase::Queued,
            downloaded_bytes: 0,
            total_bytes: Some(1024),
            info_hash: None,
            torrent_path: None,
            magnet_link: None,
            error: None,
            created_at: now,
            updated_at: now,
        }
    }

    fn store_in(dir: &TempDir) -> JsonStateStore {
        JsonStateStore::new(dir.path().join("state.json"))
    }

    fn dir_entries(dir: &TempDir) -> Vec<String> {
        std::fs::read_dir(dir.path())
            .expect("read dir")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect()
    }

    #[tokio::test]
    async fn missing_file_loads_empty_vec() {
        let dir = TempDir::new().expect("tempdir");
        let store = store_in(&dir);
        assert_eq!(store.path(), dir.path().join("state.json").as_path());
        assert!(store.load().await.expect("load").is_empty());
    }

    #[tokio::test]
    async fn save_load_round_trip_preserves_jobs() {
        let dir = TempDir::new().expect("tempdir");
        let store = store_in(&dir);
        let jobs = vec![sample_record("alpha"), sample_record("beta")];
        store.save(&jobs).await.expect("save");
        assert_eq!(store.load().await.expect("load"), jobs);
    }

    #[tokio::test]
    async fn overwrite_replaces_state_without_temp_leftovers() {
        let dir = TempDir::new().expect("tempdir");
        let store = store_in(&dir);
        store.save(&[sample_record("first")]).await.expect("save");
        store.save(&[sample_record("second")]).await.expect("save");
        assert_eq!(dir_entries(&dir), vec!["state.json".to_string()]);
        let jobs = store.load().await.expect("load");
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].name, "second");
    }

    #[tokio::test]
    async fn corrupt_json_is_backed_up_and_returns_empty() {
        let dir = TempDir::new().expect("tempdir");
        let state = dir.path().join("state.json");
        fs::write(&state, b"{ not valid json")
            .await
            .expect("write corrupt state");
        let store = JsonStateStore::new(&state);
        assert!(store.load().await.expect("corrupt load").is_empty());
        let entries = dir_entries(&dir);
        assert_eq!(entries.len(), 1);
        assert!(entries[0].starts_with("state.json.corrupt."));
    }

    #[tokio::test]
    async fn unwritable_path_returns_io_error() {
        let dir = TempDir::new().expect("tempdir");
        fs::write(dir.path().join("blocker"), b"")
            .await
            .expect("write blocker");
        let store = JsonStateStore::new(dir.path().join("blocker").join("state.json"));
        assert!(matches!(store.load().await, Err(MagnetizeError::Io { .. })));
        assert!(matches!(
            store.save(&[]).await,
            Err(MagnetizeError::Io { .. })
        ));
    }
}
