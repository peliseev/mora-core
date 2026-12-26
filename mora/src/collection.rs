// Copyright: Mora contributors
// License: GNU AGPL, version 3 or later; http://www.gnu.org/licenses/agpl.html

//! `POST`, `GET` and `DELETE /core/v1/collection`.

use std::fs;
use std::path::Path;

use anki::mora::mora_time;
use anki::mora::MoraCollectionInfo;
use anki::sync::http_server::mora::MoraOpen;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::response::Response;
use axum::Json;
use serde::Deserialize;
use serde_json::json;

use crate::api::Body;
use crate::api::Caller;
use crate::api::CoreState;
use crate::problem;

/// Templates a collection is created from. The intro decks do not exist
/// yet: until they do, `intro-*` give an empty collection, like `empty`.
const TEMPLATES: &[&str] = &["empty", "intro-ru", "intro-en"];

#[derive(Deserialize)]
struct CreateCollection {
    template: String,
}

pub async fn create_collection(
    State(core): State<CoreState>,
    caller: Caller,
    Body(body): Body,
) -> Result<Response, Response> {
    let req: CreateCollection = parse_json(&body)?;
    if !TEMPLATES.contains(&req.template.as_str()) {
        return Err(validation_failed(
            "/template",
            &format!("unknown template, one of: {}", TEMPLATES.join(", ")),
        ));
    }
    let caller = caller.ignore_offset();
    let info = core
        .with_col(&caller, MoraOpen::Create, |col| col.mora_collection_info())
        .await?;
    let folder = core.user_folder(&caller)?;
    Ok((StatusCode::CREATED, Json(info_json(&folder, &info))).into_response())
}

pub async fn get_collection(
    State(core): State<CoreState>,
    caller: Caller,
) -> Result<Response, Response> {
    let caller = caller.ignore_offset();
    let info = core
        .with_col(&caller, MoraOpen::Existing, |col| {
            col.mora_collection_info()
        })
        .await?;
    let folder = core.user_folder(&caller)?;
    Ok(Json(info_json(&folder, &info)).into_response())
}

/// Everything the core keeps for the user. The account is gone, so a running
/// Anki sync is not waited for.
pub async fn delete_collection(
    State(core): State<CoreState>,
    caller: Caller,
) -> Result<Response, Response> {
    let server = core.server.clone();
    let found = tokio::task::spawn_blocking(move || server.mora_delete_user(&caller.user))
        .await
        .map_err(|e| problem::internal(&format!("blocking task: {e}")))?
        .map_err(|e| problem::internal(&format!("delete user: {e}")))?;
    if found {
        Ok(StatusCode::NO_CONTENT.into_response())
    } else {
        Err(problem::not_found("The user has no collection."))
    }
}

fn info_json(folder: &Path, info: &MoraCollectionInfo) -> serde_json::Value {
    let collection_bytes: u64 = ["collection.anki2", "collection.anki2-wal"]
        .iter()
        .filter_map(|f| fs::metadata(folder.join(f)).ok())
        .map(|m| m.len())
        .sum();
    let media_bytes: u64 = fs::read_dir(folder.join("media"))
        .map(|entries| {
            entries
                .filter_map(|e| e.ok()?.metadata().ok())
                .filter(|m| m.is_file())
                .map(|m| m.len())
                .sum()
        })
        .unwrap_or(0);
    json!({
        "created_at": mora_time(info.created_at.0),
        "collection_bytes": collection_bytes,
        "media_bytes": media_bytes,
        "note_count": info.note_count,
        "card_count": info.card_count,
    })
}

/// A JSON body; anything else is `400 invalid_request`.
pub fn parse_json<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T, Response> {
    serde_json::from_slice(body).map_err(|e| problem::invalid_request(&e.to_string()))
}

pub fn validation_failed(pointer: &str, detail: &str) -> Response {
    let body = json!({
        "code": "validation_failed",
        "title": "Invalid data.",
        "status": 422,
        "errors": [{"pointer": pointer, "detail": detail}],
    });
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        [(axum::http::header::CONTENT_TYPE, "application/problem+json")],
        body.to_string(),
    )
        .into_response()
}
