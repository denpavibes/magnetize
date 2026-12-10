//! Resumable, cancellation-aware HTTP downloader for single and multi-URL jobs.
//!
//! [`HttpDownloader`] implements [`Downloader`] on top of `reqwest` (rustls):
//! it validates inputs, stages partial files deterministically as
//! `<index>.part` inside a SHA-1-keyed job directory, resumes with
//! `Range: bytes=<offset>-` across `206`/`200`/`416` responses, retries
//! transient failures with exponential backoff, reports progress over an
//! mpsc channel, honours cooperative cancellation, and finally moves the
//! completed file (or multi-URL bundle directory) atomically into
//! `downloads_dir`.

mod fetch;
mod names;
mod staging;
mod transfer;

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::domain::{DiskSpace, DownloadProgress};
use crate::error::{MagnetizeError, Result};
use crate::traits::Downloader;

/// Default exponential-backoff base delay between retries.
const DEFAULT_RETRY_BASE_DELAY: Duration = Duration::from_millis(500);

/// Bytes-per-megabyte factor for the `min_free_space_mb` pre-flight guard.
const BYTES_PER_MB: u64 = 1024 * 1024;

/// Downloads jobs over HTTP with `.part` resume, retries, cancellation, and
/// pre-flight disk-space guarding.
pub struct HttpDownloader {
    client: reqwest::Client,
    min_free_space_bytes: u64,
    retry_attempts: u32,
    retry_base_delay: Duration,
}

impl HttpDownloader {
    /// Creates a downloader with the default 500 ms retry base delay.
    ///
    /// # Errors
    ///
    /// Returns [`MagnetizeError::Http`] if the underlying `reqwest` client
    /// cannot be initialized.
    pub fn new(min_free_space_mb: u64, retry_attempts: u32) -> Result<Self> {
        Self::with_retry_delay(min_free_space_mb, retry_attempts, DEFAULT_RETRY_BASE_DELAY)
    }

    /// Creates a downloader with an explicit retry base delay (tests shrink
    /// this to a few milliseconds so retry paths stay fast).
    ///
    /// # Errors
    ///
    /// Returns [`MagnetizeError::Http`] if the underlying `reqwest` client
    /// cannot be initialized.
    pub fn with_retry_delay(
        min_free_space_mb: u64,
        retry_attempts: u32,
        retry_base_delay: Duration,
    ) -> Result<Self> {
        let client = reqwest::Client::builder().build().map_err(|err| {
            MagnetizeError::Http(format!("failed to initialize HTTP client: {err}"))
        })?;
        Ok(Self {
            client,
            min_free_space_bytes: min_free_space_mb.saturating_mul(BYTES_PER_MB),
            retry_attempts,
            retry_base_delay,
        })
    }
}

#[async_trait]
impl Downloader for HttpDownloader {
    fn available_space(&self, path: &Path) -> Result<DiskSpace> {
        staging::available_space(path)
    }

    async fn download_job(
        &self,
        urls: &[String],
        staging_dir: &Path,
        downloads_dir: &Path,
        output_name: Option<&str>,
        cancel: CancellationToken,
        progress_tx: mpsc::Sender<DownloadProgress>,
    ) -> Result<PathBuf> {
        let parsed = staging::validate_urls(urls)?;
        let output_name = staging::validate_output_name(output_name)?;
        let job_root = staging::staging_root(staging_dir, &parsed, output_name.as_deref());
        let multi = parsed.len() > 1;
        let bundle = if multi {
            Some(staging::bundle_name(
                &parsed,
                output_name.as_deref(),
                &job_root,
            )?)
        } else {
            None
        };
        tokio::fs::create_dir_all(&job_root)
            .await
            .map_err(|err| MagnetizeError::io(&job_root, err))?;

        let mut seen = HashMap::new();
        let mut resolved = Vec::with_capacity(parsed.len());
        // Cumulative bytes of the bundle members already completed, so a
        // multi-URL job's progress climbs monotonically across files.
        let mut completed_bytes = 0_u64;
        for (index, url) in parsed.iter().enumerate() {
            let fallback = if multi {
                format!("file_{index}.bin")
            } else {
                names::FALLBACK_FILE.to_owned()
            };
            let params = fetch::FetchParams {
                url,
                part_path: &staging::part_path(&job_root, index),
                downloads_dir,
                explicit_name: if multi { None } else { output_name.as_deref() },
                fallback_name: &fallback,
                min_free_space_bytes: self.min_free_space_bytes,
                retry_attempts: self.retry_attempts,
                retry_base_delay: self.retry_base_delay,
                cancel: &cancel,
                progress_tx: &progress_tx,
                completed_bytes,
                multi_file: multi,
            };
            let outcome = fetch::download_one(&self.client, params).await?;
            completed_bytes = completed_bytes.saturating_add(outcome.bytes);
            resolved.push(disambiguate(&mut seen, index, outcome.filename));
        }
        staging::finalize(&job_root, downloads_dir, bundle.as_deref(), &resolved).await
    }

