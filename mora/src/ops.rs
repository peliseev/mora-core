// Copyright: Mora contributors
// License: GNU AGPL, version 3 or later; http://www.gnu.org/licenses/agpl.html

//! `POST /core/v1/ops`: the op log, see rslib's `mora::ops`.

use anki::sync::http_server::mora::MoraOpen;
use axum::extract::State;
use axum::response::IntoResponse;
use axum::response::Response;
use axum::Json;
use chrono::DateTime;
use serde_json::json;
use serde_json::Value;

use crate::api::Body;
use crate::api::Caller;
use crate::api::CoreState;
use crate::collection::parse_json;
use crate::is_uuid;
use crate::problem;

const MAX_OPS: usize = 500;

pub async fn apply_ops(
    State(core): State<CoreState>,
    caller: Caller,
    Body(body): Body,
) -> Result<Response, Response> {
    let body: Value = parse_json(&body)?;
    let ops = check_ops(&body).map_err(|e| problem::invalid_request(&e))?;
    let results = core
        .with_col(&caller, MoraOpen::Existing, move |col| {
            col.mora_apply_ops(&ops)
        })
        .await?;
    Ok(Json(json!({ "results": results })).into_response())
}

/// The batch and the fields every op has. What the rest of an op must hold
/// depends on its type: an op that does not fit is `rejected`, the batch
/// goes on.
fn check_ops(body: &Value) -> Result<Vec<Value>, String> {
    let ops = body
        .get("ops")
        .and_then(Value::as_array)
        .ok_or("ops must be an array")?;
    if ops.is_empty() || ops.len() > MAX_OPS {
        return Err(format!("ops must hold 1 to {MAX_OPS} ops"));
    }
    if let Some(v) = body.get("include_before") {
        if !v.is_boolean() {
            return Err("include_before must be a boolean".into());
        }
    }
    for (i, op) in ops.iter().enumerate() {
        let ok = op.is_object()
            && op["op_id"].as_str().is_some_and(is_uuid)
            && op["type"].is_string()
            && op["at"]
                .as_str()
                .is_some_and(|at| DateTime::parse_from_rfc3339(at).is_ok());
        if !ok {
            return Err(format!(
                "/ops/{i}: an op needs op_id (UUID), type and at (RFC 3339)"
            ));
        }
    }
    Ok(ops.clone())
}
