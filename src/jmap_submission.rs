//! JMAP EmailSubmission surface (RFC 8621 section 7): `EmailSubmission/get`,
//! `EmailSubmission/query` and `EmailSubmission/set` (create, cancel
//! through `update`, destroy). `EmailSubmission/changes` is `unknownMethod`.
//!
//! Every created submission is a row of the account's
//! [`SubmissionLedger`], which lives in `Fixture::account_logs` (beside the
//! change logs and the IMAP incarnation ledger, so hand-built fixtures need
//! no new struct-literal field) and is rewound with the rest of the fixture
//! image by `POST /test/fixture/reset`. A row keeps what a client needs to
//! replay a submission: `emailId`, `threadId`, `identityId`, the envelope
//! with its SMTP parameters, `sendAt` and `undoStatus`.
//!
//! Bifrost reschedules a pending submission by reading its row, canceling
//! it under the returned EmailSubmission state, and creating a replacement
//! for the same email and identity. It replaces the MAIL FROM hold
//! parameters with a new `holduntil` and preserves the recipients. Before
//! replacement it queries for a rival pending or final submission, then
//! guards the create with the cancel's `newState` or a freshly read state.
//! The mock advances the per-account submission revision when its ledger
//! changes, so stale guards fail even when the Email state is unchanged.
//!
//! There is no delivery and no clock. A submission whose envelope MAIL FROM
//! carries a FUTURERELEASE hold (`holduntil` / a non-zero `holdfor`,
//! RFC 4865) is `pending` and stays pending until canceled or destroyed,
//! even after its release time; every other submission is `final` at
//! creation. The `onSuccessUpdateEmail` / `onSuccessDestroyEmail` implicit
//! `Email/set` fires when the submission operation succeeds (RFC 8621
//! section 7.5). A create can file a held email in Sent if it requests
//! that action. Canceling a submission changes its row, and any email
//! update on cancel requires its own `onSuccess*` action.
//!
//! Every create must name an `identityId` of the request's account
//! (RFC 8621 section 7). The From check uses that identity.
//!
//! An omitted, unknown or foreign `identityId` is `invalidProperties`
//! before any `onSuccess*` action runs; a `#creationId` resolves first.
//! The message From (read from the assembled header block) must be an
//! address the identity covers (`forbiddenFrom`), and so must an explicit
//! envelope MAIL FROM (`forbiddenMailFrom`). Coverage is the one rule in
//! `crate::sending_identity`, shared with the `[[send_as]]` loader. An
//! omitted envelope is derived from the message (falling back to the
//! identity's address, see `derive_envelope`), and a derived recipient
//! the explicit rule would refuse is `invalidRecipients`. Cancel runs
//! through `update` (`ifInState`-guarded; a `final` row is
//! `cannotUnsend`). The consumer-side flow is in
//! `reference/protocols/jmap.md` section "Submissions".

use std::collections::{BTreeMap, BTreeSet};

use jiff::Timestamp;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::addr_spec::{AddrSpec, same_mailbox};
use crate::fixture::{Email, Fixture, MutationDiff};
use crate::jmap::{
    apply_email_patch, deleted_keyword_refusal, invalid_property, parse_destroy_ids,
    patch_sets_deleted_keyword, require_account, set_error, set_response,
};
use crate::jmap_filter::Filter;
use crate::jmap_scope::{CreatedIds, SetScope};
use crate::sending_identity::{Coverage, identity_permits};

/// One account's submissions plus the counters behind their ids and the
/// EmailSubmission state token.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SubmissionLedger {
    /// Live rows, in creation order.
    rows: Vec<Submission>,
    /// Ids minted so far; `submission-<n>` is never reissued within a
    /// fixture lifetime, so a destroyed id cannot alias a new row.
    minted: u64,
    /// Bumped once per `EmailSubmission/set` that changed the ledger.
    revision: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Submission {
    pub id: String,
    pub email_id: String,
    pub thread_id: String,
    pub identity_id: String,
    pub envelope: Envelope,
    pub send_at: Timestamp,
    pub undo_status: UndoStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UndoStatus {
    Pending,
    Final,
    Canceled,
}

impl UndoStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Final => "final",
            Self::Canceled => "canceled",
        }
    }
}

/// RFC 8621 section 7 `Envelope`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Envelope {
    pub mail_from: EnvelopeAddress,
    pub rcpt_to: Vec<EnvelopeAddress>,
}

/// RFC 8621 section 7 envelope `Address`: an SMTP path plus its
/// parameters (`null` when none were given).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvelopeAddress {
    pub email: String,
    pub parameters: Option<BTreeMap<String, Option<String>>>,
}

impl EnvelopeAddress {
    fn bare(email: String) -> Self {
        Self {
            email,
            parameters: None,
        }
    }

    fn to_json(&self) -> Value {
        json!({
            "email": self.email,
            "parameters": self.parameters.as_ref().map_or(Value::Null, |p| {
                Value::Object(
                    p.iter()
                        .map(|(k, v)| (k.clone(), v.clone().map_or(Value::Null, Value::String)))
                        .collect(),
                )
            }),
        })
    }

