// Copyright: Mora contributors
// License: GNU AGPL, version 3 or later; http://www.gnu.org/licenses/agpl.html

//! What the review history says, for a lesson: a search for cards with their
//! last answers and a summary of a deck over the last days.

use std::collections::BTreeMap;
use std::collections::HashMap;

use rusqlite::params;
use serde::Serialize;

use super::mora_time_millis;
use super::pack::mora_queue_name;
use super::pack::MoraFields;
use crate::card::CardQueue;
use crate::prelude::*;
use crate::revlog::RevlogReviewKind;
use crate::search::Node;
use crate::search::SearchNode;
use crate::search::SortMode;
use crate::search::TryIntoSearch;
use crate::text::html_to_text_line;
use crate::text::without_combining;

const LAST_ANSWERS: usize = 5;
const INTRODUCED_LIMIT: usize = 40;
const STRUGGLING_LIMIT: usize = 20;
const STRUGGLING_DAYS: i64 = 14;
const DAY_MS: i64 = 86_400_000;

/// Which of a revlog's rows are answers: not a manual change of the due date
/// or a reschedule.
const ANSWERS: &str = "ease > 0 and type in (0, 1, 2, 3)";

/// `state` of a search. The numbers are Anki's line between a young and a
/// mature card, and what counts as not sticking.
const STATES: [(&str, &str); 6] = [
    ("new", "is:new -is:suspended"),
    ("learning", "is:learn -is:suspended"),
    ("young", "is:review -is:learn prop:ivl<21 -is:suspended"),
    ("mature", "is:review -is:learn prop:ivl>=21 -is:suspended"),
    ("suspended", "is:suspended"),
    (
        STRUGGLING,
        "(rated:14:1 or prop:lapses>=3 or tag:leech) -is:suspended",
    ),
];
const STRUGGLING: &str = "struggling";

/// The search behind a state of the contract; None if there is no such state.
pub fn mora_state_search(state: &str) -> Option<&'static str> {
    STATES
        .iter()
        .find(|(name, _)| *name == state)
        .map(|(_, search)| *search)
}

/// Filters of a card search, joined with "and".
#[derive(Default)]
pub struct MoraCardSearch {
    pub text: Option<String>,
    /// From mora_state_search().
    pub state: Option<&'static str>,
    pub tag: Option<String>,
    pub deck_id: Option<DeckId>,
    /// Only cards with a lower id: the next page.
    pub before: Option<CardId>,
    pub limit: usize,
}

#[derive(Serialize)]
pub struct MoraCardPage {
    pub total: usize,
    pub items: Vec<MoraCardHistory>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Serialize)]
pub struct MoraCardHistory {
    pub card_id: i64,
    pub note_id: i64,
    pub notetype_id: i64,
    pub deck_id: i64,
    pub ord: u16,
    pub fields: MoraFields,
    pub tags: Vec<String>,
    pub queue: &'static str,
    pub interval_days: u32,
    pub lapses: u32,
    pub last_answers: Vec<MoraPastAnswer>,
}

#[derive(Serialize)]
pub struct MoraPastAnswer {
    pub at: String,
    pub rating: &'static str,
}

#[derive(Serialize)]
pub struct MoraDeckStats {
    pub from: String,
    pub to: String,
    pub days: Vec<MoraStudiedDay>,
    pub reviews: MoraReviews,
    pub introduced: MoraCardSample,
    pub struggling: MoraCardSample,
}

#[derive(Default, Serialize)]
pub struct MoraStudiedDay {
    pub date: String,
    pub answers: u32,
    pub again: u32,
    pub new_cards: u32,
    pub taken_ms: u64,
}

#[derive(Default, Serialize)]
pub struct MoraReviews {
    pub total: u32,
    pub passed: u32,
}

#[derive(Serialize)]
pub struct MoraCardSample {
    pub total: usize,
    pub cards: Vec<MoraCardHistory>,
}

