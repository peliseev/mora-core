// Copyright: Mora contributors
// License: GNU AGPL, version 3 or later; http://www.gnu.org/licenses/agpl.html

//! Mora: media that the server itself adds to a user's folder, for Anki
//! clients to download with their next media sync.

use std::collections::HashMap;

use crate::error;
use crate::sync::media::database::server::ServerMediaDatabase;
use crate::sync::media::MAX_INDIVIDUAL_MEDIA_FILE_SIZE;
use crate::sync::media::MAX_MEDIA_FILENAME_LENGTH_SERVER;

/// A file that is already in the media folder.
pub struct MoraMediaFile {
    pub name: String,
    pub size: u64,
    pub sha1: Vec<u8>,
}

impl ServerMediaDatabase {
    /// The sha1 of every file by its name.
    pub fn mora_checksums(&self) -> error::Result<HashMap<String, Vec<u8>>> {
        self.db
            .prepare("select fname, csum from media where size > 0")?
            .query_and_then([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect()
    }

    /// A file the sync protocol cannot carry (empty, too big, a name too
    /// long) is left out: the app still shows it, Anki clients do not get it.
    pub fn mora_register_files(&mut self, files: Vec<MoraMediaFile>) -> error::Result<()> {
        if files.is_empty() {
            return Ok(());
        }
        self.with_transaction(|db, meta| {
            for file in files {
                let size = file.size as usize;
                if size == 0
                    || size > MAX_INDIVIDUAL_MEDIA_FILE_SIZE
                    || file.name.len() > MAX_MEDIA_FILENAME_LENGTH_SERVER
                {
                    continue;
                }
                match db.get_nonempty_entry(&file.name)? {
                    Some(entry) if entry.sha1 == file.sha1 => {}
                    Some(mut entry) => {
                        db.replace_entry(meta, &mut entry, size, file.sha1)?;
                    }
                    None => {
                        db.add_entry(meta, file.name, size, file.sha1)?;
                    }
                }
            }
            Ok(())
        })?;
        Ok(())
    }
}
