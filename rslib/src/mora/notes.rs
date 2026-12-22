// Copyright: Mora contributors
// License: GNU AGPL, version 3 or later; http://www.gnu.org/licenses/agpl.html

//! Notes for the API: one note with its cards, a preview of a note that is
//! not saved, duplicates.

use std::collections::BTreeMap;
use std::collections::HashSet;

use anki_proto::notes::note_fields_check_response::State as NoteFieldsState;
use serde::Serialize;

use super::pack::mora_notetype;
use super::pack::mora_queue_name;
use super::pack::MoraNote;
use super::pack::MoraNotetype;
use super::render::MoraRender;
use super::render::RenderBudget;
use crate::card::CardQueue;
use crate::notes::field_checksum;
use crate::notetype::CardGenContext;
use crate::prelude::*;
use crate::text::normalize_to_nfc;
use crate::text::strip_html_preserving_media_filenames;

#[derive(Serialize)]
pub struct MoraNoteDetail {
    #[serde(flatten)]
    pub note: MoraNote,
    pub cards: Vec<MoraNoteCard>,
}

#[derive(Serialize)]
pub struct MoraNoteCard {
    pub card_id: i64,
    pub ord: u16,
    pub deck_id: i64,
    pub queue: &'static str,
    pub render_key: String,
}

/// A note as the editor holds it, not saved.
pub struct MoraNoteDraft {
    pub notetype_id: NotetypeId,
    pub deck_id: DeckId,
    pub fields: BTreeMap<String, String>,
    pub tags: Vec<String>,
}

/// What is wrong with a draft: a JSON pointer into it and the reason.
#[derive(Debug, PartialEq, Eq)]
pub struct MoraDraftError {
    pub pointer: String,
    pub detail: &'static str,
}

impl Collection {
    pub fn mora_notetype_list(&mut self) -> Result<Vec<MoraNotetype>> {
        Ok(self
            .get_all_notetypes()?
            .iter()
            .map(mora_notetype)
            .collect())
    }

    /// None if there is no such note.
    pub fn mora_note_detail(&mut self, nid: NoteId) -> Result<Option<MoraNoteDetail>> {
        let Some(note) = self.storage.get_note(nid)? else {
            return Ok(None);
        };
        // Cards buried yesterday are not buried any more.
        let timing = self.timing_today()?;
        self.unbury_if_day_rolled_over(timing)?;
        let mut cards = self.storage.all_cards_of_note(nid)?;
        cards.sort_by_key(|c| c.template_idx);
        let cards = cards
            .into_iter()
            .map(|card| {
                Ok(MoraNoteCard {
                    card_id: card.id.0,
                    ord: card.template_idx,
                    deck_id: card.deck_id.0,
                    queue: match card.queue {
                        CardQueue::Suspended => "suspended",
                        CardQueue::SchedBuried | CardQueue::UserBuried => "buried",
                        _ => mora_queue_name(&card),
                    },
                    render_key: self.mora_render_key(&card)?,
                })
            })
            .collect::<Result<_>>()?;
        Ok(Some(MoraNoteDetail {
            note: self.mora_note(&note)?,
            cards,
        }))
    }

