//! Integration tests for the resumable HTTP downloader: filename resolution,
//! redirect handling, `206`/`200`/`416` resume semantics, mid-stream retry,
//! fail-fast vs. backoff retries, cancellation + resume, multi-URL bundles,
//! input guardrails, the disk-space pre-flight check, and collision safety.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use sha1::{Digest, Sha1};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use magnetize::downloader::HttpDownloader;
use magnetize::error::{MagnetizeError, Result};
use magnetize::traits::Downloader;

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

/// Sandboxed staging + downloads directories (never `/etc` or `/var`).
struct Sandbox {
    staging: TempDir,
    downloads: TempDir,
}

fn sandbox() -> Sandbox {
    Sandbox {
        staging: TempDir::new().expect("staging tempdir"),
        downloads: TempDir::new().expect("downloads tempdir"),
    }
}

impl Sandbox {
    fn staging(&self) -> &Path {
        self.staging.path()
    }

    fn downloads(&self) -> &Path {
        self.downloads.path()
    }
}

/// Downloader with no disk-space floor and a 1 ms backoff base delay.
fn downloader() -> HttpDownloader {
    HttpDownloader::with_retry_delay(0, 3, Duration::from_millis(1)).expect("http client")
}

fn urls(raw: &[impl AsRef<str>]) -> Vec<String> {
    raw.iter().map(|url| url.as_ref().to_owned()).collect()
}

/// Runs a download job with a throwaway progress receiver and token.
async fn run_job(
    dl: &HttpDownloader,
    urls: &[String],
    sandbox: &Sandbox,
    output: Option<&str>,
) -> Result<PathBuf> {
    let (tx, _rx) = mpsc::channel(64);
    dl.download_job(
        urls,
        sandbox.staging(),
        sandbox.downloads(),
        output,
        CancellationToken::new(),
        tx,
    )
    .await
}

/// Replicates the production SHA-1 job-root layout so tests can seed
/// `.part` files before the first request.
fn job_root(sandbox: &Sandbox, urls: &[String], output_name: Option<&str>) -> PathBuf {
    let mut hasher = Sha1::new();
    for url in urls {
        hasher.update(url.as_bytes());
        hasher.update(b"\n");
    }
    hasher.update(output_name.unwrap_or("").as_bytes());
    sandbox
        .staging()
        .join(hex::encode(hasher.finalize().as_slice()))
}

/// Seeds `<job_root>/0.part` with `bytes`, returning the job root.
fn seed_part(sandbox: &Sandbox, urls: &[String], output: Option<&str>, bytes: &[u8]) -> PathBuf {
    let root = job_root(sandbox, urls, output);
    std::fs::create_dir_all(&root).expect("job root");
    std::fs::write(root.join("0.part"), bytes).expect("seeded part");
    root
}

#[tokio::test]
async fn fresh_download_with_content_disposition_and_progress() {
    let server = MockServer::start().await;
    let data = content(128 * 1024, 11);
    Mock::given(method("GET"))
        .and(path("/model.gguf"))
        .respond_with(
            ResponseTemplate::new(200)
                // RFC 5987 `filename*` must win over the plain `filename`.
                .insert_header(
                    "content-disposition",
                    "attachment; filename=\"model.gguf\"; filename*=UTF-8''preferred.gguf",
                )
                .set_body_bytes(data.clone()),
        )
        .mount(&server)
        .await;

    let box_ = sandbox();
    let urls = urls(&[format!("{}/model.gguf", server.uri())]);
    let (tx, mut rx) = mpsc::channel(1024);
    let dest = downloader()
        .download_job(
            &urls,
            box_.staging(),
            box_.downloads(),
            None,
            CancellationToken::new(),
            tx,
        )
        .await
        .expect("download completes");

    assert_eq!(dest, box_.downloads().join("preferred.gguf"));
    assert_eq!(std::fs::read(&dest).expect("final file"), data);

    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    assert!(!events.is_empty(), "progress events expected");
    // The final event is the post-`sync_all` boundary tick: the file is
    // complete (`completed_files = 1`) with the speed pinned to zero, while
    // the streaming ticks before it carried the live rate.
    let last = events.last().expect("at least one event");
    assert_eq!(last.downloaded_bytes, data.len() as u64);
    assert_eq!(last.total_bytes, Some(data.len() as u64));
    assert_eq!(last.speed_bps, 0);
    assert_eq!(last.completed_files, 1);
    assert_eq!(last.total_files, 1);
    assert_eq!(last.current_file_bytes, data.len() as u64);
    assert_eq!(last.current_file_total, Some(data.len() as u64));
    assert!(
        events
            .iter()
            .any(|event| event.speed_bps > 0 && event.completed_files == 0),
        "a streaming tick must report the live speed"
    );

    // Staging root is cleaned up after a successful job.
    assert!(!job_root(&box_, &urls, None).exists());
}

#[tokio::test]
async fn output_name_overrides_header_filename() {
    let server = MockServer::start().await;
    let data = content(512, 3);
    Mock::given(method("GET"))
        .and(path("/weights.bin"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-disposition", "attachment; filename=\"model.gguf\"")
                .set_body_bytes(data.clone()),
        )
        .mount(&server)
        .await;

    let box_ = sandbox();
    let urls = urls(&[format!("{}/weights.bin", server.uri())]);
    let dest = run_job(&downloader(), &urls, &box_, Some("renamed.gguf"))
        .await
        .expect("download completes");
    assert_eq!(dest, box_.downloads().join("renamed.gguf"));
    assert_eq!(std::fs::read(&dest).expect("final file"), data);
}

