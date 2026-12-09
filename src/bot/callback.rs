//! Callback-query payload codec: `"<prefix>:<32-hex job id>"`. The longest
//! payload is `dx:` plus 32 hex characters = 35 bytes, comfortably under
//! Telegram's 64-byte callback-data limit.

use uuid::Uuid;

use crate::domain::JobId;

/// A decoded inline-keyboard action bound to a job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallbackAction {
    Pause(JobId),
    Resume(JobId),
    Refresh(JobId),
    Magnet(JobId),
    DeletePrompt(JobId),
    DeleteTorrent(JobId),
    DeleteAll(JobId),
    DeleteCancel(JobId),
    CancelPrompt(JobId),
    CancelConfirm(JobId),
    CancelAbort(JobId),
}

impl CallbackAction {
    pub fn job_id(&self) -> JobId {
        match *self {
            Self::Pause(id)
            | Self::Resume(id)
            | Self::Refresh(id)
            | Self::Magnet(id)
            | Self::DeletePrompt(id)
            | Self::DeleteTorrent(id)
            | Self::DeleteAll(id)
            | Self::DeleteCancel(id)
            | Self::CancelPrompt(id)
            | Self::CancelConfirm(id)
            | Self::CancelAbort(id) => id,
        }
    }

    /// Serializes to the wire payload (`<= 35 bytes`).
    pub fn encode(&self) -> String {
        format!("{}:{}", self.prefix(), self.job_id().simple())
    }

    fn prefix(&self) -> &'static str {
        match self {
            Self::Pause(_) => "p",
            Self::Resume(_) => "r",
            Self::Refresh(_) => "f",
            Self::Magnet(_) => "m",
            Self::DeletePrompt(_) => "d",
            Self::DeleteTorrent(_) => "dt",
            Self::DeleteAll(_) => "da",
            Self::DeleteCancel(_) => "dx",
            Self::CancelPrompt(_) => "c",
            Self::CancelConfirm(_) => "cc",
            Self::CancelAbort(_) => "cx",
        }
    }

    /// Decodes a raw `callback_data` string, rejecting anything that is not
    /// a known prefix followed by exactly 32 hex characters.
    pub fn decode(raw: &str) -> Option<Self> {
        let (prefix, id) = raw.split_once(':')?;
        if id.len() != 32 {
            return None;
        }
        let job_id = Uuid::parse_str(id).ok()?;
        match prefix {
            "p" => Some(Self::Pause(job_id)),
            "r" => Some(Self::Resume(job_id)),
            "f" => Some(Self::Refresh(job_id)),
            "m" => Some(Self::Magnet(job_id)),
            "d" => Some(Self::DeletePrompt(job_id)),
            "dt" => Some(Self::DeleteTorrent(job_id)),
            "da" => Some(Self::DeleteAll(job_id)),
            "dx" => Some(Self::DeleteCancel(job_id)),
            "c" => Some(Self::CancelPrompt(job_id)),
            "cc" => Some(Self::CancelConfirm(job_id)),
            "cx" => Some(Self::CancelAbort(job_id)),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::CallbackAction;

    fn all_actions(id: uuid::Uuid) -> Vec<CallbackAction> {
        vec![
            CallbackAction::Pause(id),
            CallbackAction::Resume(id),
            CallbackAction::Refresh(id),
            CallbackAction::Magnet(id),
            CallbackAction::DeletePrompt(id),
            CallbackAction::DeleteTorrent(id),
            CallbackAction::DeleteAll(id),
            CallbackAction::DeleteCancel(id),
            CallbackAction::CancelPrompt(id),
            CallbackAction::CancelConfirm(id),
            CallbackAction::CancelAbort(id),
        ]
    }

    #[test]
    fn encode_decode_round_trips_every_action() {
        let id = uuid::Uuid::new_v4();
        for action in all_actions(id) {
            let encoded = action.encode();
            assert!(encoded.len() <= 64, "payload exceeds 64 bytes: {encoded}");
            assert_eq!(CallbackAction::decode(&encoded), Some(action));
        }
    }

    #[test]
    fn encode_uses_compact_prefixed_payloads() {
        let id = uuid::Uuid::new_v4();
        let hex = id.simple().to_string();
        assert_eq!(CallbackAction::Pause(id).encode(), format!("p:{hex}"));
        assert_eq!(
            CallbackAction::DeleteTorrent(id).encode(),
            format!("dt:{hex}")
        );
        assert_eq!(CallbackAction::DeleteAll(id).encode(), format!("da:{hex}"));
        assert_eq!(
            CallbackAction::DeleteCancel(id).encode(),
            format!("dx:{hex}")
        );
        assert_eq!(
            CallbackAction::CancelPrompt(id).encode(),
            format!("c:{hex}")
        );
        assert_eq!(
            CallbackAction::CancelConfirm(id).encode(),
            format!("cc:{hex}")
        );
        assert_eq!(
            CallbackAction::CancelAbort(id).encode(),
            format!("cx:{hex}")
        );
    }

    #[test]
    fn decode_rejects_malformed_payloads() {
        let id = uuid::Uuid::new_v4();
        let hex = id.simple().to_string();
        for raw in [
            "",
            "garbage",
            "p:notahexidentifier1234567890ab",
            &format!("p:{}", &hex[..31]),
            &format!("p:{}0", hex),
            &format!("zz:{hex}"),
            &format!("d:{hex}x"),
        ] {
            assert_eq!(
                CallbackAction::decode(raw),
                None,
                "'{raw}' should not decode"
            );
        }
    }

    #[test]
    fn decode_distinguishes_d_from_dt_da_dx_prefixes() {
        let id = uuid::Uuid::new_v4();
        let hex = id.simple().to_string();
        assert_eq!(
            CallbackAction::decode(&format!("d:{hex}")),
            Some(CallbackAction::DeletePrompt(id))
        );
        assert_eq!(
            CallbackAction::decode(&format!("dt:{hex}")),
            Some(CallbackAction::DeleteTorrent(id))
        );
        assert_eq!(
            CallbackAction::decode(&format!("da:{hex}")),
            Some(CallbackAction::DeleteAll(id))
        );
        assert_eq!(
            CallbackAction::decode(&format!("dx:{hex}")),
            Some(CallbackAction::DeleteCancel(id))
        );
        assert_eq!(
            CallbackAction::decode(&format!("c:{hex}")),
            Some(CallbackAction::CancelPrompt(id))
        );
        assert_eq!(
            CallbackAction::decode(&format!("cc:{hex}")),
            Some(CallbackAction::CancelConfirm(id))
        );
        assert_eq!(
            CallbackAction::decode(&format!("cx:{hex}")),
            Some(CallbackAction::CancelAbort(id))
        );
    }
}
