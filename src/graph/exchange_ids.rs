//! Graph `translateExchangeIds` and the EWS handle of a mailbox record.
//!
//! EWS cannot read a Graph REST id, so a client that moves a message
//! between a mailbox and a public folder (bifrost's
//! `account/public_write.rs`) or subscribes EWS streaming notifications on
//! mailbox folders first converts the REST ids through
//! `POST {me | users/{user}}/translateExchangeIds`, and converts a
//! returned EWS id back.
//!
//! The mock's EWS handle for a mailbox record is `ews.` followed by the
//! lowercase hex of the REST id: a pure function, so every surface agrees
//! on one object's identity (a REST id a change script reissues aliases
//! the same way on both sides). Hex keeps the handle free of whitespace
//! and control characters whatever the fixture id holds, which bifrost
//! requires of a translated id. The handle is untyped: a message and a
//! mailbox may share a REST id, and EWS types the handle by position (an
//! `ItemId` resolves only to a message, a `FolderId` only to a mailbox).
//! Public ids may never start `ews.` (the loader refuses one), so a handle
//! is never ambiguous with the public tree.

use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::Response,
    routing::post,
};
use serde_json::{Value, json};

use super::{AppState, error, ok_json};
use crate::fixture::{EWS_HANDLE_PREFIX, Fixture};

/// Graph's per-request cap on `inputIds`.
pub const MAX_INPUTS: usize = 1000;

/// The EWS handle of a mailbox record's REST id.
pub fn encode(rest_id: &str) -> String {
    use std::fmt::Write;
    rest_id
        .bytes()
        .fold(String::from(EWS_HANDLE_PREFIX), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

/// The REST id an EWS handle names, when `ews` is one.
pub fn decode(ews: &str) -> Option<String> {
    let hex = ews.strip_prefix(EWS_HANDLE_PREFIX)?;
    if hex.is_empty() || hex.len() % 2 != 0 {
        return None;
    }
    let bytes = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    String::from_utf8(bytes).ok()
}

/// Whether `rest_id` names a message or a mailbox of `account_id`. A
/// message's REST id is its Graph item id (`Email::graph_id`).
fn names_record(fixture: &Fixture, account_id: &str, rest_id: &str) -> bool {
    fixture.graph_email(account_id, rest_id).is_some()
        || fixture
            .mailboxes
            .iter()
            .any(|m| m.id == rest_id && m.account_id == account_id)
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/v1.0/me/translateExchangeIds", post(translate_me))
        .route(
            "/v1.0/users/{user}/translateExchangeIds",
            post(translate_user),
        )
}

async fn translate_me(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let fixture = state.fixture();
    let account = crate::oauth::account_from_bearer(&fixture, &state.shared.token_store, &headers);
    translate(&fixture, &account, &body)
}

async fn translate_user(
    State(state): State<AppState>,
    Path(user): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let fixture = state.fixture();
    match super::resolve_user_account(&fixture, &user) {
        Ok(account) => translate(&fixture, &account, &body),
        Err(resp) => resp,
    }
}

/// One answer per input, in input order: `targetId` when the id names a
/// record of the account, else `errorDetails` (a per-input refusal, never
/// a whole-request failure). Only the `restId` / `ewsId` pair is modelled;
/// any other id type is a 400 rather than a guess.
fn translate(fixture: &Fixture, account_id: &str, body: &Value) -> Response {
    let bad = |msg: &str| error(StatusCode::BAD_REQUEST, "invalidRequest", msg);
    let Some(inputs) = body.get("inputIds").and_then(Value::as_array) else {
        return bad("inputIds must be an array of strings");
    };
    let Some(inputs) = inputs
        .iter()
        .map(Value::as_str)
        .collect::<Option<Vec<&str>>>()
    else {
        return bad("inputIds must be an array of strings");
    };
    if inputs.len() > MAX_INPUTS {
        return bad("inputIds carries more than 1000 ids");
    }
    let kind = |field: &str| body.get(field).and_then(Value::as_str);
    let to_ews = match (kind("sourceIdType"), kind("targetIdType")) {
        (Some("restId"), Some("ewsId")) => true,
        (Some("ewsId"), Some("restId")) => false,
        _ => {
            return bad(
                "only sourceIdType/targetIdType restId to ewsId and ewsId to restId are modelled",
            );
        }
    };
    let value: Vec<Value> = inputs
        .iter()
        .map(|&input| {
            let rest = if to_ews {
                Some(input.to_string())
            } else {
                decode(input)
            };
            match rest.filter(|r| names_record(fixture, account_id, r)) {
                Some(rest) => json!({
                    "sourceId": input,
                    "targetId": if to_ews { encode(&rest) } else { rest },
                }),
                None => json!({
                    "sourceId": input,
                    "errorDetails": {
                        "code": "ErrorInvalidIdMalformed",
                        "message": "the id names no message or folder of this mailbox",
                    },
                }),
            }
        })
        .collect();
    ok_json(json!({
        "@odata.context": "https://graph.microsoft.com/v1.0/$metadata#Collection(microsoft.graph.convertIdResult)",
        "value": value,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_round_trip_any_id_and_stay_usable() {
        for id in ["inbox", "quarterly report", "AAMkAGI2+9/xZ0=", "\u{e9}"] {
            let h = encode(id);
            assert!(!h.chars().any(|c| c.is_whitespace() || c.is_control()));
            assert_eq!(decode(&h).as_deref(), Some(id));
        }
        assert_eq!(decode("ews.6"), None);
        assert_eq!(decode("ews.zz"), None);
        assert_eq!(decode("pubitem-1"), None);
    }
}