#[tokio::test]
async fn redirect_preserves_range_and_resumes() {
    let server = MockServer::start().await;
    let data = content(4096, 21);
    let prefix = &data[..1024];
    Mock::given(method("GET"))
        .and(path("/resolve/main/model.gguf"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", "/cdn/f00d3b6f47a1"))
        .mount(&server)
        .await;
    let tail = data[1024..].to_vec();
    let total = data.len();
    Mock::given(method("GET"))
        .and(path("/cdn/f00d3b6f47a1"))
        .respond_with(move |_req: &Request| {
            ResponseTemplate::new(206)
                .insert_header("content-range", format!("bytes 1024-{}/{total}", total - 1))
                .insert_header(
                    "content-disposition",
                    "attachment; filename*=UTF-8''model.gguf; filename=\"model.gguf\";",
                )
                .set_body_bytes(tail.clone())
        })
        .mount(&server)
        .await;

    let box_ = sandbox();
    let urls = urls(&[format!(
        "{}/resolve/main/model.gguf?download=true",
        server.uri()
    )]);
    seed_part(&box_, &urls, None, prefix);
    let dest = run_job(&downloader(), &urls, &box_, None)
        .await
        .expect("resumed download completes");

    assert_eq!(dest, box_.downloads().join("model.gguf"));
    assert_eq!(std::fs::read(&dest).expect("final file"), data);

    // Both hops of the redirect must carry the original Range header.
    let requests = server.received_requests().await.expect("requests");
    assert_eq!(requests.len(), 2);
    for request in &requests {
        assert_eq!(
            request
                .headers
                .get("range")
                .and_then(|value| value.to_str().ok()),
            Some("bytes=1024-"),
            "Range must survive the redirect"
        );
    }
}

#[tokio::test]
async fn redirect_without_disposition_uses_original_url_basename() {
    let server = MockServer::start().await;
    let data = content(2048, 5);
    Mock::given(method("GET"))
        .and(path("/resolve/main/model.gguf"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", "/cdn/9f2c1e0047ab65"))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/cdn/9f2c1e0047ab65"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(data.clone()))
        .mount(&server)
        .await;

    let box_ = sandbox();
    let urls = urls(&[format!(
        "{}/resolve/main/model.gguf?download=true",
        server.uri()
    )]);
    let dest = run_job(&downloader(), &urls, &box_, None)
        .await
        .expect("download completes");

    // Basename of the *original* URL, not the CDN hash or the query string.
    assert_eq!(dest, box_.downloads().join("model.gguf"));
    assert_eq!(std::fs::read(&dest).expect("final file"), data);
}

#[tokio::test]
async fn midstream_disconnect_resumes_via_206() {
    let data = content(8192, 33);
    let tail = data[512..].to_vec();
    let head = data[..512].to_vec();
    let declared_len = data.len();
    let tail_len = tail.len();
    let last = data.len() - 1;

    // Raw TCP server: connection 1 declares 8192 bytes but writes only 512
    // and then drops the socket — a genuine mid-stream disconnect that
    // wiremock cannot express (its `Full<Bytes>` bodies are length-validated).
    // Connection 2 must arrive carrying the Range header.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let range_seen = Arc::new(AtomicBool::new(false));
    let seen = Arc::clone(&range_seen);
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept 1");
        let mut buf = [0_u8; 2048];
        let read = socket.read(&mut buf).await.expect("request 1");
        assert!(String::from_utf8_lossy(&buf[..read]).starts_with("GET /chunky.bin"));
        let headers = format!("HTTP/1.1 200 OK\r\ncontent-length: {declared_len}\r\n\r\n");
        socket
            .write_all(headers.as_bytes())
            .await
            .expect("headers 1");
        socket.write_all(&head).await.expect("truncated body");
        socket.shutdown().await.expect("shutdown 1");

        let (mut socket, _) = listener.accept().await.expect("accept 2");
        let read = socket.read(&mut buf).await.expect("request 2");
        let request = String::from_utf8_lossy(&buf[..read]).to_ascii_lowercase();
        seen.store(request.contains("range: bytes=512-"), Ordering::SeqCst);
        let headers = format!(
            "HTTP/1.1 206 Partial Content\r\ncontent-range: bytes 512-{last}/{declared_len}\r\ncontent-length: {tail_len}\r\n\r\n"
        );
        socket
            .write_all(headers.as_bytes())
            .await
            .expect("headers 2");
        socket.write_all(&tail).await.expect("tail body");
        socket.shutdown().await.expect("shutdown 2");
    });

    let box_ = sandbox();
    let urls = urls(&[format!("http://{addr}/chunky.bin")]);
    let dest = run_job(&downloader(), &urls, &box_, None)
        .await
        .expect("resumed after disconnect");

    assert_eq!(dest, box_.downloads().join("chunky.bin"));
    assert_eq!(std::fs::read(&dest).expect("final file"), data);
    assert!(
        range_seen.load(Ordering::SeqCst),
        "resume request must carry Range: bytes=512-"
    );
}

#[tokio::test]
async fn server_ignoring_range_truncates_stale_part() {
    let server = MockServer::start().await;
    let data = content(1024, 44);
    Mock::given(method("GET"))
        .and(path("/plain.bin"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(data.clone()))
        .mount(&server)
        .await;

    let box_ = sandbox();
    let urls = urls(&[format!("{}/plain.bin", server.uri())]);
    seed_part(&box_, &urls, None, &content(999, 99));
    let dest = run_job(&downloader(), &urls, &box_, None)
        .await
        .expect("download completes");

    // The stale 999-byte part must be discarded, not appended to.
    assert_eq!(std::fs::read(&dest).expect("final file"), data);
    let requests = server.received_requests().await.expect("requests");
    assert_eq!(
        requests[0]
            .headers
            .get("range")
            .and_then(|value| value.to_str().ok()),
        Some("bytes=999-"),
        "stale offset still probes with Range first"
    );
}

#[tokio::test]
async fn range_416_when_part_already_complete() {
    let server = MockServer::start().await;
    let data = content(2048, 55);
    let total = data.len();
    let payload = data.clone();
    Mock::given(method("GET"))
        .and(path("/complete.bin"))
        .respond_with(move |req: &Request| {
            let range = req.headers.get("range").cloned();
            if range.is_some() {
                ResponseTemplate::new(416)
                    .insert_header("content-range", format!("bytes */{total}"))
            } else {
                ResponseTemplate::new(200).set_body_bytes(payload.clone())
            }
        })
        .mount(&server)
        .await;

    let box_ = sandbox();
    let urls = urls(&[format!("{}/complete.bin", server.uri())]);
    seed_part(&box_, &urls, None, &data);
    let dest = run_job(&downloader(), &urls, &box_, None)
        .await
        .expect("416 accepted as complete");

    assert_eq!(std::fs::read(&dest).expect("final file"), data);
    let requests = server.received_requests().await.expect("requests");
    assert_eq!(requests.len(), 1, "no re-download when 416 matches offset");
}

#[tokio::test]
async fn range_416_stale_part_restarts_from_zero() {
    let server = MockServer::start().await;
    let data = content(20, 66);
    let payload = data.clone();
    Mock::given(method("GET"))
        .and(path("/restart.bin"))
        .respond_with(move |req: &Request| {
            let range = req.headers.get("range").cloned();
            if range.is_some() {
                ResponseTemplate::new(416).insert_header("content-range", "bytes */20")
            } else {
                ResponseTemplate::new(200).set_body_bytes(payload.clone())
            }
        })
        .mount(&server)
        .await;

    let box_ = sandbox();
    let urls = urls(&[format!("{}/restart.bin", server.uri())]);
    seed_part(&box_, &urls, None, &content(100, 99));
    let dest = run_job(&downloader(), &urls, &box_, None)
        .await
        .expect("stale part recovered");

    assert_eq!(std::fs::read(&dest).expect("final file"), data);
    let requests = server.received_requests().await.expect("requests");
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[1]
            .headers
            .get("range")
            .and_then(|value| value.to_str().ok()),
        None,
        "restart request carries no Range header"
    );
}

#[tokio::test]
async fn client_errors_fail_fast() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/missing.bin"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/forbidden.bin"))
        .respond_with(ResponseTemplate::new(403))
        .mount(&server)
        .await;

    let box_ = sandbox();
    let missing = urls(&[format!("{}/missing.bin", server.uri())]);
    let err = run_job(&downloader(), &missing, &box_, None)
        .await
        .expect_err("404 is fatal");
    assert!(matches!(err, MagnetizeError::Http(_)), "got {err:?}");

    let forbidden = urls(&[format!("{}/forbidden.bin", server.uri())]);
    let err = run_job(&downloader(), &forbidden, &box_, None)
        .await
        .expect_err("403 is fatal");
    assert!(matches!(err, MagnetizeError::Http(_)), "got {err:?}");

    let requests = server.received_requests().await.expect("requests");
    assert_eq!(requests.len(), 2, "client errors must not be retried");
}