impl Collection {
    /// Cards that match every filter, newest first; None if there is no such
    /// deck.
    pub fn mora_search_cards(&mut self, search: &MoraCardSearch) -> Result<Option<MoraCardPage>> {
        // Cards buried yesterday are not buried any more.
        let timing = self.timing_today()?;
        self.unbury_if_day_rolled_over(timing)?;
        let mut filters: Vec<Node> = vec![];
        if let Some(did) = search.deck_id {
            match self.mora_deck_filter(did)? {
                Some(filter) => filters.push(filter),
                None => return Ok(None),
            }
        }
        if let Some(state) = search.state {
            filters.push(state.try_into_search()?);
        }
        if let Some(tag) = non_empty(&search.tag) {
            filters.push(SearchNode::from_tag_name(tag).into());
        }
        if let Some(text) = non_empty(&search.text) {
            filters.push(SearchNode::from_note_ids(self.mora_notes_with_text(text)?).into());
        }
        if filters.is_empty() {
            filters.push(SearchNode::WholeCollection.into());
        }
        let mut found = self.search_cards(SearchBuilder::all(filters), SortMode::NoOrder)?;
        found.sort_unstable_by(|a, b| b.cmp(a));
        let total = found.len();
        if let Some(before) = search.before {
            found.retain(|cid| *cid < before);
        }
        let more = found.len() > search.limit;
        found.truncate(search.limit);
        Ok(Some(MoraCardPage {
            total,
            next_cursor: found.last().filter(|_| more).map(|cid| cid.to_string()),
            items: self.mora_card_histories(&found)?,
        }))
    }

    /// How a deck with its subdecks was studied over the last `days` Anki
    /// days, today included; None if there is no such deck.
    pub fn mora_deck_stats(&mut self, did: DeckId, days: u32) -> Result<Option<MoraDeckStats>> {
        let timing = self.timing_today()?;
        self.unbury_if_day_rolled_over(timing)?;
        let Some(deck) = self.mora_deck_filter(did)? else {
            return Ok(None);
        };
        let end = timing.next_day_at.as_millis().0;
        let offset = self.local_utc_offset_for_user()?;
        let today = timing
            .next_day_at
            .adding_secs(-86_400)
            .datetime(offset)?
            .date_naive();
        let date = |days_ago: i64| (today - chrono::Duration::days(days_ago)).to_string();
        let days_ago = |ms: i64| (end - 1 - ms) / DAY_MS;

        let since = end - days as i64 * DAY_MS;
        // By days ago, so that the last day comes first.
        let mut per_day: BTreeMap<i64, MoraStudiedDay> = BTreeMap::new();
        let mut reviews = MoraReviews::default();
        let mut introduced: Vec<(i64, CardId)> = vec![];
        {
            let guard = self.search_cards_into_table(deck.clone(), SortMode::NoOrder)?;
            let db = &guard.col.storage.db;
            let mut stmt = db.prepare(&format!(
                "select id, ease, type, time from revlog
                 where id >= ? and id < ? and {ANSWERS}
                 and cid in (select cid from search_cids)"
            ))?;
            let mut rows = stmt.query(params![since, end])?;
            while let Some(row) = rows.next()? {
                let (id, ease, kind): (i64, u8, u8) = (row.get(0)?, row.get(1)?, row.get(2)?);
                let day = per_day.entry(days_ago(id)).or_default();
                day.answers += 1;
                day.again += (ease == 1) as u32;
                day.taken_ms += row.get::<_, u32>(3)? as u64;
                if kind == RevlogReviewKind::Review as u8 {
                    reviews.total += 1;
                    reviews.passed += (ease > 1) as u32;
                }
            }
            let mut stmt = db.prepare(&format!(
                "select min(id) as first, cid from revlog
                 where {ANSWERS} and cid in (select cid from search_cids)
                 group by cid having first >= ? and first < ?
                 order by first desc"
            ))?;
            let mut rows = stmt.query(params![since, end])?;
            while let Some(row) = rows.next()? {
                introduced.push((row.get(0)?, row.get(1)?));
            }
        }
        for (first, _) in &introduced {
            per_day.entry(days_ago(*first)).or_default().new_cards += 1;
        }
        let introduced: Vec<CardId> = introduced.into_iter().map(|(_, cid)| cid).collect();
        let struggling = self.mora_struggling(deck, end)?;
        Ok(Some(MoraDeckStats {
            from: date(days as i64 - 1),
            to: date(0),
            days: per_day
                .into_iter()
                .rev()
                .map(|(ago, day)| MoraStudiedDay {
                    date: date(ago),
                    ..day
                })
                .collect(),
            reviews,
            introduced: self.mora_card_sample(&introduced, INTRODUCED_LIMIT)?,
            struggling: self.mora_card_sample(&struggling, STRUGGLING_LIMIT)?,
        }))
    }

