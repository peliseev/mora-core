// Copyright: Mora contributors
// License: GNU AGPL, version 3 or later; http://www.gnu.org/licenses/agpl.html

//! The op log (`POST /core/v1/ops`): the single write path of the API.
//!
//! Each op runs in its own transaction. The object gets `mtime = at`, the
//! time of the action on the device, so that Anki on a desktop sees whose
//! change is later when it syncs. An object changed after `at` wins: the op
//! is `superseded` (an answer still goes into the review history).
//!
//! `op_id` is the idempotency key. Results are kept in `core.db` next to the
//! collection, attached to the collection's connection, and written in the
//! same transaction as the change. A repeat returns the first result; the
//! same `op_id` with another body (compared without `at`) is rejected.
//! The collection is in WAL mode, where SQLite commits the two files one
//! after the other: a crash exactly between them keeps the change without
//! its `op_id`, and a repeat of that op is applied again.
//!
//! An op that cannot be applied is `rejected`, whatever the reason: an error
//! for the whole batch makes the caller send it again, and an op that fails
//! each time would hold back every later op of the device. Only what may
//! pass on a retry (the database, the disk) fails the batch.

use std::collections::BTreeMap;
use std::collections::HashSet;

use chrono::DateTime;
use rusqlite::OptionalExtension;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;

use super::settings::MoraNewSettings;
use super::settings::MoraSettingsChange;
use crate::card::CardQueue;
use crate::decks::NativeDeckName;
use crate::error::DbError;
use crate::error::DbErrorKind;
use crate::prelude::*;
use crate::scheduler::answering::MoraAnswer;
use crate::scheduler::answering::MoraAnswerOutcome;
use crate::scheduler::answering::Rating;
use anki_proto::notes::note_fields_check_response::State as NoteFieldsState;
use anki_proto::scheduler::bury_or_suspend_cards_request::Mode as BuryOrSuspendMode;

/// The schema name of `core.db` on the collection's connection.
const CORE_DB: &str = "mora_core";

/// An `at` further ahead of the core's clock than this is replaced by the
/// core's time: a wrong device clock must not win every later change.
const MAX_CLOCK_AHEAD_MS: i64 = 60_000;

/// Anki's own limit of new cards and reviews per day.
const MAX_PER_DAY: u32 = 9999;

/// Outside of it a deck is either not learned or a burden; Anki's own screen
/// allows more.
const DESIRED_RETENTION: std::ops::RangeInclusive<f64> = 0.8..=0.95;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct MoraOpResult {
    pub op_id: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card_ids: Option<Vec<i64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deck_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deck_settings: Option<MoraSettingsChange>,
}

/// What an op did, before the op id is attached.
#[derive(Default)]
struct Outcome {
    status: &'static str,
    reason: Option<&'static str>,
    note_id: Option<i64>,
    card_ids: Option<Vec<i64>>,
    deck_id: Option<i64>,
    deck_settings: Option<MoraSettingsChange>,
}

impl Outcome {
    fn applied() -> Self {
        Outcome {
            status: "applied",
            ..Default::default()
        }
    }

    fn superseded() -> Self {
        Outcome {
            status: "superseded",
            reason: Some("changed_later"),
            ..Default::default()
        }
    }

    fn rejected(reason: &'static str) -> Self {
        Outcome {
            status: "rejected",
            reason: Some(reason),
            ..Default::default()
        }
    }

    fn with_id(self, op_id: &str) -> MoraOpResult {
        MoraOpResult {
            op_id: op_id.to_string(),
            status: self.status.to_string(),
            reason: self.reason.map(str::to_string),
            note_id: self.note_id,
            card_ids: self.card_ids,
            deck_id: self.deck_id,
            deck_settings: self.deck_settings,
        }
    }
}

/// Every field any op type may carry; which are required depends on
/// `type`.
#[derive(Deserialize)]
struct RawOp {
    #[serde(rename = "type")]
    kind: String,
    card_id: Option<i64>,
    card_ref: Option<CardRef>,
    rating: Option<String>,
    taken_ms: Option<u64>,
    flag: Option<u8>,
    notetype_id: Option<i64>,
    deck_id: Option<i64>,
    fields: Option<BTreeMap<String, String>>,
    tags: Option<Vec<String>>,
    note_id: Option<i64>,
    name: Option<String>,
    new_per_day: Option<u32>,
    reviews_per_day: Option<u32>,
    desired_retention: Option<f64>,
}

#[derive(Deserialize)]
struct CardRef {
    note_guid: String,
    ord: u16,
}

