//! Pure rendering for the bot UI: HTML escaping, length truncation,
//! human-friendly byte counts, job cards, status summaries, and the inline
//! keyboard matrices.

use crate::{
    domain::{JobRecord, TorrentStatus},
    manager::StatusSnapshot,
};

/// Telegram's hard message-text limit.
pub const MESSAGE_LIMIT: usize = 4096;
/// Telegram's document-caption limit.
pub const CAPTION_LIMIT: usize = 1024;

/// Escapes the three characters Telegram's HTML parse mode requires.
pub fn escape_html(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Truncates to at most `limit` characters (never mid-char), marking the cut
/// with an ellipsis.
pub fn truncate(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let mut cut: String = text.chars().take(limit.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

/// Formats a byte count with binary steps and SI-ish unit labels.
pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn percent(done: u64, total: u64) -> u64 {
    if total == 0 {
        return 0;
    }
    ((done as f64 / total as f64) * 100.0).min(100.0).round() as u64
}

/// The HTML job card, optionally enriched with a live Transmission status.
pub fn job_card(job: &JobRecord, torrent: Option<&TorrentStatus>) -> String {
    let mut lines = vec![
        format!("📦 <b>{}</b>", escape_html(&job.name)),
        format!("Phase: <code>{}</code>", job.phase),
    ];
    if let Some(total) = job.total_bytes {
        lines.push(format!(
            "Progress: {} / {} ({}%)",
            human_bytes(job.downloaded_bytes),
            human_bytes(total),
            percent(job.downloaded_bytes, total)
        ));
    }
    if let Some(torrent) = torrent {
        lines.push(format!(
            "Peers: {} · Up: {} · Verify: {:.0}%",
            torrent.peers_connected,
            human_bytes(torrent.uploaded_ever),
            torrent.percent_done * 100.0
        ));
    }
    if let Some(error) = job.error.as_deref() {
        lines.push(format!("⚠️ {}", escape_html(error)));
    }
    lines.join("\n")
}

/// The `/add` success message body (card without torrent enrichment).
pub fn queued_text(job: &JobRecord) -> String {
    format!(
        "✅ Queued <b>{}</b>\n\n{}",
        escape_html(&job.name),
        job_card(job, None)
    )
}

/// The `/status` + `/list` summary: disk, Transmission reachability, and one
/// line per job (with peer counts when a matching torrent is live).
pub fn status_text(snapshot: &StatusSnapshot) -> String {
    let mut lines = match snapshot.disk {
        Some(disk) => format!(
            "💾 Disk: {} free of {}",
            human_bytes(disk.available_bytes),
            human_bytes(disk.total_bytes)
        ),
        None => "💾 Disk: unavailable".to_owned(),
    };
    lines.push('\n');
    lines.push_str(&match &snapshot.torrents_error {
        Some(err) => format!("📡 Transmission: unreachable ({})", escape_html(err)),
        None => format!("📡 Transmission: {} torrent(s)", snapshot.torrents.len()),
    });
    lines.push('\n');
    if snapshot.jobs.is_empty() {
        lines.push_str("No jobs yet — send /add <url> or paste a URL.");
        return lines;
    }
    for job in &snapshot.jobs {
        let mut line = format!(
            "📦 <b>{}</b> — <code>{}</code>",
            escape_html(&job.name),
            job.phase
        );
        if let Some(total) = job.total_bytes {
            line.push_str(&format!(
                " — {} / {} ({}%)",
                human_bytes(job.downloaded_bytes),
                human_bytes(total),
                percent(job.downloaded_bytes, total)
            ));
        }
        let torrent = snapshot.torrents.iter().find(|torrent| {
            job.info_hash
                .as_deref()
                .is_some_and(|hash| torrent.hash.eq_ignore_ascii_case(hash))
        });
        if let Some(torrent) = torrent {
            line.push_str(&format!(
                " — {} peers · Up {} · Verify {:.0}%",
                torrent.peers_connected,
                human_bytes(torrent.uploaded_ever),
                torrent.percent_done * 100.0
            ));
        }
        lines.push_str(&line);
        lines.push('\n');
    }
    lines
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use uuid::Uuid;

    use super::{
        MESSAGE_LIMIT, escape_html, human_bytes, job_card, percent, queued_text, status_text,
        truncate,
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
        assert_eq!(truncate("x", 0), "…");
        assert_eq!(truncate("abcd", MESSAGE_LIMIT).len(), 4);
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
}
