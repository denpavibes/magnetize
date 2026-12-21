//! Build metadata baked in at compile time — the package version and the
//! UTC build timestamp stamped by `build.rs` — plus the compact uptime
//! formatter shared by the `/version` command and the bot UI.

use std::time::Duration;

/// Package version from `Cargo.toml`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// UTC build timestamp (`YYYY-MM-DD HH:MM:SS UTC`) stamped by `build.rs`.
pub const BUILD_DATE: &str = env!("MAGNETIZE_BUILD_DATE");

/// Formats `elapsed` as a compact human-readable uptime: `0s` / `45s` below
/// a minute, `12m 5s` below an hour, `3h 14m` below a day, and `2d 5h 10m`
/// beyond that — integer arithmetic only, no seconds past the day tier.
pub fn format_uptime(elapsed: Duration) -> String {
    let total = elapsed.as_secs();
    let (days, rest) = (total / 86_400, total % 86_400);
    let (hours, minutes, seconds) = (rest / 3600, (rest % 3600) / 60, rest % 60);
    match (days, hours, minutes) {
        (0, 0, 0) => format!("{seconds}s"),
        (0, 0, _) => format!("{minutes}m {seconds}s"),
        (0, _, _) => format!("{hours}h {minutes}m"),
        _ => format!("{days}d {hours}h {minutes}m"),
    }
}
