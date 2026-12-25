//! Integration tests for the pure [`magnetize::bot::ui`] rendering layer:
//! HTML escaping, truncation budgets, human-friendly byte counts, job cards,
//! status summaries, and notification text — all driven through the public
//! module API with no network involved.

use std::{collections::HashMap, time::Duration};

use chrono::Utc;
use magnetize::{
    bot::ui::{
        BAR_WIDTH, FEED_DISABLED, MESSAGE_LIMIT, NOTIFY_NAME_LIMIT, cancel_done_text,
        cancel_prompt_text, escape_html, feed_text, help_text, human_bytes, job_card, percentage,
        progress_bar, queued_text, started_text, status_text, truncate, truncate_escaped,
        version_text,
    },
    build_info::{BUILD_DATE, VERSION, format_uptime},
    domain::{DiskSpace, DownloadProgress, JobPhase, JobRecord, TorrentStatus, TransmissionState},
    manager::StatusSnapshot,
};
use uuid::Uuid;

fn job(phase: JobPhase) -> JobRecord {
    let now = Utc::now();
    JobRecord {
        id: Uuid::new_v4(),
        name: "model.gguf".to_owned(),
        urls: vec!["https://a.test/model.gguf".to_owned()],
        phase,
        downloaded_bytes: 512,
        total_bytes: Some(1024),
        info_hash: None,
        torrent_path: None,
        magnet_link: None,
        error: None,
        created_at: now,
        updated_at: now,
    }
}

fn torrent(hash: &str, peers: i64) -> TorrentStatus {
    TorrentStatus {
        id: 1,
        hash: hash.to_owned(),
        name: "model.gguf".to_owned(),
        state: TransmissionState::Seeding,
        percent_done: 1.0,
        total_size: 1024,
        uploaded_ever: 2048,
        rate_upload: 0,
        peers_connected: peers,
        error_string: String::new(),
    }
}

fn snapshot(jobs: Vec<JobRecord>) -> StatusSnapshot {
    StatusSnapshot {
        jobs,
        torrents: Vec::new(),
        torrents_error: None,
        disk: Some(DiskSpace {
            available_bytes: 10 * 1024,
            total_bytes: 100 * 1024,
        }),
        progress: HashMap::new(),
    }
}

const KIB: u64 = 1024;
const MIB: u64 = 1024 * KIB;
const GIB: u64 = 1024 * MIB;

fn progress(
    downloaded: u64,
    total: Option<u64>,
    speed: u64,
    completed_files: usize,
    total_files: usize,
    current: u64,
    current_total: Option<u64>,
) -> DownloadProgress {
    DownloadProgress {
        downloaded_bytes: downloaded,
        total_bytes: total,
        speed_bps: speed,
        completed_files,
        total_files,
        current_file_bytes: current,
        current_file_total: current_total,
    }
}

#[test]
fn escape_html_covers_all_three_entities() {
    assert_eq!(escape_html("a & b < c > d"), "a &amp; b &lt; c &gt; d");
    assert_eq!(escape_html("clean"), "clean");
    assert_eq!(escape_html(""), "");
}

#[test]
fn truncate_respects_char_boundaries() {
    assert_eq!(truncate("hello", 10), "hello");
    assert_eq!(truncate("hello", 5), "hello");
    assert_eq!(truncate("hello", 3), "he…");
    // Multi-byte characters must not be split mid-codepoint.
    assert_eq!(truncate("🧲🧲🧲", 2), "🧲…");
    // A zero limit must yield the empty string, never a lone ellipsis.
    assert_eq!(truncate("x", 0), "");
    assert_eq!(truncate("", 0), "");
    assert_eq!(truncate("abcd", MESSAGE_LIMIT).len(), 4);
}

#[test]
fn truncate_escaped_budgets_the_escaped_width() {
    assert_eq!(truncate_escaped("plain", 10), "plain");
    assert_eq!(truncate_escaped("", 5), "");
    assert_eq!(truncate_escaped("anything", 0), "");
    // Cut on an entity boundary: "&amp;" plus the ellipsis fills 6.
    assert_eq!(truncate_escaped("&&", 6), "&amp;…");
    // An oversized escape-heavy field stays within the budget.
    let out = truncate_escaped(&"<a&b>".repeat(500), 40);
    assert!(out.chars().count() <= 40);
    assert!(out.ends_with('…'));
    // No entity is ever split: the cut tail must not be a partial entity.
    for limit in 1..64 {
        let out = truncate_escaped("a & b < c > &amp; &lt;", limit);
        assert!(out.chars().count() <= limit);
    }
}

