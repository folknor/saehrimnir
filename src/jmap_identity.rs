//! JMAP Identity surface (RFC 8621 §6): `Identity/get`,
//! `Identity/changes`, `Identity/set` (update only).
//!
//! Identities are not a JMAP-only table. They project the fixture's
//! sending identities (`Fixture::send_as`, authored as `[[send_as]]`),
//! the same rows Gmail's `settings/sendAs` serves, so a fixture states
//! "this account may send as these addresses" once for every protocol.
//! The loader guarantees every account at least its own-address primary
//! row, so an account always has one concrete identity.
//!
//! bifrost reaches `Identity/get` from settings (`identities_list`, the
//! full listing), before every send (one read of the submission
//! account's identities that precedes any write: by id when the caller
//! named an identity, else the full listing it selects from), and from a
//! scheduled send that names an identity but no From (a by-id get). Every
//! submission it creates names an `identityId`, which
//! `EmailSubmission/set` requires. All of these ride the
//! `urn:ietf:params:jmap:submission` capability the session advertises
//! for every account, and every lookup is scoped to the request's
//! `accountId`: an identity id from another account is `notFound`, never
//! served or mutated.
//!
//! A full listing (`ids` null or absent) over the advertised
//! `maxObjectsInGet` is `requestTooLarge`, never truncated. That check is
//! the dispatcher's (`jmap_limits::check_get_all`, applied after every
//! `/get` handler), not this handler's, so [`identity_get`] itself has
//! none. JMAP has no `Identity/query` to page with, so bifrost reports
//! such an account as unlistable; `fixtures/jmap-many-identities.lua`
//! stages one.
//!
//! What an identity address covers is [`identity_permits`]: addresses
//! are parsed as addr-specs and compared as mailboxes, the domain ASCII
//! case-insensitively and the local part exactly once a quoted-string is
//! unquoted, so an identity `alias@x` covers `"alias"@x`. A BARE `*`
//! local part is a wildcard (RFC 8621 section 6); a quoted `"*"` is the
//! literal mailbox of that name.
//!
//! `Identity/set` updates `name`, `textSignature`, `htmlSignature` and
//! `replyTo`. Rows are fixed at load, so create and destroy are refused
//! per item with `forbidden` (and every identity reports
//! `mayDelete: false`, which is what makes that refusal consistent).
//! A change advances the account state through `Fixture::mutate` with
//! `identity_updated`, which `Identity/changes` walks; a no-op update
//! is confirmed without moving the state.

use serde_json::{Map, Value, json};

use crate::fixture::{Address, Fixture, MutationDiff, SendAs};
use crate::jmap::{invalid_patch, invalid_property, parse_patch, set_error};

/// Every property `Identity/get` can return, in RFC 8621 §6 order.
const PROPERTIES: &[&str] = &[
    "id",
    "name",
    "email",
    "replyTo",
    "bcc",
    "textSignature",
    "htmlSignature",
    "mayDelete",
];

fn require_account<'a>(fixture: &Fixture, args: &'a Value) -> Result<&'a str, Value> {
    let account_id = args
        .get("accountId")
        .and_then(Value::as_str)
        .ok_or_else(|| json!({ "type": "invalidArguments", "description": "missing accountId" }))?;
    if fixture.account(account_id).is_none() {
        return Err(json!({
            "type": "accountNotFound",
            "description": format!("account {account_id:?} not found"),
        }));
    }
    Ok(account_id)
}

fn find<'a>(fixture: &'a Fixture, account_id: &str, id: &str) -> Option<&'a SendAs> {
    fixture
        .send_as
        .iter()
        .find(|s| s.account_id == account_id && s.id == id)
}

