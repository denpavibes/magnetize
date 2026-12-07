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
/// nearest existing ancestor when `path` does not exist yet. An empty
/// candidate (e.g. popping the head of a root-relative path) probes `"."`.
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
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if !candidate.pop() {
                    return Err(MagnetizeError::io(path, err));
                }
                if candidate.as_os_str().is_empty() {
                    candidate.push(".");
                }
            }
            Err(err) => return Err(MagnetizeError::io(path, err)),
        }
    }
}

/// Finalizes a completed job: refuses to clobber an existing destination,
/// moves the payload into `downloads_dir` (a hard-linked single file for
/// single-URL jobs, a renamed staged bundle directory for multi-URL jobs),
/// and removes the job's staging root.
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
        None => downloads_dir.join(
            names
                .first()
                .ok_or_else(|| MagnetizeError::InvalidInput("job resolved no filenames".into()))?,
        ),
    };
    if tokio::fs::symlink_metadata(&dest).await.is_ok() {
        return Err(already_exists(&dest));
    }
    match bundle {
        Some(_) => {
            let staged = stage_bundle(job_root, names).await?;
            if let Err(err) = fs::rename(&staged, &dest).await {
                let _ = fs::remove_dir_all(&staged).await;
                return Err(MagnetizeError::io(&staged, err));
            }
        }
        None => move_part_to_dest(&part_path(job_root, 0), &dest).await?,
    }
    fs::remove_dir(job_root)
        .await
        .map_err(|err| MagnetizeError::io(job_root, err))?;
    Ok(dest)
}

/// Synthesizes the `AlreadyExists` refusal used when a destination exists.
fn already_exists(path: &Path) -> MagnetizeError {
    MagnetizeError::io(
        path,
        std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "destination already exists; refusing to overwrite",
        ),
    )
}

/// Moves a completed `.part` file to its destination without clobbering:
/// `hard_link` fails atomically when `dest` already exists (closing the
/// POSIX `rename` TOCTOU window), then the `.part` is unlinked. Filesystems
/// without hard-link support fall back to the pre-checked rename.
async fn move_part_to_dest(part: &Path, dest: &Path) -> Result<()> {
    match fs::hard_link(part, dest).await {
        Ok(()) => fs::remove_file(part)
            .await
            .map_err(|err| MagnetizeError::io(part, err)),
        Err(err) if link_unsupported(&err) => {
            if tokio::fs::symlink_metadata(dest).await.is_ok() {
                return Err(already_exists(dest));
            }
            fs::rename(part, dest)
                .await
                .map_err(|err| MagnetizeError::io(part, err))
        }
        Err(err) => Err(MagnetizeError::io(dest, err)),
    }
}

/// True when a hard-link failure means the filesystem (or mount boundary)
/// refuses hard links and the rename fallback must be used instead.
fn link_unsupported(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::Unsupported
            | std::io::ErrorKind::PermissionDenied
            | std::io::ErrorKind::CrossesDevices
    )
}

/// Renames each `<index>.part` into a fresh hidden staging bundle directory,
/// purging any stale `.bundle.staging` left by a previously failed run and
/// rolling the directory back if a member rename fails.
async fn stage_bundle(job_root: &Path, names: &[String]) -> Result<PathBuf> {
    let staged = job_root.join(".bundle.staging");
    match fs::create_dir(&staged).await {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            fs::remove_dir_all(&staged)
                .await
                .map_err(|err| MagnetizeError::io(&staged, err))?;
            fs::create_dir(&staged)
                .await
                .map_err(|err| MagnetizeError::io(&staged, err))?;
        }
        Err(err) => return Err(MagnetizeError::io(&staged, err)),
    }
    for (index, name) in names.iter().enumerate() {
        let part = part_path(job_root, index);
        if let Err(err) = fs::rename(&part, staged.join(name)).await {
            let _ = fs::remove_dir_all(&staged).await;
            return Err(MagnetizeError::io(&part, err));
        }
    }
    Ok(staged)
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;

    use tempfile::TempDir;

    use super::{link_unsupported, move_part_to_dest};

    #[test]
    fn link_fallback_predicate_matches_refusing_filesystems() {
        for kind in [
            ErrorKind::Unsupported,
            ErrorKind::PermissionDenied,
            ErrorKind::CrossesDevices,
        ] {
            assert!(link_unsupported(&std::io::Error::from(kind)), "{kind:?}");
        }
        assert!(!link_unsupported(&std::io::Error::from(
            ErrorKind::NotFound
        )));
        assert!(!link_unsupported(&std::io::Error::from(
            ErrorKind::AlreadyExists
        )));
    }

    #[tokio::test]
    async fn move_part_rejects_existing_destination_atomically() {
        let dir = TempDir::new().expect("tempdir");
        let part = dir.path().join("0.part");
        std::fs::write(&part, b"payload").expect("part");
        let dest = dir.path().join("final.bin");
        std::fs::write(&dest, b"sentinel").expect("sentinel");

        let err = move_part_to_dest(&part, &dest)
            .await
            .expect_err("clobber rejected");
        assert!(
            matches!(
                &err,
                crate::error::MagnetizeError::Io { source, .. }
                    if source.kind() == ErrorKind::AlreadyExists
            ),
            "got {err:?}"
        );
        assert_eq!(
            std::fs::read(&dest).expect("sentinel intact"),
            b"sentinel".to_vec()
        );
        assert!(part.exists(), "part is left in place for cleanup");
    }
}
