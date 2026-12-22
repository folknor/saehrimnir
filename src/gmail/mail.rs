//! Gmail mail-sync endpoints.
//!
//! Implements mail sync under `/gmail/v1/users/me/...`. See
//! `docs/protocols/gmail.md` for the wire contract.
//!
//! Routes: profile, labels (list plus create / patch / delete of user
//! labels), threads and messages (list, get, mutation verbs, attachment
//! bytes), history, `watch` / `stop` and `settings/sendAs`. Every handler
//! resolves its account through `crate::oauth::account_from_bearer`
//! (no or unknown bearer falls back to the primary account) and consults
//! the Lua hook for its command before doing any work.
//!
//! - Labels: the user-label CRUD is backed by one durable label per
//!   `Label_<x>` id in `Fixture::gmail_labels`. A roleless mailbox and a
//!   registered keyword both back the same id, a keyword label outlives
//!   its last carrier, and writes refuse an id the account has no label
//!   for. A label's `color` round-trips through `labels.list`.
//! - Lists: `threads.list` and `messages.list` page by `nextPageToken`
//!   and evaluate `q` through [`super::search`]; Spam and Trash are
//!   listed only under `includeSpamTrash=true` or a query that opens
//!   them. `messages.get` serves `metadata` / `full` / `minimal` through
//!   the same `message_value` projection the thread surface uses, and
//!   `raw` replaces `payload` with a top-level base64url `raw` of the
//!   assembled RFC 822 bytes.
//! - History: `historyId` is the per-account change-log counter plus one.
//!   The handler walks the account's log and emits a record only for a
//!   transition that carries a change of a requested `historyTypes` type
//!   (a category, identity, calendar or contact transition moves the
//!   `historyId` and emits no record). Label deltas
//!   (`Fixture::email_label_changes`) are derived by `record_transition`
//!   from each email's label set at the previous and the current
//!   transition, so every protocol's write reports them, and they are
//!   always message-scoped, never thread-scoped. A step that deletes and
//!   re-adds one id is cut into records sharing the transition id, so a
//!   client draining adds before deletes still ends on the live
//!   replacement. An evicted `startHistoryId` answers 404 so the client
//!   resyncs; a malformed one is 400. Non-mail transitions share the
//!   account log's bounded ring (256 entries), but the log remembers the
//!   newest evicted transition that carried Gmail history, so only a
//!   cursor from before an evicted mail change is refused. The label
//!   delta is computed against `Observed::emails`, the ledger of each
//!   email's label set at the previous transition. A message's `historyId`
//!   is the counter of its last email or label change and survives
//!   eviction. Per-account Gmail history changes also gate Pub/Sub
//!   publication, so every notification's `history.list` finds a record.
//! - Mutations: every modify form (message, thread, `batchModify`) plans
//!   the whole request under one write guard (`plan_patch`) before
//!   committing, then commits one transition per changed message, so a
//!   refused thread or batch changes nothing and `history.list` stays one
//!   record per message. Single and thread modify answer 200 with the
//!   updated resource, `batchModify` / `batchDelete` an empty 204, and
//!   `DELETE /threads/{id}` is a permanent destroy. The patch rules
//!   (adds before removes, archive, refused containers) are on
//!   `plan_patch`'s rules documentation below.
//! - sendAs: `[[send_as]]` rows (the sending identities JMAP `Identity`
//!   projects) scoped to the bearer's account; PATCH is a sparse merge on
//!   `displayName` / `replyToAddress` / `signature` / `isDefault` /
//!   `treatAsAlias` (`isPrimary` is read-only and ignored on write;
//!   `isDefault: true` clears the other rows' flag). A change to a
//!   JMAP-visible field goes through `Fixture::mutate` with
//!   `identity_updated`, advancing the account state; Gmail-only flags
//!   record nothing.
//! - Push: `watch` / `stop` register and cancel a Cloud Pub/Sub watch in
//!   the shared `PushHub` (`crate::push`); the response expiration is a
//!   fixed far-future value so it stays byte-stable.

use crate::web::{
    Extension, IntoResponse, OriginalUri, Path, RawQuery, Response, Router, State, get,
};
use http::{HeaderMap, StatusCode};
use serde_json::{Map, Value, json};

use super::{AppState, error, ok_json};
use crate::fixture::{
    Address, Attachment, Email, Fixture, GmailCategory, GmailLabelColor, GmailUserLabel, Mailbox,
    MutationDiff, Role, ThreadId, has_system_keyword, set_system_keyword,
};

/// Resolve the request's bearer to the account it authorizes.
/// Falls back to the fixture's primary account when no bearer is
/// presented or the token is unknown - matches the v0 no-auth
/// baseline so single-account fixtures stay one-listener-friendly.
pub(super) fn bearer_account(state: &AppState, headers: &HeaderMap) -> String {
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
            crate::web::patch(patch_label).delete(delete_label),
        )
        .route("/gmail/v1/users/me/threads", get(list_threads))
        // Thread-target mutations. A client mutating a thread routes
        // here, and one mutating a single message goes to
        // `messages/{id}/modify`; the static `modify` segment sits
        // under the `{thread_id}` param, which matchit resolves before
        // the shorter route.
        .route(
            "/gmail/v1/users/me/threads/{thread_id}/modify",
            crate::web::post(modify_thread),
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
            crate::web::post(batch_modify),
        )
        .route(
            "/gmail/v1/users/me/messages/batchDelete",
            crate::web::post(batch_delete),
        )
        .route(
            "/gmail/v1/users/me/messages/send",
            crate::web::post(send_message),
        )
        .route(
            "/gmail/v1/users/me/messages/{message_id}/modify",
            crate::web::post(modify_message),
        )
        .route("/gmail/v1/users/me/messages/{message_id}", get(get_message))
        .route("/gmail/v1/users/me/history", get(history))
        .route("/gmail/v1/users/me/watch", crate::web::post(watch))
        .route("/gmail/v1/users/me/stop", crate::web::post(stop))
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
    body: Option<crate::web::Json<Value>>,
) -> Response {
    let account_id = bearer_account(&state, &headers);
    if let Some(r) = hook(&state, "watch", &account_id, &[], &[]) {
        return r;
    }
    let body = body.map_or(Value::Null, |crate::web::Json(v)| v);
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
    let exclude_labels = body
        .get("labelFilterBehavior")
        .or_else(|| body.get("labelFilterAction"))
        .and_then(Value::as_str)
        == Some("exclude");
    // Serialize registration and its baseline notification with fixture writes.
    let fixture = state.shared.fixture.write().expect("fixture lock poisoned");
    let history_id = fixture.gmail_history_id(&account_id);
    let account = fixture
        .account(&account_id)
        .unwrap_or_else(|| fixture.primary_account());
    state.shared.push.gmail_watch_register(
        crate::push::GmailWatch {
            account_id,
            topic_name,
            label_ids,
            exclude_labels,
        },
        &account.name,
        history_id,
    );
    ok_json(json!({
        "historyId": history_id.to_string(),
        "expiration": WATCH_EXPIRATION_MS,
    }))
}

