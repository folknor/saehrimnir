//! Gmail mail-sync endpoints.
//!
//! Implements the subset of `/gmail/v1/users/me/...` ratatoskr's
//! Gmail mail-sync code path exercises. See
//! `reference/ratatoskr-gmail-surface.md` for the wire-format citations
//! against ratatoskr's `crates/gmail/` source.

use axum::{
    Router,
    extract::{Path, RawQuery, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
};
use serde_json::{Map, Value, json};

use super::{AppState, error, ok_json};
use crate::fixture::{
    Address, Attachment, Email, Fixture, GmailLabelColor, Mailbox, MutationDiff, Role,
};

/// Resolve the request's bearer to the account it authorizes.
/// Falls back to the fixture's primary account when no bearer is
/// presented or the token is unknown - matches the v0 no-auth
/// baseline so single-account fixtures stay one-listener-friendly.
fn bearer_account(state: &AppState, headers: &HeaderMap) -> String {
    crate::oauth::account_from_bearer(&state.fixture(), &state.shared.token_store, headers)
}

/// Default page size for thread list. Real Gmail defaults to 100;
/// we match that.
const THREADS_DEFAULT_MAX: u32 = 100;
const THREADS_HARD_MAX: u32 = 500;

/// Deterministic far-future `users.watch` expiration (unix ms as a
/// string, ~2100). Real Gmail returns a ~7-day expiry; the mock pins it
/// so the watch response stays byte-stable. A harness re-arms by
/// calling `watch` again, exactly as a real client would near expiry.
const WATCH_EXPIRATION_MS: &str = "4102444800000";

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/gmail/v1/users/me/profile", get(profile))
        .route(
            "/gmail/v1/users/me/labels",
            get(list_labels).post(create_label),
        )
        .route(
            "/gmail/v1/users/me/labels/{label_id}",
            axum::routing::patch(patch_label).delete(delete_label),
        )
        .route("/gmail/v1/users/me/threads", get(list_threads))
        // Thread-target mutations. bifrost's mutation pipeline routes a
        // `MutationTarget::Thread` here (`google pim.rs::modify_target`
        // / `delete_thread`) and a `MutationTarget::Message` at
        // `messages/{id}/modify`; the static `modify` segment sits
        // under the `{thread_id}` param, which matchit resolves before
        // the shorter route.
        .route(
            "/gmail/v1/users/me/threads/{thread_id}/modify",
            axum::routing::post(modify_thread),
        )
        .route(
            "/gmail/v1/users/me/threads/{thread_id}",
            get(get_thread).delete(delete_thread),
        )
        .route("/gmail/v1/users/me/messages", get(list_messages))
        // Mutations. Static `batchModify` / `batchDelete` segments
        // coexist with the `{message_id}` param at the same level
        // (matchit 0.8 matches statics before params).
        .route(
            "/gmail/v1/users/me/messages/batchModify",
            axum::routing::post(batch_modify),
        )
        .route(
            "/gmail/v1/users/me/messages/batchDelete",
            axum::routing::post(batch_delete),
        )
        .route(
            "/gmail/v1/users/me/messages/send",
            axum::routing::post(send_message),
        )
        .route(
            "/gmail/v1/users/me/messages/{message_id}/modify",
            axum::routing::post(modify_message),
        )
        .route("/gmail/v1/users/me/messages/{message_id}", get(get_message))
        .route("/gmail/v1/users/me/history", get(history))
        .route("/gmail/v1/users/me/watch", axum::routing::post(watch))
        .route("/gmail/v1/users/me/stop", axum::routing::post(stop))
        .route(
            "/gmail/v1/users/me/messages/{message_id}/attachments/{attachment_id}",
            get(get_attachment),
        )
        .route("/gmail/v1/users/me/settings/sendAs", get(list_send_as))
        .route(
            "/gmail/v1/users/me/settings/sendAs/{send_as_email}",
            get(get_send_as).patch(patch_send_as),
        )
}

// ── Profile / Labels ────────────────────────────────────────────────

async fn profile(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(r) = super::maybe_override(&state, "profile", |_s| Ok(())) {
        return r;
    }
    let account_id = bearer_account(&state, &headers);
    let f = state.fixture();
    let acct = f
        .account(&account_id)
        .unwrap_or_else(|| f.primary_account());
    let messages_total = f.emails_for(&account_id).count();
    ok_json(json!({
        "emailAddress": acct.name,
        "messagesTotal": messages_total,
        "threadsTotal": unique_thread_count(&f, &account_id),
        "historyId": f.gmail_history_id(&account_id).to_string(),
    }))
}

fn unique_thread_count(f: &Fixture, account_id: &str) -> usize {
    let mut seen: Vec<&str> = f
        .emails_for(account_id)
        .map(|e| e.thread_id.as_str())
        .collect();
    seen.sort_unstable();
    seen.dedup();
    seen.len()
}

// ── Push: watch / stop (Cloud Pub/Sub subscribe / unsubscribe) ──────

/// `POST /gmail/v1/users/me/watch` (Gmail `users.watch`). Registers a
/// Cloud Pub/Sub watch for the bearer-resolved account so the
/// state-mutation trigger publishes a `{ emailAddress, historyId }`
/// notification onto the watch's topic. Body carries `topicName` /
/// `labelIds` / `labelFilterBehavior`. Response mirrors real Gmail:
/// `{ "historyId": "<string>", "expiration": "<unix-ms-string>" }`.
async fn watch(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Option<axum::Json<Value>>,
) -> Response {
    let account_id = bearer_account(&state, &headers);
    let body = body.map_or(Value::Null, |axum::Json(v)| v);
    let topic_name = body
        .get("topicName")
        .and_then(|v| v.as_str())
        .unwrap_or("projects/saehrimnir/topics/mock")
        .to_string();
    let label_ids = body
        .get("labelIds")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let history_id = state.fixture().gmail_history_id(&account_id);
    state.shared.push.gmail_watch_set(crate::push::GmailWatch {
        account_id,
        topic_name,
        label_ids,
    });
    ok_json(json!({
        "historyId": history_id.to_string(),
        "expiration": WATCH_EXPIRATION_MS,
    }))
}

/// `POST /gmail/v1/users/me/stop` (Gmail `users.stop`). Cancels the
/// bearer-resolved account's watch. Real Gmail returns 204 No Content.
async fn stop(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let account_id = bearer_account(&state, &headers);
    state.shared.push.gmail_watch_clear(&account_id);
    StatusCode::NO_CONTENT.into_response()
}

async fn list_labels(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(r) = super::maybe_override(&state, "list_labels", |_s| Ok(())) {
        return r;
    }
    let account_id = bearer_account(&state, &headers);
    let mut labels = Vec::new();
    let fixture = state.fixture();

    // System labels are always present, even if no fixture mailbox
    // carries the corresponding role - matches Gmail's behaviour.
    for sys in SYSTEM_LABELS {
        labels.push(label_value(sys, sys, "system", &fixture, &account_id, None));
    }

    // User labels: fixture mailboxes without a role become user
    // labels.
    for m in fixture.mailboxes_for(&account_id) {
        if m.role.is_some() {
            continue;
        }
        let id = format!("Label_{}", m.id);
        // A label minted via `labels.create` (or recolored via
        // `labels.patch`) carries a color in the side-map; echo it on
        // `labels.list` so bifrost's `containers_list` reads the
        // color back and the create-color round-trip survives resync.
        let color = fixture.gmail_label_colors.get(&m.id);
        labels.push(label_value(
            &id,
            &m.name,
            "user",
            &fixture,
            &account_id,
            color,
        ));
    }

    // Custom keywords (non-`$` prefixed) on any email become user
    // labels too. Collect distinct ones.
    let mut custom: Vec<String> = fixture
        .emails_for(&account_id)
        .flat_map(|e| e.keywords.iter().filter(|k| !k.starts_with('$')).cloned())
        .collect();
    custom.sort();
    custom.dedup();
    for keyword in custom {
        let id = format!("Label_{keyword}");
        labels.push(label_value(
            &id,
            &keyword,
            "user",
            &fixture,
            &account_id,
            None,
        ));
    }

    ok_json(json!({"labels": labels}))
}

const SYSTEM_LABELS: &[&str] = &[
    "INBOX",
    "SENT",
    "DRAFT",
    "TRASH",
    "SPAM",
    "IMPORTANT",
    "STARRED",
    "UNREAD",
];

fn label_value(
    id: &str,
    name: &str,
    kind: &str,
    fixture: &Fixture,
    account_id: &str,
    color: Option<&GmailLabelColor>,
) -> Value {
    let (msg_total, msg_unread, thread_total, thread_unread) =
        label_counts(fixture, id, account_id);
    let mut obj = json!({
        "id": id,
        "name": name,
        "type": kind,
        "messageListVisibility": "show",
        "labelListVisibility": "labelShow",
        "messagesTotal": msg_total,
        "messagesUnread": msg_unread,
        "threadsTotal": thread_total,
        "threadsUnread": thread_unread,
    });
    if let Some(c) = color {
        obj["color"] = json!({
            "textColor": c.text_color,
            "backgroundColor": c.background_color,
        });
    }
    obj
}

/// Parse the Gmail `color` object (`{ textColor, backgroundColor }`)
/// off a `labels.create` / `labels.patch` body. Yields `None` when the
/// key is absent, null, or the pair is incomplete.
fn parse_label_color(body: &Value) -> Option<GmailLabelColor> {
    let color = body.get("color")?;
    if color.is_null() {
        return None;
    }
    let text = color.get("textColor").and_then(Value::as_str)?;
    let bg = color.get("backgroundColor").and_then(Value::as_str)?;
    Some(GmailLabelColor {
        text_color: text.to_string(),
        background_color: bg.to_string(),
    })
}

/// `POST /gmail/v1/users/me/labels` (`labels.create`). Creates a Gmail
/// user label, modelled as a roleless fixture `Mailbox` (the same
/// projection `list_labels` reads), so a follow-up `labels.list`
/// reflects it. An optional `color` is stashed in
/// `Fixture::gmail_label_colors` keyed by the backing mailbox id so the
/// color survives a resync - bifrost's `containers_list` reads it back
/// off `labels.list`. bifrost sends `{ name, labelListVisibility,
/// messageListVisibility, color? }`.
async fn create_label(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    let account_id = bearer_account(&state, &headers);
    let name = match body.get("name").and_then(Value::as_str) {
        Some(n) if !n.is_empty() => n.to_string(),
        _ => {
            return error(
                StatusCode::BAD_REQUEST,
                "label create requires a non-empty name",
                "invalidArgument",
            );
        }
    };
    let color = parse_label_color(&body);
    let new_id = {
        let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
        let new_id = fix.mint_mailbox_id();
        if let Some(c) = color.clone() {
            fix.gmail_label_colors.insert(new_id.clone(), c);
        }
        let mailbox = Mailbox {
            id: new_id.clone(),
            account_id: account_id.clone(),
            name: name.clone(),
            role: None,
            parent_id: None,
            sort_order: None,
            is_subscribed: true,
        };
        let created_id = new_id.clone();
        let _ = fix.mutate(move |f| {
            f.mailboxes.push(mailbox);
            MutationDiff {
                mailbox_created: vec![created_id],
                ..Default::default()
            }
        });
        new_id
    };
    let fixture = state.fixture();
    let id = format!("Label_{new_id}");
    ok_json(label_value(
        &id,
        &name,
        "user",
        &fixture,
        &account_id,
        color.as_ref(),
    ))
}

