//! JMAP request envelope, dispatcher, and per-method handlers.
//!
//! RFC 8620 §3.3 (request) and §3.4 (response). Method handlers live
//! here so `routes.rs` can stay just routing. The dispatcher returns
//! `("error", {...})` for unknown or per-call failures, per RFC §3.5.2.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::fixture::{Address, Attachment, Body, Disposition, Email, Fixture, Mailbox};
use crate::jmap_scope::{CreatedIds, SetScope};
use crate::shared::FixtureHandle;

/// Wire-level request envelope.
#[derive(Debug, Deserialize)]
pub struct JmapRequest {
    #[allow(dead_code)]
    pub using: Vec<String>,
    #[serde(rename = "methodCalls")]
    pub method_calls: Vec<MethodCall>,
    /// RFC 8620 §3.3 `Id[Id]`: seeds the request-wide creation-id map.
    #[serde(rename = "createdIds", default)]
    pub created_ids: Option<std::collections::BTreeMap<String, String>>,
}

/// Wire-level response envelope.
#[derive(Debug, Serialize)]
pub struct JmapResponse {
    #[serde(rename = "methodResponses")]
    pub method_responses: Vec<MethodResponse>,
    #[serde(rename = "sessionState")]
    pub session_state: String,
    /// RFC 8620 §3.4: present iff the request carried `createdIds`, and
    /// then holds the seed plus every creation this request made.
    #[serde(rename = "createdIds", skip_serializing_if = "Option::is_none")]
    pub created_ids: Option<std::collections::BTreeMap<String, String>>,
}

/// `[name, arguments, callId]` per RFC 8620 §3.3.
pub type MethodCall = (String, Value, String);
/// `[name, result, callId]` per RFC 8620 §3.4.
pub type MethodResponse = (String, Value, String);

/// Process every method call in a request envelope and produce the
/// response envelope. Errors per call land inside `methodResponses` as
/// `("error", {...}, callId)`; the envelope itself is always 200.
pub fn handle(
    fixture: &FixtureHandle,
    dispatcher: Option<&std::sync::Arc<crate::lua::Dispatcher>>,
    req: JmapRequest,
) -> JmapResponse {
    let mut responses = Vec::with_capacity(req.method_calls.len());
    // Prior results in this envelope, keyed by callId, so a later
    // method can resolve an RFC 8620 §3.7 back-reference against an
    // earlier response (e.g. `EmailSubmission/set`'s `#emailId`
    // resolving `/created/<id>/id` from the preceding `Email/set` or
    // `Email/import`). Cloned per call; the route refuses an envelope
    // over `maxCallsInRequest` (`jmap_limits`) so this stays cheap.
    let mut prior: Vec<(String, Value)> = Vec::with_capacity(req.method_calls.len());
    // RFC 8620 §3.3: one creation-id map for the whole request, kept even
    // when the request sent no `createdIds` (references within this
    // request must still resolve; only the response field is omitted).
    let echo_created_ids = req.created_ids.is_some();
    let mut created = CreatedIds::new(req.created_ids.unwrap_or_default());
    for (name, args, call_id) in req.method_calls {
        let mut implicit = Vec::new();
        let (out_name, out_args) = dispatch_with_implicit(
            fixture,
            dispatcher,
            &name,
            &args,
            &prior,
            &mut created,
            &mut implicit,
        );
        prior.push((call_id.clone(), out_args.clone()));
        responses.push((out_name, out_args, call_id.clone()));
        // RFC 8620 §5.3 / RFC 8621 §7.5: a method may make implicit
        // calls whose responses follow its own in `methodResponses`,
        // under the SAME callId (e.g. `EmailSubmission/set`'s implicit
        // `Email/set` for `onSuccessUpdateEmail` / `onSuccessDestroyEmail`).
        for (implicit_name, implicit_args) in implicit {
            responses.push((implicit_name, implicit_args, call_id.clone()));
        }
    }
    // Session state, NOT data state: RFC 8620 §3.4 ties `sessionState`
    // to the Session object, and bifrost reopens the account on any
    // mismatch with the session resource's `state`.
    let session_state =
        crate::routes::session_state(&fixture.read().expect("fixture lock poisoned"));
    JmapResponse {
        method_responses: responses,
        session_state,
        created_ids: echo_created_ids.then(|| created.into_map()),
    }
}

#[cfg(test)]
fn dispatch(
    fixture: &FixtureHandle,
    dispatcher: Option<&std::sync::Arc<crate::lua::Dispatcher>>,
    name: &str,
    args: &Value,
    prior: &[(String, Value)],
) -> (String, Value) {
    dispatch_with_implicit(
        fixture,
        dispatcher,
        name,
        args,
        prior,
        &mut CreatedIds::default(),
        &mut Vec::new(),
    )
}

/// Dispatch one method call. `implicit` collects the responses of any
/// implicit method calls the handler made (RFC 8620 §5.3), which the
/// envelope loop appends directly after this call's own response.
fn dispatch_with_implicit(
    fixture: &FixtureHandle,
    dispatcher: Option<&std::sync::Arc<crate::lua::Dispatcher>>,
    name: &str,
    args: &Value,
    prior: &[(String, Value)],
    created: &mut CreatedIds,
    implicit: &mut Vec<(String, Value)>,
) -> (String, Value) {
    // Advertised limits (see `jmap_limits`): checked before the Lua
    // override so a script cannot mask them.
    if let Err(err) = crate::jmap_limits::preflight(name, args) {
        return ("error".to_string(), err);
    }
    let (out_name, out_args) =
        dispatch_unchecked(fixture, dispatcher, name, args, prior, created, implicit);
    if out_name == name
        && let Err(err) = crate::jmap_limits::check_get_all(name, args, &out_args)
    {
        return ("error".to_string(), err);
    }
    (out_name, out_args)
}

fn dispatch_unchecked(
    fixture: &FixtureHandle,
    dispatcher: Option<&std::sync::Arc<crate::lua::Dispatcher>>,
    name: &str,
    args: &Value,
    prior: &[(String, Value)],
    created: &mut CreatedIds,
    implicit: &mut Vec<(String, Value)>,
) -> (String, Value) {
    // Reactive callback: a registered handler can override the
    // method response. Surfaced fields: `account_id` (when present),
    // and `ids` as a 1-based Lua array when the call carries a
    // string-typed `ids[]` (Mailbox/get, Email/get).
    if let Some(d) = dispatcher {
        let account_id = args
            .get("accountId")
            .and_then(Value::as_str)
            .map(str::to_string);
        let ids: Option<Vec<String>> = args.get("ids").and_then(Value::as_array).map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        });
        let result = d.dispatch("jmap", name, move |state| {
            if let Some(a) = &account_id {
                crate::lua::req_set_str(state, "account_id", a)?;
            }
            if let Some(ids) = &ids {
                crate::lua::req_set_str_array(state, "ids", ids)?;
            }
            Ok(())
        });
        if let crate::lua::Override::Tagged { status, message } = result {
            return (
                "error".to_string(),
                json!({"type": status, "description": message}),
            );
        }
    }

    // Acquire the appropriate guard *after* the dispatcher callback
    // returns (callbacks must never run with a fixture lock held - a
    // future hook that mutates would deadlock). Mutating methods
    // take a write guard for the duration of the handler; everything
    // else takes a brief read guard. Each method-call in a batched
    // envelope gets its own acquisition; readers and a writer
    // mutually exclude per-call only.
    if matches!(
        name,
        "Email/set"
            | "Mailbox/set"
            | "CalendarEvent/set"
            | "ContactCard/set"
            | "Email/import"
            | "EmailSubmission/set"
            | "Identity/set"
    ) {
        let mut fix = fixture.write().expect("fixture lock poisoned");
        let res = match name {
            "Identity/set" => crate::jmap_identity::identity_set(&mut fix, args),
            "Email/set" => email_set(&mut fix, args, created),
            "Mailbox/set" => mailbox_set(&mut fix, args, created),
            "CalendarEvent/set" => {
                crate::jmap_calendar::calendar_event_set(&mut fix, args, created)
            }
            "ContactCard/set" => crate::jmap_contacts::contact_card_set(&mut fix, args, created),
            "Email/import" => email_import(&mut fix, args, created),
            "EmailSubmission/set" => crate::jmap_submission::email_submission_set(
                &mut fix, args, prior, created,
            )
            .map(|(response, email_set)| {
                if let Some(email_set) = email_set {
                    implicit.push(("Email/set".to_string(), email_set));
                }
                response
            }),
            _ => unreachable!(),
        };
        return match res {
            Ok(v) => (name.to_string(), v),
            Err(err) => ("error".to_string(), err),
        };
    }
    let fix = fixture.read().expect("fixture lock poisoned");
    match name {
        "Mailbox/get" => match mailbox_get(&fix, args) {
            Ok(v) => (name.to_string(), v),
            Err(err) => ("error".to_string(), err),
        },
        "Mailbox/query" => match mailbox_query(&fix, args) {
            Ok(v) => (name.to_string(), v),
            Err(err) => ("error".to_string(), err),
        },
        "EmailSubmission/get" => match crate::jmap_submission::email_submission_get(&fix, args) {
            Ok(v) => (name.to_string(), v),
            Err(err) => ("error".to_string(), err),
        },
        "EmailSubmission/query" => match crate::jmap_submission::email_submission_query(&fix, args)
        {
            Ok(v) => (name.to_string(), v),
            Err(err) => ("error".to_string(), err),
        },
        "Mailbox/queryChanges" | "Email/queryChanges" => match query_changes(&fix, name, args) {
            Ok(v) => (name.to_string(), v),
            Err(err) => ("error".to_string(), err),
        },
        "Email/query" => match email_query(&fix, args) {
            Ok(v) => (name.to_string(), v),
            Err(err) => ("error".to_string(), err),
        },
        "Email/get" => match email_get(&fix, args) {
            Ok(v) => (name.to_string(), v),
            Err(err) => ("error".to_string(), err),
        },
        "Thread/get" => match thread_get(&fix, args) {
            Ok(v) => (name.to_string(), v),
            Err(err) => ("error".to_string(), err),
        },
        "AddressBook/get" => match crate::jmap_contacts::address_book_get(&fix, args) {
            Ok(v) => (name.to_string(), v),
            Err(err) => ("error".to_string(), err),
        },
        "ContactCard/get" => match crate::jmap_contacts::contact_card_get(&fix, args) {
            Ok(v) => (name.to_string(), v),
            Err(err) => ("error".to_string(), err),
        },
        "ContactCard/query" => match crate::jmap_contacts::contact_card_query(&fix, args) {
            Ok(v) => (name.to_string(), v),
            Err(err) => ("error".to_string(), err),
        },
        "Principal/get" => match crate::jmap_principals::principal_get(&fix, args) {
            Ok(v) => (name.to_string(), v),
            Err(err) => ("error".to_string(), err),
        },
        "Identity/get" => match crate::jmap_identity::identity_get(&fix, args) {
            Ok(v) => (name.to_string(), v),
            Err(err) => ("error".to_string(), err),
        },
        "Calendar/get" => match crate::jmap_calendar::calendar_get(&fix, args) {
            Ok(v) => (name.to_string(), v),
            Err(err) => ("error".to_string(), err),
        },
        "ParticipantIdentity/get" => {
            match crate::jmap_calendar::participant_identity_get(&fix, args) {
                Ok(v) => (name.to_string(), v),
                Err(err) => ("error".to_string(), err),
            }
        }
        "CalendarEvent/get" => match crate::jmap_calendar::calendar_event_get(&fix, args) {
            Ok(v) => (name.to_string(), v),
            Err(err) => ("error".to_string(), err),
        },
        "CalendarEvent/query" => match crate::jmap_calendar::calendar_event_query(&fix, args) {
            Ok(v) => (name.to_string(), v),
            Err(err) => ("error".to_string(), err),
        },
        "Email/changes"
        | "Thread/changes"
        | "Mailbox/changes"
        | "Calendar/changes"
        | "CalendarEvent/changes"
        | "ContactCard/changes"
        | "Identity/changes" => match changes(&fix, name, args) {
            Ok(v) => (name.to_string(), v),
            Err(err) => ("error".to_string(), err),
        },
        _ => (
            "error".to_string(),
            json!({
                "type": "unknownMethod",
                "description": format!("method {name:?} is not implemented in v0"),
            }),
        ),
    }
}

// ── Mailbox/get ─────────────────────────────────────────────────────

/// RFC 8621 §2.1.
fn mailbox_get(fixture: &Fixture, args: &Value) -> Result<Value, Value> {
    let account_id = args
        .get("accountId")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            json!({
                "type": "invalidArguments",
                "description": "missing accountId",
            })
        })?;
    if fixture.account(account_id).is_none() {
        return Err(json!({
            "type": "accountNotFound",
            "description": format!("account {account_id:?} not found"),
        }));
    }

    let counts = fixture.jmap_mailbox_counts(account_id);
    let serialize_mailbox =
        |m: &Mailbox| serialize_mailbox(m, counts.get(&m.id).copied().unwrap_or_default());
    let (list, not_found) = match args.get("ids") {
        None | Some(Value::Null) => {
            let all = fixture
                .mailboxes_for(account_id)
                .map(serialize_mailbox)
                .collect::<Vec<_>>();
            (Value::Array(all), Value::Array(vec![]))
        }
        Some(Value::Array(requested)) => {
            let mut list = Vec::with_capacity(requested.len());
            let mut not_found = Vec::new();
            for v in requested {
                let Some(id) = v.as_str() else {
                    return Err(json!({
                        "type": "invalidArguments",
                        "description": "ids must be an array of strings",
                    }));
                };
                match fixture.mailboxes_for(account_id).find(|m| m.id == id) {
                    Some(m) => list.push(serialize_mailbox(m)),
                    None => not_found.push(Value::String(id.to_string())),
                }
            }
            (Value::Array(list), Value::Array(not_found))
        }
        Some(_) => {
            return Err(json!({
                "type": "invalidArguments",
                "description": "ids must be an array or null",
            }));
        }
    };

    let mut out = Map::new();
    out.insert(
        "accountId".to_string(),
        Value::String(account_id.to_string()),
    );
    out.insert(
        "state".to_string(),
        Value::String(fixture.state_for(account_id).to_string()),
    );
    out.insert("list".to_string(), list);
    out.insert("notFound".to_string(), not_found);
    Ok(Value::Object(out))
}

/// One mailbox's JMAP projection. `counts` comes from
/// [`Fixture::jmap_mailbox_counts`], the same function the change log
/// compares across a transition to report count-only `Mailbox/changes`.
fn serialize_mailbox(m: &Mailbox, counts: crate::fixture::MailboxCounts) -> Value {
    let crate::fixture::MailboxCounts {
        total_emails,
        unread_emails,
        total_threads,
        unread_threads,
    } = counts;

    let mut obj = Map::new();
    obj.insert("id".to_string(), Value::String(m.id.clone()));
    obj.insert("name".to_string(), Value::String(m.name.clone()));
    obj.insert(
        "parentId".to_string(),
        match &m.parent_id {
            Some(p) => Value::String(p.clone()),
            None => Value::Null,
        },
    );
    obj.insert(
        "role".to_string(),
        match m.role {
            Some(r) => Value::String(r.as_str().to_string()),
            None => Value::Null,
        },
    );
    obj.insert(
        "sortOrder".to_string(),
        Value::Number(m.sort_order.unwrap_or(0).into()),
    );
    obj.insert(
        "totalEmails".to_string(),
        Value::Number(total_emails.into()),
    );
    obj.insert(
        "unreadEmails".to_string(),
        Value::Number(unread_emails.into()),
    );
    obj.insert(
        "totalThreads".to_string(),
        Value::Number(total_threads.into()),
    );
    obj.insert(
        "unreadThreads".to_string(),
        Value::Number(unread_threads.into()),
    );
    obj.insert("myRights".to_string(), my_rights_all_true());
    obj.insert("isSubscribed".to_string(), Value::Bool(m.is_subscribed));
    Value::Object(obj)
}

// ── Mailbox/query ───────────────────────────────────────────────────

/// RFC 8621 §2.3 `FilterCondition`, plus the RFC 8620 §5.5
/// `FilterOperator` tree around it. A condition's present keys are
/// AND-ed; `parentId` / `role` distinguish "absent" from "null".
enum MailboxFilter {
    Condition {
        parent_id: Option<Option<String>>,
        name: Option<String>,
        role: Option<Option<String>>,
        has_any_role: Option<bool>,
        is_subscribed: Option<bool>,
    },
    And(Vec<MailboxFilter>),
    Or(Vec<MailboxFilter>),
    Not(Vec<MailboxFilter>),
}

impl MailboxFilter {
    fn matches(&self, m: &Mailbox) -> bool {
        match self {
            Self::Condition {
                parent_id,
                name,
                role,
                has_any_role,
                is_subscribed,
            } => {
                if let Some(want) = parent_id
                    && want.as_deref() != m.parent_id.as_deref()
                {
                    return false;
                }
                // RFC 8621 §2.3: `name` "contains the given string",
                // matched case-insensitively.
                if let Some(needle) = name
                    && !m.name.to_lowercase().contains(&needle.to_lowercase())
                {
                    return false;
                }
                let actual_role = m.role.map(crate::fixture::Role::as_str);
                if let Some(want) = role
                    && want.as_deref() != actual_role
                {
                    return false;
                }
                if let Some(want) = has_any_role
                    && *want != actual_role.is_some()
                {
                    return false;
                }
                if let Some(want) = is_subscribed
                    && *want != m.is_subscribed
                {
                    return false;
                }
                true
            }
            Self::And(cs) => cs.iter().all(|c| c.matches(m)),
            Self::Or(cs) => cs.iter().any(|c| c.matches(m)),
            Self::Not(cs) => !cs.iter().any(|c| c.matches(m)),
        }
    }
}

fn unsupported_filter(description: impl Into<String>) -> Value {
    json!({"type": "unsupportedFilter", "description": description.into()})
}

fn parse_mailbox_filter(v: &Value) -> Result<MailboxFilter, Value> {
    let obj = v
        .as_object()
        .ok_or_else(|| unsupported_filter("filter must be an object".to_string()))?;
    if let Some(op) = obj.get("operator") {
        let conditions = obj
            .get("conditions")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                unsupported_filter("FilterOperator requires a conditions array".to_string())
            })?
            .iter()
            .map(parse_mailbox_filter)
            .collect::<Result<Vec<_>, _>>()?;
        return match op.as_str() {
            Some("AND") => Ok(MailboxFilter::And(conditions)),
            Some("OR") => Ok(MailboxFilter::Or(conditions)),
            Some("NOT") => Ok(MailboxFilter::Not(conditions)),
            _ => Err(unsupported_filter(format!("unknown operator {op}"))),
        };
    }
    let nullable_str = |key: &str, val: &Value| -> Result<Option<String>, Value> {
        match val {
            Value::Null => Ok(None),
            Value::String(s) => Ok(Some(s.clone())),
            _ => Err(unsupported_filter(format!(
                "filter.{key} must be a string or null"
            ))),
        }
    };
    let boolean = |key: &str, val: &Value| -> Result<bool, Value> {
        val.as_bool()
            .ok_or_else(|| unsupported_filter(format!("filter.{key} must be a boolean")))
    };
    let mut parent_id = None;
    let mut name = None;
    let mut role = None;
    let mut has_any_role = None;
    let mut is_subscribed = None;
    for (key, val) in obj {
        match key.as_str() {
            "parentId" => parent_id = Some(nullable_str(key, val)?),
            "name" => {
                name = Some(
                    val.as_str()
                        .ok_or_else(|| unsupported_filter("filter.name must be a string"))?
                        .to_string(),
                );
            }
            "role" => role = Some(nullable_str(key, val)?),
            "hasAnyRole" => has_any_role = Some(boolean(key, val)?),
            "isSubscribed" => is_subscribed = Some(boolean(key, val)?),
            other => {
                return Err(unsupported_filter(format!(
                    "Mailbox/query does not support filter.{other:?}"
                )));
            }
        }
    }
    Ok(MailboxFilter::Condition {
        parent_id,
        name,
        role,
        has_any_role,
        is_subscribed,
    })
}

#[derive(Clone, Copy)]
enum MailboxSortKey {
    SortOrder,
    Name,
    ParentId,
}

fn parse_mailbox_sort(raw: Option<&Value>) -> Result<Vec<(MailboxSortKey, bool)>, Value> {
    let Some(v) = raw else { return Ok(Vec::new()) };
    if v.is_null() {
        return Ok(Vec::new());
    }
    let arr = v.as_array().ok_or_else(
        || json!({"type": "invalidArguments", "description": "sort must be an array"}),
    )?;
    arr.iter()
        .map(|c| {
            let property = c.get("property").and_then(Value::as_str).ok_or_else(|| {
                json!({"type": "invalidArguments", "description": "comparator requires a property"})
            })?;
            let key = match property {
                "sortOrder" => MailboxSortKey::SortOrder,
                "name" => MailboxSortKey::Name,
                "parentId" => MailboxSortKey::ParentId,
                other => {
                    return Err(json!({
                        "type": "unsupportedSort",
                        "description": format!("Mailbox/query cannot sort by {other:?}"),
                    }));
                }
            };
            // RFC 8620 §5.5: isAscending defaults to true.
            let ascending = c
                .get("isAscending")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            Ok((key, ascending))
        })
        .collect()
}

fn compare_mailboxes(
    a: &Mailbox,
    b: &Mailbox,
    sort: &[(MailboxSortKey, bool)],
) -> std::cmp::Ordering {
    for (key, ascending) in sort {
        let ord = match key {
            MailboxSortKey::SortOrder => a.sort_order.unwrap_or(0).cmp(&b.sort_order.unwrap_or(0)),
            // Case-folded first (the default i;unicode-casemap shape),
            // raw bytes second so two case-variants still order stably.
            MailboxSortKey::Name => a
                .name
                .to_lowercase()
                .cmp(&b.name.to_lowercase())
                .then_with(|| a.name.cmp(&b.name)),
            MailboxSortKey::ParentId => a.parent_id.cmp(&b.parent_id),
        };
        let ord = if *ascending { ord } else { ord.reverse() };
        if ord.is_ne() {
            return ord;
        }
    }
    // Deterministic final tiebreak (RFC 8620 §5.5 requires a stable
    // order across calls; ids are unique within an account).
    a.id.cmp(&b.id)
}

fn optional_bool(args: &Value, key: &str) -> Result<bool, Value> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(v) => v.as_bool().ok_or_else(|| {
            json!({"type": "invalidArguments", "description": format!("{key} must be a boolean")})
        }),
    }
}

