//! Gmail drafts: `POST /drafts`, `GET` / `PUT` / `DELETE /drafts/{id}`
//! and `POST /drafts/send`.
//!
//! A draft handle (`draft-<message id>`, scoped to the bearer account and
//! kept in `GmailState::drafts`) names a message in the account's
//! Drafts-role mailbox. It survives replacement of that message: `PUT`
//! and send retire the old email and create a new one (new id, new UID)
//! in a single `Fixture::mutate`, so JMAP / IMAP see a destroy plus a
//! create, and the handle is repointed. A `PUT` whose bytes, thread and
//! mailbox equal the stored message is a no-op returning the existing
//! one. With no explicit `threadId` a replacement inherits the old
//! message's thread.
//!
//! One `write` serves create, update and send; they differ in the target
//! role (Drafts, or Sent for send), the keywords (`$draft` only on
//! drafts) and the Lua command (`create_draft` / `update_draft` /
//! `send_draft`). A send with no `message` re-files the stored draft's
//! assembled bytes. The hook runs before any validation. A missing
//! Drafts or Sent mailbox is 404 `notFound`; a malformed body, an
//! unknown key, undecodable or unparseable `raw`, or a bad `threadId` is
//! 400 `invalidArgument`, with nothing changed. Send answers the new
//! Message, not a draft wrapper. Handles of a replaced Graph draft are
//! repointed through `GmailState::repoint_draft_message`.

use axum::{
    Json,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{AppState, error, mail, maybe_override, ok_json};
use crate::fixture::{Email, Fixture, MutationDiff, Role, ThreadId};

#[derive(Deserialize)]
pub(super) struct DraftQuery {
    format: Option<String>,
}

fn draft_message<'a>(fix: &'a Fixture, account: &'a str, id: &str) -> Option<&'a Email> {
    let message_id = fix.account_logs.gmail.get(account)?.drafts.get(id)?;
    fix.emails_for(account).find(|e| {
        e.id == *message_id && fix.gmail_label_ids(e).iter().any(|label| label == "DRAFT")
    })
}

fn reply(fix: &Fixture, draft_id: &str, email: &Email, format: Option<&str>) -> Response {
    ok_json(json!({"id": draft_id, "message": mail::message_for_format(email, fix, format)}))
}

pub(super) async fn get(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<DraftQuery>,
) -> Response {
    if let Some(response) = maybe_override(&state, "get_draft", |s| {
        crate::lua::req_set_str(s, "draft_id", &id)
    }) {
        return response;
    }
    let account = mail::bearer_account(&state, &headers);
    let fix = state.fixture();
    match draft_message(&fix, &account, &id) {
        Some(email) => reply(&fix, &id, email, query.format.as_deref()),
        None => not_found(),
    }
}

pub(super) async fn create(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    write(&state, &headers, None, &body, Role::Drafts)
}

pub(super) async fn update(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    write(&state, &headers, Some(&id), &body, Role::Drafts)
}

pub(super) async fn send(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let Some(id) = body.get("id").and_then(Value::as_str) else {
        return bad_request("draft send requires an id");
    };
    write(&state, &headers, Some(id), &body, Role::Sent)
}

pub(super) async fn delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let account = mail::bearer_account(&state, &headers);
    if let Some(response) = maybe_override(&state, "delete_draft", |s| {
        crate::lua::req_set_str(s, "account_id", &account)?;
        crate::lua::req_set_str(s, "draft_id", &id)
    }) {
        return response;
    }
    let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
    let Some(email) = draft_message(&fix, &account, &id).cloned() else {
        return not_found();
    };
    fix.mutate(|f| {
        let mut diff = MutationDiff::default();
        retire(f, &email, &mut diff);
        diff
    });
    StatusCode::NO_CONTENT.into_response()
}

