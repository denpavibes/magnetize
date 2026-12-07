//! Integration tests for the Transmission JSON-RPC client: the cold `409`
//! handshake and session caching, stale-session refresh, single-retry bound,
//! HTTP/JSON/protocol error mapping, Basic auth attachment, `torrent-add`
//! (added + duplicate), `list`/`get` field mapping across every state, the
//! control methods, input validation, `Debug` redaction, and a live
//! DevContainer `transmission-daemon` round-trip.

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine;
use serde_json::{Value, json};
use tempfile::TempDir;
use wiremock::matchers::{body_partial_json, header, header_exists, method};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use magnetize::config::TransmissionConfig;
use magnetize::domain::{TorrentStatus, TransmissionState};
use magnetize::error::MagnetizeError;
use magnetize::torrent::V1TorrentBuilder;
use magnetize::traits::{TorrentBuilder, TorrentEngine};
use magnetize::transmission::TransmissionClient;

const SESSION: &str = "session-abc";
const HASH: &str = "0a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d";

/// RPC endpoint URL for a running mock server.
fn rpc_url(server: &MockServer) -> String {
    format!("{}/transmission/rpc", server.uri())
}

/// Credential-less client against a mock server.
fn client(server: &MockServer) -> TransmissionClient {
    TransmissionClient::new(rpc_url(server), "", "").expect("client")
}

/// Client with Basic-auth credentials against a mock server.
fn authed_client(server: &MockServer) -> TransmissionClient {
    TransmissionClient::new(rpc_url(server), "admin", "hunter2").expect("authed client")
}

/// A successful `torrent-get` reply with an empty torrent list.
fn success() -> ResponseTemplate {
    ResponseTemplate::new(200)
        .set_body_string(r#"{"result":"success","arguments":{"torrents":[]}}"#)
}

/// Mock matching any POST that already carries a session header.
fn session_ok(body: &str) -> Mock {
    Mock::given(method("POST"))
        .and(header_exists("x-transmission-session-id"))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .with_priority(1)
}

/// Catch-all mock answering every POST with a `409` + session header.
fn conflict(session: &str) -> Mock {
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(409).insert_header("x-transmission-session-id", session),
        )
        .with_priority(50)
}

/// Reads one request header as UTF-8 text.
fn header_of<'a>(request: &'a Request, name: &str) -> Option<&'a str> {
    request
        .headers
        .get(name)
        .and_then(|value| value.to_str().ok())
}

/// Parses the i-th request body the server received.
async fn sent_json(server: &MockServer, index: usize) -> Value {
    let requests = server.received_requests().await.expect("requests");
    serde_json::from_slice(&requests[index].body).expect("json body")
}

/// A `torrent-get` wire entry with positive, fully-populated fields.
fn wire_torrent(id: i64, hash: &str, name: &str, status: i64) -> Value {
    json!({
        "id": id,
        "hashString": hash,
        "name": name,
        "status": status,
        "percentDone": 0.5,
        "totalSize": 4096,
        "uploadedEver": 128,
        "rateUpload": 12,
        "peersConnected": 2,
        "errorString": ""
    })
}