/// RFC 8621 §2.3 on top of RFC 8620 §5.5. bifrost's mailbox inventory
/// pages through this (`sortOrder` asc, `name` asc, `limit`, first page
/// `position: 0`, later pages `anchor` = previous page's last id +
/// `anchorOffset: 1`, done on an empty `ids` page) and then
/// `Mailbox/get`s each page. Before it existed the dispatcher answered
/// `unknownMethod`, which bifrost maps to `CapabilityChanged`, so every
/// JMAP initial sync terminated in mailbox inventory.
// The `expect`s convert bounded mailbox counts / clamped indices; they
// cannot fire and are not wire errors.
#[allow(clippy::unwrap_in_result)]
fn mailbox_query(fixture: &Fixture, args: &Value) -> Result<Value, Value> {
    let account_id = require_account(fixture, args)?;
    let filter = match args.get("filter") {
        None | Some(Value::Null) => None,
        Some(v) => Some(parse_mailbox_filter(v)?),
    };
    let sort = parse_mailbox_sort(args.get("sort"))?;
    let sort_as_tree = optional_bool(args, "sortAsTree")?;
    let filter_as_tree = optional_bool(args, "filterAsTree")?;

    let position = match args.get("position") {
        None | Some(Value::Null) => 0i64,
        Some(v) => v.as_i64().ok_or_else(
            || json!({"type": "invalidArguments", "description": "position must be an integer"}),
        )?,
    };
    let limit = match args.get("limit") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let n = v.as_u64().ok_or_else(|| {
                json!({"type": "invalidArguments", "description": "limit must be a non-negative integer"})
            })?;
            Some(n)
        }
    };
    let anchor = match args.get("anchor") {
        None | Some(Value::Null) => None,
        Some(v) => Some(v.as_str().ok_or_else(
            || json!({"type": "invalidArguments", "description": "anchor must be a string"}),
        )?),
    };
    let anchor_offset = match args.get("anchorOffset") {
        None | Some(Value::Null) => 0i64,
        Some(v) => v.as_i64().ok_or_else(|| {
            json!({"type": "invalidArguments", "description": "anchorOffset must be an integer"})
        })?,
    };
    let calculate_total = optional_bool(args, "calculateTotal")?;

    let mut all: Vec<&Mailbox> = fixture.mailboxes_for(account_id).collect();
    all.sort_by(|a, b| compare_mailboxes(a, b, &sort));
    let by_id: std::collections::BTreeMap<&str, &Mailbox> =
        all.iter().map(|m| (m.id.as_str(), *m)).collect();

    let passes = |m: &Mailbox| filter.as_ref().is_none_or(|f| f.matches(m));
    // filterAsTree: a mailbox is only in the results if every ancestor
    // also matches. The walk is bounded by the account's mailbox count
    // so a (loader-rejected, but defensively handled) cycle cannot spin.
    let included = |m: &Mailbox| {
        if !passes(m) {
            return false;
        }
        if !filter_as_tree {
            return true;
        }
        let mut cur = m.parent_id.as_deref();
        let mut hops = 0;
        while let Some(pid) = cur {
            let Some(parent) = by_id.get(pid) else { break };
            if !passes(parent) {
                return false;
            }
            cur = parent.parent_id.as_deref();
            hops += 1;
            if hops > all.len() {
                break;
            }
        }
        true
    };

    // sortAsTree: depth-first, each sibling group in comparator order,
    // a parent before its children. A mailbox whose parent is not in
    // this account counts as a root.
    let ordered: Vec<&Mailbox> = if sort_as_tree {
        let mut children: std::collections::BTreeMap<Option<&str>, Vec<&Mailbox>> =
            std::collections::BTreeMap::new();
        for m in all.iter().copied() {
            let parent = m.parent_id.as_deref().filter(|p| by_id.contains_key(p));
            children.entry(parent).or_default().push(m);
        }
        let mut out = Vec::with_capacity(all.len());
        let mut seen = std::collections::BTreeSet::new();
        let mut stack: Vec<&Mailbox> = children
            .get(&None)
            .into_iter()
            .flatten()
            .rev()
            .copied()
            .collect();
        while let Some(m) = stack.pop() {
            if !seen.insert(m.id.as_str()) {
                continue;
            }
            out.push(m);
            if let Some(kids) = children.get(&Some(m.id.as_str())) {
                stack.extend(kids.iter().rev().copied());
            }
        }
        out
    } else {
        all.clone()
    };
    let matches: Vec<&Mailbox> = ordered.into_iter().filter(|m| included(m)).collect();
    let total = matches.len();

    let start = if let Some(anchor_id) = anchor {
        let Some(idx) = matches.iter().position(|m| m.id == anchor_id) else {
            return Err(json!({
                "type": "anchorNotFound",
                "description": format!("anchor {anchor_id:?} is not in the query results"),
            }));
        };
        let idx = i64::try_from(idx).expect("mailbox count fits in i64");
        usize::try_from((idx + anchor_offset).max(0)).expect("clamped at zero")
    } else if position < 0 {
        // RFC 8620 §5.5: a negative position counts back from the end,
        // clamped at the head.
        let total_i = i64::try_from(total).expect("mailbox count fits in i64");
        usize::try_from((total_i + position).max(0)).expect("clamped at zero")
    } else {
        usize::try_from(position).unwrap_or(usize::MAX)
    };
    let start = start.min(total);
    let capped = limit.map(|n| n.min(QUERY_LIMIT_CAP));
    let end = match capped {
        Some(n) => start
            .saturating_add(usize::try_from(n).unwrap_or(usize::MAX))
            .min(total),
        None => total,
    };
    let ids: Vec<Value> = matches[start..end]
        .iter()
        .map(|m| Value::String(m.id.clone()))
        .collect();

    let mut out = Map::new();
    out.insert(
        "accountId".to_string(),
        Value::String(account_id.to_string()),
    );
    out.insert(
        "queryState".to_string(),
        Value::String(fixture.state_for(account_id).to_string()),
    );
    out.insert("canCalculateChanges".to_string(), Value::Bool(false));
    out.insert("position".to_string(), Value::Number(start.into()));
    out.insert("ids".to_string(), Value::Array(ids));
    if calculate_total {
        out.insert("total".to_string(), Value::Number(total.into()));
    }
    if let (Some(asked), Some(served)) = (limit, capped)
        && asked != served
    {
        out.insert("limit".to_string(), Value::Number(served.into()));
    }
    Ok(Value::Object(out))
}

/// `Mailbox/queryChanges` and `Email/queryChanges`: no query history is
/// kept, so both are always `cannotCalculateChanges` (RFC 8620 section
/// 5.6), the answer that tells a client to re-run the query. Both
/// `/query` responses advertise `canCalculateChanges: false` to match.
/// bifrost never sends `Email/queryChanges` (its sync refuses a query
/// scope before the wire); the RFC-shaped refusal beats `unknownMethod`,
/// which bifrost reads as a capability change.
fn query_changes(fixture: &Fixture, name: &str, args: &Value) -> Result<Value, Value> {
    require_account(fixture, args)?;
    let query = name.trim_end_matches("Changes");
    Err(json!({
        "type": "cannotCalculateChanges",
        "description": format!("{query} does not support queryChanges"),
    }))
}

fn my_rights_all_true() -> Value {
    let mut r = Map::new();
    for k in [
        "mayReadItems",
        "mayAddItems",
        "mayRemoveItems",
        "maySetSeen",
        "maySetKeywords",
        "mayCreateChild",
        "mayRename",
        "mayDelete",
        "maySubmit",
    ] {
        r.insert(k.to_string(), Value::Bool(true));
    }
    Value::Object(r)
}

// ── Email/query ─────────────────────────────────────────────────────

/// Server-side cap on `limit`. Above this we silently truncate.
const QUERY_LIMIT_CAP: u64 = 256;
// ── /changes ────────────────────────────────────────────────────────
//
// RFC 8620 section 5.2, for every JMAP type the mock tracks: Email and
// Thread (RFC 8621 sections 4.3 / 3.2, by JMAP visibility: a message
// gaining IMAP `\Deleted` is a destroy), Mailbox (section 2.2, plus
// `updatedProperties`), Calendar, CalendarEvent, ContactCard and
// Identity. One handler: the walk and the `maxChanges` paging live in
// `Fixture::jmap_changes` (`src/fixture/jmap_changes.rs`).
//
//   - Missing `sinceState` is `invalidArguments`; unknown `accountId`
//     is `accountNotFound`.
//   - An unknown or evicted `sinceState` is `cannotCalculateChanges`,
//     and so is a `maxChanges` no intermediate state can honour.
//   - `newState` is the current state, or the intermediate state a
//     capped page stopped at, with `hasMoreChanges: true`.
//   - `Mailbox/changes` always carries `updatedProperties`: the four
//     count names when every update on the page is a count move the
//     change log derived, else `null`.

fn changes(fixture: &Fixture, name: &str, args: &Value) -> Result<Value, Value> {
    use crate::fixture::{ChangesRefusal, JmapChangesKind as K};
    let kind = match name {
        "Email/changes" => K::Email,
        "Thread/changes" => K::Thread,
        "Mailbox/changes" => K::Mailbox,
        "Calendar/changes" => K::Calendar,
        "CalendarEvent/changes" => K::CalendarEvent,
        "ContactCard/changes" => K::ContactCard,
        "Identity/changes" => K::Identity,
        _ => unreachable!("not a /changes method: {name}"),
    };
    let account_id = require_account(fixture, args)?;
    let since_state = require_since_state(args)?;
    let max = crate::jmap_limits::max_changes(args)?;
    let page = fixture
        .jmap_changes(kind, since_state, account_id, max)
        .map_err(|refusal| match refusal {
            ChangesRefusal::UnknownState => cannot_calculate_changes(since_state),
            ChangesRefusal::NoValidCut => json!({
                "type": "cannotCalculateChanges",
                "description": format!(
                    "no intermediate state since {since_state:?} fits maxChanges \
                     without reporting a record destroyed that a later page creates"
                ),
            }),
        })?;
    let mut out = Map::new();
    out.insert("accountId".to_string(), json!(account_id));
    out.insert("oldState".to_string(), json!(since_state));
    out.insert("newState".to_string(), json!(page.new_state));
    out.insert("hasMoreChanges".to_string(), json!(page.has_more));
    out.insert("created".to_string(), json!(page.delta.created));
    out.insert("updated".to_string(), json!(page.delta.updated));
    out.insert("destroyed".to_string(), json!(page.delta.destroyed));
    if kind == K::Mailbox {
        let updated_properties = if page.counts_only {
            json!([
                "totalEmails",
                "unreadEmails",
                "totalThreads",
                "unreadThreads"
            ])
        } else {
            Value::Null
        };
        out.insert("updatedProperties".to_string(), updated_properties);
    }
    Ok(Value::Object(out))
}

fn cannot_calculate_changes(since_state: &str) -> Value {
    json!({
        "type": "cannotCalculateChanges",
        "description": format!(
            "sinceState {since_state:?} is not a known fixture state \
             (older than the seed or evicted from the bounded change log)"
        ),
    })
}

pub(crate) fn require_account<'a>(fixture: &'a Fixture, args: &'a Value) -> Result<&'a str, Value> {
    let account_id = args
        .get("accountId")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            json!({
                "type": "invalidArguments",
                "description": "missing accountId",
            })
        })?;
    if fixture.account(account_id).is_none() {
        return Err(json!({
            "type": "accountNotFound",
            "description": format!("account {account_id:?} not found"),
        }));
    }
    Ok(account_id)
}

fn require_since_state(args: &Value) -> Result<&str, Value> {
    args.get("sinceState")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            json!({
                "type": "invalidArguments",
                "description": "missing sinceState",
            })
        })
}

/// Default page size when the client omits `limit`.
const QUERY_LIMIT_DEFAULT: u64 = 50;

/// RFC 8621 §4.4. v0 supports `{"after": <unix_seconds>}` and
/// `{"inMailbox": <id>}` filter conditions. `sort` honours the §4.4.2
/// comparators the fixture carries (see [`parse_email_sort`]); without
/// one the order is `receivedAt` descending with `id` lexicographic as
/// tiebreaker so the wire output is byte-stable for a given fixture.
// `expect()` calls inside this fn are bounds-checked one line above
// each use - they cannot panic and aren't wire errors to surface.
#[allow(clippy::unwrap_in_result)]
fn email_query(fixture: &Fixture, args: &Value) -> Result<Value, Value> {
    let account_id = args
        .get("accountId")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            json!({
                "type": "invalidArguments",
                "description": "missing accountId",
            })
        })?;
    if fixture.account(account_id).is_none() {
        return Err(json!({
            "type": "accountNotFound",
            "description": format!("account {account_id:?} not found"),
        }));
    }

    let filter = parse_filter(args.get("filter"))?;

    let position = match args.get("position") {
        None | Some(Value::Null) => 0i64,
        Some(v) => v.as_i64().ok_or_else(|| {
            json!({
                "type": "invalidArguments",
                "description": "position must be an integer",
            })
        })?,
    };
    if position < 0 {
        return Err(json!({
            "type": "invalidArguments",
            "description": "negative position not supported in v0",
        }));
    }
    let position = u64::try_from(position).expect("position non-negative checked above");

    let limit = match args.get("limit") {
        None | Some(Value::Null) => QUERY_LIMIT_DEFAULT,
        Some(v) => {
            let n = v.as_i64().ok_or_else(|| {
                json!({
                    "type": "invalidArguments",
                    "description": "limit must be an integer",
                })
            })?;
            if n < 0 {
                return Err(json!({
                    "type": "invalidArguments",
                    "description": "limit must be non-negative",
                }));
            }
            u64::try_from(n)
                .expect("limit non-negative checked above")
                .min(QUERY_LIMIT_CAP)
        }
    };

    let anchor = match args.get("anchor") {
        None | Some(Value::Null) => None,
        Some(v) => Some(v.as_str().ok_or_else(|| {
            json!({
                "type": "invalidArguments",
                "description": "anchor must be a string",
            })
        })?),
    };
    let anchor_offset = match args.get("anchorOffset") {
        None | Some(Value::Null) => 0i64,
        Some(v) => v.as_i64().ok_or_else(|| {
            json!({
                "type": "invalidArguments",
                "description": "anchorOffset must be an integer",
            })
        })?,
    };

    let calculate_total = args
        .get("calculateTotal")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let sort = parse_email_sort(args.get("sort"))?;

    // Filtered + sorted id list. With no `sort` the order is descending
    // by receivedAt with id-lexicographic tiebreak (the determinism
    // contract in reference/fixture-format.md, and what bifrost's
    // inventory walk anchors against). An explicit `sort` applies its
    // comparators in order, then `id` ascending as the final tiebreak.
    let mut matches: Vec<&crate::fixture::Email> = fixture
        .jmap_emails_for(account_id)
        .filter(|e| filter.matches(e))
        .collect();
    if sort.is_empty() {
        matches.sort_by(|a, b| {
            b.received_at
                .cmp(&a.received_at)
                .then_with(|| a.id.cmp(&b.id))
        });
    } else {
        let thread_keywords = ThreadKeywords::build(fixture, account_id, &sort);
        // `size` is derived by assembling the message, so assemble each
        // match once rather than twice per comparison.
        let sizes: HashMap<&str, i64> = if sort.iter().any(|c| c.key == EmailSortKey::Size) {
            matches
                .iter()
                .map(|e| (e.id.as_str(), message_size(e)))
                .collect()
        } else {
            HashMap::new()
        };
        matches.sort_by(|a, b| compare_emails(a, b, &sort, &thread_keywords, &sizes));
    }

    // RFC 8620 section 5.5: when `anchor` is supplied it OVERRIDES
    // `position` - the window starts at the anchor's index in the current
    // result set plus `anchorOffset` (clamped at the list head for a
    // negative overshoot). An anchor absent from the result set is a hard
    // `anchorNotFound` error, never a silent fallback to `position`:
    // bifrost's inventory walk anchors every page after the first on the
    // previous page's last id, so a server that ignores the anchor serves
    // page one forever and the walk never terminates.
    let position = if let Some(anchor_id) = anchor {
        let Some(idx) = matches.iter().position(|e| e.id == anchor_id) else {
            return Err(json!({
                "type": "anchorNotFound",
                "description": format!("anchor {anchor_id:?} is not in the query results"),
            }));
        };
        let idx = i64::try_from(idx).expect("fixture email count fits in i64");
        u64::try_from((idx + anchor_offset).max(0)).expect("clamped at zero")
    } else {
        position
    };

    let total = matches.len() as u64;
    // start/end are bounded by `total = matches.len()` which already
    // fits in usize (it came from a Vec).
    let start = usize::try_from(position.min(total)).expect("start <= matches.len()");
    let end = usize::try_from((position + limit).min(total)).expect("end <= matches.len()");
    let ids: Vec<Value> = matches[start..end]
        .iter()
        .map(|e| Value::String(e.id.clone()))
        .collect();

    let mut out = Map::new();
    out.insert(
        "accountId".to_string(),
        Value::String(account_id.to_string()),
    );
    out.insert(
        "queryState".to_string(),
        Value::String(fixture.state_for(account_id).to_string()),
    );
    out.insert("canCalculateChanges".to_string(), Value::Bool(false));
    out.insert("position".to_string(), Value::Number(position.into()));
    out.insert("ids".to_string(), Value::Array(ids));
    if calculate_total {
        out.insert("total".to_string(), Value::Number(total.into()));
    }
    Ok(Value::Object(out))
}

