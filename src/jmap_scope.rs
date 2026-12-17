//! The account scope and creation-id map every JMAP `/set`-class method
//! resolves its ids through.
//!
//! RFC 8620 §5.3 scopes every id in a `/set` call to the request's
//! `accountId`: a record or a referenced container in another account is
//! as unknown as a missing one. RFC 8620 §3.3 / §5.3 add creation ids: a
//! `#<creationId>` in any Id position names the record a create earlier in
//! the same API request produced, through ONE request-wide, untyped map
//! seeded from the request's `createdIds` and grown by every successful
//! create of every method.
//!
//! The rule is implemented once per container kind here - resolve the
//! reference, then require the record to exist AND belong to the scope's
//! account - and every create, update patch and destroy reaches its
//! containers through it, so the paths cannot drift apart. (`ContactCard`
//! was fixed alone first, and Email / Mailbox / CalendarEvent kept the
//! cross-account lookups it had shed; one shared rule is what prevents a
//! repeat.)

use std::collections::BTreeMap;

use serde_json::Value;

use crate::fixture::Fixture;
use crate::jmap::{PatchEntry, invalid_patch, invalid_property};

/// The request-wide creation-id map (RFC 8620 §3.3): creation id (without
/// the `#`) to the server id the create minted. A reused creation id maps
/// to the most recent SUCCESSFUL create, so a failed create leaves any
/// earlier mapping in place.
#[derive(Debug, Default, Clone)]
pub struct CreatedIds(BTreeMap<String, String>);

impl CreatedIds {
    #[must_use]
    pub fn new(seed: BTreeMap<String, String>) -> Self {
        Self(seed)
    }

    pub fn insert(&mut self, creation_id: &str, server_id: &str) {
        self.0
            .insert(creation_id.to_string(), server_id.to_string());
    }

    /// Resolve one Id position: a `#<creationId>` maps through the table
    /// (`None` when nothing by that name was created), anything else is a
    /// literal server id and passes through.
    #[must_use]
    pub fn resolve(&self, raw: &str) -> Option<String> {
        match raw.strip_prefix('#') {
            Some(creation_id) => self.0.get(creation_id).cloned(),
            None => Some(raw.to_string()),
        }
    }

    #[must_use]
    pub fn into_map(self) -> BTreeMap<String, String> {
        self.0
    }
}

/// One `/set` call's view: the account every id is scoped to, and the
/// creation ids visible to it.
#[derive(Debug, Clone, Copy)]
pub struct SetScope<'a> {
    pub account_id: &'a str,
    pub created: &'a CreatedIds,
}

impl<'a> SetScope<'a> {
    #[must_use]
    pub fn new(account_id: &'a str, created: &'a CreatedIds) -> Self {
        Self {
            account_id,
            created,
        }
    }

    /// Resolve an Id-valued property; an unknown creation id is an
    /// `invalidProperties` naming `prop`.
    pub fn resolve(&self, raw: &str, prop: &str) -> Result<String, Value> {
        self.created.resolve(raw).ok_or_else(|| {
            invalid_property(
                prop,
                &format!("{raw:?} names no record created in this request"),
            )
        })
    }

    /// Resolve the id a record is ADDRESSED by (an `update` key or a
    /// `destroy` entry). `None` reads as `notFound`, the same answer an
    /// unknown literal id gets.
    #[must_use]
    pub fn record_id(&self, raw: &str) -> Option<String> {
        self.created.resolve(raw)
    }

    /// A mailbox a record is placed in or parented under: resolve, then
    /// require it to exist in the scope's account.
    pub fn mailbox(&self, fix: &Fixture, raw: &str, prop: &str) -> Result<String, Value> {
        let id = self.resolve(raw, prop)?;
        self.owned(
            fix.mailboxes.iter().map(|m| (&m.id, &m.account_id)),
            &id,
            prop,
            "mailbox",
        )?;
        Ok(id)
    }

    /// A calendar an event is placed in; same rule as [`Self::mailbox`].
    pub fn calendar(&self, fix: &Fixture, raw: &str, prop: &str) -> Result<String, Value> {
        let id = self.resolve(raw, prop)?;
        self.owned(
            fix.calendars.iter().map(|c| (&c.id, &c.account_id)),
            &id,
            prop,
            "calendar",
        )?;
        Ok(id)
    }

    /// An address book (fixture contact folder) a card is placed in; same
    /// rule as [`Self::mailbox`].
    pub fn address_book(&self, fix: &Fixture, raw: &str, prop: &str) -> Result<String, Value> {
        let id = self.resolve(raw, prop)?;
        self.owned(
            fix.contact_folders.iter().map(|f| (&f.id, &f.account_id)),
            &id,
            prop,
            "addressBook",
        )?;
        Ok(id)
    }