#[tokio::test]
async fn server_error_retries_then_succeeds() {
    let server = MockServer::start().await;
    let data = content(1024, 77);
    let attempts = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&attempts);
    let body = data.clone();
    Mock::given(method("GET"))
        .and(path("/flaky.bin"))
        .respond_with(move |_req: &Request| {
            if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                ResponseTemplate::new(503)
            } else {
                ResponseTemplate::new(200).set_body_bytes(body.clone())
            }
        })
        .mount(&server)
        .await;

    let box_ = sandbox();
    let urls = urls(&[format!("{}/flaky.bin", server.uri())]);
    let dest = run_job(&downloader(), &urls, &box_, None)
        .await
        .expect("retried 503 succeeds");
    assert_eq!(std::fs::read(&dest).expect("final file"), data);

    let requests = server.received_requests().await.expect("requests");
    assert_eq!(requests.len(), 2);
}

#[tokio::test]
async fn retry_budget_exhaustion_fails() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/down.bin"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;

    let dl = HttpDownloader::with_retry_delay(0, 3, Duration::from_millis(1)).expect("client");
    let box_ = sandbox();
    let urls = urls(&[format!("{}/down.bin", server.uri())]);
    let err = run_job(&dl, &urls, &box_, None)
        .await
        .expect_err("persistent 503 is fatal");
    assert!(matches!(err, MagnetizeError::Http(_)), "got {err:?}");

    let requests = server.received_requests().await.expect("requests");
    assert_eq!(requests.len(), 4, "1 initial attempt + 3 retries");
}

#[tokio::test]
async fn cancellation_then_resume_completes() {
    let server = MockServer::start().await;
    let data = content(4 * 1024 * 1024, 88);
    let last = data.len() - 1;
    let total = data.len();
    let payload = data.clone();
    Mock::given(method("GET"))
        .and(path("/big.bin"))
        .respond_with(move |req: &Request| {
            let range = req.headers.get("range").cloned();
            match range.and_then(|value| value.to_str().ok().map(str::to_owned)) {
                Some(value) => {
                    let start: usize = value
                        .trim_start_matches("bytes=")
                        .trim_end_matches('-')
                        .parse()
                        .expect("start");
                    ResponseTemplate::new(206)
                        .insert_header("content-range", format!("bytes {start}-{last}/{total}"))
                        .set_body_bytes(payload[start..].to_vec())
                }
                None => ResponseTemplate::new(200)
                    .insert_header("content-range", format!("bytes 0-{last}/{total}"))
                    .set_body_bytes(payload.clone()),
            }
        })
        .mount(&server)
        .await;

    let box_ = sandbox();
    let urls = urls(&[format!("{}/big.bin", server.uri())]);

    // Cancel shortly after the first progress event lands.
    let token = CancellationToken::new();
    let monitor_token = token.clone();
    let (tx, mut rx) = mpsc::channel(8);
    let monitor = tokio::spawn(async move {
        if rx.recv().await.is_some() {
            monitor_token.cancel();
        }
    });
    let result = downloader()
        .download_job(&urls, box_.staging(), box_.downloads(), None, token, tx)
        .await;
    monitor.abort();
    assert!(
        matches!(result, Err(MagnetizeError::Cancelled)),
        "expected cancellation, got {result:?}"
    );

    // A partial `.part` must survive on disk...
    let root = job_root(&box_, &urls, None);
    let part = root.join("0.part");
    let partial = std::fs::metadata(&part).expect("partial file kept");
    assert!(partial.len() > 0 && (partial.len() as usize) < total);

    // ...and a re-invocation resumes from it to completion.
    let dest = run_job(&downloader(), &urls, &box_, None)
        .await
        .expect("resume completes");
    assert_eq!(dest, box_.downloads().join("big.bin"));
    assert_eq!(std::fs::read(&dest).expect("final file"), data);
    assert!(!root.exists(), "staging root cleaned after finalize");
}