/// `PATCH /gmail/v1/users/me/labels/{id}` (`labels.patch`). The id is
/// the `Label_<mailbox-id>` form `labels.list` emits. Applies a name
/// change and/or a color change: an absent `color` key leaves the
/// color untouched, an explicit `null` clears it, an object recolors.
/// Persists into the fixture so a subsequent `labels.list` reflects
/// both. 404 when the id is not a known user label.
async fn patch_label(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(label_id): Path<String>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    let account_id = bearer_account(&state, &headers);
    let Some(mailbox_id) = label_id.strip_prefix("Label_").map(str::to_string) else {
        return error(
            StatusCode::NOT_FOUND,
            &format!("label {label_id:?} not found"),
            "notFound",
        );
    };
    let new_name = body.get("name").and_then(Value::as_str).map(str::to_string);
    // Tri-state: absent (leave), null (clear), object (set).
    let color_update: Option<Option<GmailLabelColor>> = match body.get("color") {
        None => None,
        Some(v) if v.is_null() => Some(None),
        Some(_) => Some(parse_label_color(&body)),
    };
    let found = {
        let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
        let exists = fix
            .mailboxes
            .iter()
            .any(|m| m.account_id == account_id && m.id == mailbox_id && m.role.is_none());
        if exists {
            if let Some(c) = color_update {
                match c {
                    Some(color) => {
                        fix.gmail_label_colors.insert(mailbox_id.clone(), color);
                    }
                    None => {
                        fix.gmail_label_colors.remove(&mailbox_id);
                    }
                }
            }
            let mid = mailbox_id.clone();
            let _ = fix.mutate(move |f| {
                if let (Some(m), Some(n)) = (f.mailboxes.iter_mut().find(|m| m.id == mid), new_name)
                {
                    m.name = n;
                }
                MutationDiff {
                    mailbox_updated: vec![mid.clone()],
                    ..Default::default()
                }
            });
            true
        } else {
            false
        }
    };
    if !found {
        return error(
            StatusCode::NOT_FOUND,
            &format!("label {label_id:?} not found"),
            "notFound",
        );
    }
    let fixture = state.fixture();
    let color = fixture.gmail_label_colors.get(&mailbox_id);
    match fixture
        .mailboxes_for(&account_id)
        .find(|m| m.id == mailbox_id)
    {
        Some(m) => ok_json(label_value(
            &label_id,
            &m.name,
            "user",
            &fixture,
            &account_id,
            color,
        )),
        None => error(
            StatusCode::NOT_FOUND,
            &format!("label {label_id:?} not found"),
            "notFound",
        ),
    }
}

/// `DELETE /gmail/v1/users/me/labels/{id}` (`labels.delete`). Real Gmail
/// deletes the label and removes it from every message and thread that
/// carries it; the messages themselves survive. So:
///
/// 1. Each carrying message has the label stripped through
///    [`modify_one`] - one `history.list` record per message, with the
///    exact `labelsRemoved` - and a message left in no mailbox lands in
///    All Mail (the account's `role = "archive"` mailbox). If any message
///    would be orphaned and the account declares no archive mailbox, the
///    whole delete is refused up front with the same fixture-gap 400 the
///    modify paths give, before anything mutates (a v0 fixture-model
///    limitation, not Gmail behaviour: real Gmail never refuses).
/// 2. A message carrying a user KEYWORD with the label's id projects the
///    same `Label_<id>`; that keyword is cleared too, or the message
///    would still advertise a label that no longer exists.
/// 3. Child labels (nested by `parent_id`) survive, re-parented to the
///    deleted label's parent, as Gmail's name-based nesting does.
/// 4. The mailbox goes through `Fixture::destroy_mailbox_cascade` (now
///    memberless), which also revokes its ACL grants and drops its color.
///
/// Returns 204; 404 when the id is not a known user label.
async fn delete_label(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(label_id): Path<String>,
) -> Response {
    let account_id = bearer_account(&state, &headers);
    let not_found = || {
        error(
            StatusCode::NOT_FOUND,
            &format!("label {label_id:?} not found"),
            "notFound",
        )
    };
    let Some(mailbox_id) = label_id.strip_prefix("Label_").map(str::to_string) else {
        return not_found();
    };
    let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
    let Some(parent) = fix
        .mailboxes
        .iter()
        .find(|m| m.account_id == account_id && m.id == mailbox_id && m.role.is_none())
        .map(|m| m.parent_id.clone())
    else {
        drop(fix);
        return not_found();
    };
    let has_archive = fix
        .mailboxes_for(&account_id)
        .any(|m| m.role == Some(Role::Archive));
    let members: Vec<String> = fix
        .emails_for(&account_id)
        .filter(|e| e.mailbox_ids.iter().any(|m| m == &mailbox_id))
        .map(|e| e.id.clone())
        .collect();
    let orphans = fix
        .emails_for(&account_id)
        .any(|e| !e.mailbox_ids.is_empty() && e.mailbox_ids.iter().all(|m| m == &mailbox_id));
    if orphans && !has_archive {
        drop(fix);
        return modify_gap_error(&ModifyOutcome::NoArchiveMailbox);
    }
    let remove = [label_id.clone()];
    for id in &members {
        let outcome = modify_one(&mut fix, &account_id, id, &[], &remove);
        debug_assert_eq!(outcome, ModifyOutcome::Applied, "preflighted strip of {id}");
    }
    let acct = account_id.clone();
    let _ = fix.mutate(move |f| {
        let mut diff = MutationDiff::default();
        for idx in 0..f.emails.len() {
            let e = &f.emails[idx];
            if e.account_id != acct || !e.keywords.iter().any(|k| k == &mailbox_id) {
                continue;
            }
            f.emails[idx].keywords.retain(|k| k != &mailbox_id);
            let eid = f.emails[idx].id.clone();
            diff.email_updated.push(eid);
        }
        for m in &mut f.mailboxes {
            if m.parent_id.as_deref() == Some(mailbox_id.as_str()) {
                m.parent_id = parent.clone();
                diff.mailbox_updated.push(m.id.clone());
            }
        }
        f.destroy_mailbox_cascade(
            &mailbox_id,
            crate::fixture::MemberPolicy::UnlinkDestroyOrphans,
            &mut diff,
        );
        diff
    });
    drop(fix);
    StatusCode::NO_CONTENT.into_response()
}

fn label_counts(fixture: &Fixture, label_id: &str, account_id: &str) -> (u64, u64, u64, u64) {
    let in_label: Vec<&Email> = fixture
        .emails_for(account_id)
        .filter(|e| email_carries_label(e, fixture, label_id))
        .collect();
    let total = in_label.len() as u64;
    let unread = in_label
        .iter()
        .filter(|e| !e.keywords.iter().any(|k| k == "$seen"))
        .count() as u64;

    let mut threads: Vec<&str> = in_label.iter().map(|e| e.thread_id.as_str()).collect();
    threads.sort_unstable();
    threads.dedup();
    let thread_total = threads.len() as u64;

    let mut unread_threads: Vec<&str> = in_label
        .iter()
        .filter(|e| !e.keywords.iter().any(|k| k == "$seen"))
        .map(|e| e.thread_id.as_str())
        .collect();
    unread_threads.sort_unstable();
    unread_threads.dedup();
    let thread_unread = unread_threads.len() as u64;

    (total, unread, thread_total, thread_unread)
}

fn email_carries_label(email: &Email, fixture: &Fixture, label_id: &str) -> bool {
    label_ids_for(email, fixture)
        .iter()
        .any(|id| id == label_id)
}

/// Compute the full label set for a fixture email. The projection
/// rules live on `Fixture::gmail_label_ids` so the read path and the
/// `history.list` label-delta capture share one source of truth; see
/// `reference/ratatoskr-gmail-surface.md`.
fn label_ids_for(email: &Email, fixture: &Fixture) -> Vec<String> {
    fixture.gmail_label_ids(email)
}

// ── Threads ─────────────────────────────────────────────────────────