    /// The one member of a whole `Id[Boolean]` container map
    /// (`calendarIds`, `addressBookIds`) for a record kind the fixture
    /// places in exactly one container. Every `true` key counts - a
    /// second one is refused, never silently dropped behind the first -
    /// and a value that is not a boolean is malformed. Returns the RAW
    /// key; resolve it with [`Self::calendar`] / [`Self::address_book`].
    pub fn single_member(map: Option<&Value>, prop: &str) -> Result<String, Value> {
        let map = map
            .and_then(Value::as_object)
            .ok_or_else(|| invalid_property(prop, &format!("{prop} must be an object")))?;
        let mut members = Vec::new();
        for (key, value) in map {
            match value.as_bool() {
                Some(true) => members.push(key.clone()),
                Some(false) => {}
                None => {
                    return Err(invalid_property(
                        prop,
                        &format!("{prop}/{key} must be true or false"),
                    ));
                }
            }
        }
        match <[String; 1]>::try_from(members) {
            Ok([only]) => Ok(only),
            Err(members) => Err(invalid_property(
                prop,
                &format!(
                    "{prop} must name exactly one container (the mock models one), got {members:?}"
                ),
            )),
        }
    }

    /// Fold an update patch's container-membership entries (`prop` is
    /// `calendarIds` or `addressBookIds`, an `Id[Boolean]` set) over the
    /// record's `current` container, for a record kind the fixture places
    /// in exactly one container. Both spellings count: the whole map
    /// (judged by [`Self::single_member`]) and member paths
    /// (`<prop>/<id>: true` adds, `null` / `false` removes - the form
    /// the client's move sends). Returns `None` when the patch does not
    /// touch `prop`, else the one container the set ends at, already
    /// creation-resolved; check it with [`Self::calendar`] /
    /// [`Self::address_book`]. A set that ends empty or with more than
    /// one member is refused rather than half-applied. RFC 8620 §5.3
    /// forbids `prop` alongside `prop/<id>` in one patch, and
    /// `parse_patch` has already refused that, so the two never mix.
    pub(crate) fn fold_single_membership(
        &self,
        current: &str,
        entries: &[PatchEntry<'_>],
        prop: &str,
    ) -> Result<Option<String>, Value> {
        let mut members: Vec<String> = vec![current.to_string()];
        let mut touched = false;
        for e in entries.iter().filter(|e| e.path[0] == prop) {
            touched = true;
            match e.path.len() {
                1 => {
                    let only = Self::single_member(Some(e.value), prop)?;
                    members = vec![self.resolve(&only, prop)?];
                }
                2 => {
                    let raw = &e.path[1];
                    if e.value.is_null() || e.value.as_bool() == Some(false) {
                        if let Some(id) = self.record_id(raw) {
                            members.retain(|m| m != &id);
                        }
                    } else if e.value.as_bool() == Some(true) {
                        let id = self.resolve(raw, prop)?;
                        if !members.contains(&id) {
                            members.push(id);
                        }
                    } else {
                        return Err(invalid_property(
                            prop,
                            &format!("{} expects true, false, or null", e.raw),
                        ));
                    }
                }
                _ => {
                    return Err(invalid_patch(&format!(
                        "patch path {:?} indexes into a {prop} boolean",
                        e.raw
                    )));
                }
            }
        }
        if !touched {
            return Ok(None);
        }
        match <[String; 1]>::try_from(members) {
            Ok([only]) => Ok(Some(only)),
            Err(members) => Err(invalid_property(
                prop,
                &format!(
                    "record must end in exactly one container (the mock models one), got {members:?}"
                ),
            )),
        }
    }

    fn owned<'f>(
        &self,
        records: impl Iterator<Item = (&'f String, &'f String)>,
        id: &str,
        prop: &str,
        kind: &str,
    ) -> Result<(), Value> {
        // RFC 8620 makes ids unique only within an account. The fixture
        // loader keeps them globally unique today, but this lookup does
        // not lean on that: it looks for an owned match rather than
        // judging the first record that carries the id.
        let mut seen_foreign: Option<&String> = None;
        for (rid, account) in records {
            if rid == id {
                if account == self.account_id {
                    return Ok(());
                }
                seen_foreign = Some(account);
            }
        }
        Err(match seen_foreign {
            Some(account) => invalid_property(
                prop,
                &format!(
                    "{kind} {id:?} belongs to account {account:?} but request accountId is {:?}",
                    self.account_id
                ),
            ),
            None => invalid_property(prop, &format!("unknown {kind} {id:?}")),
        })
    }
}

/// Ids of every mailbox that sits on a `parentId` cycle in `mailboxes`.
/// Empty for a forest. Iteration is over the slice in order and the result
/// is a sorted set, so the verdict is deterministic.
#[must_use]
pub fn mailbox_parent_cycles(
    mailboxes: &[crate::fixture::Mailbox],
) -> std::collections::BTreeSet<String> {
    let parent: BTreeMap<&str, &str> = mailboxes
        .iter()
        .filter_map(|m| m.parent_id.as_deref().map(|p| (m.id.as_str(), p)))
        .collect();
    let mut on_cycle = std::collections::BTreeSet::new();
    for m in mailboxes {
        // Walk up at most N steps; a walk that returns to its start
        // places the start on a cycle.
        let mut cur = m.id.as_str();
        for _ in 0..mailboxes.len() {
            let Some(&p) = parent.get(cur) else { break };
            if p == m.id {
                on_cycle.insert(m.id.clone());
                break;
            }
            cur = p;
        }
    }
    on_cycle
}
