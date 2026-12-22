// Copyright: Anki Software, LLC and contributors
// Modified for Mora (mora-core), 2026-12-20.
// License: GNU AGPL, version 3 or later; http://www.gnu.org/licenses/agpl.html

//! Mora: answering a card at a given moment, for answers that reach the
//! server after they were made (an offline day pack).
//!
//! Upstream answer_card() computes the next state as of now and stamps the
//! card with the current time. Here both come from the answer's own time.

use super::*;

/// An answer the core applies on behalf of a client. The core computes the
/// next state itself from the rating and the time.
#[derive(Clone, Copy)]
pub struct MoraAnswer {
    pub card_id: CardId,
    pub rating: Rating,
    pub answered_at: TimestampMillis,
    pub milliseconds_taken: u32,
}

/// What happened to an answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoraAnswerOutcome {
    /// The card moved to its next state.
    Applied,
    /// The card was changed after the answer; only the review history got it.
    ChangedLater,
}

impl Collection {
    /// Button states as Anki would have shown them at `at`. No load balancer:
    /// it describes today's queue and has no meaning for another moment.
    pub fn mora_scheduling_states_at(
        &mut self,
        cid: CardId,
        at: TimestampSecs,
    ) -> Result<SchedulingStates> {
        let card = self.storage.get_card(cid)?.or_not_found(cid)?;
        Ok(self.mora_card_states_at(card, at)?.1)
    }

    /// The card's current state and its button states at `at`, as in
    /// mora_scheduling_states_at().
    pub(crate) fn mora_card_states_at(
        &mut self,
        card: Card,
        at: TimestampSecs,
    ) -> Result<(CardState, SchedulingStates)> {
        let updater = self.card_state_updater_at(card, Some(at))?;
        let current = updater.current_card_state();
        Ok((current, current.next_states(&updater.state_context(None))))
    }

    /// Answer a card as of `answer.answered_at`: the next state is computed
    /// for that moment, and the card's mtime is that moment too.
    ///
    /// If the card was changed after the answer (its mtime is later), the
    /// answer loses: it goes into the review history only and the card is
    /// kept, as for an op the contract calls `superseded`.
    pub fn mora_answer_card_at(
        &mut self,
        answer: &MoraAnswer,
    ) -> Result<OpOutput<MoraAnswerOutcome>> {
        self.transact(Op::AnswerCard, |col| {
            col.mora_answer_card_at_undoable(answer)
        })
    }

    /// mora_answer_card_at() inside a transaction the caller opened.
    pub(crate) fn mora_answer_card_at_undoable(
        &mut self,
        answer: &MoraAnswer,
    ) -> Result<MoraAnswerOutcome> {
        let card = self
            .storage
            .get_card(answer.card_id)?
            .or_not_found(answer.card_id)?;
        if card.mtime > answer.answered_at.as_secs() {
            self.mora_add_review_only_inner(answer)?;
            return Ok(MoraAnswerOutcome::ChangedLater);
        }
        self.mora_answer_card_at_inner(card, answer)?;
        Ok(MoraAnswerOutcome::Applied)
    }

    fn mora_answer_card_at_inner(&mut self, card: Card, answer: &MoraAnswer) -> Result<()> {
        let at = answer.answered_at.as_secs();
        let day_start = self.mora_day_start()?;
        let original = card.clone();
        let usn = self.usn()?;

        let mut updater = self.card_state_updater_at(card, Some(at))?;
        let mut card_answer = self.mora_card_answer(&updater, answer)?;
        let current = card_answer.current_state;
        let next = card_answer.new_state;
        card_answer.cap_answer_secs(updater.config.inner.cap_answer_time_to_secs);

        let revlog_partial = updater.apply_study_state(current, next)?;
        self.add_partial_revlog(revlog_partial, usn, &card_answer)?;
        // Today's counters and burying belong to today's study. An answer
        // from an earlier day must not reset the deck's day or hide
        // siblings for the rest of today.
        if at >= day_start {
            let deck = updater.deck.clone();
            let mut decks = self.storage.parent_decks(&deck)?;
            decks.push(deck);
            self.update_deck_stats_from_answer(usn, &card_answer, &updater, original.queue)?;
            self.mora_stamp_decks(&decks, at)?;

            let siblings = self.storage.all_cards_of_note(original.note_id)?;
            self.maybe_bury_siblings(&original, &updater.config)?;
            self.mora_stamp_buried(&siblings, at)?;
        }

        let mut card = updater.into_card();
        if !matches!(current, CardState::Filtered(FilteredState::Preview(_))) {
            card.last_review_time = Some(at);
        }
        self.update_card_inner(&mut card, original, usn)?;
        // update_card_inner() stamps the current time; the answer's time
        // decides conflicts with changes made in Anki in the meantime.
        card.mtime = at;
        self.storage.update_card(&card)?;

        if next.leeched() {
            let before = self.storage.get_note(card.note_id)?;
            self.add_leech_tag(card.note_id)?;
            let saved = self.storage.get_note(card.note_id)?;
            if let (Some(before), Some(mut saved)) = (before, saved) {
                if saved.tags != before.tags {
                    saved.mtime = before.mtime.max(at);
                    self.storage.update_note(&saved)?;
                }
            }
        }
        // Queues built before this answer are stale.
        self.clear_study_queues();
        Ok(())
    }