async fn list_threads(
    State(state): State<AppState>,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> Response {
    if let Some(r) = super::maybe_override(&state, "list_threads", |_s| Ok(())) {
        return r;
    }
    let account_id = bearer_account(&state, &headers);
    let q = parse_query(raw.as_deref());
    let max = q
        .max_results
        .unwrap_or(THREADS_DEFAULT_MAX)
        .clamp(1, THREADS_HARD_MAX);
    let offset = q.offset();

    let history_id = state.fixture().gmail_history_id(&account_id).to_string();
    let mut threads = thread_summaries(&state.fixture(), &account_id);
    if let Some(after_q) = &q.q {
        // v0 only knows the `after:YYYY/M/D` shape ratatoskr's
        // initial-sync code emits. Anything else - typo, drift, or
        // a Gmail query operator like `is:unread` - returns BAD
        // rather than silently dropping the filter and bleeding all
        // threads through (which the buggy fall-through used to do).
        let Some(date) = parse_after_query(after_q) else {
            return error(
                StatusCode::BAD_REQUEST,
                &format!("v0 mock only supports q=after:YYYY/M/D (got {after_q:?})"),
                "invalidQuery",
            );
        };
        let cutoff = crate::timeutil::utc_midnight(date).unwrap_or(jiff::Timestamp::UNIX_EPOCH);
        threads.retain(|t| t.received_at >= cutoff);
    }

    let total = threads.len();
    let page: Vec<Value> = threads
        .iter()
        .skip(offset as usize)
        .take(max as usize)
        .map(|t| {
            json!({
                "id": t.id,
                "snippet": t.snippet,
                "historyId": history_id,
            })
        })
        .collect();

    let next_page_token = if (offset as usize) + page.len() < total {
        Some(encode_token((offset as usize) + page.len()))
    } else {
        None
    };

    let mut body = serde_json::Map::new();
    body.insert("threads".to_string(), Value::Array(page));
    if let Some(t) = next_page_token {
        body.insert("nextPageToken".to_string(), Value::String(t));
    }
    body.insert(
        "resultSizeEstimate".to_string(),
        Value::Number((total as u64).into()),
    );
    ok_json(Value::Object(body))
}

#[derive(Debug)]
struct ThreadSummary {
    id: String,
    snippet: String,
    received_at: jiff::Timestamp,
}

fn thread_summaries(fixture: &Fixture, account_id: &str) -> Vec<ThreadSummary> {
    let mut by_thread: std::collections::BTreeMap<String, Vec<&Email>> = Default::default();
    for e in fixture.emails_for(account_id) {
        by_thread.entry(e.thread_id.clone()).or_default().push(e);
    }
    let mut out: Vec<ThreadSummary> = by_thread
        .into_iter()
        .map(|(id, mut messages)| {
            messages.sort_by_key(|e| e.received_at);
            // by_thread is keyed by thread_id values pulled from
            // the email list itself, so messages is always non-empty
            // here. The `expect` documents that invariant; using a
            // wall-clock fallback would silently break the
            // determinism contract if the surrounding code ever
            // shifted.
            let received_at = messages
                .iter()
                .map(|m| m.received_at)
                .max()
                .expect("thread group derived from emails is non-empty by construction");
            let snippet = messages
                .last()
                .map(|m| m.body.display().chars().take(100).collect::<String>())
                .unwrap_or_default();
            ThreadSummary {
                id,
                snippet,
                received_at,
            }
        })
        .collect();
    // Most-recent thread first; id-lex tiebreak for byte determinism.
    out.sort_by(|a, b| {
        b.received_at
            .cmp(&a.received_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    out
}

async fn get_thread(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(thread_id): Path<String>,
) -> Response {
    let thread_id_owned = thread_id.clone();
    if let Some(r) = super::maybe_override(&state, "get_thread", move |s| {
        crate::lua::req_set_str(s, "thread_id", &thread_id_owned)
    }) {
        return r;
    }
    let account_id = bearer_account(&state, &headers);
    let fixture = state.fixture();
    let mut messages: Vec<&Email> = fixture
        .emails_for(&account_id)
        .filter(|e| e.thread_id == thread_id)
        .collect();
    if messages.is_empty() {
        return error(
            StatusCode::NOT_FOUND,
            &format!("thread {thread_id:?} not found"),
            "notFound",
        );
    }
    messages.sort_by_key(|e| e.received_at);

    let snippet = messages
        .last()
        .map(|m| m.body.display().chars().take(100).collect::<String>())
        .unwrap_or_default();

    let messages_json: Vec<Value> = messages
        .iter()
        .map(|e| message_value(e, &fixture))
        .collect();

    ok_json(json!({
        "id": thread_id,
        "historyId": fixture.gmail_history_id(&account_id).to_string(),
        "snippet": snippet,
        "messages": messages_json,
    }))
}

fn message_value(e: &Email, fixture: &Fixture) -> Value {
    let labels = label_ids_for(e, fixture);
    project_message(e, &labels, fixture.gmail_history_id(&e.account_id))
}

fn project_message(e: &Email, labels: &[String], history_id: u64) -> Value {
    let payload = build_payload(e);
    let body_size: u64 = match e.raw_bytes.as_deref() {
        Some(raw) => raw.len() as u64,
        None => {
            (e.body.text.as_deref().map_or(0, str::len)
                + e.body.html.as_deref().map_or(0, str::len)) as u64
        }
    };
    let snippet = match e.raw_bytes.as_deref() {
        Some(raw) if e.raw_mime.is_none() => String::from_utf8_lossy(raw)
            .chars()
            .take(100)
            .collect::<String>(),
        _ => e.body.display().chars().take(100).collect::<String>(),
    };
    json!({
        "id": e.id,
        "threadId": e.thread_id,
        "labelIds": labels,
        "snippet": snippet,
        "historyId": history_id.to_string(),
        "internalDate": e.received_at.as_millisecond().to_string(),
        "sizeEstimate": body_size,
        "payload": payload,
    })
}

fn build_payload(e: &Email) -> Value {
    if let Some(root) = &e.raw_mime {
        let headers = root.headers.iter().map(|(n, v)| header(n, v)).collect();
        return payload_node(e, root, String::new(), headers);
    }

    let mut headers = Vec::new();
    if !e.from.is_empty() {
        headers.push(header("From", &crate::imap::format_address_list(&e.from)));
    }
    if !e.to.is_empty() {
        headers.push(header("To", &format_address_list(&e.to)));
    }
    if !e.cc.is_empty() {
        headers.push(header("Cc", &format_address_list(&e.cc)));
    }
    if !e.bcc.is_empty() {
        headers.push(header("Bcc", &format_address_list(&e.bcc)));
    }
    if !e.reply_to.is_empty() {
        headers.push(header("Reply-To", &format_address_list(&e.reply_to)));
    }
    if let Some(s) = &e.subject {
        headers.push(header("Subject", s));
    }
    headers.push(header("Date", &crate::timeutil::rfc2822(e.sent_at)));
    if !e.message_id.is_empty() {
        headers.push(header("Message-ID", &e.message_id.join(" ")));
    }
    if !e.in_reply_to.is_empty() {
        headers.push(header("In-Reply-To", &e.in_reply_to.join(" ")));
    }
    if !e.references.is_empty() {
        headers.push(header("References", &e.references.join(" ")));
    }
    headers.push(header("MIME-Version", "1.0"));

    // When the fixture set `raw_bytes`, the body leaf carries those
    // bytes verbatim (base64url) instead of the canonical body_text.
    // attachments are dropped on the raw-bytes path because the bytes
    // are the entire body, including any MIME structure the author
    // wanted (mirrors the IMAP fetch contract documented on
    // `Email::raw_bytes`). Lets fixtures inject anomalous body shapes
    // through the Gmail projection: CRLF-only bodies, bare-LF, 8-bit
    // sequences, oversized data, etc. The malformed-MIME tests in
    // `tests/malformed_mime.rs` exercise the full path.
    if let Some(raw) = e.raw_bytes.as_deref() {
        headers.push(header("Content-Type", "text/plain; charset=utf-8"));
        headers.push(header("Content-Transfer-Encoding", "8bit"));
        return text_leaf(String::new(), "text/plain", headers, raw);
    }

    // The structured message walks the shared MIME tree
    // (`src/mime.rs`), the same one IMAP serves, so the two part trees
    // agree. Part ids follow Gmail's scheme: root "", its children
    // "0", "1", ..., a nested child "0.1". Real Gmail emits attachment
    // leaves with `body.attachmentId` and no `body.data`, forcing
    // clients to fetch via `/messages/{id}/attachments/{aid}`.
    let root = crate::mime::tree(e);
    let mut root_headers = headers;
    root_headers.extend(root.headers.iter().map(|(n, v)| header(n, v)));
    payload_node(e, &root, String::new(), root_headers)
}

fn payload_node(
    e: &Email,
    node: &crate::mime::Entity,
    part_id: String,
    headers: Vec<Value>,
) -> Value {
    use crate::mime::{Kind, Role};
    match &node.kind {
        Kind::Leaf(l) => match l.role {
            Role::Attachment(i) => attachment_leaf(part_id, headers, &e.attachments[i]),
            Role::Plain | Role::Html => text_leaf(part_id, &node.mime_type(), headers, &l.decoded),
        },
        Kind::Multipart { children, .. } => {
            let parts: Vec<Value> = children
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    let id = if part_id.is_empty() {
                        i.to_string()
                    } else {
                        format!("{part_id}.{i}")
                    };
                    let hs = c.headers.iter().map(|(n, v)| header(n, v)).collect();
                    payload_node(e, c, id, hs)
                })
                .collect();
            let mut obj = Map::new();
            obj.insert("partId".to_string(), Value::String(part_id));
            obj.insert("mimeType".to_string(), Value::String(node.mime_type()));
            obj.insert("filename".to_string(), Value::String(String::new()));
            obj.insert("headers".to_string(), Value::Array(headers));
            obj.insert("body".to_string(), json!({ "size": 0 }));
            obj.insert("parts".to_string(), Value::Array(parts));
            Value::Object(obj)
        }
    }
}

fn text_leaf(part_id: String, mime_type: &str, headers: Vec<Value>, body_bytes: &[u8]) -> Value {
    let mut leaf = Map::new();
    leaf.insert("partId".to_string(), Value::String(part_id));
    leaf.insert("mimeType".to_string(), Value::String(mime_type.to_string()));
    leaf.insert("filename".to_string(), Value::String(String::new()));
    leaf.insert("headers".to_string(), Value::Array(headers));
    leaf.insert(
        "body".to_string(),
        json!({
            "size": body_bytes.len(),
            "data": base64url_no_pad(body_bytes),
        }),
    );
    Value::Object(leaf)
}

/// An attachment leaf; `headers` are the tree node's own MIME fields,
/// the ones IMAP frames the part with.
fn attachment_leaf(part_id: String, headers: Vec<Value>, a: &Attachment) -> Value {
    let mut leaf = Map::new();
    leaf.insert("partId".to_string(), Value::String(part_id));
    leaf.insert(
        "mimeType".to_string(),
        Value::String(a.content_type.clone()),
    );
    leaf.insert("filename".to_string(), Value::String(a.name.clone()));
    leaf.insert("headers".to_string(), Value::Array(headers));
    leaf.insert(
        "body".to_string(),
        json!({
            "attachmentId": a.blob_id,
            "size": a.size,
        }),
    );
    Value::Object(leaf)
}

fn header(name: &str, value: &str) -> Value {
    json!({"name": name, "value": value})
}

fn format_address(a: &Address) -> String {
    match &a.name {
        Some(name) => format!("{name} <{}>", a.email),
        None => format!("<{}>", a.email),
    }
}

fn format_address_list(xs: &[Address]) -> String {
    xs.iter().map(format_address).collect::<Vec<_>>().join(", ")
}

// ── Messages ────────────────────────────────────────────────────────
//
// bifrost's GoogleAccount is message-centric: it backfills via
// `messages.list` (page 1 of which is the very first backfill call)
// and hydrates each result through `messages.get`. The legacy
// thread-centric surface above does not satisfy it, so these two
// routes are required for the Gmail sync gates to pass.

async fn list_messages(
    State(state): State<AppState>,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> Response {
    if let Some(r) = super::maybe_override(&state, "list_messages", |_s| Ok(())) {
        return r;
    }
    let account_id = bearer_account(&state, &headers);
    let q = parse_query(raw.as_deref());
    let max = q
        .max_results
        .unwrap_or(THREADS_DEFAULT_MAX)
        .clamp(1, THREADS_HARD_MAX);
    let offset = q.offset();

    let fixture = state.fixture();
    let mut messages: Vec<&Email> = fixture.emails_for(&account_id).collect();
    if let Some(after_q) = &q.q {
        // Same `after:YYYY/M/D`-only contract as `list_threads`: any
        // other query shape is a hard 400 rather than a silent
        // full-list bleed-through. See `list_threads` for the rationale.
        let Some(date) = parse_after_query(after_q) else {
            return error(
                StatusCode::BAD_REQUEST,
                &format!("v0 mock only supports q=after:YYYY/M/D (got {after_q:?})"),
                "invalidQuery",
            );
        };
        let cutoff = crate::timeutil::utc_midnight(date).unwrap_or(jiff::Timestamp::UNIX_EPOCH);
        messages.retain(|e| e.received_at >= cutoff);
    }
    // Most-recent message first; id-lex tiebreak for byte determinism.
    messages.sort_by(|a, b| {
        b.received_at
            .cmp(&a.received_at)
            .then_with(|| a.id.cmp(&b.id))
    });

    let total = messages.len();
    let page: Vec<Value> = messages
        .iter()
        .skip(offset as usize)
        .take(max as usize)
        .map(|e| {
            json!({
                "id": e.id,
                "threadId": e.thread_id,
            })
        })
        .collect();

    let next_page_token = if (offset as usize) + page.len() < total {
        Some(encode_token((offset as usize) + page.len()))
    } else {
        None
    };

    let mut body = serde_json::Map::new();
    body.insert("messages".to_string(), Value::Array(page));
    if let Some(t) = next_page_token {
        body.insert("nextPageToken".to_string(), Value::String(t));
    }
    body.insert(
        "resultSizeEstimate".to_string(),
        Value::Number((total as u64).into()),
    );
    ok_json(Value::Object(body))
}

async fn get_message(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(message_id): Path<String>,
    RawQuery(raw): RawQuery,
) -> Response {
    let message_id_lua = message_id.clone();
    if let Some(r) = super::maybe_override(&state, "get_message", move |s| {
        crate::lua::req_set_str(s, "message_id", &message_id_lua)
    }) {
        return r;
    }
    let account_id = bearer_account(&state, &headers);
    let q = parse_query(raw.as_deref());
    let fixture = state.fixture();
    let Some(e) = fixture.emails_for(&account_id).find(|e| e.id == message_id) else {
        return error(
            StatusCode::NOT_FOUND,
            &format!("message {message_id:?} not found"),
            "notFound",
        );
    };

    // `metadata` / `full` / `minimal` all share the structured
    // `message_value` projection - bifrost reads the same camelCase
    // shape for each (it parses leniently, ignoring the payload it
    // doesn't need for the lighter formats). `raw` is the exception:
    // bifrost's `raw_bytes()` reads a top-level base64url `raw` field
    // and errors `ParseFailed` without it, so that format drops the
    // structured `payload` and emits the assembled RFC 822 bytes
    // instead - matching real Gmail's `format=raw` shape.
    let format = q.format.as_deref().unwrap_or("full");
    if format == "raw" {
        let mut obj = match message_value(e, &fixture) {
            Value::Object(m) => m,
            // message_value always builds an object; the arm is
            // structural, not reachable.
            other => return ok_json(other),
        };
        obj.remove("payload");
        let bytes = crate::imap::assembled_rfc822(e);
        obj.insert("raw".to_string(), Value::String(base64url_no_pad(&bytes)));
        return ok_json(Value::Object(obj));
    }
    ok_json(message_value(e, &fixture))
}

// ── History ─────────────────────────────────────────────────────────

async fn history(
    State(state): State<AppState>,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> Response {
    if let Some(r) = super::maybe_override(&state, "history", |_s| Ok(())) {
        return r;
    }
    let account_id = bearer_account(&state, &headers);
    let q = parse_query(raw.as_deref());
    // `startHistoryId` is the client's cursor. Absent (or 0) means
    // "from the seed", same as the load-time historyId of 1. A value
    // that is present but not a number is a malformed request, never
    // silently the seed (that would replay the whole log as if it were
    // a valid delta).
    let start = match q.start_history_id.as_deref() {
        None => 0,
        Some(v) => match v.parse::<u64>() {
            Ok(n) => n,
            Err(_) => {
                return error(
                    StatusCode::BAD_REQUEST,
                    &format!("invalid startHistoryId {v:?}"),
                    "invalidArgument",
                );
            }
        },
    };
    let types = match HistoryTypes::parse(&q.history_types) {
        Ok(t) => t,
        Err(bad) => {
            return error(
                StatusCode::BAD_REQUEST,
                &format!("invalid historyTypes value {bad:?}"),
                "invalidArgument",
            );
        }
    };
    let fixture = state.fixture();
    match fixture.gmail_history_since(&account_id, start) {
        crate::fixture::GmailHistory::Unknown => {
            // The cursor predates the retained change log. Real Gmail
            // 404s here (with `historyId` in the message), which drives
            // ratatoskr's full re-sync fallback.
            error(
                StatusCode::NOT_FOUND,
                &format!("startHistoryId {start} is too old; a full sync is required (historyId)"),
                "notFound",
            )
        }
        crate::fixture::GmailHistory::Delta {
            records,
            history_id,
        } => {
            // A record survives only if it carries at least one change of
            // a requested type; the top-level `historyId` stays the
            // account head either way. Real Gmail's `historyId` is
            // monotonic but not dense, so a watermark that moved with no
            // matching record is a legal (and consumer-tolerated) answer.
            let history: Vec<Value> = records
                .into_iter()
                .filter_map(|r| types.keep(r))
                .map(|r| history_record_json(&r))
                .collect();
            ok_json(json!({
                "history": history,
                "historyId": history_id.to_string(),
            }))
        }
    }
}

/// The `historyTypes` filter of one `history.list` request. Omitting the
/// parameter requests every type; an unrecognised value is refused
/// rather than dropped, since dropping it and treating the remainder as
/// "all" would turn a misspelt filter into an unfiltered success.
#[derive(Debug, Clone, Copy)]
struct HistoryTypes {
    added: bool,
    deleted: bool,
    label_added: bool,
    label_removed: bool,
}

impl HistoryTypes {
    fn parse(values: &[String]) -> Result<Self, String> {
        if values.is_empty() {
            return Ok(Self {
                added: true,
                deleted: true,
                label_added: true,
                label_removed: true,
            });
        }
        let mut t = Self {
            added: false,
            deleted: false,
            label_added: false,
            label_removed: false,
        };
        for v in values {
            match v.as_str() {
                "messageAdded" => t.added = true,
                "messageDeleted" => t.deleted = true,
                "labelAdded" => t.label_added = true,
                "labelRemoved" => t.label_removed = true,
                other => return Err(other.to_string()),
            }
        }
        Ok(t)
    }

    /// Strip the change types not requested, then drop the record if
    /// nothing is left. Transitions with no mail content at all (a Graph
    /// category write, a sending-identity change, a calendar or contact
    /// write) share the per-account change log and so arrive here as
    /// empty records; real Gmail history covers mailbox changes only, so
    /// they are dropped by the same rule.
    fn keep(
        self,
        mut r: crate::fixture::GmailHistoryRecord,
    ) -> Option<crate::fixture::GmailHistoryRecord> {
        if !self.added {
            r.messages_added.clear();
        }
        if !self.deleted {
            r.messages_deleted.clear();
        }
        if !self.label_added {
            r.labels_added.clear();
        }
        if !self.label_removed {
            r.labels_removed.clear();
        }
        let empty = r.messages_added.is_empty()
            && r.messages_deleted.is_empty()
            && r.labels_added.is_empty()
            && r.labels_removed.is_empty();
        (!empty).then_some(r)
    }
}

/// Project one [`crate::fixture::GmailHistoryRecord`] into the Gmail
/// `history.list` wire shape. Keys are omitted when empty so a record
/// carries only the change types it actually represents.
fn history_record_json(r: &crate::fixture::GmailHistoryRecord) -> Value {
    let mut obj = Map::new();
    obj.insert("id".to_string(), Value::String(r.id.to_string()));
    if !r.messages_added.is_empty() {
        let arr: Vec<Value> = r
            .messages_added
            .iter()
            .map(|snapshot| {
                json!({ "message": project_message(&snapshot.email, &snapshot.labels, r.id) })
            })
            .collect();
        obj.insert("messagesAdded".to_string(), Value::Array(arr));
    }
    if !r.messages_deleted.is_empty() {
        let arr: Vec<Value> = r
            .messages_deleted
            .iter()
            .map(|message| {
                json!({
                    "message": { "id": message.id, "threadId": message.thread_id },
                })
            })
            .collect();
        obj.insert("messagesDeleted".to_string(), Value::Array(arr));
    }
    if !r.labels_added.is_empty() {
        obj.insert(
            "labelsAdded".to_string(),
            Value::Array(label_wrappers(&r.labels_added, &r.label_threads)),
        );
    }
    if !r.labels_removed.is_empty() {
        obj.insert(
            "labelsRemoved".to_string(),
            Value::Array(label_wrappers(&r.labels_removed, &r.label_threads)),
        );
    }
    Value::Object(obj)
}

/// Build the `{ message: { id, threadId }, labelIds }` wrappers for a
/// `labelsAdded` / `labelsRemoved` array from the recorded message ids.
fn label_wrappers(
    items: &[(String, Vec<String>)],
    threads: &std::collections::BTreeMap<String, String>,
) -> Vec<Value> {
    items
        .iter()
        .map(|(id, labels)| {
            json!({
                "message": { "id": id, "threadId": threads[id] },
                "labelIds": labels,
            })
        })
        .collect()
}

// ── Mutations: modify / batchModify / batchDelete ───────────────────
//
// bifrost's Gmail mutation pipeline (google `account/mutation.rs`)
// drives mark-read / star / move / permanent-delete by POSTing
// `users.messages.batchModify` (addLabelIds / removeLabelIds over an
// `ids` list) and `users.messages.batchDelete` (destroy an `ids`
// list); the singular `users.messages.modify` is the per-message form
// real clients use. Each mutates the shared fixture and records the
// same change-log transition the read path observes (whose Gmail
// label-set delta `record_transition` derives) - so a follow-up `history.list` / resync reflects it. Gmail label ids map
// onto the fixture keyword / mailbox model via the inverse of
// `Fixture::gmail_label_ids` (the read projection): the flag labels
// UNREAD / STARRED / DRAFT toggle `$`-keywords, the folder-role labels
// INBOX / SENT / TRASH / SPAM / IMPORTANT toggle the role-mailbox
// membership, and `Label_<x>` toggles either a roleless mailbox
// membership or a user keyword. bifrost expects a 2xx with no body it
// reads, so batchModify / batchDelete return 204; the singular modify
// returns 200 with the updated Message (matching real Gmail).

/// `POST /gmail/v1/users/me/messages/{id}/modify`.
// ── messages.send ───────────────────────────────────────────────────
//
// bifrost's Gmail send (`api.rs::send_message`) POSTs
// `{ raw: <base64url RFC822>, threadId? }`. Real Gmail decodes the
// octets, delivers the message, and files the sent copy under the SENT
// label. v0 decodes the raw, projects it into a fixture `Email`, lands
// it in the account's Sent-role mailbox (so `Fixture::gmail_label_ids`
// surfaces the `SENT` label), and records an `email_created` transition
// so a follow-up `history.list` (messagesAdded) and `messages` /
// `threads` listing reflect it. Returns the projected message, of which
// bifrost reads only `id`.
async fn send_message(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    let account_id = bearer_account(&state, &headers);
    let Some(raw_b64) = body.get("raw").and_then(Value::as_str) else {
        return error(
            StatusCode::BAD_REQUEST,
            "messages.send requires a base64url `raw` field",
            "invalidArgument",
        );
    };
    let Some(raw) = decode_base64url_no_pad(raw_b64) else {
        return error(
            StatusCode::BAD_REQUEST,
            "`raw` is not valid base64url",
            "invalidArgument",
        );
    };
    let thread_id = body
        .get("threadId")
        .and_then(Value::as_str)
        .map(str::to_string);

    // The Sent-role mailbox files the sent copy (and yields the SENT
    // label). Without one the account has no Sent surface, which is a
    // fixture-authoring gap for a send gate.
    let sent_mailbox = {
        let fixture = state.fixture();
        fixture
            .mailboxes_for(&account_id)
            .find(|m| m.role == Some(Role::Sent))
            .map(|m| m.id.clone())
    };
    let Some(sent_mailbox) = sent_mailbox else {
        return error(
            StatusCode::NOT_FOUND,
            "account has no Sent-role mailbox to file the sent message",
            "notFound",
        );
    };

    let message_id = {
        let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
        deliver_sent_message(&mut fix, &account_id, &sent_mailbox, &raw, thread_id)
    };

    let fixture = state.fixture();
    match fixture.emails_for(&account_id).find(|e| e.id == message_id) {
        Some(e) => (StatusCode::OK, axum::Json(message_value(e, &fixture))).into_response(),
        None => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "delivered message vanished",
            "internalError",
        ),
    }
}

/// Insert a delivered RFC 822 message into `sent_mailbox`, projecting
/// its structured fields, and record the `email_created` transition.
/// Returns the minted message id.
fn deliver_sent_message(
    fix: &mut Fixture,
    account_id: &str,
    sent_mailbox: &str,
    raw: &[u8],
    thread_id: Option<String>,
) -> String {
    let received_at = fix.delivery_anchor();
    let server_id = fix.mint_email_id();
    let email = Email::from_raw_rfc822(
        server_id.clone(),
        account_id.to_string(),
        thread_id,
        vec![sent_mailbox.to_string()],
        vec!["$seen".to_string()],
        received_at,
        raw,
    );
    let mb = sent_mailbox.to_string();
    let id = server_id.clone();
    let _ = fix.mutate(move |f| {
        f.emails.push(email);
        f.assign_uid(&mb, id.clone());
        MutationDiff {
            email_created: vec![id.clone()],
            ..Default::default()
        }
    });
    server_id
}

async fn modify_message(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(message_id): Path<String>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    let account_id = bearer_account(&state, &headers);
    let (add, remove) = match label_patch(&body) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let outcome = {
        let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
        modify_one(&mut fix, &account_id, &message_id, &add, &remove)
    };
    match outcome {
        ModifyOutcome::Applied => {}
        ModifyOutcome::NotFound => {
            return error(
                StatusCode::NOT_FOUND,
                &format!("message {message_id:?} not found"),
                "notFound",
            );
        }
        other => return modify_gap_error(&other),
    }
    let fixture = state.fixture();
    match fixture.emails_for(&account_id).find(|e| e.id == message_id) {
        Some(e) => ok_json(message_value(e, &fixture)),
        None => error(
            StatusCode::NOT_FOUND,
            &format!("message {message_id:?} not found"),
            "notFound",
        ),
    }
}

/// Ids of every message in `thread_id` owned by `account_id`, oldest
/// first. Empty when the thread does not exist in the account, which
/// the thread-scoped handlers turn into a 404 rather than a silent
/// no-op success (a consumer that mutated a thread it cannot see has
/// a real problem, and Gmail says `notFound` too).
fn thread_message_ids(state: &AppState, account_id: &str, thread_id: &str) -> Vec<String> {
    let fixture = state.fixture();
    let mut messages: Vec<&Email> = fixture
        .emails_for(account_id)
        .filter(|e| e.thread_id == thread_id)
        .collect();
    messages.sort_by_key(|e| e.received_at);
    messages.iter().map(|e| e.id.clone()).collect()
}

/// `POST /gmail/v1/users/me/threads/{id}/modify`.
///
/// The thread half of the mutation surface. It is deliberately the
/// same `modify_one` per message that `messages/{id}/modify` uses,
/// looped over the whole thread, rather than a thread-level shortcut:
/// real Gmail records one history entry per message, and the whole
/// point of a multi-message-thread gate is telling "one message
/// changed" apart from "every message in the thread changed". A
/// thread-level record would make the two indistinguishable in
/// `history.list`.
///
/// Returns the updated thread, which is what bifrost deserializes
/// (`GmailThread { id, messages }`).
async fn modify_thread(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(thread_id): Path<String>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    let account_id = bearer_account(&state, &headers);
    let (add, remove) = match label_patch(&body) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let ids = thread_message_ids(&state, &account_id, &thread_id);
    if ids.is_empty() {
        return error(
            StatusCode::NOT_FOUND,
            &format!("thread {thread_id:?} not found"),
            "notFound",
        );
    }
    let gap = {
        let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
        apply_patch_to_ids(&mut fix, &account_id, &ids, &add, &remove)
    };
    if let Some(gap) = gap {
        return modify_gap_error(&gap);
    }
    let fixture = state.fixture();
    let mut messages: Vec<&Email> = fixture
        .emails_for(&account_id)
        .filter(|e| e.thread_id == thread_id)
        .collect();
    messages.sort_by_key(|e| e.received_at);
    let messages_json: Vec<Value> = messages
        .iter()
        .map(|e| message_value(e, &fixture))
        .collect();
    ok_json(json!({
        "id": thread_id,
        "historyId": fixture.gmail_history_id(&account_id).to_string(),
        "messages": messages_json,
    }))
}

/// `DELETE /gmail/v1/users/me/threads/{id}`. Permanently destroys every
/// message in the thread; 204 No Content. bifrost only calls this when
/// the thread is already in TRASH (`google pim.rs::delete_thread`) -
/// every other destroy is a move-to-trash through `modify`.
async fn delete_thread(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(thread_id): Path<String>,
) -> Response {
    let account_id = bearer_account(&state, &headers);
    let ids = thread_message_ids(&state, &account_id, &thread_id);
    if ids.is_empty() {
        return error(
            StatusCode::NOT_FOUND,
            &format!("thread {thread_id:?} not found"),
            "notFound",
        );
    }
    {
        let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
        for id in &ids {
            delete_one(&mut fix, &account_id, id);
        }
    }
    StatusCode::NO_CONTENT.into_response()
}

/// `POST /gmail/v1/users/me/messages/batchModify`. Same label patch
/// applied to every id; 204 No Content on success.
async fn batch_modify(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    let account_id = bearer_account(&state, &headers);
    let ids = match label_list(&body, "ids") {
        Ok(ids) => ids,
        Err(r) => return r,
    };
    let (add, remove) = match label_patch(&body) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let gap = {
        let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
        apply_patch_to_ids(&mut fix, &account_id, &ids, &add, &remove)
    };
    if let Some(gap) = gap {
        return modify_gap_error(&gap);
    }
    StatusCode::NO_CONTENT.into_response()
}

/// Apply one label patch to every id, returning the first
/// fixture-authoring gap encountered (if any).
///
/// Unknown ids stay a silent skip: real Gmail's `batchModify` is a
/// bulk verb over a client-supplied id list and does not itemise
/// per-id failures, and bifrost reads no body from it. A gap in the
/// FIXTURE is different in kind - it means the mock cannot express
/// what was asked - so it surfaces as a request-level 400.
///
/// The `UnknownContainer` check is a pure function of
/// `(account, addLabelIds)`, so it is hoisted ahead of the loop and
/// the whole request is refused untouched. `NoArchiveMailbox` depends
/// on the individual message's membership, so it can only be found
/// mid-loop; the loop stops at the first one rather than pressing on.
///
/// Each id is a separate `Fixture::mutate`, so `history.list` gets one
/// record per MESSAGE, which is what real Gmail emits and what makes a
/// bulk patch distinguishable from a thread-level one in a delta.
fn apply_patch_to_ids(
    fix: &mut Fixture,
    account_id: &str,
    ids: &[String],
    add: &[String],
    remove: &[String],
) -> Option<ModifyOutcome> {
    if let Some(gap) = check_containers(fix, account_id, add, remove) {
        return Some(gap);
    }
    for id in ids {
        match modify_one(fix, account_id, id, add, remove) {
            ModifyOutcome::Applied | ModifyOutcome::NotFound => {}
            other => return Some(other),
        }
    }
    None
}

/// Pre-flight one label patch before any message is touched. Pure
/// read; mutates nothing.
///
/// First every id in BOTH arrays must be one a client may write
/// ([`writable_label`]), else `InvalidLabel`. Then an `addLabelIds`
/// naming a role-backed system label the account has no role-mailbox
/// for is `UnknownContainer`. Neither rule depends on which messages
/// carry what, so the answer is the same for every message of a thread
/// or batch and the whole request is refused untouched.
fn check_containers(
    fix: &Fixture,
    account_id: &str,
    add: &[String],
    remove: &[String],
) -> Option<ModifyOutcome> {
    if let Some(bad) = add
        .iter()
        .chain(remove)
        .find(|l| !writable_label(fix, account_id, l))
    {
        return Some(ModifyOutcome::InvalidLabel(bad.clone()));
    }
    add.iter()
        .find(|label| {
            REQUIRED_CONTAINERS.contains(&label.as_str())
                && container_mailbox(fix, account_id, label).is_none()
        })
        .map(|label| ModifyOutcome::UnknownContainer(label.clone()))
}

/// Whether a client may name `label` in `addLabelIds` /
/// `removeLabelIds`. Real Gmail answers 400 on an invalid label id, and
/// on `SENT` / `DRAFT`, which are read-only projections of a message's
/// structure (bifrost's flag translator never sends them for that
/// reason). `CATEGORY_*` is refused because the mock neither models nor
/// lists category labels, so no client that reads `labels.list` can
/// have learned one from here.
///
/// A `Label_<x>` id is accepted whether or not anything carries `<x>`
/// yet: in this fixture model a user label with no roleless mailbox
/// behind it IS a user keyword, which `labels.list` shows only while
/// some message carries it, so refusing an unlisted one would refuse a
/// label the client legitimately saw before its last carrier went
/// away. A `$`-prefixed suffix is refused: those are the internal flag
/// keywords (`$seen`, `$draft`, ...) that already project as `UNREAD`
/// / `DRAFT`, and writing them through `Label_` would bypass the
/// read-only rule above. The roleless mailbox lookup comes first, so a
/// fixture mailbox whose id happens to start with `$` (which the loader
/// permits and `labels.list` advertises) stays writable, and the
/// `labels.delete` cascade, which strips it through this same path,
/// keeps working. So a misspelt system id or prefix (`Labl_work`) is
/// refused, but a misspelt user label suffix (`Label_wrok`) still lands
/// as a new keyword label.
fn writable_label(fix: &Fixture, account_id: &str, label: &str) -> bool {
    match label {
        "INBOX" | "TRASH" | "SPAM" | "UNREAD" | "STARRED" | "IMPORTANT" => true,
        other => other.strip_prefix("Label_").is_some_and(|name| {
            fix.mailboxes_for(account_id)
                .any(|m| m.id == name && m.role.is_none())
                || (!name.is_empty() && !name.starts_with('$'))
        }),
    }
}

/// `POST /gmail/v1/users/me/messages/batchDelete`. Permanently
/// destroys every listed id; 204 No Content.
async fn batch_delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    let account_id = bearer_account(&state, &headers);
    let ids = match label_list(&body, "ids") {
        Ok(ids) => ids,
        Err(r) => return r,
    };
    {
        let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
        for id in &ids {
            delete_one(&mut fix, &account_id, id);
        }
    }
    StatusCode::NO_CONTENT.into_response()
}

/// Pull a string array (`addLabelIds` / `removeLabelIds` / `ids`) from
/// a request body, which must be a JSON object (a top-level array or
/// scalar would otherwise read as every list absent and commit an empty
/// patch). Absent or `null` is empty; anything other than an
/// array of strings is a 400, so a malformed entry can never be dropped
/// while the rest of the patch is applied.
fn label_list(body: &Value, key: &str) -> Result<Vec<String>, Response> {
    let bad = || {
        error(
            StatusCode::BAD_REQUEST,
            &format!("{key} must be an array of strings"),
            "invalidArgument",
        )
    };
    if !body.is_object() {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "request body must be a JSON object",
            "invalidArgument",
        ));
    }
    match body.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(a)) => a
            .iter()
            .map(|v| v.as_str().map(str::to_string).ok_or_else(bad))
            .collect(),
        Some(_) => Err(bad()),
    }
}