#[tokio::test]
async fn cold_handshake_caches_session_and_reuses_it() {
    let server = MockServer::start().await;
    session_ok(r#"{"result":"success","arguments":{"torrents":[]}}"#)
        .mount(&server)
        .await;
    conflict(SESSION).mount(&server).await;

    let client = client(&server);
    assert!(
        client
            .list_torrents()
            .await
            .expect("handshake call")
            .is_empty()
    );
    assert!(
        client
            .list_torrents()
            .await
            .expect("cached call")
            .is_empty()
    );

    let requests = server.received_requests().await.expect("requests");
    assert_eq!(requests.len(), 3, "409 probe + retry + cached call only");
    assert!(header_of(&requests[0], "x-transmission-session-id").is_none());
    assert_eq!(
        header_of(&requests[1], "x-transmission-session-id"),
        Some(SESSION)
    );
    assert_eq!(
        header_of(&requests[2], "x-transmission-session-id"),
        Some(SESSION)
    );
}

#[tokio::test]
async fn stale_session_is_refreshed_and_retry_succeeds() {
    let server = MockServer::start().await;
    // Initial handshake hands out "old".
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(409).insert_header("x-transmission-session-id", "old"))
        .with_priority(50)
        .mount(&server)
        .await;
    // The first "old" request (a plain list call) is still valid.
    Mock::given(method("POST"))
        .and(header("x-transmission-session-id", "old"))
        .respond_with(success())
        .with_priority(2)
        .mount(&server)
        .await;
    // A get_torrent with the stale "old" session is rejected with a rotation.
    Mock::given(method("POST"))
        .and(header("x-transmission-session-id", "old"))
        .and(body_partial_json(json!({ "arguments": { "ids": [HASH] } })))
        .respond_with(ResponseTemplate::new(409).insert_header("x-transmission-session-id", "new"))
        .with_priority(1)
        .mount(&server)
        .await;
    // The rotated session is accepted.
    Mock::given(method("POST"))
        .and(header("x-transmission-session-id", "new"))
        .respond_with(success())
        .with_priority(2)
        .mount(&server)
        .await;

    let client = client(&server);
    client.list_torrents().await.expect("cold list");
    assert!(
        client
            .get_torrent(HASH)
            .await
            .expect("stale refresh")
            .is_none()
    );

    let requests = server.received_requests().await.expect("requests");
    assert_eq!(requests.len(), 4);
    assert!(header_of(&requests[0], "x-transmission-session-id").is_none());
    assert_eq!(
        header_of(&requests[1], "x-transmission-session-id"),
        Some("old")
    );
    assert_eq!(
        header_of(&requests[2], "x-transmission-session-id"),
        Some("old")
    );
    assert_eq!(
        header_of(&requests[3], "x-transmission-session-id"),
        Some("new")
    );
}

#[tokio::test]
async fn repeated_conflict_fails_after_single_retry() {
    let server = MockServer::start().await;
    conflict(SESSION).mount(&server).await;

    let err = client(&server)
        .list_torrents()
        .await
        .expect_err("second 409");
    let MagnetizeError::Transmission(message) = &err else {
        panic!("expected Transmission error, got {err:?}");
    };
    assert!(
        message.contains("409"),
        "message should mention 409: {message}"
    );
    assert_eq!(server.received_requests().await.expect("requests").len(), 2);
}

#[tokio::test]
async fn conflict_without_usable_session_header_fails() {
    for template in [
        // Header entirely absent.
        ResponseTemplate::new(409),
        // Header present but empty.
        ResponseTemplate::new(409).insert_header("x-transmission-session-id", ""),
        // Header present but not valid UTF-8.
        ResponseTemplate::new(409).insert_header("x-transmission-session-id", vec![0xff_u8, 0xfe]),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(template)
            .mount(&server)
            .await;
        let err = client(&server)
            .list_torrents()
            .await
            .expect_err("no session id");
        let MagnetizeError::Transmission(message) = &err else {
            panic!("expected Transmission error, got {err:?}");
        };
        assert!(message.contains("X-Transmission-Session-Id"), "{message}");
    }
}

#[tokio::test]
async fn http_error_statuses_map_to_typed_errors() {
    for status in [401_u16, 403, 421, 500, 503] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(status))
            .mount(&server)
            .await;
        let err = client(&server)
            .list_torrents()
            .await
            .expect_err("http status");
        let MagnetizeError::Transmission(message) = &err else {
            panic!("expected Transmission error, got {err:?}");
        };
        assert!(
            message.contains(&status.to_string()),
            "message should include status {status}: {message}"
        );
    }
}

#[tokio::test]
async fn malformed_json_reply_fails() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_string("definitely not json"))
        .mount(&server)
        .await;
    let err = client(&server)
        .list_torrents()
        .await
        .expect_err("malformed json");
    let MagnetizeError::Transmission(message) = &err else {
        panic!("expected Transmission error, got {err:?}");
    };
    assert!(message.contains("malformed JSON"), "{message}");
}