    /// The parameter `name`, matched case-insensitively (SMTP keywords).
    /// `Some(None)` is a parameter given with no value.
    fn param(&self, name: &str) -> Option<Option<&str>> {
        self.parameters.as_ref().and_then(|p| {
            p.iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_deref())
        })
    }
}

impl Envelope {
    fn to_json(&self) -> Value {
        json!({
            "mailFrom": self.mail_from.to_json(),
            "rcptTo": self.rcpt_to.iter().map(EnvelopeAddress::to_json).collect::<Vec<_>>(),
        })
    }
}

/// The account's EmailSubmission state token.
fn state(fix: &Fixture, account_id: &str) -> String {
    let revision = fix
        .account_logs
        .submissions
        .get(account_id)
        .map_or(0, |l| l.revision);
    format!("{}.sub{revision}", fix.state_seed)
}

/// Conditions evaluate against the submission snapshot in the ledger.
enum SubmissionCondition {
    IdentityIds(Vec<String>),
    EmailIds(Vec<String>),
    ThreadIds(Vec<String>),
    UndoStatus(String),
    Before(Timestamp),
    After(Timestamp),
}

impl SubmissionCondition {
    fn parse(key: &str, value: &Value) -> Result<Self, Value> {
        let ids = || -> Result<Vec<String>, Value> {
            let invalid =
                || invalid_arguments(&format!("filter.{key} must be an array of strings"));
            value
                .as_array()
                .ok_or_else(invalid)?
                .iter()
                .map(|id| id.as_str().map(str::to_owned).ok_or_else(invalid))
                .collect()
        };
        let bound = || {
            value
                .as_str()
                .and_then(|date| crate::timeutil::parse_utc_date(date).ok())
                .ok_or_else(|| invalid_arguments(&format!("filter.{key} must be a UTCDate")))
        };
        match key {
            "identityIds" => ids().map(Self::IdentityIds),
            "emailIds" => ids().map(Self::EmailIds),
            "threadIds" => ids().map(Self::ThreadIds),
            "undoStatus" => value
                .as_str()
                .map(|status| Self::UndoStatus(status.to_owned()))
                .ok_or_else(|| invalid_arguments("filter.undoStatus must be a string")),
            "before" => bound().map(Self::Before),
            "after" => bound().map(Self::After),
            _ => Err(json!({
                "type": "unsupportedFilter",
                "description": format!("EmailSubmission/query does not support filter.{key}")
            })),
        }
    }

    fn matches(&self, row: &Submission) -> bool {
        match self {
            Self::IdentityIds(ids) => ids.contains(&row.identity_id),
            Self::EmailIds(ids) => ids.contains(&row.email_id),
            Self::ThreadIds(ids) => ids.contains(&row.thread_id),
            Self::UndoStatus(status) => status == row.undo_status.as_str(),
            Self::Before(bound) => row.send_at < *bound,
            Self::After(bound) => row.send_at >= *bound,
        }
    }
}

