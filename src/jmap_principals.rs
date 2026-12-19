//! JMAP principals surface (RFC 9670).
//!
//! Bifrost's shared-mailbox listing uses the session principals capability
//! to enable owner-email resolution. An account's owner `principalId`
//! selects `Principal/get`, addressed to the session's
//! `accountIdForPrincipal`. A completed lookup without an email can fall
//! back to a mailbox address parsed from the account name. A failed lookup
//! leaves the owner email unset.
//!
//! The mock emits the complete Get response: `accountId`, `state`,
//! `list`, and `notFound`. Each principal has `id`, `type`, `name`,
//! and `email`.
//!
//!
//! Principal ids are derived from the account id
//! ([`principal_id_for`]), so the mapping is total, deterministic, and
//! reversible without any fixture-side authoring.
//!
//! Each fixture `Account` projects as its own owner principal
//! (`principal-<account_id>`, `type: "individual"`, `email` = the account
//! `name`), which is what lets a client resolve a shared / foreign
//! mailbox's owner address: the request is issued against the caller's
//! account and may ask for a foreign account's principal. The session
//! advertises `urn:ietf:params:jmap:principals` unconditionally and every
//! account `urn:ietf:params:jmap:principals:owner` (see `routes.rs`).
//!
//! `Principal/set`, `/changes`, `/query`, and the `ShareNotification`
//! family return `unknownMethod`.

use serde_json::{Map, Value, json};

use crate::fixture::{Account, Fixture};

/// Prefix that turns an account id into its owner principal id.
const PRINCIPAL_ID_PREFIX: &str = "principal-";

/// The owner principal id for an account.
pub fn principal_id_for(account_id: &str) -> String {
    format!("{PRINCIPAL_ID_PREFIX}{account_id}")
}

/// Inverse of [`principal_id_for`]. `None` when the id was not minted
/// by this mock.
fn account_id_for_principal(principal_id: &str) -> Option<&str> {
    principal_id.strip_prefix(PRINCIPAL_ID_PREFIX)
}

/// `Principal/get` (RFC 9670 §2.1).
///
/// The request account supplies the Get state. The principal ids can
/// name any fixture account so a caller can read a foreign mailbox's
/// owner principal. An unknown request account is `accountNotFound`.
pub fn principal_get(fixture: &Fixture, args: &Value) -> Result<Value, Value> {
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
            let all = fixture
                .accounts
                .iter()
                .map(serialize_principal)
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
                match account_id_for_principal(id).and_then(|a| fixture.account(a)) {
                    Some(a) => list.push(serialize_principal(a)),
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
    // RFC 8620 §5.1: `state` is the state of this type's data IN THE
    // REQUESTED ACCOUNT, compared against that account's later
    // `/changes` / StateChange tokens. Reporting the primary's token
    // here would hand a secondary-account caller a token from another
    // account's sequence. The mock has no separate Principal state, so
    // the account's own token is the honest (conservative) answer.
    out.insert(
        "state".to_string(),
        Value::String(fixture.state_for(account_id).to_string()),
    );
    out.insert("list".to_string(), list);
    out.insert("notFound".to_string(), not_found);
    Ok(Value::Object(out))
}

/// One account as its owner principal. `Account::name` is the account's
/// email address by fixture convention (the same field Graph's profile
/// projects as `mail` / `userPrincipalName`), so `name` and `email`
/// coincide - the consumer reads `email`.
fn serialize_principal(a: &Account) -> Value {
    let mut obj = Map::new();
    obj.insert("id".to_string(), Value::String(principal_id_for(&a.id)));
    obj.insert("type".to_string(), Value::String("individual".to_string()));
    obj.insert("name".to_string(), Value::String(a.name.clone()));
    obj.insert("email".to_string(), Value::String(a.name.clone()));
    Value::Object(obj)
}