/// One RFC 8621 §4.4.2 Email/query sort property.
#[derive(Clone, PartialEq, Eq)]
enum EmailSortKey {
    ReceivedAt,
    SentAt,
    Size,
    From,
    To,
    Subject,
    HasKeyword(String),
    AllInThreadHaveKeyword(String),
    SomeInThreadHaveKeyword(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Collation {
    /// `i;unicode-casemap` (the RFC 8620 §5.5 default) and
    /// `i;ascii-casemap`: compared case-folded.
    CaseFold,
    /// `i;octet`: raw code-point order.
    Octet,
}

struct EmailComparator {
    key: EmailSortKey,
    ascending: bool,
    collation: Collation,
}

/// RFC 8620 §5.5 Comparator list, restricted to the RFC 8621 §4.4.2
/// properties the fixture `Email` carries. An unknown property or
/// collation is `unsupportedSort`; a structurally wrong comparator is
/// `invalidArguments`.
fn parse_email_sort(raw: Option<&Value>) -> Result<Vec<EmailComparator>, Value> {
    let Some(v) = raw else { return Ok(Vec::new()) };
    if v.is_null() {
        return Ok(Vec::new());
    }
    let arr = v.as_array().ok_or_else(
        || json!({"type": "invalidArguments", "description": "sort must be an array"}),
    )?;
    arr.iter()
        .map(|c| {
            let property = c.get("property").and_then(Value::as_str).ok_or_else(|| {
                json!({"type": "invalidArguments", "description": "comparator requires a property"})
            })?;
            let keyword = || {
                c.get("keyword")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .ok_or_else(|| {
                        json!({
                            "type": "invalidArguments",
                            "description": format!("{property} comparator requires a keyword"),
                        })
                    })
            };
            let key = match property {
                "receivedAt" => EmailSortKey::ReceivedAt,
                "sentAt" => EmailSortKey::SentAt,
                "size" => EmailSortKey::Size,
                "from" => EmailSortKey::From,
                "to" => EmailSortKey::To,
                "subject" => EmailSortKey::Subject,
                "hasKeyword" => EmailSortKey::HasKeyword(keyword()?),
                "allInThreadHaveKeyword" => EmailSortKey::AllInThreadHaveKeyword(keyword()?),
                "someInThreadHaveKeyword" => EmailSortKey::SomeInThreadHaveKeyword(keyword()?),
                other => {
                    return Err(json!({
                        "type": "unsupportedSort",
                        "description": format!("Email/query cannot sort by {other:?}"),
                    }));
                }
            };
            // RFC 8620 §5.5: isAscending defaults to true.
            let ascending = match c.get("isAscending") {
                None | Some(Value::Null) => true,
                Some(b) => b.as_bool().ok_or_else(|| {
                    json!({"type": "invalidArguments", "description": "isAscending must be a boolean"})
                })?,
            };
            let collation = match c.get("collation").and_then(Value::as_str) {
                None | Some("i;unicode-casemap" | "i;ascii-casemap") => Collation::CaseFold,
                Some("i;octet") => Collation::Octet,
                Some(other) => {
                    return Err(json!({
                        "type": "unsupportedSort",
                        "description": format!("unsupported collation {other:?}"),
                    }));
                }
            };
            Ok(EmailComparator {
                key,
                ascending,
                collation,
            })
        })
        .collect()
}

/// Per-thread keyword aggregates for the two thread comparators,
/// computed once per query over the account's emails (a thread's
/// membership is not limited to the filtered result set: RFC 8621
/// §4.4.2 speaks of "all the Emails in the same Thread").
#[derive(Default)]
struct ThreadKeywords {
    /// (keyword, thread_id) -> (all have it, some have it)
    map: std::collections::BTreeMap<(String, String), (bool, bool)>,
}

impl ThreadKeywords {
    fn build(fixture: &Fixture, account_id: &str, sort: &[EmailComparator]) -> Self {
        let mut out = Self::default();
        let keywords: Vec<&str> = sort
            .iter()
            .filter_map(|c| match &c.key {
                EmailSortKey::AllInThreadHaveKeyword(k)
                | EmailSortKey::SomeInThreadHaveKeyword(k) => Some(k.as_str()),
                _ => None,
            })
            .collect();
        if keywords.is_empty() {
            return out;
        }
        for e in fixture.jmap_emails_for(account_id) {
            for k in &keywords {
                let has = e.keywords.iter().any(|x| x == k);
                let slot = out
                    .map
                    .entry(((*k).to_string(), e.thread_id.clone()))
                    .or_insert((true, false));
                slot.0 &= has;
                slot.1 |= has;
            }
        }
        out
    }

    fn get(&self, keyword: &str, thread_id: &str) -> (bool, bool) {
        self.map
            .get(&(keyword.to_string(), thread_id.to_string()))
            .copied()
            .unwrap_or((false, false))
    }
}

/// RFC 8621 §4.4.2 `from` / `to`: the first address's name, or its
/// email when it has no name, or the empty string.
fn first_address_key(addr: Option<&crate::fixture::Address>) -> &str {
    addr.map_or("", |a| a.name.as_deref().unwrap_or(a.email.as_str()))
}

/// RFC 8621 §4.4.2 `subject` sorts on the RFC 5256 §2.1 base subject.
/// This is a subset: whitespace is collapsed and leading `re:` / `fw:`
/// / `fwd:` plus trailing `(fwd)` are stripped repeatedly. RFC 5256's
/// `[blob]` prefixes and `[fwd: ...]` wrappers are not unwrapped.
fn base_subject(subject: &str) -> String {
    let mut s: String = subject.split_whitespace().collect::<Vec<_>>().join(" ");
    loop {
        // ASCII-only lowering keeps byte offsets aligned with `s`.
        let lower = s.to_ascii_lowercase();
        if let Some(rest) = lower.strip_suffix("(fwd)") {
            s = s[..rest.len()].trim_end().to_string();
            continue;
        }
        let stripped = ["re:", "fwd:", "fw:"]
            .iter()
            .find_map(|p| lower.starts_with(p).then_some(p.len()));
        match stripped {
            Some(n) => s = s[n..].trim_start().to_string(),
            None => break,
        }
    }
    s
}

fn collate(a: &str, b: &str, collation: Collation) -> std::cmp::Ordering {
    match collation {
        Collation::CaseFold => a.to_lowercase().cmp(&b.to_lowercase()),
        Collation::Octet => a.cmp(b),
    }
}

fn compare_emails(
    a: &crate::fixture::Email,
    b: &crate::fixture::Email,
    sort: &[EmailComparator],
    threads: &ThreadKeywords,
    sizes: &HashMap<&str, i64>,
) -> std::cmp::Ordering {
    for c in sort {
        let ord = match &c.key {
            EmailSortKey::ReceivedAt => a.received_at.cmp(&b.received_at),
            EmailSortKey::SentAt => a.sent_at.cmp(&b.sent_at),
            EmailSortKey::Size => sizes.get(a.id.as_str()).cmp(&sizes.get(b.id.as_str())),
            EmailSortKey::From => collate(
                first_address_key(a.from.first()),
                first_address_key(b.from.first()),
                c.collation,
            ),
            EmailSortKey::To => collate(
                first_address_key(a.to.first()),
                first_address_key(b.to.first()),
                c.collation,
            ),
            EmailSortKey::Subject => collate(
                &base_subject(a.subject.as_deref().unwrap_or("")),
                &base_subject(b.subject.as_deref().unwrap_or("")),
                c.collation,
            ),
            // `false` sorts before `true` ascending (RFC 8621 §4.4.2:
            // "Emails with the keyword ... sort after those without").
            EmailSortKey::HasKeyword(k) => {
                let has = |e: &crate::fixture::Email| e.keywords.iter().any(|x| x == k);
                has(a).cmp(&has(b))
            }
            EmailSortKey::AllInThreadHaveKeyword(k) => threads
                .get(k, &a.thread_id)
                .0
                .cmp(&threads.get(k, &b.thread_id).0),
            EmailSortKey::SomeInThreadHaveKeyword(k) => threads
                .get(k, &a.thread_id)
                .1
                .cmp(&threads.get(k, &b.thread_id).1),
        };
        let ord = if c.ascending { ord } else { ord.reverse() };
        if ord.is_ne() {
            return ord;
        }
    }
    // Deterministic final tiebreak (RFC 8620 §5.5 requires a stable
    // order across calls; ids are unique within an account).
    a.id.cmp(&b.id)
}

/// v0 filter shape. FilterCondition keys are AND-ed together;
/// FilterOperator (explicit `operator` + `conditions` arrays) is
/// rejected because ratatoskr never sends one during initial sync.
#[derive(Default)]
struct Filter {
    after: Option<jiff::Timestamp>,
    before: Option<jiff::Timestamp>,
    in_mailbox: Option<String>,
}

impl Filter {
    fn matches(&self, e: &crate::fixture::Email) -> bool {
        let ts = e.received_at;
        if let Some(a) = self.after
            && ts < a
        {
            return false;
        }
        if let Some(b) = self.before
            && ts >= b
        {
            return false;
        }
        if let Some(mb) = &self.in_mailbox
            && !e.mailbox_ids.iter().any(|m| m == mb)
        {
            return false;
        }
        true
    }
}

/// Accept either an integer (unix seconds, legacy) or a JMAP `UTCDate`
/// string (e.g. `"2026-01-15T11:00:00Z"`). Per RFC 8621 §4.4.1
/// `after`/`before` are `UTCDate`; ratatoskr's notes still describe an
/// integer, so both shapes are accepted. The string form is held to
/// RFC 8620 §1.4 exactly (`timeutil::parse_utc_date`: upper-case `Z`
/// only, normalised fraction), since a real server refuses the rest
/// and accepting it here would hide the client bug; the fraction is
/// kept so the bound compares at the precision sent.
fn parse_utc_date(field: &str, val: &Value) -> Result<jiff::Timestamp, Value> {
    let bad = || {
        json!({
            "type": "invalidArguments",
            "description": format!(
                "filter.{field} must be an RFC 8620 UTCDate string or unix-seconds integer",
            ),
        })
    };
    if let Some(i) = val.as_i64() {
        return jiff::Timestamp::from_second(i).map_err(|_| bad());
    }
    if let Some(s) = val.as_str() {
        return crate::timeutil::parse_utc_date(s).map_err(|_| bad());
    }
    Err(bad())
}

fn parse_filter(raw: Option<&Value>) -> Result<Filter, Value> {
    let mut f = Filter::default();
    let Some(v) = raw else { return Ok(f) };
    if v.is_null() {
        return Ok(f);
    }
    let obj = v.as_object().ok_or_else(|| {
        json!({
            "type": "invalidArguments",
            "description": "filter must be an object",
        })
    })?;
    for (key, val) in obj {
        match key.as_str() {
            "after" => {
                f.after = Some(parse_utc_date("after", val)?);
            }
            "before" => {
                f.before = Some(parse_utc_date("before", val)?);
            }
            "inMailbox" => {
                let s = val.as_str().ok_or_else(|| {
                    json!({
                        "type": "invalidArguments",
                        "description": "filter.inMailbox must be a string",
                    })
                })?;
                f.in_mailbox = Some(s.to_string());
            }
            other => {
                return Err(json!({
                    "type": "unsupportedFilter",
                    "description": format!("v0 does not support filter.{other:?}"),
                }));
            }
        }
    }
    Ok(f)
}

// ── Email/get ───────────────────────────────────────────────────────

/// RFC 8621 §4.2. Always returns the full standard RFC 8621 §4.1
/// default property set, plus explicitly requested `headers`,
/// `bodyStructure`, and validated `header:*` properties. Body parts
/// always carry the fields bifrost requests for draft editing.
fn email_get(fixture: &Fixture, args: &Value) -> Result<Value, Value> {
    let account_id = args
        .get("accountId")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            json!({
                "type": "invalidArguments",
                "description": "missing accountId",
            })
        })?;
    if fixture.account(account_id).is_none() {
        return Err(json!({
            "type": "accountNotFound",
            "description": format!("account {account_id:?} not found"),
        }));
    }
    let headers = crate::jmap_headers::requested(args)?;
    let requested = |name: &str| {
        args.get("properties")
            .and_then(Value::as_array)
            .is_some_and(|props| props.iter().any(|p| p == name))
    };

    let fetch_text = args
        .get("fetchTextBodyValues")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    // RFC 8621 section 4.2 spells it `fetchHTMLBodyValues` (what
    // bifrost sends); the mock long read `fetchHtmlBodyValues` only, so
    // both are honoured.
    let fetch_html = ["fetchHTMLBodyValues", "fetchHtmlBodyValues"]
        .iter()
        .any(|k| args.get(*k).and_then(Value::as_bool).unwrap_or(false));
    let fetch_all = args
        .get("fetchAllBodyValues")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let serialize = |e: &Email| {
        let block = crate::imap::assembled_rfc822_headers(e);
        let mut v = serialize_email(e, &block, fetch_text, fetch_html, fetch_all);
        if let Value::Object(obj) = &mut v {
            crate::jmap_headers::project(&block, &headers, obj);
            if requested("headers") {
                obj.insert(
                    "headers".into(),
                    header_list(crate::jmap_headers::split_fields(&block)),
                );
            }
            if requested("bodyStructure") {
                let structure = if e.raw_bytes.is_some() && e.raw_mime.is_none() {
                    Value::Null
                } else {
                    let mut root = serialize_body_structure(e, &crate::mime::tree(e));
                    root["headers"] = header_list(crate::jmap_headers::split_fields(&block));
                    root
                };
                obj.insert("bodyStructure".into(), structure);
            }
        }
        v
    };

    let (list, not_found) = match args.get("ids") {
        // Empty `ids` is the canonical shape ratatoskr's get_email_state
        // call uses purely to read a state token. Return an empty list,
        // not all emails.
        Some(Value::Array(requested)) => {
            let mut list = Vec::with_capacity(requested.len());
            let mut not_found = Vec::new();
            for v in requested {
                let Some(id) = v.as_str() else {
                    return Err(json!({
                        "type": "invalidArguments",
                        "description": "ids must be an array of strings",
                    }));
                };
                match fixture.jmap_emails_for(account_id).find(|e| e.id == id) {
                    Some(e) => list.push(serialize(e)),
                    None => not_found.push(Value::String(id.to_string())),
                }
            }
            (Value::Array(list), Value::Array(not_found))
        }
        None | Some(Value::Null) => {
            // RFC: null = "all emails", served only within
            // maxObjectsInGet; the dispatcher turns a larger result into
            // `requestTooLarge` (`jmap_limits::check_get_all`), never a
            // truncated list.
            let all = fixture
                .jmap_emails_for(account_id)
                .map(serialize)
                .collect::<Vec<_>>();
            (Value::Array(all), Value::Array(vec![]))
        }
        Some(_) => {
            return Err(json!({
                "type": "invalidArguments",
                "description": "ids must be an array or null",
            }));
        }
    };

    let mut out = Map::new();
    out.insert(
        "accountId".to_string(),
        Value::String(account_id.to_string()),
    );
    out.insert(
        "state".to_string(),
        Value::String(fixture.state_for(account_id).to_string()),
    );
    out.insert("list".to_string(), list);
    out.insert("notFound".to_string(), not_found);
    Ok(Value::Object(out))
}

fn serialize_email(
    e: &Email,
    headers: &str,
    fetch_text: bool,
    fetch_html: bool,
    fetch_all: bool,
) -> Value {
    let mut obj = Map::new();
    obj.insert("id".to_string(), Value::String(e.id.clone()));
    obj.insert("blobId".to_string(), Value::String(message_blob_id(e)));
    obj.insert("threadId".to_string(), Value::String(e.thread_id.clone()));
    obj.insert("size".to_string(), Value::Number(message_size(e).into()));
    // Per RFC 8621 §4.1.1: `receivedAt` is `UTCDate` and `sentAt` is
    // `Date`; both serialise as RFC3339 strings, not unix seconds.
    // Fixture timestamps are already in UTC, so the "Z"-suffixed
    // `UTCDate` form is also a valid `Date`. Second precision keeps
    // bytes byte-stable across runs.
    obj.insert(
        "receivedAt".to_string(),
        Value::String(format!("{:.0}", e.received_at)),
    );
    obj.insert(
        "sentAt".to_string(),
        Value::String(format!("{:.0}", e.sent_at)),
    );

    obj.insert("mailboxIds".to_string(), bool_map(&e.mailbox_ids));
    obj.insert("keywords".to_string(), bool_map(&e.keywords));

    obj.insert("messageId".to_string(), message_ids_or_null(&e.message_id));
    obj.insert("inReplyTo".to_string(), message_ids_or_null(&e.in_reply_to));
    obj.insert("references".to_string(), message_ids_or_null(&e.references));

    // The opaque fixture override has its own wire headers. Parsed
    // deliveries and structured mail already store the full lists.
    if e.raw_bytes.is_some() && e.raw_mime.is_none() {
        for (prop, field) in [("from", "From"), ("to", "To")] {
            obj.insert(
                prop.to_string(),
                crate::jmap_headers::field_mailboxes(headers, field),
            );
        }
    } else {
        obj.insert("from".to_string(), serialize_address_list(&e.from));
        obj.insert("to".to_string(), serialize_address_list(&e.to));
    }
    obj.insert("cc".to_string(), serialize_address_list(&e.cc));
    obj.insert("bcc".to_string(), serialize_address_list(&e.bcc));
    obj.insert("replyTo".to_string(), serialize_address_list(&e.reply_to));
    // RFC 8621 section 4.1.4: `sender` is `header:Sender:asAddresses`.
    // The Email has no Sender slot, so it is read from the assembled
    // header block, where a created email's `sender` and a raw message's
    // own Sender field both live.
    obj.insert("sender".to_string(), crate::jmap_headers::sender(headers));

    obj.insert(
        "subject".to_string(),
        match &e.subject {
            Some(s) => Value::String(s.clone()),
            None => Value::Null,
        },
    );
    obj.insert(
        "preview".to_string(),
        match &e.preview {
            Some(s) => Value::String(s.clone()),
            None => Value::Null,
        },
    );
    obj.insert("hasAttachment".to_string(), Value::Bool(e.has_attachment));

    let (text_body, html_body, body_values) =
        body_parts_and_values(e, fetch_text, fetch_html, fetch_all);
    obj.insert("textBody".to_string(), text_body);
    obj.insert("htmlBody".to_string(), html_body);
    if let Some(bv) = body_values {
        obj.insert("bodyValues".to_string(), bv);
    }
    obj.insert(
        "attachments".to_string(),
        Value::Array(serialize_attachments(e)),
    );

    Value::Object(obj)
}

/// RFC 8621 §4.1.1 `size`: the octet count of the message `blobId`
/// names, i.e. the assembled message the `blob-<id>` download serves
/// (and IMAP reports as `RFC822.SIZE`). Derived, never stored, so it
/// cannot drift from those bytes.
fn message_size(e: &Email) -> i64 {
    i64::try_from(crate::imap::assembled_rfc822(e).len()).unwrap_or(i64::MAX)
}

pub(crate) fn message_blob_id(e: &Email) -> String {
    e.import_blob_id
        .clone()
        .unwrap_or_else(|| format!("blob-{}", e.id))
}

/// The `created` entry `Email/set` and `Email/import` report for a new
/// email (RFC 8621 §4.6 / §4.8: `id`, `blobId`, `threadId`, `size`),
/// read off the record that was stored, so it agrees with `Email/get`.
fn created_email_entry(e: &Email) -> Value {
    json!({
        "id": e.id,
        "blobId": message_blob_id(e),
        "threadId": e.thread_id,
        "size": message_size(e),
    })
}

fn serialize_attachments(e: &Email) -> Vec<Value> {
    e.attachments
        .iter()
        .enumerate()
        .map(|(i, a)| serialize_attachment(e, i, a))
        .collect()
}

fn serialize_attachment(e: &Email, index: usize, a: &Attachment) -> Value {
    let mut obj = Map::new();
    obj.insert(
        "partId".to_string(),
        Value::String(format!("{}:att-{}", e.id, index + 1)),
    );
    obj.insert("blobId".to_string(), Value::String(a.blob_id.clone()));
    obj.insert("size".to_string(), Value::Number(a.size.into()));
    obj.insert("name".to_string(), Value::String(a.name.clone()));
    obj.insert("type".to_string(), Value::String(a.content_type.clone()));
    obj.insert(
        "disposition".to_string(),
        Value::String(a.disposition.as_str().to_string()),
    );
    obj.insert(
        "isInline".to_string(),
        Value::Bool(matches!(a.disposition, Disposition::Inline)),
    );
    obj.insert(
        "cid".to_string(),
        match &a.cid {
            Some(c) => Value::String(c.clone()),
            None => Value::Null,
        },
    );
    Value::Object(obj)
}

fn header_list<'a>(fields: impl IntoIterator<Item = (&'a str, &'a str)>) -> Value {
    Value::Array(
        fields
            .into_iter()
            .map(|(name, value)| json!({ "name": name, "value": value }))
            .collect(),
    )
}

fn serialize_body_structure(e: &Email, entity: &crate::mime::Entity) -> Value {
    use crate::mime::{Kind, Role};

    let mut part = match &entity.kind {
        Kind::Multipart { children, .. } => json!({
            "type": entity.mime_type(),
            "size": entity.body().len(),
            "partId": null,
            "blobId": null,
            "subParts": children.iter().map(|child| serialize_body_structure(e, child)).collect::<Vec<_>>(),
        }),
        Kind::Leaf(leaf) => match leaf.role {
            Role::Attachment(index) => {
                let mut part = serialize_attachment(e, index, &e.attachments[index]);
                part["type"] = json!(entity.mime_type());
                part
            }
            _ if leaf.raw_index.is_some() => raw_body_part(e, leaf),
            role => {
                let (slot, mime, value) = jmap_body_slots(e)[usize::from(role == Role::Html)];
                body_part_leaf(
                    &format!("{}:{slot}", e.id),
                    &format!("blob-{}-{slot}", e.id),
                    mime,
                    i64::try_from(value.map_or(0, str::len)).unwrap_or(i64::MAX),
                )
            }
        },
    };
    part["headers"] = header_list(crate::jmap_headers::split_fields(&String::from_utf8_lossy(
        &entity.mime_header_block(),
    )));
    part
}

fn raw_body_part(e: &Email, leaf: &crate::mime::Leaf) -> Value {
    let index = leaf.raw_index.unwrap_or_default();
    let mime = if leaf.role == crate::mime::Role::Html {
        "text/html"
    } else {
        "text/plain"
    };
    let mut part = body_part_leaf(
        &format!("{}:raw-{index}", e.id),
        &format!("blob-{}-raw-body-{index}", e.id),
        mime,
        i64::try_from(leaf.decoded.len()).unwrap_or(i64::MAX),
    );
    part["charset"] = json!(
        leaf.params
            .iter()
            .find(|(k, _)| k == "CHARSET")
            .map(|(_, v)| v)
    );
    part
}

pub(crate) fn raw_body_blob<'a>(e: &'a Email, blob_id: &str) -> Option<(&'static str, &'a [u8])> {
    let index: u32 = blob_id
        .strip_prefix(&format!("blob-{}-raw-body-", e.id))?
        .parse()
        .ok()?;
    let mut leaves = Vec::new();
    e.raw_mime.as_ref()?.leaves(&mut leaves);
    leaves.into_iter().find_map(|leaf| {
        if leaf.raw_index != Some(index) || leaf.raw_text.is_none() {
            return None;
        }
        let mime = if leaf.role == crate::mime::Role::Html {
            "text/html"
        } else {
            "text/plain"
        };
        Some((mime, leaf.decoded.as_slice()))
    })
}

fn jmap_body_slots(e: &Email) -> [(&'static str, &'static str, Option<&str>); 2] {
    let (text, html) = match e.raw_bytes.as_deref() {
        Some(raw) => (std::str::from_utf8(raw).ok(), None),
        None => (
            e.body
                .text
                .as_deref()
                .or(e.body.html.is_none().then_some("")),
            e.body.html.as_deref(),
        ),
    };
    [("text", "text/plain", text), ("html", "text/html", html)]
}

pub(crate) fn body_blob<'a>(e: &'a Email, id: &str) -> Option<(&'static str, &'a str)> {
    if e.raw_mime.is_some() {
        return None;
    }
    let slot = id
        .strip_prefix("blob-")?
        .strip_prefix(&e.id)?
        .strip_prefix('-')?;
    jmap_body_slots(e)
        .into_iter()
        .find_map(|(name, mime, value)| value.filter(|_| name == slot).map(|value| (mime, value)))
}

fn body_parts_and_values(
    e: &Email,
    fetch_text: bool,
    fetch_html: bool,
    fetch_all: bool,
) -> (Value, Value, Option<Value>) {
    if let Some(root) = &e.raw_mime {
        let mut leaves = Vec::new();
        root.leaves(&mut leaves);
        let mut text = Vec::new();
        let mut html = Vec::new();
        let mut values = Map::new();
        for leaf in leaves {
            let Some(value) = &leaf.raw_text else {
                continue;
            };
            let part = raw_body_part(e, leaf);
            let (list, fetch) = if leaf.role == crate::mime::Role::Html {
                (&mut html, fetch_html)
            } else {
                (&mut text, fetch_text)
            };
            if fetch || fetch_all {
                let index = leaf.raw_index.unwrap_or_default();
                values.insert(
                    format!("{}:raw-{index}", e.id),
                    json!({
                        "value": value,
                        "isEncodingProblem": leaf.is_encoding_problem,
                        "isTruncated": false,
                    }),
                );
            }
            list.push(part);
        }
        return (
            Value::Array(text),
            Value::Array(html),
            (fetch_text || fetch_html || fetch_all).then_some(Value::Object(values)),
        );
    }
    // Bifrost collects each list independently, so each lists only its own type.
    let [(text_slot, text_type, text), (html_slot, html_type, html)] = jmap_body_slots(e);
    let mut body_values = Map::new();
    let mut list = |slot: &str, mime: &str, value: Option<&str>, fetch: bool| -> Value {
        let Some(value) = value else {
            return Value::Array(vec![]);
        };
        let part_id = format!("{}:{slot}", e.id);
        let blob_id = format!("blob-{}-{slot}", e.id);
        let size = i64::try_from(value.len()).unwrap_or(i64::MAX);
        if fetch {
            body_values.insert(
                part_id.clone(),
                json!({
                    "value": value,
                    "isEncodingProblem": false,
                    "isTruncated": false,
                }),
            );
        }
        Value::Array(vec![body_part_leaf(&part_id, &blob_id, mime, size)])
    };
    let text_body = list(text_slot, text_type, text, fetch_text || fetch_all);
    let html_body = list(html_slot, html_type, html, fetch_html || fetch_all);
    let body_values = (fetch_text || fetch_html || fetch_all).then_some(Value::Object(body_values));
    (text_body, html_body, body_values)
}

fn body_part_leaf(part_id: &str, blob_id: &str, mime: &str, size: i64) -> Value {
    json!({
        "partId": part_id,
        "blobId": blob_id,
        "type": mime,
        "size": size,
        "charset": "utf-8",
        "disposition": null,
        "language": null,
        "location": null,
        "subParts": null,
        "headers": [],
        "name": null,
        "cid": null,
    })
}

fn bool_map(ids: &[String]) -> Value {
    let mut m = Map::new();
    for id in ids {
        m.insert(id.clone(), Value::Bool(true));
    }
    Value::Object(m)
}

/// `messageId` / `inReplyTo` / `references`: the fixture stores each
/// msg-id as its header spelling (`<id@host>`); JMAP's parsed MessageIds
/// form drops the angle brackets (RFC 8621 section 4.1.2.5), and the
/// convenience properties are that form of their header.
fn message_ids_or_null(xs: &[String]) -> Value {
    if xs.is_empty() {
        Value::Null
    } else {
        Value::Array(
            xs.iter()
                .map(|s| {
                    let bare = s
                        .trim()
                        .strip_prefix('<')
                        .and_then(|s| s.strip_suffix('>'))
                        .unwrap_or(s.trim());
                    Value::String(bare.to_string())
                })
                .collect(),
        )
    }
}

fn serialize_address(a: &Address) -> Value {
    json!({
        "name": a.name.clone().map(Value::String).unwrap_or(Value::Null),
        "email": a.email,
    })
}

fn serialize_address_list(xs: &[Address]) -> Value {
    if xs.is_empty() {
        Value::Null
    } else {
        Value::Array(xs.iter().map(serialize_address).collect())
    }
}