/// Read the `addLabelIds` / `removeLabelIds` pair of a label patch. The
/// body must be a JSON object: a top-level array or scalar would
/// otherwise read as "both lists absent" and commit an empty patch
/// ([`label_list`] refuses it).
fn label_patch(body: &Value) -> Result<(Vec<String>, Vec<String>), Response> {
    Ok((
        label_list(body, "addLabelIds")?,
        label_list(body, "removeLabelIds")?,
    ))
}

/// Turn a fixture-authoring gap surfaced by [`modify_one`] into a
/// Gmail-shaped 400 that names the missing fixture declaration.
///
/// Loud on purpose. Both arms describe a state the mock cannot
/// represent, and the alternative - applying part of the patch, or
/// none of it, behind a 2xx - is the failure mode this repo keeps
/// hitting: the mock serves a shape the client did not drive and the
/// gate passes anyway.
fn modify_gap_error(outcome: &ModifyOutcome) -> Response {
    let message = match outcome {
        ModifyOutcome::NoArchiveMailbox => "label patch would leave the message in no mailbox, \
             and the account declares no `role = \"archive\"` mailbox to model Gmail All Mail; \
             add one to the fixture"
            .to_string(),
        ModifyOutcome::UnknownContainer(label) => format!(
            "addLabelIds names the system container {label:?}, but the account declares no \
             mailbox with the matching role; add one to the fixture"
        ),
        ModifyOutcome::InvalidLabel(label) => format!("Invalid label: {label}"),
        ModifyOutcome::Applied | ModifyOutcome::NotFound => "unexpected modify outcome".to_string(),
    };
    error(StatusCode::BAD_REQUEST, &message, "invalidArgument")
}