/// An op that cannot be applied: becomes a `rejected` result.
struct Reject(&'static str);

impl Collection {
    /// Apply ops in order, each in its own transaction, with a result per
    /// op. Each op is a JSON object with at least `op_id`, `type` and `at`
    /// (RFC 3339); the caller checks that much.
    pub fn mora_apply_ops(&mut self, ops: &[Value]) -> Result<Vec<MoraOpResult>> {
        self.mora_attach_core_db()?;
        // As Anki before study: a rollover after the ops would unbury what
        // they bury.
        let timing = self.timing_today()?;
        self.unbury_if_day_rolled_over(timing)?;
        // Moves on with each `at`, see effective_at().
        let mut now = TimestampMillis::now();
        ops.iter()
            .map(|op| {
                let result = self.mora_apply_op(op, &mut now);
                // Nobody undoes on the server; the steps would keep whole
                // deleted decks in memory.
                self.discard_undo_and_study_queues();
                result
            })
            .collect()
    }

    fn mora_apply_op(&mut self, op: &Value, now: &mut TimestampMillis) -> Result<MoraOpResult> {
        let sent_id = op["op_id"].as_str().unwrap_or_default();
        let mut result = self.mora_apply_op_once(&sent_id.to_ascii_lowercase(), op, now)?;
        result.op_id = sent_id.to_string();
        Ok(result)
    }

    fn mora_apply_op_once(
        &mut self,
        op_id: &str,
        op: &Value,
        now: &mut TimestampMillis,
    ) -> Result<MoraOpResult> {
        let body = canonical_body(op);
        if let Some((seen_body, result)) = self.mora_seen_op(op_id)? {
            return Ok(if seen_body == body {
                result
            } else {
                Outcome::rejected("op_id_reused").with_id(op_id)
            });
        }
        let at = op["at"]
            .as_str()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|t| t.timestamp_millis())
            // Before 1970 there are no valid mtimes or review ids.
            .filter(|ms| *ms > 0)
            .map(|ms| effective_at(ms, now));
        let parsed = serde_json::from_value::<RawOp>(op.clone()).ok();
        let (Some(at), Some(parsed)) = (at, parsed) else {
            return self.mora_record(op_id, &body, Outcome::rejected("invalid"));
        };
        let Some(kind) = undo_op(&parsed.kind) else {
            return self.mora_record(op_id, &body, Outcome::rejected("invalid"));
        };
        let mut rejected = None;
        let res = self.transact(kind, |col| {
            let outcome = match col.mora_op_inner(&parsed, at) {
                Ok(res) => res,
                Err(OpError::Anki(e)) => return Err(e),
                Err(OpError::Reject(Reject(reason))) => {
                    rejected = Some(reason);
                    // Any error rolls the transaction back.
                    return Err(AnkiError::Interrupted);
                }
            };
            let result = outcome.with_id(op_id);
            col.mora_store_op(op_id, &body, &result)?;
            Ok(result)
        });
        let reason = match (res, rejected) {
            (Ok(out), _) => return Ok(out.output),
            (Err(_), Some(reason)) => reason,
            (Err(e), None) => match e {
                AnkiError::DbError { ref source } if !fails_every_time(source) => return Err(e),
                AnkiError::FileIoError { .. }
                | AnkiError::Interrupted
                | AnkiError::CollectionNotOpen => return Err(e),
                AnkiError::NotFound { .. } => "not_found",
                AnkiError::InvalidInput { .. } => "invalid",
                // A filtered parent deck, a broken template, bad FSRS
                // parameters: worth a look in the log.
                other => {
                    eprintln!(
                        "mora-core: op {op_id} ({}) rejected: {other:?}",
                        parsed.kind
                    );
                    "invalid"
                }
            },
        };
        self.mora_record(op_id, &body, Outcome::rejected(reason))
    }

    fn mora_op_inner(&mut self, op: &RawOp, at: TimestampMillis) -> OpResult {
        let at_secs = at.as_secs();
        match op.kind.as_str() {
            "card.answer" => {
                let card = self.mora_op_card(op)?;
                let rating = match op.rating.as_deref() {
                    Some("again") => Rating::Again,
                    Some("hard") => Rating::Hard,
                    Some("good") => Rating::Good,
                    Some("easy") => Rating::Easy,
                    _ => return reject("invalid"),
                };
                let taken = op.taken_ms.ok_or(Reject("invalid"))?;
                let outcome = self.mora_answer_card_at_undoable(&MoraAnswer {
                    card_id: card.id,
                    rating,
                    answered_at: at,
                    milliseconds_taken: taken.min(u32::MAX as u64) as u32,
                })?;
                Ok(match outcome {
                    MoraAnswerOutcome::Applied => Outcome::applied(),
                    MoraAnswerOutcome::ChangedLater => Outcome::superseded(),
                })
            }
            "card.bury" | "card.suspend" | "card.unsuspend" | "card.flag" => {
                let card = self.mora_op_card(op)?;
                if card.mtime > at_secs {
                    return Ok(Outcome::superseded());
                }
                let original = card.clone();
                match op.kind.as_str() {
                    "card.bury" => {
                        // A bury lasts until the end of its day.
                        if at_secs < self.mora_day_start()? {
                            return Ok(Outcome::applied());
                        }
                        self.bury_or_suspend_cards_inner(vec![card], BuryOrSuspendMode::BuryUser)?;
                    }
                    "card.suspend" => {
                        self.bury_or_suspend_cards_inner(vec![card], BuryOrSuspendMode::Suspend)?;
                    }
                    "card.unsuspend" => {
                        if card.queue == CardQueue::Suspended {
                            self.unsuspend_or_unbury_searched_cards(vec![card])?;
                        }
                    }
                    _ => {
                        let flag = op.flag.filter(|f| *f < 8).ok_or(Reject("invalid"))?;
                        let mut card = card;
                        card.flags = (card.flags & !0b111) | flag;
                        if card.flags != original.flags {
                            let usn = self.usn()?;
                            self.update_card_inner(&mut card, original.clone(), usn)?;
                        }
                    }
                }
                self.mora_stamp_card(original, at_secs)?;
                Ok(Outcome::applied())
            }
            "note.add" => self.mora_note_add(op, at_secs),
            "note.update" => self.mora_note_update(op, at_secs),
            "deck.create" => self.mora_deck_create(op, at_secs),
            "deck.rename" => self.mora_deck_rename(op, at_secs),
            "deck.delete" => {
                let deck = self.mora_op_deck(op)?;
                if deck.mtime_secs > at_secs {
                    return Ok(Outcome::superseded());
                }
                let usn = self.usn()?;
                let children = self.storage.child_decks(&deck)?;
                self.remove_single_deck(&deck, usn)?;
                for child in children {
                    self.remove_single_deck(&child, usn)?;
                }
                Ok(Outcome::applied())
            }
            "deck.update_settings" => self.mora_deck_update_settings(op, at_secs),
            _ => reject("invalid"),
        }
    }

    fn mora_note_add(&mut self, op: &RawOp, at: TimestampSecs) -> OpResult {
        let (Some(ntid), Some(did), Some(fields)) = (op.notetype_id, op.deck_id, &op.fields) else {
            return reject("invalid");
        };
        let nt = self
            .get_notetype(NotetypeId(ntid))?
            .ok_or(Reject("not_found"))?;
        let deck = self.get_deck(DeckId(did))?.ok_or(Reject("not_found"))?;
        if deck.is_filtered() {
            return reject("invalid");
        }
        let mut note = nt.new_note();
        for (name, value) in fields {
            let ord = nt.get_field_ord(name).ok_or(Reject("unknown_field"))?;
            note.set_field(ord, value.as_str())?;
        }
        note.tags = op.tags.clone().unwrap_or_default();
        // As the Anki editor: an empty first field or a broken cloze is
        // refused, a duplicate is allowed.
        if !matches!(
            self.note_fields_check(&note)?,
            NoteFieldsState::Normal | NoteFieldsState::Duplicate
        ) {
            return reject("invalid");
        }
        if self.add_note_inner(&mut note, deck.id)? == 0 {
            return reject("invalid");
        }
        note.mtime = at;
        self.storage.update_note(&note)?;
        let card_ids = self
            .storage
            .all_card_ids_of_note_in_template_order(note.id)?;
        for &cid in &card_ids {
            let mut card = self.storage.get_card(cid)?.or_not_found(cid)?;
            card.mtime = at;
            self.storage.update_card(&card)?;
        }
        Ok(Outcome {
            note_id: Some(note.id.0),
            card_ids: Some(card_ids.into_iter().map(|c| c.0).collect()),
            ..Outcome::applied()
        })
    }

    fn mora_note_update(&mut self, op: &RawOp, at: TimestampSecs) -> OpResult {
        let nid = NoteId(op.note_id.ok_or(Reject("invalid"))?);
        let original = self.storage.get_note(nid)?.ok_or(Reject("not_found"))?;
        if original.mtime > at {
            return Ok(Outcome::superseded());
        }
        let nt = self
            .get_notetype(original.notetype_id)?
            .or_not_found(original.notetype_id)?;
        let mut note = original.clone();
        for (name, value) in op.fields.iter().flatten() {
            let ord = nt.get_field_ord(name).ok_or(Reject("unknown_field"))?;
            note.set_field(ord, value.as_str())?;
        }
        if let Some(tags) = &op.tags {
            note.tags = tags.clone();
        }
        self.update_note_inner(&mut note)?;
        let mut saved = self.storage.get_note(nid)?.or_not_found(nid)?;
        if saved.fields() != original.fields() || saved.tags != original.tags {
            saved.mtime = at;
            self.storage.update_note(&saved)?;
        } else if saved != original {
            // The same text and tags, written differently (tag order, say):
            // rslib saved it as a change made now.
            self.storage.update_note(&original)?;
        }
        Ok(Outcome::applied())
    }

    fn mora_deck_create(&mut self, op: &RawOp, at: TimestampSecs) -> OpResult {
        let name = mora_deck_name(op)?;
        if self.storage.get_deck_id(name.as_native_str())?.is_some() {
            return reject("already_exists");
        }
        let before = self.storage.get_all_decks()?;
        let mut deck = Deck::new_normal();
        deck.name = name;
        let usn = self.usn()?;
        self.add_deck_inner(&mut deck, usn)?;
        self.mora_stamp_changed_decks(before, at)?;
        Ok(Outcome {
            deck_id: Some(deck.id.0),
            ..Outcome::applied()
        })
    }

    fn mora_deck_rename(&mut self, op: &RawOp, at: TimestampSecs) -> OpResult {
        let original = self.mora_op_deck(op)?;
        let name = mora_deck_name(op)?;
        if original.mtime_secs > at {
            return Ok(Outcome::superseded());
        }
        match self.storage.get_deck_id(name.as_native_str())? {
            Some(did) if did != original.id => return reject("already_exists"),
            _ => {}
        }
        for child in self.storage.child_decks(&original)? {
            let mut new_name = child.name.clone();
            new_name.reparent(&original.name, &name);
            match self.storage.get_deck_id(new_name.as_native_str())? {
                Some(did) if did != child.id => return reject("already_exists"),
                _ => {}
            }
        }
        let before = self.storage.get_all_decks()?;
        let mut deck = original.clone();
        deck.name = name;
        let usn = self.usn()?;
        self.update_deck_inner(&mut deck, original, usn)?;
        self.mora_stamp_changed_decks(before, at)?;
        Ok(Outcome::applied())
    }

    fn mora_deck_update_settings(&mut self, op: &RawOp, at: TimestampSecs) -> OpResult {
        let deck = self.mora_op_deck(op)?;
        let nothing = op.new_per_day.is_none()
            && op.reviews_per_day.is_none()
            && op.desired_retention.is_none();
        let too_many = |v: Option<u32>| v.is_some_and(|v| v > MAX_PER_DAY);
        let bad_retention = op
            .desired_retention
            .is_some_and(|r| !DESIRED_RETENTION.contains(&r));
        if deck.is_filtered()
            || nothing
            || too_many(op.new_per_day)
            || too_many(op.reviews_per_day)
            || bad_retention
        {
            return reject("invalid");
        }
        let fsrs = self.get_config_bool(BoolKey::Fsrs);
        let new = MoraNewSettings {
            new_per_day: op.new_per_day,
            reviews_per_day: op.reviews_per_day,
            desired_retention: op.desired_retention.filter(|_| fsrs).map(|r| r as f32),
        };
        let Some(change) = self.mora_change_settings(deck, &new, at)? else {
            return Ok(Outcome::superseded());
        };
        Ok(Outcome {
            reason: (op.desired_retention.is_some() && !fsrs).then_some("fsrs_off"),
            deck_settings: Some(change),
            ..Outcome::applied()
        })
    }

    /// Stamps with `at` the decks that differ from `before` (all decks
    /// before the op): the op's own deck, renamed subdecks, new parents.
    fn mora_stamp_changed_decks(&mut self, before: Vec<Deck>, at: TimestampSecs) -> Result<()> {
        self.mora_stamp_decks(&before, at)?;
        let known: HashSet<DeckId> = before.into_iter().map(|d| d.id).collect();
        for mut deck in self.storage.get_all_decks()? {
            if !known.contains(&deck.id) {
                deck.mtime_secs = at;
                self.storage.update_deck(&deck)?;
                self.state.deck_cache.remove(&deck.id);
            }
        }
        Ok(())
    }

    fn mora_op_card(&mut self, op: &RawOp) -> std::result::Result<Card, OpError> {
        let card = match (op.card_id, &op.card_ref) {
            (Some(cid), None) => self.storage.get_card(CardId(cid))?,
            (None, Some(r)) => {
                let nid: Option<i64> = self
                    .storage
                    .db
                    .query_row(
                        "select id from notes where guid = ?1",
                        [&r.note_guid],
                        |row| row.get(0),
                    )
                    .optional()?;
                match nid {
                    Some(nid) => self.storage.get_card_by_ordinal(NoteId(nid), r.ord)?,
                    None => None,
                }
            }
            _ => return reject("invalid"),
        };
        card.ok_or(OpError::Reject(Reject("not_found")))
    }

    fn mora_op_deck(&mut self, op: &RawOp) -> std::result::Result<Deck, OpError> {
        let did = DeckId(op.deck_id.ok_or(Reject("invalid"))?);
        self.storage
            .get_deck(did)?
            .ok_or(OpError::Reject(Reject("not_found")))
    }

    /// The card as saved by the op, with `mtime = at`. `original` is the
    /// card before the op: an op that changed nothing leaves it as it was.
    fn mora_stamp_card(&mut self, original: Card, at: TimestampSecs) -> Result<()> {
        let mut card = self
            .storage
            .get_card(original.id)?
            .or_not_found(original.id)?;
        if card == original {
            return Ok(());
        }
        card.mtime = at;
        self.storage.update_card(&card)
    }

    // core.db
    //////////////////////////////////////////

    fn mora_attach_core_db(&mut self) -> Result<()> {
        let attached: i64 = self.storage.db.query_row(
            "select count(*) from pragma_database_list where name = ?1",
            [CORE_DB],
            |row| row.get(0),
        )?;
        if attached == 0 {
            let path = self.col_path.with_file_name("core.db");
            self.storage.db.execute(
                &format!("attach database ?1 as {CORE_DB}"),
                [path.to_string_lossy()],
            )?;
            self.storage.db.execute_batch(&format!(
                "create table if not exists {CORE_DB}.ops (
                    op_id text primary key not null,
                    body text not null,
                    result text not null,
                    applied_at integer not null
                ) without rowid"
            ))?;
        }
        Ok(())
    }

    fn mora_seen_op(&mut self, op_id: &str) -> Result<Option<(String, MoraOpResult)>> {
        let row: Option<(String, String)> = self
            .storage
            .db
            .query_row(
                &format!("select body, result from {CORE_DB}.ops where op_id = ?1"),
                [op_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        row.map(|(body, result)| Ok((body, serde_json::from_str(&result)?)))
            .transpose()
    }

    fn mora_store_op(&mut self, op_id: &str, body: &str, result: &MoraOpResult) -> Result<()> {
        self.storage.db.execute(
            &format!(
                "insert into {CORE_DB}.ops (op_id, body, result, applied_at) values (?1, ?2, ?3, ?4)"
            ),
            rusqlite::params![
                op_id,
                body,
                serde_json::to_string(result)?,
                TimestampSecs::now().0
            ],
        )?;
        Ok(())
    }

    /// A result for an op that changed nothing, kept outside a collection
    /// transaction so that the collection's mtime stays.
    fn mora_record(&mut self, op_id: &str, body: &str, outcome: Outcome) -> Result<MoraOpResult> {
        let result = outcome.with_id(op_id);
        self.mora_store_op(op_id, body, &result)?;
        Ok(result)
    }
}

enum OpError {
    Reject(Reject),
    Anki(AnkiError),
}

impl From<Reject> for OpError {
    fn from(r: Reject) -> Self {
        OpError::Reject(r)
    }
}

impl From<AnkiError> for OpError {
    fn from(e: AnkiError) -> Self {
        OpError::Anki(e)
    }
}

impl From<rusqlite::Error> for OpError {
    fn from(e: rusqlite::Error) -> Self {
        OpError::Anki(e.into())
    }
}

type OpResult = std::result::Result<Outcome, OpError>;

fn reject<T>(reason: &'static str) -> std::result::Result<T, OpError> {
    Err(OpError::Reject(Reject(reason)))
}

fn mora_deck_name(op: &RawOp) -> std::result::Result<NativeDeckName, OpError> {
    let name = op.name.as_deref().map(str::trim).unwrap_or_default();
    if name.is_empty() || name.split("::").any(|part| part.trim().is_empty()) {
        return reject("invalid");
    }
    Ok(NativeDeckName::from_human_name(name))
}

/// The time of the action, unless the device's clock is wrong. `now` is the
/// core's time, or the latest `at` of the batch if that is ahead of it: an
/// op whose time is replaced still comes after the ones before it.
fn effective_at(ms: i64, now: &mut TimestampMillis) -> TimestampMillis {
    let core_now = TimestampMillis::now().0;
    let at = if ms > core_now + MAX_CLOCK_AHEAD_MS {
        now.0.max(core_now)
    } else {
        ms
    };
    now.0 = now.0.max(at);
    TimestampMillis(at)
}

/// A database error that the same op meets on each retry: a broken
/// constraint or an unreadable row, not a locked file or a full disk.
fn fails_every_time(e: &DbError) -> bool {
    match e.kind {
        DbErrorKind::Utf8 | DbErrorKind::MissingEntity => true,
        DbErrorKind::Other => [
            "ConstraintViolation",
            "FromSqlConversionFailure",
            "InvalidColumnType",
            "InvalidType",
            "Utf8Error",
            "IntegralValueOutOfRange",
        ]
        .iter()
        .any(|name| e.info.contains(name)),
        _ => false,
    }
}

/// The undo kind of the op's transaction; None for an unknown type.
fn undo_op(kind: &str) -> Option<Op> {
    Some(match kind {
        "card.answer" => Op::AnswerCard,
        "card.bury" => Op::Bury,
        "card.suspend" => Op::Suspend,
        "card.unsuspend" => Op::UnburyUnsuspend,
        "card.flag" => Op::SetFlag,
        "note.add" => Op::AddNote,
        "note.update" => Op::UpdateNote,
        "deck.create" => Op::AddDeck,
        "deck.rename" => Op::RenameDeck,
        "deck.delete" => Op::RemoveDeck,
        "deck.update_settings" => Op::UpdateDeckConfig,
        _ => return None,
    })
}

/// The op as text with sorted keys, without `op_id` (the key itself) and
/// `at`: a retry may shift `at` (the gateway's clock correction) and must
/// still match.
fn canonical_body(op: &Value) -> String {
    let mut op = op.clone();
    if let Some(map) = op.as_object_mut() {
        map.remove("at");
        map.remove("op_id");
    }
    canonical(&op)
}

fn canonical(v: &Value) -> String {
    match v {
        Value::Object(map) => {
            let sorted: BTreeMap<&String, &Value> = map.iter().collect();
            let items: Vec<String> = sorted
                .into_iter()
                .map(|(k, v)| format!("{}:{}", Value::String(k.clone()), canonical(v)))
                .collect();
            format!("{{{}}}", items.join(","))
        }
        Value::Array(items) => {
            let items: Vec<String> = items.iter().map(canonical).collect();
            format!("[{}]", items.join(","))
        }
        other => other.to_string(),
    }
}

#[cfg(test)]
mod test {
    use serde_json::json;
    use tempfile::TempDir;

    use super::*;
    use crate::card::CardType;
    use crate::collection::CollectionBuilder;
    use crate::deckconfig::DeckConfig;
    use crate::deckconfig::DeckConfigId;
    use crate::search::SortMode;

    const HOUR: i64 = 3600;

    struct Ctx {
        _dir: TempDir,
        col: Collection,
        /// Cards and notes were made long before any op in the tests.
        old: TimestampSecs,
    }

    impl Ctx {
        fn new() -> Ctx {
            let dir = tempfile::tempdir().unwrap();
            let col = CollectionBuilder::new(dir.path().join("collection.anki2"))
                .set_server(true)
                .build()
                .unwrap();
            Ctx {
                _dir: dir,
                col,
                old: TimestampSecs(TimestampSecs::now().0 - 30 * 24 * HOUR),
            }
        }

        /// A Basic note in `deck`, with its card and note stamped `old`.
        fn note(&mut self, deck: &str, front: &str) -> (NoteId, CardId) {
            let mut deck = self.col.get_or_create_normal_deck(deck).unwrap();
            deck.mtime_secs = self.old;
            self.col.storage.update_deck(&deck).unwrap();
            let did = deck.id;
            let nt = self.col.get_notetype_by_name("Basic").unwrap().unwrap();
            let mut note = nt.new_note();
            note.set_field(0, front).unwrap();
            note.set_field(1, "back").unwrap();
            self.col.add_note(&mut note, did).unwrap();
            note.mtime = self.old;
            self.col.storage.update_note(&note).unwrap();
            let cid = self.col.search_cards(note.id, SortMode::NoOrder).unwrap()[0];
            let mut card = self.card(cid);
            card.mtime = self.old;
            self.col.storage.update_card(&card).unwrap();
            (note.id, cid)
        }

        fn card(&self, cid: CardId) -> Card {
            self.col.storage.get_card(cid).unwrap().unwrap()
        }

        fn apply(&mut self, ops: Vec<Value>) -> Vec<MoraOpResult> {
            self.col.mora_apply_ops(&ops).unwrap()
        }

        fn one(&mut self, op: Value) -> MoraOpResult {
            self.apply(vec![op]).remove(0)
        }
    }

    fn at(secs: i64) -> String {
        super::super::mora_time(secs)
    }

    fn ago(hours: i64) -> i64 {
        TimestampSecs::now().0 - hours * HOUR
    }

    fn op_id(n: u32) -> String {
        format!("0193e6a0-7c2a-7b11-9a1e-{n:012}")
    }

    fn status(r: &MoraOpResult) -> (&str, Option<&str>) {
        (r.status.as_str(), r.reason.as_deref())
    }

    #[test]
    fn two_answers_chain_and_stamp_their_time() {
        let mut ctx = Ctx::new();
        let (_, cid) = ctx.note("Serbian", "dobar dan");
        let (t1, t2) = (ago(2), ago(1));
        let res = ctx.apply(vec![
            json!({"op_id": op_id(1), "type": "card.answer", "at": at(t1),
                   "card_id": cid.0, "rating": "again", "taken_ms": 5400}),
            json!({"op_id": op_id(2), "type": "card.answer", "at": at(t2),
                   "card_id": cid.0, "rating": "good", "taken_ms": 2100}),
        ]);
        assert_eq!(status(&res[0]), ("applied", None));
        assert_eq!(status(&res[1]), ("applied", None));
        let card = ctx.card(cid);
        assert_eq!(card.mtime.0, t2);
        assert_eq!(card.ctype, CardType::Learn);
        let revlog = ctx.col.storage.get_revlog_entries_for_card(cid).unwrap();
        assert_eq!(revlog.len(), 2);
        assert_eq!(revlog[0].id.0, t1 * 1000);
    }

    #[test]
    fn op_after_a_later_change_is_superseded() {
        let mut ctx = Ctx::new();
        let (nid, cid) = ctx.note("Serbian", "dobar dan");
        // Changed on the desktop an hour ago.
        let mut card = ctx.card(cid);
        card.mtime = TimestampSecs(ago(1));
        ctx.col.storage.update_card(&card).unwrap();
        let mut note = ctx.col.storage.get_note(nid).unwrap().unwrap();
        note.mtime = TimestampSecs(ago(1));
        ctx.col.storage.update_note(&note).unwrap();

        let before = ctx.card(cid);
        let res = ctx.apply(vec![
            json!({"op_id": op_id(1), "type": "card.answer", "at": at(ago(2)),
                   "card_id": cid.0, "rating": "good", "taken_ms": 1000}),
            json!({"op_id": op_id(2), "type": "card.suspend", "at": at(ago(2)),
                   "card_id": cid.0}),
            json!({"op_id": op_id(3), "type": "note.update", "at": at(ago(2)),
                   "note_id": nid.0, "fields": {"Front": "late"}}),
        ]);
        for r in &res {
            assert_eq!(status(r), ("superseded", Some("changed_later")));
        }
        assert_eq!(ctx.card(cid), before, "the card is kept");
        assert_eq!(
            ctx.col
                .storage
                .get_revlog_entries_for_card(cid)
                .unwrap()
                .len(),
            1,
            "the losing answer is in the history"
        );
        let note = ctx.col.storage.get_note(nid).unwrap().unwrap();
        assert_eq!(note.fields()[0], "dobar dan");
    }

    #[test]
    fn repeat_returns_the_first_result() {
        let mut ctx = Ctx::new();
        let (_, cid) = ctx.note("Serbian", "dobar dan");
        let answer = |at_secs: i64, rating: &str| {
            json!({"op_id": op_id(7), "type": "card.answer", "at": at(at_secs),
                   "card_id": cid.0, "rating": rating, "taken_ms": 1000})
        };
        let first = ctx.one(answer(ago(2), "good"));
        assert_eq!(status(&first), ("applied", None));
        // The gateway shifted `at` differently on the retry.
        let again = ctx.one(answer(ago(2) + 30, "good"));
        assert_eq!(again, first);
        assert_eq!(
            ctx.col
                .storage
                .get_revlog_entries_for_card(cid)
                .unwrap()
                .len(),
            1
        );
        let reused = ctx.one(answer(ago(2), "easy"));
        assert_eq!(status(&reused), ("rejected", Some("op_id_reused")));
        // Kept across a reopen of the collection.
        let path = ctx.col.col_path.clone();
        let Ctx { _dir, col, old } = ctx;
        col.close(None).unwrap();
        let col = CollectionBuilder::new(path)
            .set_server(true)
            .build()
            .unwrap();
        let mut ctx = Ctx { _dir, col, old };
        assert_eq!(ctx.one(answer(ago(2), "good")), first);
    }

    #[test]
    fn at_from_the_future_becomes_now() {
        let mut ctx = Ctx::new();
        let (_, cid) = ctx.note("Serbian", "dobar dan");
        let res = ctx.one(json!({"op_id": op_id(1), "type": "card.flag",
            "at": at(TimestampSecs::now().0 + 24 * HOUR), "card_id": cid.0, "flag": 3}));
        assert_eq!(status(&res), ("applied", None));
        let card = ctx.card(cid);
        assert_eq!(card.flags & 0b111, 3);
        assert!(card.mtime.0 <= TimestampSecs::now().0 + 1);
    }

    #[test]
    fn card_ops_change_the_queue_and_stamp_at() {
        let mut ctx = Ctx::new();
        let (_, cid) = ctx.note("Serbian", "dobar dan");
        let t = ago(1);
        let card_op = |n: u32, kind: &str| json!({"op_id": op_id(n), "type": kind, "at": at(t + n as i64), "card_id": cid.0});
        assert_eq!(
            status(&ctx.one(card_op(1, "card.suspend"))),
            ("applied", None)
        );
        assert_eq!(ctx.card(cid).queue, CardQueue::Suspended);
        assert_eq!(ctx.card(cid).mtime.0, t + 1);
        assert_eq!(
            status(&ctx.one(card_op(2, "card.unsuspend"))),
            ("applied", None)
        );
        assert_eq!(ctx.card(cid).queue, CardQueue::New);
        assert_eq!(status(&ctx.one(card_op(3, "card.bury"))), ("applied", None));
        assert_eq!(ctx.card(cid).queue, CardQueue::UserBuried);
        assert_eq!(ctx.card(cid).mtime.0, t + 3);
        // Unsuspending a buried card changes nothing.
        assert_eq!(
            status(&ctx.one(card_op(4, "card.unsuspend"))),
            ("applied", None)
        );
        assert_eq!(ctx.card(cid).queue, CardQueue::UserBuried);
        assert_eq!(ctx.card(cid).mtime.0, t + 3);
        let bad_flag = ctx.one(json!({"op_id": op_id(5), "type": "card.flag",
            "at": at(t + 5), "card_id": cid.0, "flag": 9}));
        assert_eq!(status(&bad_flag), ("rejected", Some("invalid")));
    }

    #[test]
    fn card_ref_finds_the_card_by_note_guid() {
        let mut ctx = Ctx::new();
        let (nid, cid) = ctx.note("Intro", "dobar dan");
        let guid = ctx.col.storage.get_note(nid).unwrap().unwrap().guid;
        let t = ago(1);
        let res = ctx.one(
            json!({"op_id": op_id(1), "type": "card.answer", "at": at(t),
            "card_ref": {"note_guid": guid, "ord": 0}, "rating": "good", "taken_ms": 1}),
        );
        assert_eq!(status(&res), ("applied", None));
        assert_eq!(ctx.card(cid).mtime.0, t);
        let missing = ctx.one(
            json!({"op_id": op_id(2), "type": "card.answer", "at": at(ago(1)),
            "card_ref": {"note_guid": "nope", "ord": 0}, "rating": "good", "taken_ms": 1}),
        );
        assert_eq!(status(&missing), ("rejected", Some("not_found")));
        let both = ctx.one(
            json!({"op_id": op_id(3), "type": "card.bury", "at": at(ago(1)),
            "card_id": cid.0, "card_ref": {"note_guid": guid, "ord": 0}}),
        );
        assert_eq!(status(&both), ("rejected", Some("invalid")));
    }

    #[test]
    fn notes_are_added_and_updated() {
        let mut ctx = Ctx::new();
        let did = ctx.col.get_or_create_normal_deck("Serbian").unwrap().id;
        let basic = ctx.col.get_notetype_by_name("Basic").unwrap().unwrap().id;
        let t = ago(1);
        let add = |n: u32, fields: Value| {
            json!({"op_id": op_id(n), "type": "note.add", "at": at(t), "temp_id": "t1",
                   "notetype_id": basic.0, "deck_id": did.0, "fields": fields,
                   "tags": ["sr::A1"]})
        };
        let res = ctx.one(add(1, json!({"Front": "hvala", "Back": "thank you"})));
        assert_eq!(status(&res), ("applied", None));
        let nid = NoteId(res.note_id.unwrap());
        let cids = res.card_ids.clone().unwrap();
        assert_eq!(cids.len(), 1);
        let note = ctx.col.storage.get_note(nid).unwrap().unwrap();
        assert_eq!(note.mtime.0, t);
        assert_eq!(note.tags, ["sr::A1"]);
        assert_eq!(ctx.card(CardId(cids[0])).mtime.0, t);

        let unknown = ctx.one(add(2, json!({"Front": "x", "Nope": "y"})));
        assert_eq!(status(&unknown), ("rejected", Some("unknown_field")));
        let empty = ctx.one(add(3, json!({"Back": "only back"})));
        assert_eq!(status(&empty), ("rejected", Some("invalid")));
        let mut no_type = add(4, json!({"Front": "x"}));
        no_type["notetype_id"] = json!(42);
        assert_eq!(status(&ctx.one(no_type)), ("rejected", Some("not_found")));

        let res = ctx.one(
            json!({"op_id": op_id(5), "type": "note.update", "at": at(t + 60),
            "note_id": nid.0, "fields": {"Back": "thanks"}, "tags": []}),
        );
        assert_eq!(status(&res), ("applied", None));
        let note = ctx.col.storage.get_note(nid).unwrap().unwrap();
        assert_eq!(note.fields()[0], "hvala");
        assert_eq!(note.fields()[1], "thanks");
        assert!(note.tags.is_empty());
        assert_eq!(note.mtime.0, t + 60);
        let unknown = ctx.one(
            json!({"op_id": op_id(6), "type": "note.update", "at": at(t + 120),
            "note_id": nid.0, "fields": {"Nope": "x"}}),
        );
        assert_eq!(status(&unknown), ("rejected", Some("unknown_field")));
        let gone = ctx.one(
            json!({"op_id": op_id(7), "type": "note.update", "at": at(t),
            "note_id": 42}),
        );
        assert_eq!(status(&gone), ("rejected", Some("not_found")));
    }

    #[test]
    fn decks_are_created_renamed_and_deleted() {
        let mut ctx = Ctx::new();
        let (_, cid) = ctx.note("Old", "x");
        let t = ago(1);
        let res = ctx.one(
            json!({"op_id": op_id(1), "type": "deck.create", "at": at(t),
            "name": "Serbian::Verbs"}),
        );
        assert_eq!(status(&res), ("applied", None));
        let verbs = DeckId(res.deck_id.unwrap());
        let deck = ctx.col.storage.get_deck(verbs).unwrap().unwrap();
        assert_eq!(deck.human_name(), "Serbian::Verbs");
        assert_eq!(deck.mtime_secs.0, t);
        assert!(ctx.col.storage.get_deck_id("Serbian").unwrap().is_some());
        let dup = ctx.one(
            json!({"op_id": op_id(2), "type": "deck.create", "at": at(t),
            "name": "Serbian::Verbs"}),
        );
        assert_eq!(status(&dup), ("rejected", Some("already_exists")));
        let blank = ctx.one(
            json!({"op_id": op_id(3), "type": "deck.create", "at": at(t),
            "name": "A::"}),
        );
        assert_eq!(status(&blank), ("rejected", Some("invalid")));

        let old = ctx.card(cid).deck_id;
        let taken = ctx.one(
            json!({"op_id": op_id(4), "type": "deck.rename", "at": at(t + 1),
            "deck_id": old.0, "name": "Serbian"}),
        );
        assert_eq!(status(&taken), ("rejected", Some("already_exists")));
        let renamed = ctx.one(
            json!({"op_id": op_id(5), "type": "deck.rename", "at": at(t + 1),
            "deck_id": old.0, "name": "Archive"}),
        );
        assert_eq!(status(&renamed), ("applied", None));
        let deck = ctx.col.storage.get_deck(old).unwrap().unwrap();
        assert_eq!(deck.human_name(), "Archive");
        assert_eq!(deck.mtime_secs.0, t + 1);

        let deleted = ctx.one(
            json!({"op_id": op_id(6), "type": "deck.delete", "at": at(t + 2),
            "deck_id": old.0}),
        );
        assert_eq!(status(&deleted), ("applied", None));
        assert!(ctx.col.storage.get_deck(old).unwrap().is_none());
        assert!(ctx.col.storage.get_card(cid).unwrap().is_none());
    }

    #[test]
    fn unknown_or_malformed_ops_are_rejected() {
        let mut ctx = Ctx::new();
        let (_, cid) = ctx.note("Serbian", "x");
        let res = ctx.apply(vec![
            json!({"op_id": op_id(1), "type": "card.explode", "at": at(ago(1))}),
            json!({"op_id": op_id(2), "type": "card.answer", "at": at(ago(1)),
                   "card_id": cid.0, "rating": "meh", "taken_ms": 1}),
            json!({"op_id": op_id(3), "type": "card.answer", "at": at(ago(1)),
                   "card_id": "not a number", "rating": "good", "taken_ms": 1}),
            json!({"op_id": op_id(4), "type": "card.bury", "at": at(ago(1)), "card_id": 42}),
        ]);
        let got: Vec<_> = res.iter().map(status).collect();
        assert_eq!(
            got,
            [
                ("rejected", Some("invalid")),
                ("rejected", Some("invalid")),
                ("rejected", Some("invalid")),
                ("rejected", Some("not_found")),
            ]
        );
    }

    fn set_config(col: &mut Collection, change: impl FnOnce(&mut DeckConfig)) {
        let mut conf = col
            .storage
            .get_deck_config(DeckConfigId(1))
            .unwrap()
            .unwrap();
        change(&mut conf);
        col.storage.update_deck_conf(&conf).unwrap();
    }

    #[test]
    fn edit_after_an_answer_that_made_a_leech_is_applied() {
        let mut ctx = Ctx::new();
        let (nid, cid) = ctx.note("Serbian", "dobar dan");
        set_config(&mut ctx.col, |c| c.inner.leech_threshold = 1);
        let mut card = ctx.card(cid);
        card.ctype = CardType::Review;
        card.queue = CardQueue::Review;
        card.interval = 10;
        card.ease_factor = 2500;
        ctx.col.storage.update_card(&card).unwrap();
        let t = ago(1);
        let res = ctx.apply(vec![
            json!({"op_id": op_id(1), "type": "card.answer", "at": at(ago(2)),
                   "card_id": cid.0, "rating": "again", "taken_ms": 1000}),
            json!({"op_id": op_id(2), "type": "note.update", "at": at(t),
                   "note_id": nid.0, "fields": {"Back": "good day"}}),
        ]);
        assert_eq!(status(&res[0]), ("applied", None));
        assert_eq!(status(&res[1]), ("applied", None));
        let note = ctx.col.storage.get_note(nid).unwrap().unwrap();
        assert_eq!(note.tags, ["leech"]);
        assert_eq!(note.fields()[1], "good day");
        assert_eq!(note.mtime.0, t);
    }

    #[test]
    fn changes_after_an_answer_do_not_lose_to_its_side_effects() {
        let mut ctx = Ctx::new();
        set_config(&mut ctx.col, |c| c.inner.bury_new = true);
        let did = ctx
            .col
            .get_or_create_normal_deck("Serbian::Verbs")
            .unwrap()
            .id;
        let mut decks = ctx.col.storage.get_all_decks().unwrap();
        for deck in &mut decks {
            deck.mtime_secs = ctx.old;
            ctx.col.storage.update_deck(deck).unwrap();
        }
        let nt = ctx
            .col
            .get_notetype_by_name("Basic (and reversed card)")
            .unwrap()
            .unwrap();
        let mut note = nt.new_note();
        note.set_field(0, "a").unwrap();
        note.set_field(1, "b").unwrap();
        ctx.col.add_note(&mut note, did).unwrap();
        let mut cids = vec![];
        for mut card in ctx.col.storage.all_cards_of_note(note.id).unwrap() {
            card.mtime = ctx.old;
            ctx.col.storage.update_card(&card).unwrap();
            cids.push(card.id);
        }
        // An answer from today: only it buries and counts.
        let t = TimestampSecs::now().0;
        let res = ctx.one(
            json!({"op_id": op_id(1), "type": "card.answer", "at": at(t),
            "card_id": cids[0].0, "rating": "good", "taken_ms": 1000}),
        );
        assert_eq!(status(&res), ("applied", None));
        assert_eq!(ctx.card(cids[1]).queue, CardQueue::SchedBuried);
        assert_eq!(ctx.card(cids[1]).mtime.0, t);
        for name in ["Serbian", "Serbian\x1fVerbs"] {
            let deck = ctx.col.storage.get_deck_by_name(name).unwrap().unwrap();
            assert_eq!(deck.common.new_studied, 1);
            assert_eq!(deck.mtime_secs.0, t, "{name}");
        }
        let res = ctx.apply(vec![
            json!({"op_id": op_id(2), "type": "card.answer", "at": at(t + 1),
                   "card_id": cids[1].0, "rating": "good", "taken_ms": 1000}),
            json!({"op_id": op_id(3), "type": "deck.rename", "at": at(t + 1),
                   "deck_id": did.0, "name": "Serbian::Glagoli"}),
        ]);
        assert_eq!(status(&res[0]), ("applied", None));
        assert_eq!(ctx.card(cids[1]).ctype, CardType::Learn);
        assert_eq!(status(&res[1]), ("applied", None));
    }

    #[test]
    fn an_op_that_always_fails_is_rejected_and_the_batch_goes_on() {
        let mut ctx = Ctx::new();
        let (_, cid) = ctx.note("Serbian", "x");
        let mut cram = Deck::new_filtered();
        cram.name = NativeDeckName::from_human_name("Cram");
        ctx.col.add_deck(&mut cram).unwrap();
        let decks = ctx.col.storage.get_all_decks().unwrap().len();
        let batch = vec![
            json!({"op_id": op_id(1), "type": "deck.create", "at": at(ago(1)),
                   "name": "Cram::Sub"}),
            json!({"op_id": op_id(2), "type": "card.flag", "at": at(ago(1)),
                   "card_id": cid.0, "flag": 1}),
        ];
        let res = ctx.apply(batch.clone());
        assert_eq!(status(&res[0]), ("rejected", Some("invalid")));
        assert_eq!(status(&res[1]), ("applied", None));
        assert_eq!(ctx.col.storage.get_all_decks().unwrap().len(), decks);
        assert_eq!(ctx.apply(batch), res);
    }

    #[test]
    fn an_unreadable_card_does_not_hold_the_batch() {
        let mut ctx = Ctx::new();
        let (_, bad) = ctx.note("Serbian", "x");
        let (_, good) = ctx.note("Serbian", "y");
        let flag = |n: u32, cid: CardId| json!({"op_id": op_id(n), "type": "card.flag", "at": at(ago(1)), "card_id": cid.0, "flag": 1});
        for (n, broken) in ["ivl = -5", "queue = 42"].iter().enumerate() {
            let n = n as u32 * 2;
            let db = &ctx.col.storage.db;
            db.execute(&format!("update cards set {broken} where id = ?"), [bad.0])
                .unwrap();
            let res = ctx.apply(vec![flag(n, bad), flag(n + 1, good)]);
            assert_eq!(status(&res[0]), ("rejected", Some("invalid")), "{broken}");
            assert_eq!(status(&res[1]), ("applied", None));
        }
    }

    #[test]
    fn rename_stamps_only_what_it_changed() {
        let mut ctx = Ctx::new();
        ctx.note("Serbian", "x");
        ctx.note("Serbian::Verbs", "y");
        let did = ctx.col.get_deck_id("Serbian").unwrap().unwrap();
        let sub = ctx.col.get_deck_id("Serbian::Verbs").unwrap().unwrap();
        let mtime = |ctx: &Ctx, did| ctx.col.storage.get_deck(did).unwrap().unwrap().mtime_secs;
        let t = ago(1);
        let rename = |n: u32, name: &str| {
            json!({"op_id": op_id(n), "type": "deck.rename", "at": at(t),
                   "deck_id": did.0, "name": name})
        };
        assert_eq!(status(&ctx.one(rename(1, "Serbian"))), ("applied", None));
        assert_eq!(mtime(&ctx, did), ctx.old, "the same name changes nothing");
        assert_eq!(status(&ctx.one(rename(2, "Srpski"))), ("applied", None));
        assert_eq!(mtime(&ctx, did).0, t);
        assert_eq!(mtime(&ctx, sub).0, t);
        // `Free` exists without a parent, as after a sync: the child's new
        // name is taken.
        ctx.note("Free::Verbs", "z");
        let free = ctx.col.get_deck_id("Free").unwrap().unwrap();
        ctx.col.storage.remove_deck(free).unwrap();
        assert_eq!(
            status(&ctx.one(rename(3, "Free"))),
            ("rejected", Some("already_exists"))
        );
    }

    #[test]
    fn a_note_update_that_changes_nothing_keeps_the_note() {
        let mut ctx = Ctx::new();
        let (nid, _) = ctx.note("Serbian", "dobar dan");
        let update = |n: u32, tags: Value| {
            json!({"op_id": op_id(n), "type": "note.update", "at": at(ago(2) + n as i64),
                   "note_id": nid.0, "tags": tags})
        };
        assert_eq!(
            status(&ctx.one(update(1, json!(["a", "b"])))),
            ("applied", None)
        );
        let before = ctx.col.storage.get_note(nid).unwrap().unwrap();
        assert_eq!(before.tags, ["a", "b"]);
        assert_eq!(
            status(&ctx.one(update(2, json!(["b", "a", "a"])))),
            ("applied", None)
        );
        assert_eq!(ctx.col.storage.get_note(nid).unwrap().unwrap(), before);
    }

    #[test]
    fn a_bury_lasts_until_the_end_of_its_day() {
        let mut ctx = Ctx::new();
        let (_, old) = ctx.note("Serbian", "buried yesterday");
        let (_, new) = ctx.note("Serbian", "buried today");
        let (_, late) = ctx.note("Serbian", "a late bury");
        // The first request of the day is a batch: the rollover comes first.
        let today = ctx.col.timing_today().unwrap().days_elapsed;
        ctx.col
            .bury_or_suspend_cards(&[old], BuryOrSuspendMode::BuryUser)
            .unwrap();
        ctx.col.set_last_unburied_day(today + 100).unwrap();
        let bury = |n: u32, cid: CardId, t: i64| json!({"op_id": op_id(n), "type": "card.bury", "at": at(t), "card_id": cid.0});
        let res = ctx.apply(vec![
            bury(1, new, TimestampSecs::now().0),
            bury(2, late, ago(24)),
        ]);
        for r in &res {
            assert_eq!(status(r), ("applied", None));
        }
        assert_eq!(ctx.card(old).queue, CardQueue::New);
        assert_eq!(ctx.card(new).queue, CardQueue::UserBuried);
        assert_eq!(ctx.card(late).queue, CardQueue::New);
        let _ = ctx.col.deck_tree(Some(TimestampSecs::now())).unwrap();
        assert_eq!(ctx.card(new).queue, CardQueue::UserBuried);
    }

    #[test]
    fn a_replaced_time_keeps_the_order_of_the_batch() {
        let mut ctx = Ctx::new();
        let (_, cid) = ctx.note("Serbian", "x");
        let now = TimestampSecs::now().0;
        let answer = |n: u32, t: i64| json!({"op_id": op_id(n), "type": "card.answer", "at": at(t), "card_id": cid.0, "rating": "good", "taken_ms": 1});
        // A clock 65 s ahead: the first time is let through, the second is
        // not.
        let res = ctx.apply(vec![answer(1, now + 50), answer(2, now + 300)]);
        assert_eq!(status(&res[0]), ("applied", None));
        assert_eq!(status(&res[1]), ("applied", None));
    }

    #[test]
    fn op_id_ignores_case_and_at_must_be_after_1970() {
        let mut ctx = Ctx::new();
        let (_, cid) = ctx.note("Serbian", "x");
        let flag = |id: &str, at: &str| json!({"op_id": id, "type": "card.flag", "at": at, "card_id": cid.0, "flag": 1});
        let first = ctx.one(flag(&op_id(10), &at(ago(1))));
        let upper = op_id(10).to_uppercase();
        let again = ctx.one(flag(&upper, &at(ago(1))));
        assert_eq!(status(&first), ("applied", None));
        assert_eq!(status(&again), ("applied", None));
        assert_eq!(again.op_id, upper, "as sent");
        let res = ctx.one(flag(&op_id(11), "0001-01-01T00:00:00Z"));
        assert_eq!(status(&res), ("rejected", Some("invalid")));
    }

    fn settings_op(n: u32, did: DeckId, settings: Value) -> Value {
        let mut op = json!({"op_id": op_id(n), "type": "deck.update_settings",
            "at": at(TimestampSecs::now().0), "deck_id": did.0});
        for (name, value) in settings.as_object().unwrap() {
            op[name] = value.clone();
        }
        op
    }

    fn deck(ctx: &Ctx, name: &str) -> Deck {
        let did = ctx.col.get_deck_id(name).unwrap().unwrap();
        ctx.col.storage.get_deck(did).unwrap().unwrap()
    }

    fn settings(ctx: &mut Ctx, name: &str) -> (u32, u32, Option<f32>) {
        let did = deck(ctx, name).id;
        let s = ctx.col.mora_deck_settings(did).unwrap().unwrap();
        (s.new_per_day, s.reviews_per_day, s.desired_retention)
    }

    #[test]
    fn settings_change_leaves_other_decks_alone() {
        let mut ctx = Ctx::new();
        for name in ["Serbian", "Serbian::Verbs", "English", "Serbian 2"] {
            ctx.note(name, name);
        }
        let others = |ctx: &Ctx| {
            (
                deck(ctx, "English"),
                deck(ctx, "Serbian 2"),
                ctx.col.storage.get_deck_config(DeckConfigId(1)).unwrap(),
            )
        };
        let before = others(&ctx);
        let serbian = deck(&ctx, "Serbian").id;
        let op = settings_op(1, serbian, json!({"new_per_day": 5}));
        let res = ctx.one(op.clone());
        assert_eq!(status(&res), ("applied", None));
        let change = res.deck_settings.clone().unwrap();
        assert_eq!(
            (change.before.new_per_day, change.after.new_per_day),
            (20, 5)
        );
        assert_eq!(change.after.reviews_per_day, 200);
        assert_eq!(others(&ctx), before);
        assert_eq!(settings(&mut ctx, "English"), (20, 200, None));
        assert_eq!(settings(&mut ctx, "Serbian"), (5, 200, None));
        assert_eq!(settings(&mut ctx, "Serbian::Verbs"), (5, 200, None));
        let copy = deck(&ctx, "Serbian").config_id().unwrap();
        assert_eq!(deck(&ctx, "Serbian::Verbs").config_id(), Some(copy));
        let copy = ctx.col.storage.get_deck_config(copy).unwrap().unwrap();
        assert_eq!(copy.name, "Serbian");

        // The preset is the deck's own now: no second copy.
        ctx.one(settings_op(2, serbian, json!({"reviews_per_day": 0})));
        assert_eq!(settings(&mut ctx, "Serbian"), (5, 0, None));
        assert_eq!(ctx.col.storage.all_deck_config().unwrap().len(), 2);
        assert_eq!(others(&ctx), before);
        assert_eq!(ctx.one(op), res, "a repeat");

        // A subdeck alone: its parent keeps the preset.
        let verbs = deck(&ctx, "Serbian::Verbs").id;
        ctx.one(settings_op(3, verbs, json!({"new_per_day": 1})));
        assert_eq!(settings(&mut ctx, "Serbian::Verbs"), (1, 0, None));
        assert_eq!(settings(&mut ctx, "Serbian"), (5, 0, None));
    }

    #[test]
    fn settings_of_a_deck_of_its_own_stay_its_own() {
        let mut ctx = Ctx::new();
        for name in ["Serbian", "Serbian::Verbs", "English"] {
            ctx.note(name, name);
        }
        // Set for this deck alone on the desktop.
        let mut serbian = deck(&ctx, "Serbian");
        serbian.normal_mut().unwrap().new_limit = Some(7);
        ctx.col.storage.update_deck(&serbian).unwrap();
        // A subdeck with its own preset, taken by someone's "Serbian".
        let mut preset = DeckConfig {
            name: "Serbian".into(),
            ..Default::default()
        };
        preset.inner.reviews_per_day = 33;
        ctx.col.add_or_update_deck_config(&mut preset).unwrap();
        let mut verbs = deck(&ctx, "Serbian::Verbs");
        verbs.normal_mut().unwrap().config_id = preset.id.0;
        ctx.col.storage.update_deck(&verbs).unwrap();
        assert_eq!(settings(&mut ctx, "Serbian"), (7, 200, None));

        ctx.one(settings_op(1, serbian.id, json!({"new_per_day": 8})));
        assert_eq!(settings(&mut ctx, "Serbian"), (8, 200, None));
        assert_eq!(
            deck(&ctx, "Serbian").config_id(),
            Some(DeckConfigId(1)),
            "no copy is needed"
        );
        ctx.one(settings_op(2, serbian.id, json!({"reviews_per_day": 50})));
        assert_eq!(settings(&mut ctx, "Serbian"), (8, 50, None));
        assert_eq!(settings(&mut ctx, "Serbian::Verbs"), (20, 33, None));
        assert_eq!(settings(&mut ctx, "English"), (20, 200, None));
        let copy = deck(&ctx, "Serbian").config_id().unwrap();
        let copy = ctx.col.storage.get_deck_config(copy).unwrap().unwrap();
        assert_eq!(copy.name, "Serbian 2");
    }

    #[test]
    fn retention_needs_fsrs() {
        let mut ctx = Ctx::new();
        ctx.note("Serbian", "a");
        ctx.note("English", "b");
        let did = deck(&ctx, "Serbian").id;
        let res = ctx.one(settings_op(1, did, json!({"desired_retention": 0.85})));
        assert_eq!(status(&res), ("applied", Some("fsrs_off")));
        let change = res.deck_settings.unwrap();
        assert_eq!(change.before, change.after);
        assert!(!change.after.fsrs_enabled);
        let presets = ctx.col.storage.all_deck_config().unwrap();
        assert_eq!(presets.len(), 1, "nothing changed, no copy");
        assert_eq!(presets[0].inner.desired_retention, 0.9);

        let both = json!({"desired_retention": 0.85, "new_per_day": 3});
        let res = ctx.one(settings_op(2, did, both));
        assert_eq!(status(&res), ("applied", Some("fsrs_off")));
        assert_eq!(settings(&mut ctx, "Serbian"), (3, 200, None));
        assert!(!ctx.col.get_config_bool(BoolKey::Fsrs), "still off");
    }

    #[test]
    fn new_retention_does_not_beat_answers_still_on_their_way() {
        let mut ctx = Ctx::new();
        ctx.col.set_config_bool(BoolKey::Fsrs, true, false).unwrap();
        let (_, serbian) = ctx.note("Serbian", "a");
        let (_, english) = ctx.note("English", "b");
        let answer = |n: u32, cid: CardId, hours: i64| {
            json!({"op_id": op_id(n), "type": "card.answer", "at": at(ago(hours)),
                "card_id": cid.0, "rating": "good", "taken_ms": 1000})
        };
        ctx.apply(vec![answer(1, serbian, 5), answer(2, english, 5)]);
        let english_before = ctx.card(english);
        let before = ctx.card(serbian);

        let did = deck(&ctx, "Serbian").id;
        let res = ctx.one(settings_op(3, did, json!({"desired_retention": 0.85})));
        assert_eq!(status(&res), ("applied", None));
        assert_eq!(settings(&mut ctx, "Serbian"), (20, 200, Some(0.85)));
        assert_eq!(settings(&mut ctx, "English"), (20, 200, Some(0.9)));
        let after = ctx.card(serbian);
        assert_eq!(after.desired_retention, Some(0.85));
        assert_eq!((after.mtime, after.due), (before.mtime, before.due));
        assert_eq!(ctx.card(english), english_before);

        // Given offline before the change, sent after it.
        let late = ctx.one(answer(4, serbian, 2));
        assert_eq!(status(&late), ("applied", None));
    }

    #[test]
    fn wrong_settings_are_rejected() {
        let mut ctx = Ctx::new();
        ctx.note("Serbian", "a");
        let did = deck(&ctx, "Serbian").id;
        let mut cram = Deck::new_filtered();
        cram.name = NativeDeckName::from_human_name("Cram");
        ctx.col.add_deck(&mut cram).unwrap();
        for (n, (did, settings, reason)) in [
            (did, json!({}), "invalid"),
            (did, json!({"new_per_day": 10_000}), "invalid"),
            (did, json!({"reviews_per_day": -1}), "invalid"),
            (did, json!({"desired_retention": 0.79}), "invalid"),
            (did, json!({"desired_retention": 0.96}), "invalid"),
            (cram.id, json!({"new_per_day": 1}), "invalid"),
            (DeckId(42), json!({"new_per_day": 1}), "not_found"),
        ]
        .into_iter()
        .enumerate()
        {
            let res = ctx.one(settings_op(n as u32, did, settings.clone()));
            assert_eq!(status(&res), ("rejected", Some(reason)), "{settings}");
        }
        assert!(ctx.col.mora_deck_settings(cram.id).unwrap().is_none());

        // The preset was changed on the desktop after the op was made.
        let mut op = settings_op(9, did, json!({"new_per_day": 1}));
        op["at"] = at(ago(1)).into();
        let mut preset = ctx.col.storage.all_deck_config().unwrap().remove(0);
        preset.mtime_secs = TimestampSecs::now();
        ctx.col.storage.update_deck_conf(&preset).unwrap();
        assert_eq!(status(&ctx.one(op)), ("superseded", Some("changed_later")));
        assert_eq!(settings(&mut ctx, "Serbian"), (20, 200, None));
    }
}