#[tokio::test]
async fn multi_url_bundle_disambiguates_duplicates() {
    let server = MockServer::start().await;
    let first = content(1024, 101);
    let second = content(2048, 202);
    Mock::given(method("GET"))
        .and(path("/a.bin"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-disposition", "attachment; filename=\"model.gguf\"")
                .set_body_bytes(first.clone()),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/b.bin"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-disposition", "attachment; filename=\"model.gguf\"")
                .set_body_bytes(second.clone()),
        )
        .mount(&server)
        .await;

    let box_ = sandbox();
    let urls = urls(&[
        &format!("{}/a.bin", server.uri()),
        &format!("{}/b.bin", server.uri()),
    ]);
    let dest = run_job(&downloader(), &urls, &box_, Some("bundle"))
        .await
        .expect("bundle downloads");

    assert!(dest.is_dir(), "bundle destination is a directory");
    assert_eq!(
        std::fs::read(dest.join("model.gguf")).expect("first member"),
        first
    );
    assert_eq!(
        std::fs::read(dest.join("model-1.gguf")).expect("disambiguated member"),
        second
    );
}

#[tokio::test]
async fn multi_url_progress_climbs_monotonically_without_a_total() {
    let server = MockServer::start().await;
    let first = content(8 * 1024, 211);
    let second = content(12 * 1024, 212);
    Mock::given(method("GET"))
        .and(path("/a.bin"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(first.clone()))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/b.bin"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(second.clone()))
        .mount(&server)
        .await;

    let box_ = sandbox();
    let urls = urls(&[
        &format!("{}/a.bin", server.uri()),
        &format!("{}/b.bin", server.uri()),
    ]);
    let (tx, mut rx) = mpsc::channel(256);
    downloader()
        .download_job(
            &urls,
            box_.staging(),
            box_.downloads(),
            None,
            CancellationToken::new(),
            tx,
        )
        .await
        .expect("multi-URL bundle downloads");
    // The sender is moved into `download_job`, so the channel is closed once
    // the job returns: drain every reported progress event.
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    assert!(!events.is_empty(), "progress events reported");
    let mut previous = 0;
    for event in &events {
        assert_eq!(
            event.total_bytes, None,
            "bundle members report no single-file total: {event:?}"
        );
        assert!(
            event.downloaded_bytes >= previous,
            "progress must climb monotonically across files: {events:?}"
        );
        previous = event.downloaded_bytes;
    }
    let total = (first.len() + second.len()) as u64;
    assert_eq!(events.last().expect("events").downloaded_bytes, total);
    // The first member's completion is reported exactly at the boundary.
    assert!(
        events
            .iter()
            .any(|event| event.downloaded_bytes == first.len() as u64),
        "first member boundary reported: {events:?}"
    );
}

#[tokio::test]
async fn multi_url_416_member_lands_its_boundary_tick_before_streaming() {
    let server = MockServer::start().await;
    let first = content(2 * 1024, 221);
    let second = content(4 * 1024, 222);
    // The first member is already fully staged, so every ranged request is
    // answered with `416` and its boundary tick fires without streaming.
    Mock::given(method("GET"))
        .and(path("/a.bin"))
        .respond_with(
            ResponseTemplate::new(416)
                .insert_header("content-range", format!("bytes */{}", first.len())),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/b.bin"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(second.clone()))
        .mount(&server)
        .await;

    let box_ = sandbox();
    let urls = urls(&[
        &format!("{}/a.bin", server.uri()),
        &format!("{}/b.bin", server.uri()),
    ]);
    seed_part(&box_, &urls, None, &first);
    let (tx, mut rx) = mpsc::channel(256);
    downloader()
        .download_job(
            &urls,
            box_.staging(),
            box_.downloads(),
            None,
            CancellationToken::new(),
            tx,
        )
        .await
        .expect("bundle downloads");
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    assert!(!events.is_empty(), "progress events reported");
    // The already-complete member's zero-speed boundary tick arrives first.
    let boundary = events.first().expect("first tick");
    assert_eq!(boundary.completed_files, 1);
    assert_eq!(boundary.downloaded_bytes, first.len() as u64);
    assert_eq!(boundary.speed_bps, 0);
    assert_eq!(boundary.total_bytes, None);
    // The second member streams at a live speed (its ticks count the first
    // member's bytes cumulatively), then closes with its own boundary tick.
    assert!(
        events.iter().any(|event| event.speed_bps > 0
            && event.completed_files == 1
            && event.current_file_total == Some(second.len() as u64)),
        "streaming ticks for the second member: {events:?}"
    );
    let last = events.last().expect("last tick");
    assert_eq!(last.completed_files, 2);
    assert_eq!(last.downloaded_bytes, (first.len() + second.len()) as u64);
    assert_eq!(last.speed_bps, 0);
}

#[tokio::test]
async fn invalid_output_names_rejected() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/x.bin"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(content(16, 1)))
        .mount(&server)
        .await;

    let box_ = sandbox();
    let urls = urls(&[format!("{}/x.bin", server.uri())]);
    for name in [
        "../evil",
        "a/b",
        "a\\b",
        ".",
        "..",
        "",
        "   ",
        "ctrl\u{1}\u{7}",
    ] {
        let err = run_job(&downloader(), &urls, &box_, Some(name))
            .await
            .expect_err("invalid name rejected");
        assert!(
            matches!(err, MagnetizeError::InvalidInput(_)),
            "name {name:?} gave {err:?}"
        );
    }
    let requests = server.received_requests().await.expect("requests");
    assert!(requests.is_empty(), "no request before validation");
}

#[tokio::test]
async fn invalid_urls_rejected() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/x.bin"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(content(16, 1)))
        .mount(&server)
        .await;

    let box_ = sandbox();
    for raw in [
        Vec::<String>::new(),
        urls(&["ftp://example.com/file.bin"]),
        urls(&["not a url"]),
        urls(&[format!("{}/x.bin", server.uri()), "gopher://x/y".to_owned()]),
    ] {
        let err = run_job(&downloader(), &raw, &box_, None)
            .await
            .expect_err("invalid url rejected");
        assert!(
            matches!(err, MagnetizeError::InvalidInput(_)),
            "urls {raw:?} gave {err:?}"
        );
    }
    let requests = server.received_requests().await.expect("requests");
    assert!(requests.is_empty(), "no request before validation");
}