// ── Thread/get ──────────────────────────────────────────────────────
//
// RFC 8621 §3. A Thread groups every Email that shares a `threadId`;
// the object is `{ id, emailIds }`. Bifrost's JMAP `Account::open`
// probes `Thread/get` during account discovery - before this landed
// the dispatcher returned `unknownMethod` and the account failed to
// open with `Wire(Jmap(UnknownMethod))`, so the whole sync never
// started. The mock derives threads from the fixture's existing
// per-email `thread_id`; there is no separate thread resource to
// author. `state` reuses the fixture-level state token, like the
// other `/get` responses. Reads scope to the request's `accountId`
// so a multi-account fixture's secondary threads don't leak.

/// RFC 8621 §3.1. `ids = null` lists every thread in the account;
/// an explicit id array returns matched threads with unknown ids in
/// `notFound`.
fn thread_get(fixture: &Fixture, args: &Value) -> Result<Value, Value> {
    let account_id = args
        .get("accountId")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            json!({
                "type": "invalidArguments",
                "description": "missing accountId",
            })
        })?;
    if fixture.account(account_id).is_none() {
        return Err(json!({
            "type": "accountNotFound",
            "description": format!("account {account_id:?} not found"),
        }));
    }

    let (list, not_found) = match args.get("ids") {
        None | Some(Value::Null) => {
            // RFC: null = all threads. Distinct threadIds in the
            // account, sorted for byte-stable ordering.
            let mut threads: Vec<&str> = fixture
                .jmap_emails_for(account_id)
                .map(|e| e.thread_id.as_str())
                .collect();
            threads.sort_unstable();
            threads.dedup();
            let all = threads
                .into_iter()
                .map(|tid| serialize_thread(fixture, account_id, tid))
                .collect::<Vec<_>>();
            (Value::Array(all), Value::Array(vec![]))
        }
        Some(Value::Array(requested)) => {
            let mut list = Vec::with_capacity(requested.len());
            let mut not_found = Vec::new();
            for v in requested {
                let Some(tid) = v.as_str() else {
                    return Err(json!({
                        "type": "invalidArguments",
                        "description": "ids must be an array of strings",
                    }));
                };
                if fixture
                    .jmap_emails_for(account_id)
                    .any(|e| e.thread_id == tid)
                {
                    list.push(serialize_thread(fixture, account_id, tid));
                } else {
                    not_found.push(Value::String(tid.to_string()));
                }
            }
            (Value::Array(list), Value::Array(not_found))
        }
        Some(_) => {
            return Err(json!({
                "type": "invalidArguments",
                "description": "ids must be an array or null",
            }));
        }
    };

    let mut out = Map::new();
    out.insert(
        "accountId".to_string(),
        Value::String(account_id.to_string()),
    );
    out.insert(
        "state".to_string(),
        Value::String(fixture.state_for(account_id).to_string()),
    );
    out.insert("list".to_string(), list);
    out.insert("notFound".to_string(), not_found);
    Ok(Value::Object(out))
}

/// One Thread object: `emailIds` are the account's emails in this
/// thread, sorted by `receivedAt` ascending (RFC 8621 §3) with `id`
/// lexicographic as a deterministic tiebreak.
fn serialize_thread(fixture: &Fixture, account_id: &str, thread_id: &str) -> Value {
    let mut emails: Vec<&Email> = fixture
        .jmap_emails_for(account_id)
        .filter(|e| e.thread_id == thread_id)
        .collect();
    emails.sort_by(|a, b| {
        a.received_at
            .cmp(&b.received_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    let email_ids: Vec<Value> = emails.iter().map(|e| Value::String(e.id.clone())).collect();

    let mut obj = Map::new();
    obj.insert("id".to_string(), Value::String(thread_id.to_string()));
    obj.insert("emailIds".to_string(), Value::Array(email_ids));
    Value::Object(obj)
}

// ── Thread/changes ──────────────────────────────────────────────────
//
// RFC 8621 section 3.2. Current bifrost does not drive it (its JMAP delta
// cycle rejects a Thread cursor and derives threads from the Email
// inventory); it is RFC surface kept for completeness.
//
// The mock has no thread-specific change log - threads are derived from
// each email's `thread_id` - so the thread delta is projected from the
// JMAP email visibility each touched email had at both ends of the
// window: a thread whose visible membership appeared is created, one
// that emptied (its last visible email destroyed, or hidden by IMAP
// `\Deleted`) is destroyed, and one that kept a visible member while one
// changed is updated. Served by the shared `changes` handler.

// ── Email/set ───────────────────────────────────────────────────────
//
// RFC 8621 §4.6. The v0 surface is deliberately narrow: it accepts
// the create / update / destroy maps ratatoskr's writeback path
// emits, applies them to the fixture, and bumps the state token so
// `Email/changes` can return a real delta on the next call.
//
// Update patches honour the two property paths ratatoskr touches:
//   - `keywords` (full replace) and `keywords/<name>` (true=add,
//     null=remove). RFC 8621 §4.1.1: keywords are a `String[Boolean]`
//     map. The `unread` synthetic property is *not* exposed - the
//     client toggles `$seen` directly via `keywords`.
//   - `mailboxIds` (full replace) and `mailboxIds/<id>` (true=add,
//     null/false=remove). RFC 8621 §4.1.1: a Set<Id> represented as
//     `String[true]`.
// Patch keys are RFC 6901 pointers (`~1` / `~0` unescaped). A
// structurally malformed patch (not an object, empty token, bad `~`
// escape, one path prefixing another, a pointer below a property the
// Email does not have or below a keyword / mailbox boolean) is
// `notUpdated[<id>] = invalidPatch`. A well-formed patch naming any
// other property (unknown, or immutable per RFC 8621 §4) or carrying a
// wrongly-typed value is `invalidProperties` naming the properties.
//
// So is any mutation that would leave an email in NO mailbox, whether
// it arrives as a full replace (`mailboxIds: {}` / all-`false`) or as
// the per-key form dropping the last membership. RFC 8621 has no All
// Mail, so that is not a representable state; see
// `apply_email_patch` for the rule and for why the Gmail listener
// answers the same shape with an archive instead.
//
// Create / destroy are full-replace and ID-removal respectively;
// they round-trip through `Email/changes` with no extra trickery.

fn email_set(
    fixture: &mut Fixture,
    args: &Value,
    created: &mut CreatedIds,
) -> Result<Value, Value> {
    let account_id = require_account(fixture, args)?.to_string();
    if let Some(if_in_state) = args.get("ifInState").and_then(Value::as_str)
        && if_in_state != fixture.state_for(&account_id)
    {
        return Err(json!({
            "type": "stateMismatch",
            "description": format!(
                "ifInState {if_in_state:?} does not match current state {:?}",
                fixture.state_for(&account_id),
            ),
        }));
    }
    let creates = args
        .get("create")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let updates = args
        .get("update")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let destroys = destroy_ids(args)?;

    let mut created_out = Map::new();
    let mut not_created = Map::new();
    let mut updated_out = Map::new();
    let mut not_updated = Map::new();
    let mut destroyed_out: Vec<String> = Vec::new();
    let mut not_destroyed = Map::new();

    // Capture this account's state token before and after the
    // mutation: the aggregate `Transition` reports the *primary*
    // account's tokens, so a write against a secondary account must
    // read its own per-account token through `state_for`.
    let old_state = fixture.state_for(&account_id).to_string();
    fixture.mutate(|fix| {
        let mut diff = crate::fixture::MutationDiff::default();

        // Creates: assign a server id and append. Default field
        // values are filled from the fixture's existing rendering
        // (zero-length subject, empty body, no attachments) so
        // tests that round-trip a brand-new email can rely on a
        // stable shape.
        for (client_id, body) in &creates {
            match build_email_from_create(fix, SetScope::new(&account_id, created), body) {
                Ok((server_id, email)) => {
                    created_out.insert(client_id.clone(), created_email_entry(&email));
                    let mailboxes = email.mailbox_ids.clone();
                    fix.emails.push(email);
                    for mb in &mailboxes {
                        fix.assign_uid(mb, server_id.clone());
                    }
                    diff.email_created.push(server_id.clone());
                    created.insert(client_id, &server_id);
                }
                Err(err) => {
                    not_created.insert(client_id.clone(), err);
                }
            }
        }

        // Updates: locate by (accountId, id) - RFC 8620 §5.3 scopes
        // every id to the request's account, so another account's email
        // is `notFound` here exactly as it is to `Email/get` - apply the
        // patch to a clone, and swap the clone in only on success so a
        // rejection leaves no partial mutation. Build the id -> idx map
        // once; per-update `position` would otherwise be O(U · N). A
        // message hidden from JMAP by IMAP `\Deleted` is `notFound` too.
        let scope = SetScope::new(&account_id, created);
        let id_to_idx: std::collections::HashMap<String, usize> = fix
            .emails
            .iter()
            .enumerate()
            .filter(|(_, e)| e.account_id == account_id && e.jmap_visible())
            .map(|(i, e)| (e.id.clone(), i))
            .collect();
        for (raw_id, patch) in &updates {
            let Some((id, idx)) = scope
                .record_id(raw_id)
                .and_then(|id| id_to_idx.get(&id).map(|&idx| (id, idx)))
            else {
                not_updated.insert(raw_id.clone(), set_error("notFound", "no such email"));
                continue;
            };
            if patch_sets_deleted_keyword(patch) {
                not_updated.insert(id, deleted_keyword_refusal());
                continue;
            }
            let old_mailboxes = fix.emails[idx].mailbox_ids.clone();
            let mut clone = fix.emails[idx].clone();
            match apply_email_patch(fix, scope, &mut clone, patch) {
                Ok(()) => {
                    let new_mailboxes = clone.mailbox_ids.clone();
                    fix.emails[idx] = clone;
                    fix.sync_mailbox_uids(&id, &old_mailboxes, &new_mailboxes);
                    diff.email_updated.push(id.clone());
                    updated_out.insert(id, Value::Null);
                }
                // Keyed by the resolved server id: `#x` is request-side
                // reference syntax, not an `Id`.
                Err(err) => {
                    not_updated.insert(id, err);
                }
            }
        }

        // Destroys: resolve each entry within the account, snapshot
        // mailbox memberships + owning account for every id about to
        // drop, then a single-pass retain. Walking the request
        // `destroys` afterwards preserves response order. The account
        // snapshot lands in `email_destroyed_accounts` so the
        // per-account `Email/changes` walker can filter tombstones.
        let resolved: Vec<(&String, Option<String>)> = destroys
            .iter()
            .map(|raw| (raw, scope.record_id(raw)))
            .collect();
        let destroy_set: std::collections::HashSet<&str> = resolved
            .iter()
            .filter_map(|(_, id)| id.as_deref())
            .collect();
        let memberships: std::collections::HashMap<String, Vec<String>> = fix
            .emails
            .iter()
            .filter(|e| {
                e.account_id == account_id
                    && e.jmap_visible()
                    && destroy_set.contains(e.id.as_str())
            })
            .map(|e| (e.id.clone(), e.mailbox_ids.clone()))
            .collect();
        fix.emails
            .retain(|e| !(e.account_id == account_id && memberships.contains_key(&e.id)));
        let mut done: std::collections::HashSet<String> = std::collections::HashSet::new();
        for (raw, id) in resolved {
            match id.and_then(|id| memberships.get(&id).map(|m| (id, m))) {
                Some((id, mailboxes)) if done.insert(id.clone()) => {
                    for mb in mailboxes {
                        fix.retire_uid(mb, &id);
                    }
                    diff.email_destroyed.push(id.clone());
                    diff.email_destroyed_accounts.push(account_id.clone());
                    destroyed_out.push(id);
                }
                _ => {
                    not_destroyed.insert(raw.clone(), set_error("notFound", "no such email"));
                }
            }
        }

        diff
    });
    let new_state = fixture.state_for(&account_id).to_string();

    Ok(set_response(
        &account_id,
        &old_state,
        &new_state,
        created_out,
        not_created,
        updated_out,
        not_updated,
        destroyed_out,
        not_destroyed,
    ))
}

fn build_email_from_create(
    fix: &mut Fixture,
    scope: SetScope<'_>,
    body: &Value,
) -> Result<(String, Email), Value> {
    let body = body
        .as_object()
        .ok_or_else(|| set_error("invalidProperties", "create body must be an object"))?;
    // RFC 8620 section 5.3: a property the server does not recognise, or
    // one the server sets, is `invalidProperties` naming it - never a
    // silent drop. `header:*` properties are validated below.
    let unknown: Vec<&str> = body
        .keys()
        .map(String::as_str)
        .filter(|k| !k.starts_with("header:") && !EMAIL_CREATE_PROPERTIES.contains(k))
        .collect();
    if !unknown.is_empty() {
        return Err(set_error_with_properties(
            "invalidProperties",
            &format!(
                "properties not settable on an Email create: {}",
                unknown.join(", ")
            ),
            &unknown,
        ));
    }
    let mut projected = None;
    let mut extra_headers = Vec::new();
    for (prop, value) in body {
        if let Some((key, decode)) = crate::jmap_headers::carried_property(prop) {
            let raw = value
                .as_str()
                .filter(|raw| crate::jmap_headers::safe_raw_value(raw))
                .ok_or_else(|| invalid_property(prop, "expected one safe raw field value"))?;
            let projected = projected.get_or_insert_with(|| body.clone());
            if projected.insert(key.to_string(), decode(raw)).is_some() {
                return Err(invalid_property(
                    prop,
                    "header given by more than one property",
                ));
            }
            projected.remove(prop);
            let name = prop.trim_start_matches("header:");
            extra_headers.push((name.to_string(), raw.to_string()));
        }
    }
    let body = projected.as_ref().unwrap_or(body);
    let mailbox_ids = create_mailbox_ids(fix, scope, body)?;
    let keywords = create_keywords(body)?;
    // Determinism: a create-into-empty-fixture must produce the
    // same timestamp every run. The fixture has no clock; we anchor
    // to a fixed epoch so byte-stable transcripts hold even when
    // the create path fires from a fresh fixture.
    let received_at = match body.get("receivedAt") {
        None | Some(Value::Null) => fix
            .emails
            .iter()
            .map(|e| e.received_at)
            .max()
            .unwrap_or_else(|| {
                "2026-01-01T00:00:00Z"
                    .parse::<jiff::Timestamp>()
                    .expect("hardcoded RFC3339")
            }),
        Some(v) => v
            .as_str()
            .and_then(|s| crate::timeutil::parse_utc_date(s).ok())
            .ok_or_else(|| invalid_property("receivedAt", "receivedAt must be a UTCDate"))?,
    };
    let sent_at = match body.get("sentAt") {
        None | Some(Value::Null) => received_at,
        Some(v) => v
            .as_str()
            .and_then(|s| crate::timeutil::parse_wire_instant(s).ok())
            .ok_or_else(|| invalid_property("sentAt", "sentAt must be a Date"))?,
    };
    // The new email lives in the request's account; every mailbox it
    // names was checked to belong there by `create_mailbox_ids`.
    let account_id = scope.account_id.to_string();
    // Project the structured compose properties bifrost's client-send path
    // sets on the `Email/set` create (RFC 8621 section 4.6): subject, the
    // address lists, the threading ids, `sentAt`, `sender`, the body and
    // any `header:*` field. Every one reaches the assembled message, so
    // `Email/get`, IMAP `BODY[]`, the blob and Graph read back what was
    // written.
    let subject = match body.get("subject") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.contains(['\r', '\n', '\0']) => Some(s.clone()),
        Some(_) => {
            return Err(invalid_property(
                "subject",
                "subject must be a single-line string",
            ));
        }
    };
    let from = create_address_list(body, "from")?;
    let to = create_address_list(body, "to")?;
    let cc = create_address_list(body, "cc")?;
    let bcc = create_address_list(body, "bcc")?;
    let reply_to = create_address_list(body, "replyTo")?;
    let sender = create_address_list(body, "sender")?;
    let message_id = create_message_ids(body, "messageId")?;
    let in_reply_to = create_message_ids(body, "inReplyTo")?;
    let references = create_message_ids(body, "references")?;
    if !sender.is_empty()
        && !extra_headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("Sender"))
    {
        let raw = sender
            .iter()
            .map(|a| json!({ "name": a.name, "email": a.email }))
            .collect::<Vec<_>>();
        let (_, mut raws) =
            crate::jmap_headers::encode_create("header:X:asAddresses", &Value::Array(raw))
                .expect("a header property")
                .map_err(|why| invalid_property("sender", &why))?;
        extra_headers.extend(raws.drain(..).map(|r| ("Sender".to_string(), r)));
    }
    // RFC 8621 section 4.6: one header field may not be given by two
    // properties (two forms of one name, or `:all` plus a single form).
    let mut header_names: Vec<String> =
        extra_headers.iter().map(|(name, _)| name.clone()).collect();
    for (prop, value) in body.iter().filter(|(k, _)| k.starts_with("header:")) {
        let (name, raws) = crate::jmap_headers::encode_create(prop, value)
            .expect("starts with header:")
            .map_err(|why| invalid_property(prop, &why))?;
        if header_names.iter().any(|n| n.eq_ignore_ascii_case(&name)) {
            return Err(invalid_property(
                prop,
                &format!("{prop}: the {name} header is given by more than one property"),
            ));
        }
        header_names.push(name.clone());
        extra_headers.extend(raws.into_iter().map(|r| (name.clone(), r)));
    }
    let (stored_body, attachments) = create_body(fix, scope.account_id, body)?;
    let server_id = fix.mint_email_id();
    // RFC 8621 section 4.6: a create that gives no Message-ID gets one
    // from the server. Derived from the minted id, which is never
    // reissued within a fixture lifetime, so it is unique among
    // generated ids and byte-stable across runs; `.invalid` (RFC 2606)
    // keeps it from naming a real host.
    let message_id = if message_id.is_empty() {
        vec![format!("<{server_id}@saehrimnir.invalid>")]
    } else {
        message_id
    };

    let email = Email {
        id: server_id.clone(),
        account_id,
        thread_id: server_id.clone(),
        mailbox_ids,
        keywords,
        received_at,
        sent_at,
        from,
        to,
        cc,
        bcc,
        reply_to,
        subject,
        preview: None,
        message_id,
        in_reply_to,
        references,
        has_attachment: !attachments.is_empty(),
        body: stored_body,
        attachments,
        raw_bytes: None,
        raw_mime: None,
        import_blob_id: None,
        extra_headers,
        reaction_type: None,
        gmail_category: None,
        graph_extended_properties: Vec::new(),
        reaction_count: None,
    };
    Ok((server_id, with_reply_thread(fix, email)))
}

/// Parse the nullable destroy list before any writes in a set call.
pub(crate) fn destroy_ids(args: &Value) -> Result<Vec<String>, Value> {
    parse_destroy_ids(args, "destroy")
}

pub(crate) fn parse_destroy_ids(args: &Value, argument: &str) -> Result<Vec<String>, Value> {
    // An invalid array member has no Id to key a notDestroyed error by.
    args.get(argument)
        .filter(|value| !value.is_null())
        .map(|value| serde_json::from_value(value.clone()))
        .transpose()
        .map(Option::unwrap_or_default)
        .map_err(|_| {
            json!({
                "type": "invalidArguments",
                "description": format!("{argument} must be an array of ids or null"),
            })
        })
}

/// `threadId` is server-set (RFC 8621 section 4.1.1): a created or
/// imported reply joins the thread its headers name.
fn with_reply_thread(fix: &Fixture, mut email: Email) -> Email {
    if let Some(thread) = fix.reply_thread(&email) {
        email.thread_id = thread;
    }
    email
}

/// The non-`header:*` properties an `Email/set` create accepts. The body
/// properties are read by [`create_body`]: bifrost sends `bodyStructure`
/// and `bodyValues` on every create.
const EMAIL_CREATE_PROPERTIES: &[&str] = &[
    "mailboxIds",
    "keywords",
    "receivedAt",
    "sentAt",
    "messageId",
    "inReplyTo",
    "references",
    "sender",
    "from",
    "to",
    "cc",
    "bcc",
    "replyTo",
    "subject",
    "bodyStructure",
    "bodyValues",
    "textBody",
    "htmlBody",
    "attachments",
];

/// A create's `EmailAddress[]` property, each entry `{ name, email }` with
/// no line break in either part (they are rendered into header fields).
fn create_address_list(body: &Map<String, Value>, key: &str) -> Result<Vec<Address>, Value> {
    let entries = match body.get(key) {
        None | Some(Value::Null) => return Ok(vec![]),
        Some(Value::Array(entries)) => entries,
        Some(_) => return Err(invalid_property(key, &format!("{key} must be an array"))),
    };
    let bad = || {
        invalid_property(
            key,
            &format!("{key} entries must be single-line EmailAddresses"),
        )
    };
    let clean = |s: &str| !s.contains(['\r', '\n', '\0']);
    entries
        .iter()
        .map(|entry| {
            let email = entry
                .get("email")
                .and_then(Value::as_str)
                .filter(|e| clean(e))
                .ok_or_else(bad)?;
            let name = match entry.get("name") {
                None | Some(Value::Null) => None,
                Some(Value::String(n)) if clean(n) => Some(n.clone()),
                Some(_) => return Err(bad()),
            };
            Ok(Address {
                name,
                email: email.to_string(),
            })
        })
        .collect()
}

/// A create's `String[]` message-id property (`messageId` / `inReplyTo`
/// / `references`): JMAP ids come without angle brackets (RFC 8621
/// section 4.1.2.5); they are stored bracketed, the fixture's own
/// spelling, which the header renderer writes verbatim.
fn create_message_ids(body: &Map<String, Value>, key: &str) -> Result<Vec<String>, Value> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(vec![]),
        Some(Value::Array(ids)) => ids
            .iter()
            .map(|id| {
                id.as_str()
                    .filter(|s| !s.is_empty() && !s.contains(['\r', '\n', '\0', '<', '>', ' ']))
                    .map(|s| format!("<{s}>"))
                    .ok_or_else(|| {
                        invalid_property(key, &format!("{key} entries must be bare message ids"))
                    })
            })
            .collect(),
        Some(_) => Err(invalid_property(key, &format!("{key} must be an array"))),
    }
}

/// The `mailboxIds` of an `Email/set` create or `Email/import` entry.
///
/// RFC 8621 §4.6: `mailboxIds` is required and must place the new Email
/// somewhere. Absent is `invalidProperties` for the missing property;
/// present-but-empty (or all-`false`) is `invalidProperties` for the same
/// reason an update cannot empty it - see `empty_mailbox_ids_error`. Every
/// member resolves through the scope (a `#creationId` key names a mailbox
/// created earlier in the request) and must be a mailbox of the request's
/// account: an email straddling two accounts is not representable.
fn create_mailbox_ids(
    fix: &Fixture,
    scope: SetScope<'_>,
    body: &Map<String, Value>,
) -> Result<Vec<String>, Value> {
    let raw = strict_bool_set(
        body.get("mailboxIds")
            .and_then(Value::as_object)
            .ok_or_else(|| invalid_property("mailboxIds", "missing mailboxIds"))?,
        "mailboxIds",
    )?;
    let mut mailbox_ids: Vec<String> = Vec::with_capacity(raw.len());
    for key in &raw {
        let id = scope.mailbox(fix, key, "mailboxIds")?;
        if !mailbox_ids.contains(&id) {
            mailbox_ids.push(id);
        }
    }
    if mailbox_ids.is_empty() {
        return Err(empty_mailbox_ids_error());
    }
    Ok(mailbox_ids)
}