    /// Renders of the cards that `note.add` with this draft would make; none
    /// if it would be refused for its text (an empty first field, a cloze
    /// note without a cloze).
    pub fn mora_note_preview(
        &mut self,
        draft: &MoraNoteDraft,
    ) -> Result<std::result::Result<Vec<MoraRender>, MoraDraftError>> {
        let wrong = |pointer: &str, detail| {
            Ok(Err(MoraDraftError {
                pointer: pointer.into(),
                detail,
            }))
        };
        let Some(nt) = self.get_notetype(draft.notetype_id)? else {
            return wrong("/notetype_id", "no such note type");
        };
        match self.get_deck(draft.deck_id)? {
            None => return wrong("/deck_id", "no such deck"),
            Some(deck) if deck.is_filtered() => {
                return wrong("/deck_id", "a filtered deck holds no new notes")
            }
            Some(_) => {}
        }
        let mut note = nt.new_note();
        for (name, value) in &draft.fields {
            let Some(ord) = nt.get_field_ord(name) else {
                let name = name.replace('~', "~0").replace('/', "~1");
                return wrong(&format!("/fields/{name}"), "no such field");
            };
            note.set_field(ord, value.as_str())?;
        }
        note.tags = draft.tags.clone();
        if !matches!(
            self.note_fields_check(&note)?,
            NoteFieldsState::Normal | NoteFieldsState::Duplicate
        ) {
            return Ok(Ok(vec![]));
        }
        // The rest of what adding does to a note before its cards are made.
        note.tags = self.canonify_tags_without_registering(note.tags, Usn(0))?;
        let normalize = self.get_config_bool(BoolKey::NormalizeNoteText);
        note.prepare_for_update(&nt, normalize)?;
        let ctx = CardGenContext::new(nt.as_ref(), None, Usn(0));
        let mut cards = ctx.new_cards_required(&note, &[], true);
        cards.sort_by_key(|c| c.ord);
        let mut renders = vec![];
        let mut budget = RenderBudget::default();
        for c in cards {
            let card = Card {
                template_idx: c.ord as u16,
                deck_id: self.deck_for_adding(Some(draft.deck_id), c.did)?.0,
                ..Default::default()
            };
            let render = self.mora_render(&note, &card, &nt, false)?;
            if !budget.add(&render) {
                return wrong("/fields", "the cards of the note are over 32 MB together");
            }
            renders.push(render);
        }
        Ok(Ok(renders))
    }

    /// Notes of the type whose first field is the same by Anki's rule: the
    /// text without HTML, media names included. An empty field has no
    /// duplicates.
    pub fn mora_duplicates(
        &mut self,
        ntid: NotetypeId,
        fields: &BTreeMap<String, String>,
    ) -> Result<Vec<i64>> {
        let Some(nt) = self.get_notetype(ntid)? else {
            return Ok(vec![]);
        };
        // Field names as note.add reads them: in any case, the last one wins.
        let first_field = |(name, _): &(&String, &String)| nt.get_field_ord(name) == Some(0);
        let Some((_, text)) = fields.iter().rfind(first_field) else {
            return Ok(vec![]);
        };
        let text = if self.get_config_bool(BoolKey::NormalizeNoteText) {
            normalize_to_nfc(text)
        } else {
            text.into()
        };
        let first = strip_html_preserving_media_filenames(&text);
        if first.trim().is_empty() {
            return Ok(vec![]);
        }
        let found: HashSet<i64> = self
            .storage
            .note_fields_by_checksum(ntid, field_checksum(&first))?
            .into_iter()
            .filter(|(_, field)| strip_html_preserving_media_filenames(field) == first)
            .map(|(nid, _)| nid.0)
            .collect();
        let mut found: Vec<i64> = found.into_iter().collect();
        found.sort_unstable();
        Ok(found)
    }
}

#[cfg(test)]
mod test {
    use anki_proto::scheduler::bury_or_suspend_cards_request::Mode;

    use super::*;
    use crate::decks::NativeDeckName;

