//! Pure rendering for the bot UI: HTML escaping, length truncation,
//! human-friendly byte counts, job cards, status summaries, and the inline
//! keyboard matrices.

use crate::{
    domain::{JobRecord, TorrentStatus},
    manager::StatusSnapshot,
};

/// Telegram's hard message-text limit.
pub const MESSAGE_LIMIT: usize = 4096;

/// Escaped-width budget for a job name before escaping/wrapping.
pub const NAME_LIMIT: usize = 120;
/// Escaped-width budget for error/reason text.
pub const ERROR_LIMIT: usize = 300;
/// Escaped-width budget for a job name inside a lifecycle notification, so
/// the rendered message stays within [`MESSAGE_LIMIT`] even before escaping.
pub const NOTIFY_NAME_LIMIT: usize = 200;
/// Escaped-width budget for a single URL line in [`started_text`].
pub const NOTIFY_URL_LIMIT: usize = 300;
/// Head-room kept for the "… and N more job(s)" footer in [`status_text`].
const FOOTER_RESERVE: usize = 32;
/// Head-room kept for the "… and N more URL(s)" footer in [`started_text`].
const NOTIFY_FOOTER_RESERVE: usize = 32;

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
/// with an ellipsis. A zero limit yields the empty string.
pub fn truncate(text: &str, limit: usize) -> String {
    if limit == 0 {
        return String::new();
    }
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let mut cut: String = text.chars().take(limit.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

/// Width of one raw character once HTML-escaped.
fn escaped_width(ch: char) -> usize {
    match ch {
        '&' => 5,
        '<' | '>' => 4,
        _ => 1,
    }
}

/// Escapes `raw` for Telegram HTML, cutting at an entity-safe boundary when
/// the escaped form would exceed `limit` characters and marking the cut with
/// an ellipsis. Applied to *raw* fields before escaping/wrapping, so rendered
/// HTML never needs post-hoc truncation (which would slice tags/entities).
pub fn truncate_escaped(raw: &str, limit: usize) -> String {
    if limit == 0 {
        return String::new();
    }
    if raw.chars().map(escaped_width).sum::<usize>() <= limit {
        return escape_html(raw);
    }
    let mut out = String::with_capacity(limit);
    let mut width = 0;
    for ch in raw.chars() {
        let ch_width = escaped_width(ch);
        if width + ch_width >= limit {
            break;
        }
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
        width += ch_width;
    }
    out.push('…');
    out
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

/// The live share ratio of a torrent; zero-safe against an unknown total.
fn share_ratio(torrent: &TorrentStatus) -> f64 {
    if torrent.total_size == 0 {
        0.0
    } else {
        torrent.uploaded_ever as f64 / torrent.total_size as f64
    }
}

/// The HTML job card, optionally enriched with a live Transmission status.
/// Raw fields are bounded *before* escaping, so the card is always valid,
/// balanced HTML well within [`MESSAGE_LIMIT`].
pub fn job_card(job: &JobRecord, torrent: Option<&TorrentStatus>) -> String {
    let mut lines = vec![
        format!("📦 <b>{}</b>", truncate_escaped(&job.name, NAME_LIMIT)),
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
            "Peers: {} · Up: {} · Verify: {:.0}% · Speed: {}/s · Ratio: {:.2}",
            torrent.peers_connected,
            human_bytes(torrent.uploaded_ever),
            torrent.percent_done * 100.0,
            human_bytes(torrent.rate_upload),
            share_ratio(torrent),
        ));
    }
    if let Some(error) = job.error.as_deref() {
        lines.push(format!("⚠️ {}", truncate_escaped(error, ERROR_LIMIT)));
    }
    lines.join("\n")
}

/// The `/add` success message body (card without torrent enrichment).
pub fn queued_text(job: &JobRecord) -> String {
    format!(
        "✅ Queued <b>{}</b>\n\n{}",
        truncate_escaped(&job.name, NAME_LIMIT),
        job_card(job, None)
    )
}

/// The pre-seeding cancel confirmation prompt.
pub fn cancel_prompt_text(job: &JobRecord) -> String {
    format!(
        "⏳ Cancel <b>{}</b>?\n\nStop download and delete partial files?",
        truncate_escaped(&job.name, NAME_LIMIT)
    )
}

/// The post-cancel confirmation: the job and its staged files are gone.
pub fn cancel_done_text(job: &JobRecord) -> String {
    format!(
        "⏳ Cancelled <b>{}</b> — staged files removed.",
        truncate_escaped(&job.name, NAME_LIMIT)
    )
}

/// The `DownloadStarted` notification body: a bounded job name followed by
/// HTML-escaped URL lines, each capped individually and in total so the
/// rendered message never exceeds [`MESSAGE_LIMIT`]. URLs that no longer fit
/// are counted in a footer instead of being sliced mid-tag.
pub fn started_text(name: &str, urls: &[String]) -> String {
    let mut out = format!("⬇️ <b>{}</b>", truncate_escaped(name, NOTIFY_NAME_LIMIT));
    let budget = MESSAGE_LIMIT.saturating_sub(NOTIFY_FOOTER_RESERVE);
    let mut used = out.chars().count();
    let mut hidden = 0;
    for url in urls {
        let line = truncate_escaped(url, NOTIFY_URL_LIMIT);
        let width = line.chars().count() + 1; // + newline separator
        if used + width > budget {
            hidden += 1;
            continue;
        }
        out.push('\n');
        out.push_str(&line);
        used += width;
    }
    if hidden > 0 {
        out.push_str(&format!("\n… and {hidden} more URL(s)"));
    }
    out
}

/// The `/status` + `/list` summary: disk, Transmission reachability, and one
/// line per job (with peer counts when a matching torrent is live). Job
/// lines are appended whole, within a budget below [`MESSAGE_LIMIT`], with a
/// "… and N more job(s)" footer when the list overflows.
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
        Some(err) => format!(
            "📡 Transmission: unreachable ({})",
            truncate_escaped(err, ERROR_LIMIT)
        ),
        None => format!("📡 Transmission: {} torrent(s)", snapshot.torrents.len()),
    });
    lines.push('\n');
    if snapshot.jobs.is_empty() {
        // HTML-escaped: Telegram's parse mode would reject a raw `<url>` tag.
        lines.push_str("No jobs yet — send /add &lt;url&gt; or paste a URL.");
        return lines;
    }
    let mut used = lines.chars().count();
    let mut hidden = 0;
    for job in &snapshot.jobs {
        let line = status_job_line(job, &snapshot.torrents);
        let width = line.chars().count() + 1; // + trailing newline
        if used + width + FOOTER_RESERVE > MESSAGE_LIMIT {
            hidden += 1;
            continue;
        }
        lines.push_str(&line);
        lines.push('\n');
        used += width;
    }
    if hidden > 0 {
        lines.push_str(&format!("… and {hidden} more job(s)"));
    }
    lines
}

/// One `/status` line for a single job, with optional live-torrent enrichment.
fn status_job_line(job: &JobRecord, torrents: &[TorrentStatus]) -> String {
    let mut line = format!(
        "📦 <b>{}</b> — <code>{}</code>",
        truncate_escaped(&job.name, NAME_LIMIT),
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
    let torrent = torrents.iter().find(|torrent| {
        job.info_hash
            .as_deref()
            .is_some_and(|hash| torrent.hash.eq_ignore_ascii_case(hash))
    });
    if let Some(torrent) = torrent {
        line.push_str(&format!(
            " — {} peers · Up {} · Verify {:.0}% · Speed {}/s · Ratio {:.2}",
            torrent.peers_connected,
            human_bytes(torrent.uploaded_ever),
            torrent.percent_done * 100.0,
            human_bytes(torrent.rate_upload),
            share_ratio(torrent),
        ));
    }
    line
}

#[cfg(test)]
mod tests {
    use super::percent;

    #[test]
    fn percent_clamps_and_handles_zero_total() {
        assert_eq!(percent(0, 0), 0);
        assert_eq!(percent(512, 1024), 50);
        assert_eq!(percent(2000, 1024), 100);
    }
}