/// `POST /gmail/v1/users/me/stop` (Gmail `users.stop`). Cancels the
/// bearer-resolved account's watch. Real Gmail returns 204 No Content.
async fn stop(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let account_id = bearer_account(&state, &headers);
    if let Some(r) = hook(&state, "stop", &account_id, &[], &[]) {
        return r;
    }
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
    for sys in system_labels() {
        labels.push(label_value(sys, sys, "system", &fixture, &account_id, None));
    }

    // User labels: one per wire id from the registry (roleless
    // mailboxes, then durable keyword labels). Echo the stored color.
    for l in fixture.gmail_user_labels(&account_id) {
        labels.push(user_label_value(&l, &fixture, &account_id));
    }

    ok_json(json!({"labels": labels}))
}

fn user_label_value(l: &GmailUserLabel, fixture: &Fixture, account_id: &str) -> Value {
    label_value(
        &format!("Label_{}", l.suffix),
        &l.name,
        "user",
        fixture,
        account_id,
        l.color.as_ref(),
    )
}

/// Consult the Lua hook for `command` with the request's resolved
/// `account_id` plus the given string and string-list fields on `req`.
/// Runs after bearer resolution and body decoding, before any semantic
/// check or mutation, so an override means the operation did nothing.
fn hook(
    state: &AppState,
    command: &str,
    account_id: &str,
    strs: &[(&str, &str)],
    lists: &[(&str, &[String])],
) -> Option<Response> {
    super::maybe_override(state, command, |s| {
        crate::lua::req_set_str(s, "account_id", account_id)?;
        for (k, v) in strs {
            crate::lua::req_set_str(s, k, v)?;
        }
        for (k, v) in lists {
            crate::lua::req_set_str_array(s, k, v.iter().map(String::as_str))?;
        }
        Ok(())
    })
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

pub(super) fn system_labels() -> impl Iterator<Item = &'static str> {
    SYSTEM_LABELS
        .iter()
        .copied()
        .chain(GmailCategory::ALL.map(GmailCategory::label_id))
}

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

/// A supplied color is either an explicit clear or a complete pair.
fn parse_label_color(
    color: &Value,
    drop_invalid: bool,
) -> Result<Option<GmailLabelColor>, &'static str> {
    if color.is_null() {
        return Ok(None);
    }
    let (Some(text), Some(bg)) = (
        color["textColor"].as_str(),
        color["backgroundColor"].as_str(),
    ) else {
        if drop_invalid {
            return Ok(None);
        }
        return Err("label color requires textColor and backgroundColor strings");
    };
    Ok(Some(GmailLabelColor {
        text_color: text.to_string(),
        background_color: bg.to_string(),
    }))
}

fn mailbox_label_location(
    fixture: &Fixture,
    account_id: &str,
    moving_id: Option<&str>,
    name: &str,
) -> (Option<String>, String) {
    let paths = crate::mailbox_tree::gmail_paths(fixture.mailboxes_for(account_id))
        .expect("live mailbox tree is valid");
    // Match the exact parent spelling so the submitted name round-trips.
    // A prefix without a backing label belongs to the new leaf itself.
    fixture
        .mailboxes_for(account_id)
        .filter(|m| m.role.is_none())
        .filter_map(|m| {
            let path = &paths[m.id.as_str()];
            let leaf = name.strip_prefix(path)?.strip_prefix('/')?;
            if leaf.is_empty()
                || moving_id.is_some_and(|id| {
                    crate::mailbox_tree::check_reparent(fixture, account_id, id, Some(&m.id))
                        .is_err()
                })
            {
                return None;
            }
            Some((path.len(), Some(m.id.clone()), leaf.to_string()))
        })
        .max_by_key(|(len, _, _)| *len)
        .map_or_else(
            || (None, name.to_string()),
            |(_, parent, leaf)| (parent, leaf),
        )
}

fn mailbox_label_error(reason: &str) -> Response {
    error(StatusCode::BAD_REQUEST, reason, "invalidArgument")
}

/// `POST /gmail/v1/users/me/labels` (`labels.create`). Creates a Gmail
/// user label, modelled as a roleless fixture `Mailbox` (the same
/// projection `list_labels` reads), so a follow-up `labels.list`
/// reflects it. The minted id collides with no mailbox ever issued and
/// no registered keyword label. An optional `color` is stored on the
/// label registry row and returned by `labels.list`. The accepted body
/// shape is `{ name, labelListVisibility, messageListVisibility, color? }`.
async fn create_label(
    State(state): State<AppState>,
    headers: HeaderMap,
    crate::web::Json(body): crate::web::Json<Value>,
) -> Response {
    let account_id = bearer_account(&state, &headers);
    if let Some(r) = hook(&state, "create_label", &account_id, &[], &[]) {
        return r;
    }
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
    let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
    let color = match parse_label_color(&body["color"], fix.quirks.gmail.drop_invalid_colors) {
        Ok(color) => color,
        Err(reason) => return mailbox_label_error(reason),
    };
    let (parent_id, leaf) = mailbox_label_location(&fix, &account_id, None, &name);
    let saved_seq = fix.synthetic_mailbox_seq;
    let mut new_id = fix.mint_mailbox_id();
    while fix
        .gmail_labels
        .contains_key(&(account_id.clone(), new_id.clone()))
    {
        new_id = fix.mint_mailbox_id();
    }
    let mut mailboxes = fix.mailboxes.clone();
    mailboxes.push(Mailbox {
        id: new_id.clone(),
        account_id: account_id.clone(),
        name: leaf,
        role: None,
        parent_id,
        sort_order: None,
        is_subscribed: true,
    });
    let diff = MutationDiff {
        mailbox_created: vec![new_id.clone()],
        ..Default::default()
    };
    if let Err(reason) = fix.check_mailbox_edit(&mailboxes, &diff) {
        fix.synthetic_mailbox_seq = saved_seq;
        return mailbox_label_error(&reason);
    }
    fix.mutate(|f| {
        f.mailboxes = mailboxes;
        if let Some(c) = &color {
            f.gmail_labels
                .entry((account_id.clone(), new_id.clone()))
                .or_default()
                .color = Some(c.clone());
        }
        diff
    });
    let id = format!("Label_{new_id}");
    ok_json(label_value(
        &id,
        &name,
        "user",
        &fix,
        &account_id,
        color.as_ref(),
    ))
}

