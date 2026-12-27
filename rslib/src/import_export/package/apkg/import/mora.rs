// Copyright: Mora contributors
// License: GNU AGPL, version 3 or later; http://www.gnu.org/licenses/agpl.html

//! Mora: importing an Anki package into a user's server collection.
//!
//! The merge itself is Anki's own import. What differs from the desktop:
//!
//! - The package comes from a stranger and is unpacked on a shared server, so
//!   it is read through once with limits before anything trusts it. A bad
//!   package is told apart from a failure of ours: the first is found before
//!   the user's collection is touched.
//! - Media go to the server's media folder and media database, which Anki
//!   clients sync from, instead of the desktop's.
//! - A media name taken by another file, also one that differs in letter
//!   case only, always gets a new name: a file in use is never overwritten.

use std::collections::HashMap;
use std::collections::HashSet;
use std::fs;
use std::fs::File;
use std::io;
use std::io::Read;
use std::panic::catch_unwind;
use std::panic::AssertUnwindSafe;
use std::path::Path;

use serde::Serialize;
use tempfile::tempdir;
use zip::ZipArchive;

use super::super::super::meta::MetaExt;
use super::media::MediaUseMap;
use super::Context;
use crate::import_export::gather::ExchangeData;
use crate::import_export::package::media::extract_media_entries;
use crate::import_export::package::media::MediaCopier;
use crate::import_export::package::Meta;
use crate::import_export::package::UpdateCondition;
use crate::import_export::ImportError;
use crate::import_export::NoteLog;
use crate::media::files::sha1_of_file;
use crate::media::MediaManager;
use crate::prelude::*;
use crate::progress::ThrottlingProgressHandler;
use crate::search::SearchNode;
use crate::sync::media::database::server::entry::mora::MoraMediaFile;
use crate::sync::media::database::server::ServerMediaDatabase;

/// How much a package may hold once unpacked.
#[derive(Debug, Clone, Copy)]
pub struct MoraPackageLimits {
    /// The collection inside the package.
    pub collection_bytes: u64,
    /// The collection and all media together.
    pub total_bytes: u64,
}

/// The list of media names; 16 MiB is some 200,000 files.
const MAX_MEDIA_LIST_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug)]
pub enum MoraPackageError {
    /// Not an Anki package, or a damaged one.
    Invalid(String),
    /// Made by a version of Anki newer than this rslib.
    TooNew,
    /// Over MoraPackageLimits.
    TooLarge,
    /// The package may be fine: the disk failed.
    Io(AnkiError),
}

/// A package that was read whole and holds a readable collection.
pub struct MoraPackage {
    archive: ZipArchive<File>,
    meta: Meta,
    data: ExchangeData,
}

/// What an import changed.
#[derive(Debug, Serialize)]
pub struct MoraImport {
    pub cards_added: u32,
    pub notes_added: u32,
    pub notes_updated: u32,
    /// Notes of the package that the collection already had, left as they
    /// were.
    pub notes_unchanged: u32,
    /// Where the cards of the package's notes are now, by name.
    pub decks: Vec<MoraImportedDeck>,
}

#[derive(Debug, Serialize)]
pub struct MoraImportedDeck {
    pub id: i64,
    pub name: String,
}

impl MoraPackage {
    /// Reads an `.apkg`, or a `.colpkg`: a whole collection has the same
    /// form and is merged like a deck.
    pub fn open(path: &Path, limits: MoraPackageLimits) -> Result<Self, MoraPackageError> {
        // The parsers meet a stranger's file; one that panics is a bad file.
        catch_unwind(AssertUnwindSafe(|| Self::open_inner(path, limits)))
            .unwrap_or_else(|_| Err(MoraPackageError::Invalid("reading it panicked".into())))
    }