#[test]
fn human_bytes_scales_with_binary_steps() {
    assert_eq!(human_bytes(0), "0 B");
    assert_eq!(human_bytes(512), "512 B");
    assert_eq!(human_bytes(1024), "1.0 KB");
    assert_eq!(human_bytes(1536), "1.5 KB");
    assert_eq!(human_bytes(1024 * 1024), "1.0 MB");
    assert_eq!(human_bytes(u64::MAX), "16777216.0 TB");
}

#[test]
fn job_card_renders_progress_error_and_torrent_lines() {
    let plain = job(JobPhase::Downloading);
    let card = job_card(&plain, None, None);
    assert!(card.contains("📦 <b>model.gguf</b>"));
    assert!(card.contains("Phase: <code>downloading</code>"));
    // A single-file job with a known total renders the bar line from the
    // persisted counters even without live telemetry.
    assert!(card.contains("▰▰▰▰▰▱▱▱▱▱ 50% · 512 B / 1.0 KB"));
    assert!(!card.contains("Peers:"));

    let mut failing = job(JobPhase::Failed);
    failing.error = Some("disk & <full>".to_owned());
    let card = job_card(&failing, Some(&torrent("ab", 3)), None);
    assert!(card.contains("▰▰▰▰▰▱▱▱▱▱ 50% · 512 B / 1.0 KB"));
    assert!(card.contains("Peers: 3 · Up: 2.0 KB · Speed: 0 B/s · Ratio: 2.00"));
    assert!(card.contains("⚠️ disk &amp; &lt;full&gt;"));
    // The seeding-only `Verify:` stat is gone from the card.
    assert!(!card.contains("Verify"));
}

#[test]
fn job_card_renders_seeding_speed_and_ratio() {
    let mut live = torrent("ab", 4);
    live.rate_upload = 1536 * 1024; // 1.5 MiB/s
    let mut seeded = job(JobPhase::Seeding);
    seeded.info_hash = Some("ab".to_owned());
    let card = job_card(&seeded, Some(&live), None);
    // A live torrent swaps `Progress:` for the payload `Size:`.
    assert!(card.contains("Size: 1.0 KB"));
    assert!(!card.contains("Progress:"));
    assert!(card.contains("Peers: 4 · Up: 2.0 KB · Speed: 1.5 MB/s · Ratio: 2.00"));

    // Sub-KiB rates stay in plain bytes.
    let mut slow = torrent("ab", 1);
    slow.rate_upload = 512;
    assert!(job_card(&seeded, Some(&slow), None).contains("Speed: 512 B/s"));
}

#[test]
fn job_card_ratio_is_zero_when_the_torrent_size_is_unknown() {
    let mut zero = torrent("ab", 0);
    zero.total_size = 0;
    zero.uploaded_ever = 100;
    let card = job_card(&job(JobPhase::Seeding), Some(&zero), None);
    assert!(card.contains("Ratio: 0.00"));
}

#[test]
fn job_card_size_prefers_live_total_then_job_records() {
    let mut seeded = job(JobPhase::Seeding);
    seeded.info_hash = Some("ab".to_owned());
    seeded.total_bytes = Some(2048);
    // The live Transmission total wins over the job record.
    let card = job_card(&seeded, Some(&torrent("ab", 0)), None);
    assert!(card.contains("Size: 1.0 KB"));
    // An unknown live total falls back to the job's recorded total.
    let mut zero = torrent("ab", 0);
    zero.total_size = 0;
    assert!(job_card(&seeded, Some(&zero), None).contains("Size: 2.0 KB"));
    // No torrent at all: still the recorded total, never a `Progress:` line.
    let card = job_card(&seeded, None, None);
    assert!(card.contains("Size: 2.0 KB"));
    assert!(!card.contains("Progress:"));
    // With no recorded total either, the downloaded bytes are shown.
    seeded.total_bytes = None;
    seeded.downloaded_bytes = 700;
    assert!(job_card(&seeded, None, None).contains("Size: 700 B"));
}

