// Copyright: Mora contributors
// License: GNU AGPL, version 3 or later; http://www.gnu.org/licenses/agpl.html

//! `GET /core/v1/today`: the day pack.

use std::collections::HashMap;

use anki::mora::mora_key;
use anki::mora::mora_time_millis;
use anki::mora::pack::MoraPack;
use anki::prelude::DeckId;
use anki::prelude::TimestampMillis;
use anki::sync::http_server::mora::MoraOpen;
use axum::extract::rejection::QueryRejection;
use axum::extract::Query;
use axum::extract::State;
use axum::http::header;
use axum::response::IntoResponse;
use axum::response::Response;
use serde::Serialize;

use crate::api::Caller;
use crate::api::CoreState;
use crate::problem;

#[derive(Serialize)]
struct Pack {
    pack_id: String,
    generated_at: String,
    #[serde(flatten)]
    pack: MoraPack,
}

pub async fn get_today(
    State(core): State<CoreState>,
    caller: Caller,
    query: Result<Query<HashMap<String, String>>, QueryRejection>,
) -> Result<Response, Response> {
    let Query(query) = query.map_err(|e| problem::invalid_request(&e.body_text()))?;
    let deck_id = match query.get("deck_id") {
        None => None,
        Some(v) => Some(
            v.parse::<i64>()
                .ok()
                .filter(|id| *id >= 1)
                .map(DeckId)
                .ok_or_else(|| problem::invalid_request("deck_id must be a positive integer"))?,
        ),
    };
    let pack = core
        .with_col(&caller, MoraOpen::Existing, move |col| {
            col.mora_pack(deck_id)
        })
        .await?
        .ok_or_else(|| problem::not_found("No such deck."))?;
    let body = serde_json::to_vec(&pack).map_err(|e| problem::internal(&e.to_string()))?;
    let pack = Pack {
        // The same content gives the same id: the gateway's ETag.
        pack_id: mora_key("p", &body),
        generated_at: mora_time_millis(TimestampMillis::now().0),
        pack,
    };
    let body = serde_json::to_vec(&pack).map_err(|e| problem::internal(&e.to_string()))?;
    Ok(([(header::CONTENT_TYPE, "application/json")], body).into_response())
}
