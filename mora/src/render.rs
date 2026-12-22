// Copyright: Mora contributors
// License: GNU AGPL, version 3 or later; http://www.gnu.org/licenses/agpl.html

//! `POST /core/v1/cards/render` and what a render refers to: note type CSS
//! and media files.

use std::io::ErrorKind;

use anki::mora::mora_media_path;
use anki::mora::mora_sha1_hex;
use anki::notetype::NotetypeId;
use anki::prelude::CardId;
use anki::sync::http_server::mora::MoraOpen;
use axum::extract::rejection::PathRejection;
use axum::extract::Path;
use axum::extract::State;
use axum::http::header;
use axum::http::HeaderMap;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::response::Response;
use axum::Json;
use serde::Deserialize;

use crate::api::etag_matches;
use crate::api::path_id;
use crate::api::Body;
use crate::api::Caller;
use crate::api::CoreState;
use crate::collection::parse_json;
use crate::problem;

const MAX_CARDS: usize = 200;

#[derive(Deserialize)]
struct RenderCards {
    card_ids: Vec<i64>,
    #[serde(default)]
    scripts: Scripts,
}

#[derive(Deserialize, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Scripts {
    #[default]
    Keep,
    Strip,
}

pub async fn render_cards(
    State(core): State<CoreState>,
    caller: Caller,
    Body(body): Body,
) -> Result<Response, Response> {
    let req: RenderCards = parse_json(&body)?;
    if req.card_ids.is_empty() || req.card_ids.len() > MAX_CARDS {
        return Err(problem::invalid_request(&format!(
            "card_ids must hold 1 to {MAX_CARDS} ids"
        )));
    }
    if req.card_ids.iter().any(|id| *id < 1) {
        return Err(problem::invalid_request("a card id is a positive integer"));
    }
    let ids: Vec<CardId> = req.card_ids.into_iter().map(CardId).collect();
    let renders = core
        .with_col(&caller.ignore_offset(), MoraOpen::Existing, move |col| {
            col.mora_render_cards(&ids, req.scripts == Scripts::Strip)
        })
        .await?
        .ok_or_else(|| problem::too_large("The renders are over 32 MB: ask for fewer cards."))?;
    Ok(Json(renders).into_response())
}

pub async fn get_notetype_css(
    State(core): State<CoreState>,
    caller: Caller,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, Response> {
    let id = NotetypeId(path_id(&id)?);
    let (css_key, css) = core
        .with_col(&caller.ignore_offset(), MoraOpen::Existing, move |col| {
            col.mora_notetype_css(id)
        })
        .await?
        .ok_or_else(|| problem::not_found("No such note type."))?;
    Ok(cacheable(
        &headers,
        &css_key,
        "text/css; charset=utf-8",
        css.into_bytes(),
    ))
}

/// A file of the user's media folder. The collection is not opened: media
/// changes by its own sync.
pub async fn get_media(
    State(core): State<CoreState>,
    caller: Caller,
    name: Result<Path<String>, PathRejection>,
    headers: HeaderMap,
) -> Result<Response, Response> {
    let folder = core.user_folder(&caller)?.join("media");
    let missing = || problem::not_found("No such media file.");
    // Not UTF-8 after decoding.
    let Path(name) = name.map_err(|_| missing())?;
    let path = mora_media_path(&folder, &name).ok_or_else(missing)?;
    let data = match tokio::fs::read(&path).await {
        Ok(data) => data,
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::IsADirectory) => {
            return Err(missing())
        }
        Err(e) => return Err(problem::internal(&format!("read media: {e}"))),
    };
    let content_type = mime_guess::from_path(&path).first_or_octet_stream();
    let tag = mora_sha1_hex(&data);
    Ok(cacheable(&headers, &tag, content_type.as_ref(), data))
}

/// The body with `ETag: "<key>"`, or 304 if the client has it.
fn cacheable(headers: &HeaderMap, key: &str, content_type: &str, body: Vec<u8>) -> Response {
    let tag = format!("\"{key}\"");
    if etag_matches(headers, &tag) {
        return (StatusCode::NOT_MODIFIED, [(header::ETAG, tag)]).into_response();
    }
    (
        [
            (header::ETAG, tag),
            (header::CONTENT_TYPE, content_type.to_string()),
        ],
        body,
    )
        .into_response()
}