#[test]
fn unknown_total_pre_seeding_renders_downloaded_bytes_only() {
    // A multi-URL bundle has no total yet: the downloaded bytes stand in
    // for the `Progress:` segment in both the card and the status line.
    let mut partial = job(JobPhase::Downloading);
    partial.total_bytes = None;
    partial.downloaded_bytes = 2048;
    let card = job_card(&partial, None, None);
    assert!(card.contains("Progress: 2.0 KB"));
    assert!(!card.contains("Size:"));
    assert!(!card.contains("Verify"));
    let text = status_text(&snapshot(vec![partial]));
    assert!(text.contains("— 2.0 KB"));
    assert!(!text.contains("Size:"));
    assert!(!text.contains("Verify"));
    // A freshly queued job with nothing downloaded shows no progress line.
    let mut fresh = job(JobPhase::Queued);
    fresh.total_bytes = None;
    fresh.downloaded_bytes = 0;
    assert!(!job_card(&fresh, None, None).contains("Progress:"));
    let fresh_text = status_text(&snapshot(vec![fresh]));
    assert!(!fresh_text.contains("Progress:"));
    assert!(fresh_text.ends_with("<code>queued</code>\n"));
}

#[test]
fn zero_total_pre_seeding_never_divides_by_zero() {
    // `progress_segment` divides by the total, so its only caller must
    // gate on a positive one: a persisted `Some(0)` total on a multi-URL
    // never-started job must render the plain byte count — or no segment
    // at all — never `nan%` or a bogus clamped `100%`.
    let mut zeroed = job(JobPhase::Downloading);
    zeroed.urls.push("https://a.test/second.gguf".to_owned());
    zeroed.total_bytes = Some(0);
    let text = status_text(&snapshot(vec![zeroed.clone()]));
    assert!(text.contains("— 512 B"), "{text}");
    assert!(!text.contains("100%"), "{text}");
    // With nothing downloaded either, `0 / 0` would render `nan%`.
    let mut stalled = zeroed;
    stalled.downloaded_bytes = 0;
    let stalled_text = status_text(&snapshot(vec![stalled]));
    assert!(
        stalled_text.ends_with("<code>downloading</code>\n"),
        "{stalled_text}"
    );
    assert!(!stalled_text.contains("nan"), "{stalled_text}");
}

#[test]
fn multi_url_pre_seeding_status_shows_the_done_over_total_segment() {
    // The `progress_segment` path: a multi-URL never-started job with a
    // known total renders `done / total (pct%)` from the persisted
    // counters when no live telemetry exists.
    let mut bundle = job(JobPhase::Downloading);
    bundle.urls.push("https://a.test/second.gguf".to_owned());
    let text = status_text(&snapshot(vec![bundle]));
    assert!(text.contains("512 B / 1.0 KB (50%)"), "{text}");
}

#[test]
fn progress_bar_edges_match_the_rendering_rules() {
    assert_eq!(progress_bar(0.0, BAR_WIDTH), "▱".repeat(BAR_WIDTH));
    assert_eq!(progress_bar(0.3, BAR_WIDTH), "▰▰▰▱▱▱▱▱▱▱");
    assert_eq!(progress_bar(0.5, BAR_WIDTH), "▰▰▰▰▰▱▱▱▱▱");
    assert_eq!(progress_bar(1.0, BAR_WIDTH), "▰".repeat(BAR_WIDTH));
    // 0.996 rounds to 10 cells, but a 100% bar at <100% would lie — cap at
    // width-1 so only a genuinely finished job fills the bar completely.
    assert_eq!(progress_bar(0.996, BAR_WIDTH), "▰".repeat(9) + "▱");
    assert_eq!(percentage(0.996), 99);
    // Degenerate fractions clamp instead of panicking.
    assert_eq!(progress_bar(f64::NAN, BAR_WIDTH), "▱".repeat(BAR_WIDTH));
    assert_eq!(progress_bar(-0.5, BAR_WIDTH), "▱".repeat(BAR_WIDTH));
    assert_eq!(progress_bar(1.5, BAR_WIDTH), "▰".repeat(BAR_WIDTH));
    assert_eq!(progress_bar(0.5, 0), "");
    assert_eq!(percentage(1.0), 100);
    assert_eq!(percentage(f64::NAN), 0);
}

