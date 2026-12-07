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
    let last = events.last().expect("at least one event");
    assert_eq!(last.downloaded_bytes, data.len() as u64);
    assert_eq!(last.total_bytes, Some(data.len() as u64));
    assert!(last.speed_bps > 0, "speed must be reported");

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
            "HTTP/1.1 206 Partial Content\r\ncontent-range: bytes 512-{last}\r\ncontent-length: {tail_len}\r\n\r\n"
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
