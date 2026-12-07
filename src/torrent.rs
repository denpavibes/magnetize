//! Pure-Rust builder for trackerless, public v1 `.torrent` files and their
//! magnet URIs.
//!
//! [`V1TorrentBuilder`] validates its inputs, walks the staged payload,
//! streams it through SHA-1 in bounded chunks inside a blocking task,
//! bencode-encodes the metainfo with raw-byte-sorted dictionary keys, writes
//! `<name>.torrent` atomically into the output directory, and formats a
//! magnet URI with an optional `x.pe` peer hint.

mod bencode;
mod payload;

pub use bencode::Bencode;

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use sha1::{Digest, Sha1};
use tokio::fs;
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

use crate::domain::TorrentArtifact;
use crate::error::{MagnetizeError, Result};
use crate::traits::TorrentBuilder;

/// Smallest accepted `piece_size_kib` (16 KiB).
const MIN_PIECE_KIB: u32 = 16;
/// Largest accepted `piece_size_kib` (64 MiB).
const MAX_PIECE_KIB: u32 = 65536;

/// Builds trackerless, public v1 `.torrent` files from staged payloads.
///
/// The payload may be a single file or a directory. Directory payloads are
/// walked deterministically in sorted relative-path order, streamed through
/// SHA-1 in bounded chunks inside a blocking task, and encoded into a v1
/// metainfo dict. The result is written atomically as `<payload_name>.torrent`
/// inside `torrents_dir`.
#[derive(Debug, Default, Clone, Copy)]
pub struct V1TorrentBuilder;

