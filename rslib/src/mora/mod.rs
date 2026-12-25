// Copyright: Mora contributors
// License: GNU AGPL, version 3 or later; http://www.gnu.org/licenses/agpl.html

//! Mora: the domain layer of mora-core over a user's server collection.
//!
//! The `mora-core` binary serves these as the `/core/v1` API
//! (`mora/api/core-api.yaml`). Code lives here when it needs parts of rslib
//! that are not public; the types serialize to the JSON of the contract.

pub mod history;
pub mod notes;
pub mod ops;
pub mod pack;
pub mod render;
pub mod settings;

use std::path::Path;
use std::path::PathBuf;

use chrono::DateTime;
use chrono::SecondsFormat;

use crate::media::files::normalize_filename;
use crate::media::files::sha1_of_data;
use crate::prelude::*;

/// What `GET /core/v1/collection` reports from inside the collection.
pub struct MoraCollectionInfo {
    pub created_at: TimestampSecs,
    pub note_count: u32,
    pub card_count: u32,
}

impl Collection {
    pub fn mora_collection_info(&mut self) -> Result<MoraCollectionInfo> {
        Ok(MoraCollectionInfo {
            created_at: self.storage.creation_stamp()?,
            note_count: self.storage.total_notes()?,
            card_count: self.storage.get_all_card_ids()?.len() as u32,
        })
    }

    /// Store the device's UTC offset, in minutes east of UTC, as Anki's
    /// `localOffset` (minutes west). The day boundary of a server collection
    /// follows it. Written only when it changed: the value is synced.
    pub fn mora_set_utc_offset(&mut self, mins_east: i32) -> Result<()> {
        let west = -mins_east;
        if self.get_configured_utc_offset() == Some(west) {
            return Ok(());
        }
        self.transact_no_undo(|col| col.set_configured_utc_offset(west))
    }
}

/// RFC 3339 in UTC with milliseconds, as the contract writes time.
pub fn mora_time(secs: i64) -> String {
    mora_time_millis(secs * 1000)
}

pub fn mora_time_millis(millis: i64) -> String {
    DateTime::from_timestamp_millis(millis)
        .unwrap_or_default()
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// sha1 of `data` as hex, the `ETag` of a media file.
pub fn mora_sha1_hex(data: &[u8]) -> String {
    hex::encode(sha1_of_data(data))
}

/// The file `name` of a media folder, or None if `name` is not one Anki
/// would store: empty, with a path in it, not NFC.
pub fn mora_media_path(folder: &Path, name: &str) -> Option<PathBuf> {
    let valid = !name.is_empty() && normalize_filename(name) == name;
    valid.then(|| folder.join(name))
}

/// A short opaque key that changes with `data`: `<prefix>_<16 hex digits>`.
pub fn mora_key(prefix: &str, data: &[u8]) -> String {
    let digest = sha1_of_data(data);
    format!("{prefix}_{}", hex::encode(&digest[..8]))
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn media_path_stays_in_the_folder() {
        let folder = Path::new("/media");
        for name in ["a.mp3", "_font.ttf", "\u{10d}aj & co.png"] {
            assert_eq!(mora_media_path(folder, name), Some(folder.join(name)));
        }
        for name in [
            "",
            ".",
            "..",
            "../a",
            "/etc/passwd",
            "a\\b",
            "a\0b",
            "c\u{30c}",
        ] {
            assert_eq!(mora_media_path(folder, name), None, "{name:?}");
        }
    }
}