fn create_keywords(body: &Map<String, Value>) -> Result<Vec<String>, Value> {
    let keywords = body
        .get("keywords")
        .and_then(Value::as_object)
        .map_or_else(|| Ok(Vec::new()), |m| strict_bool_set(m, "keywords"))?;
    if keywords.iter().any(|k| is_imap_deleted_keyword(k)) {
        return Err(deleted_keyword_refusal());
    }
    Ok(keywords)
}

/// Parse a JMAP `Set` property serialized as an `Id[Boolean]` /
/// `String[Boolean]` map (RFC 8620 §1.2, RFC 8621 §4.1.1) into its
/// members. A key mapped to `false` is not a member, so an
/// all-`false` map collapses to the empty set exactly like `{}` - callers
/// that require a non-empty result (`mailboxIds` everywhere) check
/// afterwards, so `{}` and `{"mbx-x": false}` land on the same error
/// instead of one of them silently manufacturing a membership; any
/// other value type is a malformed record (`invalidProperties`), not a
/// silently dropped key.
fn strict_bool_set(map: &Map<String, Value>, prop: &str) -> Result<Vec<String>, Value> {
    let mut out = Vec::new();
    for (key, value) in map {
        // `null` is a PATCH removal encoding (`mailboxIds/<id>: null`),
        // not a value a whole map may hold.
        match value.as_bool() {
            Some(true) => out.push(key.clone()),
            Some(false) => {}
            None => {
                return Err(invalid_property(
                    prop,
                    &format!("{prop}/{key} must be true or false"),
                ));
            }
        }
    }
    Ok(out)
}

/// The fixture keyword that spells IMAP `\Deleted`. RFC 8621 section
/// 4.1.1: JMAP has no such keyword, and a message carrying it MUST NOT
/// be visible over JMAP (see `Fixture::jmap_emails_for`). So a JMAP
/// write may not set it either: here it would not be a user keyword
/// `$deleted` but IMAP `\Deleted`, hiding the message from the writer.
/// Keywords compare case-insensitively.
pub(crate) fn is_imap_deleted_keyword(keyword: &str) -> bool {
    keyword.eq_ignore_ascii_case(crate::fixture::IMAP_DELETED_KEYWORD)
}

pub(crate) fn deleted_keyword_refusal() -> Value {
    invalid_property(
        "keywords",
        "$deleted is IMAP \\Deleted here, which JMAP does not expose (RFC 8621 section 4.1.1)",
    )
}

/// Whether an `Email/set` update patch sets the `\Deleted` keyword,
/// through the whole `keywords` map or a `keywords/<name>` path.
pub(crate) fn patch_sets_deleted_keyword(patch: &Value) -> bool {
    let Some(patch) = patch.as_object() else {
        return false;
    };
    patch.iter().any(|(path, value)| {
        if path == "keywords" {
            value.as_object().is_some_and(|m| {
                m.iter()
                    .any(|(k, v)| is_imap_deleted_keyword(k) && v.as_bool() == Some(true))
            })
        } else {
            path.strip_prefix("keywords/").is_some_and(|k| {
                is_imap_deleted_keyword(&k.replace("~1", "/").replace("~0", "~"))
                    && value.as_bool() == Some(true)
            })
        }
    })
}

/// One leaf of an `Email/set` create's body (RFC 8621 section 4.1.4
/// `EmailBodyPart`), as far as the create path reads it.
struct CreateLeaf<'a> {
    raw_headers: Vec<(&'a str, &'a str)>,
    charset: Option<&'a str>,
    part_id: Option<&'a str>,
    blob_id: Option<&'a str>,
    content_type: Option<&'a str>,
    disposition: Option<&'a str>,
    name: Option<&'a str>,
    cid: Option<&'a str>,
}

impl<'a> CreateLeaf<'a> {
    fn read(part: &'a Value, prop: &str) -> Result<Self, Value> {
        let obj = part
            .as_object()
            .ok_or_else(|| invalid_property(prop, &format!("{prop} parts must be objects")))?;
        let mut raw_headers: Vec<(&str, &str)> = Vec::new();
        for (key, value) in obj {
            if [
                "partId",
                "blobId",
                "type",
                "disposition",
                "name",
                "cid",
                "charset",
            ]
            .contains(&key.as_str())
            {
                continue;
            }
            let header = key.strip_prefix("header:").filter(|name| {
                ["Content-Type", "Content-Disposition", "Content-ID"]
                    .iter()
                    .any(|known| name.eq_ignore_ascii_case(known))
            });
            if let (Some(name), Some(raw)) = (header, value.as_str())
                && crate::jmap_headers::safe_raw_value(raw)
                && !raw_headers
                    .iter()
                    .any(|(seen, _)| seen.eq_ignore_ascii_case(name))
            {
                raw_headers.push((name, raw.trim()));
            } else {
                return Err(invalid_property(
                    prop,
                    &format!("{prop} leaf property {key:?} cannot be stored"),
                ));
            }
        }
        let s = |k: &str| -> Result<Option<&'a str>, Value> {
            match obj.get(k) {
                None | Some(Value::Null) => Ok(None),
                // Every one of these is rendered into a MIME header.
                Some(Value::String(v)) if !v.contains(['\r', '\n', '\0']) => Ok(Some(v.as_str())),
                Some(_) => Err(invalid_property(
                    prop,
                    &format!("{prop} part {k} must be a single-line string or null"),
                )),
            }
        };
        let leaf = Self {
            raw_headers,
            charset: s("charset")?,
            part_id: s("partId")?,
            blob_id: s("blobId")?,
            content_type: s("type")?,
            disposition: s("disposition")?,
            name: s("name")?,
            cid: s("cid")?,
        };
        // RFC 8621 section 4.6: a leaf's content is given by exactly one of
        // `partId` (a `bodyValues` entry) and `blobId`.
        if leaf.part_id.is_some() == leaf.blob_id.is_some() {
            return Err(invalid_property(
                prop,
                &format!("{prop} leaf parts need exactly one of partId and blobId"),
            ));
        }
        Ok(leaf)
    }

    fn content_type_header(&self) -> Option<&'a str> {
        self.raw_headers
            .iter()
            .find_map(|(name, value)| name.eq_ignore_ascii_case("Content-Type").then_some(*value))
    }

    fn is_mixed_attachment(&self) -> bool {
        self.blob_id.is_some()
            && (self.disposition.is_some()
                || self.name.is_some()
                || self.cid.is_some()
                || self.raw_headers.iter().any(|(name, _)| {
                    name.eq_ignore_ascii_case("Content-Disposition")
                        || name.eq_ignore_ascii_case("Content-ID")
                })
                || self
                    .content_type_header()
                    .or(self.content_type)
                    .is_none_or(|ty| {
                        let media = ty.split(';').next().unwrap_or("").trim();
                        !["text/plain", "text/html"]
                            .iter()
                            .any(|text| media.eq_ignore_ascii_case(text))
                    }))
    }

    fn carries_attachment(&self, source: &Attachment) -> bool {
        if self.content_type.is_some()
            || self.name.is_some()
            || self.disposition.is_some()
            || self.cid.is_some()
            || self.charset.is_some()
        {
            return false;
        }
        let headers = crate::mime::attachment_headers(source);
        let expected = headers
            .iter()
            .filter(|(name, _)| name != "Content-Transfer-Encoding");
        expected.clone().count() == self.raw_headers.len()
            && expected.into_iter().all(|(name, value)| {
                self.raw_headers.iter().any(|(raw_name, raw)| {
                    raw_name.eq_ignore_ascii_case(name) && *raw == value.trim()
                })
            })
    }
}

const BS: &str = "bodyStructure";

/// A `bodyStructure` node's `subParts`, or `None` for a leaf. A
/// multipart node carries its children only: content (`partId` /
/// `blobId`) on it is refused rather than skipped.
fn create_sub_parts(part: &Value) -> Result<Option<&Vec<Value>>, Value> {
    match part.get("subParts") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(subs)) => {
            if ["partId", "blobId"]
                .iter()
                .any(|k| part.get(*k).is_some_and(|v| !v.is_null()))
            {
                return Err(invalid_property(
                    BS,
                    "a bodyStructure part with subParts may not carry partId or blobId",
                ));
            }
            // A multipart is rendered from its subtype alone, so it may
            // carry nothing else: no other property, no type parameter.
            let obj = part.as_object().map(Map::keys).into_iter().flatten();
            if let Some(k) = obj
                .into_iter()
                .find(|k| !["type", "subParts", "partId", "blobId"].contains(&k.as_str()))
            {
                return Err(invalid_property(
                    BS,
                    &format!("multipart property {k:?} cannot be stored"),
                ));
            }
            if part
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|t| t.contains(';'))
            {
                return Err(invalid_property(
                    BS,
                    "a multipart type parameter cannot be stored",
                ));
            }
            Ok(Some(subs))
        }
        Some(_) => Err(invalid_property(
            BS,
            "bodyStructure subParts must be an array",
        )),
    }
}

/// Whether a multipart node's `type` is `multipart/<subtype>`.
fn create_multipart_is(part: &Value, subtype: &str) -> bool {
    part.get("type")
        .and_then(Value::as_str)
        .and_then(|t| t.split(';').next())
        .is_some_and(|t| {
            t.trim()
                .eq_ignore_ascii_case(&format!("multipart/{subtype}"))
        })
}

/// A body leaf's slot: the plain or the HTML representation. A body
/// leaf is given by `partId` (a `bodyValues` entry) and is `text/plain`
/// or `text/html` (an omitted `type` is `default`), with no parameter
/// but `charset=utf-8`: anything else could not be served back as it
/// came.
fn create_body_slot(leaf: &CreateLeaf<'_>, prop: &str, default: &str) -> Result<bool, Value> {
    let header = leaf.content_type_header();
    if leaf.raw_headers.len() > usize::from(header.is_some())
        || (header.is_some() && leaf.content_type.is_some())
        || leaf
            .charset
            .is_some_and(|charset| !charset.eq_ignore_ascii_case("utf-8"))
        || leaf.disposition.is_some()
        || leaf.name.is_some()
        || leaf.cid.is_some()
    {
        return Err(invalid_property(
            prop,
            "body leaf metadata cannot be stored",
        ));
    }
    let ct = header.or(leaf.content_type).unwrap_or(default);
    let mut pieces = ct.split(';');
    let main = pieces.next().unwrap_or("").trim();
    let plain = if main.eq_ignore_ascii_case("text/plain") {
        true
    } else if main.eq_ignore_ascii_case("text/html") {
        false
    } else {
        return Err(invalid_property(
            prop,
            &format!("body leaf type {main:?} is not text/plain or text/html"),
        ));
    };
    for param in pieces {
        let (k, v) = param.split_once('=').unwrap_or((param, ""));
        if !(k.trim().eq_ignore_ascii_case("charset")
            && v.trim().trim_matches('"').eq_ignore_ascii_case("utf-8"))
        {
            return Err(invalid_property(
                prop,
                &format!(
                    "body leaf type parameter {:?} cannot be stored",
                    param.trim()
                ),
            ));
        }
    }
    Ok(plain)
}

/// The body core is a plain or HTML leaf, or an alternative of plain then HTML.
fn create_core(part: &Value) -> Result<[Option<CreateLeaf<'_>>; 2], Value> {
    match create_sub_parts(part)? {
        None => {
            let leaf = CreateLeaf::read(part, BS)?;
            let plain = create_body_slot(&leaf, BS, "text/plain")?;
            Ok(if plain {
                [Some(leaf), None]
            } else {
                [None, Some(leaf)]
            })
        }
        Some(subs) if create_multipart_is(part, "alternative") => {
            if let [p, h] = subs.as_slice() {
                let plain = CreateLeaf::read(p, BS)?;
                let html = CreateLeaf::read(h, BS)?;
                if create_body_slot(&plain, BS, "text/plain")?
                    && !create_body_slot(&html, BS, "text/plain")?
                {
                    return Ok([Some(plain), Some(html)]);
                }
            }
            Err(invalid_property(
                BS,
                "multipart/alternative must hold a text/plain leaf then a text/html leaf",
            ))
        }
        Some(_) => Err(invalid_property(
            BS,
            "the body must be a text leaf or multipart/alternative of plain then HTML",
        )),
    }
}

/// The body of an `Email/set` create: the stored [`Body`] and the
/// attachments.
///
/// RFC 8621 section 4.6: the body comes either as `bodyStructure` (what
/// bifrost's `build_body` sends) or as the flat `textBody` / `htmlBody`
/// / `attachments` lists, never both. Either way it must have a shape
/// the stored `Body` serves back unchanged, so a create stores it whole
/// or is refused - never flattened:
///
/// - `bodyStructure` is a body core (a text/plain or text/html leaf, or
///   `multipart/alternative` of plain then HTML), or a
///   `multipart/mixed` whose first child is that core and whose
///   remaining children are `blobId` attachment leaves (a mixed whose
///   first child is an attachment has no body). The role of a
///   leaf comes from its place in that tree, not its type, so a
///   `text/html` attachment stays an attachment.
/// - the flat form takes at most one `textBody` part (text/plain) and
///   one `htmlBody` part (text/html), each by `partId`.
///
/// Every `blobId` attachment leaf becomes an [`Attachment`], its bytes
/// resolved from this account's `Blob/upload` store or an attachment of
/// one of its emails JMAP can see; every unresolvable id is named in
/// one `blobNotFound` (`notFound`) before anything is written.
fn create_body(
    fix: &Fixture,
    account_id: &str,
    body: &Map<String, Value>,
) -> Result<(Body, Vec<Attachment>), Value> {
    let given = |k: &str| body.get(k).is_some_and(|v| !v.is_null());
    let slots;
    let mut blob_leaves: Vec<CreateLeaf<'_>> = Vec::new();
    if given(BS) {
        if let Some(flat) = ["textBody", "htmlBody", "attachments"]
            .into_iter()
            .find(|k| given(k))
        {
            return Err(invalid_property(
                flat,
                &format!("{flat} may not be given alongside bodyStructure"),
            ));
        }
        let root = &body[BS];
        match create_sub_parts(root)? {
            Some(subs) if create_multipart_is(root, "mixed") => {
                let mut rest = subs.iter();
                slots = match subs.first() {
                    Some(core)
                        if create_sub_parts(core)?.is_some()
                            || !CreateLeaf::read(core, BS)?.is_mixed_attachment() =>
                    {
                        rest.next();
                        create_core(core)?
                    }
                    _ => [None, None],
                };
                for sub in rest {
                    if create_sub_parts(sub)?.is_some() {
                        return Err(invalid_property(
                            BS,
                            "multipart/mixed may nest only the body core, as its first child",
                        ));
                    }
                    let leaf = CreateLeaf::read(sub, BS)?;
                    if leaf.blob_id.is_none() {
                        return Err(invalid_property(
                            BS,
                            "a multipart/mixed child after the body must be a blobId attachment",
                        ));
                    }
                    blob_leaves.push(leaf);
                }
            }
            _ => slots = create_core(root)?,
        }
    } else {
        let mut flat_slots = [None, None];
        for (i, key) in ["textBody", "htmlBody"].into_iter().enumerate() {
            let parts = match body.get(key) {
                None | Some(Value::Null) => continue,
                Some(Value::Array(parts)) => parts,
                Some(_) => return Err(invalid_property(key, &format!("{key} must be an array"))),
            };
            if parts.len() > 1 {
                return Err(invalid_property(
                    key,
                    &format!("{key} may hold at most one part; the mock stores one {key}"),
                ));
            }
            for part in parts {
                let leaf = CreateLeaf::read(part, key)?;
                if leaf.blob_id.is_some() {
                    return Err(invalid_property(
                        key,
                        &format!("{key} parts must reference bodyValues by partId"),
                    ));
                }
                // An explicit type must agree with the list's role, or
                // the content would be relabelled.
                let role = if i == 0 { "text/plain" } else { "text/html" };
                let plain = create_body_slot(&leaf, key, role)?;
                if plain != (i == 0) {
                    return Err(invalid_property(
                        key,
                        &format!("{key} parts must be {role}"),
                    ));
                }
                flat_slots[i] = Some(leaf);
            }
        }
        slots = flat_slots;
        match body.get("attachments") {
            None | Some(Value::Null) => {}
            Some(Value::Array(parts)) => {
                for part in parts {
                    let leaf = CreateLeaf::read(part, "attachments")?;
                    if leaf.blob_id.is_none() {
                        return Err(invalid_property(
                            "attachments",
                            "attachments parts must carry a blobId",
                        ));
                    }
                    blob_leaves.push(leaf);
                }
            }
            Some(_) => {
                return Err(invalid_property(
                    "attachments",
                    "attachments must be an array",
                ));
            }
        }
    }
    let values = match body.get("bodyValues") {
        None | Some(Value::Null) => None,
        Some(Value::Object(values)) => Some(values),
        Some(_) => {
            return Err(invalid_property(
                "bodyValues",
                "bodyValues must be an object",
            ));
        }
    };
    let mut not_found = Vec::new();
    let mut value_of =
        |leaf: Option<CreateLeaf<'_>>, expected_type: &str| -> Result<Option<String>, Value> {
            let Some(leaf) = leaf else {
                return Ok(None);
            };
            if let Some(blob_id) = leaf.blob_id {
                let mut emails = fix.jmap_emails_for(account_id);
                let resolved = emails.find_map(|email| {
                    let (mime, value) = body_blob(email, blob_id)?;
                    Some((email, mime, value))
                });
                let Some((email, mime, value)) = resolved else {
                    remember_missing_blob(&mut not_found, blob_id);
                    return Ok(None);
                };
                if email.raw_bytes.is_some() || mime != expected_type {
                    return Err(invalid_property(
                        BS,
                        "blob must be a structured body leaf of the requested type",
                    ));
                }
                if emails.any(|email| body_blob(email, blob_id).is_some())
                    || fix.uploaded_blob(account_id, blob_id).is_some()
                    || fix.jmap_emails_for(account_id).any(|email| {
                        blob_id == message_blob_id(email)
                            || email
                                .attachments
                                .iter()
                                .any(|attachment| attachment.blob_id == blob_id)
                    })
                {
                    return Err(invalid_property(
                        BS,
                        "body blobId is ambiguous in this account",
                    ));
                }
                return Ok(Some(value.to_string()));
            }
            let part_id = leaf.part_id.expect("a non-blob leaf carries a partId");
            values
                .and_then(|v| v.get(part_id))
                .and_then(|v| v.get("value"))
                .and_then(Value::as_str)
                .map(|s| Some(s.to_string()))
                .ok_or_else(|| {
                    invalid_property(
                        "bodyValues",
                        &format!("partId {part_id:?} has no bodyValues entry"),
                    )
                })
        };
    let [plain, html] = slots;
    let stored_body = Body {
        text: value_of(plain, "text/plain")?,
        html: value_of(html, "text/html")?,
    };
    let mut attachments = Vec::with_capacity(blob_leaves.len());
    for leaf in &blob_leaves {
        let blob_id = leaf.blob_id.expect("a blob leaf carries a blobId");
        let uploaded = fix.uploaded_blob(account_id, blob_id);
        let mut candidates = fix
            .jmap_emails_for(account_id)
            .flat_map(|e| e.attachments.iter())
            .filter(|a| a.blob_id == blob_id);
        let stored = candidates.next();
        // The download route resolves an attachment id by scanning the
        // account's emails, so an upload id that an authored attachment
        // already uses for other bytes (a fixture may author
        // `uploadblob-1`) would store one content and serve another.
        if let (Some(u), Some(a)) = (uploaded, stored)
            && u.data != a.data
        {
            return Err(invalid_property(
                "bodyStructure",
                &format!(
                    "blobId {blob_id:?} names both an upload and a different stored attachment"
                ),
            ));
        }
        if !leaf.raw_headers.is_empty() {
            let Some(source) = stored else {
                if uploaded.is_some() {
                    return Err(invalid_property(
                        BS,
                        "raw attachment headers require a stored attachment",
                    ));
                }
                remember_missing_blob(&mut not_found, blob_id);
                continue;
            };
            let carried = std::iter::once(source)
                .chain(candidates)
                .find(|candidate| {
                    candidate.data == source.data && leaf.carries_attachment(candidate)
                })
                .ok_or_else(|| {
                    invalid_property(
                        BS,
                        "raw attachment headers must match the stored attachment",
                    )
                })?;
            attachments.push(carried.clone());
            continue;
        }
        if leaf.charset.is_some() {
            return Err(invalid_property(
                BS,
                "attachment charset belongs in its content type",
            ));
        }
        let resolved = uploaded
            .map(|b| (b.data.clone(), Some(b.content_type.clone())))
            .or_else(|| stored.map(|a| (a.data.clone(), Some(a.content_type.clone()))));
        let Some((data, stored_type)) = resolved else {
            remember_missing_blob(&mut not_found, blob_id);
            continue;
        };
        let disposition = match leaf.disposition {
            Some(d) if d.eq_ignore_ascii_case("inline") => Disposition::Inline,
            // A cid with no disposition is an inline part (bifrost sends
            // CID-bearing parts without one).
            None if leaf.cid.is_some() => Disposition::Inline,
            _ => Disposition::Attachment,
        };
        attachments.push(Attachment {
            blob_id: blob_id.to_string(),
            name: leaf.name.unwrap_or("attachment").to_string(),
            content_type: leaf
                .content_type
                .map(str::to_string)
                .or(stored_type)
                .unwrap_or_else(|| "application/octet-stream".to_string()),
            size: i64::try_from(data.len()).unwrap_or(i64::MAX),
            disposition,
            cid: leaf.cid.map(str::to_string),
            data,
        });
    }
    if !not_found.is_empty() {
        let mut err = set_error(
            "blobNotFound",
            &format!("blobIds not found: {}", not_found.join(", ")),
        );
        err["notFound"] = json!(not_found);
        return Err(err);
    }
    Ok((stored_body, attachments))
}

fn remember_missing_blob(not_found: &mut Vec<String>, id: &str) {
    if !not_found.iter().any(|blob| blob == id) {
        not_found.push(id.to_string());
    }
}