pub(crate) fn email_submission_query(fix: &Fixture, args: &Value) -> Result<Value, Value> {
    let account_id = require_account(fix, args)?;
    use crate::jmap_query::{Comparator, QueryKind, QueryWindow, unsupported_sort};

    let sort = Comparator::parse_sort(args.get("sort"))?
        .into_iter()
        .map(|comparator| {
            // RFC 8621 section 7.3 calls the comparator sentAt. Its
            // value is the submission's sendAt, including a scheduled hold.
            let compare: fn(&Submission, &Submission) -> std::cmp::Ordering =
                match comparator.property {
                    "emailId" => |a, b| a.email_id.cmp(&b.email_id),
                    "threadId" => |a, b| a.thread_id.cmp(&b.thread_id),
                    "sentAt" => |a, b| a.send_at.cmp(&b.send_at),
                    other => {
                        return Err(unsupported_sort(&format!(
                            "EmailSubmission/query cannot sort by {other:?}"
                        )));
                    }
                };
            Ok((compare, comparator.ascending))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let filter = Filter::parse(args.get("filter"), SubmissionCondition::parse)?;
    let window = QueryWindow::parse(args, QueryKind::Submission)?;
    let mut matches: Vec<_> = fix
        .account_logs
        .submissions
        .get(account_id)
        .into_iter()
        .flat_map(|ledger| &ledger.rows)
        .filter(|row| filter.matches(&|condition| condition.matches(row)))
        .collect();
    if !sort.is_empty() {
        // A stable sort keeps ledger order when all comparators tie.
        matches.sort_by(|a, b| {
            sort.iter()
                .map(|(compare, ascending)| {
                    let order = compare(a, b);
                    if *ascending { order } else { order.reverse() }
                })
                .find(|order| !order.is_eq())
                .unwrap_or(std::cmp::Ordering::Equal)
        });
    }
    let total = matches.len();
    let page = window.resolve(&matches, |row| row.id.as_str())?;
    let ids: Vec<_> = matches[page.range].iter().map(|row| &row.id).collect();
    let mut result = json!({
        "accountId": account_id,
        "queryState": state(fix, account_id),
        "canCalculateChanges": false,
        "ids": ids,
        "position": page.position,
    });
    if window.calculate_total {
        result["total"] = json!(total);
    }
    Ok(result)
}

/// Every property `EmailSubmission/get` returns, RFC 8621 section 7 order.
const PROPERTIES: &[&str] = &[
    "id",
    "identityId",
    "emailId",
    "threadId",
    "envelope",
    "sendAt",
    "undoStatus",
    "deliveryStatus",
    "dsnBlobIds",
    "mdnBlobIds",
];

fn invalid_arguments(description: &str) -> Value {
    json!({ "type": "invalidArguments", "description": description })
}

/// `EmailSubmission/get` (RFC 8620 section 5.1 over RFC 8621 section 7.1),
/// scoped to the request's `accountId`.
pub fn email_submission_get(fixture: &Fixture, args: &Value) -> Result<Value, Value> {
    let account_id = require_account(fixture, args)?;
    let properties: Vec<&str> = match args.get("properties") {
        None | Some(Value::Null) => PROPERTIES.to_vec(),
        Some(Value::Array(props)) => {
            let mut out = vec!["id"];
            for p in props {
                let Some(name) = p
                    .as_str()
                    .and_then(|n| PROPERTIES.iter().find(|k| **k == n))
                else {
                    return Err(invalid_arguments(&format!(
                        "unknown EmailSubmission property {p}"
                    )));
                };
                if !out.contains(name) {
                    out.push(name);
                }
            }
            out
        }
        Some(_) => return Err(invalid_arguments("properties must be an array or null")),
    };
    let rows: &[Submission] = fixture
        .account_logs
        .submissions
        .get(account_id)
        .map_or(&[], |l| &l.rows);
    let (list, not_found) = match args.get("ids") {
        None | Some(Value::Null) => (
            rows.iter().map(|s| serialize(s, &properties)).collect(),
            Vec::new(),
        ),
        Some(Value::Array(requested)) => {
            let mut list = Vec::new();
            let mut not_found = Vec::new();
            let mut seen = BTreeSet::new();
            for v in requested {
                let Some(id) = v.as_str() else {
                    return Err(invalid_arguments("ids must be an array of strings"));
                };
                if !seen.insert(id) {
                    continue;
                }
                match rows.iter().find(|s| s.id == id) {
                    Some(s) => list.push(serialize(s, &properties)),
                    None => not_found.push(Value::String(id.to_string())),
                }
            }
            (list, not_found)
        }
        Some(_) => return Err(invalid_arguments("ids must be an array or null")),
    };
    Ok(json!({
        "accountId": account_id,
        "state": state(fixture, account_id),
        "list": list,
        "notFound": not_found,
    }))
}

fn serialize(s: &Submission, properties: &[&str]) -> Value {
    let mut out = Map::new();
    for p in properties {
        let v = match *p {
            "id" => Value::String(s.id.clone()),
            "identityId" => Value::String(s.identity_id.clone()),
            "emailId" => Value::String(s.email_id.clone()),
            "threadId" => Value::String(s.thread_id.clone()),
            "envelope" => s.envelope.to_json(),
            // Full precision: a `holduntil` with a fraction reads back as
            // the instant that was accepted.
            "sendAt" => Value::String(s.send_at.to_string()),
            "undoStatus" => Value::String(s.undo_status.as_str().to_string()),
            // No delivery is simulated, so there is no per-recipient
            // status and no DSN / MDN blob.
            "deliveryStatus" => Value::Null,
            "dsnBlobIds" | "mdnBlobIds" => Value::Array(vec![]),
            _ => continue,
        };
        out.insert((*p).to_string(), v);
    }
    Value::Object(out)
}

/// What one validated create will insert.
struct PlannedCreate {
    create_id: String,
    email_id: String,
    thread_id: String,
    identity_id: String,
    envelope: Envelope,
    send_at: Timestamp,
    undo_status: UndoStatus,
}

/// `EmailSubmission/set` (RFC 8621 section 7.5).
///
/// Two phases. Every create, update and destroy is judged against the
/// fixture as it stood when the call began, with no write; then the
/// ledger changes are applied; then the one implicit `Email/set` the
/// `onSuccess*` arguments ask for runs against the email ids the
/// successful operations captured. So an `onSuccessDestroyEmail` on one
/// create cannot remove the email a second create of the same call
/// still has to validate.
pub fn email_submission_set(
    fixture: &mut Fixture,
    args: &Value,
    prior: &[(String, Value)],
    created: &mut CreatedIds,
) -> Result<(Value, Option<Value>), Value> {
    let account_id = require_account(fixture, args)?.to_string();
    for key in ["create", "update", "onSuccessUpdateEmail"] {
        if !args.get(key).is_none_or(|v| v.is_null() || v.is_object()) {
            return Err(invalid_arguments(&format!(
                "{key} must be an object or null"
            )));
        }
    }
    if !args
        .get("ifInState")
        .is_none_or(|v| v.is_null() || v.is_string())
    {
        return Err(invalid_arguments("ifInState must be a string or null"));
    }
    let object_arg = |key: &str| {
        args.get(key)
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default()
    };
    let creates = object_arg("create");
    let updates = object_arg("update");
    let on_success_update = object_arg("onSuccessUpdateEmail");
    let destroys = parse_destroy_ids(args, "destroy")?;
    let on_success_destroy = parse_destroy_ids(args, "onSuccessDestroyEmail")?;

    let old_state = state(fixture, &account_id);
    if let Some(expected) = args.get("ifInState").and_then(Value::as_str)
        && expected != old_state
    {
        return Err(json!({
            "type": "stateMismatch",
            "description": format!(
                "ifInState {expected:?} does not match current state {old_state:?}"
            ),
        }));
    }

    // Phase 1: judge everything against the unchanged fixture.
    let mut not_created = Map::new();
    let mut planned: Vec<PlannedCreate> = Vec::new();
    for (create_id, sub) in &creates {
        match plan_create(fixture, &account_id, sub, prior, created) {
            Ok(plan) => planned.push(PlannedCreate {
                create_id: create_id.clone(),
                ..plan
            }),
            Err(err) => {
                not_created.insert(create_id.clone(), err);
            }
        }
    }
    let rows: Vec<Submission> = fixture
        .account_logs
        .submissions
        .get(&account_id)
        .map(|l| l.rows.clone())
        .unwrap_or_default();
    let mut not_updated = Map::new();
    let mut cancels: Vec<String> = Vec::new();
    let mut updated_ids: Vec<String> = Vec::new();
    for (id, patch) in &updates {
        let Some(row) = rows.iter().find(|r| &r.id == id) else {
            not_updated.insert(id.clone(), set_error("notFound", "no such submission"));
            continue;
        };
        match judge_update(row, patch) {
            Ok(cancel) => {
                if cancel {
                    cancels.push(id.clone());
                }
                updated_ids.push(id.clone());
            }
            Err(err) => {
                not_updated.insert(id.clone(), err);
            }
        }
    }
    let mut not_destroyed = Map::new();
    let mut destroyed: Vec<String> = Vec::new();
    for id in &destroys {
        if rows.iter().any(|r| &r.id == id) {
            if !destroyed.contains(id) {
                destroyed.push(id.clone());
            }
        } else {
            not_destroyed.insert(id.clone(), set_error("notFound", "no such submission"));
        }
    }

    // The email each successful operation names, keyed the way the
    // `onSuccess*` arguments address it: `#<creationId>` for a create,
    // the submission id for an update or destroy. Captured before any
    // row is removed.
    let mut targets: BTreeMap<String, String> = BTreeMap::new();
    for id in updated_ids.iter().chain(destroyed.iter()) {
        if let Some(row) = rows.iter().find(|r| &r.id == id) {
            targets.insert(id.clone(), row.email_id.clone());
        }
    }

    // Phase 2: the ledger.
    let mut created_out = Map::new();
    let changed = !planned.is_empty() || !cancels.is_empty() || !destroyed.is_empty();
    {
        let ledger = fixture
            .account_logs
            .submissions
            .entry(account_id.clone())
            .or_default();
        for plan in planned {
            ledger.minted += 1;
            let id = format!("submission-{}", ledger.minted);
            created.insert(&plan.create_id, &id);
            targets.insert(format!("#{}", plan.create_id), plan.email_id.clone());
            created_out.insert(
                plan.create_id.clone(),
                json!({
                    "id": id,
                    "threadId": plan.thread_id,
                    "sendAt": plan.send_at.to_string(),
                    "undoStatus": plan.undo_status.as_str(),
                }),
            );
            ledger.rows.push(Submission {
                id,
                email_id: plan.email_id,
                thread_id: plan.thread_id,
                identity_id: plan.identity_id,
                envelope: plan.envelope,
                send_at: plan.send_at,
                undo_status: plan.undo_status,
            });
        }
        for id in &cancels {
            if let Some(row) = ledger.rows.iter_mut().find(|r| &r.id == id) {
                row.undo_status = UndoStatus::Canceled;
            }
        }
        ledger.rows.retain(|r| !destroyed.contains(&r.id));
        if changed {
            ledger.revision += 1;
        }
    }
    let new_state = state(fixture, &account_id);

    // Phase 3: the implicit Email/set.
    let implicit = implicit_email_set(
        fixture,
        &account_id,
        created,
        &targets,
        &on_success_update,
        &on_success_destroy,
        args,
    );

    let updated_out: Map<String, Value> = updated_ids
        .into_iter()
        .map(|id| (id, Value::Null))
        .collect();
    Ok((
        set_response(
            &account_id,
            &old_state,
            &new_state,
            created_out,
            not_created,
            updated_out,
            not_updated,
            destroyed,
            not_destroyed,
        ),
        implicit,
    ))
}

/// Judge one update. Only `undoStatus` may be patched, and only to
/// `canceled`: `Ok(true)` cancels a pending row, `Ok(false)` is an
/// already-canceled row left unchanged, a `final` row is `cannotUnsend`.
fn judge_update(row: &Submission, patch: &Value) -> Result<bool, Value> {
    let patch = patch
        .as_object()
        .ok_or_else(|| set_error("invalidPatch", "update must be a PatchObject"))?;
    let others: Vec<&str> = patch
        .keys()
        .map(String::as_str)
        .filter(|k| *k != "undoStatus")
        .collect();
    if !others.is_empty() {
        return Err(crate::jmap::set_error_with_properties(
            "invalidProperties",
            &format!(
                "only undoStatus may be updated on an EmailSubmission: {}",
                others.join(", ")
            ),
            &others,
        ));
    }
    // Absent is an empty patch; present must be the string `canceled`
    // (a `null` or other type is refused, never read as absent, since an
    // "unchanged" success would still fire the onSuccess actions).
    let Some(value) = patch.get("undoStatus") else {
        return Ok(false);
    };
    match value.as_str() {
        Some("canceled") => match row.undo_status {
            UndoStatus::Pending => Ok(true),
            UndoStatus::Canceled => Ok(false),
            UndoStatus::Final => Err(set_error(
                "cannotUnsend",
                "the submission is final; it has already been sent",
            )),
        },
        _ => Err(invalid_property(
            "undoStatus",
            "undoStatus may only be set to canceled",
        )),
    }
}

/// Validate one create against the unchanged fixture and plan its row.
/// `create_id` is filled in by the caller.
fn plan_create(
    fix: &Fixture,
    account_id: &str,
    sub: &Value,
    prior: &[(String, Value)],
    created: &CreatedIds,
) -> Result<PlannedCreate, Value> {
    // Two distinct reference mechanisms reach `emailId`: the RFC 8620
    // section 3.7 result reference `#emailId` (resolved against `prior`),
    // and a plain `emailId` string that may itself be a section 5.3
    // `#creationId` (resolved through `created`).
    let email_id = resolve_submission_email_id(sub, prior)
        .and_then(|id| created.resolve(&id))
        .ok_or_else(|| invalid_property("emailId", "missing or unresolvable emailId"))?;
    // Scoped to the request's account like every other `/set` id.
    let email = fix
        .emails
        .iter()
        .find(|e| e.id == email_id && e.account_id == account_id && e.jmap_visible())
        .ok_or_else(|| invalid_property("emailId", &format!("emailId {email_id:?} not found")))?;
    let explicit = parse_envelope(sub)?;
    // RFC 8621 section 7: `identityId` is required. One that is omitted,
    // not a string, or not an identity of the request's account is
    // `invalidProperties`, refused before any onSuccess action can file
    // or destroy the email. A `#creationId` resolves through the
    // request's creation ids (RFC 8620 section 5.3) before the account
    // lookup, and the resolved id is what the row stores. Identities are
    // the account's `[[send_as]]` rows, the set `Identity/get` returns.
    let not_an_identity = |what: &str| {
        invalid_property(
            "identityId",
            &format!("identityId {what} is not an identity of this account"),
        )
    };
    let raw_identity = match sub.get("identityId") {
        None => {
            return Err(invalid_property(
                "identityId",
                "identityId is required (RFC 8621 section 7)",
            ));
        }
        Some(Value::String(id)) => id,
        Some(other) => return Err(not_an_identity(&other.to_string())),
    };
    let identity_id = SetScope::new(account_id, created).resolve(raw_identity, "identityId")?;
    let identity = fix
        .send_as_for(account_id)
        .find(|s| s.id == identity_id)
        .ok_or_else(|| not_an_identity(&format!("{identity_id:?}")))?;
    let from = submission_sender_refusal(email, explicit.as_ref(), &identity.send_as_email)?;
    let envelope = match explicit {
        Some(envelope) => envelope,
        None => derive_envelope(email, &identity.send_as_email, &from)?,
    };
    if envelope.rcpt_to.is_empty() {
        return Err(set_error(
            "noRecipients",
            "the envelope has no recipients (RFC 8621 section 7.5)",
        ));
    }
    let (undo_status, send_at) = hold(&envelope.mail_from, email)?;
    Ok(PlannedCreate {
        create_id: String::new(),
        email_id,
        thread_id: email.thread_id.clone(),
        identity_id,
        envelope,
        send_at,
        undo_status,
    })
}

/// The FUTURERELEASE hold (RFC 4865) the envelope MAIL FROM carries:
/// `holduntil` (an RFC 3339 instant) or `holdfor` (whole seconds, at most
/// the advertised `maxDelayedSend`), never both. A hold makes the
/// submission `pending`; without one it is `final`. With no clock,
/// `sendAt` is the hold instant, else the email's `receivedAt` plus any
/// `holdfor`.
fn hold(mail_from: &EnvelopeAddress, email: &Email) -> Result<(UndoStatus, Timestamp), Value> {
    let bad = |why: &str| invalid_property("envelope", why);
    // SMTP keywords are case-insensitive, so `HOLDUNTIL` and `holduntil`
    // are one parameter given twice: refused, not resolved by map order.
    let count = |name: &str| {
        mail_from.parameters.as_ref().map_or(0, |p| {
            p.keys().filter(|k| k.eq_ignore_ascii_case(name)).count()
        })
    };
    if count("holduntil") > 1 || count("holdfor") > 1 {
        return Err(bad("a FUTURERELEASE parameter is given more than once"));
    }
    let until = mail_from.param("holduntil");
    let for_ = mail_from.param("holdfor");
    match (until, for_) {
        (Some(_), Some(_)) => Err(bad("holduntil and holdfor are mutually exclusive")),
        (Some(until), None) => {
            let at = until
                .and_then(|v| crate::timeutil::parse_wire_instant(v).ok())
                .ok_or_else(|| bad("holduntil must be an RFC 3339 date-time"))?;
            Ok((UndoStatus::Pending, at))
        }
        (None, Some(secs)) => {
            let secs = secs
                .filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|v| v.parse::<u64>().ok())
                .filter(|n| *n <= crate::routes::SUBMISSION_MAX_DELAYED_SEND)
                .ok_or_else(|| {
                    bad("holdfor must be whole seconds no larger than maxDelayedSend")
                })?;
            let at = email
                .received_at
                .checked_add(jiff::SignedDuration::from_secs(
                    i64::try_from(secs).unwrap_or(i64::MAX),
                ))
                .map_err(|_| bad("holdfor overflows the timestamp range"))?;
            let status = if secs == 0 {
                UndoStatus::Final
            } else {
                UndoStatus::Pending
            };
            Ok((status, at))
        }
        (None, None) => Ok((UndoStatus::Final, email.received_at)),
    }
}

/// The envelope the server derives when the create gives none (RFC 8621
/// section 7), read from the assembled header block - the bytes the
/// message would be sent as. Runs after [`submission_sender_refusal`]
/// passed, which hands over the message's From mailboxes (non-empty, every
/// one covered by the identity).
///
/// MAIL FROM: the first address of the LAST Sender field when the
/// message has one, else of the last From field (more than one such
/// field or address is accepted, not refused: the RFC's SHOULD-reject is
/// a judgement on client bytes this mock has no reason to make, and
/// Stalwart does not make it either). That address is used as spelled
/// when the identity permits it; otherwise the RFC says the identity's
/// email MUST be used. A wildcard identity's email is a pattern, not a
/// mailbox, so it falls back instead to the first address of the last
/// From field, else the first From mailbox - addresses the identity was
/// just shown to cover. Either way MAIL FROM is a mailbox or a concrete
/// identity's address, never refused.
///
/// RCPT TO is every To, Cc and Bcc mailbox in header order, deduplicated
/// by mailbox (domain ASCII case-insensitively, local part exactly once
/// unquoted; strings that are not mailboxes by exact spelling), keeping
/// the first spelling. `Sales@x` and `sales@x` may be two mailboxes and
/// both stay. A derived recipient must pass the same address rule an
/// explicit one does ([`is_envelope_email`]), so the stored envelope is
/// replayable as an explicit envelope. A recipient that fails it refuses
/// the create with RFC 8621
/// section 7.5 `invalidRecipients`, listing every failing address.
fn derive_envelope(email: &Email, identity: &str, from: &[String]) -> Result<Envelope, Value> {
    use crate::jmap_headers::{field_addresses, last_field_first_address};
    let block = crate::imap::assembled_rfc822_headers(email);
    let last_from = || last_field_first_address(&block, "From").flatten();
    let candidate = last_field_first_address(&block, "Sender").unwrap_or_else(last_from);
    let mail_from = match candidate {
        Some(address) if identity_permits(identity, &address) => address,
        _ if !matches!(Coverage::of(identity), Coverage::Domain(_)) => identity.to_string(),
        _ => last_from()
            .or_else(|| from.first().cloned())
            .unwrap_or_default(),
    };
    let mut rcpt_to: Vec<EnvelopeAddress> = Vec::new();
    for address in ["To", "Cc", "Bcc"]
        .iter()
        .flat_map(|name| field_addresses(&block, name))
    {
        if !rcpt_to.iter().any(|r| same_mailbox(&r.email, &address)) {
            rcpt_to.push(EnvelopeAddress::bare(address));
        }
    }
    let invalid: Vec<Value> = rcpt_to
        .iter()
        .filter(|r| !is_envelope_email(&r.email))
        .map(|r| Value::String(r.email.clone()))
        .collect();
    if !invalid.is_empty() {
        let mut error = set_error(
            "invalidRecipients",
            "a recipient derived from the message headers is not a valid envelope address",
        );
        if let Value::Object(map) = &mut error {
            map.insert("invalidRecipients".to_string(), Value::Array(invalid));
        }
        return Err(error);
    }
    Ok(Envelope {
        mail_from: EnvelopeAddress::bare(mail_from),
        rcpt_to,
    })
}

/// Whether a string may stand as an envelope Address `email`, explicit or
/// derived: a single line (no CR, LF or NUL), holding `<` or `>` only as
/// part of a valid mailbox ([`AddrSpec`]). That catches a bracketed SMTP
/// path (`<a@x>`) while admitting a quoted local part that contains one
/// (`"a>b"@x`). No other address syntax is enforced: the sender checks
/// judge MAIL FROM against the identity, and a string that is not a
/// mailbox permits nothing.
fn is_envelope_email(email: &str) -> bool {
    !email.contains(['\r', '\n', '\0'])
        && (!email.contains(['<', '>']) || AddrSpec::parse(email).is_some())
}

/// A create's explicit `envelope`: `Ok(None)` when omitted or `null`.
/// Each Address is `{ email, parameters }` with `parameters` an object of
/// string-or-null values, or null. A malformed envelope is
/// `invalidProperties` naming `envelope`.
///
/// An Address `email` is a string [`is_envelope_email`] admits.
fn parse_envelope(sub: &Value) -> Result<Option<Envelope>, Value> {
    let envelope = match sub.get("envelope") {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::Object(env)) => env,
        Some(_) => {
            return Err(invalid_property(
                "envelope",
                "envelope must be an object or null",
            ));
        }
    };
    let bad = |why: &str| invalid_property("envelope", why);
    let address = |v: &Value, what: &str| -> Result<EnvelopeAddress, Value> {
        let obj = v
            .as_object()
            .ok_or_else(|| bad(&format!("{what} must be an Address object")))?;
        let email = obj
            .get("email")
            .and_then(Value::as_str)
            .filter(|e| is_envelope_email(e))
            .ok_or_else(|| bad(&format!("{what}.email must be a string")))?;
        let parameters = match obj.get("parameters") {
            None | Some(Value::Null) => None,
            Some(Value::Object(params)) => Some(
                params
                    .iter()
                    .map(|(k, v)| match v {
                        Value::Null => Ok((k.clone(), None)),
                        Value::String(s) => Ok((k.clone(), Some(s.clone()))),
                        _ => Err(bad(&format!(
                            "{what}.parameters values must be strings or null"
                        ))),
                    })
                    .collect::<Result<BTreeMap<_, _>, _>>()?,
            ),
            Some(_) => return Err(bad(&format!("{what}.parameters must be an object or null"))),
        };
        Ok(EnvelopeAddress {
            email: email.to_string(),
            parameters,
        })
    };
    let mail_from = address(
        envelope.get("mailFrom").unwrap_or(&Value::Null),
        "envelope.mailFrom",
    )?;
    let rcpt_to = envelope
        .get("rcptTo")
        .and_then(Value::as_array)
        .ok_or_else(|| bad("envelope.rcptTo must be an Address array"))?
        .iter()
        .map(|v| address(v, "envelope.rcptTo"))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Some(Envelope { mail_from, rcpt_to }))
}