/// Outcome of one [`modify_one`] label patch.
///
/// Richer than the old `bool` because two of the three arms are
/// fixture-authoring gaps that used to be silent: a patch that lands
/// nowhere is worse than a patch that is refused, because the client
/// believes it succeeded.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ModifyOutcome {
    /// Patch applied; the transition is recorded.
    Applied,
    /// No such message id in this account.
    NotFound,
    /// The patch would have left the message in no mailbox at all and
    /// the account declares no `role = "archive"` mailbox to hold it.
    /// See the module comment on Gmail archive semantics. Nothing was
    /// mutated.
    NoArchiveMailbox,
    /// An `addLabelIds` entry named a Gmail system container
    /// (`INBOX` / `TRASH` / `SPAM` / `IMPORTANT`) the account declares no
    /// role-mailbox for, so there is nowhere to put the message.
    /// Nothing was mutated. Carries the offending label.
    UnknownContainer(String),
    /// A label id no client may write: unknown spelling, a read-only
    /// system label, or a category label the mock does not model. See
    /// [`writable_label`]. Nothing was mutated. Carries the label.
    InvalidLabel(String),
}

/// The system labels the mock backs with a role mailbox: Gmail's
/// mutually exclusive containers, which decide *where a message
/// lives*, plus `IMPORTANT`. An `addLabelIds` naming one of
/// these against a fixture with no matching role-mailbox is a
/// fixture gap worth refusing, not swallowing: silently ignoring
/// `add TRASH` turns a consumer's move-to-trash into an archive and
/// the gate still passes.
///
/// `IMPORTANT` is in the set too, although real Gmail treats it as a
/// flag rather than a container: the mock models it as membership in a
/// `role = "important"` mailbox, so adding it to a fixture without one
/// would be a silent no-op behind a 2xx, and bifrost emits it directly.
/// `SENT` is not here because it is not writable at all (see
/// [`writable_label`]).
const REQUIRED_CONTAINERS: [&str; 4] = ["INBOX", "TRASH", "SPAM", "IMPORTANT"];

