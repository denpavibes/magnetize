//! Integration tests for the pure-Rust torrent builder: bencode vectors,
//! single- and multi-file generation, magnet formatting, validation errors,
//! and DevContainer `transmission-show` cross-validation.

use std::path::Path;
use std::process::Command;

use sha1::{Digest, Sha1};
use tempfile::TempDir;

use magnetize::error::MagnetizeError;
use magnetize::torrent::{Bencode, V1TorrentBuilder};
use magnetize::traits::TorrentBuilder;

const PORT: u16 = 51413;

/// Deterministic pseudo-random payload content (LCG, no `/dev/urandom`).
fn content(len: usize, seed: u32) -> Vec<u8> {
    let mut state = seed;
    (0..len)
        .map(|_| {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            (state >> 24) as u8
        })
        .collect()
}

/// Writes `len` deterministic bytes to `path`, creating parent directories.
fn write_file(path: &Path, len: usize, seed: u32) {
    std::fs::create_dir_all(path.parent().expect("parent")).unwrap();
    std::fs::write(path, content(len, seed)).unwrap();
}

/// Independently hashes concatenated chunks into `piece_size`-sized pieces.
fn expected_pieces(chunks: &[&[u8]], piece_size: usize) -> Vec<[u8; 20]> {
    let mut pieces = Vec::new();
    let mut hasher = Sha1::new();
    let mut filled = 0;
    for chunk in chunks {
        let mut pos = 0;
        while pos < chunk.len() {
            let take = (piece_size - filled).min(chunk.len() - pos);
            hasher.update(&chunk[pos..pos + take]);
            pos += take;
            filled += take;
            if filled == piece_size {
                let mut piece = [0u8; 20];
                piece.copy_from_slice(hasher.finalize_reset().as_slice());
                pieces.push(piece);
                filled = 0;
            }
        }
    }
    if filled > 0 {
        let mut piece = [0u8; 20];
        piece.copy_from_slice(hasher.finalize().as_slice());
        pieces.push(piece);
    }
    pieces
}

/// Flattens pieces into the contiguous byte string stored in `info`.
fn flatten(pieces: &[[u8; 20]]) -> Vec<u8> {
    pieces.iter().flatten().copied().collect()
}

/// Builds with default output dir `<tmp>/out`, returning the error.
async fn build_err(
    payload: &Path,
    tmp: &TempDir,
    piece_size_kib: u32,
    public_ip: Option<&str>,
    peer_port: u16,
) -> MagnetizeError {
    V1TorrentBuilder::new()
        .build(
            payload,
            &tmp.path().join("out"),
            piece_size_kib,
            public_ip,
            peer_port,
        )
        .await
        .expect_err("build should fail")
}
/// Test-only bencode node with owned values.
#[derive(Debug, PartialEq, Eq)]
enum Node {
    Int(i64),
    Bytes(Vec<u8>),
    List(Vec<Node>),
    Dict(Vec<(Vec<u8>, Node)>),
}

/// Parses one bencode value starting at `pos`, advancing past it.
fn parse(data: &[u8], pos: &mut usize) -> Node {
    match data[*pos] {
        b'i' => {
            *pos += 1;
            let end = data[*pos..]
                .iter()
                .position(|&b| b == b'e')
                .expect("int end")
                + *pos;
            let text = std::str::from_utf8(&data[*pos..end]).expect("utf8 int");
            let value = text.parse::<i64>().expect("int value");
            *pos = end + 1;
            Node::Int(value)
        }
        b'l' => {
            *pos += 1;
            let mut items = Vec::new();
            while data[*pos] != b'e' {
                items.push(parse(data, pos));
            }
            *pos += 1;
            Node::List(items)
        }
        b'd' => {
            *pos += 1;
            let mut entries = Vec::new();
            while data[*pos] != b'e' {
                let Node::Bytes(key) = parse(data, pos) else {
                    panic!("dict key must be a byte string");
                };
                let value = parse(data, pos);
                entries.push((key, value));
            }
            *pos += 1;
            Node::Dict(entries)
        }
        _ => {
            let mut len = 0usize;
            while data[*pos].is_ascii_digit() {
                len = len * 10 + (data[*pos] - b'0') as usize;
                *pos += 1;
            }
            assert_eq!(data[*pos], b':');
            *pos += 1;
            let bytes = data[*pos..*pos + len].to_vec();
            *pos += len;
            Node::Bytes(bytes)
        }
    }
}

