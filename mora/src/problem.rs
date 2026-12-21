// Copyright: Mora contributors
// License: GNU AGPL, version 3 or later; http://www.gnu.org/licenses/agpl.html

//! Errors as `application/problem+json` (RFC 9457) with the machine `code`
//! of `api/README.md`.

use anki::error::AnkiError;
use anki::sync::http_server::mora::MoraColError;
use axum::http::header;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::response::Response;
use serde_json::json;

/// Seconds the gateway is told to wait after `collection_busy`.
const BUSY_RETRY_AFTER_SECS: u32 = 5;

pub fn problem(status: StatusCode, code: &str, title: &str) -> Response {
    problem_with(status, code, title, None)
}

pub fn problem_with(status: StatusCode, code: &str, title: &str, detail: Option<&str>) -> Response {
    let mut body = json!({"code": code, "title": title, "status": status.as_u16()});
    if let Some(detail) = detail {
        body["detail"] = detail.into();
    }
    (
        status,
        [(header::CONTENT_TYPE, "application/problem+json")],
        body.to_string(),
    )
        .into_response()
}

pub fn invalid_request(detail: &str) -> Response {
    problem_with(
        StatusCode::BAD_REQUEST,
        "invalid_request",
        "The request does not follow the contract.",
        Some(detail),
    )
}

pub fn not_found(detail: &str) -> Response {
    problem_with(
        StatusCode::NOT_FOUND,
        "not_found",
        "Not found.",
        Some(detail),
    )
}

pub fn internal(detail: &str) -> Response {
    eprintln!("mora-core: internal error: {detail}");
    problem(
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal",
        "Internal error.",
    )
}

pub fn from_col_error(err: MoraColError) -> Response {
    match err {
        MoraColError::Busy => {
            let mut resp = problem_with(
                StatusCode::SERVICE_UNAVAILABLE,
                "collection_busy",
                "Anki is syncing the collection.",
                Some("An Anki sync session did not end in time."),
            );
            resp.headers_mut().insert(
                header::RETRY_AFTER,
                BUSY_RETRY_AFTER_SECS.to_string().parse().unwrap(),
            );
            resp
        }
        MoraColError::NoCollection | MoraColError::NoUser => {
            not_found("The user has no collection.")
        }
        MoraColError::Exists => problem(
            StatusCode::CONFLICT,
            "already_exists",
            "The collection exists.",
        ),
        MoraColError::Open(e) => internal(&format!("open collection: {e}")),
        MoraColError::Op(e) => from_anki_error(e),
    }
}

pub fn from_anki_error(err: AnkiError) -> Response {
    match err {
        AnkiError::NotFound { .. } => not_found(&err.to_string()),
        AnkiError::InvalidInput { .. } => problem_with(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation_failed",
            "Invalid data.",
            Some(&err.to_string()),
        ),
        other => internal(&format!("{other:?}")),
    }
}