#[tokio::test]
async fn insufficient_disk_space_guard() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/small.bin"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(content(64, 2)))
        .mount(&server)
        .await;

    // ~47 TB floor: larger than any plausible filesystem free space.
    let dl = HttpDownloader::with_retry_delay(50_000_000, 3, Duration::from_millis(1))
        .expect("http client");
    let box_ = sandbox();
    let urls = urls(&[format!("{}/small.bin", server.uri())]);
    let err = run_job(&dl, &urls, &box_, None)
        .await
        .expect_err("disk guard trips");
    match err {
        MagnetizeError::InsufficientDiskSpace {
            required_bytes,
            available_bytes,
        } => {
            assert!(required_bytes >= 50_000_000 * 1_048_576);
            assert!(available_bytes < required_bytes);
        }
        other => panic!("expected disk-space error, got {other:?}"),
    }
}

#[tokio::test]
async fn destination_collision_never_clobbers() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/model.gguf"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-disposition", "attachment; filename=\"model.gguf\"")
                .set_body_bytes(content(256, 7)),
        )
        .mount(&server)
        .await;

    let box_ = sandbox();
    let sentinel = content(16, 42);
    std::fs::write(box_.downloads().join("model.gguf"), &sentinel).expect("sentinel");

    let urls = urls(&[format!("{}/model.gguf", server.uri())]);
    let err = run_job(&downloader(), &urls, &box_, None)
        .await
        .expect_err("collision rejected");
    assert!(matches!(err, MagnetizeError::Io { .. }), "got {err:?}");
    assert_eq!(
        std::fs::read(box_.downloads().join("model.gguf")).expect("sentinel intact"),
        sentinel,
        "existing destination must not be overwritten"
    );
}

#[tokio::test]
async fn available_space_walks_up_ancestors() {
    let box_ = sandbox();
    let missing = box_.staging().join("nested").join("deep");
    assert!(!missing.exists());

    let space = downloader()
        .available_space(&missing)
        .expect("fs4 statvfs with NotFound walk-up");
    assert!(space.total_bytes > 0);
    assert!(space.available_bytes > 0);
    assert!(space.available_bytes <= space.total_bytes);
}

#[tokio::test]
async fn partial_content_mismatched_range_restarts_once() {
    let server = MockServer::start().await;
    let data = content(1024, 121);
    let last = data.len() - 1;
    let payload = data.clone();
    // First (ranged) request answers `206` claiming the range starts at 0
    // while the .part sits at 100 bytes; the restart must re-request
    // without Range and receive the full 200 body.
    Mock::given(method("GET"))
        .and(path("/mismatch.bin"))
        .respond_with(move |req: &Request| {
            if req.headers.get("range").is_some() {
                ResponseTemplate::new(206)
                    .insert_header("content-range", format!("bytes 0-{last}/{}", payload.len()))
                    .set_body_bytes(payload[..100].to_vec())
            } else {
                ResponseTemplate::new(200).set_body_bytes(payload.clone())
            }
        })
        .mount(&server)
        .await;

    let box_ = sandbox();
    let urls = urls(&[format!("{}/mismatch.bin", server.uri())]);
    seed_part(&box_, &urls, None, &content(100, 7));
    let dest = run_job(&downloader(), &urls, &box_, None)
        .await
        .expect("mismatched range restarts once");

    assert_eq!(dest, box_.downloads().join("mismatch.bin"));
    assert_eq!(std::fs::read(&dest).expect("final file"), data);
    let requests = server.received_requests().await.expect("requests");
    assert_eq!(requests.len(), 2, "one restart request");
    assert_eq!(
        requests[1]
            .headers
            .get("range")
            .and_then(|value| value.to_str().ok()),
        None,
        "restart re-requests from zero without Range"
    );
}

#[tokio::test]
async fn partial_content_missing_range_exhausts_restart_budget() {
    let server = MockServer::start().await;
    // A 206 with no Content-Range at all is untrustworthy both times: the
    // first burns the restart budget, the second is fatal.
    Mock::given(method("GET"))
        .and(path("/crless.bin"))
        .respond_with(ResponseTemplate::new(206).set_body_bytes(content(64, 131)))
        .mount(&server)
        .await;

    let box_ = sandbox();
    let urls = urls(&[format!("{}/crless.bin", server.uri())]);
    seed_part(&box_, &urls, None, &content(100, 9));
    let err = run_job(&downloader(), &urls, &box_, None)
        .await
        .expect_err("headerless 206 is fatal after restart");
    assert!(matches!(err, MagnetizeError::Http(_)), "got {err:?}");

    let requests = server.received_requests().await.expect("requests");
    assert_eq!(requests.len(), 2, "restart attempted exactly once");
}

#[tokio::test]
async fn range_416_exhausted_restart_budget_fails() {
    let server = MockServer::start().await;
    // Persistent 416: the stale .part triggers one restart, and the
    // range-less follow-up 416 (offset 0, total 20) can neither complete
    // nor restart again.
    Mock::given(method("GET"))
        .and(path("/stuck416.bin"))
        .respond_with(ResponseTemplate::new(416).insert_header("content-range", "bytes */20"))
        .mount(&server)
        .await;

    let box_ = sandbox();
    let urls = urls(&[format!("{}/stuck416.bin", server.uri())]);
    seed_part(&box_, &urls, None, &content(100, 13));
    let err = run_job(&downloader(), &urls, &box_, None)
        .await
        .expect_err("persistent 416 is fatal");
    assert!(matches!(err, MagnetizeError::Http(_)), "got {err:?}");

    let requests = server.received_requests().await.expect("requests");
    assert_eq!(requests.len(), 2, "restart attempted exactly once");
}

