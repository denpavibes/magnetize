//! Minimal pure-Rust bencode encoder for v1 torrent metainfo.
//!
//! Dictionary keys are raw byte strings ordered by `BTreeMap<Vec<u8>, _>`,
//! which sorts in raw lexicographic byte order exactly as the BitTorrent
//! spec requires (not by Unicode collation).

use std::collections::BTreeMap;

/// A bencode value: integer, byte string, list, or dictionary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Bencode {
    /// Bencode integer, encoded as `i<int>e`.
    Int(i64),
    /// Bencode byte string, encoded as `<len>:<bytes>`.
    Bytes(Vec<u8>),
    /// Bencode list, encoded as `l<items>e`.
    List(Vec<Bencode>),
    /// Bencode dictionary, encoded as `d<key><value>...e` with keys sorted
    /// in raw byte order.
    Dict(BTreeMap<Vec<u8>, Bencode>),
}

impl Bencode {
    /// Wraps an integer value.
    pub fn int(value: i64) -> Self {
        Self::Int(value)
    }

    /// Wraps a byte string value.
    pub fn bytes(value: impl Into<Vec<u8>>) -> Self {
        Self::Bytes(value.into())
    }

    /// Wraps a UTF-8 string as a byte string value.
    pub fn text(value: &str) -> Self {
        Self::Bytes(value.as_bytes().to_vec())
    }

    /// Wraps a list of values.
    pub fn list(items: Vec<Bencode>) -> Self {
        Self::List(items)
    }

    /// Builds a dictionary from key/value pairs; duplicate keys collapse and
    /// the map is kept sorted by raw byte order.
    pub fn dict(entries: Vec<(Vec<u8>, Bencode)>) -> Self {
        Self::Dict(entries.into_iter().collect())
    }

    /// Encodes `self` into a fresh bencode byte vector.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.encode_into(&mut out);
        out
    }

    fn encode_into(&self, out: &mut Vec<u8>) {
        match self {
            Self::Int(value) => {
                out.push(b'i');
                out.extend_from_slice(value.to_string().as_bytes());
                out.push(b'e');
            }
            Self::Bytes(bytes) => {
                out.extend_from_slice(bytes.len().to_string().as_bytes());
                out.push(b':');
                out.extend_from_slice(bytes);
            }
            Self::List(items) => {
                out.push(b'l');
                for item in items {
                    item.encode_into(out);
                }
                out.push(b'e');
            }
            Self::Dict(entries) => {
                out.push(b'd');
                for (key, value) in entries {
                    encode_key(out, key);
                    value.encode_into(out);
                }
                out.push(b'e');
            }
        }
    }
}
/// Encodes a dictionary key as a bencode byte string without cloning it.
fn encode_key(out: &mut Vec<u8>, key: &[u8]) {
    out.extend_from_slice(key.len().to_string().as_bytes());
    out.push(b':');
    out.extend_from_slice(key);
}