    fn fields(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn draft(col: &mut Collection, notetype: &str, pairs: &[(&str, &str)]) -> MoraNoteDraft {
        MoraNoteDraft {
            notetype_id: col.get_notetype_by_name(notetype).unwrap().unwrap().id,
            deck_id: col.get_or_create_normal_deck("Serbian").unwrap().id,
            fields: fields(pairs),
            tags: vec![],
        }
    }

    fn questions(col: &mut Collection, draft: &MoraNoteDraft) -> Vec<(u16, String)> {
        col.mora_note_preview(draft)
            .unwrap()
            .unwrap()
            .into_iter()
            .map(|r| (r.ord, r.question_html))
            .collect()
    }

    #[test]
    fn preview_renders_what_the_note_would_create() {
        let mut col = Collection::new();
        let reversed = "Basic (and reversed card)";
        let both = draft(&mut col, reversed, &[("Front", "a"), ("Back", "b")]);
        assert_eq!(
            questions(&mut col, &both),
            [(0, "a".to_string()), (1, "b".to_string())]
        );
        let one = draft(&mut col, reversed, &[("Front", "a")]);
        assert_eq!(questions(&mut col, &one), [(0, "a".to_string())]);
        let empty = draft(&mut col, "Basic", &[("Back", "b")]);
        assert_eq!(questions(&mut col, &empty), []);

        let text = "{{c3::x}} {{c1::y}}";
        let cloze = draft(&mut col, "Cloze", &[("Text", text)]);
        let ords: Vec<u16> = questions(&mut col, &cloze).iter().map(|q| q.0).collect();
        assert_eq!(ords, [0, 2]);
        let no_cloze = draft(&mut col, "Cloze", &[("Text", "plain")]);
        assert_eq!(questions(&mut col, &no_cloze), []);

        let render = col.mora_note_preview(&both).unwrap().unwrap().remove(0);
        assert!(render.card_id.is_none() && render.render_key.is_none());
        assert_eq!(col.storage.total_notes().unwrap(), 0, "nothing is saved");
    }

    #[test]
    fn preview_names_what_is_wrong() {
        let mut col = Collection::new();
        let mut check = |change: fn(&mut MoraNoteDraft), pointer: &str| {
            let mut d = draft(&mut col, "Basic", &[("Front", "a")]);
            change(&mut d);
            let err = col.mora_note_preview(&d).unwrap().unwrap_err();
            assert_eq!(err.pointer, pointer);
        };
        check(|d| d.notetype_id = NotetypeId(42), "/notetype_id");
        check(|d| d.deck_id = DeckId(42), "/deck_id");
        check(
            |d| d.fields = fields(&[("Front/Back", "x")]),
            "/fields/Front~1Back",
        );
    }

    #[test]
    fn preview_refuses_a_filtered_deck() {
        let mut col = Collection::new();
        let mut d = draft(&mut col, "Basic", &[("Front", "a")]);
        let mut cram = Deck::new_filtered();
        cram.name = NativeDeckName::from_human_name("Cram");
        col.add_deck(&mut cram).unwrap();
        d.deck_id = cram.id;
        let err = col.mora_note_preview(&d).unwrap().unwrap_err();
        assert_eq!(err.pointer, "/deck_id");
    }

    /// The preview is what the render of the added note is.
    #[test]
    fn preview_matches_the_note_when_added() {
        let mut col = Collection::new();
        let reversed = "Basic (and reversed card)";
        let mut nt = (*col.get_notetype_by_name(reversed).unwrap().unwrap()).clone();
        nt.templates[0].config.q_format = "{{Front}} {{Deck}} {{Tags}}".into();
        nt.templates[1].config.q_format = "{{Back}}{{#Tags}}{{Deck}}{{/Tags}}".into();
        // The template's deck is gone: the note's deck is used.
        nt.templates[0].config.target_deck_id = 42;
        col.update_notetype(&mut nt, false).unwrap();
        let pairs: [&[(&str, &str)]; 3] = [
            &[("front", "a"), ("Back", "b")],
            // A control character is not text.
            &[("Front", "a"), ("Back", "\u{b}")],
            // Decomposed: an "i" and its accent.
            &[("Front", "i\u{301}<img src=\"i\u{301}.png\">")],
        ];
        for (i, pairs) in pairs.into_iter().enumerate() {
            for tags in [vec![], vec![" "], vec!["b a", "a", "B"]] {
                let mut d = draft(&mut col, reversed, pairs);
                d.tags = tags.iter().map(|t| t.to_string()).collect();
                let preview = col.mora_note_preview(&d).unwrap().unwrap();

                let mut note = nt.new_note();
                for (name, value) in &d.fields {
                    note.set_field(nt.get_field_ord(name).unwrap(), value.as_str())
                        .unwrap();
                }
                note.tags = d.tags.clone();
                col.add_note(&mut note, d.deck_id).unwrap();
                let mut cards = col.storage.all_cards_of_note(note.id).unwrap();
                cards.sort_by_key(|c| c.template_idx);
                let cids: Vec<_> = cards.iter().map(|c| c.id).collect();
                let added = col.mora_render_cards(&cids, false).unwrap().unwrap();
                let show = |r: &MoraRender| {
                    (
                        r.ord,
                        r.question_html.clone(),
                        r.answer_html.clone(),
                        r.media.clone(),
                    )
                };
                let preview: Vec<_> = preview.iter().map(show).collect();
                let added: Vec<_> = added.renders.iter().map(show).collect();
                assert_eq!(preview, added, "draft {i}, tags {tags:?}");
            }
        }
    }

    #[test]
    fn note_detail_shows_every_card() {
        let mut col = Collection::new();
        let nt = col
            .get_notetype_by_name("Basic (and reversed card)")
            .unwrap()
            .unwrap();
        let mut note = nt.new_note();
        note.set_field(0, "a").unwrap();
        note.set_field(1, "b").unwrap();
        col.add_note(&mut note, DeckId(1)).unwrap();
        let cards = col.storage.all_cards_of_note(note.id).unwrap();
        col.bury_or_suspend_cards(&[cards[0].id], Mode::Suspend)
            .unwrap();
        col.bury_or_suspend_cards(&[cards[1].id], Mode::BuryUser)
            .unwrap();
        let today = col.timing_today().unwrap().days_elapsed;
        col.set_last_unburied_day(today).unwrap();
        let detail = col.mora_note_detail(note.id).unwrap().unwrap();
        let queues: Vec<_> = detail.cards.iter().map(|c| (c.ord, c.queue)).collect();
        assert_eq!(queues, [(0, "suspended"), (1, "buried")]);
        let json = serde_json::to_value(&detail).unwrap();
        assert_eq!(json["note_id"], note.id.0);
        assert_eq!(json["fields"]["Front"], "a");
        assert!(col.mora_note_detail(NoteId(42)).unwrap().is_none());
        // The next day.
        col.set_last_unburied_day(today + 100).unwrap();
        let detail = col.mora_note_detail(note.id).unwrap().unwrap();
        assert_eq!(detail.cards[1].queue, "new");
    }

    #[test]
    fn duplicates_follow_ankis_rule() {
        let mut col = Collection::new();
        let nt = col.get_notetype_by_name("Basic").unwrap().unwrap();
        let mut nids = vec![];
        for front in ["<b>caj</b>", "caj", "kafa", "x <img src=\"a.png\">"] {
            let mut note = nt.new_note();
            note.set_field(0, front).unwrap();
            col.add_note(&mut note, DeckId(1)).unwrap();
            nids.push(note.id.0);
        }
        let mut find = |front: &str| {
            col.mora_duplicates(nt.id, &fields(&[("Front", front), ("Nope", "x")]))
                .unwrap()
        };
        assert_eq!(find("<i>caj</i>"), nids[..2]);
        assert_eq!(find("x"), [0i64; 0], "the image counts");
        assert_eq!(find("x <img src=\"a.png\">"), [nids[3]]);
        assert_eq!(find("<br>"), [0i64; 0]);
        let lower = fields(&[("front", "kafa")]);
        assert_eq!(col.mora_duplicates(nt.id, &lower).unwrap(), [nids[2]]);
        let other = fields(&[("Front", "caj")]);
        assert!(col
            .mora_duplicates(NotetypeId(42), &other)
            .unwrap()
            .is_empty());
    }
}