/// `PATCH /gmail/v1/users/me/labels/{id}` (`labels.patch`). The id is
/// the `Label_<suffix>` form `labels.list` emits, for either backing.
/// Applies a name change and/or a color change: an absent `color` key
/// leaves the color untouched, an explicit `null` clears it, an object
/// recolors. A rename of a mailbox-backed label renames the mailbox (a
/// `mailbox_updated` transition, which IMAP and JMAP see) and clears any
/// dormant override; a rename of a keyword-only label sets the registry
/// name. Color and a keyword-label name are label metadata with no
/// change-log entry, as on real Gmail, where they reach no message's
/// history. 404 when the id is not a known user label.
async fn patch_label(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(label_id): Path<String>,
    crate::web::Json(body): crate::web::Json<Value>,
) -> Response {
    let account_id = bearer_account(&state, &headers);
    if let Some(r) = hook(
        &state,
        "patch_label",
        &account_id,
        &[("label_id", &label_id)],
        &[],
    ) {
        return r;
    }
    let not_found = || {
        error(
            StatusCode::NOT_FOUND,
            &format!("label {label_id:?} not found"),
            "notFound",
        )
    };
    let Some(suffix) = label_id.strip_prefix("Label_").map(str::to_string) else {
        return not_found();
    };
    let new_name = body.get("name").and_then(Value::as_str).map(str::to_string);
    let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
    let Some(label) = fix.gmail_user_label(&account_id, &suffix) else {
        drop(fix);
        return not_found();
    };
    // Validate before a rename can change the mailbox or keyword label.
    let color_update = match body
        .get("color")
        .map(|color| parse_label_color(color, fix.quirks.gmail.drop_invalid_colors))
        .transpose()
    {
        Ok(update) => update,
        Err(reason) => return mailbox_label_error(reason),
    };
    let key = (account_id.clone(), suffix.clone());
    if let Some(name) = new_name {
        if label.mailbox && name != label.name {
            let (parent, leaf) = mailbox_label_location(&fix, &account_id, Some(&suffix), &name);
            let mut mailboxes = fix.mailboxes.clone();
            let mailbox = mailboxes
                .iter_mut()
                .find(|m| m.id == suffix)
                .expect("mailbox backing resolved under the write guard");
            mailbox.name = leaf;
            mailbox.parent_id = parent;
            let diff = MutationDiff {
                mailbox_updated: vec![suffix.clone()],
                ..Default::default()
            };
            if let Err(reason) = fix.check_mailbox_edit(&mailboxes, &diff) {
                return mailbox_label_error(&reason);
            }
            fix.mutate(|f| {
                f.mailboxes = mailboxes;
                diff
            });
        }
        if label.mailbox {
            if let Some(row) = fix.gmail_labels.get_mut(&key) {
                row.name = None;
            }
        } else {
            fix.gmail_labels.entry(key.clone()).or_default().name = Some(name);
        }
    }
    if let Some(c) = color_update {
        fix.gmail_labels.entry(key).or_default().color = c;
    }
    match fix.gmail_user_label(&account_id, &suffix) {
        Some(l) => ok_json(user_label_value(&l, &fix, &account_id)),
        None => not_found(),
    }
}

/// `DELETE /gmail/v1/users/me/labels/{id}` (`labels.delete`). Real Gmail
/// deletes the label and removes it from every message and thread that
/// carries it; the messages themselves survive. So:
///
/// 1. Every carrier of the label, through either backing (roleless
///    mailbox membership or the raw keyword), has it stripped by the same
///    plan the modify verbs use - one `history.list` record per message,
///    with the exact `labelsRemoved` - and a message left in no mailbox
///    lands in All Mail (the account's `role = "archive"` mailbox). The
///    whole plan is judged before anything mutates: if any carrier would
///    be orphaned and the account declares no archive mailbox, the delete
///    is refused with the modify paths' fixture-gap 400 and the label,
///    its messages and its metadata are untouched (a v0 fixture-model
///    limitation, not Gmail behaviour: real Gmail never refuses).
/// 2. The keyword registration and the label's name and color are
///    dropped. Stored filter actions naming the label are left as
///    written, so a later write that registers the same suffix again
///    reactivates them (the id is a function of the suffix).
/// 3. When a roleless mailbox backs the label, its child labels (nested
///    by `parent_id`) survive, re-parented to the deleted label's
///    parent, and the mailbox goes
///    through `Fixture::destroy_mailbox_cascade` (now memberless), which
///    also revokes its ACL grants. A role-bearing mailbox is never a
///    label backing, so it is never touched.
///
/// Returns 204; 404 when the id is not a known user label.
async fn delete_label(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(label_id): Path<String>,
) -> Response {
    let account_id = bearer_account(&state, &headers);
    if let Some(r) = hook(
        &state,
        "delete_label",
        &account_id,
        &[("label_id", &label_id)],
        &[],
    ) {
        return r;
    }
    let not_found = || {
        error(
            StatusCode::NOT_FOUND,
            &format!("label {label_id:?} not found"),
            "notFound",
        )
    };
    let Some(suffix) = label_id.strip_prefix("Label_").map(str::to_string) else {
        return not_found();
    };
    let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
    let Some(label) = fix.gmail_user_label(&account_id, &suffix) else {
        drop(fix);
        return not_found();
    };
    let promotion = if label.mailbox {
        let parent = fix
            .mailbox_by_id(&suffix)
            .expect("mailbox backing resolved under the write guard")
            .parent_id
            .clone();
        let mut mailboxes = fix.mailboxes.clone();
        mailboxes.retain(|m| m.id != suffix);
        let children = promote_label_children(&mut mailboxes, &suffix, parent.as_deref());
        let diff = MutationDiff {
            mailbox_updated: children,
            mailbox_destroyed: vec![suffix.clone()],
            ..Default::default()
        };
        if let Err(reason) = fix.check_mailbox_edit(&mailboxes, &diff) {
            return mailbox_label_error(&reason);
        }
        Some(parent)
    } else {
        None
    };
    let carriers: Vec<String> = fix
        .emails_for(&account_id)
        .filter(|e| fix.gmail_label_ids(e).contains(&label_id))
        .map(|e| e.id.clone())
        .collect();
    let plans = match plan_patch(
        &fix,
        &account_id,
        &carriers,
        &[],
        std::slice::from_ref(&label_id),
    ) {
        Ok(plans) => plans,
        Err(outcome) => {
            drop(fix);
            return modify_error(&outcome);
        }
    };
    commit_plans(&mut fix, plans);
    fix.gmail_labels
        .remove(&(account_id.clone(), suffix.clone()));
    if let Some(parent) = promotion {
        fix.mutate(|f| {
            let mut diff = MutationDiff {
                mailbox_updated: promote_label_children(
                    &mut f.mailboxes,
                    &suffix,
                    parent.as_deref(),
                ),
                ..Default::default()
            };
            f.destroy_mailbox_cascade(
                &suffix,
                crate::fixture::MemberPolicy::UnlinkDestroyOrphans,
                &mut diff,
            );
            diff
        });
    }
    drop(fix);
    StatusCode::NO_CONTENT.into_response()
}