/// `Identity/get` (RFC 8620 §5.1 over RFC 8621 §6).
pub fn identity_get(fixture: &Fixture, args: &Value) -> Result<Value, Value> {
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
                    return Err(json!({
                        "type": "invalidArguments",
                        "description": format!("unknown Identity property {p}"),
                    }));
                };
                if !out.contains(name) {
                    out.push(name);
                }
            }
            out
        }
        Some(_) => {
            return Err(json!({
                "type": "invalidArguments",
                "description": "properties must be an array or null",
            }));
        }
    };
    let (list, not_found) = match args.get("ids") {
        None | Some(Value::Null) => (
            fixture
                .send_as_for(account_id)
                .map(|s| serialize(s, &properties))
                .collect::<Vec<_>>(),
            Vec::new(),
        ),
        Some(Value::Array(requested)) => {
            let mut list = Vec::with_capacity(requested.len());
            let mut not_found = Vec::new();
            let mut seen = std::collections::HashSet::new();
            for v in requested {
                let Some(id) = v.as_str() else {
                    return Err(json!({
                        "type": "invalidArguments",
                        "description": "ids must be an array of strings",
                    }));
                };
                // RFC 8620 §5.1: each requested id appears at most once.
                if !seen.insert(id) {
                    continue;
                }
                match find(fixture, account_id, id) {
                    Some(s) => list.push(serialize(s, &properties)),
                    None => not_found.push(Value::String(id.to_string())),
                }
            }
            (list, not_found)
        }
        Some(_) => {
            return Err(json!({
                "type": "invalidArguments",
                "description": "ids must be an array or null",
            }));
        }
    };
    Ok(json!({
        "accountId": account_id,
        "state": fixture.state_for(account_id),
        "list": list,
        "notFound": not_found,
    }))
}

fn serialize(s: &SendAs, properties: &[&str]) -> Value {
    let mut out = Map::new();
    for p in properties {
        let v = match *p {
            "id" => Value::String(s.id.clone()),
            "name" => Value::String(s.display_name.clone().unwrap_or_default()),
            "email" => Value::String(s.send_as_email.clone()),
            "replyTo" => addresses(&s.reply_to),
            // Not modelled: no fixture slot, and `Identity/set` refuses a
            // non-null value rather than dropping it.
            "bcc" => Value::Null,
            "textSignature" => Value::String(s.text_signature.clone().unwrap_or_default()),
            "htmlSignature" => Value::String(s.signature.clone().unwrap_or_default()),
            "mayDelete" => Value::Bool(false),
            _ => continue,
        };
        out.insert((*p).to_string(), v);
    }
    Value::Object(out)
}

fn addresses(list: &[Address]) -> Value {
    if list.is_empty() {
        return Value::Null;
    }
    Value::Array(
        list.iter()
            .map(|a| {
                json!({
                    "name": a.name.clone().map_or(Value::Null, Value::String),
                    "email": a.email,
                })
            })
            .collect(),
    )
}

/// `Identity/set` (RFC 8620 §5.3). Update only; see the module docs.
pub fn identity_set(fixture: &mut Fixture, args: &Value) -> Result<Value, Value> {
    let account_id = require_account(fixture, args)?.to_string();
    // A wrongly-typed top-level argument is `invalidArguments`, never a
    // silently empty set that a client would read as success.
    for (key, ok) in [
        (
            "ifInState",
            args.get("ifInState")
                .is_none_or(|v| v.is_null() || v.is_string()),
        ),
        (
            "create",
            args.get("create")
                .is_none_or(|v| v.is_null() || v.is_object()),
        ),
        (
            "update",
            args.get("update")
                .is_none_or(|v| v.is_null() || v.is_object()),
        ),
        (
            "destroy",
            args.get("destroy").is_none_or(|v| {
                v.is_null() || v.as_array().is_some_and(|a| a.iter().all(Value::is_string))
            }),
        ),
    ] {
        if !ok {
            return Err(json!({
                "type": "invalidArguments",
                "description": format!("{key} has the wrong type"),
            }));
        }
    }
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

    let mut not_created = Map::new();
    if let Some(creates) = args.get("create").and_then(Value::as_object) {
        for client_id in creates.keys() {
            not_created.insert(
                client_id.clone(),
                set_error(
                    "forbidden",
                    "identities are fixed by the fixture's [[send_as]] rows; create is not supported",
                ),
            );
        }
    }
    let mut not_destroyed = Map::new();
    if let Some(destroys) = args.get("destroy").and_then(Value::as_array) {
        for id in destroys.iter().filter_map(Value::as_str) {
            let err = if find(fixture, &account_id, id).is_some() {
                set_error("forbidden", "mayDelete is false for every identity")
            } else {
                set_error("notFound", "no such identity")
            };
            not_destroyed.insert(id.to_string(), err);
        }
    }

    let mut updated_out = Map::new();
    let mut not_updated = Map::new();
    let old_state = fixture.state_for(&account_id).to_string();
    let updates = args
        .get("update")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    fixture.mutate(|fix| {
        let mut diff = MutationDiff::default();
        for (id, patch) in &updates {
            let Some(idx) = fix
                .send_as
                .iter()
                .position(|s| s.account_id == account_id && &s.id == id)
            else {
                not_updated.insert(id.clone(), set_error("notFound", "no such identity"));
                continue;
            };
            let mut next = fix.send_as[idx].clone();
            match apply_patch(&mut next, patch) {
                Ok(()) => {
                    let old = &fix.send_as[idx];
                    let changed = old.display_name != next.display_name
                        || old.reply_to != next.reply_to
                        || old.signature != next.signature
                        || old.text_signature != next.text_signature;
                    if changed {
                        fix.send_as[idx] = next;
                        diff.identity_updated.push(id.clone());
                    }
                    updated_out.insert(id.clone(), Value::Null);
                }
                Err(err) => {
                    not_updated.insert(id.clone(), err);
                }
            }
        }
        diff
    });
    let new_state = fixture.state_for(&account_id).to_string();
    let opt = |m: Map<String, Value>| {
        if m.is_empty() {
            Value::Null
        } else {
            Value::Object(m)
        }
    };
    Ok(json!({
        "accountId": account_id,
        "oldState": old_state,
        "newState": new_state,
        "created": Value::Null,
        "notCreated": opt(not_created),
        "updated": opt(updated_out),
        "notUpdated": opt(not_updated),
        "destroyed": Value::Null,
        "notDestroyed": opt(not_destroyed),
    }))
}

