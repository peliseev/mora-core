// Copyright: Mora contributors
// License: GNU AGPL, version 3 or later; http://www.gnu.org/licenses/agpl.html

//! The collection API `/core/v1` (`mora/api/core-api.yaml`).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anki::collection::Collection;
use anki::sync::http_server::mora::MoraOpen;
use anki::sync::http_server::SimpleServer;
use axum::body::Bytes;
use axum::extract::DefaultBodyLimit;
use axum::extract::FromRequest;
use axum::extract::FromRequestParts;
use axum::extract::Request;
use axum::http::header;
use axum::http::request::Parts;
use axum::http::HeaderMap;
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::get;
use axum::routing::post;
use axum::Router;
use tokio::sync::Semaphore;

use crate::collection;
use crate::history;
use crate::imports;
use crate::ops;
use crate::problem;
use crate::reads;
use crate::render;
use crate::today;

/// How long an operation waits for an Anki sync session before
/// `collection_busy` (the contract says 10 s).
pub const BUSY_TIMEOUT: Duration = Duration::from_secs(10);

/// The gateway passes on bodies up to 8 MiB.
const MAX_BODY_BYTES: usize = 9 * 1024 * 1024;

/// The device's UTC offset range in `X-Mora-Utc-Offset`, minutes east.
const UTC_OFFSET_RANGE: std::ops::RangeInclusive<i32> = -720..=840;

pub struct Core {
    pub server: Arc<SimpleServer>,
    /// One import at a time on the server: each holds the whole package's
    /// notes and cards in memory.
    pub importing: Arc<Semaphore>,
}

pub type CoreState = Arc<Core>;

pub fn router(core: CoreState) -> Router {
    Router::new()
        .route(
            "/core/v1/collection",
            get(collection::get_collection)
                .post(collection::create_collection)
                .delete(collection::delete_collection),
        )
        .route("/core/v1/today", get(today::get_today))
        .route("/core/v1/decks", get(reads::list_decks))
        .route(
            "/core/v1/decks/{deck_id}/settings",
            get(reads::get_deck_settings),
        )
        .route("/core/v1/stats", get(history::get_stats))
        .route("/core/v1/notetypes", get(reads::list_notetypes))
        .route("/core/v1/notes/{note_id}", get(reads::get_note))
        .route("/core/v1/notes/preview", post(reads::preview_note))
        .route("/core/v1/notes/duplicates", post(reads::find_duplicates))
        .route("/core/v1/cards", get(history::search_cards))
        .route("/core/v1/cards/render", post(render::render_cards))
        .route(
            "/core/v1/notetypes/{notetype_id}/css",
            get(render::get_notetype_css),
        )
        .route(
            "/core/v1/media/{name}",
            get(render::get_media).put(crate::not_implemented),
        )
        .route("/core/v1/ops", post(ops::apply_ops))
        .route("/core/v1/imports", post(imports::import_package))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(core)
}

/// Who calls: the user of `X-Mora-User` (checked by the headers layer) and
/// their device's UTC offset, if the gateway passed it.
pub struct Caller {
    pub user: String,
    pub utc_offset: Option<i32>,
}

impl Caller {
    /// For a route whose contract has no `X-Mora-Utc-Offset`: storing the
    /// offset changes the collection's config, which Anki syncs whole.
    pub fn ignore_offset(self) -> Caller {
        Caller {
            utc_offset: None,
            ..self
        }
    }
}

impl<S: Send + Sync> FromRequestParts<S> for Caller {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let user = parts
            .headers
            .get("x-mora-user")
            .and_then(|v| v.to_str().ok())
            .map(str::to_ascii_lowercase)
            .ok_or_else(|| problem::invalid_request("no X-Mora-User"))?;
        let utc_offset = match parts.headers.get("x-mora-utc-offset") {
            None => None,
            Some(v) => Some(
                v.to_str()
                    .ok()
                    .and_then(|s| s.trim().parse::<i32>().ok())
                    .filter(|m| UTC_OFFSET_RANGE.contains(m))
                    .ok_or_else(|| {
                        problem::invalid_request(
                            "X-Mora-Utc-Offset must be an integer from -720 to 840",
                        )
                    })?,
            ),
        };
        Ok(Caller { user, utc_offset })
    }
}

/// The request body; one over the limit is `413 too_large`.
pub struct Body(pub Bytes);

impl<S: Send + Sync> FromRequest<S> for Body {
    type Rejection = Response;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        Bytes::from_request(req, state)
            .await
            .map(Body)
            .map_err(|e| {
                if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
                    problem::too_large("The body is over the limit.")
                } else {
                    problem::invalid_request(&e.body_text())
                }
            })
    }
}

/// An Anki id in a path; anything else names nothing.
pub fn path_id(id: &str) -> Result<i64, Response> {
    id.parse::<i64>()
        .ok()
        .filter(|id| *id >= 1)
        .ok_or_else(|| problem::not_found("No such id."))
}

/// Whether `If-None-Match` holds `tag` (with its quotes).
pub fn etag_matches(headers: &HeaderMap, tag: &str) -> bool {
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .any(|t| t == "*" || t.strip_prefix("W/").unwrap_or(t) == tag)
}

impl Core {
    pub fn new(server: Arc<SimpleServer>) -> Core {
        Core {
            server,
            importing: Arc::new(Semaphore::new(1)),
        }
    }

    /// Run `op` on the caller's collection on a blocking thread, once no
    /// Anki sync session is active. The device's UTC offset is stored
    /// first, so that the day boundary follows it.
    pub async fn with_col<T, F>(
        &self,
        caller: &Caller,
        open: MoraOpen,
        op: F,
    ) -> Result<T, Response>
    where
        T: Send + 'static,
        F: FnOnce(&mut Collection) -> anki::error::Result<T> + Send + 'static,
    {
        let server = self.server.clone();
        let user = caller.user.clone();
        let offset = caller.utc_offset;
        tokio::task::spawn_blocking(move || {
            server.mora_with_col_blocking(&user, BUSY_TIMEOUT, open, move |col| {
                if let Some(mins) = offset {
                    col.mora_set_utc_offset(mins)?;
                }
                op(col)
            })
        })
        .await
        .map_err(|e| problem::internal(&format!("blocking task: {e}")))?
        .map_err(problem::from_col_error)
    }

    pub fn user_folder(&self, caller: &Caller) -> Result<PathBuf, Response> {
        self.server
            .mora_user_folder(&caller.user)
            .ok_or_else(|| problem::internal("not a multi-user server"))
    }
}