fn promote_label_children(
    mailboxes: &mut [Mailbox],
    removed: &str,
    parent: Option<&str>,
) -> Vec<String> {
    mailboxes
        .iter_mut()
        .filter(|m| m.parent_id.as_deref() == Some(removed))
        .map(|m| {
            m.parent_id = parent.map(str::to_string);
            m.id.clone()
        })
        .collect()
}

fn label_counts(fixture: &Fixture, label_id: &str, account_id: &str) -> (u64, u64, u64, u64) {
    let in_label: Vec<&Email> = fixture
        .emails_for(account_id)
        .filter(|e| email_carries_label(e, fixture, label_id))
        .collect();
    let total = in_label.len() as u64;
    let unread = in_label
        .iter()
        .filter(|e| !has_system_keyword(&e.keywords, "$seen"))
        .count() as u64;

    let mut threads: Vec<&str> = in_label.iter().map(|e| e.thread_id.as_str()).collect();
    threads.sort_unstable();
    threads.dedup();
    let thread_total = threads.len() as u64;

    let mut unread_threads: Vec<&str> = in_label
        .iter()
        .filter(|e| !has_system_keyword(&e.keywords, "$seen"))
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
/// `docs/protocols/gmail.md`.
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

    let search = match parse_search(&q) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let fixture = state.fixture();
    let history_id = fixture.gmail_history_id(&account_id).to_string();
    let base = list_base(&fixture, &account_id, &q, search);
    let mut threads = thread_summaries(&base.messages);
    if base.search.is_some() || !q.label_ids.is_empty() {
        // A thread is listed when one of its base messages matches the
        // whole query; its summary (snippet, sort key) stays that of
        // all its base messages.
        let hits: std::collections::BTreeSet<&str> = base
            .messages
            .iter()
            .filter(|e| matches_list_selection(&fixture, &q, base.search.as_ref(), e))
            .map(|e| e.thread_id.as_str())
            .collect();
        threads.retain(|t| hits.contains(t.id.as_str()));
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

/// The messages a list request selects from, before `q`: the account's
/// inventory, less every Spam / Trash message the request does not open
/// (`includeSpamTrash=true` opens both; otherwise only what the query
/// itself opens, see [`super::search::Query::scope`]). Applied before
/// counting and paging on both list routes, and the thread list builds
/// its summaries from it, so a hidden Trash message neither supplies a
/// snippet nor moves its thread up the page.
struct ListBase<'a> {
    messages: Vec<&'a Email>,
    search: Option<super::search::Query>,
}

fn list_base<'a>(
    fixture: &'a Fixture,
    account_id: &'a str,
    q: &GmailQuery,
    search: Option<super::search::Query>,
) -> ListBase<'a> {
    let search = search.map(|s| s.bind(fixture, account_id));
    let scope = if q.include_spam_trash.as_deref() == Some("true") {
        super::search::SpamTrashScope::ALL
    } else {
        search
            .as_ref()
            .map(super::search::Query::scope)
            .unwrap_or_default()
    };
    let inventory = fixture.inventory_emails_for(account_id);
    if scope == super::search::SpamTrashScope::ALL {
        return ListBase {
            messages: inventory.collect(),
            search,
        };
    }
    // `SPAM` / `TRASH` project from membership in a junk / trash role
    // mailbox, so the closed mailboxes are resolved once per request.
    let closed: std::collections::HashSet<&str> = fixture
        .mailboxes
        .iter()
        .filter(|m| {
            (m.role == Some(Role::Junk) && !scope.spam)
                || (m.role == Some(Role::Trash) && !scope.trash)
        })
        .map(|m| m.id.as_str())
        .collect();
    let messages = inventory
        .filter(|e| !e.mailbox_ids.iter().any(|m| closed.contains(m.as_str())))
        .collect();
    ListBase { messages, search }
}

fn matches_list_selection(
    fixture: &Fixture,
    q: &GmailQuery,
    search: Option<&super::search::Query>,
    email: &Email,
) -> bool {
    let labels_match = fixture.quirks.gmail.ignore_label_ids || q.label_ids.is_empty() || {
        let labels = fixture.gmail_label_ids(email);
        q.label_ids.iter().all(|id| labels.contains(id))
    };
    labels_match && search.is_none_or(|search| search.matches(fixture, email))
}

