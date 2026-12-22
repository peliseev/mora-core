// Copyright: Mora contributors
// License: GNU AGPL, version 3 or later; http://www.gnu.org/licenses/agpl.html

//! The day pack (`GET /core/v1/today`): everything the app needs to study
//! offline until the next Anki day. A queue per top-level deck, in the order
//! Anki would show the cards when that deck is opened.

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

use anki_proto::decks::DeckTreeNode;
use serde::ser::SerializeMap;
use serde::Serialize;
use serde::Serializer;

use super::mora_key;
use super::mora_time;
use crate::card::CardQueue;
use crate::card::CardType;
use crate::deckconfig::DeckConfig;
use crate::notetype::NotetypeKind;
use crate::prelude::*;
use crate::scheduler::states::CardState;
use crate::scheduler::states::FilteredState;
use crate::scheduler::states::NormalState;
use crate::scheduler::states::SchedulingStates;

/// Part of every `render_key`: raise it when the core renders the same card
/// differently, so that clients fetch the renders again.
const RENDER_VERSION: u32 = 1;

/// The pack without `pack_id` and `generated_at`, which the caller adds.
#[derive(Serialize)]
pub struct MoraPack {
    pub day: MoraDay,
    pub presets: Vec<MoraPreset>,
    pub decks: Vec<MoraDeck>,
    pub queues: Vec<MoraQueue>,
    pub cards: Vec<MoraQueueCard>,
    pub notes: Vec<MoraNote>,
    pub notetypes: Vec<MoraNotetype>,
}

#[derive(Serialize)]
pub struct MoraDay {
    pub today: u32,
    pub cutoff: String,
}

#[derive(Serialize)]
pub struct MoraPreset {
    pub id: i64,
    pub name: String,
    pub new_per_day: u32,
    pub reviews_per_day: u32,
    pub learning_steps_secs: Vec<u32>,
    pub relearning_steps_secs: Vec<u32>,
    pub fsrs: Option<MoraFsrs>,
}

#[derive(Serialize)]
pub struct MoraFsrs {
    pub params: Vec<f32>,
    pub desired_retention: f32,
}

#[derive(Serialize)]
pub struct MoraDeck {
    pub id: i64,
    pub name: String,
    pub parent_id: Option<i64>,
    pub preset_id: Option<i64>,
    pub kind: &'static str,
    pub counts: MoraCounts,
}

#[derive(Default, Serialize)]
pub struct MoraCounts {
    pub new: u32,
    pub learning: u32,
    pub review: u32,
}

#[derive(Serialize)]
pub struct MoraQueue {
    pub deck_id: i64,
    pub card_ids: Vec<i64>,
}

#[derive(Serialize)]
pub struct MoraQueueCard {
    pub card_id: i64,
    pub note_id: i64,
    pub deck_id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub home_deck_id: Option<i64>,
    pub ord: u16,
    pub queue: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub due_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remaining_steps: Option<u32>,
    pub card_mtime: i64,
    pub render_key: String,
    pub memory: Option<MoraMemory>,
    pub intervals_secs: MoraIntervals,
    pub flag: u8,
}

#[derive(Serialize)]
pub struct MoraMemory {
    pub stability: f32,
    pub difficulty: f32,
}

#[derive(Serialize)]
pub struct MoraIntervals {
    pub again: u32,
    pub hard: u32,
    pub good: u32,
    pub easy: u32,
}

#[derive(Serialize)]
pub struct MoraNote {
    pub note_id: i64,
    pub notetype_id: i64,
    pub fields: MoraFields,
    pub tags: Vec<String>,
    pub note_mtime: i64,
}

/// Field name to HTML, in the note type's field order.
pub struct MoraFields(pub Vec<(String, String)>);

impl Serialize for MoraFields {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (name, value) in &self.0 {
            map.serialize_entry(name, value)?;
        }
        map.end()
    }
}