#[tokio::test]
async fn non_success_rpc_result_fails() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(r#"{"result":"no such torrent","arguments":{}}"#),
        )
        .mount(&server)
        .await;
    let err = client(&server)
        .list_torrents()
        .await
        .expect_err("protocol result");
    let MagnetizeError::Transmission(message) = &err else {
        panic!("expected Transmission error, got {err:?}");
    };
    assert!(message.contains("no such torrent"), "{message}");
}

#[tokio::test]
async fn basic_auth_header_only_attached_with_credentials() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(success())
        .mount(&server)
        .await;

    authed_client(&server)
        .list_torrents()
        .await
        .expect("authed call");
    client(&server).list_torrents().await.expect("anon call");

    let requests = server.received_requests().await.expect("requests");
    let expected = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode("admin:hunter2")
    );
    assert_eq!(
        header_of(&requests[0], "authorization"),
        Some(expected.as_str())
    );
    assert!(header_of(&requests[1], "authorization").is_none());
}

#[tokio::test]
async fn add_torrent_encodes_metainfo_and_returns_lowercase_hash() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"result":"success","arguments":{"torrent-added":{"hashString":"ABCD1234EF"}}}"#,
        ))
        .mount(&server)
        .await;

    let payload = b"d8:announce4:test:ee";
    let hash = client(&server)
        .add_torrent(payload, Path::new("/var/magnetize/downloads"))
        .await
        .expect("add");
    assert_eq!(hash, "abcd1234ef");

    let sent = sent_json(&server, 0).await;
    assert_eq!(sent["method"], "torrent-add");
    assert_eq!(
        sent["arguments"]["metainfo"],
        base64::engine::general_purpose::STANDARD.encode(payload)
    );
    assert_eq!(
        sent["arguments"]["download-dir"],
        "/var/magnetize/downloads"
    );
}

#[tokio::test]
async fn add_torrent_accepts_duplicate_results() {
    for result in ["duplicate torrent", "success"] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(
                    json!({
                        "result": result,
                        "arguments": { "torrent-duplicate": { "hashString": "DEADBEEF" } }
                    })
                    .to_string(),
                ),
            )
            .mount(&server)
            .await;
        let hash = client(&server)
            .add_torrent(b"d8:ee", Path::new("/var/magnetize/downloads"))
            .await
            .expect("duplicate add");
        assert_eq!(hash, "deadbeef");
    }
}

#[tokio::test]
async fn add_torrent_without_hash_object_fails() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200).set_body_string(r#"{"result":"success","arguments":{}}"#),
        )
        .mount(&server)
        .await;
    let err = client(&server)
        .add_torrent(b"d8:ee", Path::new("/var/magnetize/downloads"))
        .await
        .expect_err("no hash");
    let MagnetizeError::Transmission(message) = &err else {
        panic!("expected Transmission error, got {err:?}");
    };
    assert!(message.contains("hashString"), "{message}");
}