/// Apply one PatchObject to an identity. Only top-level properties are
/// patchable: every Identity property is a scalar or an array, and
/// RFC 8620 §5.3 forbids a pointer into an array, so a deeper path is
/// `invalidPatch`. Server-set properties (`id`, `email`, `mayDelete`)
/// may be echoed unchanged; a changed value is `invalidProperties`.
fn apply_patch(s: &mut SendAs, patch: &Value) -> Result<(), Value> {
    let entries = parse_patch(patch)?;
    for e in &entries {
        if e.path.len() != 1 {
            return Err(invalid_patch(&format!(
                "patch path {:?} reaches inside an Identity property",
                e.raw
            )));
        }
    }
    for e in entries {
        let prop = e.path[0].as_str();
        let v = e.value;
        match prop {
            "name" => s.display_name = non_empty(text(prop, v)?),
            "textSignature" => s.text_signature = non_empty(text(prop, v)?),
            "htmlSignature" => s.signature = non_empty(text(prop, v)?),
            "replyTo" => s.reply_to = parse_addresses(prop, v)?,
            // A valid RFC value the mock has no slot for: refused as a
            // server policy (`forbidden`) rather than dropped, so the
            // client never believes a Bcc was stored.
            "bcc" => {
                if !v.is_null() {
                    return Err(set_error(
                        "forbidden",
                        "this server does not store an identity bcc; only null is accepted",
                    ));
                }
            }
            "id" if v.as_str() == Some(s.id.as_str()) => {}
            "email" if v.as_str() == Some(s.send_as_email.as_str()) => {}
            "mayDelete" if v.as_bool() == Some(false) => {}
            "id" | "email" | "mayDelete" => {
                return Err(invalid_property(prop, &format!("{prop} is immutable")));
            }
            _ => {
                return Err(invalid_property(
                    prop,
                    &format!("{prop:?} is not an Identity property"),
                ));
            }
        }
    }
    Ok(())
}

fn text<'a>(prop: &str, v: &'a Value) -> Result<&'a str, Value> {
    v.as_str()
        .ok_or_else(|| invalid_property(prop, &format!("{prop} must be a string")))
}

/// The fixture stores an empty string as absent, so a JMAP clear and a
/// Gmail field omission are one state.
fn non_empty(s: &str) -> Option<String> {
    (!s.is_empty()).then(|| s.to_string())
}

