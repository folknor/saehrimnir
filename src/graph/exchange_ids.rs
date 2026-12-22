//! Graph `translateExchangeIds` and the EWS handle of a mailbox record.
//!
//! EWS cannot read a Graph REST id, so a client that moves a message
//! between a mailbox and a public folder or subscribes EWS streaming notifications on
//! mailbox folders first converts the REST ids through
//! `POST {me | users/{user}}/translateExchangeIds`, and converts a
//! returned EWS id back.
//!
//! Folders and unmoved messages use `ews.` plus the lowercase hex of
//! the REST id. A moved message appends its decimal move count unless
//! the fixture enables `quirks.ews.stable_move_ids`. EWS
//! types the base handle by position, so a message and a mailbox may
//! share a REST id. A suffixed item handle never names a folder.
//! Hex keeps whitespace and control characters out of the handle.
//! Public ids may never start `ews.` (the loader refuses one), so a handle
//! is never ambiguous with the public tree.

use crate::web::{Json, Path, Response, Router, State, post};
use http::{HeaderMap, StatusCode};
use serde_json::{Value, json};

use super::{AppState, error, ok_json};
use crate::fixture::{EWS_HANDLE_PREFIX, Email, Fixture};

/// Graph's per-request cap on `inputIds`.
pub const MAX_INPUTS: usize = 1000;

/// Base handle for a folder or an unmoved message.
pub fn encode(rest_id: &str) -> String {
    use std::fmt::Write;
    rest_id
        .bytes()
        .fold(String::from(EWS_HANDLE_PREFIX), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

/// Decode only a base handle. Folder selectors must reject item suffixes.
pub fn decode(ews: &str) -> Option<String> {
    decode_hex(ews.strip_prefix(EWS_HANDLE_PREFIX)?)
}

fn decode_hex(hex: &str) -> Option<String> {
    if hex.is_empty() || hex.len() % 2 != 0 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let bytes = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    String::from_utf8(bytes).ok()
}

/// An item handle at a particular transition boundary, including for
/// messages no longer live when streaming notifications are delivered.
pub(crate) fn item_handle(graph_id: &str, generation: u64) -> String {
    let base = encode(graph_id);
    if generation == 0 {
        base
    } else {
        format!("{base}.{generation}")
    }
}

/// Resolve a mailbox ItemId against the live Graph item, including after
/// a draft content replacement. Only its current generation is usable.
pub(crate) fn resolve_item<'a>(fixture: &'a Fixture, handle: &str) -> Option<&'a Email> {
    let payload = handle.strip_prefix(EWS_HANDLE_PREFIX)?;
    let (hex, suffix) = match payload.split_once('.') {
        Some((hex, suffix)) => (hex, Some(suffix)),
        None => (payload, None),
    };
    let graph_id = decode_hex(hex)?;
    let email = fixture.emails.iter().find(|e| e.graph_id() == graph_id)?;
    let generation = fixture.ews_generation(&email.account_id, &graph_id);
    let expected = (generation != 0).then(|| generation.to_string());
    (suffix == expected.as_deref()).then_some(email)
}

fn to_handle(fixture: &Fixture, account: &str, rest: &str) -> Option<String> {
    if fixture.graph_email(account, rest).is_some() {
        return Some(item_handle(rest, fixture.ews_generation(account, rest)));
    }
    fixture
        .mailboxes_for(account)
        .any(|m| m.id == rest)
        .then(|| encode(rest))
}

fn to_rest(fixture: &Fixture, account: &str, handle: &str) -> Option<String> {
    if let Some(email) = resolve_item(fixture, handle).filter(|e| e.account_id == account) {
        return Some(email.graph_id().to_string());
    }
    // A retired base ItemId can still be a live FolderId.
    decode(handle).filter(|id| fixture.mailboxes_for(account).any(|m| m.id == *id))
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
            let target = if to_ews {
                to_handle(fixture, account_id, input)
            } else {
                to_rest(fixture, account_id, input)
            };
            match target {
                Some(id) => json!({
                    "sourceId": input,
                    "targetId": id,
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