#[tokio::test]
async fn add_torrent_validates_inputs_before_hitting_network() {
    use std::os::unix::ffi::OsStrExt;

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(success())
        .mount(&server)
        .await;
    let client = client(&server);
    let dir = TempDir::new().expect("tempdir").path().join("downloads");

    assert!(matches!(
        client.add_torrent(b"", &dir).await,
        Err(MagnetizeError::InvalidInput(_))
    ));
    assert!(matches!(
        client.add_torrent(b"d8:ee", Path::new("")).await,
        Err(MagnetizeError::InvalidInput(_))
    ));
    let non_utf8 = Path::new(std::ffi::OsStr::from_bytes(b"/tmp/\xff"));
    assert!(matches!(
        client.add_torrent(b"d8:ee", non_utf8).await,
        Err(MagnetizeError::InvalidInput(_))
    ));
    assert!(
        server
            .received_requests()
            .await
            .expect("requests")
            .is_empty()
    );
}
#[tokio::test]
async fn list_torrents_maps_fields_and_every_state() {
    let mut torrents: Vec<Value> = (0..=6)
        .map(|status| wire_torrent(status, "aa", "job", status))
        .collect();
    torrents.push(json!({
        "id": 9,
        "hashString": "FF00",
        "name": "weird",
        "status": 99,
        "percentDone": 1.0,
        "totalSize": -1,
        "uploadedEver": -1,
        "rateUpload": -1,
        "peersConnected": -4,
        "errorString": "nope"
    }));
    let body = json!({ "result": "success", "arguments": { "torrents": torrents } }).to_string();

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(&server)
        .await;

    let statuses = client(&server).list_torrents().await.expect("list");
    assert_eq!(statuses.len(), 8);
    assert_eq!(
        statuses.first(),
        Some(&TorrentStatus {
            id: 0,
            hash: "aa".to_owned(),
            name: "job".to_owned(),
            state: TransmissionState::Stopped,
            percent_done: 0.5,
            total_size: 4096,
            uploaded_ever: 128,
            rate_upload: 12,
            peers_connected: 2,
            error_string: String::new(),
        })
    );
    let states: Vec<TransmissionState> = statuses.iter().map(|entry| entry.state).collect();
    assert_eq!(
        states,
        [
            TransmissionState::Stopped,
            TransmissionState::CheckWait,
            TransmissionState::Checking,
            TransmissionState::DownloadWait,
            TransmissionState::Downloading,
            TransmissionState::SeedWait,
            TransmissionState::Seeding,
            TransmissionState::Unknown(99),
        ]
    );
    let last = statuses.last().expect("weird entry");
    assert_eq!(last.hash, "ff00", "hash normalized to lowercase");
    assert_eq!(last.total_size, 0, "negative sizes saturate to zero");
    assert_eq!(last.uploaded_ever, 0);
    assert_eq!(last.rate_upload, 0);
    assert_eq!(last.peers_connected, -4);
    assert_eq!(last.percent_done, 1.0);
    assert_eq!(last.error_string, "nope");

    let sent = sent_json(&server, 0).await;
    assert_eq!(sent["method"], "torrent-get");
    assert_eq!(
        sent["arguments"]["fields"],
        json!([
            "id",
            "hashString",
            "name",
            "status",
            "percentDone",
            "totalSize",
            "uploadedEver",
            "rateUpload",
            "peersConnected",
            "errorString"
        ])
    );
}

#[tokio::test]
async fn get_torrent_finds_and_misses() {
    let found_body = json!({
        "result": "success",
        "arguments": { "torrents": [wire_torrent(1, "ABCDEF", "found", 4)] }
    })
    .to_string();

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_partial_json(
            json!({ "arguments": { "ids": ["ABCDEF"] } }),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_string(found_body))
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(success())
        .with_priority(50)
        .mount(&server)
        .await;

    let client = client(&server);
    let found = client
        .get_torrent("  ABCDEF  ")
        .await
        .expect("found lookup")
        .expect("torrent present");
    assert_eq!(found.hash, "abcdef");
    assert_eq!(found.name, "found");
    assert_eq!(found.state, TransmissionState::Downloading);
    assert_eq!(
        sent_json(&server, 0).await["arguments"]["ids"],
        json!(["ABCDEF"])
    );

    let missing = client.get_torrent("deadbeef").await.expect("miss");
    assert!(missing.is_none());
}

#[tokio::test]
async fn control_methods_send_exact_methods_and_arguments() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(success())
        .mount(&server)
        .await;

    let client = client(&server);
    client.start_torrent(" hash1 ").await.expect("start");
    client.stop_torrent("hash2").await.expect("stop");
    client.verify_torrent("hash3").await.expect("verify");
    client.remove_torrent("hash4", false).await.expect("remove");
    client
        .remove_torrent("hash5", true)
        .await
        .expect("remove data");

    assert_eq!(
        sent_json(&server, 0).await,
        json!({
            "method": "torrent-start",
            "arguments": { "ids": ["hash1"] }
        })
    );
    assert_eq!(
        sent_json(&server, 1).await,
        json!({
            "method": "torrent-stop",
            "arguments": { "ids": ["hash2"] }
        })
    );
    assert_eq!(
        sent_json(&server, 2).await,
        json!({
            "method": "torrent-verify",
            "arguments": { "ids": ["hash3"] }
        })
    );
    assert_eq!(
        sent_json(&server, 3).await,
        json!({
            "method": "torrent-remove",
            "arguments": { "ids": ["hash4"], "delete-local-data": false }
        })
    );
    assert_eq!(
        sent_json(&server, 4).await,
        json!({
            "method": "torrent-remove",
            "arguments": { "ids": ["hash5"], "delete-local-data": true }
        })
    );
}

