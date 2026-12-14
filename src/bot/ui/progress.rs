//! Pure progress-rendering helpers for the bot UI: the Unicode block bar,
//! the display percentage, and the fraction helpers that interpolate a
//! multi-file bundle's progress across its members.

use crate::domain::DownloadProgress;

/// Cell count of the Unicode block progress bar.
pub const BAR_WIDTH: usize = 10;

/// Renders a `width`-cell Unicode block bar (`▰` filled, `▱` empty) for a
/// `0.0..=1.0` fraction. `NaN` and negatives clamp to `0.0`; values `>= 1.0`
/// fill every cell; a partial bar never shows all cells filled (the filled
/// count caps at `width - 1`), so `99.6%` still reads as one cell short of
/// done. A zero width yields the empty string.
pub fn progress_bar(fraction: f64, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let clamped = if fraction.is_nan() || fraction <= 0.0 {
        0.0
    } else {
        fraction.min(1.0)
    };
    let filled = if clamped >= 1.0 {
        width
    } else {
        ((clamped * width as f64).round() as usize).min(width - 1)
    };
    let mut bar = String::with_capacity(width * 3);
    for index in 0..width {
        bar.push(if index < filled { '▰' } else { '▱' });
    }
    bar
}

/// Display percentage: `100` at or above a full fraction, else the rounded
/// percentage capped at `99` (a `99.6%` download never prints `100%`).
pub fn percentage(fraction: f64) -> u64 {
    if fraction >= 1.0 {
        100
    } else {
        ((fraction.max(0.0) * 100.0).round() as u64).min(99)
    }
}

/// The single-file byte fraction `downloaded / total`, clamped to `0.0..=1.0`
/// and `None` when the total is unknown (chunked) or zero.
pub fn file_fraction(progress: &DownloadProgress) -> Option<f64> {
    let total = progress.total_bytes?;
    if total == 0 {
        return None;
    }
    Some((progress.downloaded_bytes as f64 / total as f64).clamp(0.0, 1.0))
}

/// The interpolated multi-file bundle fraction: `1.0` once every member has
/// completed, else `(completed_files + current-file fraction) / total_files`
/// with an unknown active-file total counting as `0.0`. `None` when the file
/// count is degenerate (zero).
pub fn bundle_fraction(progress: &DownloadProgress) -> Option<f64> {
    let total_files = progress.total_files;
    if total_files == 0 {
        return None;
    }
    if progress.completed_files >= total_files {
        return Some(1.0);
    }
    let current = progress
        .current_file_total
        .filter(|total| *total > 0)
        .map_or(0.0, |total| {
            (progress.current_file_bytes as f64 / total as f64).clamp(0.0, 1.0)
        });
    Some(((progress.completed_files as f64 + current) / total_files as f64).clamp(0.0, 1.0))
}

#[cfg(test)]
mod tests {
    use super::{BAR_WIDTH, bundle_fraction, file_fraction, percentage, progress_bar};
    use crate::domain::DownloadProgress;

    fn sample() -> DownloadProgress {
        DownloadProgress {
            downloaded_bytes: 512,
            total_bytes: Some(1024),
            speed_bps: 2048,
            completed_files: 1,
            total_files: 5,
            current_file_bytes: 60,
            current_file_total: Some(100),
        }
    }

    #[test]
    fn bar_clamps_fractions_and_caps_partial_fills() {
        assert_eq!(progress_bar(0.0, BAR_WIDTH), "▱▱▱▱▱▱▱▱▱▱");
        assert_eq!(progress_bar(0.5, BAR_WIDTH), "▰▰▰▰▰▱▱▱▱▱");
        // 99.6% rounds up to ten cells but must stay one short of full.
        assert_eq!(progress_bar(0.996, BAR_WIDTH), "▰▰▰▰▰▰▰▰▰▱");
        assert_eq!(progress_bar(1.0, BAR_WIDTH), "▰▰▰▰▰▰▰▰▰▰");
        assert_eq!(progress_bar(f64::NAN, BAR_WIDTH), "▱▱▱▱▱▱▱▱▱▱");
        assert_eq!(progress_bar(-0.5, BAR_WIDTH), "▱▱▱▱▱▱▱▱▱▱");
        assert_eq!(progress_bar(1.5, BAR_WIDTH), "▰▰▰▰▰▰▰▰▰▰");
        assert_eq!(progress_bar(0.5, 0), "");
    }

    #[test]
    fn percentage_caps_below_a_full_bar() {
        assert_eq!(percentage(0.0), 0);
        assert_eq!(percentage(0.32), 32);
        assert_eq!(percentage(0.996), 99);
        assert_eq!(percentage(1.0), 100);
        assert_eq!(percentage(1.5), 100);
        assert_eq!(percentage(f64::NAN), 0);
        assert_eq!(percentage(-0.5), 0);
    }

    #[test]
    fn file_fraction_requires_a_positive_total() {
        let half = sample();
        assert_eq!(file_fraction(&half), Some(0.5));
        let unknown = DownloadProgress {
            total_bytes: None,
            ..half
        };
        assert_eq!(file_fraction(&unknown), None);
        let zero = DownloadProgress {
            total_bytes: Some(0),
            ..half
        };
        assert_eq!(file_fraction(&zero), None);
        let over = DownloadProgress {
            downloaded_bytes: 2048,
            ..half
        };
        assert_eq!(file_fraction(&over), Some(1.0));
    }

    #[test]
    fn bundle_fraction_interpolates_across_members() {
        let base = sample();
        // (1 + 0.6) / 5 = 0.32
        assert_eq!(bundle_fraction(&base), Some(0.32));
        // Every member done: fully complete regardless of byte counts.
        let done = DownloadProgress {
            completed_files: 5,
            ..base
        };
        assert_eq!(bundle_fraction(&done), Some(1.0));
        // Unknown active-file total counts the current file as 0%.
        let chunked = DownloadProgress {
            current_file_total: None,
            ..base
        };
        assert_eq!(bundle_fraction(&chunked), Some(0.2));
        // Degenerate zero-file count: no fraction at all.
        let degenerate = DownloadProgress {
            total_files: 0,
            ..base
        };
        assert_eq!(bundle_fraction(&degenerate), None);
    }
}
