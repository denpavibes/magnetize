//! Pure-Rust build script: stamps `MAGNETIZE_BUILD_DATE` as a UTC
//! `YYYY-MM-DD HH:MM:SS UTC` string, honoring `SOURCE_DATE_EPOCH` for
//! reproducible builds and falling back to the system clock. Zero build
//! dependencies, zero subprocesses.

use std::time::{SystemTime, UNIX_EPOCH};

fn main() {
    println!("cargo:rerun-if-env-changed=SOURCE_DATE_EPOCH");
    println!("cargo:rerun-if-changed=Cargo.toml");
    println!("cargo:rerun-if-changed=build.rs");

    let epoch: u64 = std::env::var("SOURCE_DATE_EPOCH")
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|elapsed| elapsed.as_secs())
                .unwrap_or(0)
        });

    let days = (epoch / 86_400) as i64;
    let seconds_of_day = epoch % 86_400;
    let (year, month, day) = civil_from_days(days);
    println!(
        "cargo:rustc-env=MAGNETIZE_BUILD_DATE={year:04}-{month:02}-{day:02} \
         {:02}:{:02}:{:02} UTC",
        seconds_of_day / 3600,
        (seconds_of_day % 3600) / 60,
        seconds_of_day % 60,
    );
}

/// Howard Hinnant's `civil_from_days`: the (year, month, day) for a day
/// count since 1970-01-01 (non-negative by construction).
fn civil_from_days(days: i64) -> (i64, u64, u64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u64;
    let month = (mp + if mp < 10 { 3 } else { -9 }) as u64;
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}