#[tokio::test]
async fn blank_hashes_rejected_before_hitting_network() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(success())
        .mount(&server)
        .await;

    let client = client(&server);
    for hash in ["", " ", "\t\n"] {
        assert!(matches!(
            client.get_torrent(hash).await,
            Err(MagnetizeError::InvalidInput(_))
        ));
        assert!(matches!(
            client.start_torrent(hash).await,
            Err(MagnetizeError::InvalidInput(_))
        ));
        assert!(matches!(
            client.stop_torrent(hash).await,
            Err(MagnetizeError::InvalidInput(_))
        ));
        assert!(matches!(
            client.verify_torrent(hash).await,
            Err(MagnetizeError::InvalidInput(_))
        ));
        assert!(matches!(
            client.remove_torrent(hash, false).await,
            Err(MagnetizeError::InvalidInput(_))
        ));
    }
    assert!(
        server
            .received_requests()
            .await
            .expect("requests")
            .is_empty()
    );
}

#[tokio::test]
async fn invalid_rpc_urls_rejected_at_construction() {
    for url in ["", "not a url", "ftp://host/rpc", "file:///tmp/rpc"] {
        let err = TransmissionClient::new(url, "", "").expect_err("bad url");
        assert!(
            matches!(err, MagnetizeError::Config(_)),
            "expected Config error for {url:?}, got {err:?}"
        );
    }
}

#[tokio::test]
async fn debug_redacts_password_and_cached_session() {
    let server = MockServer::start().await;
    session_ok(r#"{"result":"success","arguments":{"torrents":[]}}"#)
        .mount(&server)
        .await;
    conflict(SESSION).mount(&server).await;

    let client = authed_client(&server);
    let fresh = format!("{client:?}");
    assert!(!fresh.contains("hunter2"), "password leaked: {fresh}");
    assert!(fresh.contains("[REDACTED]"), "{fresh}");
    assert!(fresh.contains("session_id: None"), "{fresh}");

    client.list_torrents().await.expect("handshake");
    let cached = format!("{client:?}");
    assert!(!cached.contains("hunter2"), "password leaked: {cached}");
    assert!(!cached.contains(SESSION), "session id leaked: {cached}");
    assert!(cached.contains("[REDACTED]"), "{cached}");
    assert!(cached.contains("Some(\"[REDACTED]\")"), "{cached}");
}

#[tokio::test]
async fn from_config_builds_working_client() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(success())
        .mount(&server)
        .await;

    let cfg = TransmissionConfig {
        rpc_url: rpc_url(&server),
        username: "admin".to_owned(),
        password: "hunter2".to_owned(),
        peer_port: 51413,
        public_ip: None,
    };
    let client = TransmissionClient::from_config(&cfg).expect("from config");
    assert!(client.list_torrents().await.expect("call").is_empty());
    let debug = format!("{client:?}");
    assert!(!debug.contains("hunter2"), "{debug}");
    assert!(debug.contains("[REDACTED]"), "{debug}");
}