    fn open_inner(path: &Path, limits: MoraPackageLimits) -> Result<Self, MoraPackageError> {
        let file = anki_io::open_file(path).map_err(|e| MoraPackageError::Io(e.into()))?;
        let mut archive = ZipArchive::new(file).map_err(invalid)?;
        let meta = Meta::from_archive(&mut archive)?;
        check_size(&mut archive, &meta, limits)?;
        for entry in extract_media_entries(&meta, &mut archive)? {
            if archive.index_for_name(&entry.index.to_string()).is_none() {
                return Err(invalid("a media file is missing"));
            }
        }
        let data = ExchangeData::gather_from_archive(
            &mut archive,
            &meta,
            SearchNode::WholeCollection,
            &mut ThrottlingProgressHandler::new(Default::default()),
            // The author of the package chose what to put in it.
            true,
            true,
        )?;
        Ok(Self {
            archive,
            meta,
            data,
        })
    }
}

/// Reads every part of the package that an import would read, and counts what
/// comes out: sizes written in the file prove nothing.
fn check_size(
    archive: &mut ZipArchive<File>,
    meta: &Meta,
    limits: MoraPackageLimits,
) -> Result<(), MoraPackageError> {
    let mut left = limits.total_bytes;
    for index in 0..archive.len() {
        let mut file = archive.by_index(index).map_err(invalid)?;
        let name = file.name().map_err(invalid)?.into_owned();
        let limit = if name == meta.collection_filename() {
            limits.collection_bytes
        } else if name == "media" {
            MAX_MEDIA_LIST_BYTES
        } else if name.bytes().all(|b| b.is_ascii_digit()) {
            left
        } else {
            continue;
        }
        .min(left);
        let read = if meta.zstd_compressed() {
            let decoder = zstd::stream::read::Decoder::new(&mut file).map_err(invalid)?;
            io::copy(&mut decoder.take(limit + 1), &mut io::sink())
        } else {
            io::copy(&mut file.take(limit + 1), &mut io::sink())
        }
        .map_err(invalid)?;
        if read > limit {
            return Err(MoraPackageError::TooLarge);
        }
        left -= read;
    }
    Ok(())
}

fn invalid(reason: impl ToString) -> MoraPackageError {
    MoraPackageError::Invalid(reason.to_string())
}

impl From<AnkiError> for MoraPackageError {
    fn from(err: AnkiError) -> Self {
        match err {
            AnkiError::ImportError {
                source: ImportError::TooNew,
            } => MoraPackageError::TooNew,
            AnkiError::FileIoError { .. } => MoraPackageError::Io(err),
            other => invalid(format!("{other:?}")),
        }
    }
}

impl Collection {
    /// Merges the package by Anki's rules, in one transaction: a note the
    /// collection has is updated if the package has a newer one, review
    /// history and presets come along. Importing the same package again
    /// changes nothing. The schema stays, so clients get it all by a normal
    /// sync.
    pub(crate) fn mora_import_package(
        &mut self,
        package: MoraPackage,
        media_folder: &Path,
        media_db: &mut ServerMediaDatabase,
    ) -> Result<MoraImport> {
        // Context wants the desktop's media manager; nothing goes through it.
        let unused = tempdir()?;
        let media_manager =
            MediaManager::new(unused.path().join("media"), unused.path().join("db"))?;
        let progress = self.new_progress_handler();
        let cards_before = self.mora_card_count()?;
        let result = self.transact(Op::Import, |col| {
            let usn = col.usn()?;
            Context {
                target_col: col,
                merge_notetypes: false,
                update_notes: UpdateCondition::IfNewer,
                update_notetypes: UpdateCondition::IfNewer,
                media_manager,
                archive: package.archive,
                meta: package.meta,
                data: package.data,
                usn,
                progress,
            }
            .mora_import(media_folder, media_db)
        });
        // Nobody undoes on the server.
        self.discard_undo_and_study_queues();
        let log = result?.output;
        Ok(MoraImport {
            cards_added: self.mora_card_count()?.saturating_sub(cards_before),
            notes_added: log.new.len() as u32,
            notes_updated: log.updated.len() as u32,
            notes_unchanged: (log.duplicate.len() + log.conflicting.len()) as u32,
            decks: self.mora_decks_of(&log)?,
        })
    }