#[derive(Serialize)]
pub struct MoraNotetype {
    pub id: i64,
    pub name: String,
    pub kind: &'static str,
    pub fields: Vec<MoraNamed>,
    pub templates: Vec<MoraNamed>,
    pub css_key: String,
}

#[derive(Serialize)]
pub struct MoraNamed {
    pub name: String,
    pub ord: u32,
}

impl Collection {
    /// The day pack. Without `deck_id`, a queue per top-level deck; with it,
    /// the one queue of that deck (any deck, a subdeck included); None if
    /// there is no such deck.
    pub fn mora_pack(&mut self, deck_id: Option<DeckId>) -> Result<Option<MoraPack>> {
        if let Some(did) = deck_id {
            if self.storage.get_deck(did)?.is_none() {
                return Ok(None);
            }
        }
        let timing = self.timing_today()?;
        let now = TimestampSecs::now();
        let tree = self.deck_tree(Some(now))?;
        let decks = self.mora_decks(&tree, deck_id)?;
        let roots: Vec<DeckId> = match deck_id {
            Some(did) => vec![did],
            None => tree.children.iter().map(|n| DeckId(n.deck_id)).collect(),
        };

        let fsrs = self.get_config_bool(BoolKey::Fsrs);
        let mut queues = vec![];
        let mut cards = vec![];
        let mut seen = HashSet::new();
        let mut note_ids = vec![];
        let mut seen_notes = HashSet::new();
        for root in roots {
            let entries: Vec<CardId> = self
                .build_queues(root)?
                .iter()
                .map(|e| e.card_id())
                .collect();
            for &cid in &entries {
                if !seen.insert(cid) {
                    continue;
                }
                let card = self.storage.get_card(cid)?.or_not_found(cid)?;
                if seen_notes.insert(card.note_id) {
                    note_ids.push(card.note_id);
                }
                cards.push(self.mora_queue_card(card, now, fsrs)?);
            }
            queues.push(MoraQueue {
                deck_id: root.0,
                card_ids: entries.into_iter().map(|c| c.0).collect(),
            });
        }

        let notes = note_ids
            .into_iter()
            .map(|nid| {
                let note = self.storage.get_note(nid)?.or_not_found(nid)?;
                self.mora_note(&note)
            })
            .collect::<Result<_>>()?;
        let notetypes = self
            .get_all_notetypes()?
            .iter()
            .map(mora_notetype)
            .collect();
        let presets = self
            .storage
            .all_deck_config()?
            .into_iter()
            .map(|c| mora_preset(c, fsrs))
            .collect();
        Ok(Some(MoraPack {
            day: MoraDay {
                today: timing.days_elapsed,
                cutoff: mora_time(timing.next_day_at.0),
            },
            presets,
            decks,
            queues,
            cards,
            notes,
            notetypes,
        }))
    }

    /// All decks of the tree as a flat list, parents before children, with
    /// the counts Anki shows in the deck list.
    pub fn mora_deck_list(&mut self) -> Result<Vec<MoraDeck>> {
        let tree = self.deck_tree(Some(TimestampSecs::now()))?;
        self.mora_decks(&tree, None)
    }

    /// The tree leaves out an empty Default deck. It is listed anyway when
    /// something refers to it: cards out in a filtered deck, whose home it
    /// is, or the request itself.
    fn mora_decks(
        &mut self,
        tree: &DeckTreeNode,
        requested: Option<DeckId>,
    ) -> Result<Vec<MoraDeck>> {
        let by_id: HashMap<DeckId, Deck> = self
            .storage
            .get_all_decks()?
            .into_iter()
            .map(|d| (d.id, d))
            .collect();
        let mut out = vec![];
        flatten_tree(tree, None, &by_id, &mut out);
        let default = DeckId(1);
        if !out.iter().any(|d| d.id == default.0)
            && (requested == Some(default) || self.mora_is_home_deck(default)?)
        {
            if let Some(deck) = by_id.get(&default) {
                out.push(mora_deck(deck, None, MoraCounts::default()));
            }
        }
        Ok(out)
    }