#[tokio::test]
async fn slow_in_flight_rpc_does_not_block_session_refresh() {
    let server = MockServer::start().await;

    // Headerless catch-all: the cold-start 409 handshake.
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(409).insert_header("x-transmission-session-id", SESSION),
        )
        .with_priority(50)
        .mount(&server)
        .await;
    // Warm-up method: any `torrent-stop` carrying a session succeeds at once.
    Mock::given(method("POST"))
        .and(body_partial_json(json!({ "method": "torrent-stop" })))
        .and(header_exists("x-transmission-session-id"))
        .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"result":"success"}"#))
        .with_priority(1)
        .mount(&server)
        .await;
    // Task A: `torrent-get` stalls 600ms server-side while the session rides
    // along, so its request stays in flight while Task B refreshes.
    Mock::given(method("POST"))
        .and(body_partial_json(json!({ "method": "torrent-get" })))
        .and(header("x-transmission-session-id", SESSION))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(r#"{"result":"success","arguments":{"torrents":[]}}"#)
                .set_delay(Duration::from_millis(600)),
        )
        .with_priority(2)
        .mount(&server)
        .await;
    // Task B: `torrent-verify` with the stale session gets a 409 refresh...
    Mock::given(method("POST"))
        .and(body_partial_json(json!({ "method": "torrent-verify" })))
        .and(header("x-transmission-session-id", SESSION))
        .respond_with(
            ResponseTemplate::new(409).insert_header("x-transmission-session-id", "session-fresh"),
        )
        .with_priority(1)
        .mount(&server)
        .await;
    // ...and the retried `torrent-verify` with the fresh session succeeds.
    Mock::given(method("POST"))
        .and(body_partial_json(json!({ "method": "torrent-verify" })))
        .and(header("x-transmission-session-id", "session-fresh"))
        .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"result":"success"}"#))
        .with_priority(1)
        .mount(&server)
        .await;

    let client = Arc::new(client(&server));
    // Warm the session cache: headerless -> 409 -> retry with SESSION.
    client.stop_torrent(HASH).await.expect("warmup");

    // Task A: a slow in-flight `torrent-get` holding no lock across I/O.
    let slow = {
        let client = Arc::clone(&client);
        tokio::spawn(async move { client.list_torrents().await })
    };
    // Let Task A's request reach the server before Task B needs the write lock.
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Task B must complete its 409 refresh without waiting out Task A's
    // 600ms stall; pre-fix it blocked on the read guard held across I/O.
    let started = Instant::now();
    client
        .verify_torrent(HASH)
        .await
        .expect("refresh during flight");
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(350),
        "409 session refresh waited for the slow in-flight call ({elapsed:?})"
    );
    slow.await.expect("join slow task").expect("slow call");
}

#[tokio::test]
async fn closed_loopback_port_maps_transport_error() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("ephemeral port");
    let port = listener.local_addr().expect("local addr").port();
    drop(listener);

    let client =
        TransmissionClient::new(format!("http://127.0.0.1:{port}/transmission/rpc"), "", "")
            .expect("client");
    let err = client
        .list_torrents()
        .await
        .expect_err("closed loopback port");
    assert!(matches!(err, MagnetizeError::Transmission(_)), "{err:?}");
}

#[tokio::test]
async fn reply_without_string_result_fails() {
    for body in [r#"{"arguments":{}}"#, r#"{"result":123}"#] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_string(body))
            .mount(&server)
            .await;
        let err = client(&server)
            .list_torrents()
            .await
            .expect_err("no string result");
        assert!(matches!(err, MagnetizeError::Transmission(_)), "{err:?}");
    }
}

#[tokio::test]
async fn add_torrent_rejects_bad_result_and_blank_hash() {
    for body in [
        r#"{"result":"invalid or corrupt torrent file","arguments":{}}"#,
        r#"{"result":"success","arguments":{"torrent-added":{"hashString":""}}}"#,
        r#"{"result":"success","arguments":{"torrent-added":{"hashString":"   "}}}"#,
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_string(body))
            .mount(&server)
            .await;
        let err = client(&server)
            .add_torrent(b"d8:ee", Path::new("/var/magnetize/downloads"))
            .await
            .expect_err("bad add reply");
        assert!(matches!(err, MagnetizeError::Transmission(_)), "{err:?}");
    }
}

