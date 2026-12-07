//! Staging layout for download jobs: deterministic SHA-1-keyed job roots,
//! input validation, `statvfs` disk-space probing, and atomic finalization
//! into `downloads_dir`.

use std::path::{Path, PathBuf};

use sha1::{Digest, Sha1};
use tokio::fs;
use url::Url;

use super::names::{sanitize_name, url_basename};
use crate::domain::DiskSpace;
use crate::error::{MagnetizeError, Result};

/// Validates the URL list: non-empty, parseable via `url::Url`, and using
/// the `http` or `https` scheme.
pub(super) fn validate_urls(urls: &[String]) -> Result<Vec<Url>> {
    if urls.is_empty() {
        return Err(MagnetizeError::InvalidInput(
            "at least one download URL is required".to_owned(),
        ));
    }
    urls.iter()
        .enumerate()
        .map(|(index, raw)| {
            let url = Url::parse(raw).map_err(|err| {
                MagnetizeError::InvalidInput(format!(
                    "url[{index}] '{raw}' is not a valid URL: {err}"
                ))
            })?;
            if !matches!(url.scheme(), "http" | "https") {
                return Err(MagnetizeError::InvalidInput(format!(
                    "url[{index}] '{raw}' must use the http or https scheme"
                )));
            }
            Ok(url)
        })
        .collect()
}

/// Strictly validates an explicit `output_name` (final file for single-URL
/// jobs, bundle directory name for multi-URL jobs).
pub(super) fn validate_output_name(output_name: Option<&str>) -> Result<Option<String>> {
    match output_name {
        Some(name) => sanitize_name(name).map(Some),
        None => Ok(None),
    }
}

/// Deterministic staging root for a job: `<staging_dir>/<sha1-hex>` keyed by
/// the normalized job URLs plus the optional output name.
pub(super) fn staging_root(staging_dir: &Path, urls: &[Url], output_name: Option<&str>) -> PathBuf {
    let mut hasher = Sha1::new();
    for url in urls {
        hasher.update(url.as_str().as_bytes());
        hasher.update(b"\n");
    }
    hasher.update(output_name.unwrap_or("").as_bytes());
    staging_dir.join(hex::encode(hasher.finalize().as_slice()))
}

/// In-flight partial file path for a URL index inside the job root.
pub(super) fn part_path(job_root: &Path, index: usize) -> PathBuf {
    job_root.join(format!("{index}.part"))
}

/// Bundle directory name for multi-URL jobs: explicit output name, the first
/// URL's basename, or a deterministic hash-prefixed fallback.
pub(super) fn bundle_name(
    urls: &[Url],
    output_name: Option<&str>,
    job_root: &Path,
) -> Result<String> {
    if let Some(name) = output_name {
        return sanitize_name(name);
    }
    if let Some(name) = urls.first().and_then(url_basename) {
        return Ok(name);
    }
    let key = job_root
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "job".to_owned());
    Ok(format!("job-{key}"))
}

/// Queries `statvfs` for the filesystem holding `path`, walking up to the
/// nearest existing ancestor when `path` does not exist yet.
pub(super) fn available_space(path: &Path) -> Result<DiskSpace> {
    let mut candidate = path.to_path_buf();
    loop {
        match fs4::statvfs(&candidate) {
            Ok(stats) => {
                return Ok(DiskSpace {
                    available_bytes: stats.available_space(),
                    total_bytes: stats.total_space(),
                });
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound && candidate.pop() => {}
            Err(err) => return Err(MagnetizeError::io(path, err)),
        }
    }
}

/// Finalizes a completed job: refuses to clobber an existing destination,
/// renames `<index>.part` files into their resolved filenames (into a staged
/// bundle directory for multi-URL jobs), atomically moves the payload into
/// `downloads_dir`, and removes the job's staging root.
pub(super) async fn finalize(
    job_root: &Path,
    downloads_dir: &Path,
    bundle: Option<&str>,
    names: &[String],
) -> Result<PathBuf> {
    fs::create_dir_all(downloads_dir)
        .await
        .map_err(|err| MagnetizeError::io(downloads_dir, err))?;
    let dest = match bundle {
        Some(name) => downloads_dir.join(name),
        None => downloads_dir.join(names.first().map(String::as_str).unwrap_or_default()),
    };
    if tokio::fs::symlink_metadata(&dest).await.is_ok() {
        return Err(MagnetizeError::io(
            &dest,
            std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "destination already exists; refusing to overwrite",
            ),
        ));
    }
    let staged = match bundle {
        Some(_) => stage_bundle(job_root, names).await?,
        None => {
            let part = part_path(job_root, 0);
            let staged_file = job_root.join(&names[0]);
            fs::rename(&part, &staged_file)
                .await
                .map_err(|err| MagnetizeError::io(&part, err))?;
            staged_file
        }
    };
    fs::rename(&staged, &dest)
        .await
        .map_err(|err| MagnetizeError::io(&staged, err))?;
    fs::remove_dir(job_root)
        .await
        .map_err(|err| MagnetizeError::io(job_root, err))?;
    Ok(dest)
}

/// Renames each `<index>.part` into a fresh hidden staging bundle directory.
async fn stage_bundle(job_root: &Path, names: &[String]) -> Result<PathBuf> {
    let staged = job_root.join(".bundle.staging");
    fs::create_dir(&staged)
        .await
        .map_err(|err| MagnetizeError::io(&staged, err))?;
    for (index, name) in names.iter().enumerate() {
        let part = part_path(job_root, index);
        fs::rename(&part, staged.join(name))
            .await
            .map_err(|err| MagnetizeError::io(&part, err))?;
    }
    Ok(staged)
}