/// Apply an `Email/set` update patch to `email`.
///
/// Every JMAP-shaped email mutation funnels through here - `Email/set`'s
/// `update` map, `EmailSubmission/set`'s `onSuccessUpdateEmail`, and the
/// test-admin change-script `email_update` op - so the RFC 8621 invariant
/// that an Email is a member of at least one Mailbox is enforced in one
/// place. Every caller patches a *clone* and only swaps it back in on
/// `Ok`, so a rejection applies no partial mutation: the fixture, the
/// per-account state token, and the change log all stay exactly as they
/// were.
///
/// Mailbox ids resolve through `scope`: a `#creationId` in a
/// `mailboxIds/<id>` path or a whole-map key names a mailbox created
/// earlier in the request, and every RESULTING member must be a mailbox
/// of the scope's account, so an update cannot leave a membership in a
/// mailbox no listing serves. Removals need no such check - dropping a
/// membership the email does not hold is a no-op. The change-script
/// caller passes a scope of the email's own account and an empty
/// creation map.
pub(crate) fn apply_email_patch(
    fix: &Fixture,
    scope: SetScope<'_>,
    email: &mut Email,
    patch: &Value,
) -> Result<(), Value> {
    let entries = parse_patch(patch)?;
    // Pointer validity (`invalidPatch`) is judged for the whole patch
    // before any record-level verdict (`invalidProperties`), so which
    // error a patch earns does not depend on key order.
    //
    // `keywords` and `mailboxIds` are `String[Boolean]` maps: one level
    // of pointer below them addresses a member, anything deeper indexes
    // into a boolean. Below any other KNOWN property the pointer is
    // syntactically reachable on a real server but the property is
    // immutable (RFC 8621 §4), which is a record verdict. Below an
    // UNKNOWN property the parent does not exist, which RFC 8620 §5.3
    // makes `invalidPatch`.
    let mut bad_props: Vec<&str> = Vec::new();
    for e in &entries {
        let head = e.path[0].as_str();
        let mutable = matches!(head, "keywords" | "mailboxIds");
        if e.path.len() > 2 && mutable {
            return Err(invalid_patch(&format!(
                "patch path {:?} indexes into a {head} boolean value",
                e.raw
            )));
        }
        if e.path.len() > 1 && !EMAIL_PROPERTIES.contains(&head) {
            return Err(invalid_patch(&format!(
                "patch path {:?}: Email has no property {head:?} to patch into",
                e.raw
            )));
        }
        if !mutable && !bad_props.contains(&head) {
            bad_props.push(head);
        }
    }
    if !bad_props.is_empty() {
        return Err(set_error_with_properties(
            "invalidProperties",
            &format!(
                "only keywords and mailboxIds may change on an Email (RFC 8621 4); \
                 unknown or immutable: {bad_props:?}"
            ),
            &bad_props,
        ));
    }
    // Whether any path in this patch touched membership. The
    // non-empty check below only fires for patches that could have
    // emptied the set, so a keywords-only patch against an email the
    // loader somehow let through unmailboxed still reports the error
    // it actually has, not a membership one.
    let mut touches_mailboxes = false;
    for e in &entries {
        let (path, value) = (e.raw, e.value);
        match (e.path[0].as_str(), e.path.get(1)) {
            ("keywords", None) => {
                let map = value
                    .as_object()
                    .ok_or_else(|| invalid_property("keywords", "keywords must be an object"))?;
                email.keywords = strict_bool_set(map, "keywords")?;
            }
            ("mailboxIds", None) => {
                let map = value.as_object().ok_or_else(|| {
                    invalid_property("mailboxIds", "mailboxIds must be an object")
                })?;
                touches_mailboxes = true;
                let mut members = Vec::new();
                for key in strict_bool_set(map, "mailboxIds")? {
                    let id = scope.resolve(&key, "mailboxIds")?;
                    if !members.contains(&id) {
                        members.push(id);
                    }
                }
                email.mailbox_ids = members;
            }
            ("keywords", Some(name)) => {
                let name = name.as_str();
                match patch_set_member(value) {
                    Some(true) => {
                        if !email.keywords.iter().any(|k| k == name) {
                            email.keywords.push(name.to_string());
                        }
                    }
                    Some(false) => email.keywords.retain(|k| k != name),
                    None => {
                        return Err(invalid_property(
                            path,
                            &format!("{path} expects true, false, or null"),
                        ));
                    }
                }
            }
            ("mailboxIds", Some(id)) => {
                touches_mailboxes = true;
                match patch_set_member(value) {
                    Some(true) => {
                        let id = scope.resolve(id, path)?;
                        if !email.mailbox_ids.contains(&id) {
                            email.mailbox_ids.push(id);
                        }
                    }
                    // An unresolvable reference names no mailbox the
                    // email could be in, so removing it is a no-op.
                    Some(false) => {
                        if let Some(id) = scope.record_id(id) {
                            email.mailbox_ids.retain(|m| m != &id);
                        }
                    }
                    None => {
                        return Err(invalid_property(
                            path,
                            &format!("{path} expects true, false, or null"),
                        ));
                    }
                }
            }
            (other, _) => {
                // Unreachable after the pre-pass; kept so the match is
                // total without a panic path.
                return Err(invalid_property(
                    other,
                    &format!("{path:?} is not a mutable Email property"),
                ));
            }
        }
    }
    // Checked once, after the whole patch has been folded in, so the
    // verdict does not depend on the order the map yields paths: a
    // patch that drops the last inbox membership and adds an archive
    // one nets out non-empty either way.
    //
    // NOTE: this is deliberately the OPPOSITE of the Gmail listener's
    // handling of the same shape (`gmail::mail::plan_patch`), where a
    // modify that removes every container falls back to the
    // archive-role mailbox. Gmail really has All Mail, so "in no
    // label" is a representable, meaningful state there - it is an
    // archive. RFC 8621 has no such concept: `mailboxIds` is the only
    // thing that places a message, so an email in no mailbox is not
    // representable and a conforming server refuses the update rather
    // than inventing a destination. IMAP reaches the third possible
    // answer (`EXPUNGE` destroys a message whose last mailbox
    // membership goes away); Graph's move always writes exactly one
    // non-empty parent folder.
    if touches_mailboxes && email.mailbox_ids.is_empty() {
        return Err(empty_mailbox_ids_error());
    }
    // Like the emptiness check, judged on the folded result: every
    // mailbox the email ends up in must exist in the scope's account.
    if touches_mailboxes {
        for id in &email.mailbox_ids {
            scope.mailbox(fix, id, "mailboxIds")?;
        }
    }
    Ok(())
}

/// Interpret one RFC 8620 §5.3 patch value against a `Set` property
/// (`mailboxIds/<id>`, `keywords/<flag>`): `true` adds the member,
/// `null` removes it (the removal encoding RFC 8620 defines), and
/// `false` also removes it - a `Set` member whose value is not `true`
/// is not a member, so `false` and "absent" mean the same thing, which
/// keeps the per-key form agreeing with the full-replace form parsed by
/// [`strict_bool_set`]. Anything else (a number, a string, an object) is
/// `None` -> `invalidProperties`: the patch is well-formed, the record
/// it would produce is not (RFC 8620 §5.3 reserves `invalidPatch` for a
/// malformed PatchObject).
fn patch_set_member(value: &Value) -> Option<bool> {
    if value.is_null() {
        return Some(false);
    }
    value.as_bool()
}

/// The single `SetError` for "this would leave the email in no
/// mailbox", shared by the update, create, and import paths so all
/// three refuse an unrepresentable email identically.
///
/// RFC 8621 §4.1.1: `mailboxIds` is "The set of Mailbox ids this Email
/// belongs to. An Email in the mail store MUST belong to one or more
/// Mailboxes at all times". There is no All Mail to fall back to, so
/// the conforming answer is a per-item `invalidProperties` rejection:
/// the id lands in `notUpdated` / `notCreated`, no mutation is applied,
/// and the account's state does not advance for it.
fn empty_mailbox_ids_error() -> Value {
    invalid_property(
        "mailboxIds",
        "mailboxIds must name at least one mailbox: RFC 8621 has no All Mail, \
         so an email in no mailbox is not a representable state",
    )
}

// ── Email/import ────────────────────────────────────────────────────
//
// RFC 8621 §4.8. bifrost's raw-send path uploads the assembled RFC 822
// octets as a blob (`Blob/upload`), imports them into the Drafts
// mailbox here, then submits via `EmailSubmission/set`. The mock pulls
// the uploaded bytes back out of `Fixture::uploaded_blobs`, parses them
// with `mail-parser` to project subject / from / to / message-id / body
// onto the new `Email`, and keeps the raw octets on the email's
// `raw_bytes` so the IMAP + JMAP body surfaces echo exactly what was
// sent. Response shape mirrors `Email/set`'s created map so bifrost's
// `EmailImportResponse` deserializes (`created.<id>.id`).
fn email_import(
    fixture: &mut Fixture,
    args: &Value,
    created: &mut CreatedIds,
) -> Result<Value, Value> {
    let account_id = require_account(fixture, args)?.to_string();
    if let Some(expected) = args.get("ifInState").and_then(Value::as_str)
        && expected != fixture.state_for(&account_id)
    {
        return Err(json!({"type": "stateMismatch"}));
    }
    let emails = args
        .get("emails")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let mut created_out = Map::new();
    let mut not_created = Map::new();

    let old_state = fixture.state_for(&account_id).to_string();
    fixture.mutate(|fix| {
        let mut diff = crate::fixture::MutationDiff::default();
        for (client_id, body) in &emails {
            match build_email_from_import(fix, SetScope::new(&account_id, created), body) {
                Ok((server_id, email)) => {
                    created_out.insert(client_id.clone(), created_email_entry(&email));
                    let mailboxes = email.mailbox_ids.clone();
                    fix.emails.push(email);
                    for mb in &mailboxes {
                        fix.assign_uid(mb, server_id.clone());
                    }
                    diff.email_created.push(server_id.clone());
                    // RFC 8621 §4.8: the `emails` keys are creation ids.
                    created.insert(client_id, &server_id);
                }
                Err(err) => {
                    not_created.insert(client_id.clone(), err);
                }
            }
        }
        diff
    });
    let new_state = fixture.state_for(&account_id).to_string();

    let mut out = Map::new();
    out.insert("accountId".to_string(), Value::String(account_id.clone()));
    out.insert("oldState".to_string(), Value::String(old_state));
    out.insert("newState".to_string(), Value::String(new_state));
    out.insert(
        "created".to_string(),
        if created_out.is_empty() {
            Value::Null
        } else {
            Value::Object(created_out)
        },
    );
    out.insert(
        "notCreated".to_string(),
        if not_created.is_empty() {
            Value::Null
        } else {
            Value::Object(not_created)
        },
    );
    Ok(Value::Object(out))
}

/// Build a fixture `Email` from an `Email/import` entry: resolve the
/// `blobId` to previously-uploaded bytes, parse them, and project the
/// structured fields. The mailboxIds / keywords come from the import
/// entry (Drafts + `$draft` in bifrost's flow).
fn build_email_from_import(
    fix: &mut Fixture,
    scope: SetScope<'_>,
    body: &Value,
) -> Result<(String, Email), Value> {
    let body = body
        .as_object()
        .ok_or_else(|| set_error("invalidProperties", "import entry must be an object"))?;
    let blob_id = body
        .get("blobId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_property("blobId", "missing blobId"))?;
    let raw = fix
        .uploaded_blob(scope.account_id, blob_id)
        .map(|b| b.data.clone())
        .ok_or_else(|| set_error("blobNotFound", &format!("unknown blobId {blob_id:?}")))?;
    // Same membership rule as `Email/set` create (RFC 8621 §4.8 imports
    // an Email, so it lands under the same §4.1.1 invariant): the
    // import must name at least one mailbox of the request's account.
    let mailbox_ids = create_mailbox_ids(fix, scope, body)?;
    let keywords = create_keywords(body)?;
    let account_id = scope.account_id.to_string();
    let received_at = match body.get("receivedAt") {
        None | Some(Value::Null) => fix.delivery_anchor(),
        Some(value) => value
            .as_str()
            .and_then(|value| crate::timeutil::parse_utc_date(value).ok())
            .ok_or_else(|| invalid_property("receivedAt", "receivedAt must be a UTCDate"))?,
    };
    let server_id = fix.mint_email_id();
    let mut email = Email::from_raw_rfc822(
        server_id.clone(),
        account_id,
        None,
        mailbox_ids,
        keywords,
        received_at,
        &raw,
    );
    email.import_blob_id = Some(blob_id.to_owned());
    Ok((server_id, with_reply_thread(fix, email)))
}

/// Whether `address` may be sent from by an identity whose address is
/// `identity`. RFC 8621 section 6: an identity address may be a
/// wildcard `*@domain`, matching any local part at that domain. Domains
/// compare case-insensitively, local parts exactly (RFC 5321 section
/// 2.4).
pub(crate) fn identity_permits(identity: &str, address: &str) -> bool {
    let (Some((id_local, id_domain)), Some((local, domain))) =
        (identity.rsplit_once('@'), address.rsplit_once('@'))
    else {
        return false;
    };
    id_domain.eq_ignore_ascii_case(domain) && (id_local == "*" || id_local == local)
}

// ── Mailbox/set ─────────────────────────────────────────────────────
//
// RFC 8621 §2.5. v0 supports the `name`, `parentId`, `sortOrder`,
// `role`, and `isSubscribed` properties on create + update. The
// counter / sub-resource fields (`totalEmails`, `unreadEmails`, ...)
// are derived at read time and cannot be patched.

fn mailbox_set(
    fixture: &mut Fixture,
    args: &Value,
    created: &mut CreatedIds,
) -> Result<Value, Value> {
    let account_id = require_account(fixture, args)?.to_string();
    if let Some(if_in_state) = args.get("ifInState").and_then(Value::as_str)
        && if_in_state != fixture.state_for(&account_id)
    {
        return Err(json!({
            "type": "stateMismatch",
            "description": format!(
                "ifInState {if_in_state:?} does not match current state {:?}",
                fixture.state_for(&account_id),
            ),
        }));
    }
    let creates = args
        .get("create")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let updates = args
        .get("update")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let destroys = destroy_ids(args)?;

    let mut created_out = Map::new();
    let mut not_created = Map::new();
    let mut updated_out = Map::new();
    let mut not_updated = Map::new();
    let mut destroyed_out: Vec<String> = Vec::new();
    let mut not_destroyed = Map::new();

    // Per-account state token captured around the mutation; see the
    // matching note in `email_set`.
    let old_state = fixture.state_for(&account_id).to_string();
    fixture.mutate(|fix| {
        let mut diff = crate::fixture::MutationDiff::default();

        // Creates run in dependency order (RFC 8620 §5.3: a create may
        // reference another create in the same call, and the server must
        // order them so the reference resolves). A create whose
        // `parentId` is `#x`, with `x` a create of this call not yet
        // processed, waits for a later pass. A pass that makes no
        // progress leaves only creates waiting on each other - a cycle -
        // and those are refused. A create that FAILS leaves any earlier
        // mapping of its creation id in place, so `#x` then resolves to
        // that (RFC 8620 §5.3: the most recent successful create wins).
        let mut pending: Vec<(&String, &Value)> = creates.iter().collect();
        while !pending.is_empty() {
            let waiting_on_pending = |body: &Value, pending: &[(&String, &Value)]| {
                body.get("parentId")
                    .and_then(Value::as_str)
                    .and_then(|p| p.strip_prefix('#'))
                    .is_some_and(|x| pending.iter().any(|(cid, _)| cid.as_str() == x))
            };
            let (ready, rest): (Vec<_>, Vec<_>) = pending
                .iter()
                .copied()
                .partition(|(_, body)| !waiting_on_pending(body, &pending));
            if ready.is_empty() {
                for (client_id, _) in rest {
                    not_created.insert(
                        client_id.clone(),
                        invalid_property(
                            "parentId",
                            "parentId references a mailbox created in this call that \
                             itself waits on this one (creation reference cycle)",
                        ),
                    );
                }
                break;
            }
            for (client_id, body) in ready {
                let built =
                    build_mailbox_from_create(fix, SetScope::new(&account_id, created), body);
                match built {
                    Ok(mailbox) => {
                        let server_id = mailbox.id.clone();
                        fix.mailboxes.push(mailbox);
                        diff.mailbox_created.push(server_id.clone());
                        created.insert(client_id, &server_id);
                        created_out.insert(
                            client_id.clone(),
                            json!({
                                "id": server_id,
                                "totalEmails": 0,
                                "unreadEmails": 0,
                                "totalThreads": 0,
                                "unreadThreads": 0,
                                "myRights": {
                                    "mayReadItems": true,
                                    "mayAddItems": true,
                                    "mayRemoveItems": true,
                                    "maySetSeen": true,
                                    "maySetKeywords": true,
                                    "mayCreateChild": true,
                                    "mayRename": true,
                                    "mayDelete": true,
                                    "maySubmit": true,
                                },
                            }),
                        );
                    }
                    Err(err) => {
                        not_created.insert(client_id.clone(), err);
                    }
                }
            }
            pending = rest;
        }

        // Updates: locate by (accountId, id), patch a clone. `parentId`
        // is checked per record (exists in the account, not the mailbox
        // itself) inside `apply_mailbox_patch`, but a CYCLE is a property
        // of the batch's final forest, not of one record: RFC 8620 §5.3
        // allows a transiently invalid intermediate state when the final
        // state is valid (A drops its parent B while B moves under A), so
        // the check runs on the overlay of every accepted clone. Each
        // round refuses the parent-changing updates sitting on a cycle
        // and re-checks; the pre-call forest is acyclic, so reverting
        // converges.
        let scope = SetScope::new(&account_id, created);
        let mut accepted: Vec<(String, usize, Mailbox)> = Vec::new();
        for (raw_id, patch) in &updates {
            let Some((id, idx)) = scope.record_id(raw_id).and_then(|id| {
                fix.mailboxes
                    .iter()
                    .position(|m| m.id == id && m.account_id == account_id)
                    .map(|idx| (id, idx))
            }) else {
                not_updated.insert(raw_id.clone(), set_error("notFound", "no such mailbox"));
                continue;
            };
            let mut clone = accepted
                .iter()
                .find(|(_, i, _)| *i == idx)
                .map_or_else(|| fix.mailboxes[idx].clone(), |(_, _, m)| m.clone());
            match apply_mailbox_patch(fix, scope, &mut clone, patch) {
                Ok(()) => {
                    accepted.retain(|(_, i, _)| *i != idx);
                    accepted.push((id, idx, clone));
                }
                Err(err) => {
                    not_updated.insert(id, err);
                }
            }
        }
        loop {
            let mut overlay = fix.mailboxes.clone();
            for (_, idx, clone) in &accepted {
                overlay[*idx] = clone.clone();
            }
            let on_cycle = crate::jmap_scope::mailbox_parent_cycles(&overlay);
            if on_cycle.is_empty() {
                break;
            }
            let before = accepted.len();
            accepted.retain(|(id, idx, clone)| {
                let refuse =
                    on_cycle.contains(id) && clone.parent_id != fix.mailboxes[*idx].parent_id;
                if refuse {
                    not_updated.insert(id.clone(), mailbox_cycle_error());
                }
                !refuse
            });
            if accepted.len() == before {
                // Unreachable: every cycle in the overlay contains at
                // least one changed parent edge. Refuse the lot rather
                // than commit a cycle.
                for (id, _, _) in accepted.drain(..) {
                    not_updated.insert(id, mailbox_cycle_error());
                }
                break;
            }
        }
        for (id, idx, clone) in accepted {
            fix.mailboxes[idx] = clone;
            diff.mailbox_updated.push(id.clone());
            updated_out.insert(id, Value::Null);
        }

        // Destroys, judged against the state the call leaves behind.
        // RFC 8621 §2.5: a mailbox still holding emails is
        // `mailboxHasEmail`, one still parenting another mailbox is
        // `mailboxHasChild`. A child destroyed in the same call stops
        // blocking its parent, but only once it has ACTUALLY gone - a
        // child refused for its emails keeps its parent alive, or the
        // parent's destroy would strand it with a dangling `parentId`.
        // So destroys run in waves: each wave takes every pending
        // mailbox no surviving mailbox names as parent.
        let mut pending: Vec<String> = Vec::new();
        for raw in &destroys {
            let id = scope.record_id(raw).filter(|id| {
                fix.mailboxes
                    .iter()
                    .any(|m| &m.id == id && m.account_id == account_id)
            });
            match id {
                Some(id) if !pending.contains(&id) => pending.push(id),
                _ => {
                    not_destroyed.insert(raw.clone(), set_error("notFound", "no such mailbox"));
                }
            }
        }
        pending.retain(|id| {
            // Counts messages JMAP cannot see (IMAP `\Deleted`) too, on
            // purpose: this destroy drops the mailbox without touching its
            // members, so letting it through would leave a hidden email
            // naming a gone mailbox. The cost is that a mailbox holding
            // only hidden messages refuses with `mailboxHasEmail` while
            // reporting `totalEmails: 0`, until IMAP expunges them.
            let has_email = fix.emails.iter().any(|e| e.mailbox_ids.contains(id));
            if has_email {
                not_destroyed.insert(
                    id.clone(),
                    set_error(
                        "mailboxHasEmail",
                        "mailbox still contains emails; destroy them first",
                    ),
                );
            }
            !has_email
        });
        loop {
            let (ready, blocked): (Vec<String>, Vec<String>) =
                pending.into_iter().partition(|id| {
                    !fix.mailboxes
                        .iter()
                        .any(|m| m.parent_id.as_deref() == Some(id.as_str()))
                });
            pending = blocked;
            if ready.is_empty() {
                break;
            }
            fix.mailboxes.retain(|m| !ready.contains(&m.id));
            for id in ready {
                diff.mailbox_destroyed.push(id.clone());
                diff.mailbox_destroyed_accounts.push(account_id.clone());
                destroyed_out.push(id);
            }
        }
        for id in pending {
            not_destroyed.insert(
                id,
                set_error(
                    "mailboxHasChild",
                    "mailbox still has child mailboxes; move or destroy them first",
                ),
            );
        }

        diff
    });
    let new_state = fixture.state_for(&account_id).to_string();

    Ok(set_response(
        &account_id,
        &old_state,
        &new_state,
        created_out,
        not_created,
        updated_out,
        not_updated,
        destroyed_out,
        not_destroyed,
    ))
}

/// The `SetError` for a `parentId` change that would put a mailbox on a
/// parent cycle in the state the call leaves behind.
fn mailbox_cycle_error() -> Value {
    invalid_property(
        "parentId",
        "parentId would make this mailbox its own ancestor",
    )
}

fn build_mailbox_from_create(
    fix: &mut Fixture,
    scope: SetScope<'_>,
    body: &Value,
) -> Result<Mailbox, Value> {
    let request_account_id = scope.account_id;
    let body = body
        .as_object()
        .ok_or_else(|| set_error("invalidProperties", "create body must be an object"))?;
    let name = body
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_property("name", "missing name"))?
        .to_string();
    // A child mailbox lives in its parent's account, so the parent must
    // be a mailbox of the request's account (a `#creationId` resolves to
    // one created earlier in the request).
    let parent_id = match body.get("parentId") {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) => Some(scope.mailbox(fix, raw, "parentId")?),
        Some(_) => {
            return Err(invalid_property(
                "parentId",
                "parentId must be a string or null",
            ));
        }
    };
    let sort_order = body.get("sortOrder").and_then(Value::as_i64);
    let is_subscribed = body
        .get("isSubscribed")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let role = body
        .get("role")
        .and_then(|v| if v.is_null() { None } else { v.as_str() })
        .map(crate::fixture::Role::parse)
        .transpose()
        .map_err(|e: String| invalid_property("role", &e))?;
    let id = fix.mint_mailbox_id();
    Ok(Mailbox {
        id,
        account_id: request_account_id.to_string(),
        name,
        role,
        parent_id,
        sort_order,
        is_subscribed,
    })
}