    /// When the current study day began.
    pub(crate) fn mora_day_start(&mut self) -> Result<TimestampSecs> {
        Ok(self.timing_today()?.next_day_at.adding_secs(-86_400))
    }

    /// The timing of a past moment. An answer may be older than the
    /// collection (the intro deck, studied before sign-up): it counts for
    /// the collection's first day, where upstream's count of days wraps.
    pub(super) fn mora_timing_at(&mut self, at: TimestampSecs) -> Result<SchedTimingToday> {
        let mut timing = self.timing_for_timestamp(at)?;
        if at < self.storage.creation_stamp()? {
            timing.days_elapsed = 0;
        }
        Ok(timing)
    }

    // What an answer changes besides its card (deck counters, buried
    // siblings, the leech tag) upstream stamps with the current time. A
    // change the user made after the answer, but which arrives with it or
    // later, would then lose to it. These get the answer's time instead, and
    // never one earlier than they had.

    /// `before`: the decks as they were before a change at `at`.
    pub(crate) fn mora_stamp_decks(&mut self, before: &[Deck], at: TimestampSecs) -> Result<()> {
        for old in before {
            if let Some(mut saved) = self.storage.get_deck(old.id)? {
                if saved != *old {
                    saved.mtime_secs = old.mtime_secs.max(at);
                    self.storage.update_deck(&saved)?;
                    self.state.deck_cache.remove(&old.id);
                }
            }
        }
        Ok(())
    }

    /// `before`: the note's cards as they were before sibling burying. A
    /// card changed after the answer is put back: that change is the later
    /// one.
    fn mora_stamp_buried(&mut self, before: &[Card], at: TimestampSecs) -> Result<()> {
        for old in before {
            if let Some(mut saved) = self.storage.get_card(old.id)? {
                if saved != *old {
                    if old.mtime > at {
                        saved = old.clone();
                    } else {
                        saved.mtime = at;
                    }
                    self.storage.update_card(&saved)?;
                }
            }
        }
        Ok(())
    }

    /// Record an answer in the review history without changing the card.
    /// For an answer that lost a conflict: the card was changed after it,
    /// but the review itself happened and belongs in the statistics.
    pub fn mora_add_review_only(&mut self, answer: &MoraAnswer) -> Result<OpOutput<RevlogId>> {
        self.transact(Op::AnswerCard, |col| col.mora_add_review_only_inner(answer))
    }

    fn mora_add_review_only_inner(&mut self, answer: &MoraAnswer) -> Result<RevlogId> {
        let at = answer.answered_at.as_secs();
        let card = self
            .storage
            .get_card(answer.card_id)?
            .or_not_found(answer.card_id)?;
        let usn = self.usn()?;
        // The updater works on a copy of the card that is never saved. The
        // interval in the entry is what the answer would have given from the
        // card's current state.
        let mut updater = self.card_state_updater_at(card, Some(at))?;
        let mut card_answer = self.mora_card_answer(&updater, answer)?;
        card_answer.cap_answer_secs(updater.config.inner.cap_answer_time_to_secs);
        let partial =
            updater.apply_study_state(card_answer.current_state, card_answer.new_state)?;
        let revlog = partial.into_revlog_entry(
            usn,
            answer.card_id,
            answer.rating.as_number(),
            card_answer.answered_at,
            card_answer.milliseconds_taken,
        );
        self.add_revlog_entry_undoable(revlog)
    }

