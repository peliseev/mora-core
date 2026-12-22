// Copyright: Mora contributors
// License: GNU AGPL, version 3 or later; http://www.gnu.org/licenses/agpl.html

//! The collection API `/core/v1` (`mora/api/core-api.yaml`).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anki::collection::Collection;
use anki::sync::http_server::mora::MoraOpen;
use anki::sync::http_server::SimpleServer;
use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::response::Response;
use axum::routing::get;
use axum::routing::post;
use axum::Router;

use crate::collection;
use crate::ops;
use crate::problem;
use crate::today;

/// How long an operation waits for an Anki sync session before
/// `collection_busy` (the contract says 10 s).
const BUSY_TIMEOUT: Duration = Duration::from_secs(10);

/// The device's UTC offset range in `X-Mora-Utc-Offset`, minutes east.
const UTC_OFFSET_RANGE: std::ops::RangeInclusive<i32> = -720..=840;

pub struct Core {
    pub server: Arc<SimpleServer>,
}

pub type CoreState = Arc<Core>;

pub fn router(core: CoreState) -> Router {
    Router::new()
        .route(
            "/core/v1/collection",
            get(collection::get_collection)
                .post(collection::create_collection)
                .delete(crate::not_implemented),
        )
        .route("/core/v1/today", get(today::get_today))
        .route("/core/v1/ops", post(ops::apply_ops))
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

impl Core {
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