fn parse_addresses(prop: &str, v: &Value) -> Result<Vec<Address>, Value> {
    let bad = || {
        invalid_property(
            prop,
            &format!("{prop} must be null or an array of {{name, email}} objects"),
        )
    };
    match v {
        Value::Null => Ok(Vec::new()),
        Value::Array(items) => items
            .iter()
            .map(|item| {
                let email = item.get("email").and_then(Value::as_str).ok_or_else(bad)?;
                let name = match item.get("name") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(n)) => Some(n.clone()),
                    Some(_) => return Err(bad()),
                };
                Ok(Address {
                    name,
                    email: email.to_string(),
                })
            })
            .collect(),
        _ => Err(bad()),
    }
}

/// One mailbox address as an addr-spec (RFC 5321 section 4.1.2
/// `Mailbox`): a Dot-string or Quoted-string local part, `@`, and a
/// domain of LDH labels or an address literal. Non-ASCII counts as a
/// letter everywhere (RFC 6531 allows UTF-8 there; U-label validity is
/// not checked), and an address literal is only checked to be bracketed
/// `dcontent`, not to be a valid IP address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AddrSpec<'a> {
    /// The local part as a value: a quoted-string's DQUOTEs and
    /// quoted-pair backslashes removed, so `"alias"` and `alias` are one
    /// local part (RFC 5322 section 3.4.1).
    local: String,
    /// Whether the local part was written as a quoted-string.
    quoted: bool,
    domain: &'a str,
}

impl<'a> AddrSpec<'a> {
    /// Parse a whole string as one addr-spec; `None` when it is not one.
    pub(crate) fn parse(s: &'a str) -> Option<Self> {
        let (local, quoted, rest) = if let Some(body) = s.strip_prefix('"') {
            let mut local = String::new();
            let mut chars = body.char_indices();
            let close = loop {
                match chars.next()? {
                    (i, '"') => break i,
                    (_, '\\') => match chars.next()? {
                        (_, c) if (' '..='~').contains(&c) => local.push(c),
                        _ => return None,
                    },
                    (_, c) if is_qtext(c) => local.push(c),
                    _ => return None,
                }
            };
            (local, true, &body[close + 1..])
        } else {
            // `@` is not atext, so the first one ends a Dot-string.
            let at = s.find('@')?;
            let local = &s[..at];
            if !local
                .split('.')
                .all(|atom| !atom.is_empty() && atom.chars().all(is_atext))
            {
                return None;
            }
            (local.to_string(), false, &s[at..])
        };
        let domain = rest.strip_prefix('@')?;
        (is_ldh_domain(domain) || is_address_literal(domain)).then_some(Self {
            local,
            quoted,
            domain,
        })
    }

    /// Whether two addr-specs name one mailbox: the domain compared
    /// ASCII case-insensitively, the unquoted local part exactly (RFC 5321
    /// section 2.4 leaves local-part case to the receiving host, so a
    /// mock cannot fold it).
    pub(crate) fn same_mailbox(&self, other: &AddrSpec<'_>) -> bool {
        self.local == other.local && self.domain.eq_ignore_ascii_case(other.domain)
    }

    /// A wildcard identity address (RFC 8621 section 6): the BARE local
    /// part `*`. A quoted `"*"` is an ordinary mailbox.
    pub(crate) fn is_wildcard(&self) -> bool {
        !self.quoted && self.local == "*"
    }
}

/// Whether `address` may be sent from by an identity whose address is
/// `identity`: both must be addr-specs at the same domain, and the
/// identity either a wildcard or the same mailbox. A string that is not
/// an addr-spec permits and is permitted nothing.
pub(crate) fn identity_permits(identity: &str, address: &str) -> bool {
    let (Some(identity), Some(address)) = (AddrSpec::parse(identity), AddrSpec::parse(address))
    else {
        return false;
    };
    if identity.is_wildcard() {
        identity.domain.eq_ignore_ascii_case(address.domain)
    } else {
        identity.same_mailbox(&address)
    }
}

/// Whether two address strings name one mailbox: as addr-specs when
/// both parse, else as identical strings.
pub(crate) fn same_mailbox(a: &str, b: &str) -> bool {
    match (AddrSpec::parse(a), AddrSpec::parse(b)) {
        (Some(a), Some(b)) => a.same_mailbox(&b),
        _ => a == b,
    }
}