impl V1TorrentBuilder {
    /// Creates a new builder.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}
#[async_trait]
impl TorrentBuilder for V1TorrentBuilder {
    /// Validates the arguments, hashes the payload, writes the `.torrent`
    /// file atomically, and returns the resulting [`TorrentArtifact`].
    async fn build(
        &self,
        payload_path: &Path,
        torrents_dir: &Path,
        piece_size_kib: u32,
        public_ip: Option<&str>,
        peer_port: u16,
    ) -> Result<TorrentArtifact> {
        let (piece_size, ip) = validate(piece_size_kib, public_ip, peer_port)?;
        let path = payload_path.to_path_buf();
        let (torrent_payload, pieces) = match tokio::task::spawn_blocking(move || {
            let inspected = payload::inspect(&path)?;
            let hashed = payload::hash_pieces(&inspected.files, piece_size);
            hashed.map(|pieces| (inspected, pieces))
        })
        .await
        {
            Ok(Ok(pair)) => pair,
            Ok(Err(err)) => return Err(err),
            Err(err) => {
                return Err(MagnetizeError::Torrent(format!(
                    "torrent build task failed: {err}"
                )));
            }
        };

        let info = build_info(&torrent_payload, piece_size, &pieces);
        let info_bytes = info.encode();
        let info_hash = hex::encode(Sha1::digest(&info_bytes).as_slice());

        let mut root = BTreeMap::new();
        root.insert(b"info".to_vec(), info);
        if let Some(ip) = ip {
            root.insert(b"nodes".to_vec(), build_nodes(&ip, peer_port));
        }
        let torrent_bytes = Bencode::Dict(root).encode();
        let torrent_path =
            write_atomic(torrents_dir, &torrent_payload.name, &torrent_bytes).await?;
        let magnet_link = magnet_link(&info_hash, &torrent_payload.name, ip, peer_port);

        Ok(TorrentArtifact {
            info_hash,
            torrent_path,
            magnet_link,
            piece_count: pieces.len(),
            total_size: torrent_payload.total_size,
        })
    }
}

/// Validates builder arguments and returns the piece size in bytes plus the
/// parsed public IP, if any.
fn validate(
    piece_size_kib: u32,
    public_ip: Option<&str>,
    peer_port: u16,
) -> Result<(usize, Option<IpAddr>)> {
    if !(MIN_PIECE_KIB..=MAX_PIECE_KIB).contains(&piece_size_kib)
        || !piece_size_kib.is_power_of_two()
    {
        return Err(MagnetizeError::InvalidInput(format!(
            "piece_size_kib must be a power of two in {MIN_PIECE_KIB}..={MAX_PIECE_KIB}, got {piece_size_kib}"
        )));
    }
    if peer_port == 0 {
        return Err(MagnetizeError::InvalidInput(
            "peer_port must be greater than zero".to_owned(),
        ));
    }
    let ip = match public_ip {
        Some(raw) => Some(raw.parse::<IpAddr>().map_err(|_| {
            MagnetizeError::InvalidInput(format!("public_ip '{raw}' is not a valid IP address"))
        })?),
        None => None,
    };
    Ok((piece_size_kib as usize * 1024, ip))
}

/// Builds the `info` dictionary for a v1 torrent.
fn build_info(
    torrent_payload: &payload::Payload,
    piece_size: usize,
    pieces: &[[u8; 20]],
) -> Bencode {
    let flat_pieces: Vec<u8> = pieces.iter().flatten().copied().collect();
    let mut entries = vec![
        (b"name".to_vec(), Bencode::text(&torrent_payload.name)),
        (b"piece length".to_vec(), Bencode::int(piece_size as i64)),
        (b"pieces".to_vec(), Bencode::bytes(flat_pieces)),
    ];
    if torrent_payload.single_file {
        entries.push((
            b"length".to_vec(),
            Bencode::int(torrent_payload.total_size as i64),
        ));
    } else {
        let files: Vec<Bencode> = torrent_payload
            .files
            .iter()
            .map(|file| {
                Bencode::dict(vec![
                    (b"length".to_vec(), Bencode::int(file.length as i64)),
                    (
                        b"path".to_vec(),
                        Bencode::list(file.rel_path.split('/').map(Bencode::text).collect()),
                    ),
                ])
            })
            .collect();
        entries.push((b"files".to_vec(), Bencode::list(files)));
    }
    Bencode::dict(entries)
}

/// Builds the BEP 5 `nodes` entry: `[["<textual ip>", <peer port>]]`, where
/// the IP is the textual address string, not raw address octets.
fn build_nodes(ip: &IpAddr, port: u16) -> Bencode {
    Bencode::list(vec![Bencode::list(vec![
        Bencode::text(&ip.to_string()),
        Bencode::int(port as i64),
    ])])
}

/// Percent-encodes `input` per RFC 3986, keeping only unreserved characters.
fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(char::from(*byte));
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Formats `ip:port` for the magnet `x.pe` parameter, bracketing IPv6.
fn host_port(ip: &IpAddr, port: u16) -> String {
    match ip {
        IpAddr::V4(_) => format!("{ip}:{port}"),
        IpAddr::V6(_) => format!("[{ip}]:{port}"),
    }
}

/// Formats the magnet URI for the given info hash, payload name, and
/// optional peer hint.
fn magnet_link(info_hash: &str, name: &str, ip: Option<IpAddr>, port: u16) -> String {
    let mut link = format!(
        "magnet:?xt=urn:btih:{info_hash}&dn={}",
        percent_encode(name)
    );
    if let Some(ip) = ip {
        link.push_str("&x.pe=");
        link.push_str(&host_port(&ip, port));
    }
    link
}

/// Writes `bytes` to `<dir>/<name>.torrent` atomically: a unique sibling temp
/// file is written, flushed, synced, and renamed into place, with the temp
/// file removed if anything fails.
async fn write_atomic(dir: &Path, name: &str, bytes: &[u8]) -> Result<PathBuf> {
    fs::create_dir_all(dir)
        .await
        .map_err(|err| MagnetizeError::io(dir, err))?;
    let final_path = dir.join(format!("{name}.torrent"));
    let tmp_path = dir.join(format!(".{name}.torrent.tmp.{}", Uuid::new_v4()));
    if let Err(err) = write_sync_and_rename(&tmp_path, &final_path, bytes).await {
        let _ = fs::remove_file(&tmp_path).await;
        return Err(err);
    }
    Ok(final_path)
}

async fn write_sync_and_rename(tmp_path: &Path, final_path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = fs::File::create(tmp_path)
        .await
        .map_err(|err| MagnetizeError::io(tmp_path, err))?;
    file.write_all(bytes)
        .await
        .map_err(|err| MagnetizeError::io(tmp_path, err))?;
    file.flush()
        .await
        .map_err(|err| MagnetizeError::io(tmp_path, err))?;
    file.sync_all()
        .await
        .map_err(|err| MagnetizeError::io(tmp_path, err))?;
    drop(file);
    fs::rename(tmp_path, final_path)
        .await
        .map_err(|err| MagnetizeError::io(final_path, err))
}