#[tokio::test]
async fn redirect_retry_re_requests_original_url() {
    let server = MockServer::start().await;
    let data = content(512, 141);
    let body = data.clone();
    // Signed-CDN simulation: the redirect target 503s once; the retry must
    // re-request the *original* URL and follow the (refreshed) redirect.
    Mock::given(method("GET"))
        .and(path("/resolve/model.gguf"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", "/cdn/signed"))
        .mount(&server)
        .await;
    let attempts = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&attempts);
    Mock::given(method("GET"))
        .and(path("/cdn/signed"))
        .respond_with(move |_req: &Request| {
            if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                ResponseTemplate::new(503)
            } else {
                ResponseTemplate::new(200).set_body_bytes(body.clone())
            }
        })
        .mount(&server)
        .await;

    let box_ = sandbox();
    let urls = urls(&[format!("{}/resolve/model.gguf?download=true", server.uri())]);
    let dest = run_job(&downloader(), &urls, &box_, None)
        .await
        .expect("retry follows the refreshed redirect");
    assert_eq!(std::fs::read(&dest).expect("final file"), data);

    let requests = server.received_requests().await.expect("requests");
    let paths: Vec<String> = requests
        .iter()
        .map(|req| req.url.path().to_owned())
        .collect();
    assert_eq!(
        paths,
        vec![
            "/resolve/model.gguf",
            "/cdn/signed",
            "/resolve/model.gguf",
            "/cdn/signed",
        ],
        "retry must re-request the original URL, not the CDN target"
    );
}

#[tokio::test]
async fn timeout_and_rate_limit_retry_with_backoff() {
    let server = MockServer::start().await;
    let data = content(256, 151);
    let body = data.clone();
    let attempts = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&attempts);
    Mock::given(method("GET"))
        .and(path("/slow.bin"))
        .respond_with(
            move |_req: &Request| match counter.fetch_add(1, Ordering::SeqCst) {
                0 => ResponseTemplate::new(408),
                1 => ResponseTemplate::new(429),
                _ => ResponseTemplate::new(200).set_body_bytes(body.clone()),
            },
        )
        .mount(&server)
        .await;

    let box_ = sandbox();
    let urls = urls(&[format!("{}/slow.bin", server.uri())]);
    let dest = run_job(&downloader(), &urls, &box_, None)
        .await
        .expect("408/429 retried to success");
    assert_eq!(std::fs::read(&dest).expect("final file"), data);

    let requests = server.received_requests().await.expect("requests");
    assert_eq!(requests.len(), 3, "408, 429, then 200");
}

#[tokio::test]
async fn cancellation_during_backoff_sleep() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/backoff503.bin"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;

    // 60 s backoff base delay: the retry sleep can only be escaped via
    // cancellation.
    let dl = HttpDownloader::with_retry_delay(0, 3, Duration::from_secs(60)).expect("client");
    let box_ = sandbox();
    let urls = urls(&[format!("{}/backoff503.bin", server.uri())]);
    let token = CancellationToken::new();
    let cancel_token = token.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        cancel_token.cancel();
    });
    let (tx, _rx) = mpsc::channel(8);
    let result = dl
        .download_job(&urls, box_.staging(), box_.downloads(), None, token, tx)
        .await;
    assert!(
        matches!(result, Err(MagnetizeError::Cancelled)),
        "expected cancellation during backoff, got {result:?}"
    );

    let requests = server.received_requests().await.expect("requests");
    assert_eq!(requests.len(), 1, "cancelled while sleeping, never retried");
}

#[tokio::test]
async fn pre_cancelled_token_fails_before_any_request() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/never.bin"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(content(32, 161)))
        .mount(&server)
        .await;

    let box_ = sandbox();
    let urls = urls(&[format!("{}/never.bin", server.uri())]);
    let token = CancellationToken::new();
    token.cancel();
    let (tx, _rx) = mpsc::channel(8);
    let result = downloader()
        .download_job(&urls, box_.staging(), box_.downloads(), None, token, tx)
        .await;
    assert!(
        matches!(result, Err(MagnetizeError::Cancelled)),
        "expected cancellation, got {result:?}"
    );

    let requests = server.received_requests().await.expect("requests");
    assert!(requests.is_empty(), "no request before cancellation check");
}