/// Parses the whole document and asserts the parse consumed every byte.
fn parse_root(data: &[u8]) -> Node {
    let mut pos = 0;
    let node = parse(data, &mut pos);
    assert_eq!(pos, data.len(), "trailing bytes after root value");
    node
}

/// Skips one bencode value starting at `pos`.
fn skip_value(data: &[u8], pos: &mut usize) {
    match data[*pos] {
        b'i' => {
            while data[*pos] != b'e' {
                *pos += 1;
            }
            *pos += 1;
        }
        b'l' => {
            *pos += 1;
            while data[*pos] != b'e' {
                skip_value(data, pos);
            }
            *pos += 1;
        }
        b'd' => {
            *pos += 1;
            while data[*pos] != b'e' {
                skip_value(data, pos);
                skip_value(data, pos);
            }
            *pos += 1;
        }
        _ => {
            let mut len = 0usize;
            while data[*pos].is_ascii_digit() {
                len = len * 10 + (data[*pos] - b'0') as usize;
                *pos += 1;
            }
            assert_eq!(data[*pos], b':');
            *pos += 1 + len;
        }
    }
}

/// Returns the byte span of the root dict's `info` value.
fn info_span(data: &[u8]) -> (usize, usize) {
    assert_eq!(data[0], b'd');
    let mut pos = 1;
    loop {
        if data[pos] == b'e' {
            panic!("root dict has no info key");
        }
        let Node::Bytes(key) = parse(data, &mut pos) else {
            panic!("dict key must be a byte string");
        };
        let value_start = pos;
        skip_value(data, &mut pos);
        if key == b"info" {
            return (value_start, pos);
        }
    }
}

/// Looks up a key in a dict node, panicking when absent.
fn dict_get<'a>(node: &'a Node, key: &[u8]) -> &'a Node {
    dict_find(node, key).expect("dict key present")
}

/// Looks up a key in a dict node without panicking.
fn dict_find<'a>(node: &'a Node, key: &[u8]) -> Option<&'a Node> {
    let Node::Dict(entries) = node else {
        panic!("expected dict node");
    };
    entries.iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

#[test]
fn bencode_encodes_scalars_and_containers() {
    assert_eq!(Bencode::int(0).encode(), b"i0e");
    assert_eq!(Bencode::int(-42).encode(), b"i-42e");
    assert_eq!(Bencode::int(12345).encode(), b"i12345e");
    assert_eq!(Bencode::bytes(vec![b'a', b'b', b'c']).encode(), b"3:abc");
    assert_eq!(Bencode::text("").encode(), b"0:");
    assert_eq!(Bencode::list(Vec::new()).encode(), b"le");
    assert_eq!(
        Bencode::list(vec![Bencode::int(1), Bencode::text("hi")]).encode(),
        b"li1e2:hie"
    );
    assert_eq!(
        Bencode::dict(vec![
            (b"ba".to_vec(), Bencode::int(1)),
            (b"aa".to_vec(), Bencode::text("x")),
        ])
        .encode(),
        b"d2:aa1:x2:bai1ee"
    );
}