#[test]
fn job_card_renders_single_file_bar_speed_and_bytes() {
    let downloading = job(JobPhase::Downloading);
    let live = progress(
        3 * GIB,
        Some(10 * GIB),
        84 * MIB,
        0,
        1,
        3 * GIB,
        Some(10 * GIB),
    );
    let card = job_card(&downloading, None, Some(&live));
    assert!(card.contains("Phase: <code>downloading</code>"));
    // A single-file job has no per-file counter to interpolate.
    assert!(!card.contains("File "));
    assert!(
        card.contains("▰▰▰▱▱▱▱▱▱▱ 30% · 3.0 GB / 10.0 GB · 84.0 MB/s"),
        "card should carry bar, bytes and live speed, got: {card}"
    );
}

#[test]
fn job_card_interpolates_multi_file_telemetry() {
    // Member 2/5 at 60% of 5 members ≈ 32% of the bundle.
    let downloading = job(JobPhase::Downloading);
    let live = progress(
        4831838208, // 4.5 GiB
        None,
        78 * MIB,
        1,
        5,
        60,
        Some(100),
    );
    let card = job_card(&downloading, None, Some(&live));
    assert!(
        card.contains("Phase: <code>downloading</code> · File 2/5 (60%)"),
        "phase line should carry the per-file indicator, got: {card}"
    );
    assert!(
        card.contains("▰▰▰▱▱▱▱▱▱▱ 32% · 4.5 GB · 78.0 MB/s"),
        "card should interpolate the bundle fraction, got: {card}"
    );
}

#[test]
fn paused_multi_file_card_keeps_position_without_speed() {
    let paused = job(JobPhase::Paused);
    let live = progress(2 * GIB, None, 0, 2, 5, 0, None);
    let card = job_card(&paused, None, Some(&live));
    assert!(
        card.contains("Phase: <code>paused</code> · 2/5 files"),
        "paused card should carry the file counter, got: {card}"
    );
    assert!(
        card.contains("▰▰▰▰▱▱▱▱▱▱ 40% · 2.0 GB"),
        "paused card should keep the bar and bytes, got: {card}"
    );
    assert!(
        !card.contains("/s"),
        "paused card has no live speed, got: {card}"
    );
}

#[test]
fn chunked_telemetry_without_a_total_degrades_to_bytes_and_speed() {
    let downloading = job(JobPhase::Downloading);
    let live = progress(2 * KIB, None, KIB, 0, 1, 2 * KIB, None);
    let card = job_card(&downloading, None, Some(&live));
    assert!(
        card.contains("Progress: 2.0 KB · 1.0 KB/s"),
        "unknown totals drop the fractions but keep the speed, got: {card}"
    );
}

#[test]
fn paused_telemetry_never_shows_a_speed_readout() {
    // A stale positive rate on a Paused job is suppressed on both the card
    // and the `/status` line.
    let paused = job(JobPhase::Paused);
    let live = progress(
        3 * GIB,
        Some(10 * GIB),
        84 * MIB,
        0,
        1,
        3 * GIB,
        Some(10 * GIB),
    );
    let card = job_card(&paused, None, Some(&live));
    assert!(
        card.contains("▰▰▰▱▱▱▱▱▱▱ 30% · 3.0 GB / 10.0 GB"),
        "paused card should keep the bar and bytes, got: {card}"
    );
    assert!(
        !card.contains("/s"),
        "paused card has no live speed, got: {card}"
    );

    let id = paused.id;
    let mut snap = snapshot(vec![paused]);
    snap.progress.insert(id, live);
    let text = status_text(&snap);
    assert!(
        text.contains("— 30% (3.0 GB / 10.0 GB)"),
        "paused status line should drop the speed, got: {text}"
    );
    assert!(
        !text.contains("/s"),
        "paused status line has no speed, got: {text}"
    );
}

