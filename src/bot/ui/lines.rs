//! Line-level renderers shared by [`super::job_card`] and [`super::status_text`]:
//! the `Phase:`/`Progress:`/`Size:` segments and the per-job `/status` line.

use super::{
    BAR_WIDTH, NAME_LIMIT, bundle_fraction, file_fraction, human_bytes, percent, percentage,
    progress_bar, truncate_escaped,
};
use crate::domain::{DownloadProgress, JobPhase, JobRecord, TorrentStatus};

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

/// The card's second line: the phase plus the multi-file active-file
/// indicator — `File 2/5 (60%)` while downloading (the percent omitted when
/// the active file's total is unknown), or `2/5 files` once paused.
pub(super) fn phase_line(job: &JobRecord, progress: Option<&DownloadProgress>) -> String {
    let mut line = format!("Phase: <code>{}</code>", job.phase);
    let live = progress.filter(|progress| {
        progress.total_files > 1 && matches!(job.phase, JobPhase::Downloading | JobPhase::Paused)
    });
    if let Some(progress) = live {
        match job.phase {
            JobPhase::Downloading => {
                let pct = progress
                    .current_file_total
                    .filter(|total| *total > 0)
                    .map_or_else(String::new, |total| {
                        format!(
                            " ({}%)",
                            percentage(
                                (progress.current_file_bytes as f64 / total as f64).clamp(0.0, 1.0)
                            )
                        )
                    });
                line.push_str(&format!(
                    " · File {}/{}{}",
                    (progress.completed_files + 1).min(progress.total_files),
                    progress.total_files,
                    pct
                ));
            }
            JobPhase::Paused if progress.completed_files > 0 => line.push_str(&format!(
                " · {}/{} files",
                progress.completed_files, progress.total_files
            )),
            _ => {}
        }
    }
    line
}

/// The live speed for a job that is actively downloading with a positive
/// reported rate — zero once a job settles into `Paused`, and absent for
/// non-download phases.
fn downloading_speed(job: &JobRecord, progress: Option<&DownloadProgress>) -> Option<u64> {
    match progress {
        Some(progress) if job.phase == JobPhase::Downloading && progress.speed_bps > 0 => {
            Some(progress.speed_bps)
        }
        _ => None,
    }
}

/// The `Progress:` segment for a job whose `.torrent` has not been added to
/// Transmission yet, rendered from live download telemetry when present,
/// else from the persisted byte counters.
pub(super) fn pre_seeding_segment(
    job: &JobRecord,
    progress: Option<&DownloadProgress>,
) -> Option<String> {
    if let Some(progress) = progress {
        let segment = telemetry_segment(progress);
        if !segment.is_empty() {
            return Some(segment);
        }
    }
    if let Some(total) = job.total_bytes.filter(|total| *total > 0) {
        return Some(progress_segment(job.downloaded_bytes, total));
    }
    if job.downloaded_bytes > 0 {
        // A bundle/chunked transfer without a known total yet.
        return Some(human_bytes(job.downloaded_bytes));
    }
    None
}

/// The telemetry `Progress:` segment: a Unicode block bar and the percentage
/// (the bar interpolated across bundle members for multi-file jobs), the
/// byte counts, and the live speed — e.g.
/// `▰▰▰▱▱▱▱▱▱▱ 30% · 3.0 GB / 10.0 GB · 84.2 MB/s`. An unknown total
/// degrades to the plain downloaded bytes.
fn telemetry_segment(progress: &DownloadProgress) -> String {
    let mut segments: Vec<String> = Vec::new();
    if progress.total_files > 1 {
        if let Some(fraction) = bundle_fraction(progress) {
            segments.push(progress_bar(fraction, BAR_WIDTH));
            segments.push(format!("{}%", percentage(fraction)));
            if progress.downloaded_bytes > 0 {
                segments.push(human_bytes(progress.downloaded_bytes));
            }
        }
    } else if let Some(fraction) = file_fraction(progress) {
        segments.push(progress_bar(fraction, BAR_WIDTH));
        segments.push(format!("{}%", percentage(fraction)));
        if let Some(total) = progress.total_bytes {
            segments.push(format!(
                "{} / {}",
                human_bytes(progress.downloaded_bytes),
                human_bytes(total)
            ));
        }
    }
    if segments.is_empty() && progress.downloaded_bytes > 0 {
        segments.push(human_bytes(progress.downloaded_bytes));
    }
    if progress.speed_bps > 0 {
        segments.push(format!("{}/s", human_bytes(progress.speed_bps)));
    }
    segments.join(" · ")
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
/// enrichment: the `Size:` segment once a torrent exists, else the compact
/// live-progress segment while pre-seeding.
pub(super) fn status_job_line(
    job: &JobRecord,
    torrents: &[TorrentStatus],
    progress: Option<&DownloadProgress>,
) -> String {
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
    } else if let Some(segment) = status_progress_segment(job, progress) {
        line.push_str(&format!(" — {segment}"));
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

/// The compact `/status` progress segment for a pre-seeding job, from live
/// telemetry when present:
///
/// - Single-file with a total: `30% (3.0 GB / 10.0 GB · 84.2 MB/s)`.
/// - Multi-file: `32% (4.5 GB · file 2/5 · 78.5 MB/s)`.
/// - Unknown totals fall back to the plain byte count; the speed renders
///   only while downloading with a positive rate. Without telemetry the
///   persisted byte counters stand in.
fn status_progress_segment(job: &JobRecord, progress: Option<&DownloadProgress>) -> Option<String> {
    if let Some(progress) = progress {
        let speed = downloading_speed(job, Some(progress));
        if progress.total_files > 1 {
            if let Some(fraction) = bundle_fraction(progress) {
                let mut parts = vec![
                    human_bytes(progress.downloaded_bytes),
                    format!(
                        "file {}/{}",
                        (progress.completed_files + 1).min(progress.total_files),
                        progress.total_files
                    ),
                ];
                if let Some(speed) = speed {
                    parts.push(format!("{}/s", human_bytes(speed)));
                }
                return Some(format!("{}% ({})", percentage(fraction), parts.join(" · ")));
            }
        } else if let Some(fraction) = file_fraction(progress) {
            let totals = match speed {
                Some(speed) => format!(
                    "{} / {} · {}/s",
                    human_bytes(progress.downloaded_bytes),
                    human_bytes(progress.total_bytes.unwrap_or_default()),
                    human_bytes(speed)
                ),
                None => format!(
                    "{} / {}",
                    human_bytes(progress.downloaded_bytes),
                    human_bytes(progress.total_bytes.unwrap_or_default())
                ),
            };
            return Some(format!("{}% ({})", percentage(fraction), totals));
        } else if progress.downloaded_bytes > 0 {
            // Chunked transfer with an unknown total: bytes, plus speed.
            return Some(match speed {
                Some(speed) => format!(
                    "{} · {}/s",
                    human_bytes(progress.downloaded_bytes),
                    human_bytes(speed)
                ),
                None => human_bytes(progress.downloaded_bytes),
            });
        }
    }
    if let Some(total) = job.total_bytes.filter(|total| *total > 0) {
        return Some(progress_segment(job.downloaded_bytes, total));
    }
    if job.downloaded_bytes > 0 {
        // No total yet (multi-URL bundle): show the downloaded bytes alone.
        return Some(human_bytes(job.downloaded_bytes));
    }
    None
}
