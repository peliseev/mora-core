// Copyright: Mora contributors
// License: GNU AGPL, version 3 or later; http://www.gnu.org/licenses/agpl.html

//! Decks, note types and notes: what the app shows outside a study session.

use std::collections::BTreeMap;

use anki::decks::DeckId;
use anki::mora::notes::MoraNoteDraft;
use anki::notes::NoteId;
use anki::notetype::NotetypeId;
use anki::sync::http_server::mora::MoraOpen;
use axum::extract::Path;
use axum::extract::State;
use axum::response::IntoResponse;
use axum::response::Response;
use axum::Json;
use serde::Deserialize;
use serde_json::json;

use crate::api::path_id;
use crate::api::Body;
use crate::api::Caller;
use crate::api::CoreState;
use crate::collection::parse_json;
use crate::collection::validation_failed;
use crate::problem;

pub async fn list_decks(
    State(core): State<CoreState>,
    caller: Caller,
) -> Result<Response, Response> {
    let decks = core
        .with_col(&caller, MoraOpen::Existing, |col| col.mora_deck_list())
        .await?;
    Ok(Json(json!({ "decks": decks })).into_response())
}

pub async fn get_deck_settings(
    State(core): State<CoreState>,
    caller: Caller,
    Path(id): Path<String>,
) -> Result<Response, Response> {
    let id = DeckId(path_id(&id)?);
    let settings = core
        .with_col(&caller.ignore_offset(), MoraOpen::Existing, move |col| {
            col.mora_deck_settings(id)
        })
        .await?
        .ok_or_else(|| problem::not_found("No such deck, or a filtered one."))?;
    Ok(Json(settings).into_response())
}

pub async fn list_notetypes(
    State(core): State<CoreState>,
    caller: Caller,
) -> Result<Response, Response> {
    let notetypes = core
        .with_col(&caller.ignore_offset(), MoraOpen::Existing, |col| {
            col.mora_notetype_list()
        })
        .await?;
    Ok(Json(json!({ "notetypes": notetypes })).into_response())
}

pub async fn get_note(
    State(core): State<CoreState>,
    caller: Caller,
    Path(id): Path<String>,
) -> Result<Response, Response> {
    let id = NoteId(path_id(&id)?);
    let note = core
        .with_col(&caller.ignore_offset(), MoraOpen::Existing, move |col| {
            col.mora_note_detail(id)
        })
        .await?
        .ok_or_else(|| problem::not_found("No such note."))?;
    Ok(Json(note).into_response())
}

#[derive(Deserialize)]
struct NoteDraft {
    notetype_id: i64,
    deck_id: i64,
    fields: BTreeMap<String, String>,
    #[serde(default)]
    tags: Vec<String>,
}

pub async fn preview_note(
    State(core): State<CoreState>,
    caller: Caller,
    Body(body): Body,
) -> Result<Response, Response> {
    let draft: NoteDraft = parse_json(&body)?;
    check_id("notetype_id", draft.notetype_id)?;
    check_id("deck_id", draft.deck_id)?;
    let draft = MoraNoteDraft {
        notetype_id: NotetypeId(draft.notetype_id),
        deck_id: DeckId(draft.deck_id),
        fields: draft.fields,
        tags: draft.tags,
    };
    let renders = core
        .with_col(&caller.ignore_offset(), MoraOpen::Existing, move |col| {
            col.mora_note_preview(&draft)
        })
        .await?
        .map_err(|e| validation_failed(&e.pointer, e.detail))?;
    Ok(Json(json!({ "renders": renders })).into_response())
}

#[derive(Deserialize)]
struct FindDuplicates {
    notetype_id: i64,
    fields: BTreeMap<String, String>,
}

pub async fn find_duplicates(
    State(core): State<CoreState>,
    caller: Caller,
    Body(body): Body,
) -> Result<Response, Response> {
    let req: FindDuplicates = parse_json(&body)?;
    check_id("notetype_id", req.notetype_id)?;
    let note_ids = core
        .with_col(&caller.ignore_offset(), MoraOpen::Existing, move |col| {
            col.mora_duplicates(NotetypeId(req.notetype_id), &req.fields)
        })
        .await?;
    Ok(Json(json!({ "note_ids": note_ids })).into_response())
}

fn check_id(name: &str, id: i64) -> Result<(), Response> {
    if id < 1 {
        return Err(problem::invalid_request(&format!(
            "/{name}: an id is a positive integer"
        )));
    }
    Ok(())
}