    /// The upstream answer for `answer`, with the next state computed by the
    /// updater and the review history id moved to the nearest free
    /// millisecond at or after the answer time. Upstream would take the
    /// newest id in the collection plus one, which puts a late answer at
    /// about "now" in the history.
    fn mora_card_answer(
        &mut self,
        updater: &CardStateUpdater,
        answer: &MoraAnswer,
    ) -> Result<CardAnswer> {
        let current = updater.current_card_state();
        let next = pick_state(
            current.next_states(&updater.state_context(None)),
            answer.rating,
        );
        let mut id = answer.answered_at.0;
        while self.storage.get_revlog_entry(RevlogId(id))?.is_some() {
            id += 1;
        }
        Ok(CardAnswer {
            card_id: answer.card_id,
            current_state: current,
            new_state: next,
            rating: answer.rating,
            answered_at: TimestampMillis(id),
            milliseconds_taken: answer.milliseconds_taken,
            custom_data: None,
            from_queue: false,
        })
    }
}

fn pick_state(states: SchedulingStates, rating: Rating) -> CardState {
    match rating {
        Rating::Again => states.again,
        Rating::Hard => states.hard,
        Rating::Good => states.good,
        Rating::Easy => states.easy,
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::card::CardQueue;
    use crate::collection::CollectionBuilder;
    use crate::deckconfig::DeckConfigId;

    const HOUR: i64 = 3600;
    const DAY: i64 = 24 * HOUR;

    fn answer(cid: CardId, rating: Rating, at: TimestampSecs) -> MoraAnswer {
        MoraAnswer {
            card_id: cid,
            rating,
            answered_at: TimestampMillis(at.0 * 1000),
            milliseconds_taken: 3000,
        }
    }

    /// A collection with one note whose card is in review with a 10-day
    /// interval, last reviewed `last_review_days_ago` days ago.
    fn review_card(col: &mut Collection, last_review_days_ago: i64) -> CardId {
        // A fresh collection starts today; age it so that past days exist.
        col.storage
            .set_creation_stamp(TimestampSecs(TimestampSecs::now().0 - 100 * DAY))
            .unwrap();
        col.clear_study_queues();
        col.state.scheduler_info = None;
        let nt = col.get_notetype_by_name("Basic").unwrap().unwrap();
        let mut note = nt.new_note();
        note.set_field(0, "front").unwrap();
        col.add_note(&mut note, DeckId(1)).unwrap();
        let cid = col
            .storage
            .all_card_ids_of_note_in_template_order(note.id)
            .unwrap()[0];
        let mut card = col.storage.get_card(cid).unwrap().unwrap();
        let today = col.timing_today().unwrap().days_elapsed as i32;
        card.ctype = CardType::Review;
        card.queue = CardQueue::Review;
        card.interval = 10;
        card.ease_factor = 2500;
        card.due = today - last_review_days_ago as i32 + 10;
        card.last_review_time = Some(TimestampSecs(
            TimestampSecs::now().0 - last_review_days_ago * DAY,
        ));
        card.mtime = card.last_review_time.unwrap();
        col.storage.update_card(&card).unwrap();
        cid
    }

    /// A new card last changed long ago.
    fn new_card(col: &mut Collection, front: &str) -> CardId {
        col.storage
            .set_creation_stamp(TimestampSecs(TimestampSecs::now().0 - 100 * DAY))
            .unwrap();
        col.clear_study_queues();
        col.state.scheduler_info = None;
        let nt = col.get_notetype_by_name("Basic").unwrap().unwrap();
        let mut note = nt.new_note();
        note.set_field(0, front).unwrap();
        col.add_note(&mut note, DeckId(1)).unwrap();
        let cid = col
            .storage
            .all_card_ids_of_note_in_template_order(note.id)
            .unwrap()[0];
        let mut card = col.storage.get_card(cid).unwrap().unwrap();
        card.mtime = TimestampSecs(TimestampSecs::now().0 - 30 * DAY);
        col.storage.update_card(&card).unwrap();
        cid
    }

    // Experiment: answer in the past. Upstream answer_card() with a past
    // answered_at stamps mtime with now and counts the day from today.
    #[test]
    fn upstream_answer_in_past_uses_now() {
        let mut col = Collection::new();
        let cid = review_card(&mut col, 10);
        let at = TimestampSecs(TimestampSecs::now().0 - DAY);
        let states = col.get_scheduling_states(cid).unwrap();
        let before = TimestampSecs::now();
        col.answer_card(&mut CardAnswer {
            card_id: cid,
            current_state: states.current,
            new_state: states.good,
            rating: Rating::Good,
            answered_at: TimestampMillis(at.0 * 1000),
            milliseconds_taken: 3000,
            custom_data: None,
            from_queue: false,
        })
        .unwrap();
        let card = col.storage.get_card(cid).unwrap().unwrap();
        assert!(card.mtime >= before, "mtime is now, not answered_at");
        let revlog = col.storage.get_revlog_entries_for_card(cid).unwrap();
        assert_eq!(revlog[0].id.0, at.0 * 1000, "revlog id is answered_at");
        assert_eq!(card.last_review_time, Some(at));
    }

    // Experiment: answer in the past with the Mora path. The answer made a
    // day ago is scheduled from that day, mtime is the answer's time.
    #[test]
    fn mora_answer_in_past_counts_from_that_day() {
        let mut col = Collection::new();
        let cid = review_card(&mut col, 10);
        let today = col.timing_today().unwrap().days_elapsed as i32;
        let at = TimestampSecs(TimestampSecs::now().0 - DAY);

        let states_at = col.mora_scheduling_states_at(cid, at).unwrap();
        let states_now = col
            .mora_scheduling_states_at(cid, TimestampSecs::now())
            .unwrap();
        let ivl = |s: CardState| match s {
            CardState::Normal(NormalState::Review(r)) => r.scheduled_days,
            other => panic!("{other:?}"),
        };
        // Yesterday the card was 9 days into a 10-day interval, today 10.
        assert!(ivl(states_at.good) <= ivl(states_now.good));

        col.mora_answer_card_at(&answer(cid, Rating::Good, at))
            .unwrap();
        let card = col.storage.get_card(cid).unwrap().unwrap();
        assert_eq!(card.mtime, at);
        assert_eq!(card.last_review_time, Some(at));
        assert_eq!(card.due, today - 1 + ivl(states_at.good) as i32);
        let revlog = col.storage.get_revlog_entries_for_card(cid).unwrap();
        assert_eq!(revlog.len(), 1);
        assert_eq!(revlog[0].id.0, at.0 * 1000);
        assert_eq!(revlog[0].interval, ivl(states_at.good) as i32);
    }

    // Experiment: the same answer at the same moment gives the same result
    // on the upstream path and on the Mora path.
    #[test]
    fn mora_answer_now_matches_upstream() {
        let mut col1 = Collection::new();
        let mut col2 = Collection::new();
        let c1 = review_card(&mut col1, 10);
        let c2 = review_card(&mut col2, 10);
        let now = TimestampSecs::now();
        let s1 = col1.get_scheduling_states(c1).unwrap();
        let s2 = col2.mora_scheduling_states_at(c2, now).unwrap();
        assert_eq!(format!("{:?}", s1.good), format!("{:?}", s2.good));
        assert_eq!(format!("{:?}", s1.again), format!("{:?}", s2.again));
    }

    // Experiment: learning step. An answer made 2 hours ago on a learning
    // card counts the step from that moment.
    #[test]
    fn mora_learning_step_from_answer_time() {
        let mut col = Collection::new();
        let cid = new_card(&mut col, "new");
        let at = TimestampSecs(TimestampSecs::now().0 - 2 * HOUR);
        // Default learning steps: 1m 10m. Again keeps the card on step 1m.
        col.mora_answer_card_at(&answer(cid, Rating::Again, at))
            .unwrap();
        let card = col.storage.get_card(cid).unwrap().unwrap();
        assert_eq!(card.queue, CardQueue::Learn);
        assert_eq!(card.due as i64, at.0 + 60, "due 1 minute after the answer");
        assert_eq!(card.mtime, at);
    }

    // Experiment: a losing answer goes into the review history only.
    #[test]
    fn mora_review_only_keeps_card() {
        let mut col = Collection::new();
        let cid = review_card(&mut col, 10);
        let before = col.storage.get_card(cid).unwrap().unwrap();
        let at = TimestampSecs(TimestampSecs::now().0 - HOUR);
        let out = col
            .mora_add_review_only(&answer(cid, Rating::Hard, at))
            .unwrap();
        let after = col.storage.get_card(cid).unwrap().unwrap();
        assert_eq!(format!("{before:?}"), format!("{after:?}"));
        let revlog = col.storage.get_revlog_entries_for_card(cid).unwrap();
        assert_eq!(revlog.len(), 1);
        assert_eq!(revlog[0].id, out.output);
        assert_eq!(revlog[0].button_chosen, 2);
    }

    // A card changed after the answer keeps its state; the answer goes into
    // the history only.
    #[test]
    fn answer_older_than_card_change_is_superseded() {
        let mut col = Collection::new();
        let cid = review_card(&mut col, 10);
        let mut card = col.storage.get_card(cid).unwrap().unwrap();
        card.mtime = TimestampSecs(TimestampSecs::now().0 - HOUR);
        col.storage.update_card(&card).unwrap();
        let before = format!("{card:?}");
        let at = TimestampSecs(TimestampSecs::now().0 - 2 * HOUR);
        let out = col
            .mora_answer_card_at(&answer(cid, Rating::Good, at))
            .unwrap();
        assert_eq!(out.output, MoraAnswerOutcome::ChangedLater);
        let after = col.storage.get_card(cid).unwrap().unwrap();
        assert_eq!(before, format!("{after:?}"));
        assert_eq!(
            col.storage.get_revlog_entries_for_card(cid).unwrap().len(),
            1
        );
    }

    // An answer from yesterday keeps today's deck counters and does not
    // bury siblings today.
    #[test]
    fn answer_from_earlier_day_keeps_today_counters() {
        let mut col = Collection::new();
        let today_card = new_card(&mut col, "today");
        let old_card = new_card(&mut col, "yesterday");
        col.mora_answer_card_at(&answer(today_card, Rating::Good, TimestampSecs::now()))
            .unwrap();
        let deck = col.storage.get_deck(DeckId(1)).unwrap().unwrap();
        let today_stats = format!("{:?}", deck.common);
        let yesterday = TimestampSecs(TimestampSecs::now().0 - DAY);
        col.mora_answer_card_at(&answer(old_card, Rating::Good, yesterday))
            .unwrap();
        let deck = col.storage.get_deck(DeckId(1)).unwrap().unwrap();
        assert_eq!(today_stats, format!("{:?}", deck.common));
    }

    // An answer made before the collection existed (the intro deck) counts
    // for its first day, and today's counters stay.
    #[test]
    fn answer_older_than_the_collection() {
        for days in [1, 2, 40] {
            let dir = tempfile::tempdir().unwrap();
            let mut col = CollectionBuilder::new(dir.path().join("collection.anki2"))
                .set_server(true)
                .build()
                .unwrap();
            let nt = col.get_notetype_by_name("Basic").unwrap().unwrap();
            let mut note = nt.new_note();
            note.set_field(0, "front").unwrap();
            col.add_note(&mut note, DeckId(1)).unwrap();
            let mut card = col.storage.all_cards_of_note(note.id).unwrap().remove(0);
            card.mtime = TimestampSecs(TimestampSecs::now().0 - 100 * DAY);
            col.storage.update_card(&card).unwrap();
            let deck = col.storage.get_deck(DeckId(1)).unwrap().unwrap();

            let at = TimestampSecs(TimestampSecs::now().0 - days * DAY);
            col.mora_answer_card_at(&answer(card.id, Rating::Easy, at))
                .unwrap();
            let card = col.storage.get_card(card.id).unwrap().unwrap();
            assert_eq!(card.queue, CardQueue::Review);
            assert!((1..=10).contains(&card.due), "{}", card.due);
            assert_eq!(col.storage.get_deck(DeckId(1)).unwrap().unwrap(), deck);
        }
    }

    // Two answers a minute apart, both before the collection existed, are of
    // one day for FSRS too.
    #[test]
    fn fsrs_counts_days_before_the_collection() {
        let stability = |days: i64| {
            let mut col = Collection::new();
            col.set_config_bool(crate::config::BoolKey::Fsrs, true, false)
                .unwrap();
            let cid = new_card(&mut col, "front");
            let now = TimestampSecs::now();
            if days > 0 {
                col.storage.set_creation_stamp(now).unwrap();
                col.state.scheduler_info = None;
            }
            let at = TimestampSecs(now.0 - 5 * DAY);
            for t in [at, at.adding_secs(60)] {
                col.mora_answer_card_at(&answer(cid, Rating::Good, t))
                    .unwrap();
            }
            let card = col.storage.get_card(cid).unwrap().unwrap();
            card.memory_state.unwrap().stability
        };
        assert_eq!(stability(5), stability(0));
    }

    // A sibling changed after the answer keeps that change.
    #[test]
    fn late_answer_does_not_bury_a_sibling_changed_later() {
        let mut col = Collection::new();
        let mut conf = col
            .storage
            .get_deck_config(DeckConfigId(1))
            .unwrap()
            .unwrap();
        conf.inner.bury_new = true;
        col.storage.update_deck_conf(&conf).unwrap();
        let nt = col
            .get_notetype_by_name("Basic (and reversed card)")
            .unwrap()
            .unwrap();
        let mut note = nt.new_note();
        note.set_field(0, "a").unwrap();
        note.set_field(1, "b").unwrap();
        col.add_note(&mut note, DeckId(1)).unwrap();
        let mut cards = col.storage.all_cards_of_note(note.id).unwrap();
        let now = TimestampSecs::now();
        cards[0].mtime = TimestampSecs(now.0 - 30 * DAY);
        cards[1].mtime = now.adding_secs(10);
        for card in &cards {
            col.storage.update_card(card).unwrap();
        }
        col.mora_answer_card_at(&answer(cards[0].id, Rating::Good, now))
            .unwrap();
        let sibling = col.storage.get_card(cards[1].id).unwrap().unwrap();
        assert_eq!(sibling, cards[1]);
    }

    // A late answer keeps its own time in the history even when newer
    // entries exist, and a second answer in the same millisecond moves by
    // one millisecond.
    #[test]
    fn late_answer_keeps_its_history_time() {
        let mut col = Collection::new();
        let a = review_card(&mut col, 10);
        let b = review_card(&mut col, 10);
        col.mora_answer_card_at(&answer(a, Rating::Good, TimestampSecs::now()))
            .unwrap();
        let at = TimestampSecs(TimestampSecs::now().0 - HOUR);
        col.mora_add_review_only(&answer(b, Rating::Good, at))
            .unwrap();
        col.mora_answer_card_at(&answer(b, Rating::Good, at))
            .unwrap();
        let ids: Vec<i64> = col
            .storage
            .get_revlog_entries_for_card(b)
            .unwrap()
            .iter()
            .map(|e| e.id.0)
            .collect();
        assert_eq!(ids, vec![at.0 * 1000, at.0 * 1000 + 1]);
    }

    // Experiment: button states on a server-mode copy match the client, and
    // the server takes the day boundary from the collection's configured
    // UTC offset, not from the host's time zone.
    #[test]
    fn server_states_match_client_sm2() {
        server_states_match_client(false);
    }

    #[test]
    fn server_states_match_client_fsrs() {
        server_states_match_client(true);
    }

    fn server_states_match_client(fsrs: bool) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("collection.anki2");
        let mut client = CollectionBuilder::new(&path).build().unwrap();
        if fsrs {
            client
                .set_config_bool(crate::config::BoolKey::Fsrs, true, false)
                .unwrap();
        }
        let review = review_card(&mut client, 7);
        let nt = client.get_notetype_by_name("Basic").unwrap().unwrap();
        let mut note = nt.new_note();
        note.set_field(0, "learning").unwrap();
        client.add_note(&mut note, DeckId(1)).unwrap();
        let learning = client
            .storage
            .all_card_ids_of_note_in_template_order(note.id)
            .unwrap()[0];
        let mut new_note = nt.new_note();
        new_note.set_field(0, "new").unwrap();
        client.add_note(&mut new_note, DeckId(1)).unwrap();
        let new = client
            .storage
            .all_card_ids_of_note_in_template_order(new_note.id)
            .unwrap()[0];
        let st = client.get_scheduling_states(learning).unwrap();
        client
            .answer_card(&mut CardAnswer {
                card_id: learning,
                current_state: st.current,
                new_state: st.good,
                rating: Rating::Good,
                answered_at: TimestampMillis::now(),
                milliseconds_taken: 1000,
                custom_data: None,
                from_queue: false,
            })
            .unwrap();
        let client_states: Vec<_> = [review, learning, new]
            .iter()
            .map(|c| format!("{:?}", client.get_scheduling_states(*c).unwrap()))
            .collect();
        client.close(None).unwrap();

        let mut server = CollectionBuilder::new(&path)
            .set_server(true)
            .build()
            .unwrap();
        let server_states: Vec<_> = [review, learning, new]
            .iter()
            .map(|c| format!("{:?}", server.get_scheduling_states(*c).unwrap()))
            .collect();
        assert_eq!(client_states, server_states);

        // A different configured offset moves the server's day boundary.
        let next_day_before = server.timing_today().unwrap().next_day_at;
        // Unset when the client ran in UTC: the server then takes UTC.
        let configured = server.get_configured_utc_offset().unwrap_or(0);
        server
            .set_configured_utc_offset(configured + 12 * 60)
            .unwrap();
        server.clear_study_queues();
        server.state.scheduler_info = None;
        let next_day_after = server.timing_today().unwrap().next_day_at;
        assert_ne!(next_day_before, next_day_after);
    }
}