    /// Whether a filtered deck holds cards of this deck.
    fn mora_is_home_deck(&self, did: DeckId) -> Result<bool> {
        Ok(self
            .storage
            .db
            .prepare_cached("select 1 from cards where odid = ? limit 1")?
            .exists([did])?)
    }

    fn mora_queue_card(
        &mut self,
        card: Card,
        now: TimestampSecs,
        fsrs: bool,
    ) -> Result<MoraQueueCard> {
        let render_key = self.mora_render_key(&card)?;
        let (current, states) = self.mora_card_states_at(card.clone(), now)?;
        let intraday = matches!(card.queue, CardQueue::Learn | CardQueue::PreviewRepeat);
        // A filtered deck that reschedules keeps the learning steps.
        let current = match current {
            CardState::Filtered(FilteredState::Rescheduling(r)) => {
                CardState::Normal(r.original_state)
            }
            other => other,
        };
        let remaining_steps = match current {
            CardState::Normal(NormalState::Learning(l)) => Some(l.remaining_steps),
            CardState::Normal(NormalState::Relearning(r)) => Some(r.learning.remaining_steps),
            _ => None,
        };
        Ok(MoraQueueCard {
            card_id: card.id.0,
            note_id: card.note_id.0,
            deck_id: card.deck_id.0,
            home_deck_id: (card.original_deck_id.0 != 0).then_some(card.original_deck_id.0),
            ord: card.template_idx,
            queue: mora_queue_name(&card),
            due_at: intraday.then(|| mora_time(card.due as i64)),
            remaining_steps,
            card_mtime: card.mtime.0,
            render_key,
            memory: card.memory_state.filter(|_| fsrs).map(|m| MoraMemory {
                stability: m.stability,
                difficulty: m.difficulty,
            }),
            intervals_secs: mora_intervals(&states),
            flag: card.flags & 0b111,
        })
    }

    /// Changes with anything a render of the card depends on, and only with
    /// that: the note's text and tags, the note type, the template, the home
    /// deck's name (`{{Deck}}`) and the flag (`{{CardFlag}}`). Not the mtime
    /// of the card or deck: every answer in the deck moves them, and the
    /// whole queue would be rendered again.
    pub fn mora_render_key(&mut self, card: &Card) -> Result<String> {
        let note = self
            .storage
            .get_note(card.note_id)?
            .or_not_found(card.note_id)?;
        let nt = self
            .get_notetype(note.notetype_id)?
            .or_not_found(note.notetype_id)?;
        let deck = self
            .get_deck(card.original_deck_id.or(card.deck_id))?
            .map(|d| d.human_name());
        let content = (
            RENDER_VERSION,
            card.id.0,
            card.template_idx,
            card.flags,
            (nt.id.0, nt.mtime_secs.0),
            deck,
            note.fields(),
            &note.tags,
        );
        Ok(mora_key("r", &serde_json::to_vec(&content)?))
    }

    /// The CSS of a note type and its key; None if there is no such type.
    pub fn mora_notetype_css(&mut self, id: NotetypeId) -> Result<Option<(String, String)>> {
        Ok(self
            .get_notetype(id)?
            .map(|nt| (mora_css_key(&nt), nt.config.css.clone())))
    }

    pub fn mora_note(&mut self, note: &Note) -> Result<MoraNote> {
        let nt = self
            .get_notetype(note.notetype_id)?
            .or_not_found(note.notetype_id)?;
        let fields = nt
            .fields
            .iter()
            .zip(note.fields())
            .map(|(f, v)| (f.name.clone(), v.clone()))
            .collect();
        Ok(MoraNote {
            note_id: note.id.0,
            notetype_id: note.notetype_id.0,
            fields: MoraFields(fields),
            tags: note.tags.clone(),
            note_mtime: note.mtime.0,
        })
    }
}

