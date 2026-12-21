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

use std::collections::BTreeMap;

use chrono::DateTime;
use rusqlite::OptionalExtension;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;

use crate::card::CardQueue;
use crate::decks::NativeDeckName;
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

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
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
}

/// What an op did, before the op id is attached.
#[derive(Default)]
struct Outcome {
    status: &'static str,
    reason: Option<&'static str>,
    note_id: Option<i64>,
    card_ids: Option<Vec<i64>>,
    deck_id: Option<i64>,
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
        let now = TimestampMillis::now();
        ops.iter().map(|op| self.mora_apply_op(op, now)).collect()
    }

    fn mora_apply_op(&mut self, op: &Value, now: TimestampMillis) -> Result<MoraOpResult> {
        let op_id = op["op_id"].as_str().unwrap_or_default().to_string();
        let body = canonical_without_at(op);
        if let Some((seen_body, result)) = self.mora_seen_op(&op_id)? {
            return Ok(if seen_body == body {
                result
            } else {
                Outcome::rejected("op_id_reused").with_id(&op_id)
            });
        }
        let at = op["at"]
            .as_str()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|t| t.timestamp_millis())
            .map(|ms| {
                if ms > now.0 + MAX_CLOCK_AHEAD_MS {
                    now
                } else {
                    TimestampMillis(ms)
                }
            });
        let parsed = serde_json::from_value::<RawOp>(op.clone()).ok();
        let (Some(at), Some(parsed)) = (at, parsed) else {
            return self.mora_record(&op_id, &body, Outcome::rejected("invalid"));
        };
        let Some(kind) = undo_op(&parsed.kind) else {
            return self.mora_record(&op_id, &body, Outcome::rejected("invalid"));
        };
        let res = self.transact(kind, |col| {
            let outcome = match col.mora_op_inner(&parsed, at) {
                Ok(res) => res,
                // The transaction is kept: nothing was changed before a
                // rejection.
                Err(OpError::Reject(Reject(reason))) => Outcome::rejected(reason),
                Err(OpError::Anki(e)) => return Err(e),
            };
            let result = outcome.with_id(&op_id);
            col.mora_store_op(&op_id, &body, &result)?;
            Ok(result)
        });
        match res {
            Ok(out) => Ok(out.output),
            // rslib refused the change (an empty note, a bad name): rolled
            // back, and final for the client.
            Err(AnkiError::NotFound { .. }) => {
                self.mora_record(&op_id, &body, Outcome::rejected("not_found"))
            }
            Err(AnkiError::InvalidInput { .. }) => {
                self.mora_record(&op_id, &body, Outcome::rejected("invalid"))
            }
            Err(e) => Err(e),
        }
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
        }
        Ok(Outcome::applied())
    }

    fn mora_deck_create(&mut self, op: &RawOp, at: TimestampSecs) -> OpResult {
        let name = mora_deck_name(op)?;
        if self.storage.get_deck_id(name.as_native_str())?.is_some() {
            return reject("already_exists");
        }
        let mut deck = Deck::new_normal();
        deck.name = name;
        let usn = self.usn()?;
        self.add_deck_inner(&mut deck, usn)?;
        deck.mtime_secs = at;
        self.storage.update_deck(&deck)?;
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
        let mut deck = original.clone();
        deck.name = name;
        let usn = self.usn()?;
        self.update_deck_inner(&mut deck, original, usn)?;
        let mut saved = self.storage.get_deck(deck.id)?.or_not_found(deck.id)?;
        saved.mtime_secs = at;
        self.storage.update_deck(&saved)?;
        Ok(Outcome::applied())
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
        _ => return None,
    })
}

/// The op as text with sorted keys and without `at`: a retry may shift `at`
/// (the gateway's clock correction) and must still match.
fn canonical_without_at(op: &Value) -> String {
    let mut op = op.clone();
    if let Some(map) = op.as_object_mut() {
        map.remove("at");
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
        let res = ctx.one(
            json!({"op_id": op_id(1), "type": "card.answer", "at": at(ago(1)),
            "card_ref": {"note_guid": guid, "ord": 0}, "rating": "good", "taken_ms": 1}),
        );
        assert_eq!(status(&res), ("applied", None));
        assert_eq!(ctx.card(cid).mtime.0, ago(1));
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
}
