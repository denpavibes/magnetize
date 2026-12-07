//! Wire deserialization and mapping of Transmission `torrent-get` entries.
//!
//! [`RawTorrent`] mirrors the daemon's camelCase wire fields defensively
//! (every field optional, negative integers saturating to `0` for the `u64`
//! statistics) and maps the legacy integer status codes onto the shared
//! [`TransmissionState`] domain enum.

use serde::Deserialize;
use serde_json::Value;

use crate::domain::{TorrentStatus, TransmissionState};
use crate::error::{MagnetizeError, Result};

/// Fields requested from the daemon on every `torrent-get` call.
pub(crate) const FIELDS: [&str; 10] = [
    "id",
    "hashString",
    "name",
    "status",
    "percentDone",
    "totalSize",
    "uploadedEver",
    "rateUpload",
    "peersConnected",
    "errorString",
];

/// Raw `torrent-get` entry exactly as the daemon serializes it.
#[derive(Deserialize)]
struct RawTorrent {
    #[serde(default)]
    id: i64,
    #[serde(default, rename = "hashString")]
    hash_string: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    status: i64,
    #[serde(default, rename = "percentDone")]
    percent_done: f64,
    #[serde(default, rename = "totalSize")]
    total_size: i64,
    #[serde(default, rename = "uploadedEver")]
    uploaded_ever: i64,
    #[serde(default, rename = "rateUpload")]
    rate_upload: i64,
    #[serde(default, rename = "peersConnected")]
    peers_connected: i64,
    #[serde(default, rename = "errorString")]
    error_string: String,
}

impl RawTorrent {
    /// Maps the wire entry onto the domain [`TorrentStatus`], normalizing the
    /// hash to lowercase and saturating negative statistics at zero.
    fn into_status(self) -> TorrentStatus {
        TorrentStatus {
            id: self.id,
            hash: self.hash_string.to_lowercase(),
            name: self.name,
            state: map_state(self.status),
            percent_done: self.percent_done,
            total_size: self.total_size.max(0) as u64,
            uploaded_ever: self.uploaded_ever.max(0) as u64,
            rate_upload: self.rate_upload.max(0) as u64,
            peers_connected: self.peers_connected,
            error_string: self.error_string,
        }
    }
}

/// Maps the legacy Transmission integer status codes onto [`TransmissionState`].
fn map_state(status: i64) -> TransmissionState {
    match status {
        0 => TransmissionState::Stopped,
        1 => TransmissionState::CheckWait,
        2 => TransmissionState::Checking,
        3 => TransmissionState::DownloadWait,
        4 => TransmissionState::Downloading,
        5 => TransmissionState::SeedWait,
        6 => TransmissionState::Seeding,
        other => TransmissionState::Unknown(other),
    }
}

/// Parses the `torrents` array out of a `torrent-get` reply. A reply without
/// a `"torrents"` array is a protocol violation, not an empty listing.
pub(crate) fn statuses(arguments: &Value) -> Result<Vec<TorrentStatus>> {
    let Some(Value::Array(items)) = arguments.get("torrents") else {
        return Err(MagnetizeError::Transmission(
            "torrent-get reply carried no 'torrents' array".into(),
        ));
    };
    let mut parsed = Vec::with_capacity(items.len());
    for item in items {
        let raw: RawTorrent = serde_json::from_value(item.clone()).map_err(|err| {
            MagnetizeError::Transmission(format!("malformed torrent-get entry: {err}"))
        })?;
        parsed.push(raw.into_status());
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::{FIELDS, map_state, statuses};
    use crate::domain::TransmissionState;
    use serde_json::json;

    #[test]
    fn fields_list_covers_every_domain_column() {
        assert_eq!(FIELDS.len(), 10);
        assert!(FIELDS.contains(&"hashString"));
        assert!(FIELDS.contains(&"errorString"));
    }

    #[test]
    fn maps_every_known_status_and_unknown_fallback() {
        let known = [
            TransmissionState::Stopped,
            TransmissionState::CheckWait,
            TransmissionState::Checking,
            TransmissionState::DownloadWait,
            TransmissionState::Downloading,
            TransmissionState::SeedWait,
            TransmissionState::Seeding,
        ];
        for (status, state) in known.into_iter().enumerate() {
            assert_eq!(map_state(status as i64), state);
        }
        assert_eq!(map_state(99), TransmissionState::Unknown(99));
    }

    #[test]
    fn parses_entries_and_defaults_missing_fields() {
        let arguments = json!({
            "torrents": [
                {
                    "id": 3,
                    "hashString": "ABCD",
                    "name": "job",
                    "status": 4,
                    "percentDone": 0.5,
                    "totalSize": -1,
                    "uploadedEver": -5,
                    "rateUpload": -2,
                    "peersConnected": 7,
                    "errorString": "tracker gave up"
                },
                { "id": 1 }
            ]
        });
        let parsed = statuses(&arguments).expect("parse entries");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].hash, "abcd");
        assert_eq!(parsed[0].state, TransmissionState::Downloading);
        assert_eq!(parsed[0].total_size, 0);
        assert_eq!(parsed[0].uploaded_ever, 0);
        assert_eq!(parsed[0].rate_upload, 0);
        assert_eq!(parsed[0].peers_connected, 7);
        assert_eq!(parsed[0].percent_done, 0.5);
        assert_eq!(parsed[0].error_string, "tracker gave up");
        assert_eq!(parsed[1].id, 1);
        assert_eq!(parsed[1].state, TransmissionState::Stopped);

        let missing = statuses(&json!({}));
        assert!(matches!(
            missing,
            Err(crate::error::MagnetizeError::Transmission(_))
        ));
        let non_array = statuses(&json!({ "torrents": "oops" }));
        assert!(matches!(
            non_array,
            Err(crate::error::MagnetizeError::Transmission(_))
        ));
    }
}
