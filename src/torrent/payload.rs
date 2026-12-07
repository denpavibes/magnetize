//! Deterministic payload inspection and streaming SHA-1 piece hashing.
//!
//! The payload is either a single file or a directory tree. Directory trees
//! are walked in sorted relative-path order so identical payloads always
//! produce identical torrents, and every entry is canonicalized so symlinks
//! cannot smuggle content from outside the payload root.

use std::fs;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

use sha1::{Digest, Sha1};

use crate::error::{MagnetizeError, Result};

/// Bounded read buffer used while streaming file contents through SHA-1.
const HASH_CHUNK: usize = 64 * 1024;

/// One regular file discovered inside the payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PayloadFile {
    /// Slash-separated path relative to the payload root.
    pub rel_path: String,
    /// Path on disk, resolved by the caller.
    pub abs_path: PathBuf,
    /// File size in bytes.
    pub length: u64,
}

/// An inspected single-file or multi-file payload.
#[derive(Debug, Clone)]
pub struct Payload {
    /// Torrent name: the payload file or directory name.
    pub name: String,
    /// All payload files in sorted relative-path order.
    pub files: Vec<PayloadFile>,
    /// Sum of all file lengths in bytes.
    pub total_size: u64,
    /// `true` when the payload is a single file rather than a directory.
    pub single_file: bool,
}

/// Inspects the payload rooted at `payload_path`.
///
/// Rejects missing payloads, empty directories, zero-byte total payloads,
/// non-UTF-8 paths, roots that are neither files nor directories, and
/// symlinks whose canonical target escapes the payload root or forms a
/// directory loop.
pub fn inspect(payload_path: &Path) -> Result<Payload> {
    let meta = fs::metadata(payload_path).map_err(|err| match err.kind() {
        std::io::ErrorKind::NotFound => MagnetizeError::Torrent(format!(
            "payload '{}' does not exist",
            payload_path.display()
        )),
        _ => MagnetizeError::io(payload_path, err),
    })?;
    let root =
        fs::canonicalize(payload_path).map_err(|err| MagnetizeError::io(payload_path, err))?;
    let name = payload_name(payload_path)?;
    let (single_file, mut files) = if meta.is_file() {
        let mut files = Vec::new();
        collect_file(payload_path, &root, Path::new(&name), &mut files)?;
        (true, files)
    } else if meta.is_dir() {
        let mut files = Vec::new();
        collect_dir(
            payload_path,
            &root,
            Path::new(""),
            &mut Vec::new(),
            &mut files,
        )?;
        (false, files)
    } else {
        return Err(MagnetizeError::Torrent(format!(
            "payload '{}' is neither a file nor a directory",
            payload_path.display()
        )));
    };
    files.sort_by(|a, b| a.rel_path.as_bytes().cmp(b.rel_path.as_bytes()));
    if files.is_empty() {
        return Err(MagnetizeError::Torrent(format!(
            "payload '{}' contains no files",
            payload_path.display()
        )));
    }
    let total_size: u64 = files.iter().map(|file| file.length).sum();
    if total_size == 0 {
        return Err(MagnetizeError::Torrent(format!(
            "payload '{}' has a zero-byte total size",
            payload_path.display()
        )));
    }
    Ok(Payload {
        name,
        files,
        total_size,
        single_file,
    })
}

/// Streams every payload file through SHA-1 in bounded chunks, finalizing one
/// 20-byte hash per `piece_size` bytes of concatenated content. Piece
/// boundaries may fall anywhere, including across file boundaries.
pub fn hash_pieces(files: &[PayloadFile], piece_size: usize) -> Result<Vec<[u8; 20]>> {
    let mut pieces: Vec<[u8; 20]> = Vec::new();
    let mut hasher = Sha1::new();
    let mut in_piece = 0usize;
    let mut buf = vec![0u8; HASH_CHUNK];
    for file in files {
        let mut handle = fs::File::open(&file.abs_path)
            .map_err(|err| MagnetizeError::io(&file.abs_path, err))?;
        loop {
            let read = match handle.read(&mut buf) {
                Ok(read) => read,
                // Retry on EINTR instead of failing the whole build.
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) => return Err(MagnetizeError::io(&file.abs_path, err)),
            };
            if read == 0 {
                break;
            }
            let mut pos = 0;
            while pos < read {
                let take = (piece_size - in_piece).min(read - pos);
                hasher.update(&buf[pos..pos + take]);
                in_piece += take;
                pos += take;
                if in_piece == piece_size {
                    let mut piece = [0u8; 20];
                    piece.copy_from_slice(hasher.finalize_reset().as_slice());
                    pieces.push(piece);
                    in_piece = 0;
                }
            }
        }
    }
    if in_piece > 0 {
        let mut piece = [0u8; 20];
        piece.copy_from_slice(hasher.finalize().as_slice());
        pieces.push(piece);
    }
    Ok(pieces)
}

