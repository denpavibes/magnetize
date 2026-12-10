//! Inline-keyboard builders: the per-phase job-card matrix (Cancel while
//! pre-seeding, Delete once a torrent exists), the two-step delete
//! confirmation, and the cancel confirmation, in the pure row form `wire`
//! converts to teloxide.

use crate::domain::{JobId, JobPhase, JobRecord};

/// One inline-keyboard button.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineButton {
    pub text: String,
    pub data: String,
}

/// A row-structured inline keyboard, converted to teloxide types in `wire`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct InlineKeyboard {
    pub rows: Vec<Vec<InlineButton>>,
}

fn button(text: &str, data: String) -> InlineButton {
    InlineButton {
        text: text.to_owned(),
        data,
    }
}

/// Per-phase keyboard matrix for a job card. Pre-seeding jobs (no info hash
/// yet) end in Cancel instead of Delete: there is no torrent to remove from
/// Transmission, only staged files to purge.
pub fn job_keyboard(job: &JobRecord) -> InlineKeyboard {
    let id = job.id.simple().to_string();
    let pause = button("⏸ Pause", format!("p:{id}"));
    let resume = button("▶ Resume", format!("r:{id}"));
    let refresh = button("🔄 Refresh", format!("f:{id}"));
    let magnet = button("🧲 Magnet", format!("m:{id}"));
    let last = if job.info_hash.is_none() {
        button("❌ Cancel", format!("c:{id}"))
    } else {
        button("🗑 Delete", format!("d:{id}"))
    };
    let rows = match job.phase {
        JobPhase::Queued | JobPhase::Downloading => vec![vec![pause, refresh, last]],
        JobPhase::Paused | JobPhase::Failed => vec![vec![resume, refresh, last]],
        JobPhase::Hashing => vec![vec![refresh]],
        JobPhase::Seeding => vec![vec![pause, magnet, refresh, last]],
    };
    InlineKeyboard { rows }
}

/// Two-step delete confirmation: keep files, remove files, or back out.
pub fn delete_keyboard(job_id: JobId) -> InlineKeyboard {
    let id = job_id.simple().to_string();
    InlineKeyboard {
        rows: vec![vec![
            button("🗑 Torrent Only", format!("dt:{id}")),
            button("🗑 Torrent + Files", format!("da:{id}")),
            button("↩ Cancel", format!("dx:{id}")),
        ]],
    }
}

/// Pre-seeding cancel confirmation: confirm the cancel (purging the staged
/// partial files) or keep the download.
pub fn cancel_confirm_keyboard(job_id: JobId) -> InlineKeyboard {
    let id = job_id.simple().to_string();
    InlineKeyboard {
        rows: vec![vec![
            button("❌ Confirm Cancel", format!("cc:{id}")),
            button("↩ Keep", format!("cx:{id}")),
        ]],
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use uuid::Uuid;

    use super::{InlineKeyboard, cancel_confirm_keyboard, delete_keyboard, job_keyboard};
    use crate::domain::{JobPhase, JobRecord};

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

    fn payloads(kb: &InlineKeyboard) -> Vec<String> {
        kb.rows
            .iter()
            .flatten()
            .map(|button| button.data.clone())
            .collect()
    }

    fn seeded(phase: JobPhase) -> JobRecord {
        let mut record = job(phase);
        record.info_hash = Some("abcd".to_owned());
        record
    }

    fn expected(hex: &str, prefixes: &[&str]) -> Vec<String> {
        prefixes
            .iter()
            .map(|prefix| format!("{prefix}:{hex}"))
            .collect()
    }

    #[test]
    fn job_keyboard_matrix_follows_phase() {
        // Pre-seeding (no info hash yet): Cancel replaces Delete.
        let matrix: [(JobPhase, Vec<&str>); 5] = [
            (JobPhase::Queued, vec!["p", "f", "c"]),
            (JobPhase::Downloading, vec!["p", "f", "c"]),
            (JobPhase::Paused, vec!["r", "f", "c"]),
            (JobPhase::Failed, vec!["r", "f", "c"]),
            (JobPhase::Hashing, vec!["f"]),
        ];
        for (phase, prefixes) in matrix {
            let record = job(phase);
            let hex = record.id.simple().to_string();
            assert_eq!(
                payloads(&job_keyboard(&record)),
                expected(&hex, &prefixes),
                "{phase}"
            );
        }
    }

    #[test]
    fn job_keyboard_restores_delete_once_a_torrent_exists() {
        let matrix: [(JobPhase, Vec<&str>); 3] = [
            (JobPhase::Seeding, vec!["p", "m", "f", "d"]),
            (JobPhase::Paused, vec!["r", "f", "d"]),
            (JobPhase::Failed, vec!["r", "f", "d"]),
        ];
        for (phase, prefixes) in matrix {
            let record = seeded(phase);
            let hex = record.id.simple().to_string();
            assert_eq!(
                payloads(&job_keyboard(&record)),
                expected(&hex, &prefixes),
                "{phase}"
            );
        }
    }

    #[test]
    fn cancel_confirm_keyboard_offers_confirm_and_keep() {
        let id = Uuid::new_v4();
        let hex = id.simple().to_string();
        assert_eq!(
            payloads(&cancel_confirm_keyboard(id)),
            [format!("cc:{hex}"), format!("cx:{hex}")]
        );
    }

    #[test]
    fn delete_keyboard_offers_all_three_outcomes() {
        let id = Uuid::new_v4();
        let hex = id.simple().to_string();
        assert_eq!(
            payloads(&delete_keyboard(id)),
            [
                format!("dt:{hex}"),
                format!("da:{hex}"),
                format!("dx:{hex}")
            ]
        );
    }
}