/// Resolve the mailbox id backing a Gmail system container label for
/// `account_id`, or `None` when the account declares no such role.
fn container_mailbox(fix: &Fixture, account_id: &str, label: &str) -> Option<String> {
    let role = match label {
        "INBOX" => Role::Inbox,
        "TRASH" => Role::Trash,
        "SPAM" => Role::Junk,
        "IMPORTANT" => Role::Important,
        _ => return None,
    };
    fix.mailboxes_for(account_id)
        .find(|m| m.role == Some(role))
        .map(|m| m.id.clone())
}

/// Apply a Gmail label patch to one fixture email, recording an
/// `email_updated` transition plus the Gmail label-set delta sidecar
/// so `history.list` projects the precise `labelsAdded` /
/// `labelsRemoved`.
///
/// Adds are applied before removes. That ordering is what makes a
/// combined add-and-remove patch - the shape a bulk move drives, one
/// `batchModify` carrying both the destination and the source it is
/// leaving - land on the destination rather than passing through a
/// transiently container-less state. It also makes `add INBOX` +
/// `remove [SPAM, TRASH]` (Gmail's un-spam / un-trash, where the
/// removed labels outrank the added one) resolve to plain inbox
/// membership.
///
/// A patch naming the same label in both lists nets out to REMOVED
/// under this ordering. Real Gmail's behaviour there is unspecified
/// and no client drives it; the deterministic choice is documented
/// rather than special-cased.
///
/// ## Archive: zero containers is a real Gmail state
///
/// `removeLabelIds: ["INBOX"]` on a message whose only container is
/// the inbox is an ARCHIVE, and real Gmail answers 200: the message
/// still exists, its `labelIds` simply carries no container, and it
/// lives in All Mail. The fixture format already spells that state:
/// membership in a `role = "archive"` mailbox, which
/// `Fixture::gmail_label_ids` deliberately projects to NO Gmail label,
/// so the archived message round-trips to exactly the wire shape real
/// Gmail serves.
///
/// The loader's "mailbox_ids must not be empty" rule therefore stays:
/// a mailbox-less email is not a representable fixture state (JMAP
/// requires a non-empty `mailboxIds`, IMAP and Graph both need a
/// container, and the loader derives an email's account from its
/// mailboxes). The mutation is the side that was wrong - it emptied
/// the set instead of landing the message in All Mail. Here it lands
/// it in the archive mailbox.
///
/// This fallback is Gmail-ONLY, and deliberately so. The identical
/// shape on JMAP (`Email/set` emptying `mailboxIds`) is REFUSED with
/// `invalidProperties` in `jmap::apply_email_patch`, because RFC 8621
/// has no All Mail: `mailboxIds` is the only thing that places a
/// message, so "in no mailbox" is unrepresentable rather than
/// meaningful. Do not unify the two paths - the divergence is the
/// protocols disagreeing, not an inconsistency in the mock. (IMAP
/// takes the third answer: `EXPUNGE` destroys a message that loses its
/// last mailbox. Graph never reaches the case; a move always writes
/// one non-empty parent folder.)
fn modify_one(
    fix: &mut Fixture,
    account_id: &str,
    message_id: &str,
    add: &[String],
    remove: &[String],
) -> ModifyOutcome {
    let acct = account_id.to_string();
    let mid = message_id.to_string();
    if !fix.emails_for(account_id).any(|e| e.id == message_id) {
        return ModifyOutcome::NotFound;
    }
    // Pre-flight the container adds so an unrepresentable destination
    // is refused before anything is mutated.
    if let Some(gap) = check_containers(fix, account_id, add, remove) {
        return gap;
    }
    let archive_mailbox = fix
        .mailboxes_for(account_id)
        .find(|m| m.role == Some(Role::Archive))
        .map(|m| m.id.clone());

    let mut refused = false;
    let _ = fix.mutate(|f| {
        let Some(idx) = f
            .emails
            .iter()
            .position(|e| e.account_id == acct && e.id == mid)
        else {
            return MutationDiff::default();
        };
        let old_mailboxes = f.emails[idx].mailbox_ids.clone();
        // `apply_gmail_label` touches exactly these two fields, so
        // they are the whole rollback snapshot.
        let old_keywords = f.emails[idx].keywords.clone();
        for label in add {
            apply_gmail_label(f, idx, &acct, label, true);
        }
        for label in remove {
            apply_gmail_label(f, idx, &acct, label, false);
        }
        if f.emails[idx].mailbox_ids.is_empty() {
            match &archive_mailbox {
                Some(mb) => f.emails[idx].mailbox_ids.push(mb.clone()),
                None => {
                    // Roll back wholesale and report. An empty
                    // `MutationDiff` is a no-op inside `record_transition`
                    // (no state bump, no transition), so the refusal
                    // leaves no trace on the change log.
                    f.emails[idx].mailbox_ids = old_mailboxes;
                    f.emails[idx].keywords = old_keywords;
                    refused = true;
                    return MutationDiff::default();
                }
            }
        }
        let new_mailboxes = f.emails[idx].mailbox_ids.clone();
        f.sync_mailbox_uids(&mid, &old_mailboxes, &new_mailboxes);
        // `record_transition` derives the `history.list` label delta.
        MutationDiff {
            email_updated: vec![mid.clone()],
            ..Default::default()
        }
    });
    if refused {
        ModifyOutcome::NoArchiveMailbox
    } else {
        ModifyOutcome::Applied
    }
}

