// Copyright: Anki Software, LLC and contributors
// Modified for Mora (mora-core), 2026-12-27.
// License: GNU AGPL, version 3 or later; http://www.gnu.org/licenses/agpl.html

mod apkg;
mod colpkg;
mod media;
mod meta;

use anki_proto::import_export::media_entries::MediaEntry;
pub use anki_proto::import_export::ExportAnkiPackageOptions;
pub use anki_proto::import_export::ImportAnkiPackageOptions;
pub use anki_proto::import_export::ImportAnkiPackageUpdateCondition as UpdateCondition;
use anki_proto::import_export::MediaEntries;
pub use apkg::import::mora;
pub(crate) use apkg::NoteMeta;
pub(crate) use colpkg::export::export_colpkg_from_data;
pub use colpkg::import::import_colpkg;
pub use media::MediaIter;
pub use media::MediaIterEntry;
pub use media::MediaIterError;
use meta::Meta;
use meta::Version;