fn flatten_tree(
    node: &DeckTreeNode,
    parent: Option<i64>,
    by_id: &HashMap<DeckId, Deck>,
    out: &mut Vec<MoraDeck>,
) {
    for child in &node.children {
        if let Some(deck) = by_id.get(&DeckId(child.deck_id)) {
            let counts = MoraCounts {
                new: child.new_count,
                learning: child.learn_count,
                review: child.review_count,
            };
            out.push(mora_deck(deck, parent, counts));
        }
        flatten_tree(child, Some(child.deck_id), by_id, out);
    }
}

fn mora_deck(deck: &Deck, parent_id: Option<i64>, counts: MoraCounts) -> MoraDeck {
    MoraDeck {
        id: deck.id.0,
        name: deck.human_name(),
        parent_id,
        preset_id: deck.config_id().map(|c| c.0),
        kind: if deck.is_filtered() {
            "filtered"
        } else {
            "normal"
        },
        counts,
    }
}

/// The queue of a card that is neither suspended nor buried.
pub(super) fn mora_queue_name(card: &Card) -> &'static str {
    match card.queue {
        CardQueue::New => "new",
        CardQueue::Review => "review",
        _ if card.ctype == CardType::Relearn => "relearning",
        _ => "learning",
    }
}

fn mora_intervals(states: &SchedulingStates) -> MoraIntervals {
    let secs = |s: CardState| s.interval_kind().as_seconds();
    MoraIntervals {
        again: secs(states.again),
        hard: secs(states.hard),
        good: secs(states.good),
        easy: secs(states.easy),
    }
}

fn steps_secs(steps: &[f32]) -> Vec<u32> {
    steps.iter().map(|m| (m * 60.0).round() as u32).collect()
}

fn mora_preset(config: DeckConfig, fsrs: bool) -> MoraPreset {
    let inner = &config.inner;
    MoraPreset {
        id: config.id.0,
        name: config.name.clone(),
        new_per_day: inner.new_per_day,
        reviews_per_day: inner.reviews_per_day,
        learning_steps_secs: steps_secs(&inner.learn_steps),
        relearning_steps_secs: steps_secs(&inner.relearn_steps),
        fsrs: fsrs.then(|| MoraFsrs {
            params: config.fsrs_params().clone(),
            desired_retention: inner.desired_retention,
        }),
    }
}

pub fn mora_notetype(nt: &Arc<Notetype>) -> MoraNotetype {
    let named = |name: &str, ord: Option<u32>, i: usize| MoraNamed {
        name: name.to_string(),
        ord: ord.unwrap_or(i as u32),
    };
    MoraNotetype {
        id: nt.id.0,
        name: nt.name.clone(),
        kind: match nt.config.kind() {
            NotetypeKind::Cloze => "cloze",
            NotetypeKind::Normal => "normal",
        },
        fields: nt
            .fields
            .iter()
            .enumerate()
            .map(|(i, f)| named(&f.name, f.ord, i))
            .collect(),
        templates: nt
            .templates
            .iter()
            .enumerate()
            .map(|(i, t)| named(&t.name, t.ord, i))
            .collect(),
        css_key: mora_css_key(nt),
    }
}