/// Permanently destroy one fixture email: retire its UID slots in
/// every mailbox it belonged to and record an `email_destroyed`
/// transition (so `history.list` projects a `messagesDeleted` record).
/// Returns `false` when the id is not in the account.
fn delete_one(fix: &mut Fixture, account_id: &str, message_id: &str) -> bool {
    let acct = account_id.to_string();
    let mid = message_id.to_string();
    let Some((mailboxes, owner)) = fix
        .emails
        .iter()
        .find(|e| e.account_id == acct && e.id == mid)
        .map(|e| (e.mailbox_ids.clone(), e.account_id.clone()))
    else {
        return false;
    };
    let _ = fix.mutate(move |f| {
        f.emails.retain(|e| !(e.account_id == acct && e.id == mid));
        for mb in &mailboxes {
            f.retire_uid(mb, &mid);
        }
        MutationDiff {
            email_destroyed: vec![mid.clone()],
            email_destroyed_accounts: vec![owner.clone()],
            ..Default::default()
        }
    });
    true
}

/// Toggle a single Gmail label on / off for `f.emails[idx]`, inverting
/// `Fixture::gmail_label_ids`. Every id reaching here passed
/// [`check_containers`], which refuses the request on any id
/// [`writable_label`] rejects, so the fall-through arm is structural.
fn apply_gmail_label(f: &mut Fixture, idx: usize, account_id: &str, label: &str, add: bool) {
    match label {
        // `UNREAD` present == NOT `$seen`, so adding UNREAD clears
        // `$seen` and removing UNREAD sets it.
        "UNREAD" => toggle_keyword(&mut f.emails[idx].keywords, "$seen", !add),
        "STARRED" => toggle_keyword(&mut f.emails[idx].keywords, "$flagged", add),
        "INBOX" => toggle_role_membership(f, idx, account_id, Role::Inbox, add),
        "TRASH" => toggle_role_membership(f, idx, account_id, Role::Trash, add),
        "SPAM" => toggle_role_membership(f, idx, account_id, Role::Junk, add),
        "IMPORTANT" => toggle_role_membership(f, idx, account_id, Role::Important, add),
        other => {
            let Some(name) = other.strip_prefix("Label_") else {
                return;
            };
            // `Label_<x>` projects from either a roleless mailbox whose
            // id is `<x>` or a user keyword `<x>` (see gmail_label_ids).
            let mailbox_id = f
                .mailboxes_for(account_id)
                .find(|m| m.id == name && m.role.is_none())
                .map(|m| m.id.clone());
            match mailbox_id {
                Some(mb) => toggle_membership(f, idx, &mb, add),
                None => toggle_keyword(&mut f.emails[idx].keywords, name, add),
            }
        }
    }
}

fn toggle_keyword(keywords: &mut Vec<String>, kw: &str, present: bool) {
    let has = keywords.iter().any(|k| k == kw);
    if present && !has {
        keywords.push(kw.to_string());
    } else if !present && has {
        keywords.retain(|k| k != kw);
    }
}

/// Add / remove the role-mailbox membership for the email at `idx`,
/// resolving the account's mailbox carrying `role`. No-op when the
/// account has no mailbox with that role.
fn toggle_role_membership(f: &mut Fixture, idx: usize, account_id: &str, role: Role, add: bool) {
    let mailbox_id = f
        .mailboxes_for(account_id)
        .find(|m| m.role == Some(role))
        .map(|m| m.id.clone());
    if let Some(mb) = mailbox_id {
        toggle_membership(f, idx, &mb, add);
    }
}

fn toggle_membership(f: &mut Fixture, idx: usize, mailbox_id: &str, add: bool) {
    let email = &mut f.emails[idx];
    let has = email.mailbox_ids.iter().any(|m| m == mailbox_id);
    if add && !has {
        email.mailbox_ids.push(mailbox_id.to_string());
    } else if !add && has {
        email.mailbox_ids.retain(|m| m != mailbox_id);
    }
}

// ── Attachments ─────────────────────────────────────────────────────

async fn get_attachment(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((message_id, attachment_id)): Path<(String, String)>,
) -> Response {
    let message_id_lua = message_id.clone();
    let attachment_id_lua = attachment_id.clone();
    if let Some(r) = super::maybe_override(&state, "get_attachment", move |s| {
        crate::lua::req_set_str(s, "message_id", &message_id_lua)?;
        crate::lua::req_set_str(s, "attachment_id", &attachment_id_lua)
    }) {
        return r;
    }
    let account_id = bearer_account(&state, &headers);
    state
        .shared
        .latency
        .sleep_for_attachment(&attachment_id)
        .await;
    let fixture = state.fixture();
    let Some(email) = fixture.emails_for(&account_id).find(|e| e.id == message_id) else {
        return error(
            StatusCode::NOT_FOUND,
            &format!("message {message_id:?} not found"),
            "notFound",
        );
    };
    let Some(att) = email
        .attachments
        .iter()
        .find(|a| a.blob_id == attachment_id)
    else {
        return error(
            StatusCode::NOT_FOUND,
            &format!("attachment {attachment_id:?} on message {message_id:?} not found"),
            "notFound",
        );
    };
    ok_json(json!({
        "size": att.size,
        "data": base64url_no_pad(&att.data),
    }))
}

// ── SendAs ──────────────────────────────────────────────────────────

async fn list_send_as(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(r) = super::maybe_override(&state, "send_as", |_s| Ok(())) {
        return r;
    }
    let account_id = bearer_account(&state, &headers);
    let fixture = state.fixture();
    let entries: Vec<Value> = fixture
        .send_as_for(&account_id)
        .map(serialize_send_as)
        .collect();
    ok_json(json!({ "sendAs": entries }))
}

async fn get_send_as(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(send_as_email): Path<String>,
) -> Response {
    let send_as_email_lua = send_as_email.clone();
    if let Some(r) = super::maybe_override(&state, "send_as", move |s| {
        crate::lua::req_set_str(s, "send_as_email", &send_as_email_lua)
    }) {
        return r;
    }
    let account_id = bearer_account(&state, &headers);
    let fixture = state.fixture();
    let Some(sa) = fixture
        .send_as_for(&account_id)
        .find(|s| s.send_as_email == send_as_email)
    else {
        return error(
            StatusCode::NOT_FOUND,
            &format!("sendAs {send_as_email:?} not found"),
            "notFound",
        );
    };
    ok_json(serialize_send_as(sa))
}

async fn patch_send_as(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(send_as_email): Path<String>,
    crate::connection_id::OptConnId(connection_id): crate::connection_id::OptConnId,
    body: axum::body::Bytes,
) -> Response {
    let send_as_email_lua = send_as_email.clone();
    if let Some(r) = super::maybe_override(&state, "send_as", move |s| {
        crate::lua::req_set_str(s, "send_as_email", &send_as_email_lua)
    }) {
        return r;
    }
    let account_id = bearer_account(&state, &headers);
    let patch: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return error(
                StatusCode::BAD_REQUEST,
                &format!("invalid JSON body: {e}"),
                "invalidInput",
            );
        }
    };
    // Record the mutation with the resolved account and the request
    // body alongside the `METHOD path` entry the global middleware
    // already logged. Gmail's sendAs path is always `/me/...`, so
    // (unlike Graph, which carries the account in `/users/{id}/...`)
    // the bearer-resolved account only surfaces to harness assertions
    // if we stamp it into the detail here. This lets a multi-account
    // signature-writeback script assert the PATCH hit the right
    // account, targeted the right sendAs address, and carried the
    // expected `signature` field. Recorded before the not-found check
    // so a mis-targeted write is still observable.
    let mut detail = crate::request_log::body_detail(&patch);
    if let Value::Object(map) = &mut detail {
        map.insert("account".to_string(), Value::String(account_id.clone()));
        map.insert(
            "sendAsEmail".to_string(),
            Value::String(send_as_email.clone()),
        );
    }
    state.shared.request_log.record_with_conn(
        "gmail",
        format!("PATCH /gmail/v1/users/me/settings/sendAs/{send_as_email}"),
        detail,
        connection_id,
    );
    let mut fixture = state.shared.fixture.write().expect("fixture lock poisoned");
    let Some(idx) = fixture
        .send_as
        .iter()
        .position(|s| s.account_id == account_id && s.send_as_email == send_as_email)
    else {
        return error(
            StatusCode::NOT_FOUND,
            &format!("sendAs {send_as_email:?} not found"),
            "notFound",
        );
    };
    // Real Gmail's PATCH is a sparse merge: any field present in the
    // body replaces the stored value; absent fields are left alone.
    // We apply the same shape so ratatoskr's signature-sync path can
    // toggle a single field without round-tripping the rest.
    // The body is a SendAs resource: string fields take a string (or
    // null to clear), flags take a bool. A wrong type is refused before
    // anything is applied, rather than read as a clear.
    let Some(obj) = patch.as_object() else {
        return error(
            StatusCode::BAD_REQUEST,
            "patch body must be a JSON object",
            "invalidArgument",
        );
    };
    for (key, v) in obj {
        let ok = match key.as_str() {
            "displayName" | "replyToAddress" | "signature" => v.is_string() || v.is_null(),
            "isDefault" | "treatAsAlias" | "isPrimary" => v.is_boolean(),
            _ => true,
        };
        if !ok {
            return error(
                StatusCode::BAD_REQUEST,
                &format!("sendAs field {key:?} has the wrong type"),
                "invalidArgument",
            );
        }
    }
    let mut entry = fixture.send_as[idx].clone();
    if let Some(v) = patch.get("displayName") {
        entry.display_name = v.as_str().filter(|s| !s.is_empty()).map(String::from);
    }
    // Gmail sees one reply-to address: the first of the row's JMAP
    // `replyTo` list. Echoing that same address back keeps the rest of
    // the list; a different value (or a clear) is a new single
    // reply-to, since Gmail has no way to express more than one.
    if let Some(v) = patch.get("replyToAddress") {
        let new = v.as_str().filter(|s| !s.is_empty());
        if new != entry.reply_to.first().map(|a| a.email.as_str()) {
            entry.reply_to = new
                .map(|email| Address {
                    name: None,
                    email: email.to_string(),
                })
                .into_iter()
                .collect();
        }
    }
    if let Some(v) = patch.get("signature") {
        entry.signature = v.as_str().filter(|s| !s.is_empty()).map(String::from);
    }
    if let Some(v) = patch.get("treatAsAlias").and_then(Value::as_bool) {
        entry.treat_as_alias = v;
    }
    // `isPrimary` is read-only in real Gmail (mirrors the underlying
    // account's primary address); v0 ignores the field on PATCH so a
    // client mistakenly setting it doesn't corrupt the fixture.
    //
    // The row is also the account's JMAP Identity, so a change to a
    // field that Identity projects (name, reply-to, signature) goes
    // through `mutate` and advances the account state, exactly as a
    // JMAP `Identity/set` would. Gmail-only flags (`isDefault`,
    // `treatAsAlias`) do not move the JMAP projection and record no
    // transition. Known compromise: the per-account state is also
    // Gmail's historyId, so such a PATCH emits an empty history
    // record, as a Graph category write already does.
    let old = &fixture.send_as[idx];
    let jmap_visible = old.display_name != entry.display_name
        || old.reply_to != entry.reply_to
        || old.signature != entry.signature;
    let id = entry.id.clone();
    let account = entry.account_id.clone();
    let make_default = patch.get("isDefault").and_then(Value::as_bool);
    fixture.mutate(|f| {
        f.send_as[idx] = entry;
        if let Some(v) = make_default {
            // Gmail keeps exactly one default per account: setting one
            // clears the others. Clearing the only default is ignored.
            if v {
                for (i, s) in f.send_as.iter_mut().enumerate() {
                    if s.account_id == account {
                        s.is_default = i == idx;
                    }
                }
            }
        }
        MutationDiff {
            identity_updated: if jmap_visible { vec![id] } else { vec![] },
            ..Default::default()
        }
    });
    ok_json(serialize_send_as(&fixture.send_as[idx]))
}