/// RFC 5322 `atext`, widened to non-ASCII by RFC 6531.
fn is_atext(c: char) -> bool {
    c.is_ascii_alphanumeric() || "!#$%&'*+-/=?^_`{|}~".contains(c) || !c.is_ascii()
}

/// RFC 5321 `qtextSMTP` (printable ASCII but `"` and `\`, plus space),
/// widened to non-ASCII by RFC 6531.
fn is_qtext(c: char) -> bool {
    matches!(c, ' '..='!' | '#'..='[' | ']'..='~') || !c.is_ascii()
}

/// `sub-domain *("." sub-domain)`, each a run of letters, digits and
/// hyphens neither starting nor ending with a hyphen.
fn is_ldh_domain(domain: &str) -> bool {
    domain.split('.').all(|label| {
        !label.is_empty()
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || !c.is_ascii())
    })
}

/// `"[" 1*dcontent "]"`, `dcontent` being printable ASCII but `[`, `\`
/// and `]`.
fn is_address_literal(domain: &str) -> bool {
    domain
        .strip_prefix('[')
        .and_then(|d| d.strip_suffix(']'))
        .is_some_and(|d| !d.is_empty() && d.chars().all(|c| matches!(c, '!'..='Z' | '^'..='~')))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_wildcards_match_any_local_part_at_their_domain() {
        assert!(identity_permits("*@Example.com", "anyone@example.COM"));
        assert!(identity_permits("me@example.com", "me@EXAMPLE.com"));
        assert!(!identity_permits("me@example.com", "Me@example.com"));
        assert!(!identity_permits("*@example.com", "me@sub.example.com"));
        assert!(!identity_permits("me@example.com", "not-an-address"));
        // A wildcard covers only addresses, not any string at its domain.
        assert!(!identity_permits("*@example.com", "@example.com"));
        assert!(!identity_permits("*@example.com", "a..b@example.com"));
    }

    #[test]
    fn quoted_local_parts_compare_unquoted() {
        assert!(identity_permits("alias@x.example", "\"alias\"@x.example"));
        assert!(identity_permits("\"alias\"@x.example", "alias@X.example"));
        assert!(identity_permits("\"a b\"@x.example", "\"a\\ b\"@x.example"));
        assert!(identity_permits(
            "\"a\\\"b\"@x.example",
            "\"a\\\"b\"@x.example"
        ));
        assert!(!identity_permits("alias@x.example", "\"Alias\"@x.example"));
        // An `@` inside a quoted local part is not the domain separator.
        assert!(identity_permits("\"a@b\"@x.example", "\"a@b\"@x.example"));
        assert!(!identity_permits("b@x.example", "\"a@b\"@x.example"));
        // A quoted star is a literal mailbox, not a wildcard.
        assert!(identity_permits("\"*\"@x.example", "*@x.example"));
        assert!(!identity_permits("\"*\"@x.example", "other@x.example"));
        assert!(identity_permits("*@x.example", "\"*\"@x.example"));
    }

    #[test]
    fn malformed_addresses_are_not_addr_specs() {
        for bad in [
            "", "a", "a@", "@b", "a b@c", ".a@c", "a.@c", "a@b..c", "a@-b", "a@b-", "a@b@c",
            "\"open@c", "\"a\"b@c", "\"a\\", "<a@b>", "a@[]", "a@[x]y",
        ] {
            assert!(AddrSpec::parse(bad).is_none(), "{bad:?}");
        }
        for good in [
            "a@b",
            "first.last@example.com",
            "\"\"@example.com",
            "\"a>b\"@example.com",
            "a@[192.0.2.1]",
            "a@[IPv6:2001:db8::1]",
            "s\u{e9}nder@b\u{fc}cher.example",
        ] {
            assert!(AddrSpec::parse(good).is_some(), "{good:?}");
        }
    }

    #[test]
    fn same_mailbox_falls_back_to_exact_strings() {
        assert!(same_mailbox("Sales@example.com", "Sales@EXAMPLE.com"));
        assert!(!same_mailbox("Sales@example.com", "sales@example.com"));
        assert!(same_mailbox("\"bob\"@x.example", "bob@x.example"));
        assert!(same_mailbox("not an address", "not an address"));
        assert!(!same_mailbox("not an address", "Not an address"));
    }
}