/// Changes with the note type's CSS.
pub fn mora_css_key(nt: &Notetype) -> String {
    mora_key("c", nt.config.css.as_bytes())
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::decks::FilteredSearchTerm;
    use crate::scheduler::answering::MoraAnswer;
    use crate::scheduler::answering::Rating;

    fn add(col: &mut Collection, deck: &str, front: &str) -> CardId {
        let did = col.get_or_create_normal_deck(deck).unwrap().id;
        let nt = col.get_notetype_by_name("Basic").unwrap().unwrap();
        let mut note = nt.new_note();
        note.set_field(0, front).unwrap();
        col.add_note(&mut note, did).unwrap();
        col.storage.card_ids_of_notes(&[note.id]).unwrap()[0]
    }

    fn pack(col: &mut Collection) -> MoraPack {
        col.mora_pack(None).unwrap().unwrap()
    }

    fn render_key(col: &mut Collection, cid: CardId) -> String {
        let card = col.storage.get_card(cid).unwrap().unwrap();
        col.mora_render_key(&card).unwrap()
    }

    #[test]
    fn render_key_follows_content_not_scheduling() {
        let mut col = Collection::new();
        let one = add(&mut col, "Serbian::Verbs", "one");
        let two = add(&mut col, "Serbian::Verbs", "two");
        let before = [render_key(&mut col, one), render_key(&mut col, two)];
        assert_ne!(before[0], before[1]);
        col.mora_answer_card_at(&MoraAnswer {
            card_id: one,
            rating: Rating::Good,
            answered_at: TimestampMillis::now(),
            milliseconds_taken: 1000,
        })
        .unwrap();
        assert_eq!(
            [render_key(&mut col, one), render_key(&mut col, two)],
            before
        );

        let mut last = before[1].clone();
        let mut changed = |col: &mut Collection, what: &str| {
            let key = render_key(col, two);
            assert_ne!(key, last, "{what}");
            last = key;
        };
        col.set_card_flag(&[two], 1).unwrap();
        changed(&mut col, "flag");
        // Within the same second: mtime alone would not show it.
        let nid = col.storage.get_card(two).unwrap().unwrap().note_id;
        let mut note = col.storage.get_note(nid).unwrap().unwrap();
        note.set_field(1, "back").unwrap();
        col.update_note(&mut note).unwrap();
        changed(&mut col, "field");
        let parent = col.get_deck_id("Serbian").unwrap().unwrap();
        col.rename_deck(parent, "Srpski").unwrap();
        changed(&mut col, "deck name");
    }

    #[test]
    fn default_deck_is_listed_while_a_filtered_deck_has_its_cards() {
        let mut col = Collection::new();
        add(&mut col, "Serbian", "other");
        let has_default = |p: &MoraPack| p.decks.iter().any(|d| d.id == 1);
        assert!(!has_default(&pack(&mut col)), "empty: hidden, as in Anki");
        let asked = col.mora_pack(Some(DeckId(1))).unwrap().unwrap();
        assert!(has_default(&asked));
        assert_eq!(asked.queues.len(), 1);

        let cid = add(&mut col, "Default", "mine");
        let mut deck = col.get_or_create_filtered_deck(DeckId(0)).unwrap();
        deck.human_name = "Cram".into();
        deck.config.search_terms = vec![FilteredSearchTerm {
            search: "deck:Default".into(),
            limit: 10,
            order: 0,
        }];
        let cram = col.add_or_update_filtered_deck(deck).unwrap().output;
        let p = pack(&mut col);
        let card = p.cards.iter().find(|c| c.card_id == cid.0).unwrap();
        assert_eq!(card.deck_id, cram.0);
        assert_eq!(card.home_deck_id, Some(1));
        assert!(has_default(&p));
        assert_eq!(
            p.decks.iter().find(|d| d.id == cram.0).unwrap().kind,
            "filtered"
        );
    }

    #[test]
    fn fsrs_state_and_params_are_in_the_pack() {
        let mut col = Collection::new();
        let cid = add(&mut col, "Serbian", "one");
        col.set_config_bool(BoolKey::Fsrs, true, false).unwrap();
        col.mora_answer_card_at(&MoraAnswer {
            card_id: cid,
            rating: Rating::Again,
            answered_at: TimestampMillis::now(),
            milliseconds_taken: 1000,
        })
        .unwrap();
        let p = pack(&mut col);
        assert!(p.presets[0].fsrs.is_some());
        assert!(p.cards[0].memory.as_ref().unwrap().stability > 0.0);
    }

    #[test]
    fn unknown_deck_is_none() {
        let mut col = Collection::new();
        assert!(col.mora_pack(Some(DeckId(42))).unwrap().is_none());
    }
}