fn serialize_send_as(sa: &crate::fixture::SendAs) -> Value {
    let mut out = Map::new();
    out.insert(
        "sendAsEmail".to_string(),
        Value::String(sa.send_as_email.clone()),
    );
    if let Some(d) = &sa.display_name {
        out.insert("displayName".to_string(), Value::String(d.clone()));
    }
    if let Some(r) = sa.reply_to.first() {
        out.insert("replyToAddress".to_string(), Value::String(r.email.clone()));
    }
    if let Some(s) = &sa.signature {
        out.insert("signature".to_string(), Value::String(s.clone()));
    }
    out.insert("isPrimary".to_string(), Value::Bool(sa.is_primary));
    out.insert("isDefault".to_string(), Value::Bool(sa.is_default));
    out.insert("treatAsAlias".to_string(), Value::Bool(sa.treat_as_alias));
    // Real Gmail emits `verificationStatus` and `smtpMsa`; v0 omits
    // both since ratatoskr's sync code doesn't read them.
    Value::Object(out)
}

// ── Query parsing ───────────────────────────────────────────────────

#[derive(Debug, Default)]
struct GmailQuery {
    q: Option<String>,
    max_results: Option<u32>,
    page_token: Option<String>,
    /// `format` parameter on message GETs (`metadata` / `full` /
    /// `minimal` / `raw`). Drives the `messages.get` projection;
    /// `raw` swaps the structured payload for assembled RFC 822 bytes.
    format: Option<String>,
    /// `startHistoryId` cursor on the `history.list` endpoint, in the
    /// reported `historyId` space (the change-log counter + 1). Kept
    /// raw so the handler can refuse a supplied value that does not
    /// parse instead of reading it as "from the seed".
    start_history_id: Option<String>,
    /// Every `historyTypes` value on `history.list`, in request order
    /// (the parameter repeats). Empty means the parameter was omitted.
    history_types: Vec<String>,
}

impl GmailQuery {
    fn offset(&self) -> u32 {
        self.page_token
            .as_deref()
            .and_then(decode_token)
            .unwrap_or(0)
    }
}

fn parse_query(raw: Option<&str>) -> GmailQuery {
    let mut out = GmailQuery::default();
    let Some(s) = raw else { return out };
    for pair in s.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = match pair.split_once('=') {
            Some(kv) => kv,
            None => (pair, ""),
        };
        let v = url_decode(v);
        match k {
            "q" => out.q = Some(v),
            "maxResults" => out.max_results = v.parse().ok(),
            "pageToken" => out.page_token = Some(v),
            "format" => out.format = Some(v),
            "startHistoryId" => out.start_history_id = Some(v),
            "historyTypes" => out.history_types.push(v),
            _ => {}
        }
    }
    out
}

fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                let h = (hex(bytes[i + 1]), hex(bytes[i + 2]));
                if let (Some(a), Some(b)) = h {
                    out.push((a << 4) | b);
                    i += 2;
                } else {
                    out.push(b'%');
                }
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// The Gmail listener's only client date input: a `q=after:YYYY/M/D`
/// search date, not an RFC 3339 timestamp, so it is not one of the
/// `timeutil::parse_parts` wire timestamps. (Gmail parses no client
/// RFC 3339 timestamp anywhere; message dates come from the fixture.)
fn parse_after_query(q: &str) -> Option<jiff::civil::Date> {
    let rest = q.trim().strip_prefix("after:")?.trim();
    jiff::civil::Date::strptime("%Y/%m/%d", rest).ok()
}

fn encode_token(offset: usize) -> String {
    format!("t.{offset}")
}

fn decode_token(t: &str) -> Option<u32> {
    t.strip_prefix("t.")?.parse().ok()
}

// ── base64url (no padding) ──────────────────────────────────────────
//
// Hand-rolled to keep the dep surface small. Gmail wraps every body
// part in base64url (RFC 4648 sec 5) without trailing `=` padding
// (`parse.rs:269-275` calls `decode_base64url_nopad`).

const URL_ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

pub fn base64url_no_pad(input: &[u8]) -> String {
    let mut out = String::with_capacity((input.len() * 4).div_ceil(3));
    let (chunks, rem) = input.as_chunks::<3>();
    for &[b0, b1, b2] in chunks {
        out.push(URL_ALPHABET[(b0 >> 2) as usize] as char);
        out.push(URL_ALPHABET[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        out.push(URL_ALPHABET[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        out.push(URL_ALPHABET[(b2 & 0x3f) as usize] as char);
    }
    match rem.len() {
        0 => {}
        1 => {
            let b0 = rem[0];
            out.push(URL_ALPHABET[(b0 >> 2) as usize] as char);
            out.push(URL_ALPHABET[((b0 & 0x03) << 4) as usize] as char);
        }
        2 => {
            let b0 = rem[0];
            let b1 = rem[1];
            out.push(URL_ALPHABET[(b0 >> 2) as usize] as char);
            out.push(URL_ALPHABET[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
            out.push(URL_ALPHABET[((b1 & 0x0f) << 2) as usize] as char);
        }
        _ => unreachable!(),
    }
    out
}

/// Decode a base64url (RFC 4648 §5) string with optional `=` padding.
/// `messages.send` carries the RFC 822 octets this way. Standard
/// base64 (`+` / `/`) characters are also accepted so a client that
/// sends standard-alphabet bytes still round-trips. Returns `None` on
/// an invalid character or a truncated final quantum.
pub fn decode_base64url_no_pad(input: &str) -> Option<Vec<u8>> {
    fn val(c: u8) -> Option<u8> {
        match c {
            b'A'..=b'Z' => Some(c - b'A'),
            b'a'..=b'z' => Some(c - b'a' + 26),
            b'0'..=b'9' => Some(c - b'0' + 52),
            b'-' | b'+' => Some(62),
            b'_' | b'/' => Some(63),
            _ => None,
        }
    }
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut acc: u32 = 0;
    let mut bits = 0u32;
    for &c in input.as_bytes() {
        if c == b'=' {
            break;
        }
        // Ignore CR/LF whitespace some encoders insert.
        if c == b'\r' || c == b'\n' {
            continue;
        }
        let v = val(c)? as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((acc >> bits) & 0xFF) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64url_decode_round_trips() {
        for sample in [
            &b""[..],
            b"f",
            b"fo",
            b"foo",
            b"foob",
            b"hello world, this is a message body\r\n",
        ] {
            let encoded = base64url_no_pad(sample);
            assert_eq!(decode_base64url_no_pad(&encoded).as_deref(), Some(sample));
        }
        // Standard-alphabet input also decodes.
        assert_eq!(
            decode_base64url_no_pad("Zm9vYmFy").as_deref(),
            Some(&b"foobar"[..])
        );
    }

    #[test]
    fn base64url_known_vectors() {
        // RFC 4648 standard test vectors, with `=` padding stripped.
        assert_eq!(base64url_no_pad(b""), "");
        assert_eq!(base64url_no_pad(b"f"), "Zg");
        assert_eq!(base64url_no_pad(b"fo"), "Zm8");
        assert_eq!(base64url_no_pad(b"foo"), "Zm9v");
        assert_eq!(base64url_no_pad(b"foob"), "Zm9vYg");
        assert_eq!(base64url_no_pad(b"fooba"), "Zm9vYmE");
        assert_eq!(base64url_no_pad(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn base64url_uses_url_safe_alphabet() {
        // Bytes 0xFB 0xFF should produce `+` in standard base64 and
        // `-` in URL-safe.
        assert_eq!(base64url_no_pad(&[0xFB, 0xFF]), "-_8");
    }

    #[test]
    fn parse_after_query_accepts_yyyy_m_d() {
        let d = parse_after_query("after:2026/1/15").unwrap();
        assert_eq!(d, jiff::civil::date(2026, 1, 15));
    }

    #[test]
    fn parse_query_extracts_q_and_max_results() {
        let q = parse_query(Some("q=after%3A2026%2F1%2F1&maxResults=50"));
        assert_eq!(q.q.as_deref(), Some("after:2026/1/1"));
        assert_eq!(q.max_results, Some(50));
    }
}