    /// Cards of the deck that do not stick, most often failed lately first.
    fn mora_struggling(&mut self, deck: Node, day_end_ms: i64) -> Result<Vec<CardId>> {
        let state = mora_state_search(STRUGGLING).or_invalid("no such state")?;
        let search = SearchBuilder::all([deck, state.try_into_search()?]);
        let guard = self.search_cards_into_table(search, SortMode::NoOrder)?;
        let storage = &guard.col.storage;
        let failed: HashMap<CardId, u32> = storage
            .db
            .prepare(&format!(
                "select cid, count(*) from revlog
                 where id >= ? and ease = 1 and {ANSWERS}
                 and cid in (select cid from search_cids)
                 group by cid"
            ))?
            .query_map([day_end_ms - STRUGGLING_DAYS * DAY_MS], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let mut cards = storage.all_searched_cards()?;
        cards.sort_by_key(|c| {
            let failed = failed.get(&c.id).copied().unwrap_or_default();
            std::cmp::Reverse((failed, c.lapses, c.id))
        });
        Ok(cards.into_iter().map(|c| c.id).collect())
    }

    /// Cards of the deck and its subdecks, those out in a filtered deck
    /// included.
    fn mora_deck_filter(&mut self, did: DeckId) -> Result<Option<Node>> {
        if self.storage.get_deck(did)?.is_none() {
            return Ok(None);
        }
        let decks: Vec<DeckId> = self
            .storage
            .deck_with_children(did)?
            .into_iter()
            .map(|d| d.id)
            .collect();
        Ok(Some(SearchBuilder::from_decks(&decks).try_into_search()?))
    }

    /// Anki's own text search looks into the HTML and folds the case of Latin
    /// letters only: "Привет" would not be found by "привет".
    fn mora_notes_with_text(&mut self, text: &str) -> Result<Vec<NoteId>> {
        let fold = |s: &str| without_combining(s).to_lowercase();
        let text = fold(text);
        let mut found = vec![];
        let mut stmt = self.storage.db.prepare("select id, flds from notes")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let fields = row.get_ref(1)?.as_str()?;
            if fields
                .split('\x1f')
                .any(|f| fold(&html_to_text_line(f, false)).contains(&text))
            {
                found.push(row.get(0)?);
            }
        }
        Ok(found)
    }

    fn mora_card_sample(&mut self, cards: &[CardId], limit: usize) -> Result<MoraCardSample> {
        Ok(MoraCardSample {
            total: cards.len(),
            cards: self.mora_card_histories(&cards[..cards.len().min(limit)])?,
        })
    }

    fn mora_card_histories(&mut self, cards: &[CardId]) -> Result<Vec<MoraCardHistory>> {
        cards
            .iter()
            .map(|&cid| {
                let card = self.storage.get_card(cid)?.or_not_found(cid)?;
                let note = self
                    .storage
                    .get_note(card.note_id)?
                    .or_not_found(card.note_id)?;
                let note = self.mora_note(&note)?;
                Ok(MoraCardHistory {
                    card_id: cid.0,
                    note_id: note.note_id,
                    notetype_id: note.notetype_id,
                    deck_id: card.original_or_current_deck_id().0,
                    ord: card.template_idx,
                    fields: note.fields,
                    tags: note.tags,
                    queue: mora_card_queue(&card),
                    interval_days: card.interval,
                    lapses: card.lapses,
                    last_answers: self.mora_last_answers(cid)?,
                })
            })
            .collect()
    }