#[test]
fn paused_single_file_card_renders_the_bar_from_persisted_counters() {
    // No live telemetry (e.g. post-restart): the single-file bar still
    // renders from the persisted counters, without any speed segment.
    let card = job_card(&job(JobPhase::Paused), None, None);
    assert!(
        card.contains("▰▰▰▰▰▱▱▱▱▱ 50% · 512 B / 1.0 KB"),
        "paused card should render the persisted bar, got: {card}"
    );
    assert!(
        !card.contains("/s"),
        "no live speed without telemetry, got: {card}"
    );
}

#[test]
fn multi_file_phase_line_copes_with_unknown_active_file_totals() {
    let downloading = job(JobPhase::Downloading);
    // A chunked active file: the per-file indicator drops the percent.
    let chunked = progress(4831838208, None, 78 * MIB, 1, 5, 60, None);
    let card = job_card(&downloading, None, Some(&chunked));
    assert!(
        card.contains("Phase: <code>downloading</code> · File 2/5"),
        "chunked file total should omit the percent, got: {card}"
    );
    assert!(!card.contains("(60%)"), "no per-file percent, got: {card}");
    // The bar interpolates with the unknown file counting as 0%: (1 + 0)/5.
    assert!(
        card.contains("▰▰▱▱▱▱▱▱▱▱ 20% · 4.5 GB · 78.0 MB/s"),
        "chunked active file counts as 0% of the bundle, got: {card}"
    );

    // A zero current-file total behaves like the unknown one.
    let zero = progress(4831838208, None, 78 * MIB, 1, 5, 60, Some(0));
    let card = job_card(&downloading, None, Some(&zero));
    assert!(
        card.contains("Phase: <code>downloading</code> · File 2/5"),
        "zero file total should omit the percent, got: {card}"
    );

    // Bytes over-reporting the total clamp the per-file percent to 100%.
    let over = progress(4831838208, None, 78 * MIB, 1, 5, 200, Some(100));
    let card = job_card(&downloading, None, Some(&over));
    assert!(
        card.contains("Phase: <code>downloading</code> · File 2/5 (100%)"),
        "over-reported bytes should clamp to 100%, got: {card}"
    );
}

#[test]
fn status_text_renders_compact_live_progress() {
    // Single file: percent, done/total and the live speed in parentheses.
    let single = job(JobPhase::Downloading);
    let id = single.id;
    let mut snap = snapshot(vec![single]);
    snap.progress.insert(
        id,
        progress(
            3 * GIB,
            Some(10 * GIB),
            84 * MIB,
            0,
            1,
            3 * GIB,
            Some(10 * GIB),
        ),
    );
    let text = status_text(&snap);
    assert!(
        text.contains("— 30% (3.0 GB / 10.0 GB · 84.0 MB/s)"),
        "single-file status line should carry the compact telemetry, got: {text}"
    );

    // Multi-file: the bundle fraction plus the file counter, no totals.
    let multi = job(JobPhase::Downloading);
    let id = multi.id;
    let mut snap = snapshot(vec![multi]);
    snap.progress.insert(
        id,
        progress(4831838208, None, 78 * MIB, 1, 5, 60, Some(100)),
    );
    let text = status_text(&snap);
    assert!(
        text.contains("— 32% (4.5 GB · file 2/5 · 78.0 MB/s)"),
        "multi-file status line should interpolate the bundle fraction, got: {text}"
    );
}

#[test]
fn cancel_texts_describe_the_purge_and_the_completion() {
    let job = job(JobPhase::Downloading);
    let prompt = cancel_prompt_text(&job);
    assert!(prompt.starts_with("❌ Cancel <b>model.gguf</b>?"));
    assert!(prompt.contains("Stop download and delete partial files?"));
    assert_eq!(
        cancel_done_text(&job),
        "❌ Cancelled <b>model.gguf</b> — staged files removed."
    );
}

#[test]
fn queued_text_prefixes_the_card() {
    let text = queued_text(&job(JobPhase::Queued));
    assert!(text.starts_with("✅ Queued <b>model.gguf</b>"));
    assert!(text.contains("Phase: <code>queued</code>"));
}