fn payload_name(path: &Path) -> Result<String> {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(str::to_owned)
        .ok_or_else(|| {
            MagnetizeError::Torrent(format!(
                "payload '{}' has no usable UTF-8 name",
                path.display()
            ))
        })
}

fn collect_dir(
    dir: &Path,
    root: &Path,
    rel: &Path,
    ancestors: &mut Vec<PathBuf>,
    out: &mut Vec<PayloadFile>,
) -> Result<()> {
    let entries = fs::read_dir(dir).map_err(|err| MagnetizeError::io(dir, err))?;
    for entry in entries {
        let entry = entry.map_err(|err| MagnetizeError::io(dir, err))?;
        let child = entry.path();
        let child_rel = rel.join(entry.file_name());
        let meta = fs::metadata(&child).map_err(|err| MagnetizeError::io(&child, err))?;
        if meta.is_dir() {
            let canonical = enter_dir(&child, root, ancestors)?;
            ancestors.push(canonical);
            collect_dir(&child, root, &child_rel, ancestors, out)?;
            ancestors.pop();
        } else if meta.is_file() {
            let abs_path = check_within_root(&child, root)?;
            out.push(PayloadFile {
                rel_path: relative_string(&child_rel)?,
                abs_path,
                length: meta.len(),
            });
        } else {
            return Err(MagnetizeError::Torrent(format!(
                "payload entry '{}' is neither a file nor a directory",
                child.display()
            )));
        }
    }
    Ok(())
}

/// Canonicalizes a candidate directory and verifies it stays inside the
/// payload root without revisiting an ancestor (which would loop forever).
fn enter_dir(child: &Path, root: &Path, ancestors: &[PathBuf]) -> Result<PathBuf> {
    let canonical = fs::canonicalize(child).map_err(|err| MagnetizeError::io(child, err))?;
    if !canonical.starts_with(root) {
        return Err(escape_error(child));
    }
    if canonical == root || ancestors.contains(&canonical) {
        return Err(MagnetizeError::Torrent(format!(
            "symlink '{}' creates a directory loop",
            child.display()
        )));
    }
    Ok(canonical)
}

/// Canonicalizes `path`, verifies it stays inside the payload root, and
/// returns the canonical path so hashing reads the resolved target.
fn check_within_root(path: &Path, root: &Path) -> Result<PathBuf> {
    let canonical = fs::canonicalize(path).map_err(|err| MagnetizeError::io(path, err))?;
    if !canonical.starts_with(root) {
        return Err(escape_error(path));
    }
    Ok(canonical)
}

fn collect_file(path: &Path, root: &Path, rel: &Path, out: &mut Vec<PayloadFile>) -> Result<()> {
    let abs_path = check_within_root(path, root)?;
    let length = fs::metadata(&abs_path)
        .map_err(|err| MagnetizeError::io(&abs_path, err))?
        .len();
    out.push(PayloadFile {
        rel_path: relative_string(rel)?,
        abs_path,
        length,
    });
    Ok(())
}

fn relative_string(rel: &Path) -> Result<String> {
    let text = rel.to_str().ok_or_else(|| {
        MagnetizeError::Torrent(format!(
            "relative path '{}' is not valid UTF-8",
            rel.display()
        ))
    })?;
    Ok(text.replace(std::path::MAIN_SEPARATOR_STR, "/"))
}

fn escape_error(path: &Path) -> MagnetizeError {
    MagnetizeError::Torrent(format!(
        "symlink '{}' resolves outside the payload root",
        path.display()
    ))
}
