//! Dependency-free RSS 2.0 renderer for completed, seeding torrents.
//!
//! Filters the job table down to fully seeded records carrying both an
//! `info_hash` and a `magnet_link`, orders them newest-first (`updated_at`
//! descending, `id` ascending as the deterministic tie-break), truncates to
//! `max_items`, and emits a minimal but valid RSS 2.0 document. Only the
//! five XML predefined entities are escaped — no DOM, no crate.

use chrono::{DateTime, Utc};

use crate::domain::{JobPhase, JobRecord};

/// Escapes the five XML predefined entities in `input`, for both element
/// text and attribute values.
pub fn escape_xml(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Renders the RSS 2.0 feed document for the seeded jobs in `jobs`.
///
/// Jobs without both an `info_hash` and a `magnet_link` are dropped, the
/// remainder is sorted newest-first with `id` ascending breaking ties, and at
/// most `max_items` are emitted.
pub fn render_feed(public_url: &str, jobs: &[JobRecord], max_items: usize) -> String {
    let mut selected: Vec<&JobRecord> = jobs
        .iter()
        .filter(|job| {
            job.phase == JobPhase::Seeding && job.info_hash.is_some() && job.magnet_link.is_some()
        })
        .collect();
    selected.sort_by(|a, b| {
        b.updated_at
            .cmp(&a.updated_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    selected.truncate(max_items);

    let mut xml = String::new();
    xml.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    xml.push_str("<rss version=\"2.0\"><channel>\n");
    xml.push_str("<title>Magnetize Feed</title>\n");
    xml.push_str(&format!("<link>{}</link>\n", escape_xml(public_url)));
    xml.push_str("<description>Completed trackerless torrents ready for download</description>\n");
    for job in &selected {
        xml.push_str(&render_item(job));
    }
    xml.push_str("</channel></rss>");
    xml
}

/// Renders one `<item>` element for a seeding job. The caller has already
/// guaranteed `info_hash` and `magnet_link` are present.
fn render_item(job: &JobRecord) -> String {
    let magnet = job.magnet_link.as_deref().unwrap_or_default();
    let info_hash = job.info_hash.as_deref().unwrap_or_default();
    let size = job.total_bytes.unwrap_or(job.downloaded_bytes);
    let pub_date: DateTime<Utc> = job.updated_at;
    let mut item = String::new();
    item.push_str("<item>\n");
    item.push_str(&format!("<title>{}</title>\n", escape_xml(&job.name)));
    item.push_str(&format!("<link>{}</link>\n", escape_xml(magnet)));
    item.push_str(&format!(
        "<guid isPermaLink=\"false\">{}</guid>\n",
        escape_xml(info_hash)
    ));
    item.push_str(&format!("<pubDate>{}</pubDate>\n", pub_date.to_rfc2822()));
    item.push_str(&format!(
        "<enclosure url=\"{}\" length=\"{size}\" type=\"application/x-bittorrent\" />\n",
        escape_xml(magnet)
    ));
    item.push_str("</item>\n");
    item
}
