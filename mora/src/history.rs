// Copyright: Mora contributors
// License: GNU AGPL, version 3 or later; http://www.gnu.org/licenses/agpl.html

//! Cards with their answers and the summary of a deck, see rslib's
//! `mora::history`.

use anki::mora::history::mora_state_search;
use anki::mora::history::MoraCardSearch;
use anki::prelude::CardId;
use anki::prelude::DeckId;
use anki::sync::http_server::mora::MoraOpen;
use axum::extract::rejection::QueryRejection;
use axum::extract::Query;
use axum::extract::State;
use axum::response::IntoResponse;
use axum::response::Response;
use axum::Json;
use serde::Deserialize;

use crate::api::Caller;
use crate::api::CoreState;
use crate::problem;

const LIMIT: std::ops::RangeInclusive<usize> = 1..=200;
const DEFAULT_LIMIT: usize = 50;
const DAYS: std::ops::RangeInclusive<u32> = 1..=365;
const DEFAULT_DAYS: u32 = 7;

#[derive(Deserialize)]
pub struct CardsQuery {
    text: Option<String>,
    state: Option<String>,
    tag: Option<String>,
    deck_id: Option<i64>,
    limit: Option<usize>,
    cursor: Option<String>,
}

pub async fn search_cards(
    State(core): State<CoreState>,
    caller: Caller,
    query: Result<Query<CardsQuery>, QueryRejection>,
) -> Result<Response, Response> {
    let Query(query) = query.map_err(|e| problem::invalid_request(&e.body_text()))?;
    let search = MoraCardSearch {
        text: query.text,
        state: query
            .state
            .map(|s| mora_state_search(&s).ok_or_else(|| problem::invalid_request("unknown state")))
            .transpose()?,
        tag: query.tag,
        deck_id: query.deck_id.map(deck_id).transpose()?,
        before: query
            .cursor
            .map(|c| {
                c.parse()
                    .map(CardId)
                    .map_err(|_| problem::invalid_request("cursor is not from this search"))
            })
            .transpose()?,
        limit: in_range("limit", query.limit.unwrap_or(DEFAULT_LIMIT), LIMIT)?,
    };
    let page = core
        .with_col(&caller.ignore_offset(), MoraOpen::Existing, move |col| {
            col.mora_search_cards(&search)
        })
        .await?
        .ok_or_else(|| problem::not_found("No such deck."))?;
    Ok(Json(page).into_response())
}

#[derive(Deserialize)]
pub struct StatsQuery {
    deck_id: i64,
    days: Option<u32>,
}

pub async fn get_stats(
    State(core): State<CoreState>,
    caller: Caller,
    query: Result<Query<StatsQuery>, QueryRejection>,
) -> Result<Response, Response> {
    let Query(query) = query.map_err(|e| problem::invalid_request(&e.body_text()))?;
    let did = deck_id(query.deck_id)?;
    let days = in_range("days", query.days.unwrap_or(DEFAULT_DAYS), DAYS)?;
    let stats = core
        .with_col(&caller.ignore_offset(), MoraOpen::Existing, move |col| {
            col.mora_deck_stats(did, days)
        })
        .await?
        .ok_or_else(|| problem::not_found("No such deck."))?;
    Ok(Json(stats).into_response())
}

fn deck_id(id: i64) -> Result<DeckId, Response> {
    in_range("deck_id", id, 1..=i64::MAX).map(DeckId)
}

fn in_range<T: PartialOrd + std::fmt::Display>(
    name: &str,
    value: T,
    range: std::ops::RangeInclusive<T>,
) -> Result<T, Response> {
    if range.contains(&value) {
        Ok(value)
    } else {
        Err(problem::invalid_request(&format!(
            "{name} must be from {} to {}",
            range.start(),
            range.end()
        )))
    }
}
