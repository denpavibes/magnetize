//! Integration tests for the Phase 11 RSS feed: HMAC token auth
//! ([`magnetize::rss::auth`]), the pure-Rust XML renderer
//! ([`magnetize::rss::xml`]), and the live loopback `axum` server
//! ([`magnetize::rss::server`]) driven by a real [`JobManager`].

mod common;

use std::sync::Arc;

use chrono::{TimeZone, Utc};
use common::Harness;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use magnetize::{
    config::RssConfig,
    domain::{JobPhase, JobRecord},
    rss::{auth, server, xml},
};

/// 64-byte secret used throughout; every auth case shares it so the known
/// vector below pins the derivation independently of the implementation.
const SECRET: &str = "feed-secret-0123456789abcdef0123456789abcdef0123456789abcdef";

/// Independent HMAC-SHA256 reference for `(SECRET, "magnetize:rss:v1:7")`,
/// computed outside the crate (Python `hmac` module) so a regression in the
/// message format or key handling cannot pass silently.
const KNOWN_TOKEN_USER_7: &str = "c836f8b66849acb1c597a4adecc5937c314c3f33a6934bd22cc6ed03c78190f7";

fn rss_cfg(public_url: &str) -> RssConfig {
    RssConfig {
        bind_addr: "127.0.0.1:8080".to_owned(),
        public_url: public_url.to_owned(),
        secret: SECRET.to_owned(),
        max_items: 50,
    }
}

/// Builds a fully seeded [`JobRecord`] eligible for the feed.
fn seeded(
    id: Uuid,
    name: &str,
    updated_at: chrono::DateTime<Utc>,
    total: Option<u64>,
) -> JobRecord {
    let hash = Uuid::new_v4().simple().to_string();
    JobRecord {
        id,
        name: name.to_owned(),
        urls: vec![format!("https://a.test/{name}")],
        phase: JobPhase::Seeding,
        downloaded_bytes: 42,
        total_bytes: total,
        info_hash: Some(hash.clone()),
        torrent_path: None,
        magnet_link: Some(format!(
            "magnet:?xt=urn:btih:{hash}&dn={name}&x.pe=203.0.113.9:51413"
        )),
        error: None,
        created_at: updated_at,
        updated_at,
    }
}

fn at(year: i32, month: u32, day: u32) -> chrono::DateTime<Utc> {
    Utc.with_ymd_and_hms(year, month, day, 3, 4, 5).unwrap()
}

// ---------------------------------------------------------------- auth ----

#[test]
fn derive_token_matches_independent_known_vector() {
    let token = auth::derive_token(SECRET, 7).expect("derivation");
    assert_eq!(token, KNOWN_TOKEN_USER_7);
}

#[test]
fn derive_token_is_deterministic_lowercase_hex64() {
    let a = auth::derive_token(SECRET, 123456789).expect("derivation");
    let b = auth::derive_token(SECRET, 123456789).expect("derivation");
    assert_eq!(a, b);
    assert_eq!(a.len(), 64);
    assert!(
        a.chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    );
    // A different user under the same secret must diverge.
    assert_ne!(
        a,
        auth::derive_token(SECRET, 987654321).expect("derivation")
    );
}

#[test]
fn generate_secret_yields_unique_lowercase_hex64_secrets() {
    let first = auth::generate_secret().expect("secret");
    let second = auth::generate_secret().expect("secret");
    assert_eq!(first.len(), 64);
    assert!(
        first
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    );
    // Two 256-bit CSPRNG draws must never collide in practice.
    assert_ne!(first, second);
    // A generated secret satisfies the `[rss]` validation rules as-is.
    let cfg = RssConfig {
        secret: first,
        ..rss_cfg("https://rss.test")
    };
    cfg.validate().expect("generated secret validates");
}

#[test]
fn feed_url_preserves_subpath_and_trims_trailing_slash() {
    let token = auth::derive_token(SECRET, 7).expect("derivation");
    let cfg = rss_cfg("https://rss.example.com/magnetize");
    assert_eq!(
        auth::feed_url(&cfg, 7).expect("url"),
        format!("https://rss.example.com/magnetize/feed/{token}")
    );
    // Trailing slashes on the configured base must not double up.
    let cfg_slash = rss_cfg("https://rss.example.com/magnetize/");
    assert_eq!(
        auth::feed_url(&cfg_slash, 7).expect("url"),
        format!("https://rss.example.com/magnetize/feed/{token}")
    );
}

#[test]
fn verify_token_accepts_every_allowed_user() {
    let allowed = [7_i64, 123456789, 987654321];
    for user in allowed {
        let token = auth::derive_token(SECRET, user).expect("derivation");
        assert!(auth::verify_token(SECRET, &allowed, &token), "user {user}");
    }
}