/// Apply a `Mailbox/set` update patch to `mailbox` (a clone; callers swap
/// it in only on `Ok`).
///
/// A `parentId` resolves through `scope` and must name a mailbox of the
/// scope's account other than this one. Whether the new parent closes a
/// CYCLE is not judged here: that depends on every other parent change
/// in the same call, so callers check the final forest with
/// [`crate::jmap_scope::mailbox_parent_cycles`].
pub(crate) fn apply_mailbox_patch(
    fix: &Fixture,
    scope: SetScope<'_>,
    mailbox: &mut Mailbox,
    patch: &Value,
) -> Result<(), Value> {
    let entries = parse_patch(patch)?;
    // Pointer-validity pass first (`invalidPatch`), then the record
    // pass (`invalidProperties`), so the error type never depends on the
    // order the map yields keys.
    let mut unknown: Vec<&str> = Vec::new();
    for e in &entries {
        let head = e.path[0].as_str();
        if e.path.len() > 1 {
            // `shareWith` is `Id[MailboxRights]|null` (added to Mailbox
            // by RFC 9670, JMAP Sharing): `shareWith/<id>` and
            // `shareWith/<id>/<right>` are real pointers. Every other
            // modelled property is a scalar, so a deeper pointer into it
            // has no container to land in.
            if head == "shareWith" && e.path.len() <= 3 {
                continue;
            }
            return Err(invalid_patch(&format!(
                "patch path {:?} does not address an existing container",
                e.raw
            )));
        }
        let known = matches!(
            head,
            "name" | "parentId" | "sortOrder" | "isSubscribed" | "role" | "shareWith"
        );
        if !known {
            unknown.push(head);
        }
    }
    if !unknown.is_empty() {
        let server_set = unknown.iter().all(|p| MAILBOX_SERVER_SET.contains(p));
        let description = if server_set {
            format!("Mailbox properties {unknown:?} are server-set and cannot be patched")
        } else {
            format!("unknown or immutable Mailbox properties {unknown:?}")
        };
        return Err(set_error_with_properties(
            "invalidProperties",
            &description,
            &unknown,
        ));
    }
    for e in &entries {
        let (path, value) = (e.path[0].as_str(), e.value);
        if e.path.len() > 1 {
            // A `shareWith/...` sub-pointer: accepted, not stored (see
            // the `shareWith` arm below).
            continue;
        }
        match path {
            "name" => {
                let s = value
                    .as_str()
                    .ok_or_else(|| invalid_property("name", "name must be a string"))?;
                mailbox.name = s.to_string();
            }
            "parentId" => {
                if value.is_null() {
                    mailbox.parent_id = None;
                } else if let Some(s) = value.as_str() {
                    let parent = scope.mailbox(fix, s, "parentId")?;
                    if parent == mailbox.id {
                        return Err(mailbox_cycle_error());
                    }
                    mailbox.parent_id = Some(parent);
                } else {
                    return Err(invalid_property(
                        "parentId",
                        "parentId must be a string or null",
                    ));
                }
            }
            "sortOrder" => {
                if value.is_null() {
                    mailbox.sort_order = None;
                } else if let Some(n) = value.as_i64() {
                    mailbox.sort_order = Some(n);
                } else {
                    return Err(invalid_property(
                        "sortOrder",
                        "sortOrder must be an integer or null",
                    ));
                }
            }
            "isSubscribed" => {
                let b = value.as_bool().ok_or_else(|| {
                    invalid_property("isSubscribed", "isSubscribed must be a boolean")
                })?;
                mailbox.is_subscribed = b;
            }
            "role" => {
                if value.is_null() {
                    mailbox.role = None;
                } else if let Some(s) = value.as_str() {
                    mailbox.role = Some(
                        crate::fixture::Role::parse(s)
                            .map_err(|e: String| invalid_property("role", &e))?,
                    );
                } else {
                    return Err(invalid_property("role", "role must be a string or null"));
                }
            }
            "shareWith" => {
                // RFC 9670 (JMAP Sharing) adds `shareWith`
                // (`Id[MailboxRights]|null`) to the Mailbox object as a
                // client-mutable property, so a patch naming
                // it is valid and must not be refused. bifrost's
                // `MailboxPatch` can emit it whole or as
                // `shareWith/<id>[/<right>]` paths. The mock models no
                // per-mailbox share list, so it is accepted and not
                // stored; only the value type is checked.
                if !(value.is_null() || value.is_object()) {
                    return Err(invalid_property(
                        "shareWith",
                        "shareWith must be an object or null",
                    ));
                }
            }
            // RFC 8620 §5.3 `invalidProperties`: a patch that names a
            // property the type does not have (or one that is
            // immutable) produces an invalid record. The pre-pass above
            // already rejected these naming every one; this arm only
            // keeps the match total.
            other => {
                return Err(invalid_property(
                    other,
                    &format!("unknown Mailbox property {other:?}"),
                ));
            }
        }
    }
    Ok(())
}

// ── /set helpers ────────────────────────────────────────────────────

/// The one RFC 8620 §5.3 `SetError` builder, shared by every JMAP `/set`
/// surface (`jmap.rs`, `jmap_calendar.rs`, `jmap_contacts.rs`).
///
/// `properties` is the RFC's optional "properties" array: for an
/// `invalidProperties` error the server SHOULD name the offending
/// properties so a client (or a fixture author staring at a red
/// harness run) can tell which field was wrong. Empty means "no single
/// property is at fault" (e.g. the whole create body is not an object)
/// and omits the key entirely rather than emitting `[]`.
pub(crate) fn set_error_with_properties(
    kind: &str,
    description: &str,
    properties: &[&str],
) -> Value {
    let mut out = Map::new();
    out.insert("type".to_string(), Value::String(kind.to_string()));
    out.insert(
        "description".to_string(),
        Value::String(description.to_string()),
    );
    if !properties.is_empty() {
        out.insert(
            "properties".to_string(),
            Value::Array(
                properties
                    .iter()
                    .map(|p| Value::String((*p).to_string()))
                    .collect(),
            ),
        );
    }
    Value::Object(out)
}

/// A `SetError` that names no property (`notFound`, `blobNotFound`, or an
/// `invalidProperties` where the whole object rather than one field is
/// malformed).
pub(crate) fn set_error(kind: &str, description: &str) -> Value {
    set_error_with_properties(kind, description, &[])
}

/// `invalidProperties` naming the offending property, per RFC 8620 §5.3.
pub(crate) fn invalid_property(property: &str, description: &str) -> Value {
    set_error_with_properties("invalidProperties", description, &[property])
}

/// `invalidPatch` (RFC 8620 §5.3): "The PatchObject given to update the
/// record was not a valid patch". The RFC defines no `properties`
/// member for this type, so none is emitted.
pub(crate) fn invalid_patch(description: &str) -> Value {
    set_error("invalidPatch", description)
}

/// One entry of an RFC 8620 §5.3 PatchObject: the JSON Pointer key split
/// into unescaped reference tokens (RFC 6901: `~1` -> `/`, `~0` -> `~`),
/// the raw key as sent, and the value.
pub(crate) struct PatchEntry<'a> {
    pub(crate) path: Vec<String>,
    pub(crate) raw: &'a str,
    pub(crate) value: &'a Value,
}

/// Structural validation of a PatchObject, shared by every JMAP `/set`
/// update path. Everything rejected here is `invalidPatch`, because it
/// is the patch itself that is malformed, not the record it would
/// produce:
///
/// - the patch is not a JSON object;
/// - a key is not a well-formed pointer (an empty reference token, as in
///   `""`, `keywords/` or `a//b`, or a `~` not followed by `0` / `1`);
/// - one key is a prefix of another (`keywords` alongside
///   `keywords/$seen`), which RFC 8620 §5.3 forbids outright.
///
/// Whether a well-formed path names something the object type HAS is a
/// per-type question each caller answers: a pointer whose parent does
/// not exist (or is not a container) is `invalidPatch`, a well-formed
/// patch whose result is not a valid record (unknown or immutable
/// property, wrong value type) is `invalidProperties`.
pub(crate) fn parse_patch(patch: &Value) -> Result<Vec<PatchEntry<'_>>, Value> {
    let obj = patch
        .as_object()
        .ok_or_else(|| invalid_patch("patch must be an object"))?;
    let mut entries = Vec::with_capacity(obj.len());
    for (raw, value) in obj {
        let mut path = Vec::new();
        for token in raw.split('/') {
            if token.is_empty() {
                return Err(invalid_patch(&format!(
                    "patch path {raw:?} has an empty reference token"
                )));
            }
            path.push(unescape_pointer_token(token).ok_or_else(|| {
                invalid_patch(&format!(
                    "patch path {raw:?} has a \"~\" not followed by 0 or 1 (RFC 6901)"
                ))
            })?);
        }
        entries.push(PatchEntry {
            path,
            raw: raw.as_str(),
            value,
        });
    }
    for a in &entries {
        for b in &entries {
            if a.path.len() < b.path.len() && b.path.starts_with(&a.path) {
                return Err(invalid_patch(&format!(
                    "patch path {:?} is a prefix of {:?} (RFC 8620 5.3)",
                    a.raw, b.raw
                )));
            }
        }
    }
    Ok(entries)
}

fn unescape_pointer_token(token: &str) -> Option<String> {
    let mut out = String::with_capacity(token.len());
    let mut chars = token.chars();
    while let Some(c) = chars.next() {
        if c == '~' {
            match chars.next() {
                Some('0') => out.push('~'),
                Some('1') => out.push('/'),
                _ => return None,
            }
        } else {
            out.push(c);
        }
    }
    Some(out)
}

/// RFC 8621 §4.1 Email properties. Every one except `keywords` and
/// `mailboxIds` is immutable after creation (§4: "the only properties
/// that may be changed ... are keywords and mailboxIds").
const EMAIL_PROPERTIES: &[&str] = &[
    "id",
    "blobId",
    "threadId",
    "mailboxIds",
    "keywords",
    "size",
    "receivedAt",
    "messageId",
    "inReplyTo",
    "references",
    "sender",
    "from",
    "to",
    "cc",
    "bcc",
    "replyTo",
    "subject",
    "sentAt",
    "hasAttachment",
    "preview",
    "bodyStructure",
    "bodyValues",
    "textBody",
    "htmlBody",
    "attachments",
    "headers",
];

/// RFC 8621 §2 server-set Mailbox properties: immutable, so naming one
/// in a patch is `invalidProperties`. Used only to word the error.
const MAILBOX_SERVER_SET: &[&str] = &[
    "id",
    "totalEmails",
    "unreadEmails",
    "totalThreads",
    "unreadThreads",
    "myRights",
];

#[allow(clippy::too_many_arguments)]
pub(crate) fn set_response(
    account_id: &str,
    old_state: &str,
    new_state: &str,
    created: Map<String, Value>,
    not_created: Map<String, Value>,
    updated: Map<String, Value>,
    not_updated: Map<String, Value>,
    destroyed: Vec<String>,
    not_destroyed: Map<String, Value>,
) -> Value {
    let mut out = Map::new();
    out.insert(
        "accountId".to_string(),
        Value::String(account_id.to_string()),
    );
    out.insert("oldState".to_string(), Value::String(old_state.to_string()));
    out.insert("newState".to_string(), Value::String(new_state.to_string()));
    out.insert(
        "created".to_string(),
        if created.is_empty() {
            Value::Null
        } else {
            Value::Object(created)
        },
    );
    out.insert(
        "notCreated".to_string(),
        if not_created.is_empty() {
            Value::Null
        } else {
            Value::Object(not_created)
        },
    );
    out.insert(
        "updated".to_string(),
        if updated.is_empty() {
            Value::Null
        } else {
            Value::Object(updated)
        },
    );
    out.insert(
        "notUpdated".to_string(),
        if not_updated.is_empty() {
            Value::Null
        } else {
            Value::Object(not_updated)
        },
    );
    out.insert(
        "destroyed".to_string(),
        if destroyed.is_empty() {
            Value::Null
        } else {
            Value::Array(destroyed.into_iter().map(Value::String).collect())
        },
    );
    out.insert(
        "notDestroyed".to_string(),
        if not_destroyed.is_empty() {
            Value::Null
        } else {
            Value::Object(not_destroyed)
        },
    );
    Value::Object(out)
}