    fn mora_last_answers(&self, cid: CardId) -> Result<Vec<MoraPastAnswer>> {
        let mut answers: Vec<MoraPastAnswer> = self
            .storage
            .db
            .prepare_cached(&format!(
                "select id, ease from revlog where cid = ? and {ANSWERS}
                 order by id desc limit {LAST_ANSWERS}"
            ))?
            .query_map([cid], |row| {
                Ok(MoraPastAnswer {
                    at: mora_time_millis(row.get(0)?),
                    rating: match row.get::<_, u8>(1)? {
                        1 => "again",
                        2 => "hard",
                        3 => "good",
                        _ => "easy",
                    },
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        answers.reverse();
        Ok(answers)
    }
}

/// The queue of any card, a suspended or buried one included.
pub(super) fn mora_card_queue(card: &Card) -> &'static str {
    match card.queue {
        CardQueue::Suspended => "suspended",
        CardQueue::SchedBuried | CardQueue::UserBuried => "buried",
        _ => mora_queue_name(card),
    }
}

fn non_empty(text: &Option<String>) -> Option<&str> {
    text.as_deref().map(str::trim).filter(|t| !t.is_empty())
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::card::CardType;
    use crate::collection::CollectionBuilder;
    use crate::revlog::RevlogEntry;

    /// A server collection of a user three hours east of UTC.
    fn collection() -> Collection {
        let mut col = CollectionBuilder::default()
            .set_server(true)
            .build()
            .unwrap();
        col.mora_set_utc_offset(180).unwrap();
        col
    }

    fn add(col: &mut Collection, deck: &str, front: &str) -> Card {
        let did = col.get_or_create_normal_deck(deck).unwrap().id;
        let nt = col.get_notetype_by_name("Basic").unwrap().unwrap();
        let mut note = nt.new_note();
        note.set_field(0, front).unwrap();
        note.set_field(1, "back").unwrap();
        col.add_note(&mut note, did).unwrap();
        col.storage.all_cards_of_note(note.id).unwrap().remove(0)
    }

    fn in_review(col: &mut Collection, card: &mut Card, interval: u32, lapses: u32) {
        card.ctype = CardType::Review;
        card.queue = CardQueue::Review;
        card.interval = interval;
        card.lapses = lapses;
        col.storage.update_card(card).unwrap();
    }

    /// An answer `days_ago` Anki days ago, `mins` before the end of that day.
    fn answered(
        col: &mut Collection,
        card: &Card,
        (days_ago, mins): (i64, i64),
        ease: u8,
        kind: RevlogReviewKind,
    ) {
        let end = col.timing_today().unwrap().next_day_at.as_millis().0;
        let entry = RevlogEntry {
            id: RevlogId(end - days_ago * DAY_MS - mins * 60_000),
            cid: card.id,
            button_chosen: ease,
            taken_millis: 1000,
            review_kind: kind,
            ..Default::default()
        };
        col.storage.add_revlog_entry(&entry, true).unwrap();
    }

    fn find(col: &mut Collection, search: MoraCardSearch) -> Vec<i64> {
        let search = MoraCardSearch {
            limit: 50,
            ..search
        };
        let page = col.mora_search_cards(&search).unwrap().unwrap();
        assert_eq!(page.total, page.items.len());
        page.items.iter().map(|c| c.card_id).collect()
    }

    #[test]
    fn text_is_found_as_the_user_sees_it() {
        let mut col = collection();
        let kuca = add(&mut col, "Serbian", "<div class=\"x\">Kuća</div>").id.0;
        let privet = add(&mut col, "Russian", "Привет,<br>мир &amp; дом").id.0;
        let percent = add(&mut col, "Serbian", "100%_*").id.0;
        let mut text = |text: &str| {
            find(
                &mut col,
                MoraCardSearch {
                    text: Some(text.into()),
                    ..Default::default()
                },
            )
        };
        for found in ["kuca", "KUĆA", " kuća "] {
            assert_eq!(text(found), [kuca], "{found}");
        }
        for found in ["привет", "мир & дом", "привет, мир"] {
            assert_eq!(text(found), [privet], "{found}");
        }
        assert_eq!(text("0%_*"), [percent], "no wildcards");
        assert_eq!(text("div"), [0i64; 0], "HTML is not text");
        assert_eq!(text("k_ca"), [0i64; 0]);
        assert_eq!(
            text(" "),
            [percent, privet, kuca],
            "no filter, newest first"
        );
    }

    #[test]
    fn states_tags_and_decks_narrow_the_search() {
        let mut col = collection();
        let new = add(&mut col, "Serbian", "new");
        let mut young = add(&mut col, "Serbian::Verbs", "young");
        in_review(&mut col, &mut young, 20, 0);
        let mut mature = add(&mut col, "English", "mature");
        in_review(&mut col, &mut mature, 21, 3);
        let mut suspended = add(&mut col, "English", "suspended");
        in_review(&mut col, &mut suspended, 5, 9);
        suspended.queue = CardQueue::Suspended;
        col.storage.update_card(&suspended).unwrap();
        answered(&mut col, &young, (13, 1), 1, RevlogReviewKind::Review);
        let mut old_failure = add(&mut col, "English", "failed long ago");
        in_review(&mut col, &mut old_failure, 5, 1);
        answered(&mut col, &old_failure, (14, 1), 1, RevlogReviewKind::Review);
        let mut note = col.storage.get_note(young.note_id).unwrap().unwrap();
        note.tags = vec!["sr::A1".into()];
        col.update_note(&mut note).unwrap();

        let mut state = |state: &str| {
            find(
                &mut col,
                MoraCardSearch {
                    state: Some(mora_state_search(state).unwrap()),
                    ..Default::default()
                },
            )
        };
        assert_eq!(state("new"), [new.id.0]);
        assert_eq!(state("learning"), [0i64; 0]);
        assert_eq!(state("young"), [old_failure.id.0, young.id.0]);
        assert_eq!(state("mature"), [mature.id.0]);
        assert_eq!(state("suspended"), [suspended.id.0]);
        assert_eq!(state("struggling"), [mature.id.0, young.id.0]);
        assert!(mora_state_search("due").is_none());

        let mut tag = |tag: &str| {
            find(
                &mut col,
                MoraCardSearch {
                    tag: Some(tag.into()),
                    ..Default::default()
                },
            )
        };
        assert_eq!(tag("sr"), [young.id.0], "with subtags");
        assert_eq!(tag("sr::a1"), [young.id.0]);
        assert_eq!(tag("s_"), [0i64; 0]);

        let serbian = col.get_deck_id("Serbian").unwrap();
        let in_deck = |search| MoraCardSearch {
            deck_id: serbian,
            ..search
        };
        assert_eq!(
            find(&mut col, in_deck(Default::default())),
            [young.id.0, new.id.0]
        );
        let struggling = MoraCardSearch {
            state: mora_state_search("struggling"),
            ..Default::default()
        };
        assert_eq!(find(&mut col, in_deck(struggling)), [young.id.0]);
        let nowhere = MoraCardSearch {
            deck_id: Some(DeckId(42)),
            ..Default::default()
        };
        assert!(col.mora_search_cards(&nowhere).unwrap().is_none());
    }

    #[test]
    fn a_found_card_comes_with_its_last_answers() {
        let mut col = collection();
        let mut card = add(&mut col, "Serbian", "dobar dan");
        in_review(&mut col, &mut card, 12, 2);
        for (days_ago, ease) in [(9, 4), (8, 1), (6, 2), (4, 3), (3, 3), (1, 1)] {
            answered(
                &mut col,
                &card,
                (days_ago, 1),
                ease,
                RevlogReviewKind::Review,
            );
        }
        // Not an answer: the due date was set by hand.
        answered(&mut col, &card, (0, 1), 0, RevlogReviewKind::Manual);
        let search = MoraCardSearch {
            limit: 1,
            ..Default::default()
        };
        let found = col.mora_search_cards(&search).unwrap().unwrap();
        let found = &found.items[0];
        let ratings: Vec<_> = found.last_answers.iter().map(|a| a.rating).collect();
        assert_eq!(ratings, ["again", "hard", "good", "good", "again"]);
        assert!(found.last_answers[3].at < found.last_answers[4].at);
        assert_eq!(
            (found.queue, found.interval_days, found.lapses),
            ("review", 12, 2)
        );
    }

    #[test]
    fn pages_go_through_every_card_once() {
        let mut col = collection();
        let mut cards: Vec<i64> = (0..5)
            .map(|i| add(&mut col, "Serbian", &format!("card {i}")).id.0)
            .collect();
        cards.reverse();
        let mut seen = vec![];
        let mut before = None;
        loop {
            let search = MoraCardSearch {
                limit: 2,
                before,
                ..Default::default()
            };
            let page = col.mora_search_cards(&search).unwrap().unwrap();
            assert_eq!(page.total, 5);
            seen.extend(page.items.iter().map(|c| c.card_id));
            match page.next_cursor {
                Some(cursor) => before = Some(CardId(cursor.parse().unwrap())),
                None => break,
            }
        }
        assert_eq!(seen, cards);
    }

    #[test]
    fn stats_cover_the_days_and_the_deck_asked_for() {
        use RevlogReviewKind::*;
        let mut col = collection();
        let mut old = add(&mut col, "Serbian", "old");
        in_review(&mut col, &mut old, 30, 1);
        let mut fresh = add(&mut col, "Serbian::Verbs", "fresh");
        in_review(&mut col, &mut fresh, 1, 0);
        let other = add(&mut col, "English", "other");

        answered(&mut col, &old, (20, 5), 3, Learning);
        // The first minute of the period and the last one before it.
        answered(&mut col, &old, (6, 24 * 60), 1, Review);
        answered(&mut col, &old, (7, 1), 1, Review);
        answered(&mut col, &old, (1, 30), 3, Review);
        answered(&mut col, &old, (1, 20), 0, Manual);
        answered(&mut col, &fresh, (1, 10), 1, Learning);
        answered(&mut col, &fresh, (1, 5), 3, Learning);
        answered(&mut col, &other, (1, 5), 3, Learning);

        let serbian = col.get_deck_id("Serbian").unwrap().unwrap();
        let stats = col.mora_deck_stats(serbian, 7).unwrap().unwrap();
        let days: Vec<_> = stats
            .days
            .iter()
            .map(|d| (d.answers, d.again, d.new_cards, d.taken_ms))
            .collect();
        assert_eq!(days, [(1, 1, 0, 1000), (3, 1, 1, 3000)]);
        assert_eq!(stats.days[0].date, stats.from);
        // The day starts at 4:00 three hours east of UTC.
        let user_day = |days_ago: i64| {
            let shifted = TimestampSecs::now().0 - 3600 - days_ago * 86_400;
            super::super::mora_time(shifted)[..10].to_string()
        };
        assert_eq!(stats.to, user_day(0));
        assert_eq!(stats.from, user_day(6));
        assert_eq!(stats.days[1].date, user_day(1));
        assert_eq!((stats.reviews.total, stats.reviews.passed), (2, 1));
        assert_eq!(stats.introduced.total, 1);
        assert_eq!(stats.introduced.cards[0].card_id, fresh.id.0);
        let struggling: Vec<_> = stats.struggling.cards.iter().map(|c| c.card_id).collect();
        assert_eq!(struggling, [old.id.0, fresh.id.0], "failed twice, once");

        let today = col.mora_deck_stats(serbian, 1).unwrap().unwrap();
        assert!(today.days.is_empty() && today.introduced.cards.is_empty());
        assert_eq!(today.struggling.total, 2, "whatever the period");
        assert!(col.mora_deck_stats(DeckId(42), 7).unwrap().is_none());
    }
}