    async fn cleanup_staging(
        &self,
        urls: &[String],
        staging_dir: &Path,
        output_name: Option<&str>,
    ) -> Result<()> {
        // Identical derivation to `download_job`: validated URLs plus the
        // optional output name hash to the exact staging root the job's
        // `.part` files live under.
        let parsed = staging::validate_urls(urls)?;
        let output_name = staging::validate_output_name(output_name)?;
        let job_root = staging::staging_root(staging_dir, &parsed, output_name.as_deref());
        remove_job_root(staging_dir, &job_root).await
    }
}

/// Recursively removes a job's staging root, tolerating a root that is
/// already gone so cleanup is safely idempotent. Defense in depth: the root
/// must be a single direct child of `staging_dir`, so a degenerate computation
/// could never delete the staging directory itself or a lexical `..` alias.
async fn remove_job_root(staging_dir: &Path, job_root: &Path) -> Result<()> {
    if !is_direct_child(staging_dir, job_root) {
        return Err(MagnetizeError::InvalidInput(format!(
            "staging root '{}' is not a direct child of '{}'",
            job_root.display(),
            staging_dir.display()
        )));
    }
    match tokio::fs::remove_dir_all(job_root).await {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(MagnetizeError::io(job_root, err)),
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

/// Deterministically disambiguates duplicate filenames within one job by
/// appending the URL index (and further suffixes on pathological collisions).
fn disambiguate(seen: &mut HashMap<String, usize>, index: usize, candidate: String) -> String {
    if seen.insert(candidate.clone(), index).is_none() {
        return candidate;
    }
    let (stem, ext) = match candidate.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem.to_owned(), format!(".{ext}")),
        _ => (candidate.clone(), String::new()),
    };
    let mut suffix = index;
    let mut name = format!("{stem}-{suffix}{ext}");
    while seen.insert(name.clone(), index).is_some() {
        suffix += 1;
        name = format!("{stem}-{suffix}{ext}");
    }
    name
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::{disambiguate, remove_job_root};
    use crate::error::MagnetizeError;

    #[test]
    fn disambiguate_appends_indices_and_resolves_collisions() {
        let mut seen = HashMap::new();
        assert_eq!(
            disambiguate(&mut seen, 0, "model.gguf".to_owned()),
            "model.gguf"
        );
        assert_eq!(
            disambiguate(&mut seen, 1, "model.gguf".to_owned()),
            "model-1.gguf"
        );
        // A duplicate whose first generated suffix is itself taken keeps
        // incrementing until a free name is found.
        assert_eq!(
            disambiguate(&mut seen, 1, "model.gguf".to_owned()),
            "model-2.gguf"
        );
        assert_eq!(disambiguate(&mut seen, 2, "noext".to_owned()), "noext");
        assert_eq!(disambiguate(&mut seen, 3, "noext".to_owned()), "noext-3");
        assert_eq!(disambiguate(&mut seen, 4, ".hidden".to_owned()), ".hidden");
    }

    #[tokio::test]
    async fn remove_job_root_guards_and_tolerates_missing_roots() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        // The staging directory itself is never a valid removal target.
        let err = remove_job_root(dir.path(), dir.path()).await.unwrap_err();
        assert!(matches!(err, MagnetizeError::InvalidInput(_)), "{err:?}");
        // A missing root is a clean no-op, so cleanup stays idempotent.
        remove_job_root(dir.path(), &dir.path().join("gone"))
            .await
            .expect("missing root tolerated");
        // A populated root is removed recursively.
        let root = dir.path().join("job");
        std::fs::create_dir_all(root.join("nested")).expect("root");
        std::fs::write(root.join("nested/0.part"), b"x").expect("part");
        remove_job_root(dir.path(), &root).await.expect("removed");
        assert!(!root.exists());
    }

    #[tokio::test]
    async fn remove_job_root_rejects_dotdot_traversals() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let base = dir.path();
        // Every lexical alias of the parent or a sibling must be refused
        // before any filesystem mutation happens.
        for candidate in [
            base.to_path_buf(),
            base.join("."),
            base.join(".."),
            base.join("../sibling"),
            base.join("sub/.."),
        ] {
            let err = remove_job_root(base, &candidate).await.unwrap_err();
            assert!(
                matches!(err, MagnetizeError::InvalidInput(_)),
                "{candidate:?}"
            );
        }
    }
}