#[test]
fn bencode_dict_keys_sort_in_raw_byte_order() {
    // 'B' (0x42) sorts before 'a' (0x61) in raw bytes, unlike collation.
    let encoded = Bencode::dict(vec![
        (b"a".to_vec(), Bencode::int(2)),
        (b"B".to_vec(), Bencode::int(1)),
    ])
    .encode();
    assert_eq!(encoded, b"d1:Bi1e1:ai2ee");
}
#[tokio::test]
async fn single_file_torrent_matches_reference() {
    let tmp = TempDir::new().unwrap();
    let payload = tmp.path().join("hello.bin");
    let data = content(12288, 7);
    std::fs::write(&payload, &data).unwrap();
    let out = tmp.path().join("out");

    let artifact = V1TorrentBuilder::new()
        .build(&payload, &out, 16, None, PORT)
        .await
        .unwrap();

    assert_eq!(artifact.torrent_path, out.join("hello.bin.torrent"));
    assert_eq!(artifact.piece_count, 1);
    assert_eq!(artifact.total_size, 12288);

    let bytes = std::fs::read(&artifact.torrent_path).unwrap();
    // info_hash equals SHA-1 of the on-disk info dict span.
    let (start, end) = info_span(&bytes);
    assert_eq!(
        artifact.info_hash,
        hex::encode(Sha1::digest(&bytes[start..end]).as_slice())
    );

    let root = parse_root(&bytes);
    let info = dict_get(&root, b"info");
    assert_eq!(dict_get(info, b"name"), &Node::Bytes(b"hello.bin".to_vec()));
    assert_eq!(dict_get(info, b"piece length"), &Node::Int(16384));
    assert_eq!(dict_get(info, b"length"), &Node::Int(12288));
    let Node::Bytes(flat) = dict_get(info, b"pieces") else {
        panic!("pieces must be a byte string");
    };
    assert_eq!(flat, &flatten(&expected_pieces(&[&data], 16384)));

    // Trackerless public v1: no announce or announce-list on the root, and
    // no files or private keys in info.
    assert!(dict_find(&root, b"announce").is_none());
    assert!(dict_find(&root, b"announce-list").is_none());
    assert!(dict_find(info, b"files").is_none());
    assert!(dict_find(info, b"private").is_none());
    assert!(dict_find(&root, b"nodes").is_none());

    // Exactly one file in the output dir: no leftover temp files.
    let entries: Vec<_> = std::fs::read_dir(&out).unwrap().collect();
    assert_eq!(entries.len(), 1);

    assert_eq!(
        artifact.magnet_link,
        format!("magnet:?xt=urn:btih:{}&dn=hello.bin", artifact.info_hash)
    );
}

#[tokio::test]
async fn multi_file_torrent_spans_piece_boundaries() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("bundle");
    let a = content(12288, 11);
    let b = content(12288, 22);
    // Written out of alphabetical order to prove deterministic sorting.
    write_file(&root.join("sub/b.bin"), 12288, 22);
    write_file(&root.join("a.bin"), 12288, 11);
    let out = tmp.path().join("out");

    let artifact = V1TorrentBuilder::new()
        .build(&root, &out, 16, Some("203.0.113.10"), PORT)
        .await
        .unwrap();

    assert_eq!(artifact.piece_count, 2);
    assert_eq!(artifact.total_size, 24576);

    let bytes = std::fs::read(&artifact.torrent_path).unwrap();
    let (start, end) = info_span(&bytes);
    assert_eq!(
        artifact.info_hash,
        hex::encode(Sha1::digest(&bytes[start..end]).as_slice())
    );

    let root_node = parse_root(&bytes);
    let info = dict_get(&root_node, b"info");
    assert_eq!(dict_get(info, b"name"), &Node::Bytes(b"bundle".to_vec()));
    assert!(dict_find(info, b"length").is_none());

    // Trackerless public v1 on the multi-file layout as well.
    assert!(dict_find(&root_node, b"announce").is_none());
    assert!(dict_find(&root_node, b"announce-list").is_none());
    assert!(dict_find(info, b"private").is_none());

    // Files appear in sorted relative-path order with split path lists.
    let Node::List(files) = dict_get(info, b"files") else {
        panic!("files must be a list");
    };
    assert_eq!(files.len(), 2);
    for (file, (rel, len)) in files
        .iter()
        .zip([("a.bin", 12288u64), ("sub/b.bin", 12288)])
    {
        assert_eq!(dict_get(file, b"length"), &Node::Int(len as i64));
        let Node::List(path) = dict_get(file, b"path") else {
            panic!("path must be a list");
        };
        let joined = path
            .iter()
            .map(|node| match node {
                Node::Bytes(part) => String::from_utf8(part.clone()).unwrap(),
                _ => panic!("path parts must be byte strings"),
            })
            .collect::<Vec<_>>()
            .join("/");
        assert_eq!(joined, rel);
    }

    // Pieces hash the concatenation across the file boundary.
    let Node::Bytes(flat) = dict_get(info, b"pieces") else {
        panic!("pieces must be a byte string");
    };
    assert_eq!(flat, &flatten(&expected_pieces(&[&a, &b], 16384)));

    // nodes entry embeds the textual IPv4 address and the peer port.
    let Node::List(nodes) = dict_get(&root_node, b"nodes") else {
        panic!("nodes must be a list");
    };
    assert_eq!(nodes.len(), 1);
    let Node::List(peer) = &nodes[0] else {
        panic!("node must be a list");
    };
    assert_eq!(peer[0], Node::Bytes(b"203.0.113.10".to_vec()));
    assert_eq!(peer[1], Node::Int(PORT as i64));

    assert_eq!(
        artifact.magnet_link,
        format!(
            "magnet:?xt=urn:btih:{}&dn=bundle&x.pe=203.0.113.10:51413",
            artifact.info_hash
        )
    );
}