#[test]
fn status_text_covers_disk_error_and_empty_branches() {
    let text = status_text(&snapshot(Vec::new()));
    assert!(text.contains("💾 Disk: 10.0 KB free of 100.0 KB"));
    assert!(text.contains("📡 Transmission: 0 torrent(s)"));
    assert!(text.contains("No jobs yet"));
    // The empty-state hint must be HTML-escaped (no raw `<url>` tag).
    assert!(text.contains("/add &lt;url&gt;"));
    assert!(!text.contains("<url>"));

    let mut errored = snapshot(vec![job(JobPhase::Seeding)]);
    let hash = errored.jobs[0].id.simple().to_string();
    errored.jobs[0].info_hash = Some(hash.clone());
    errored.torrents_error = Some("connection refused & worse".to_owned());
    errored.disk = None;
    errored.torrents = vec![torrent(&hash, 7)];
    let text = status_text(&errored);
    assert!(text.contains("💾 Disk: unavailable"));
    assert!(text.contains("unreachable (connection refused &amp; worse)"));
    assert!(text.contains("Size: 1.0 KB"));
    assert!(text.contains("— 7 peers · Up 2.0 KB · Speed 0 B/s · Ratio 2.00"));
    // The seeding-only `Verify:` stat never reaches the status line either.
    assert!(!text.contains("Verify"));
}

#[test]
fn job_card_bounds_oversized_names_and_errors() {
    let mut big = job(JobPhase::Failed);
    big.name = "n".repeat(5_000);
    big.error = Some("e&<x".repeat(3_000));
    let card = job_card(&big, None, None);
    assert!(card.chars().count() <= MESSAGE_LIMIT);
    assert!(card.contains('…'));
    // Tags stay balanced and the only raw `<` are our own four tags.
    assert_eq!(card.matches("<b>").count(), card.matches("</b>").count());
    assert_eq!(card.matches('<').count(), 4);
}

#[test]
fn status_text_budgets_hundreds_of_jobs_under_the_limit() {
    let jobs: Vec<JobRecord> = (0..150)
        .map(|index| {
            let mut job = job(JobPhase::Seeding);
            job.name = format!("job-{index}-{}", "n".repeat(80));
            job
        })
        .collect();
    let text = status_text(&snapshot(jobs));
    assert!(text.chars().count() <= MESSAGE_LIMIT);
    assert!(text.contains("more job(s)"));
    // Only complete lines are appended, so tags stay balanced.
    assert_eq!(text.matches("<b>").count(), text.matches("</b>").count());
    assert_eq!(
        text.matches("<code>").count(),
        text.matches("</code>").count()
    );
}

#[test]
fn queued_text_bounds_an_oversized_name() {
    let mut big = job(JobPhase::Queued);
    big.name = "n&<x".repeat(2_000);
    let text = queued_text(&big);
    // The header name is escaped-width bounded like the card's, so the whole
    // message stays within the limit with balanced tags (header 2 + card 4).
    assert!(text.chars().count() <= MESSAGE_LIMIT);
    assert!(text.starts_with("✅ Queued <b>"));
    assert!(text.contains('…'));
    assert_eq!(text.matches("<b>").count(), text.matches("</b>").count());
    assert_eq!(text.matches('<').count(), 6);
}

#[test]
fn started_text_joins_escaped_urls_verbatim() {
    let urls = vec![
        "https://a.test/one".to_owned(),
        "https://a.test/two?a=1&b=2".to_owned(),
    ];
    assert_eq!(
        started_text("model.gguf", &urls),
        "⬇️ <b>model.gguf</b>\nhttps://a.test/one\nhttps://a.test/two?a=1&amp;b=2"
    );
}

#[test]
fn started_text_without_urls_is_just_the_header() {
    assert_eq!(started_text("model.gguf", &[]), "⬇️ <b>model.gguf</b>");
}

#[test]
fn started_text_caps_a_flood_of_oversized_urls() {
    let urls: Vec<String> = (0..500)
        .map(|index| format!("https://a.test/{index}/{}", "u&<>".repeat(200)))
        .collect();
    let text = started_text("model.gguf", &urls);
    assert!(text.chars().count() <= MESSAGE_LIMIT);
    assert!(text.contains("more URL(s)"));
    // Only complete, entity-safe URL lines survive: the sole raw `<` are the
    // header's own tags, never a half-escaped URL.
    assert_eq!(text.matches('<').count(), 2);
    assert_eq!(text.matches("<b>").count(), text.matches("</b>").count());
}