fn thread_summaries(messages: &[&Email]) -> Vec<ThreadSummary> {
    let mut by_thread: std::collections::BTreeMap<String, Vec<&Email>> = Default::default();
    for e in messages {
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

/// The message's `sizeEstimate`, which `q` `larger:` / `smaller:`
/// compare against too.
pub(super) fn size_estimate(e: &Email) -> u64 {
    match e.raw_bytes.as_deref() {
        Some(raw) => raw.len() as u64,
        None => {
            (e.body.text.as_deref().map_or(0, str::len)
                + e.body.html.as_deref().map_or(0, str::len)) as u64
        }
    }
}

pub(super) fn message_value(e: &Email, fixture: &Fixture) -> Value {
    let labels = label_ids_for(e, fixture);
    project_message(e, &labels, fixture.gmail_message_history_id(e))
}

fn project_message(e: &Email, labels: &[String], history_id: u64) -> Value {
    let payload = build_payload(e);
    let body_size = size_estimate(e);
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
// The Google client is message-centric: it backfills via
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

    let search = match parse_search(&q) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let fixture = state.fixture();
    let base = list_base(&fixture, &account_id, &q, search);
    let ListBase {
        mut messages,
        search,
    } = base;
    messages.retain(|e| matches_list_selection(&fixture, &q, search.as_ref(), e));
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

    ok_json(message_for_format(e, &fixture, q.format.as_deref()))
}

pub(super) fn message_for_format(e: &Email, fixture: &Fixture, format: Option<&str>) -> Value {
    let mut message = message_value(e, fixture);
    if format == Some("raw")
        && let Some(obj) = message.as_object_mut()
    {
        obj.remove("payload");
        let bytes = crate::imap::assembled_rfc822(e);
        obj.insert("raw".to_string(), Value::String(base64url_no_pad(&bytes)));
    }
    message
}

// ── History ─────────────────────────────────────────────────────────

async fn history(
    State(state): State<AppState>,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
    Extension(epoch): Extension<crate::announce::RequestEpoch>,
    OriginalUri(uri): OriginalUri,
) -> Response {
    if let Some(r) = super::maybe_override(&state, "history", |_s| Ok(())) {
        return r;
    }
    let q = parse_query(raw.as_deref());
    // `startHistoryId` is the history cursor. Absent (or 0) means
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
    let account_id =
        crate::oauth::account_from_bearer(&fixture, &state.shared.token_store, &headers);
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
            let records: Vec<_> = records.into_iter().filter_map(|r| types.keep(r)).collect();
            let history: Vec<_> = records.iter().map(history_record_json).collect();
            let response = ok_json(json!({
                "history": history,
                "historyId": history_id.to_string(),
            }));
            if epoch.0 == fixture.reset_epoch {
                state.shared.announce_barriers.history_served(
                    epoch.0,
                    &format!("GET {}", uri.path()),
                    &account_id,
                    &records,
                );
            }
            response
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
// `batchModify` applies `addLabelIds` and `removeLabelIds` to `ids`.
// Each label list can be empty, including in successive chunks of a
// larger patch. `batchDelete` takes `ids` alone. Both batch handlers
// return an empty HTTP 204. The client buffers the HTTP response and
// uses only its status to judge success. Single-message and thread
// modify return HTTP 200 with the updated Message or Thread.
//
// These writes use the same change log as `history.list`. Label writes
// map Gmail ids back to fixture keywords and mailbox memberships,
// reversing the `Fixture::gmail_label_ids` read projection.

pub(super) fn parse_thread_id(body: &Value) -> Result<Option<ThreadId>, &'static str> {
    body.get("threadId")
        .map(|value| {
            let id = value
                .as_str()
                .ok_or("threadId must be a non-empty string")?;
            ThreadId::new(id.to_string())
        })
        .transpose()
}

// ── messages.send ───────────────────────────────────────────────────
//
// The Google client's send POSTs
// `{ raw: <base64url RFC822>, threadId? }`. Real Gmail decodes the
// octets, delivers the message, and files the sent copy under the SENT
// label. v0 decodes the raw, projects it into a fixture `Email`, lands
// it in the account's Sent-role mailbox (so `Fixture::gmail_label_ids`
// surfaces the `SENT` label), and records an `email_created` transition
// so a follow-up `history.list` (messagesAdded) and `messages` /
// `threads` listing reflect it. Returns the projected message.
async fn send_message(
    State(state): State<AppState>,
    headers: HeaderMap,
    crate::web::Json(body): crate::web::Json<Value>,
) -> Response {
    let account_id = bearer_account(&state, &headers);
    let thread_hint = body
        .get("threadId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if let Some(r) = hook(
        &state,
        "send_message",
        &account_id,
        &[("thread_id", &thread_hint)],
        &[],
    ) {
        return r;
    }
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
    let thread_id = match parse_thread_id(&body) {
        Ok(thread_id) => thread_id,
        Err(message) => return error(StatusCode::BAD_REQUEST, message, "invalidArgument"),
    };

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
        Some(e) => (StatusCode::OK, crate::web::Json(message_value(e, &fixture))).into_response(),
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
    thread_id: Option<ThreadId>,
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

/// `POST /gmail/v1/users/me/messages/{id}/modify`.
async fn modify_message(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(message_id): Path<String>,
    crate::web::Json(body): crate::web::Json<Value>,
) -> Response {
    let account_id = bearer_account(&state, &headers);
    let (add, remove) = match label_patch(&body) {
        Ok(p) => p,
        Err(r) => return r,
    };
    if let Some(r) = hook(
        &state,
        "modify_message",
        &account_id,
        &[("message_id", &message_id)],
        &[("add_label_ids", &add), ("remove_label_ids", &remove)],
    ) {
        return r;
    }
    if let Err(r) = check_modify_label_limits(&add, &remove) {
        return r;
    }
    // Target, plan, commit and response under one write guard, so no
    // concurrent step can land between them.
    let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
    if !fix.emails_for(&account_id).any(|e| e.id == message_id) {
        drop(fix);
        return error(
            StatusCode::NOT_FOUND,
            &format!("message {message_id:?} not found"),
            "notFound",
        );
    }
    match plan_patch(
        &fix,
        &account_id,
        std::slice::from_ref(&message_id),
        &add,
        &remove,
    ) {
        Ok(plans) => commit_plans(&mut fix, plans),
        Err(outcome) => {
            drop(fix);
            return modify_error(&outcome);
        }
    }
    let e = fix
        .emails_for(&account_id)
        .find(|e| e.id == message_id)
        .expect("a label patch never destroys its message");
    ok_json(message_value(e, &fix))
}

/// Ids of every message in `thread_id` owned by `account_id`, oldest
/// first. Empty when the thread does not exist in the account, which
/// the thread-scoped handlers turn into a 404 rather than a silent
/// no-op success (a consumer that mutated a thread it cannot see has
/// a real problem, and Gmail says `notFound` too). Called under the
/// write guard the mutation then takes effect under.
fn thread_message_ids(fix: &Fixture, account_id: &str, thread_id: &str) -> Vec<String> {
    let mut messages: Vec<&Email> = fix
        .emails_for(account_id)
        .filter(|e| e.thread_id == thread_id)
        .collect();
    messages.sort_by_key(|e| e.received_at);
    messages.iter().map(|e| e.id.clone()).collect()
}

/// `POST /gmail/v1/users/me/threads/{id}/modify`.
///
/// The thread half of the mutation surface. It is deliberately the
/// same per-message plan and commit that `messages/{id}/modify` uses,
/// looped over the whole thread, rather than a thread-level shortcut:
/// real Gmail records one history entry per message, and the whole
/// point of a multi-message-thread gate is telling "one message
/// changed" apart from "every message in the thread changed". A
/// thread-level record would make the two indistinguishable in
/// `history.list`.
///
/// Returns the updated thread (`{ id, messages }`).
async fn modify_thread(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(thread_id): Path<String>,
    crate::web::Json(body): crate::web::Json<Value>,
) -> Response {
    let account_id = bearer_account(&state, &headers);
    let (add, remove) = match label_patch(&body) {
        Ok(p) => p,
        Err(r) => return r,
    };
    if let Some(r) = hook(
        &state,
        "modify_thread",
        &account_id,
        &[("thread_id", &thread_id)],
        &[("add_label_ids", &add), ("remove_label_ids", &remove)],
    ) {
        return r;
    }
    if let Err(r) = check_modify_label_limits(&add, &remove) {
        return r;
    }
    let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
    let ids = thread_message_ids(&fix, &account_id, &thread_id);
    if ids.is_empty() {
        drop(fix);
        return error(
            StatusCode::NOT_FOUND,
            &format!("thread {thread_id:?} not found"),
            "notFound",
        );
    }
    match plan_patch(&fix, &account_id, &ids, &add, &remove) {
        Ok(plans) => commit_plans(&mut fix, plans),
        Err(outcome) => {
            drop(fix);
            return modify_error(&outcome);
        }
    }
    let fixture = &*fix;
    let mut messages: Vec<&Email> = fixture
        .emails_for(&account_id)
        .filter(|e| e.thread_id == thread_id)
        .collect();
    messages.sort_by_key(|e| e.received_at);
    let messages_json: Vec<Value> = messages.iter().map(|e| message_value(e, fixture)).collect();
    ok_json(json!({
        "id": thread_id,
        "historyId": fixture.gmail_history_id(&account_id).to_string(),
        "messages": messages_json,
    }))
}

/// `DELETE /gmail/v1/users/me/threads/{id}`. Permanently destroys every
/// message in the thread and returns 204 No Content.
async fn delete_thread(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(thread_id): Path<String>,
) -> Response {
    let account_id = bearer_account(&state, &headers);
    if let Some(r) = hook(
        &state,
        "delete_thread",
        &account_id,
        &[("thread_id", &thread_id)],
        &[],
    ) {
        return r;
    }
    let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
    let ids = thread_message_ids(&fix, &account_id, &thread_id);
    if ids.is_empty() {
        drop(fix);
        return error(
            StatusCode::NOT_FOUND,
            &format!("thread {thread_id:?} not found"),
            "notFound",
        );
    }
    for id in &ids {
        delete_one(&mut fix, &account_id, id);
    }
    drop(fix);
    StatusCode::NO_CONTENT.into_response()
}

/// `POST /gmail/v1/users/me/messages/batchModify`. Same label patch
/// applied to every id; 204 No Content on success.
async fn batch_modify(
    State(state): State<AppState>,
    headers: HeaderMap,
    crate::web::Json(body): crate::web::Json<Value>,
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
    if let Some(r) = hook(
        &state,
        "batch_modify",
        &account_id,
        &[],
        &[
            ("ids", &ids),
            ("add_label_ids", &add),
            ("remove_label_ids", &remove),
        ],
    ) {
        return r;
    }
    if let Err(r) = check_modify_list_limit("ids", ids.len(), 1000) {
        return r;
    }
    let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
    match plan_patch(&fix, &account_id, &ids, &add, &remove) {
        Ok(plans) => commit_plans(&mut fix, plans),
        Err(outcome) => {
            drop(fix);
            return modify_error(&outcome);
        }
    }
    drop(fix);
    StatusCode::NO_CONTENT.into_response()
}

/// One message's final label backing under a label patch.
#[derive(Debug)]
struct PlannedPatch {
    account_id: String,
    message_id: String,
    mailboxes: Vec<String>,
    keywords: Vec<String>,
    category: Option<GmailCategory>,
    shared_changed: bool,
}

/// Plan one label patch over every id, judging the WHOLE request before
/// anything mutates: either every target's final state is representable
/// or the request is refused untouched.
///
/// Validate the shared label operands, then resolve every target in the
/// account before checking per-message placement. A missing batch member
/// refuses the whole request with 404.
/// An invalid label or a fixture that cannot represent the patch is a 400.
///
/// A message whose final sets equal its current ones is left out of the
/// plan: a no-op records no transition. Duplicate ids are planned once.
fn plan_patch(
    fix: &Fixture,
    account_id: &str,
    ids: &[String],
    add: &[String],
    remove: &[String],
) -> Result<Vec<PlannedPatch>, ModifyOutcome> {
    if let Some(gap) = check_containers(fix, account_id, add, remove) {
        return Err(gap);
    }
    let archive = fix
        .mailboxes_for(account_id)
        .find(|m| m.role == Some(Role::Archive))
        .map(|m| m.id.clone());
    let mut seen = std::collections::HashSet::new();
    let mut targets = Vec::new();
    for id in ids {
        if !seen.insert(id.as_str()) {
            continue;
        }
        let email = fix
            .emails_for(account_id)
            .find(|email| &email.id == id)
            .ok_or_else(|| ModifyOutcome::MissingMessage(id.clone()))?;
        targets.push(email);
    }

    let mut plans = Vec::new();
    for e in targets {
        let mut mailboxes = e.mailbox_ids.clone();
        let mut keywords = e.keywords.clone();
        for label in add {
            apply_gmail_label(fix, account_id, &mut mailboxes, &mut keywords, label, true);
        }
        for label in remove {
            apply_gmail_label(fix, account_id, &mut mailboxes, &mut keywords, label, false);
        }
        if mailboxes.is_empty() {
            match &archive {
                Some(mb) => mailboxes.push(mb.clone()),
                None => return Err(ModifyOutcome::NoArchiveMailbox),
            }
        }
        // The unit of comparison is the final SET: `add UNREAD` +
        // `remove UNREAD` reorders the keyword list without changing it.
        let same = |a: &[String], b: &[String]| {
            a.iter().collect::<std::collections::BTreeSet<_>>()
                == b.iter().collect::<std::collections::BTreeSet<_>>()
        };
        // The last category add wins, then removing that category clears it.
        let category = add
            .iter()
            .rev()
            .find_map(|label| GmailCategory::from_label_id(label))
            .or(e.gmail_category)
            .filter(|category| !remove.iter().any(|label| label == category.label_id()));
        let shared_changed = !same(&mailboxes, &e.mailbox_ids) || !same(&keywords, &e.keywords);
        if !shared_changed && category == e.gmail_category {
            continue;
        }
        plans.push(PlannedPatch {
            account_id: account_id.to_string(),
            message_id: e.id.clone(),
            mailboxes,
            keywords,
            category,
            shared_changed,
        });
    }
    Ok(plans)
}

/// Commit planned patches, one `Fixture::mutate` per message, so
/// `history.list` gets one record per MESSAGE, which is what real Gmail
/// emits and what makes a bulk patch distinguishable from a thread-level
/// one in a delta. The caller holds the write guard the plan was made
/// under, so the plan is still exact.
fn commit_plans(fix: &mut Fixture, plans: Vec<PlannedPatch>) {
    for p in plans {
        let _ = fix.mutate(move |f| {
            let Some(idx) = f
                .emails
                .iter()
                .position(|e| e.account_id == p.account_id && e.id == p.message_id)
            else {
                return MutationDiff::default();
            };
            f.emails[idx].gmail_category = p.category;
            if !p.shared_changed {
                return MutationDiff {
                    gmail_category_updated: vec![p.message_id],
                    ..Default::default()
                };
            }
            let old = std::mem::replace(&mut f.emails[idx].mailbox_ids, p.mailboxes.clone());
            f.emails[idx].keywords = p.keywords;
            f.sync_mailbox_uids(&p.message_id, &old, &p.mailboxes);
            // `record_transition` derives the `history.list` label delta.
            MutationDiff {
                email_updated: vec![p.message_id],
                ..Default::default()
            }
        });
    }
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
/// structure (the client never sends them for that
/// reason). The five catalogued category ids are writable.
///
/// A `Label_<x>` id must name an existing user label of the account
/// ([`Fixture::gmail_user_label`]): a live roleless mailbox `<x>`, or a
/// registered keyword label, which stays registered after its last
/// carrier goes away, as a real Gmail label does. So a misspelt user
/// label suffix (`Label_wrok`) is refused like a misspelt system id; a
/// new label is made with `labels.create`. A `$`-prefixed keyword is
/// never registered: those are the internal flag keywords (`$seen`,
/// `$draft`, ...) that already project as `UNREAD` / `DRAFT`. A fixture
/// mailbox whose id starts with `$` (which the loader permits and
/// `labels.list` advertises) is still a label, and writing it toggles
/// only the membership.
pub(super) fn writable_label(fix: &Fixture, account_id: &str, label: &str) -> bool {
    if GmailCategory::from_label_id(label).is_some() {
        return true;
    }
    match label {
        "INBOX" | "TRASH" | "SPAM" | "UNREAD" | "STARRED" | "IMPORTANT" => true,
        other => other
            .strip_prefix("Label_")
            .is_some_and(|suffix| fix.gmail_user_label(account_id, suffix).is_some()),
    }
}

/// `POST /gmail/v1/users/me/messages/batchDelete`. Permanently
/// destroys every listed id found in the account. Missing ids are already
/// absent, so they need no deletion and the request still returns 204.
async fn batch_delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    crate::web::Json(body): crate::web::Json<Value>,
) -> Response {
    let account_id = bearer_account(&state, &headers);
    let ids = match label_list(&body, "ids") {
        Ok(ids) => ids,
        Err(r) => return r,
    };
    if let Some(r) = hook(&state, "batch_delete", &account_id, &[], &[("ids", &ids)]) {
        return r;
    }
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

fn check_modify_label_limits(add: &[String], remove: &[String]) -> Result<(), Response> {
    check_modify_list_limit("addLabelIds", add.len(), 100)?;
    check_modify_list_limit("removeLabelIds", remove.len(), 100)
}

// Apply the endpoint's cap to the original array, before target lookup
// or the planner's deduplication. The planner also handles internal targets
// such as thread members and the carriers of a deleted label.
fn check_modify_list_limit(key: &str, count: usize, limit: usize) -> Result<(), Response> {
    if count > limit {
        return Err(error(
            StatusCode::BAD_REQUEST,
            &format!("{key} allows at most {limit} entries"),
            "invalidArgument",
        ));
    }
    Ok(())
}

/// Render the planner's request-level error in Gmail's envelope.
fn modify_error(outcome: &ModifyOutcome) -> Response {
    let message = match outcome {
        ModifyOutcome::MissingMessage(id) => {
            return error(
                StatusCode::NOT_FOUND,
                &format!("message {id:?} not found"),
                "notFound",
            );
        }
        ModifyOutcome::NoArchiveMailbox => "label patch would leave the message in no mailbox, \
             and the account declares no `role = \"archive\"` mailbox to model Gmail All Mail; \
             add one to the fixture"
            .to_string(),
        ModifyOutcome::UnknownContainer(label) => format!(
            "addLabelIds names the system container {label:?}, but the account declares no \
             mailbox with the matching role; add one to the fixture"
        ),
        ModifyOutcome::InvalidLabel(label) => format!("Invalid label: {label}"),
    };
    error(StatusCode::BAD_REQUEST, &message, "invalidArgument")
}

/// Why [`plan_patch`] refused a whole label patch.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ModifyOutcome {
    /// A target id has no live message in the account.
    MissingMessage(String),
    /// The patch would have left a message in no mailbox at all and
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
/// would silently accept a write without changing membership.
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

/// The label-patch rules [`plan_patch`] applies to each message.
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
///
/// ## User labels: one id, two backings
///
/// `Label_<x>` projects from a roleless mailbox `<x>` and from the raw
/// keyword `<x>` alike. Adding it is a no-op when the message already
/// projects it through either backing (so a Gmail no-op never files a
/// message into an IMAP / JMAP mailbox); otherwise it uses the mailbox
/// when one exists, else the keyword. Removing it clears BOTH backings,
/// so the label really leaves the message. A `$` suffix never touches a
/// keyword: a roleless mailbox `$seen` toggles only its membership.
fn apply_gmail_label(
    fix: &Fixture,
    account_id: &str,
    mailboxes: &mut Vec<String>,
    keywords: &mut Vec<String>,
    label: &str,
    add: bool,
) {
    let container = match label {
        // `UNREAD` present == NOT `$seen`, so adding UNREAD clears
        // `$seen` and removing UNREAD sets it.
        "UNREAD" => return set_system_keyword(keywords, "$seen", !add),
        "STARRED" => return set_system_keyword(keywords, "$flagged", add),
        "INBOX" => Role::Inbox,
        "TRASH" => Role::Trash,
        "SPAM" => Role::Junk,
        "IMPORTANT" => Role::Important,
        other => {
            // Every id reaching here passed [`check_containers`], so the
            // non-`Label_` fall-through is structural.
            let Some(suffix) = other.strip_prefix("Label_") else {
                return;
            };
            let mailbox = fix
                .mailboxes_for(account_id)
                .any(|m| m.id == suffix && m.role.is_none());
            let keyword = crate::fixture::gmail_keyword_label(suffix);
            if add {
                let projected = (mailbox && mailboxes.iter().any(|m| m == suffix))
                    || (keyword && keywords.iter().any(|k| k == suffix));
                if projected {
                    return;
                }
                if mailbox {
                    mailboxes.push(suffix.to_string());
                } else if keyword {
                    keywords.push(suffix.to_string());
                }
            } else {
                if mailbox {
                    mailboxes.retain(|m| m != suffix);
                }
                if keyword {
                    keywords.retain(|k| k != suffix);
                }
            }
            return;
        }
    };
    let role_of = |id: &str| {
        fix.mailboxes
            .iter()
            .find(|m| m.id == id)
            .and_then(|m| m.role)
    };
    if !add {
        mailboxes.retain(|m| role_of(m) != Some(container));
    } else if !mailboxes.iter().any(|m| role_of(m) == Some(container))
        && let Some(mb) = container_mailbox(fix, account_id, label)
    {
        mailboxes.push(mb);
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
    // Exact spelling, deliberately not mailbox equality: the spelling is
    // the resource key the loader keeps unique, rows spelling one mailbox
    // differently are distinct resources, and a client must send back the
    // `sendAsEmail` the list gave it (the client stores it verbatim as the
    // identity id), so a mangled spelling is a 404 rather than a hit.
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
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    Path(send_as_email): Path<String>,
    crate::connection_id::OptConnId(connection_id): crate::connection_id::OptConnId,
    body: crate::web::Bytes,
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
        format!("PATCH {}", uri.path()),
        detail,
        connection_id,
    );
    let mut fixture = state.shared.fixture.write().expect("fixture lock poisoned");
    // Exact spelling, for the reason `get_send_as` gives.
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
    /// `includeSpamTrash` on the list routes, kept raw for validation.
    include_spam_trash: Option<String>,
    /// Repeated label IDs required on a matching message.
    label_ids: Vec<String>,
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
            "labelIds" => out.label_ids.push(v),
            "maxResults" => out.max_results = v.parse().ok(),
            "pageToken" => out.page_token = Some(v),
            "format" => out.format = Some(v),
            "startHistoryId" => out.start_history_id = Some(v),
            "historyTypes" => out.history_types.push(v),
            "includeSpamTrash" => out.include_spam_trash = Some(v),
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

/// The list routes' selection parameters: `q` parsed and validated in
/// full before any message is read (`src/gmail/search.rs`; an
/// unmodelled piece is 400 `invalidQuery` naming it), and
/// `includeSpamTrash` checked as a boolean. `true` (the client sends it on
/// every list) lists Spam and Trash; `false` and omission leave them out
/// unless the query opens them ([`list_base`]).
fn parse_search(q: &GmailQuery) -> Result<Option<super::search::Query>, Response> {
    if let Some(v) = q.include_spam_trash.as_deref()
        && v != "true"
        && v != "false"
    {
        return Err(error(
            StatusCode::BAD_REQUEST,
            &format!("includeSpamTrash must be true or false (got {v:?})"),
            "invalidArgument",
        ));
    }
    let Some(raw) = q.q.as_deref() else {
        return Ok(None);
    };
    super::search::Query::parse(raw).map(Some).map_err(|msg| {
        error(
            StatusCode::BAD_REQUEST,
            &format!("{msg} (q = {raw:?})"),
            "invalidQuery",
        )
    })
}

fn encode_token(offset: usize) -> String {
    format!("t.{offset}")
}

fn decode_token(t: &str) -> Option<u32> {
    t.strip_prefix("t.")?.parse().ok()
}

pub use crate::b64::{decode_raw_mail as decode_base64url_no_pad, encode_url as base64url_no_pad};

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
    fn parse_query_extracts_q_and_max_results() {
        let q = parse_query(Some("q=after%3A2026%2F1%2F1&maxResults=50"));
        assert_eq!(q.q.as_deref(), Some("after:2026/1/1"));
        assert_eq!(q.max_results, Some(50));
    }
}