#[tokio::test]
async fn magnet_link_encodes_name_and_ipv6_peer() {
    let tmp = TempDir::new().unwrap();
    let payload = tmp.path().join("my data-._~v2.bin");
    write_file(&payload, 512, 3);
    let out = tmp.path().join("out");

    let artifact = V1TorrentBuilder::new()
        .build(&payload, &out, 16, Some("2001:db8::1"), PORT)
        .await
        .unwrap();

    // Space is percent-encoded; unreserved chars pass through; IPv6 is
    // bracketed in x.pe.
    assert_eq!(
        artifact.magnet_link,
        format!(
            "magnet:?xt=urn:btih:{}&dn=my%20data-._~v2.bin&x.pe=[2001:db8::1]:51413",
            artifact.info_hash
        )
    );

    // The nodes entry uses the textual IPv6 address string.
    let bytes = std::fs::read(&artifact.torrent_path).unwrap();
    let root_node = parse_root(&bytes);
    let Node::List(nodes) = dict_get(&root_node, b"nodes") else {
        panic!("nodes must be a list");
    };
    let Node::List(peer) = &nodes[0] else {
        panic!("node must be a list");
    };
    assert_eq!(peer[0], Node::Bytes(b"2001:db8::1".to_vec()));
    assert_eq!(peer[1], Node::Int(PORT as i64));
}

#[tokio::test]
async fn exact_piece_multiple_has_no_trailing_piece() {
    let tmp = TempDir::new().unwrap();
    let payload = tmp.path().join("exact.bin");
    write_file(&payload, 32768, 9);
    let out = tmp.path().join("out");

    let artifact = V1TorrentBuilder::new()
        .build(&payload, &out, 16, None, PORT)
        .await
        .unwrap();

    assert_eq!(artifact.piece_count, 2);
    assert_eq!(artifact.total_size, 32768);
}
#[tokio::test]
async fn rejects_bad_arguments() {
    let tmp = TempDir::new().unwrap();
    let payload = tmp.path().join("f.bin");
    write_file(&payload, 512, 1);

    // Below the minimum piece size.
    let err = build_err(&payload, &tmp, 8, None, PORT).await;
    assert!(matches!(err, MagnetizeError::InvalidInput(_)));
    assert!(err.to_string().contains("power of two"));

    // Above the maximum piece size.
    let err = build_err(&payload, &tmp, 131072, None, PORT).await;
    assert!(err.to_string().contains("power of two"));

    // In range but not a power of two.
    let err = build_err(&payload, &tmp, 24, None, PORT).await;
    assert!(err.to_string().contains("power of two"));

    // Zero peer port.
    let err = build_err(&payload, &tmp, 16, None, 0).await;
    assert!(
        err.to_string()
            .contains("peer_port must be greater than zero")
    );

    // Unparseable public IP.
    let err = build_err(&payload, &tmp, 16, Some("not-an-ip"), PORT).await;
    assert!(err.to_string().contains("not a valid IP address"));
}