/// RFC 8621 section 7.5 / 9.6 sender checks for a submission whose
/// identity's address is `identity`: every From mailbox of the message
/// must be one the identity may send as (`forbiddenFrom`; a message with
/// no From mailbox has nothing it may send as), and an explicit envelope
/// MAIL FROM must be too (`forbiddenMailFrom`; the empty reverse-path is
/// allowed). The From is read from the ASSEMBLED header block, every
/// instance and every mailbox, so a raw message is judged by the bytes
/// it will actually send. Coverage is [`identity_permits`]: addr-specs
/// compared as mailboxes, so `"alias"@x` is the mailbox `alias@x`. An
/// omitted envelope is not judged here: [`derive_envelope`] falls back to
/// an address the identity permits (and refuses only an invalid derived
/// recipient). The Sender field is not consulted -
/// From names the author, which is what the identity has to cover.
/// Returns the From mailboxes it judged.
fn submission_sender_refusal(
    email: &Email,
    envelope: Option<&Envelope>,
    identity: &str,
) -> Result<Vec<String>, Value> {
    let block = crate::imap::assembled_rfc822_headers(email);
    let from = crate::jmap_headers::field_addresses(&block, "From");
    if from.is_empty() || !from.iter().all(|a| identity_permits(identity, a)) {
        return Err(set_error(
            "forbiddenFrom",
            &format!(
                "the message From {from:?} is not permitted for the identity address {identity:?}"
            ),
        ));
    }
    if let Some(envelope) = envelope {
        let mail_from = &envelope.mail_from.email;
        if !mail_from.is_empty() && !identity_permits(identity, mail_from) {
            return Err(set_error(
                "forbiddenMailFrom",
                &format!(
                    "envelope mailFrom {mail_from:?} is not permitted for the identity address {identity:?}"
                ),
            ));
        }
    }
    Ok(from)
}

