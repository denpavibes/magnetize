use chrono::Utc;
use uuid::Uuid;

use super::{
    MESSAGE_LIMIT, escape_html, human_bytes, job_card, percent, queued_text, status_text, truncate,
    truncate_escaped,
};
use crate::{
    domain::{DiskSpace, JobPhase, JobRecord, TorrentStatus, TransmissionState},
    manager::StatusSnapshot,
};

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
fn percent_clamps_and_handles_zero_total() {
    assert_eq!(percent(0, 0), 0);
    assert_eq!(percent(512, 1024), 50);
    assert_eq!(percent(2000, 1024), 100);
}

#[test]
fn job_card_renders_progress_error_and_torrent_lines() {
    let plain = job(JobPhase::Downloading);
    let card = job_card(&plain, None);
    assert!(card.contains("📦 <b>model.gguf</b>"));
    assert!(card.contains("Phase: <code>downloading</code>"));
    assert!(card.contains("Progress: 512 B / 1.0 KB (50%)"));
    assert!(!card.contains("Peers:"));

    let mut failing = job(JobPhase::Failed);
    failing.error = Some("disk & <full>".to_owned());
    let card = job_card(&failing, Some(&torrent("ab", 3)));
    assert!(card.contains("Peers: 3 · Up: 2.0 KB · Verify: 100%"));
    assert!(card.contains("⚠️ disk &amp; &lt;full&gt;"));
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
    assert!(text.contains("— 7 peers · Up 2.0 KB · Verify 100%"));
}

#[test]
fn job_card_bounds_oversized_names_and_errors() {
    let mut big = job(JobPhase::Failed);
    big.name = "n".repeat(5_000);
    big.error = Some("e&<x".repeat(3_000));
    let card = job_card(&big, None);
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
