//! Inline-keyboard builders: the per-phase job-card matrix and the two-step
//! delete confirmation, in the pure row form `wire` converts to teloxide.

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

/// Per-phase keyboard matrix for a job card.
pub fn job_keyboard(job: &JobRecord) -> InlineKeyboard {
    let id = job.id.simple().to_string();
    let pause = button("⏸ Pause", format!("p:{id}"));
    let resume = button("▶ Resume", format!("r:{id}"));
    let refresh = button("🔄 Refresh", format!("f:{id}"));
    let magnet = button("🧲 Magnet", format!("m:{id}"));
    let delete = button("🗑 Delete", format!("d:{id}"));
    let rows = match job.phase {
        JobPhase::Queued | JobPhase::Downloading => vec![vec![pause, refresh, delete]],
        JobPhase::Paused | JobPhase::Failed => vec![vec![resume, refresh, delete]],
        JobPhase::Hashing => vec![vec![refresh]],
        JobPhase::Seeding => vec![vec![pause, magnet, refresh, delete]],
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

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use uuid::Uuid;

    use super::{InlineKeyboard, delete_keyboard, job_keyboard};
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

    #[test]
    fn job_keyboard_matrix_follows_phase() {
        let expected = |hex: &str, prefixes: &[&str]| -> Vec<String> {
            prefixes
                .iter()
                .map(|prefix| format!("{prefix}:{hex}"))
                .collect()
        };
        let matrix: [(JobPhase, Vec<&str>); 6] = [
            (JobPhase::Queued, vec!["p", "f", "d"]),
            (JobPhase::Downloading, vec!["p", "f", "d"]),
            (JobPhase::Paused, vec!["r", "f", "d"]),
            (JobPhase::Failed, vec!["r", "f", "d"]),
            (JobPhase::Hashing, vec!["f"]),
            (JobPhase::Seeding, vec!["p", "m", "f", "d"]),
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