/// Resolve an `EmailSubmission` create's target email id: an explicit
/// `emailId`, else the RFC 8620 section 3.7 back-reference `#emailId`
/// (`{ resultOf, name, path }`) evaluated as a JSON pointer against the
/// referenced earlier response in this envelope.
fn resolve_submission_email_id(sub: &Value, prior: &[(String, Value)]) -> Option<String> {
    if let Some(id) = sub.get("emailId").and_then(Value::as_str) {
        return Some(id.to_string());
    }
    let reference = sub.get("#emailId")?;
    let result_of = reference.get("resultOf").and_then(Value::as_str)?;
    let path = reference.get("path").and_then(Value::as_str)?;
    let result = prior
        .iter()
        .find(|(call_id, _)| call_id == result_of)
        .map(|(_, value)| value)?;
    result
        .pointer(path)
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// What the implicit `Email/set` does to one email: the patches aimed at
/// it as `(onSuccess key, patch)`, and whether any operation destroys it.
type EmailOp<'a> = (Vec<(&'a str, &'a Value)>, bool);

/// RFC 8621 section 7.5: `onSuccessUpdateEmail` / `onSuccessDestroyEmail`
/// are an implicit `Email/set`, returned right after the submission
/// response under the same callId, with the Email state pair. `None`
/// when the call asked for neither.
fn implicit_email_set(
    fixture: &mut Fixture,
    account_id: &str,
    created: &mut CreatedIds,
    targets: &BTreeMap<String, String>,
    on_success_update: &Map<String, Value>,
    on_success_destroy: &[String],
    args: &Value,
) -> Option<Value> {
    let wants = ["onSuccessUpdateEmail", "onSuccessDestroyEmail"]
        .iter()
        .any(|k| args.get(*k).is_some_and(|v| !v.is_null()));
    if !wants {
        return None;
    }
    // A key that names no successful operation of this call can never
    // fire. A real server ignores it silently; flag it so a typo'd
    // fixture or client key does not pass green with nothing moved.
    for key in on_success_update
        .keys()
        .chain(on_success_destroy.iter())
        .filter(|k| !targets.contains_key(*k))
    {
        eprintln!(
            "saehrimnir: EmailSubmission/set onSuccess key {key:?} names no \
             successful submission operation in this call; ignored"
        );
    }
    // One Email operation per target email, however many successful
    // submission operations name it: every patch aimed at it (in key
    // order), and whether any asks for its destruction. A destroy wins
    // (the email is gone, so a patch to it means nothing), and each email
    // gets exactly one outcome in the response.
    let mut ops: BTreeMap<&str, EmailOp<'_>> = BTreeMap::new();
    for (key, patch) in on_success_update {
        if let Some(email_id) = targets.get(key) {
            ops.entry(email_id.as_str())
                .or_default()
                .0
                .push((key.as_str(), patch));
        }
    }
    for key in on_success_destroy {
        if let Some(email_id) = targets.get(key) {
            ops.entry(email_id.as_str()).or_default().1 = true;
        }
    }
    let mut updated = Map::new();
    let mut not_updated = Map::new();
    let mut destroyed: Vec<String> = Vec::new();
    let mut not_destroyed = Map::new();
    let old_state = fixture.state_for(account_id).to_string();
    fixture.mutate(|fix| {
        let mut diff = MutationDiff::default();
        for (email_id, (patches, destroy)) in &ops {
            let email_id = (*email_id).to_string();
            // Scoped like a regular `Email/set`: the request account's
            // JMAP-visible email, never another account's record that
            // happens to carry the same id.
            let Some(idx) = fix
                .emails
                .iter()
                .position(|e| e.id == email_id && e.account_id == account_id && e.jmap_visible())
            else {
                let err = set_error("notFound", "no such email");
                if *destroy {
                    not_destroyed.insert(email_id, err);
                } else {
                    not_updated.insert(email_id, err);
                }
                continue;
            };
            if *destroy {
                let mailboxes = fix.emails[idx].mailbox_ids.clone();
                let owner = fix.emails[idx].account_id.clone();
                let retired = fix.emails.remove(idx);
                fix.observe_email_retirement(retired, &mut diff);
                for mb in &mailboxes {
                    fix.retire_uid(mb, &email_id);
                }
                diff.email_destroyed.push(email_id.clone());
                diff.email_destroyed_accounts.push(owner);
                destroyed.push(email_id);
                continue;
            }
            let old_mailboxes = fix.emails[idx].mailbox_ids.clone();
            let mut clone = fix.emails[idx].clone();
            let outcome = patches.iter().try_for_each(|(key, patch)| {
                if patch_sets_deleted_keyword(patch) {
                    return Err(deleted_keyword_refusal());
                }
                apply_email_patch(fix, SetScope::new(account_id, created), &mut clone, patch)
                    .inspect_err(|err| {
                        eprintln!(
                            "saehrimnir: EmailSubmission/set onSuccessUpdateEmail \
                             {key:?} rejected for email {email_id:?}: {err}"
                        );
                    })
            });
            match outcome {
                Ok(()) => {
                    let new_mailboxes = clone.mailbox_ids.clone();
                    fix.emails[idx] = clone;
                    fix.sync_mailbox_uids(&email_id, &old_mailboxes, &new_mailboxes);
                    diff.email_updated.push(email_id.clone());
                    updated.insert(email_id, Value::Null);
                }
                // The submission itself succeeded; only the implicit
                // Email/set failed, so the rejection rides that
                // response's `notUpdated`, not `notCreated`. Nothing of
                // the email's patches is applied.
                Err(err) => {
                    not_updated.insert(email_id, err);
                }
            }
        }
        diff
    });
    let new_state = fixture.state_for(account_id).to_string();
    Some(set_response(
        account_id,
        &old_state,
        &new_state,
        Map::new(),
        Map::new(),
        updated,
        not_updated,
        destroyed,
        not_destroyed,
    ))
}