#[test]
fn verify_token_rejects_malformed_and_foreign_tokens() {
    let allowed = [7_i64, 123456789];
    let own = auth::derive_token(SECRET, 7).expect("derivation");
    let foreign_user = auth::derive_token(SECRET, 42).expect("derivation");
    let foreign_secret =
        auth::derive_token("other-secret-0123456789abcdef0123456789abcdef", 7).expect("derivation");
    let upper = own.to_uppercase();
    let mut non_hex = own.clone();
    non_hex.replace_range(0..1, "g");
    let zero_64 = "0".repeat(64);
    let sixty_five = own.clone() + "0";
    let short = own[..63].to_owned();
    // 64 *bytes* of multi-byte UTF-8 whose char boundaries cross even
    // offsets: a byte-indexed `&str` slice into these would panic.
    let multibyte_even = format!("€{}", "a".repeat(61)); // € = 3 bytes
    let multibyte_odd = format!("aé{}", "a".repeat(61)); // é = 2 bytes
    let cases = [
        "",
        "0",
        short.as_str(),          // 63 chars
        sixty_five.as_str(),     // 65 chars
        upper.as_str(),          // uppercase hex rejected
        non_hex.as_str(),        // non-hex character
        foreign_user.as_str(),   // valid token, unlisted user
        foreign_secret.as_str(), // valid token, wrong secret
        zero_64.as_str(),        // typical attacker guess
        multibyte_even.as_str(), // 64 bytes, panicking str slice
        multibyte_odd.as_str(),  // 64 bytes, odd boundary offset
    ];
    for candidate in cases {
        assert!(
            !auth::verify_token(SECRET, &allowed, candidate),
            "expected rejection for {candidate:?}"
        );
    }
    // Sanity: the untouched token still passes the same allow list.
    assert!(auth::verify_token(SECRET, &allowed, &own));
    // An empty allow list accepts nothing, even a well-formed token.
    assert!(!auth::verify_token(SECRET, &[], &own));
}

// ----------------------------------------------------------------- xml ----

#[test]
fn escape_xml_covers_all_five_entities() {
    assert_eq!(
        xml::escape_xml("a & b < c > d \" e ' f"),
        "a &amp; b &lt; c &gt; d &quot; e &apos; f"
    );
    assert_eq!(xml::escape_xml("plain"), "plain");
}

#[test]
fn render_feed_filters_to_seeded_jobs_with_hash_and_magnet() {
    let jobs = vec![
        seeded(Uuid::new_v4(), "good", at(2026, 1, 3), Some(100)),
        {
            let mut job = seeded(Uuid::new_v4(), "no-magnet", at(2026, 1, 4), None);
            job.magnet_link = None;
            job
        },
        {
            let mut job = seeded(Uuid::new_v4(), "no-hash", at(2026, 1, 5), None);
            job.info_hash = None;
            job
        },
        {
            let mut job = seeded(Uuid::new_v4(), "still-downloading", at(2026, 1, 6), None);
            job.phase = JobPhase::Downloading;
            job
        },
    ];
    let feed = xml::render_feed("https://rss.example.com", &jobs, 50);
    assert!(feed.contains("<title>good</title>"));
    assert!(!feed.contains("no-magnet"));
    assert!(!feed.contains("no-hash"));
    assert!(!feed.contains("still-downloading"));
}

#[test]
fn render_feed_sorts_newest_first_with_id_tiebreak() {
    let older = Uuid::new_v4();
    let newer = Uuid::new_v4();
    let jobs = vec![
        seeded(older, "older", at(2026, 1, 1), Some(1)),
        seeded(newer, "newer", at(2026, 3, 1), Some(2)),
    ];
    let feed = xml::render_feed("https://rss.example.com", &jobs, 50);
    let older_pos = feed.find("<title>older</title>").expect("older");
    let newer_pos = feed.find("<title>newer</title>").expect("newer");
    assert!(newer_pos < older_pos, "newest item comes first");

    // Equal `updated_at`: the smaller `id` wins the tie-break (ascending).
    let (first_id, second_id) = if older < newer {
        (older, newer)
    } else {
        (newer, older)
    };
    let tied = vec![
        seeded(second_id, "second", at(2026, 1, 1), None),
        seeded(first_id, "first", at(2026, 1, 1), None),
    ];
    let feed = xml::render_feed("https://rss.example.com", &tied, 50);
    let first_pos = feed.find("<title>first</title>").expect("first");
    let second_pos = feed.find("<title>second</title>").expect("second");
    assert!(first_pos < second_pos, "lower id breaks the tie");
}

