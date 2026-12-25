// Copyright: Mora contributors
// License: GNU AGPL, version 3 or later; http://www.gnu.org/licenses/agpl.html

//! Study settings of one deck.
//!
//! In Anki they live in a preset that any number of decks share, and a deck
//! may override some of them. A change here is for one deck: it goes to the
//! deck's own value if it has one, otherwise to its preset, and a preset that
//! decks outside this one use too is copied first.

use std::collections::HashSet;

use serde::Deserialize;
use serde::Serialize;

use crate::deckconfig::DeckConfig;
use crate::prelude::*;
use crate::search::JoinSearches;
use crate::search::Negated;
use crate::search::StateKind;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct MoraDeckSettings {
    pub new_per_day: u32,
    pub reviews_per_day: u32,
    pub fsrs_enabled: bool,
    pub desired_retention: Option<f32>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct MoraSettingsChange {
    pub before: MoraDeckSettings,
    pub after: MoraDeckSettings,
}

/// New values; None leaves a setting as it is.
pub(super) struct MoraNewSettings {
    pub new_per_day: Option<u32>,
    pub reviews_per_day: Option<u32>,
    pub desired_retention: Option<f32>,
}

impl Collection {
    /// None if there is no such deck or it is filtered: such a deck has no
    /// settings.
    pub fn mora_deck_settings(&mut self, did: DeckId) -> Result<Option<MoraDeckSettings>> {
        match self.storage.get_deck(did)? {
            Some(deck) if !deck.is_filtered() => Ok(Some(self.mora_settings_of(&deck)?)),
            _ => Ok(None),
        }
    }

    fn mora_settings_of(&self, deck: &Deck) -> Result<MoraDeckSettings> {
        let config = self.mora_preset_of(deck)?;
        let own = deck.normal()?;
        let fsrs_enabled = self.get_config_bool(BoolKey::Fsrs);
        Ok(MoraDeckSettings {
            new_per_day: own.new_limit.unwrap_or(config.inner.new_per_day),
            reviews_per_day: own.review_limit.unwrap_or(config.inner.reviews_per_day),
            fsrs_enabled,
            desired_retention: fsrs_enabled.then(|| deck.effective_desired_retention(&config)),
        })
    }

    fn mora_preset_of(&self, deck: &Deck) -> Result<DeckConfig> {
        let id = deck.config_id().or_invalid("a filtered deck")?;
        self.get_deck_config(id, true)?.or_not_found(id)
    }

    /// Change the settings of a normal deck, inside a transaction. None if
    /// the preset was changed after `at`: the later change stays.
    pub(super) fn mora_change_settings(
        &mut self,
        deck: Deck,
        new: &MoraNewSettings,
        at: TimestampSecs,
    ) -> Result<Option<MoraSettingsChange>> {
        let before = self.mora_settings_of(&deck)?;
        let old_preset = self.mora_preset_of(&deck)?;
        let old_preset_id = deck.config_id();
        let mut preset = old_preset.clone();
        let mut changed = deck.clone();
        let own = changed.normal_mut()?;
        set(
            new.new_per_day,
            &mut own.new_limit,
            &mut preset.inner.new_per_day,
        );
        set(
            new.reviews_per_day,
            &mut own.review_limit,
            &mut preset.inner.reviews_per_day,
        );
        set(
            new.desired_retention,
            &mut own.desired_retention,
            &mut preset.inner.desired_retention,
        );

        let all_decks = self.storage.get_all_decks()?;
        let subtree: HashSet<DeckId> = self
            .storage
            .deck_with_children(deck.id)?
            .into_iter()
            .map(|d| d.id)
            .collect();
        // The subdecks that follow a change of the preset.
        let on_preset = |d: &Deck| subtree.contains(&d.id) && d.config_id() == old_preset_id;
        let mut copy_id = None;
        if preset != old_preset {
            if old_preset.mtime_secs > at {
                return Ok(None);
            }
            let shared = all_decks
                .iter()
                .any(|d| d.config_id() == Some(old_preset.id) && !on_preset(d));
            if shared {
                preset.id.0 = 0;
                preset.name = self.mora_free_preset_name(&deck.human_name())?;
            }
            self.add_or_update_deck_config(&mut preset)?;
            preset.mtime_secs = at;
            self.storage.update_deck_conf(&preset)?;
            copy_id = shared.then_some(preset.id);
        }

        let usn = self.usn()?;
        for original in all_decks.iter().filter(|d| subtree.contains(&d.id)) {
            let mut updated = if original.id == deck.id {
                changed.clone()
            } else {
                original.clone()
            };
            if let Some(id) = copy_id.filter(|_| on_preset(original)) {
                updated.normal_mut()?.config_id = id.0;
            }
            self.update_deck_inner(&mut updated, original.clone(), usn)?;
        }
        self.mora_stamp_decks(&all_decks, at)?;

        let after =
            self.mora_settings_of(&self.storage.get_deck(deck.id)?.or_not_found(deck.id)?)?;
        if let Some(retention) = after
            .desired_retention
            .filter(|_| after.desired_retention != before.desired_retention)
        {
            let decks: Vec<DeckId> = if deck.normal()?.desired_retention.is_some() {
                vec![deck.id]
            } else {
                all_decks
                    .iter()
                    .filter(|d| on_preset(d))
                    .filter(|d| d.normal().is_ok_and(|n| n.desired_retention.is_none()))
                    .map(|d| d.id)
                    .collect()
            };
            self.mora_set_retention_of_cards(&decks, retention, usn)?;
        }
        Ok(Some(MoraSettingsChange { before, after }))
    }

    /// Anki keeps the target retention on each card too, for sorting and
    /// statistics. The cards are sent to clients, but their `mtime` stays: a
    /// new one would beat answers given before this change and not sent yet.
    fn mora_set_retention_of_cards(
        &mut self,
        decks: &[DeckId],
        retention: f32,
        usn: Usn,
    ) -> Result<()> {
        let search = SearchBuilder::from_decks(decks).and(StateKind::New.negated());
        for mut card in self.all_cards_for_search(search)? {
            if card.desired_retention.is_some() {
                card.desired_retention = Some(retention);
                card.usn = usn;
                self.storage.update_card(&card)?;
            }
        }
        Ok(())
    }

    fn mora_free_preset_name(&self, name: &str) -> Result<String> {
        let mut free = name.to_string();
        let mut n = 2;
        while self.storage.get_deck_config_id_by_name(&free)?.is_some() {
            free = format!("{name} {n}");
            n += 1;
        }
        Ok(free)
    }
}

/// Set a value where it lives: in the deck, if the deck has its own.
fn set<T>(new: Option<T>, own: &mut Option<T>, preset: &mut T) {
    if let Some(new) = new {
        match own {
            Some(own) => *own = new,
            None => *preset = new,
        }
    }
}