#[tokio::test]
async fn rejects_bad_payloads() {
    let tmp = TempDir::new().unwrap();

    // Missing payload path.
    let err = build_err(&tmp.path().join("missing.bin"), &tmp, 16, None, PORT).await;
    assert!(matches!(err, MagnetizeError::Torrent(_)));
    assert!(err.to_string().contains("does not exist"));

    // Empty directory payload.
    std::fs::create_dir(tmp.path().join("empty")).unwrap();
    let err = build_err(&tmp.path().join("empty"), &tmp, 16, None, PORT).await;
    assert!(err.to_string().contains("contains no files"));

    // Zero-byte single-file payload.
    std::fs::write(tmp.path().join("zero.bin"), []).unwrap();
    let err = build_err(&tmp.path().join("zero.bin"), &tmp, 16, None, PORT).await;
    assert!(err.to_string().contains("zero-byte total size"));

    // Path with no usable file name component.
    let err = build_err(Path::new("."), &tmp, 16, None, PORT).await;
    assert!(err.to_string().contains("has no usable UTF-8 name"));

    // Directory containing only empty subdirectories.
    std::fs::create_dir_all(tmp.path().join("nested/inner")).unwrap();
    let err = build_err(&tmp.path().join("nested"), &tmp, 16, None, PORT).await;
    assert!(err.to_string().contains("contains no files"));

    // Multi-file directory whose files are all zero bytes.
    std::fs::create_dir(tmp.path().join("zeros")).unwrap();
    write_file(&tmp.path().join("zeros/empty.bin"), 0, 1);
    let err = build_err(&tmp.path().join("zeros"), &tmp, 16, None, PORT).await;
    assert!(err.to_string().contains("zero-byte total size"));
}

#[tokio::test]
async fn rejects_symlink_escapes_and_loops() {
    let tmp = TempDir::new().unwrap();

    // File symlink resolving outside the payload root.
    std::fs::write(tmp.path().join("outside.bin"), content(64, 5)).unwrap();
    std::fs::create_dir(tmp.path().join("payload1")).unwrap();
    write_file(&tmp.path().join("payload1/ok.bin"), 64, 6);
    std::os::unix::fs::symlink("../outside.bin", tmp.path().join("payload1/esc.bin")).unwrap();
    let err = build_err(&tmp.path().join("payload1"), &tmp, 16, None, PORT).await;
    assert!(
        err.to_string()
            .contains("resolves outside the payload root")
    );

    // Directory symlink resolving outside the payload root.
    std::fs::create_dir(tmp.path().join("outsidedir")).unwrap();
    write_file(&tmp.path().join("outsidedir/x.bin"), 64, 7);
    std::fs::create_dir(tmp.path().join("payload2")).unwrap();
    std::os::unix::fs::symlink("../outsidedir", tmp.path().join("payload2/escdir")).unwrap();
    let err = build_err(&tmp.path().join("payload2"), &tmp, 16, None, PORT).await;
    assert!(
        err.to_string()
            .contains("resolves outside the payload root")
    );

    // Directory symlink creating a loop back to the payload root.
    std::fs::create_dir_all(tmp.path().join("payload3/inner")).unwrap();
    write_file(&tmp.path().join("payload3/inner/ok.bin"), 64, 8);
    std::os::unix::fs::symlink("..", tmp.path().join("payload3/inner/link")).unwrap();
    let err = build_err(&tmp.path().join("payload3"), &tmp, 16, None, PORT).await;
    assert!(err.to_string().contains("creates a directory loop"));
}