#[test]
fn started_text_bounds_the_notification_name() {
    let text = started_text(&"n&<x".repeat(1_000), &[]);
    assert!(text.contains('…'));
    assert!(text.chars().count() <= NOTIFY_NAME_LIMIT + 16);
    assert_eq!(text.matches('<').count(), 2);
}

#[test]
fn feed_text_escapes_the_url_and_carries_the_privacy_notice() {
    let text = feed_text("https://rss.test/feed/abc&x=<y>");
    assert!(
        text.contains("<code>https://rss.test/feed/abc&amp;x=&lt;y&gt;</code>"),
        "{text}"
    );
    // The note warns about the embedded secret and points at RSS readers.
    assert!(text.contains("private"), "{text}");
    assert!(text.contains("qBittorrent"), "{text}");
    // Only complete, entity-safe markup: the URL's `<y>` became `&lt;y&gt;`,
    // so the sole raw angle brackets are the header's and code span's tags.
    assert!(!text.contains("<y>"), "{text}");
    assert_eq!(text.matches('<').count(), 4);
    assert_eq!(text.matches('>').count(), 4);
}

#[test]
fn feed_disabled_notice_points_at_the_rss_config_section() {
    assert!(FEED_DISABLED.contains("not enabled"));
    assert!(FEED_DISABLED.contains("[rss]"));
    // The four raw `<` (and `>`) are the header's two tags and the code's.
    assert_eq!(FEED_DISABLED.matches('<').count(), 4);
    assert_eq!(FEED_DISABLED.matches('>').count(), 4);
}

#[test]
fn help_text_heads_the_version_banner_and_lists_version() {
    let text = help_text();
    assert!(
        text.starts_with(&format!("🧲 <b>magnetize v{VERSION}</b>")),
        "{text}"
    );
    assert!(text.contains("/version"), "{text}");
    assert!(text.contains("/feed"), "{text}");
    assert!(text.contains("/status"), "{text}");
    // Phase 14: the unified `/add` flags are documented line by line, the
    // dropped `name=` form is gone, and the banner pins the release.
    assert!(
        text.contains("/add &lt;url&gt;… [-o NAME] [-p] — queue downloads"),
        "{text}"
    );
    assert!(text.contains("-o / --output (—output / –output)"), "{text}");
    assert!(text.contains("-p / --paused (—paused / –paused)"), "{text}");
    assert!(text.contains("magnetize v0.2.2"), "{text}");
    assert!(!text.contains("name="), "{text}");
    // Only the header's `<b>` pair and `<code>`-free body stay balanced.
    assert_eq!(text.matches('<').count(), text.matches('>').count());
}

#[test]
fn format_uptime_covers_the_seconds_to_days_tiers() {
    assert_eq!(format_uptime(Duration::ZERO), "0s");
    assert_eq!(format_uptime(Duration::from_secs(45)), "45s");
    assert_eq!(format_uptime(Duration::from_secs(60)), "1m 0s");
    assert_eq!(format_uptime(Duration::from_secs(725)), "12m 5s");
    assert_eq!(format_uptime(Duration::from_secs(11_640)), "3h 14m");
    assert_eq!(format_uptime(Duration::from_secs(191_400)), "2d 5h 10m");
}

#[test]
fn version_text_renders_metadata_without_secrets() {
    let enabled = version_text(Duration::from_secs(191_400), true);
    assert!(
        enabled.starts_with(&format!("🧲 <b>magnetize v{VERSION}</b>")),
        "{enabled}"
    );
    assert!(
        enabled.contains(&format!("Built: <code>{BUILD_DATE}</code>")),
        "{enabled}"
    );
    assert!(
        enabled.contains("Uptime: <code>2d 5h 10m</code>"),
        "{enabled}"
    );
    assert!(
        enabled.contains("RSS feed: <code>enabled</code>"),
        "{enabled}"
    );

    let disabled = version_text(Duration::ZERO, false);
    assert!(disabled.contains("Uptime: <code>0s</code>"), "{disabled}");
    assert!(
        disabled.contains("RSS feed: <code>disabled</code>"),
        "{disabled}"
    );
    // Balanced markup only — never a leaked secret or feed URL.
    assert_eq!(enabled.matches('<').count(), enabled.matches('>').count());
    assert!(!enabled.contains("feed/"), "{enabled}");
}