#[tokio::test]
async fn full_and_dropped_progress_receivers_never_stall() {
    let server = MockServer::start().await;
    let data = content(64 * 1024, 171);
    Mock::given(method("GET"))
        .and(path("/progress.bin"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(data.clone()))
        .mount(&server)
        .await;

    let box_ = sandbox();
    let urls = urls(&[format!("{}/progress.bin", server.uri())]);

    // Channel(1) that is never drained: every try_send past the first must
    // be ignored without blocking or failing the download.
    let (tx, rx) = mpsc::channel(1);
    let dest = downloader()
        .download_job(
            &urls,
            box_.staging(),
            box_.downloads(),
            None,
            CancellationToken::new(),
            tx,
        )
        .await
        .expect("saturated receiver does not stall");
    assert_eq!(std::fs::read(&dest).expect("final file"), data);
    drop(rx);

    // Receiver dropped outright: send errors are ignored too.
    let (tx, rx) = mpsc::channel(1);
    drop(rx);
    let dest = downloader()
        .download_job(
            &urls,
            box_.staging(),
            box_.downloads(),
            Some("second.bin"),
            CancellationToken::new(),
            tx,
        )
        .await
        .expect("dropped receiver does not fail");
    assert_eq!(dest, box_.downloads().join("second.bin"));
}

#[tokio::test]
async fn content_disposition_traversal_stripped_or_falls_back() {
    let server = MockServer::start().await;
    let escape = content(128, 181);
    let dots = content(128, 191);
    Mock::given(method("GET"))
        .and(path("/upload.bin"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header(
                    "content-disposition",
                    "attachment; filename=\"../../escape.bin\"",
                )
                .set_body_bytes(escape.clone()),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/dots.bin"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-disposition", "attachment; filename=\"..\"")
                .set_body_bytes(dots.clone()),
        )
        .mount(&server)
        .await;

    let box_ = sandbox();

    // Traversal prefix is stripped down to the safe final component.
    let upload = urls(&[format!("{}/upload.bin", server.uri())]);
    let dest = run_job(&downloader(), &upload, &box_, None)
        .await
        .expect("traversal stripped");
    assert_eq!(dest, box_.downloads().join("escape.bin"));
    assert_eq!(std::fs::read(&dest).expect("final file"), escape);

    // A pure `..` survives no sanitization: fall through to the URL basename.
    let dots_urls = urls(&[format!("{}/dots.bin", server.uri())]);
    let dest = run_job(&downloader(), &dots_urls, &box_, None)
        .await
        .expect("unsafe disposition rejected");
    assert_eq!(dest, box_.downloads().join("dots.bin"));
    assert_eq!(std::fs::read(&dest).expect("final file"), dots);
}

#[tokio::test]
async fn empty_extended_disposition_falls_back_to_plain() {
    let server = MockServer::start().await;
    let data = content(64, 202);
    Mock::given(method("GET"))
        .and(path("/fallback.bin"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header(
                    "content-disposition",
                    "attachment; filename=\"good.gguf\"; filename*=UTF-8''",
                )
                .set_body_bytes(data.clone()),
        )
        .mount(&server)
        .await;

    let box_ = sandbox();
    let urls = urls(&[format!("{}/fallback.bin", server.uri())]);
    let dest = run_job(&downloader(), &urls, &box_, None)
        .await
        .expect("plain filename used");
    assert_eq!(dest, box_.downloads().join("good.gguf"));
    assert_eq!(std::fs::read(&dest).expect("final file"), data);
}

#[tokio::test]
async fn bundles_without_output_name_use_url_derived_names() {
    // Exercises `HttpDownloader::new` (default backoff base delay).
    let dl = HttpDownloader::new(0, 3).expect("http client");
    let server = MockServer::start().await;
    let first = content(256, 211);
    let second = content(512, 223);
    let root = content(64, 233);
    Mock::given(method("GET"))
        .and(path("/a.bin"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(first.clone()))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/b.bin"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(second.clone()))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(root.clone()))
        .mount(&server)
        .await;

    let box_ = sandbox();

    // No output name: the bundle takes the first URL's basename.
    let named = urls(&[
        &format!("{}/a.bin", server.uri()),
        &format!("{}/b.bin", server.uri()),
    ]);
    let dest = dl
        .download_job(
            &named,
            box_.staging(),
            box_.downloads(),
            None,
            CancellationToken::new(),
            mpsc::channel(8).0,
        )
        .await
        .expect("named bundle downloads");
    assert!(dest.is_dir());
    assert_eq!(dest, box_.downloads().join("a.bin"));
    assert_eq!(std::fs::read(dest.join("a.bin")).expect("member 1"), first);
    assert_eq!(std::fs::read(dest.join("b.bin")).expect("member 2"), second);

    // A basename-less first URL (bare host root) falls back to the
    // hash-prefixed `job-<sha>` bundle name and `file_<i>` member names.
    let anonymous = urls(&[
        &format!("{}/", server.uri()),
        &format!("{}/b.bin", server.uri()),
    ]);
    let dest = dl
        .download_job(
            &anonymous,
            box_.staging(),
            box_.downloads(),
            None,
            CancellationToken::new(),
            mpsc::channel(8).0,
        )
        .await
        .expect("anonymous bundle downloads");
    assert!(dest.is_dir());
    let dir_name = dest.file_name().expect("directory name").to_string_lossy();
    assert!(
        dir_name.starts_with("job-"),
        "expected job- prefixed bundle, got {dir_name}"
    );
    assert_eq!(
        std::fs::read(dest.join("file_0.bin")).expect("member 1"),
        root
    );
    assert_eq!(std::fs::read(dest.join("b.bin")).expect("member 2"), second);
}

#[tokio::test]
async fn stale_bundle_staging_directory_is_purged() {
    let server = MockServer::start().await;
    let first = content(128, 241);
    let second = content(256, 251);
    Mock::given(method("GET"))
        .and(path("/a.bin"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(first.clone()))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/b.bin"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(second.clone()))
        .mount(&server)
        .await;

    // A previously failed run left `.bundle.staging` behind; a plain
    // `create_dir` would die with AlreadyExists, so finalize must purge it.
    let box_ = sandbox();
    let job = urls(&[
        &format!("{}/a.bin", server.uri()),
        &format!("{}/b.bin", server.uri()),
    ]);
    let root = job_root(&box_, &job, Some("bundle"));
    let stale = root.join(".bundle.staging");
    std::fs::create_dir_all(&stale).expect("job root");
    std::fs::write(stale.join("leftover"), b"stale").expect("stale file");

    let dest = run_job(&downloader(), &job, &box_, Some("bundle"))
        .await
        .expect("stale staging purged");
    assert!(dest.is_dir());
    assert_eq!(std::fs::read(dest.join("a.bin")).expect("member 1"), first);
    assert_eq!(std::fs::read(dest.join("b.bin")).expect("member 2"), second);
    assert!(!root.exists(), "job root cleaned up");
}

#[test]
fn available_space_probes_cwd_for_root_relative_paths() {
    // Popping the head of `/xyz` leaves an empty candidate; the walker must
    // probe "." instead of failing statvfs("") with ENOENT.
    let missing = Path::new("/magnetize-qa-nonexistent-dir");
    assert!(!missing.exists());
    let space = downloader()
        .available_space(missing)
        .expect("empty candidate falls back to cwd");
    assert!(space.total_bytes > 0);
    assert!(space.available_bytes <= space.total_bytes);
}

#[test]
fn available_space_errors_on_unpoppable_empty_path() {
    // The empty path has no components left to pop, so the walk-up must
    // surface the original ENOENT as a typed filesystem error.
    let err = downloader()
        .available_space(Path::new(""))
        .expect_err("no ancestor to probe");
    assert!(matches!(err, MagnetizeError::Io { .. }), "got {err:?}");
}

#[tokio::test]
async fn cleanup_staging_removes_only_the_jobs_root_and_is_idempotent() {
    let server = MockServer::start().await;
    let data = content(4 * 1024 * 1024, 91);
    let last = data.len() - 1;
    Mock::given(method("GET"))
        .and(path("/big.bin"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-range", format!("bytes 0-{last}/{}", data.len()))
                .set_body_bytes(data),
        )
        .mount(&server)
        .await;

    let box_ = sandbox();
    let target = urls(&[format!("{}/big.bin", server.uri())]);

    // Cancel right after the first progress event lands: `0.part` must
    // survive in staging so a resume can continue from the byte offset.
    let token = CancellationToken::new();
    let monitor_token = token.clone();
    let (tx, mut rx) = mpsc::channel(8);
    let monitor = tokio::spawn(async move {
        if rx.recv().await.is_some() {
            monitor_token.cancel();
        }
    });
    let result = downloader()
        .download_job(&target, box_.staging(), box_.downloads(), None, token, tx)
        .await;
    monitor.abort();
    assert!(
        matches!(result, Err(MagnetizeError::Cancelled)),
        "expected cancellation, got {result:?}"
    );
    let root = job_root(&box_, &target, None);
    assert!(
        root.join("0.part").exists(),
        "cancelled part kept in staging"
    );

    // A sibling job's staging root must be left completely alone.
    let sibling = urls(&[format!("{}/sibling.bin", server.uri())]);
    let sibling_root = seed_part(&box_, &sibling, None, b"sibling part");

    let dl = downloader();
    dl.cleanup_staging(&target, box_.staging(), None)
        .await
        .expect("cleanup removes the job root");
    assert!(!root.exists(), "the cancelled job's root is gone");
    assert!(
        sibling_root.join("0.part").exists(),
        "sibling job untouched"
    );

    // Idempotent: a second cleanup over an already-removed root is a no-op.
    dl.cleanup_staging(&target, box_.staging(), None)
        .await
        .expect("second cleanup is idempotent");

    // Invalid input still surfaces as a typed error.
    let err = dl
        .cleanup_staging(&[], box_.staging(), None)
        .await
        .unwrap_err();
    assert!(matches!(err, MagnetizeError::InvalidInput(_)), "{err:?}");
}

#[tokio::test]
async fn short_read_resumes_from_the_flushed_part_file() {
    let server = MockServer::start().await;
    let payload: &[u8] = b"abcdefghij";
    // Every attempt answers a clean-EOF 206 window: the first request gets a
    // 4-of-10 slice, the `Range`-carrying retry gets the remainder, so the
    // short-read hardening completes the resource instead of finalizing short.
    Mock::given(method("GET"))
        .and(path("/truncated.bin"))
        .respond_with(move |req: &Request| {
            let (range, body): (&str, &[u8]) = if req.headers.contains_key("range") {
                ("bytes 4-9/10", &payload[4..])
            } else {
                ("bytes 0-3/10", &payload[..4])
            };
            ResponseTemplate::new(206)
                .insert_header("content-range", range)
                .set_body_bytes(body.to_vec())
        })
        .mount(&server)
        .await;

    let box_ = sandbox();
    let target = urls(&[format!("{}/truncated.bin", server.uri())]);
    let dest = run_job(&downloader(), &target, &box_, None)
        .await
        .expect("short read resumed to completion");
    assert_eq!(dest, box_.downloads().join("truncated.bin"));
    assert_eq!(std::fs::read(&dest).expect("final file"), payload);
    // The retry resumed from exactly the flushed 4-byte `.part` offset.
    let requests = server.received_requests().await.expect("recorded requests");
    assert_eq!(
        requests.len(),
        2,
        "expected 2 attempts, got {}",
        requests.len()
    );
    assert_eq!(
        requests[1]
            .headers
            .get("range")
            .and_then(|raw| raw.to_str().ok()),
        Some("bytes=4-"),
        "retry must request the remainder from the flushed offset"
    );
}

#[tokio::test]
async fn exhausted_short_reads_fail_without_finalizing_a_truncated_file() {
    let server = MockServer::start().await;
    // Every attempt answers a 1-byte window starting exactly where the
    // `.part` ends, so `range_start == Some(offset)` holds on all
    // `1 + retry_attempts` requests and the budget is consumed by genuine
    // "short read" retries rather than Content-Range restart mismatches.
    Mock::given(method("GET"))
        .and(path("/short.bin"))
        .respond_with(|req: &Request| {
            let start: u64 = req
                .headers
                .get("range")
                .and_then(|raw| raw.to_str().ok())
                .and_then(|raw| raw.strip_prefix("bytes="))
                .and_then(|raw| raw.split('-').next())
                .and_then(|raw| raw.parse().ok())
                .unwrap_or(0);
            ResponseTemplate::new(206)
                .insert_header("content-range", format!("bytes {start}-{start}/10"))
                .set_body_bytes(vec![b'x'])
        })
        .mount(&server)
        .await;

    let box_ = sandbox();
    let target = urls(&[format!("{}/short.bin", server.uri())]);
    let err = run_job(&downloader(), &target, &box_, None)
        .await
        .expect_err("exhausted short reads are fatal");
    assert!(matches!(err, MagnetizeError::Http(_)), "got {err:?}");
    assert!(err.to_string().contains("short read"), "got {err:?}");
    // 1 initial attempt + `retry_attempts = 3` retries, all short reads.
    let requests = server.received_requests().await.expect("recorded requests");
    assert_eq!(
        requests.len(),
        4,
        "expected 4 attempts, got {}",
        requests.len()
    );
    // The 1-byte-per-attempt window was never finalized as the whole file.
    assert!(
        !box_.downloads().join("short.bin").exists(),
        "a truncated short read must not be finalized"
    );
}