fn write(
    state: &AppState,
    headers: &HeaderMap,
    id: Option<&str>,
    body: &Value,
    role: Role,
) -> Response {
    let sending = role == Role::Sent;
    let command = match (sending, id) {
        (true, _) => "send_draft",
        (false, Some(_)) => "update_draft",
        (false, None) => "create_draft",
    };
    let account = mail::bearer_account(state, headers);
    if let Some(response) = maybe_override(state, command, |s| {
        crate::lua::req_set_str(s, "account_id", &account)?;
        if let Some(id) = id {
            crate::lua::req_set_str(s, "draft_id", id)?;
        }
        Ok(())
    }) {
        return response;
    }
    if !body.as_object().is_some_and(|fields| {
        fields
            .keys()
            .all(|key| key == "message" || (sending && key == "id"))
    }) {
        return bad_request("unsupported draft fields");
    }
    let replacement = match body.get("message") {
        Some(message) => match parse_message(message) {
            Some(parts) => Some(parts),
            None => {
                return bad_request("message requires valid base64url raw and optional threadId");
            }
        },
        None if sending => None,
        None => return bad_request("draft requires a message"),
    };
    let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
    let old = match id {
        Some(id) => match draft_message(&fix, &account, id) {
            Some(email) => Some(email.clone()),
            None => return not_found(),
        },
        None => None,
    };
    let Some(mailbox) = fix
        .mailboxes_for(&account)
        .find(|m| m.role == Some(role))
        .map(|m| m.id.clone())
    else {
        let message = if sending {
            "account has no Sent-role mailbox"
        } else {
            "account has no Drafts-role mailbox"
        };
        return error(StatusCode::NOT_FOUND, message, "notFound");
    };
    let (raw, explicit_thread) = match (replacement, old.as_ref()) {
        (Some(parts), _) => parts,
        (None, Some(email)) => (crate::imap::assembled_rfc822(email), None),
        (None, None) => return bad_request("draft send requires an existing draft"),
    };
    let thread_id = match (explicit_thread, old.as_ref()) {
        (None, Some(email)) => match ThreadId::new(email.thread_id.clone()) {
            Ok(thread) => Some(thread),
            Err(message) => {
                return error(StatusCode::INTERNAL_SERVER_ERROR, message, "internalError");
            }
        },
        (thread, _) => thread,
    };
    if let (false, Some(id), Some(old)) = (sending, id, &old)
        && old.raw_bytes.as_deref() == Some(raw.as_slice())
        && thread_id.as_ref().map(ThreadId::as_str) == Some(old.thread_id.as_str())
        && old.mailbox_ids.as_slice() == [mailbox.as_str()]
    {
        return reply(&fix, id, old, None);
    }
    let message_id = fix.mint_email_id();
    let draft_id = id.map_or_else(|| format!("draft-{message_id}"), str::to_string);
    let mut keywords = vec!["$seen".to_string()];
    if !sending {
        keywords.push("$draft".to_string());
    }
    let email = Email::from_raw_rfc822(
        message_id.clone(),
        account.clone(),
        thread_id,
        vec![mailbox.clone()],
        keywords,
        fix.delivery_anchor(),
        &raw,
    );
    fix.mutate(|f| {
        let mut diff = MutationDiff::default();
        if let Some(old) = &old {
            retire(f, old, &mut diff);
        }
        f.assign_uid(&mailbox, message_id.clone());
        f.emails.push(email.clone());
        diff.email_created.push(message_id.clone());
        if !sending {
            f.account_logs
                .gmail
                .entry(account)
                .or_default()
                .drafts
                .insert(draft_id.clone(), message_id);
        }
        diff
    });
    if sending {
        ok_json(mail::message_value(&email, &fix))
    } else {
        reply(&fix, &draft_id, &email, None)
    }
}

fn parse_message(message: &Value) -> Option<(Vec<u8>, Option<ThreadId>)> {
    use base64::{
        Engine,
        engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD},
    };

    if !message
        .as_object()?
        .keys()
        .all(|key| matches!(key.as_str(), "raw" | "threadId"))
    {
        return None;
    }
    let raw = message.get("raw")?.as_str()?;
    let raw = URL_SAFE_NO_PAD
        .decode(raw)
        .or_else(|_| URL_SAFE.decode(raw))
        .ok()?;
    if raw.is_empty() || mail_parser::MessageParser::default().parse(&raw).is_none() {
        return None;
    }
    Some((raw, mail::parse_thread_id(message).ok()?))
}

fn retire(f: &mut Fixture, email: &Email, diff: &mut MutationDiff) {
    f.emails.retain(|e| e.id != email.id);
    for mailbox in &email.mailbox_ids {
        f.retire_uid(mailbox, &email.id);
    }
    diff.email_destroyed.push(email.id.clone());
    diff.email_destroyed_accounts.push(email.account_id.clone());
}

fn not_found() -> Response {
    error(StatusCode::NOT_FOUND, "draft not found", "notFound")
}

fn bad_request(message: &str) -> Response {
    error(StatusCode::BAD_REQUEST, message, "invalidArgument")
}