#[tokio::test]
async fn torrent_get_rejects_missing_or_malformed_torrents() {
    for body in [
        r#"{"result":"success","arguments":{}}"#,
        r#"{"result":"success","arguments":{"torrents":"oops"}}"#,
        r#"{"result":"success","arguments":{"torrents":[{"id":"bad"}]}}"#,
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_string(body))
            .mount(&server)
            .await;
        let err = client(&server)
            .list_torrents()
            .await
            .expect_err("bad listing");
        assert!(matches!(err, MagnetizeError::Transmission(_)), "{err:?}");
    }
}

/// Kills a spawned `transmission-daemon` child process on drop.
struct DaemonGuard {
    child: Child,
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Binds an ephemeral loopback port, then releases it.
fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("ephemeral port");
    listener.local_addr().expect("local addr").port()
}

/// Waits until the RPC endpoint answers, returning whether it came up.
async fn wait_for_rpc(client: &TransmissionClient) -> bool {
    for _ in 0..100 {
        if client.list_torrents().await.is_ok() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    false
}

/// End-to-end round-trip against a real, throwaway `transmission-daemon`:
/// build a real `.torrent` with the Phase 2 builder, add it, inspect it,
/// exercise verify/start/stop, then remove it with local data deleted.
///
/// Run explicitly (DevContainer only):
/// `cargo nextest run --test transmission -- --ignored`
#[tokio::test]
#[ignore = "spawns a throwaway transmission-daemon; DevContainer only"]
async fn daemon_round_trip_exercises_full_engine() {
    let root = TempDir::new().expect("tempdir");
    let downloads = root.path().join("downloads");
    let torrents_dir = root.path().join("torrents");
    let config_dir = root.path().join("config");
    std::fs::create_dir_all(&downloads).expect("downloads dir");
    std::fs::create_dir_all(&torrents_dir).expect("torrents dir");
    std::fs::create_dir_all(&config_dir).expect("config dir");

    let port = free_port();
    let settings = json!({
        "rpc-enabled": true,
        "rpc-bind-address": "127.0.0.1",
        "rpc-whitelist-enabled": false,
        "rpc-host-whitelist-enabled": false,
        "rpc-authentication-required": false,
        "download-dir": downloads.to_string_lossy(),
        "incomplete-dir-enabled": false,
    });
    std::fs::write(config_dir.join("settings.json"), settings.to_string()).expect("settings.json");

    let child = Command::new("transmission-daemon")
        .arg("--config-dir")
        .arg(&config_dir)
        .arg("--port")
        .arg(port.to_string())
        .arg("--foreground")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn transmission-daemon (is it installed?)");
    let _daemon = DaemonGuard { child };

    let client =
        TransmissionClient::new(format!("http://127.0.0.1:{port}/transmission/rpc"), "", "")
            .expect("client");
    assert!(
        wait_for_rpc(&client).await,
        "daemon never came up on port {port}"
    );

    // Build a real single-file torrent with the Phase 2 builder.
    let payload = root.path().join("payload.bin");
    std::fs::write(&payload, vec![7_u8; 64 * 1024]).expect("payload");
    let artifact = V1TorrentBuilder::new()
        .build(&payload, &torrents_dir, 16, None, port)
        .await
        .expect("build torrent");
    let torrent_bytes = std::fs::read(&artifact.torrent_path).expect("torrent bytes");

    let hash = client
        .add_torrent(&torrent_bytes, &downloads)
        .await
        .expect("add torrent");
    assert_eq!(
        hash, artifact.info_hash,
        "daemon hash matches builder info-hash"
    );

    let status = client
        .get_torrent(&hash)
        .await
        .expect("get")
        .expect("torrent present in daemon");
    assert_eq!(status.name, "payload.bin");

    let listed = client.list_torrents().await.expect("list");
    assert!(
        listed.iter().any(|entry| entry.hash == hash),
        "torrent missing from list"
    );

    client.verify_torrent(&hash).await.expect("verify");
    client.stop_torrent(&hash).await.expect("stop");
    client.start_torrent(&hash).await.expect("start");

    client
        .remove_torrent(&hash, true)
        .await
        .expect("remove with data");
    for _ in 0..50 {
        if client
            .get_torrent(&hash)
            .await
            .expect("post-remove get")
            .is_none()
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    panic!("torrent was not removed from the daemon");
}
