//! Account-scoped Gmail settings: `settings/filters` (list, create,
//! delete) and `settings/vacation` (get, put), plus `GmailState`, the
//! per-account store (`Fixture::account_logs.gmail`) that also holds the
//! draft handles `drafts.rs` uses. Fixture reset rewinds it with the rest
//! of the baseline.
//!
//! These model persistence only: a stored filter is never applied to
//! delivery and vacation never auto-replies, and no write touches mail
//! history. Filter ids are `mock-filter-<n>` from a per-account counter.
//! Create validates strictly and answers 400 `invalidArgument` for
//! anything else: the body holds only `criteria` and `action` objects;
//! criteria keys are `from` / `to` / `subject` / `query` / `negatedQuery`
//! (strings, with query text stored verbatim), `hasAttachment` /
//! `excludeChats` (booleans) and `size` with
//! `sizeComparison` (`smaller` or `larger`) together; action keys are
//! `addLabelIds` / `removeLabelIds` (each id writable under
//! `mail::writable_label`) and `forward`. A stored action naming a later
//! deleted label is left as written. Vacation accepts the Gmail boolean,
//! string and numeric-string (`startTime` / `endTime`) fields and nothing
//! else, and reads `{"enableAutoReply": false}` until written.

use std::collections::BTreeMap;

use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};

use super::{AppState, error, mail, maybe_override, ok_json};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct GmailState {
    pub(super) drafts: BTreeMap<String, String>,
    filters: BTreeMap<String, Value>,
    next_filter: u64,
    vacation: Option<Value>,
}

impl GmailState {
    pub(crate) fn retire_draft_message(&mut self, message_id: &str) {
        self.drafts.retain(|_, current| current != message_id);
    }

    /// Point every draft handle at `old` to `new`: the message under the
    /// handle was replaced (a Graph content edit), not deleted.
    pub(crate) fn repoint_draft_message(&mut self, old: &str, new: &str) {
        for current in self.drafts.values_mut() {
            if current == old {
                *current = new.to_string();
            }
        }
    }
}

pub(super) async fn list_filters(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(response) = maybe_override(&state, "list_filters", |_| Ok(())) {
        return response;
    }
    let account = mail::bearer_account(&state, &headers);
    let fix = state.fixture();
    let filters: Vec<_> = fix
        .account_logs
        .gmail
        .get(&account)
        .into_iter()
        .flat_map(|settings| settings.filters.values())
        .collect();
    ok_json(json!({"filter": filters}))
}

pub(super) async fn create_filter(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let account = mail::bearer_account(&state, &headers);
    if let Some(response) = maybe_override(&state, "create_filter", |s| {
        crate::lua::req_set_str(s, "account_id", &account)
    }) {
        return response;
    }
    if !body.as_object().is_some_and(|fields| {
        fields
            .keys()
            .all(|key| matches!(key.as_str(), "criteria" | "action"))
    }) {
        return invalid("unsupported filter fields");
    }
    let Some(criteria) = body.get("criteria").and_then(Value::as_object) else {
        return invalid("filter requires a criteria object");
    };
    let Some(action) = body.get("action").and_then(Value::as_object) else {
        return invalid("filter requires an action object");
    };
    if !criteria.iter().all(|(key, value)| match key.as_str() {
        "from" | "to" | "subject" | "query" | "negatedQuery" => value.is_string(),
        "hasAttachment" | "excludeChats" => value.is_boolean(),
        "size" => value.is_u64(),
        "sizeComparison" => matches!(value.as_str(), Some("smaller" | "larger")),
        _ => false,
    }) || criteria.contains_key("size") != criteria.contains_key("sizeComparison")
    {
        return invalid("invalid filter criteria");
    }
    let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
    if !action.iter().all(|(key, value)| match key.as_str() {
        "addLabelIds" | "removeLabelIds" => value.as_array().is_some_and(|labels| {
            labels.iter().all(|label| {
                label
                    .as_str()
                    .is_some_and(|label| mail::writable_label(&fix, &account, label))
            })
        }),
        "forward" => value.is_string(),
        _ => false,
    }) {
        return invalid("invalid filter action");
    }
    let settings = fix.account_logs.gmail.entry(account).or_default();
    settings.next_filter += 1;
    let id = format!("mock-filter-{}", settings.next_filter);
    let filter = json!({"id": id, "criteria": criteria, "action": action});
    settings.filters.insert(id, filter.clone());
    ok_json(filter)
}

pub(super) async fn delete_filter(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let account = mail::bearer_account(&state, &headers);
    if let Some(response) = maybe_override(&state, "delete_filter", |s| {
        crate::lua::req_set_str(s, "account_id", &account)?;
        crate::lua::req_set_str(s, "filter_id", &id)
    }) {
        return response;
    }
    let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
    if fix
        .account_logs
        .gmail
        .get_mut(&account)
        .and_then(|settings| settings.filters.remove(&id))
        .is_some()
    {
        StatusCode::NO_CONTENT.into_response()
    } else {
        error(StatusCode::NOT_FOUND, "filter not found", "notFound")
    }
}

pub(super) async fn get_vacation(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(response) = maybe_override(&state, "get_vacation", |_| Ok(())) {
        return response;
    }
    let account = mail::bearer_account(&state, &headers);
    ok_json(
        state
            .fixture()
            .account_logs
            .gmail
            .get(&account)
            .and_then(|settings| settings.vacation.clone())
            .unwrap_or_else(|| json!({"enableAutoReply": false})),
    )
}

pub(super) async fn update_vacation(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let account = mail::bearer_account(&state, &headers);
    if let Some(response) = maybe_override(&state, "update_vacation", |s| {
        crate::lua::req_set_str(s, "account_id", &account)
    }) {
        return response;
    }
    if !body.as_object().is_some_and(|settings| {
        settings.iter().all(|(key, value)| match key.as_str() {
            "enableAutoReply" | "restrictToContacts" | "restrictToDomain" => value.is_boolean(),
            "responseSubject" | "responseBodyPlainText" | "responseBodyHtml" => value.is_string(),
            "startTime" | "endTime" => value
                .as_str()
                .is_some_and(|time| time.parse::<u64>().is_ok()),
            _ => false,
        })
    }) {
        return invalid("invalid vacation settings");
    }
    let mut fix = state.shared.fixture.write().expect("fixture lock poisoned");
    fix.account_logs.gmail.entry(account).or_default().vacation = Some(body.clone());
    ok_json(body)
}

fn invalid(message: &str) -> Response {
    error(StatusCode::BAD_REQUEST, message, "invalidArgument")
}