    fn mora_card_count(&self) -> Result<u32> {
        Ok(self
            .storage
            .db
            .query_row("select count() from cards", [], |row| row.get(0))?)
    }

    fn mora_decks_of(&mut self, log: &NoteLog) -> Result<Vec<MoraImportedDeck>> {
        let mut decks = HashSet::new();
        for note in log.new.iter().chain(&log.updated).chain(&log.duplicate) {
            let nid = NoteId(note.id.as_ref().map(|id| id.nid).unwrap_or_default());
            for card in self.storage.all_cards_of_note(nid)? {
                decks.insert(card.original_or_current_deck_id());
            }
        }
        let mut found = vec![];
        for did in decks {
            if let Some(deck) = self.get_deck(did)? {
                found.push(MoraImportedDeck {
                    id: did.0,
                    name: deck.human_name(),
                });
            }
        }
        found.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(found)
    }
}

impl Context<'_> {
    /// import() with the server's media.
    fn mora_import(
        &mut self,
        media_folder: &Path,
        media_db: &mut ServerMediaDatabase,
    ) -> Result<NoteLog> {
        let notetypes = self
            .data
            .notes
            .iter()
            .map(|n| (n.id, n.notetype_id))
            .collect();
        let mut media_map = self.mora_prepare_media(media_db.mora_checksums()?)?;
        let note_imports = self.import_notes_and_notetypes(&mut media_map)?;
        let imported_decks = self.import_decks_and_configs()?;
        self.import_cards_and_revlog(
            &note_imports.id_map,
            &notetypes,
            &note_imports.remapped_templates,
            &imported_decks,
        )?;
        // Before the collection is committed: a crash in between leaves files
        // that no card uses, not cards without files.
        let files = self.mora_copy_media(&mut media_map, media_folder)?;
        media_db.mora_register_files(files)?;
        Ok(note_imports.log)
    }

    fn mora_prepare_media(&mut self, existing: HashMap<String, Vec<u8>>) -> Result<MediaUseMap> {
        let folded: HashMap<String, &String> =
            existing.keys().map(|k| (k.to_lowercase(), k)).collect();
        let mut media_map = MediaUseMap::default();
        for mut entry in extract_media_entries(&self.meta, &mut self.archive)? {
            let taken_by = folded.get(&entry.name.to_lowercase()).copied();
            if entry.is_static() {
                // Named by templates, which are not rewritten: as in Anki,
                // the file that is there stays.
                if taken_by.is_none() {
                    media_map.unchecked.push(entry);
                }
                continue;
            }
            let Some(taken_by) = taken_by else {
                media_map.add_checked(entry.name.clone(), entry);
                continue;
            };
            entry.ensure_sha1_set(&mut self.archive)?;
            let same_file = *taken_by == entry.name
                && existing[taken_by].as_slice() == entry.sha1.unwrap_or_default().as_slice();
            if !same_file {
                let original_name = entry.uniquify_name();
                media_map.add_checked(original_name, entry);
            }
        }
        Ok(media_map)
    }

    fn mora_copy_media(
        &mut self,
        media_map: &mut MediaUseMap,
        media_folder: &Path,
    ) -> Result<Vec<MoraMediaFile>> {
        let mut copier = MediaCopier::new(false);
        let mut files = vec![];
        for entry in media_map.used_entries() {
            entry.copy_and_ensure_sha1_set(
                &mut self.archive,
                media_folder,
                &mut copier,
                self.meta.zstd_compressed(),
            )?;
            let path = entry.file_path(media_folder);
            files.push(MoraMediaFile {
                name: entry.name.clone(),
                size: fs::metadata(&path)?.len(),
                // Not the one the package claims: clients check it.
                sha1: sha1_of_file(&path)?.to_vec(),
            });
        }
        Ok(files)
    }
}
