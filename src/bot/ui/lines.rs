//! Line-level renderers shared by [`super::job_card`] and [`super::status_text`]:
//! the `Progress:`/`Size:` segments and the per-job `/status` line.

use super::{NAME_LIMIT, human_bytes, percent, truncate_escaped};
use crate::domain::{JobRecord, TorrentStatus};

/// The payload size shown for a job whose torrent exists: the live
/// Transmission total when known, else the job's recorded total, else its
/// downloaded bytes.
fn bundle_size(job: &JobRecord, torrent: Option<&TorrentStatus>) -> u64 {
    torrent
        .filter(|torrent| torrent.total_size > 0)
        .map_or_else(
            || job.total_bytes.unwrap_or(job.downloaded_bytes),
            |torrent| torrent.total_size,
        )
}

/// The `<done> / <total> (<pct>%)` segment for pre-seeding jobs.
pub(super) fn progress_segment(downloaded: u64, total: u64) -> String {
    format!(
        "{} / {} ({}%)",
        human_bytes(downloaded),
        human_bytes(total),
        percent(downloaded, total)
    )
}

/// The `Size: <human>` segment for jobs whose torrent already exists.
pub(super) fn size_segment(job: &JobRecord, torrent: Option<&TorrentStatus>) -> String {
    format!("Size: {}", human_bytes(bundle_size(job, torrent)))
}

/// The live share ratio of a torrent; zero-safe against an unknown total.
pub(super) fn share_ratio(torrent: &TorrentStatus) -> f64 {
    if torrent.total_size == 0 {
        0.0
    } else {
        torrent.uploaded_ever as f64 / torrent.total_size as f64
    }
}

/// One `/status` line for a single job, with optional live-torrent
/// enrichment: the `Size:` segment once a torrent exists, else the
/// `Progress:` segment while pre-seeding.
pub(super) fn status_job_line(job: &JobRecord, torrents: &[TorrentStatus]) -> String {
    let mut line = format!(
        "📦 <b>{}</b> — <code>{}</code>",
        truncate_escaped(&job.name, NAME_LIMIT),
        job.phase
    );
    let torrent = torrents.iter().find(|torrent| {
        job.info_hash
            .as_deref()
            .is_some_and(|hash| torrent.hash.eq_ignore_ascii_case(hash))
    });
    if job.info_hash.is_some() {
        line.push_str(&format!(" — {}", size_segment(job, torrent)));
    } else if let Some(total) = job.total_bytes {
        line.push_str(&format!(
            " — {}",
            progress_segment(job.downloaded_bytes, total)
        ));
    } else if job.downloaded_bytes > 0 {
        // No total yet (multi-URL bundle): show the downloaded bytes alone.
        line.push_str(&format!(" — {}", human_bytes(job.downloaded_bytes)));
    }
    if let Some(torrent) = torrent {
        line.push_str(&format!(
            " — {} peers · Up {} · Speed {}/s · Ratio {:.2}",
            torrent.peers_connected,
            human_bytes(torrent.uploaded_ever),
            human_bytes(torrent.rate_upload),
            share_ratio(torrent),
        ));
    }
    line
}