// ── Tests ───────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::{Account, Body, Email, Fixture, Mailbox, Role};

    /// Test-local stand-in for the old `Utc.with_ymd_and_hms`.
    fn utc_ymd_hms(y: i16, mo: i8, d: i8, h: i8, mi: i8, s: i8) -> Option<jiff::Timestamp> {
        crate::timeutil::ymd_hms(y, mo, d, h, mi, s)
    }

    fn fix() -> Fixture {
        let ts = utc_ymd_hms(2026, 1, 15, 10, 0, 0).unwrap();
        Fixture {
            name: "t".into(),
            identity: crate::fixture::FixtureIdentity::default(),
            reset_epoch: 0,
            calendar_delta: Default::default(),
            state_seed: "s1".into(),
            accounts: vec![Account {
                id: "acct".into(),
                name: "a@b".into(),
                is_personal: true,
                primary: true,
            }],
            mailboxes: vec![
                Mailbox {
                    id: "mb-inbox".into(),
                    account_id: "acct".into(),
                    name: "Inbox".into(),
                    role: Some(Role::Inbox),
                    parent_id: None,
                    sort_order: Some(0),
                    is_subscribed: true,
                },
                Mailbox {
                    id: "mb-archive".into(),
                    account_id: "acct".into(),
                    name: "Archive".into(),
                    role: Some(Role::Archive),
                    parent_id: None,
                    sort_order: Some(1),
                    is_subscribed: true,
                },
            ],
            emails: vec![
                Email {
                    id: "e1".into(),
                    account_id: "acct".into(),
                    thread_id: "t1".into(),
                    mailbox_ids: vec!["mb-inbox".into()],
                    keywords: vec!["$seen".into()],
                    received_at: ts,
                    sent_at: ts,
                    from: vec![],
                    to: vec![],
                    cc: vec![],
                    bcc: vec![],
                    reply_to: vec![],
                    subject: None,
                    preview: None,
                    message_id: vec![],
                    in_reply_to: vec![],
                    references: vec![],
                    has_attachment: false,
                    body: Body::text("x".into()),
                    attachments: vec![],
                    raw_bytes: None,
                    raw_mime: None,
                    import_blob_id: None,
                    extra_headers: Vec::new(),
                    reaction_type: None,
                    gmail_category: None,
                    graph_extended_properties: Vec::new(),
                    reaction_count: None,
                },
                Email {
                    id: "e2".into(),
                    account_id: "acct".into(),
                    thread_id: "t2".into(),
                    mailbox_ids: vec!["mb-inbox".into()],
                    keywords: vec![],
                    received_at: ts,
                    sent_at: ts,
                    from: vec![],
                    to: vec![],
                    cc: vec![],
                    bcc: vec![],
                    reply_to: vec![],
                    subject: None,
                    preview: None,
                    message_id: vec![],
                    in_reply_to: vec![],
                    references: vec![],
                    has_attachment: false,
                    body: Body::text("y".into()),
                    attachments: vec![],
                    raw_bytes: None,
                    raw_mime: None,
                    import_blob_id: None,
                    extra_headers: Vec::new(),
                    reaction_type: None,
                    gmail_category: None,
                    graph_extended_properties: Vec::new(),
                    reaction_count: None,
                },
            ],
            oauth: crate::fixture::OAuthConfig::default(),
            caldav: crate::fixture::CalDavConfig::default(),
            smtp: crate::fixture::SmtpConfig::default(),
            announce: vec![],
            discovery: crate::fixture::DiscoveryConfig::default(),
            downloads: Default::default(),
            calendars: vec![],
            events: vec![],
            account_logs: Default::default(),
            change_script: Vec::new(),
            contact_folders: vec![],
            contacts: vec![],
            contact_groups: vec![],
            other_contacts: vec![],
            directory_people: vec![],
            categories: vec![],
            groups: vec![],
            acls: vec![],
            public_folders: vec![],
            public_items: vec![],
            send_as: vec![],
            mailbox_uid_history: std::collections::HashMap::new(),
            synthetic_event_seq: 0,
            synthetic_email_seq: 0,
            synthetic_category_seq: 0,
            synthetic_contact_seq: 0,
            synthetic_mailbox_seq: 0,
            uploaded_blobs: std::collections::BTreeMap::new(),
            gmail_labels: std::collections::BTreeMap::new(),
            observed: crate::fixture::Observed::default(),
        }
    }

    #[test]
    fn mailbox_get_all_returns_declaration_order() {
        let f = fix();
        let args = json!({"accountId": "acct"});
        let resp = mailbox_get(&f, &args).unwrap();
        let list = resp.get("list").unwrap().as_array().unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].get("id").unwrap(), "mb-inbox");
        assert_eq!(list[1].get("id").unwrap(), "mb-archive");
        assert_eq!(resp.get("state").unwrap(), "s1");
        assert_eq!(resp.get("accountId").unwrap(), "acct");
        assert!(resp.get("notFound").unwrap().as_array().unwrap().is_empty());
    }

    #[test]
    fn mailbox_get_filters_by_ids_and_reports_not_found() {
        let f = fix();
        let args = json!({"accountId": "acct", "ids": ["mb-archive", "ghost"]});
        let resp = mailbox_get(&f, &args).unwrap();
        let list = resp.get("list").unwrap().as_array().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].get("id").unwrap(), "mb-archive");
        let nf = resp.get("notFound").unwrap().as_array().unwrap();
        assert_eq!(nf, &vec![Value::String("ghost".into())]);
    }

    #[test]
    fn mailbox_get_null_ids_means_all() {
        let f = fix();
        let args = json!({"accountId": "acct", "ids": null});
        let resp = mailbox_get(&f, &args).unwrap();
        assert_eq!(resp.get("list").unwrap().as_array().unwrap().len(), 2);
    }

    #[test]
    fn mailbox_get_unknown_account_errors() {
        let f = fix();
        let args = json!({"accountId": "nope"});
        let err = mailbox_get(&f, &args).unwrap_err();
        assert_eq!(err.get("type").unwrap(), "accountNotFound");
    }

    #[test]
    fn mailbox_get_missing_account_errors() {
        let f = fix();
        let args = json!({});
        let err = mailbox_get(&f, &args).unwrap_err();
        assert_eq!(err.get("type").unwrap(), "invalidArguments");
    }

    #[test]
    fn mailbox_get_counts_total_and_unread() {
        let f = fix();
        let args = json!({"accountId": "acct", "ids": ["mb-inbox"]});
        let resp = mailbox_get(&f, &args).unwrap();
        let inbox = &resp.get("list").unwrap().as_array().unwrap()[0];
        assert_eq!(inbox.get("totalEmails").unwrap(), 2);
        assert_eq!(inbox.get("unreadEmails").unwrap(), 1);
        assert_eq!(inbox.get("totalThreads").unwrap(), 2);
        assert_eq!(inbox.get("unreadThreads").unwrap(), 1);
    }

    #[test]
    fn dispatch_unknown_method_returns_error() {
        let f = crate::shared::handle(fix());
        // `Email/copy` stays out of scope in v0; `Email/import` and
        // `EmailSubmission/set` are now implemented for the send cut.
        let (name, body) = dispatch(&f, None, "Email/copy", &json!({}), &[]);
        assert_eq!(name, "error");
        assert_eq!(body.get("type").unwrap(), "unknownMethod");
    }

    #[test]
    fn identity_wildcards_match_any_local_part_at_their_domain() {
        assert!(identity_permits("*@Example.com", "anyone@example.COM"));
        assert!(identity_permits("me@example.com", "me@EXAMPLE.com"));
        assert!(!identity_permits("me@example.com", "Me@example.com"));
        assert!(!identity_permits("*@example.com", "me@sub.example.com"));
        assert!(!identity_permits("me@example.com", "not-an-address"));
    }

    #[test]
    fn set_error_wire_shape_carries_properties_only_when_named() {
        assert_eq!(
            set_error("notFound", "no such email"),
            json!({"type": "notFound", "description": "no such email"}),
            "no `properties` key at all, not an empty array"
        );
        assert_eq!(
            invalid_property("mailboxIds", "bad"),
            json!({
                "type": "invalidProperties",
                "description": "bad",
                "properties": ["mailboxIds"],
            })
        );
    }

    #[test]
    fn handle_passes_call_id_through_and_echoes_state() {
        let f = crate::shared::handle(fix());
        let req = JmapRequest {
            using: vec!["urn:ietf:params:jmap:core".into()],
            method_calls: vec![(
                "Mailbox/get".into(),
                json!({"accountId": "acct"}),
                "c0".into(),
            )],
            created_ids: None,
        };
        let resp = handle(&f, None, req);
        assert_eq!(
            resp.session_state,
            crate::routes::session_state(&f.read().unwrap())
        );
        assert_ne!(
            resp.session_state, "s1",
            "session state is not the data state"
        );
        assert_eq!(resp.method_responses.len(), 1);
        let (name, _args, call_id) = &resp.method_responses[0];
        assert_eq!(name, "Mailbox/get");
        assert_eq!(call_id, "c0");
    }

    /// RFC 8620 §3.4: `sessionState` names the Session object, so a data
    /// mutation must not move it. bifrost reopens the account on any
    /// change, so a drifting value fails every sync at start.
    #[test]
    fn session_state_survives_email_set() {
        let f = crate::shared::handle(fix());
        let before_data = f.read().unwrap().primary_state().to_string();
        let before = crate::routes::session_state(&f.read().unwrap());
        let req = JmapRequest {
            using: vec!["urn:ietf:params:jmap:mail".into()],
            method_calls: vec![(
                "Email/set".into(),
                json!({"accountId": "acct", "update": {"e1": {"keywords/$flagged": true}}}),
                "c0".into(),
            )],
            created_ids: None,
        };
        let resp = handle(&f, None, req);
        assert_eq!(resp.method_responses[0].0, "Email/set");
        assert!(
            resp.method_responses[0].1["updated"]
                .as_object()
                .is_some_and(|u| u.contains_key("e1")),
            "update applied: {:?}",
            resp.method_responses[0].1
        );
        assert_ne!(
            f.read().unwrap().primary_state(),
            before_data,
            "data state advanced"
        );
        assert_eq!(resp.session_state, before, "session state did not");
        assert_eq!(crate::routes::session_state(&f.read().unwrap()), before);
    }

    #[test]
    fn handle_dispatches_each_call_independently() {
        let f = crate::shared::handle(fix());
        let req = JmapRequest {
            using: vec![],
            method_calls: vec![
                (
                    "Mailbox/get".into(),
                    json!({"accountId": "acct"}),
                    "a".into(),
                ),
                ("Email/import".into(), json!({}), "b".into()),
            ],
            created_ids: None,
        };
        let resp = handle(&f, None, req);
        assert_eq!(resp.method_responses[0].0, "Mailbox/get");
        assert_eq!(resp.method_responses[0].2, "a");
        assert_eq!(resp.method_responses[1].0, "error");
        assert_eq!(resp.method_responses[1].2, "b");
    }

    fn email(id: &str, mailbox: &str, ts: jiff::Timestamp) -> Email {
        Email {
            id: id.into(),
            account_id: "acct".into(),
            thread_id: format!("t-{id}"),
            mailbox_ids: vec![mailbox.into()],
            keywords: vec![],
            received_at: ts,
            sent_at: ts,
            from: vec![],
            to: vec![],
            cc: vec![],
            bcc: vec![],
            reply_to: vec![],
            subject: None,
            preview: None,
            message_id: vec![],
            in_reply_to: vec![],
            references: vec![],
            has_attachment: false,
            body: Body::text("x".into()),
            attachments: vec![],
            raw_bytes: None,
            raw_mime: None,
            import_blob_id: None,
            extra_headers: Vec::new(),
            reaction_type: None,
            gmail_category: None,
            graph_extended_properties: Vec::new(),
            reaction_count: None,
        }
    }

    fn fix_for_query() -> Fixture {
        let mk = |y, m, d, hh| utc_ymd_hms(y, m, d, hh, 0, 0).unwrap();
        Fixture {
            name: "q".into(),
            identity: crate::fixture::FixtureIdentity::default(),
            reset_epoch: 0,
            calendar_delta: Default::default(),
            state_seed: "s1".into(),
            accounts: vec![Account {
                id: "acct".into(),
                name: "a@b".into(),
                is_personal: true,
                primary: true,
            }],
            mailboxes: vec![
                Mailbox {
                    id: "mb-inbox".into(),
                    account_id: "acct".into(),
                    name: "Inbox".into(),
                    role: Some(Role::Inbox),
                    parent_id: None,
                    sort_order: Some(0),
                    is_subscribed: true,
                },
                Mailbox {
                    id: "mb-archive".into(),
                    account_id: "acct".into(),
                    name: "Archive".into(),
                    role: Some(Role::Archive),
                    parent_id: None,
                    sort_order: Some(1),
                    is_subscribed: true,
                },
            ],
            // Declaration order is intentionally NOT receivedAt order, to
            // prove the sort.
            emails: vec![
                email("c", "mb-inbox", mk(2026, 1, 15, 10)),
                email("a", "mb-inbox", mk(2026, 1, 15, 12)),
                email("b", "mb-inbox", mk(2026, 1, 15, 11)),
                // Same timestamp as "a"; lex on id breaks the tie.
                email("a2", "mb-inbox", mk(2026, 1, 15, 12)),
                email("d", "mb-archive", mk(2026, 1, 15, 9)),
            ],
            oauth: crate::fixture::OAuthConfig::default(),
            caldav: crate::fixture::CalDavConfig::default(),
            smtp: crate::fixture::SmtpConfig::default(),
            announce: vec![],
            discovery: crate::fixture::DiscoveryConfig::default(),
            downloads: Default::default(),
            calendars: vec![],
            events: vec![],
            account_logs: Default::default(),
            change_script: Vec::new(),
            contact_folders: vec![],
            contacts: vec![],
            contact_groups: vec![],
            other_contacts: vec![],
            directory_people: vec![],
            categories: vec![],
            groups: vec![],
            acls: vec![],
            public_folders: vec![],
            public_items: vec![],
            send_as: vec![],
            mailbox_uid_history: std::collections::HashMap::new(),
            synthetic_event_seq: 0,
            synthetic_email_seq: 0,
            synthetic_category_seq: 0,
            synthetic_contact_seq: 0,
            synthetic_mailbox_seq: 0,
            uploaded_blobs: std::collections::BTreeMap::new(),
            gmail_labels: std::collections::BTreeMap::new(),
            observed: crate::fixture::Observed::default(),
        }
    }

    #[test]
    fn email_query_sorts_desc_by_received_at_with_id_tiebreak() {
        let f = fix_for_query();
        let resp = email_query(&f, &json!({"accountId": "acct"})).unwrap();
        let ids: Vec<&str> = resp
            .get("ids")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        // 12:00 -> a, a2 (lex tiebreak) ; 11:00 -> b ; 10:00 -> c ; 09:00 -> d.
        assert_eq!(ids, vec!["a", "a2", "b", "c", "d"]);
    }

    #[test]
    fn email_query_in_mailbox_filter() {
        let f = fix_for_query();
        let resp = email_query(
            &f,
            &json!({"accountId": "acct", "filter": {"inMailbox": "mb-archive"}}),
        )
        .unwrap();
        let ids: Vec<&str> = resp
            .get("ids")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["d"]);
    }

    #[test]
    fn email_query_after_filter_uses_unix_seconds() {
        let f = fix_for_query();
        // 2026-01-15T11:00:00Z -> matches "a", "a2", "b".
        let ts = utc_ymd_hms(2026, 1, 15, 11, 0, 0).unwrap().as_second();
        let resp = email_query(&f, &json!({"accountId": "acct", "filter": {"after": ts}})).unwrap();
        let ids: Vec<&str> = resp
            .get("ids")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["a", "a2", "b"]);
    }

    #[test]
    fn email_query_after_filter_accepts_rfc3339_utc_date() {
        let f = fix_for_query();
        // Same cutoff as the unix-seconds test, expressed as a JMAP
        // UTCDate string per RFC 8621 §4.4.1.
        let resp = email_query(
            &f,
            &json!({
                "accountId": "acct",
                "filter": {"after": "2026-01-15T11:00:00Z"},
            }),
        )
        .unwrap();
        let ids: Vec<&str> = resp
            .get("ids")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["a", "a2", "b"]);
    }

    #[test]
    fn email_query_before_filter_accepts_rfc3339_utc_date() {
        let f = fix_for_query();
        // Strict-less-than-cutoff: 11:00:00Z excludes the 11:00 emails
        // ("a", "a2", "b") and keeps the earlier "c" (10:00) and "d"
        // (09:00).
        let resp = email_query(
            &f,
            &json!({
                "accountId": "acct",
                "filter": {"before": "2026-01-15T11:00:00Z"},
            }),
        )
        .unwrap();
        let ids: Vec<&str> = resp
            .get("ids")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["c", "d"]);
    }

    #[test]
    fn email_query_after_filter_rejects_garbage_string() {
        let f = fix_for_query();
        let err = email_query(
            &f,
            &json!({"accountId": "acct", "filter": {"after": "not-a-date"}}),
        )
        .unwrap_err();
        assert_eq!(err.get("type").unwrap(), "invalidArguments");
    }

    #[test]
    fn email_query_pagination_terminates_below_limit() {
        let f = fix_for_query();
        // limit 2 across 5 ids -> pages of 2, 2, 1.
        let p1 = email_query(&f, &json!({"accountId": "acct", "limit": 2, "position": 0})).unwrap();
        let p2 = email_query(&f, &json!({"accountId": "acct", "limit": 2, "position": 2})).unwrap();
        let p3 = email_query(&f, &json!({"accountId": "acct", "limit": 2, "position": 4})).unwrap();
        let len = |v: &Value| v.get("ids").unwrap().as_array().unwrap().len();
        assert_eq!(len(&p1), 2);
        assert_eq!(len(&p2), 2);
        assert_eq!(len(&p3), 1);
        // Position past total returns empty without erroring.
        let p4 = email_query(
            &f,
            &json!({"accountId": "acct", "limit": 2, "position": 99}),
        )
        .unwrap();
        assert_eq!(len(&p4), 0);
    }

    #[test]
    fn email_query_anchor_walk_terminates() {
        // bifrost's inventory walk: page 1 is position 0, every later page
        // anchors on the previous page's last id with anchorOffset 1. The
        // walk ends on an empty ids array; a server that ignores the anchor
        // serves page one forever.
        let f = fix_for_query();
        let ids_of = |v: &Value| -> Vec<String> {
            v.get("ids")
                .unwrap()
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap().to_string())
                .collect()
        };
        let p1 = email_query(&f, &json!({"accountId": "acct", "limit": 2, "position": 0})).unwrap();
        assert_eq!(ids_of(&p1), vec!["a", "a2"]);
        let p2 = email_query(
            &f,
            &json!({"accountId": "acct", "limit": 2, "anchor": "a2", "anchorOffset": 1}),
        )
        .unwrap();
        assert_eq!(ids_of(&p2), vec!["b", "c"]);
        assert_eq!(p2.get("position").unwrap().as_u64().unwrap(), 2);
        let p3 = email_query(
            &f,
            &json!({"accountId": "acct", "limit": 2, "anchor": "c", "anchorOffset": 1}),
        )
        .unwrap();
        assert_eq!(ids_of(&p3), vec!["d"]);
        let p4 = email_query(
            &f,
            &json!({"accountId": "acct", "limit": 2, "anchor": "d", "anchorOffset": 1}),
        )
        .unwrap();
        assert!(ids_of(&p4).is_empty(), "walk must terminate on empty page");
    }

    #[test]
    fn email_query_anchor_overrides_position() {
        // RFC 8620 section 5.5: anchor wins over position when both are sent.
        let f = fix_for_query();
        let resp = email_query(
            &f,
            &json!({"accountId": "acct", "limit": 2, "position": 0, "anchor": "b"}),
        )
        .unwrap();
        let ids: Vec<&str> = resp
            .get("ids")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["b", "c"]);
        assert_eq!(resp.get("position").unwrap().as_u64().unwrap(), 2);
    }

    #[test]
    fn email_query_anchor_negative_offset_clamps_at_head() {
        let f = fix_for_query();
        let resp = email_query(
            &f,
            &json!({"accountId": "acct", "limit": 2, "anchor": "a2", "anchorOffset": -5}),
        )
        .unwrap();
        let ids: Vec<&str> = resp
            .get("ids")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["a", "a2"]);
        assert_eq!(resp.get("position").unwrap().as_u64().unwrap(), 0);
    }

    #[test]
    fn email_query_unknown_anchor_is_anchor_not_found() {
        let f = fix_for_query();
        let err =
            email_query(&f, &json!({"accountId": "acct", "anchor": "no-such-id"})).unwrap_err();
        assert_eq!(err.get("type").unwrap().as_str().unwrap(), "anchorNotFound");
    }

    #[test]
    fn email_query_anchor_respects_filter_scope() {
        // The anchor resolves against the FILTERED result set: an id the
        // filter excludes is anchorNotFound even though the email exists.
        let f = fix_for_query();
        let err = email_query(
            &f,
            &json!({
                "accountId": "acct",
                "filter": {"inMailbox": "mb-archive"},
                "anchor": "a",
            }),
        )
        .unwrap_err();
        assert_eq!(err.get("type").unwrap().as_str().unwrap(), "anchorNotFound");
    }

    #[test]
    fn email_query_calculate_total_only_when_requested() {
        let f = fix_for_query();
        let r1 = email_query(&f, &json!({"accountId": "acct", "calculateTotal": true})).unwrap();
        assert_eq!(r1.get("total").unwrap().as_u64().unwrap(), 5);
        let r2 = email_query(&f, &json!({"accountId": "acct"})).unwrap();
        assert!(r2.get("total").is_none());
    }

    #[test]
    fn email_query_response_has_query_state_and_can_calculate_changes_false() {
        let f = fix_for_query();
        let r = email_query(&f, &json!({"accountId": "acct"})).unwrap();
        assert_eq!(r.get("queryState").unwrap(), "s1");
        assert_eq!(r.get("canCalculateChanges").unwrap(), false);
        assert_eq!(r.get("accountId").unwrap(), "acct");
        assert_eq!(r.get("position").unwrap().as_u64().unwrap(), 0);
    }

    #[test]
    fn email_query_unknown_account_errors() {
        let f = fix_for_query();
        let err = email_query(&f, &json!({"accountId": "nope"})).unwrap_err();
        assert_eq!(err.get("type").unwrap(), "accountNotFound");
    }

    #[test]
    fn email_query_after_and_inmailbox_combine_with_and() {
        // Regression: parse_filter previously returned on the first
        // matched key and ignored later keys, so a filter with both
        // `after` and `inMailbox` would silently ignore inMailbox and
        // bleed cross-mailbox results.
        let f = fix_for_query();
        let cutoff = utc_ymd_hms(2026, 1, 15, 11, 0, 0).unwrap().as_second();
        let resp = email_query(
            &f,
            &json!({
                "accountId": "acct",
                "filter": {"after": cutoff, "inMailbox": "mb-archive"},
            }),
        )
        .unwrap();
        // mb-archive has only "d" at 09:00, which is BEFORE the
        // cutoff; AND-ing means the result is empty, not the
        // 11:00+ inbox emails the buggy code would have returned.
        let ids: Vec<&str> = resp
            .get("ids")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert!(ids.is_empty(), "got: {ids:?}");
    }

    #[test]
    fn email_query_unsupported_filter_errors() {
        let f = fix_for_query();
        let err = email_query(
            &f,
            &json!({"accountId": "acct", "filter": {"hasAttachment": true}}),
        )
        .unwrap_err();
        assert_eq!(err.get("type").unwrap(), "unsupportedFilter");
    }

    #[test]
    fn email_query_negative_position_errors() {
        let f = fix_for_query();
        let err = email_query(&f, &json!({"accountId": "acct", "position": -1})).unwrap_err();
        assert_eq!(err.get("type").unwrap(), "invalidArguments");
    }

    #[test]
    fn email_query_caps_limit_at_256() {
        let f = fix_for_query();
        // Limit 1_000_000 is silently clamped; with 5 emails the result
        // is the full list either way, so the visible signal is just
        // "no error".
        let r = email_query(&f, &json!({"accountId": "acct", "limit": 1_000_000})).unwrap();
        assert_eq!(r.get("ids").unwrap().as_array().unwrap().len(), 5);
    }

    // ── Email/get tests ─────────────────────────────────────────────

    fn fix_for_get() -> Fixture {
        let ts = utc_ymd_hms(2026, 1, 15, 10, 0, 0).unwrap();
        let sent = utc_ymd_hms(2026, 1, 15, 9, 59, 50).unwrap();
        Fixture {
            name: "g".into(),
            identity: crate::fixture::FixtureIdentity::default(),
            reset_epoch: 0,
            calendar_delta: Default::default(),
            state_seed: "s1".into(),
            accounts: vec![Account {
                id: "acct".into(),
                name: "a@b".into(),
                is_personal: true,
                primary: true,
            }],
            mailboxes: vec![Mailbox {
                id: "mb-inbox".into(),
                account_id: "acct".into(),
                name: "Inbox".into(),
                role: Some(Role::Inbox),
                parent_id: None,
                sort_order: Some(0),
                is_subscribed: true,
            }],
            emails: vec![Email {
                id: "e1".into(),
                account_id: "acct".into(),
                thread_id: "t1".into(),
                mailbox_ids: vec!["mb-inbox".into()],
                keywords: vec!["$seen".into(), "$flagged".into()],
                received_at: ts,
                sent_at: sent,
                from: vec![Address {
                    name: Some("Alice".into()),
                    email: "alice@example.com".into(),
                }],
                to: vec![Address {
                    name: None,
                    email: "bob@example.com".into(),
                }],
                cc: vec![],
                bcc: vec![],
                reply_to: vec![],
                subject: Some("hi".into()),
                preview: None,
                message_id: vec!["<e1@example.com>".into()],
                in_reply_to: vec![],
                references: vec![],
                has_attachment: false,
                body: Body::text("hello".into()),
                attachments: vec![],
                raw_bytes: None,
                raw_mime: None,
                import_blob_id: None,
                extra_headers: Vec::new(),
                reaction_type: None,
                gmail_category: None,
                graph_extended_properties: Vec::new(),
                reaction_count: None,
            }],
            oauth: crate::fixture::OAuthConfig::default(),
            caldav: crate::fixture::CalDavConfig::default(),
            smtp: crate::fixture::SmtpConfig::default(),
            announce: vec![],
            discovery: crate::fixture::DiscoveryConfig::default(),
            downloads: Default::default(),
            calendars: vec![],
            events: vec![],
            account_logs: Default::default(),
            change_script: Vec::new(),
            contact_folders: vec![],
            contacts: vec![],
            contact_groups: vec![],
            other_contacts: vec![],
            directory_people: vec![],
            categories: vec![],
            groups: vec![],
            acls: vec![],
            public_folders: vec![],
            public_items: vec![],
            send_as: vec![],
            mailbox_uid_history: std::collections::HashMap::new(),
            synthetic_event_seq: 0,
            synthetic_email_seq: 0,
            synthetic_category_seq: 0,
            synthetic_contact_seq: 0,
            synthetic_mailbox_seq: 0,
            uploaded_blobs: std::collections::BTreeMap::new(),
            gmail_labels: std::collections::BTreeMap::new(),
            observed: crate::fixture::Observed::default(),
        }
    }

    #[test]
    fn email_get_returns_state_for_empty_ids() {
        let f = fix_for_get();
        let resp = email_get(&f, &json!({"accountId": "acct", "ids": []})).unwrap();
        assert_eq!(resp.get("state").unwrap(), "s1");
        assert!(resp.get("list").unwrap().as_array().unwrap().is_empty());
        assert!(resp.get("notFound").unwrap().as_array().unwrap().is_empty());
    }

    #[test]
    fn email_get_full_shape() {
        let f = fix_for_get();
        let resp = email_get(
            &f,
            &json!({
                "accountId": "acct",
                "ids": ["e1"],
                "fetchTextBodyValues": true,
            }),
        )
        .unwrap();
        let item = &resp.get("list").unwrap().as_array().unwrap()[0];

        assert_eq!(item.get("id").unwrap(), "e1");
        assert_eq!(item.get("threadId").unwrap(), "t1");
        assert_eq!(item.get("blobId").unwrap(), "blob-e1");
        // The assembled message's octet count, what `blob-e1` serves.
        let assembled = crate::imap::assembled_rfc822(&f.emails[0]);
        assert_eq!(item.get("size").unwrap(), assembled.len());
        assert_eq!(item.get("subject").unwrap(), "hi");
        assert_eq!(item.get("hasAttachment").unwrap(), false);

        // Timestamps as RFC3339 UTCDate / Date strings per RFC 8621
        // §4.1.1.
        assert_eq!(item.get("receivedAt").unwrap(), "2026-01-15T10:00:00Z");
        let sent = item.get("sentAt").unwrap().as_str().unwrap();
        let received = item.get("receivedAt").unwrap().as_str().unwrap();
        let sent_ts = sent.parse::<jiff::Timestamp>().unwrap();
        let received_ts = received.parse::<jiff::Timestamp>().unwrap();
        assert!(sent_ts < received_ts);

        // mailboxIds + keywords are maps to true.
        let mb = item.get("mailboxIds").unwrap().as_object().unwrap();
        assert_eq!(mb.get("mb-inbox").unwrap(), true);
        let kw = item.get("keywords").unwrap().as_object().unwrap();
        assert_eq!(kw.get("$seen").unwrap(), true);
        assert_eq!(kw.get("$flagged").unwrap(), true);

        // Addresses: from is an array even though there's one entry.
        let from = item.get("from").unwrap().as_array().unwrap();
        assert_eq!(from[0].get("name").unwrap(), "Alice");
        assert_eq!(from[0].get("email").unwrap(), "alice@example.com");
        // null name when fixture omits it.
        let to = item.get("to").unwrap().as_array().unwrap();
        assert!(to[0].get("name").unwrap().is_null());

        // Empty address lists serialize as null (parser tolerates both).
        assert!(item.get("cc").unwrap().is_null());
        assert!(item.get("bcc").unwrap().is_null());

        // Header references are null when empty.
        assert!(item.get("inReplyTo").unwrap().is_null());
        assert!(item.get("references").unwrap().is_null());
        let mid = item.get("messageId").unwrap().as_array().unwrap();
        assert_eq!(mid[0], "e1@example.com");

        // Body part shape.
        let tb = item.get("textBody").unwrap().as_array().unwrap();
        assert_eq!(tb.len(), 1);
        let part = &tb[0];
        assert_eq!(part.get("partId").unwrap(), "e1:text");
        assert_eq!(part.get("type").unwrap(), "text/plain");
        assert_eq!(part.get("charset").unwrap(), "utf-8");
        assert_eq!(part.get("size").unwrap(), 5);
        assert!(item.get("htmlBody").unwrap().as_array().unwrap().is_empty());

        // bodyValues populated because fetchTextBodyValues was true.
        let bv = item.get("bodyValues").unwrap().as_object().unwrap();
        let entry = bv.get("e1:text").unwrap();
        assert_eq!(entry.get("value").unwrap(), "hello");
        assert_eq!(entry.get("isEncodingProblem").unwrap(), false);
        assert_eq!(entry.get("isTruncated").unwrap(), false);

        // Attachments empty array.
        assert_eq!(
            item.get("attachments").unwrap().as_array().unwrap().len(),
            0
        );

        // No custom header property is emitted unrequested.
        assert!(
            item.as_object()
                .unwrap()
                .keys()
                .all(|k| !k.starts_with("header:"))
        );
    }

    #[test]
    fn email_get_omits_body_values_when_not_requested() {
        let f = fix_for_get();
        let resp = email_get(&f, &json!({"accountId": "acct", "ids": ["e1"]})).unwrap();
        let item = &resp.get("list").unwrap().as_array().unwrap()[0];
        assert!(item.get("bodyValues").is_none());
    }

    #[test]
    fn email_get_reports_not_found() {
        let f = fix_for_get();
        let resp = email_get(&f, &json!({"accountId": "acct", "ids": ["e1", "ghost"]})).unwrap();
        assert_eq!(resp.get("list").unwrap().as_array().unwrap().len(), 1);
        let nf = resp.get("notFound").unwrap().as_array().unwrap();
        assert_eq!(nf, &vec![Value::String("ghost".into())]);
    }

    #[test]
    fn email_get_null_ids_returns_all() {
        let f = fix_for_get();
        let resp = email_get(&f, &json!({"accountId": "acct", "ids": null})).unwrap();
        assert_eq!(resp.get("list").unwrap().as_array().unwrap().len(), 1);
    }

    #[test]
    fn email_get_unknown_account_errors() {
        let f = fix_for_get();
        let err = email_get(&f, &json!({"accountId": "nope", "ids": []})).unwrap_err();
        assert_eq!(err.get("type").unwrap(), "accountNotFound");
    }
}