/// Runs `transmission-show` on `path` and returns stdout.
fn transmission_show(path: &Path) -> String {
    let output = Command::new("transmission-show")
        .arg(path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "transmission-show failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[tokio::test]
async fn transmission_show_validates_single_file_torrent() {
    let tmp = TempDir::new().unwrap();
    let payload = tmp.path().join("hello.bin");
    write_file(&payload, 12288, 7);
    let out = tmp.path().join("out");

    let artifact = V1TorrentBuilder::new()
        .build(&payload, &out, 16, None, PORT)
        .await
        .unwrap();

    let show = transmission_show(&artifact.torrent_path);
    assert!(show.contains(&format!("  Hash: {}", artifact.info_hash)));
    assert!(show.contains("  Name: hello.bin"));
    assert!(show.contains("  Piece Count: 1"));
    assert!(show.contains("  Total Size: 12.29 kB"));
    assert!(show.contains("  hello.bin (12.29 kB)"));
}

#[tokio::test]
async fn overwrite_existing_torrent_leaves_no_temp_files() {
    let tmp = TempDir::new().unwrap();
    let payload = tmp.path().join("hello.bin");
    write_file(&payload, 512, 1);
    let out = tmp.path().join("out");

    let first = V1TorrentBuilder::new()
        .build(&payload, &out, 16, None, PORT)
        .await
        .unwrap();
    let first_bytes = std::fs::read(&first.torrent_path).unwrap();

    // Mutate the payload in place and rebuild over the same artifact path.
    write_file(&payload, 1024, 2);
    let second = V1TorrentBuilder::new()
        .build(&payload, &out, 16, None, PORT)
        .await
        .unwrap();

    assert_eq!(second.torrent_path, first.torrent_path);
    assert_ne!(std::fs::read(&second.torrent_path).unwrap(), first_bytes);

    // Only the artifact remains: no leftover `.tmp.*` siblings.
    let names: Vec<String> = std::fs::read_dir(&out)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, ["hello.bin.torrent"]);
}

#[tokio::test]
async fn atomic_write_failure_cleans_up_temp_file() {
    let tmp = TempDir::new().unwrap();
    let payload = tmp.path().join("hello.bin");
    write_file(&payload, 512, 1);
    let out = tmp.path().join("out");

    // A directory squatting the target path makes the rename fail with EISDIR.
    std::fs::create_dir_all(out.join("hello.bin.torrent")).unwrap();

    let err = V1TorrentBuilder::new()
        .build(&payload, &out, 16, None, PORT)
        .await
        .expect_err("rename over a directory should fail");
    assert!(matches!(err, MagnetizeError::Io { .. }));
    assert!(err.to_string().contains("hello.bin.torrent"));

    // The cleanup path removed the temp file: only the squatter remains.
    let names: Vec<String> = std::fs::read_dir(&out)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, ["hello.bin.torrent"]);
}

#[tokio::test]
async fn rejects_payload_that_is_neither_file_nor_dir() {
    let tmp = TempDir::new().unwrap();
    // A unix domain socket file is neither a regular file nor a directory.
    let socket = tmp.path().join("socket");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let err = build_err(&socket, &tmp, 16, None, PORT).await;
    assert!(err.to_string().contains("neither a file nor a directory"));
    drop(listener);
}

#[tokio::test]
async fn magnet_link_encodes_reserved_and_multibyte_characters() {
    let tmp = TempDir::new().unwrap();

    // RFC 3986 reserved characters are percent-encoded in the dn value.
    let reserved = tmp.path().join("a&b=c+d#e%f.bin");
    write_file(&reserved, 512, 1);
    let artifact = V1TorrentBuilder::new()
        .build(&reserved, &tmp.path().join("out1"), 16, None, PORT)
        .await
        .unwrap();
    assert!(
        artifact
            .magnet_link
            .contains("dn=a%26b%3Dc%2Bd%23e%25f.bin"),
        "got {}",
        artifact.magnet_link
    );

    // Multi-byte UTF-8 characters are percent-encoded byte by byte.
    let utf8 = tmp.path().join("日本語-ünï.bin");
    write_file(&utf8, 512, 2);
    let artifact = V1TorrentBuilder::new()
        .build(&utf8, &tmp.path().join("out2"), 16, None, PORT)
        .await
        .unwrap();
    assert!(
        artifact
            .magnet_link
            .contains("dn=%E6%97%A5%E6%9C%AC%E8%AA%9E-%C3%BCn%C3%AF.bin"),
        "got {}",
        artifact.magnet_link
    );
}

#[tokio::test]
async fn transmission_show_validates_multi_file_torrent() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("bundle");
    write_file(&root.join("a.bin"), 12288, 11);
    write_file(&root.join("sub/b.bin"), 12288, 22);
    let out = tmp.path().join("out");

    let artifact = V1TorrentBuilder::new()
        .build(&root, &out, 16, Some("203.0.113.10"), PORT)
        .await
        .unwrap();

    let show = transmission_show(&artifact.torrent_path);
    assert!(show.contains(&format!("  Hash: {}", artifact.info_hash)));
    assert!(show.contains("  Name: bundle"));
    assert!(show.contains("  Piece Count: 2"));
    assert!(show.contains("  Total Size: 24.58 kB"));
    assert!(show.contains("  bundle/a.bin (12.29 kB)"));
    assert!(show.contains("  bundle/sub/b.bin (12.29 kB)"));
}