#[test]
fn render_feed_truncates_to_max_items() {
    let jobs: Vec<JobRecord> = (0..10)
        .map(|i| {
            seeded(
                Uuid::new_v4(),
                &format!("job-{i}"),
                at(2026, 1, 1 + i),
                None,
            )
        })
        .collect();
    let feed = xml::render_feed("https://rss.example.com", &jobs, 3);
    assert_eq!(feed.matches("<item>").count(), 3);
    // Newest-first truncation keeps the three most recent jobs only.
    assert!(feed.contains("<title>job-9</title>"));
    assert!(feed.contains("<title>job-8</title>"));
    assert!(feed.contains("<title>job-7</title>"));
    assert!(!feed.contains("<title>job-6</title>"));
}

#[test]
fn render_feed_item_shape_and_escaping() {
    let job = seeded(
        Uuid::new_v4(),
        "Tom & Jerry <HD>",
        at(2026, 1, 2),
        Some(999_999),
    );
    let hash = job.info_hash.clone().expect("hash");
    let magnet = job.magnet_link.clone().expect("magnet");
    let feed = xml::render_feed("https://base.example.com/", &[job], 50);

    assert!(feed.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n"));
    assert!(feed.contains("<rss version=\"2.0\"><channel>"));
    assert!(feed.ends_with("</channel></rss>"));
    // Channel link carries the public URL verbatim (already escaped-safe).
    assert!(feed.contains("<link>https://base.example.com/</link>"));
    // Item title and magnet link escape all five entities; the renderer
    // escapes the whole magnet URI (including the `dn` name), so mirror it
    // with the same escape function.
    assert!(feed.contains("<title>Tom &amp; Jerry &lt;HD&gt;</title>"));
    let escaped_magnet = xml::escape_xml(&magnet);
    assert!(feed.contains(&format!("<link>{escaped_magnet}</link>")));
    assert!(feed.contains(&format!("<guid isPermaLink=\"false\">{hash}</guid>")));
    // RFC 2822 pubDate for 2026-01-02 03:04:05 UTC (chrono writes single-
    // digit days unpadded, which RFC 2822 permits).
    assert!(feed.contains("<pubDate>Fri, 2 Jan 2026 03:04:05 +0000</pubDate>"));
    // Enclosure carries the escaped magnet, the total size, and the type.
    assert!(feed.contains(&format!(
        "<enclosure url=\"{escaped_magnet}\" length=\"999999\" type=\"application/x-bittorrent\" />"
    )));

    // Size falls back to `downloaded_bytes` when `total_bytes` is unknown.
    let mut no_total = seeded(Uuid::new_v4(), "fallback", at(2026, 1, 2), None);
    no_total.downloaded_bytes = 777;
    let feed = xml::render_feed("https://base.example.com", &[no_total], 50);
    assert!(feed.contains("length=\"777\""));
}

#[test]
fn render_feed_empty_channel_has_no_items() {
    let feed = xml::render_feed("https://rss.example.com", &[], 50);
    assert!(feed.contains("<title>Magnetize Feed</title>"));
    assert!(!feed.contains("<item>"));
    assert!(feed.ends_with("</channel></rss>"));
}

// -------------------------------------------------------------- server ----

/// Assembles a live feed server on an ephemeral loopback port: a [`Harness`]
/// whose in-memory store is pre-seeded with one seeded job (recovered into
/// the manager's table), an `axum` router with `user_7`/`user_9` whitelisted,
/// and `server::serve` driven by a cancellation token.
struct FeedServer {
    base: String,
    shutdown: CancellationToken,
    handle: tokio::task::JoinHandle<()>,
    job_name: String,
    job_hash: String,
}

impl FeedServer {
    async fn start() -> Self {
        let harness = Harness::build(vec![], 1);
        let job = seeded(Uuid::new_v4(), "feed-payload", at(2026, 1, 2), Some(1234));
        harness.store.jobs.lock().unwrap().push(job.clone());
        harness.manager.recover().await.expect("recover");

        let cfg = rss_cfg("http://127.0.0.1:8080");
        let app = server::router(Arc::new(harness.manager.clone()), cfg, vec![7, 9]);
        let listener = server::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("local addr").port();
        let shutdown = CancellationToken::new();
        let handle = {
            let shutdown = shutdown.clone();
            tokio::spawn(async move {
                server::serve(listener, app, shutdown).await.expect("serve");
            })
        };
        Self {
            base: format!("http://127.0.0.1:{port}"),
            shutdown,
            handle,
            job_name: job.name,
            job_hash: job.info_hash.expect("hash"),
        }
    }

    fn url(&self, token: &str) -> String {
        format!("{}/feed/{token}", self.base)
    }

    async fn stop(self) {
        self.shutdown.cancel();
        self.handle.await.expect("serve task joins");
    }
}

#[tokio::test]
async fn valid_token_serves_feed_with_strict_headers() {
    let srv = FeedServer::start().await;
    let token = auth::derive_token(SECRET, 7).expect("derivation");
    let resp = reqwest::get(srv.url(&token)).await.expect("request");

    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    assert_eq!(
        resp.headers()["content-type"],
        "application/rss+xml; charset=utf-8"
    );
    assert_eq!(resp.headers()["cache-control"], "no-store");
    assert_eq!(resp.headers()["x-content-type-options"], "nosniff");

    let body = resp.text().await.expect("body");
    assert!(body.contains("<rss version=\"2.0\">"));
    assert!(body.contains(&format!("<title>{}</title>", srv.job_name)));
    assert!(body.contains(&format!(
        "<guid isPermaLink=\"false\">{}</guid>",
        srv.job_hash
    )));
    assert!(body.contains("length=\"1234\""));
    srv.stop().await;
}

#[tokio::test]
async fn second_allowed_user_token_also_serves() {
    let srv = FeedServer::start().await;
    let token = auth::derive_token(SECRET, 9).expect("derivation");
    let resp = reqwest::get(srv.url(&token)).await.expect("request");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let body = resp.text().await.expect("body");
    assert!(body.contains(&format!("<title>{}</title>", srv.job_name)));
    srv.stop().await;
}

#[tokio::test]
async fn bad_token_is_byte_identical_404_to_unknown_route() {
    let srv = FeedServer::start().await;
    let bad = auth::derive_token(SECRET, 42).expect("derivation"); // well-formed, unlisted
    let bad_resp = reqwest::get(srv.url(&bad)).await.expect("request");
    assert_eq!(bad_resp.status(), reqwest::StatusCode::NOT_FOUND);
    // Header-identical check must run before `text()` consumes the response.
    let bad_content_type = bad_resp.headers().get("content-type").cloned();
    let bad_body = bad_resp.text().await.expect("body");
    assert!(bad_body.is_empty(), "no auth hints leak in the 404 body");

    let unknown = reqwest::get(format!("{}/nope/{}", srv.base, bad))
        .await
        .expect("request");
    assert_eq!(unknown.status(), reqwest::StatusCode::NOT_FOUND);
    let unknown_content_type = unknown.headers().get("content-type").cloned();
    let unknown_body = unknown.text().await.expect("body");
    assert_eq!(bad_body, unknown_body, "404s are byte-identical");
    // And header-identical: neither carries an injected content-type.
    assert!(
        bad_content_type.is_none(),
        "bad-token 404 must not inject a content-type"
    );
    assert!(
        unknown_content_type.is_none(),
        "unknown-route 404 must not inject a content-type"
    );
    assert_eq!(bad_content_type, unknown_content_type);

    // Malformed tokens (uppercase, short) 404 the same way.
    let upper = bad.to_uppercase();
    let upper_resp = reqwest::get(srv.url(&upper)).await.expect("request");
    assert_eq!(upper_resp.status(), reqwest::StatusCode::NOT_FOUND);

    // A percent-encoded 64-byte multi-byte token must 404 cleanly (no
    // handler panic from byte-indexed str slicing).
    let multibyte = format!("%E2%82%AC{}", "a".repeat(61)); // 3 + 61 bytes
    let mb_resp = reqwest::get(format!("{}/feed/{multibyte}", srv.base))
        .await
        .expect("request");
    assert_eq!(mb_resp.status(), reqwest::StatusCode::NOT_FOUND);
    let mb_body = mb_resp.text().await.expect("body");
    assert!(
        mb_body.is_empty(),
        "multi-byte token 404s with an empty body"
    );
    srv.stop().await;
}

#[tokio::test]
async fn valid_token_serves_empty_channel_when_no_seeded_jobs() {
    // A router over a manager with an empty table still answers 200 with an
    // empty channel for a valid token — the feed renders live state.
    let harness = Harness::build(vec![], 1);
    let cfg = rss_cfg("http://127.0.0.1:8080");
    let app = server::router(Arc::new(harness.manager.clone()), cfg, vec![7]);
    let listener = server::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("local addr").port();
    let shutdown = CancellationToken::new();
    let handle = {
        let shutdown = shutdown.clone();
        tokio::spawn(async move {
            server::serve(listener, app, shutdown).await.expect("serve");
        })
    };

    let token = auth::derive_token(SECRET, 7).expect("derivation");
    let resp = reqwest::get(format!("http://127.0.0.1:{port}/feed/{token}"))
        .await
        .expect("request");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let body = resp.text().await.expect("body");
    assert!(body.contains("<title>Magnetize Feed</title>"));
    assert!(!body.contains("<item>"));

    shutdown.cancel();
    handle.await.expect("serve task joins");
}
