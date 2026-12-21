//! Pure rendering for the bot UI: HTML escaping, length truncation,
//! human-friendly byte counts, job cards, status summaries, and the inline
//! keyboard matrices.

mod lines;
mod progress;

use std::time::Duration;

use crate::{
    build_info::{BUILD_DATE, VERSION, format_uptime},
    domain::{DownloadProgress, JobRecord, TorrentStatus},
    manager::StatusSnapshot,
};

pub use crate::error::human_bytes;
pub use progress::{BAR_WIDTH, bundle_fraction, file_fraction, percentage, progress_bar};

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

/// The command-overview body: commands, button legend, and the cancel/delete
/// note (the versioned banner is prepended by [`help_text`]).
const HELP_BODY: &str = concat!(
    "/add &lt;url&gt;… [name=NAME] [-o NAME] [--output NAME] — queue downloads\n",
    "Quote names with spaces: name=\"My Model\" (—output / –output work too)\n",
    "/status — disk space, Transmission, and all jobs\n",
    "/feed — your personal authenticated RSS feed URL\n",
    "/version — version, build date, uptime, and RSS status\n",
    "…or just paste a bare URL to queue it.\n\n",
    "Job buttons: ⏸ pause, ▶ resume, 🔄 refresh, 🧲 magnet, ❌ cancel, 🗑 delete.\n\n",
    "❌ cancel purges a pre-seeding job's staged files; 🗑 delete removes a\n",
    "finished torrent (optionally with its files)."
);

/// The `/start`, `/help`, and bare (empty) input overview, headed by the
/// version banner.
pub fn help_text() -> String {
    format!("🧲 <b>magnetize v{VERSION}</b>\n\n{HELP_BODY}")
}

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

fn percent(done: u64, total: u64) -> u64 {
    if total == 0 {
        return 0;
    }
    ((done as f64 / total as f64) * 100.0).min(100.0).round() as u64
}

/// The HTML job card, optionally enriched with a live Transmission status
/// and live download telemetry. Raw fields are bounded *before* escaping, so
/// the card is always valid, balanced HTML well within [`MESSAGE_LIMIT`].
pub fn job_card(
    job: &JobRecord,
    torrent: Option<&TorrentStatus>,
    progress: Option<&DownloadProgress>,
) -> String {
    let mut lines = vec![
        format!("📦 <b>{}</b>", truncate_escaped(&job.name, NAME_LIMIT)),
        lines::phase_line(job, progress),
    ];
    if job.info_hash.is_some() {
        lines.push(lines::size_segment(job, torrent));
    } else if let Some(line) = lines::pre_seeding_line(job, progress) {
        lines.push(line);
    }
    if let Some(torrent) = torrent {
        lines.push(format!(
            "Peers: {} · Up: {} · Speed: {}/s · Ratio: {:.2}",
            torrent.peers_connected,
            human_bytes(torrent.uploaded_ever),
            human_bytes(torrent.rate_upload),
            lines::share_ratio(torrent),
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
        job_card(job, None, None)
    )
}

/// The pre-seeding cancel confirmation prompt.
pub fn cancel_prompt_text(job: &JobRecord) -> String {
    format!(
        "❌ Cancel <b>{}</b>?\n\nStop download and delete partial files?",
        truncate_escaped(&job.name, NAME_LIMIT)
    )
}

/// The post-cancel confirmation: the job and its staged files are gone.
pub fn cancel_done_text(job: &JobRecord) -> String {
    format!(
        "❌ Cancelled <b>{}</b> — staged files removed.",
        truncate_escaped(&job.name, NAME_LIMIT)
    )
}

/// The `/feed` reply when no `[rss]` section is configured.
pub const FEED_DISABLED: &str = concat!(
    "📡 <b>RSS feed not enabled</b>\n\n",
    "Magnetize has no <code>[rss]</code> section in its configuration, so the\n",
    "authenticated feed server is disabled."
);

/// The `/feed` reply: the caller's personal feed URL, HTML-escaped inside
/// `<code>` for one-tap copy, with a note to keep the URL secret (it embeds
/// the caller's personal auth token) and where to paste it.
pub fn feed_text(url: &str) -> String {
    format!(
        "📡 <b>Your RSS feed URL</b>\n\n<code>{}</code>\n\n\
         🔒 Keep this URL private — it embeds your personal auth token.\n\
         Paste it into qBittorrent (or any torrent client) as an RSS feed\n\
         to auto-download newly seeded torrents.",
        escape_html(url)
    )
}

/// The `/version` reply: version banner, UTC build stamp, compact uptime,
/// and RSS feed state. The `[rss]` secret and a personal feed URL never
/// appear here.
pub fn version_text(uptime: Duration, rss_enabled: bool) -> String {
    format!(
        "🧲 <b>magnetize v{VERSION}</b>\n\n\
         Built: <code>{BUILD_DATE}</code>\n\
         Uptime: <code>{}</code>\n\
         RSS feed: <code>{}</code>",
        format_uptime(uptime),
        if rss_enabled { "enabled" } else { "disabled" }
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
        let line = lines::status_job_line(job, &snapshot.torrents, snapshot.progress.get(&job.id));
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
