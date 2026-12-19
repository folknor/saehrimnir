//! JMAP contacts handlers (`urn:ietf:params:jmap:contacts`).
//!
//! RFC 9610 (JMAP for Contacts) over RFC 9553 (JSContact). The shared
//! `Fixture` already carries `ContactFolder` / `Contact` because the
//! Graph and People listeners project them; this module adds the JMAP
//! projection on top:
//!
//! - `AddressBook/get` projects each `ContactFolder` to an AddressBook.
//! - `ContactCard/get` / `ContactCard/query` project each `Contact` to
//!   a JSContact Card.
//! - `ContactCard/changes` is the shared JMAP `/changes` handler over
//!   `Fixture::jmap_changes`, an account-wide walk (JMAP carries no
//!   address-book filter on `/changes`, and the per-account log already
//!   keeps a multi-account fixture's secondary cards out of the
//!   primary's walk).
//! - `ContactCard/set` create / update / destroy mutate the shared
//!   fixture and record the same `contact_*` transitions Graph
//!   `contacts/delta` and the People listener observe, so a JMAP write
//!   surfaces cross-protocol.
//!
//! The client discovers address books with `AddressBook/get`, lists
//! and searches cards with `ContactCard/query` followed by
//! `ContactCard/get`, and writes through `ContactCard/set`.
//! `ContactCard/changes` also exposes the account's contact changes.
//!
//! The session advertises `urn:ietf:params:jmap:contacts` for the
//! account iff it owns a `[[contact_folder]]` (and at top level iff the
//! fixture has any); the client resolves its contacts account from that
//! capability, so a fixture without folders never enters the contacts
//! sync flow. The per-account block (`account_capabilities`) is one
//! address book per card and `mayCreateAddressBook: false`.
//!
//! A `Contact` projects to a JSContact Card: `@type`, `version`, `uid`,
//! `kind`, `id`, `addressBookIds` (the contact's folder), `name.full`,
//! `emails` / `phones` (contexts or label, `pref: 1`), `addresses`,
//! `organizations` with `titles`, `notes`, a photo `media` entry, and the
//! optional `created` / `updated` dates (`ContactCard/query` sorts by
//! those, then ascending id; CardDAV projects the same revision as
//! `REV`). `ContactCard/set` stores or refuses every property it names
//! (`invalidProperties`, never a silent drop). An update reads only the
//! properties it names, interpreting `organizations` and `titles`
//! together, and writes to those lists and `emails` carry a matching
//! stored entry's hidden department or email display name. Every read
//! scopes by `accountId`.
//! `AddressBook/set` and `ContactCard/copy` are `unknownMethod`. See the
//! contacts section of `reference/protocols/jmap.md`.

use jiff::Timestamp;
use serde_json::{Map, Value, json};

use crate::fixture::{
    Contact, ContactAddress, ContactEmail, ContactFolder, ContactOrganization, ContactPhone,
    ContactPhoto, Fixture, MutationDiff, carry_hidden,
};
use crate::jmap::{invalid_property, parse_patch, set_error};
use crate::jmap_filter::Filter;
use crate::jmap_query::{Comparator, QueryKind, QueryWindow, unsupported_sort};
use crate::jmap_scope::{CreatedIds, SINGLE_MEMBERSHIP_LIMIT, SetScope};

pub(crate) fn account_capabilities() -> Value {
    json!({
        "maxAddressBooksPerCard": SINGLE_MEMBERSHIP_LIMIT,
        "mayCreateAddressBook": false,
    })
}

/// RFC 9610 §1.4 (a JMAP `/get`). Projects each fixture
/// `ContactFolder` to an AddressBook. The client reads `id`, `name`,
/// `isDefault`, and `myRights` (the write-capability gate).
pub(crate) fn address_book_get(fixture: &Fixture, args: &Value) -> Result<Value, Value> {
    let account_id = require_account(fixture, args)?;

    let (list, not_found) = match args.get("ids") {
        None | Some(Value::Null) => {
            let all = fixture
                .contact_folders_for(account_id)
                .map(serialize_address_book)
                .collect::<Vec<_>>();
            (Value::Array(all), Value::Array(vec![]))
        }
        Some(Value::Array(requested)) => {
            let mut list = Vec::with_capacity(requested.len());
            let mut not_found = Vec::new();
            for v in requested {
                let Some(id) = v.as_str() else {
                    return Err(invalid_args("ids must be an array of strings"));
                };
                match fixture.contact_folders_for(account_id).find(|f| f.id == id) {
                    Some(f) => list.push(serialize_address_book(f)),
                    None => not_found.push(Value::String(id.to_string())),
                }
            }
            (Value::Array(list), Value::Array(not_found))
        }
        Some(_) => return Err(invalid_args("ids must be an array or null")),
    };

    Ok(get_response(
        account_id,
        fixture.state_for(account_id),
        list,
        not_found,
    ))
}

fn serialize_address_book(f: &ContactFolder) -> Value {
    let mut obj = Map::new();
    obj.insert("id".into(), Value::String(f.id.clone()));
    obj.insert("name".into(), Value::String(f.display_name.clone()));
    obj.insert("description".into(), Value::Null);
    obj.insert("sortOrder".into(), Value::Number(0.into()));
    obj.insert("isDefault".into(), Value::Bool(f.is_default));
    obj.insert("isSubscribed".into(), Value::Bool(true));
    obj.insert("shareWith".into(), Value::Null);
    obj.insert(
        "myRights".into(),
        json!({
            "mayRead": true,
            "mayWrite": true,
            "mayShare": false,
            "mayDelete": false,
        }),
    );
    Value::Object(obj)
}

// ── ContactCard/get ─────────────────────────────────────────────────

/// RFC 9610 §2.3 (a JMAP `/get`). `ids = null` lists every contact in
/// the account; an explicit id array returns matched cards with
/// unknown ids in `notFound`. Reads scope by `accountId` via
/// `contacts_for` so a multi-account fixture's secondary cards don't
/// leak.
pub(crate) fn contact_card_get(fixture: &Fixture, args: &Value) -> Result<Value, Value> {
    let account_id = require_account(fixture, args)?;

    let (list, not_found) = match args.get("ids") {
        None | Some(Value::Null) => {
            let all = fixture
                .contacts_for(account_id)
                .map(serialize_contact_card)
                .collect::<Vec<_>>();
            (Value::Array(all), Value::Array(vec![]))
        }
        Some(Value::Array(requested)) => {
            let mut list = Vec::with_capacity(requested.len());
            let mut not_found = Vec::new();
            for v in requested {
                let Some(id) = v.as_str() else {
                    return Err(invalid_args("ids must be an array of strings"));
                };
                match fixture.contacts_for(account_id).find(|c| c.id == id) {
                    Some(c) => list.push(serialize_contact_card(c)),
                    None => not_found.push(Value::String(id.to_string())),
                }
            }
            (Value::Array(list), Value::Array(not_found))
        }
        Some(_) => return Err(invalid_args("ids must be an array or null")),
    };

    Ok(get_response(
        account_id,
        fixture.state_for(account_id),
        list,
        not_found,
    ))
}

/// Project one fixture `Contact` to a JSContact Card (RFC 9553). The
/// JMAP `id` and JSContact `uid` both use the fixture contact id;
/// `addressBookIds` maps the contact's folder (its JMAP AddressBook)
/// to `true`. Map keys are derived from list position so the wire bytes
/// are deterministic; every reader of a map orders it by
/// [`ordered_entries`], so position survives a round trip.
pub(crate) fn serialize_contact_card(c: &Contact) -> Value {
    Value::Object(card_map(c))
}

/// Phone kinds JSContact spells as a `features` key (RFC 9553 §2.3.3).
/// Any other non-context kind is a free-text `label`.
const PHONE_FEATURES: &[&str] = &[
    "mobile",
    "voice",
    "text",
    "video",
    "main-number",
    "textphone",
    "fax",
    "pager",
];

/// Which entry type a label rule is applied to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Entry {
    Email,
    Phone,
    Address,
}

enum Label<'a> {
    Context(&'a str),
    Feature(&'a str),
    Custom(&'a str),
}

/// Classify the stored label for both wire projection and text search.
fn project_label(label: &str, entry: Entry) -> Label<'_> {
    match label {
        "home" => Label::Context("private"),
        "work" => Label::Context("work"),
        "billing" | "delivery" if entry == Entry::Address => Label::Context(label),
        _ if entry == Entry::Phone && PHONE_FEATURES.contains(&label) => Label::Feature(label),
        _ => Label::Custom(label),
    }
}

fn emit_label(obj: &mut Map<String, Value>, label: Option<&str>, entry: Entry) {
    let Some(label) = label else { return };
    let (key, value) = match project_label(label, entry) {
        Label::Context(context) => ("contexts", json!({ context: true })),
        Label::Feature(feature) => ("features", json!({ feature: true })),
        // The JMAP client reads postal kinds only from contexts and only
        // writes the four standard kinds. A custom kind can still reach
        // it through a fixture, another listener, or a raw JMAP write.
        Label::Custom(label) if entry == Entry::Address => ("contexts", json!({ label: true })),
        Label::Custom(label) => ("label", Value::String(label.to_owned())),
    };
    obj.insert(key.into(), value);
}

fn card_map(c: &Contact) -> Map<String, Value> {
    let mut obj = Map::new();
    obj.insert("@type".into(), Value::String("Card".into()));
    obj.insert("version".into(), Value::String("1.0".into()));
    obj.insert("id".into(), Value::String(c.id.clone()));
    obj.insert("uid".into(), Value::String(c.id.clone()));

    let mut books = Map::new();
    books.insert(c.folder_id.clone(), Value::Bool(true));
    obj.insert("addressBookIds".into(), Value::Object(books));

    obj.insert("kind".into(), Value::String("individual".into()));
    for (key, date) in [("created", c.created_at), ("updated", c.updated_at)] {
        if let Some(date) = date {
            obj.insert(key.into(), Value::String(date.to_string()));
        }
    }

    if let Some(name) = &c.display_name {
        obj.insert("name".into(), json!({ "@type": "Name", "full": name }));
    }

    // `pref: 1` marks the stored primary. RFC 9553 `pref` is a rank, but
    // the model keeps one boolean per entry, so only rank 1 is ever
    // emitted (and only rank 1 is accepted on write).
    if !c.emails.is_empty() {
        let mut emails = Map::new();
        for (i, e) in c.emails.iter().enumerate() {
            let mut o = Map::new();
            o.insert("@type".into(), Value::String("EmailAddress".into()));
            o.insert("address".into(), Value::String(e.address.clone()));
            emit_label(&mut o, e.label.as_deref(), Entry::Email);
            if e.primary {
                o.insert("pref".into(), json!(1));
            }
            emails.insert(format!("e{}", i + 1), Value::Object(o));
        }
        obj.insert("emails".into(), Value::Object(emails));
    }

    if !c.phones.is_empty() {
        let mut phones = Map::new();
        for (i, p) in c.phones.iter().enumerate() {
            let mut o = Map::new();
            o.insert("@type".into(), Value::String("Phone".into()));
            o.insert("number".into(), Value::String(p.number.clone()));
            emit_label(&mut o, p.kind.as_deref(), Entry::Phone);
            if p.primary {
                o.insert("pref".into(), json!(1));
            }
            phones.insert(format!("p{}", i + 1), Value::Object(o));
        }
        obj.insert("phones".into(), Value::Object(phones));
    }

    fill_organization_properties(&mut obj, &c.organizations);

    // `addresses`: street lines as `name` components (one per line),
    // then locality / region / postcode / country; `full` is the stored
    // formatted text (the client reads it as such).
    if !c.addresses.is_empty() {
        let mut addrs = Map::new();
        for (i, a) in c.addresses.iter().enumerate() {
            let mut components = Vec::new();
            if let Some(street) = &a.street {
                for line in street.split('\n') {
                    components.push(json!({
                        "@type": "AddressComponent",
                        "kind": "name",
                        "value": line,
                    }));
                }
            }
            for (kind, value) in [
                ("locality", &a.locality),
                ("region", &a.region),
                ("postcode", &a.postal_code),
                ("country", &a.country),
            ] {
                if let Some(value) = value {
                    components.push(json!({
                        "@type": "AddressComponent",
                        "kind": kind,
                        "value": value,
                    }));
                }
            }
            let mut o = Map::new();
            o.insert("@type".into(), Value::String("Address".into()));
            if !components.is_empty() {
                o.insert("components".into(), Value::Array(components));
                o.insert("isOrdered".into(), Value::Bool(false));
            }
            if let Some(full) = &a.formatted {
                o.insert("full".into(), Value::String(full.clone()));
            }
            emit_label(&mut o, a.label.as_deref(), Entry::Address);
            if a.primary {
                o.insert("pref".into(), json!(1));
            }
            addrs.insert(format!("a{}", i + 1), Value::Object(o));
        }
        obj.insert("addresses".into(), Value::Object(addrs));
    }

    if let Some(notes) = &c.notes {
        obj.insert(
            "notes".into(),
            json!({ "n1": { "@type": "Note", "note": notes } }),
        );
    }

    if let Some(photo) = &c.photo {
        obj.insert(
            "media".into(),
            json!({ "p1": { "@type": "Media", "kind": "photo", "uri": photo.uri() } }),
        );
    }

    obj
}

fn fill_organization_properties(
    card: &mut Map<String, Value>,
    organizations: &[ContactOrganization],
) {
    // `organizations` + `titles`: keys zero-padded so lexical order is
    // list order. A title-only organization is an Organization with an
    // empty name (JSContact titles must point at an organization to be
    // read as one by the client). Department has no JSContact slot.
    if !organizations.is_empty() {
        let mut orgs = Map::new();
        let mut titles = Map::new();
        for (i, org) in organizations.iter().enumerate() {
            let oid = format!("o{:04}", i + 1);
            orgs.insert(
                oid.clone(),
                json!({
                    "@type": "Organization",
                    "name": org.name.clone().unwrap_or_default(),
                }),
            );
            if let Some(title) = &org.title {
                titles.insert(
                    format!("t{:04}", i + 1),
                    json!({
                        "@type": "Title",
                        "kind": "title",
                        "name": title,
                        "organizationId": oid,
                    }),
                );
            }
        }
        card.entry("organizations").or_insert(Value::Object(orgs));
        if !titles.is_empty() {
            card.entry("titles").or_insert(Value::Object(titles));
        }
    }
}

// ── ContactCard/query ───────────────────────────────────────────────

/// RFC 9610 §3.3 (a JMAP `/query`). Same envelope as `Email/query`.
/// Filter by address book, text, or timestamp bounds before sorting and
/// resolving the result window.
pub(crate) fn contact_card_query(fixture: &Fixture, args: &Value) -> Result<Value, Value> {
    let account_id = require_account(fixture, args)?;
    let filter = Filter::parse(args.get("filter"), ContactCondition::parse)?;

    let window = QueryWindow::parse(args, QueryKind::Records)?;
    let calculate_total = window.calculate_total;
    let sort = Comparator::parse_sort(args.get("sort"))?
        .into_iter()
        .map(|key| {
            let date: fn(&Contact) -> Option<Timestamp> = match key.property {
                "created" => |c| c.created_at,
                "updated" => |c| c.updated_at,
                "name/given" | "name/surname" | "name/surname2" => {
                    // People name parts and CardDAV's retained N are
                    // protocol-specific. Neither supplies portable sort keys
                    // for the shared contact's name.
                    return Err(unsupported_sort(
                        "structured name sorting requires shared name components",
                    ));
                }
                property => {
                    return Err(unsupported_sort(&format!(
                        "unsupported contact sort {property:?}"
                    )));
                }
            };
            Ok((date, key.ascending))
        })
        .collect::<Result<Vec<_>, _>>()?;

    let mut matches: Vec<&Contact> = fixture
        .contacts_for(account_id)
        .filter(|c| filter.matches(&|condition| condition.matches(c)))
        .collect();
    matches.sort_by(|a, b| {
        sort.iter()
            .map(|(date, ascending)| {
                let (a, b) = (date(a), date(b));
                a.is_none()
                    .cmp(&b.is_none())
                    .then_with(|| if *ascending { a.cmp(&b) } else { b.cmp(&a) })
            })
            .find(|order| !order.is_eq())
            .unwrap_or_else(|| a.id.cmp(&b.id))
    });

    let total = matches.len();
    let page = window.resolve(&matches, |c| c.id.as_str())?;
    let ids: Vec<Value> = matches[page.range]
        .iter()
        .map(|c| Value::String(c.id.clone()))
        .collect();

    let mut out = Map::new();
    out.insert("accountId".into(), Value::String(account_id.to_string()));
    out.insert(
        "queryState".into(),
        Value::String(fixture.state_for(account_id).to_string()),
    );
    out.insert("canCalculateChanges".into(), Value::Bool(false));
    out.insert("position".into(), Value::Number(page.position.into()));
    out.insert("ids".into(), Value::Array(ids));
    if let Some(served) = page.reduced_limit {
        out.insert("limit".into(), Value::Number(served.into()));
    }
    if calculate_total {
        out.insert("total".into(), Value::Number(total.into()));
    }
    Ok(Value::Object(out))
}

enum ContactCondition {
    InAddressBook(String),
    Text(String),
    CreatedAfter(Timestamp),
    CreatedBefore(Timestamp),
    UpdatedAfter(Timestamp),
    UpdatedBefore(Timestamp),
}

impl ContactCondition {
    fn parse(key: &str, value: &Value) -> Result<Self, Value> {
        let string = || {
            value
                .as_str()
                .ok_or_else(|| invalid_args(&format!("filter.{key} must be a string")))
        };
        match key {
            "inAddressBook" => Ok(Self::InAddressBook(string()?.to_owned())),
            "text" => Ok(Self::Text(string()?.to_lowercase())),
            "createdAfter" => Ok(Self::CreatedAfter(parse_date_bound(key, value)?)),
            "createdBefore" => Ok(Self::CreatedBefore(parse_date_bound(key, value)?)),
            "updatedAfter" => Ok(Self::UpdatedAfter(parse_date_bound(key, value)?)),
            "updatedBefore" => Ok(Self::UpdatedBefore(parse_date_bound(key, value)?)),
            other => Err(json!({
                "type": "unsupportedFilter",
                "description": format!("v0 does not support filter.{other:?}"),
            })),
        }
    }

    fn matches(&self, c: &Contact) -> bool {
        match self {
            Self::InAddressBook(book) => c.folder_id == *book,
            Self::Text(needle) => matches_contact_text(c, needle),
            Self::CreatedAfter(bound) => c.created_at.is_some_and(|date| date >= *bound),
            Self::CreatedBefore(bound) => c.created_at.is_some_and(|date| date < *bound),
            Self::UpdatedAfter(bound) => c.updated_at.is_some_and(|date| date >= *bound),
            Self::UpdatedBefore(bound) => c.updated_at.is_some_and(|date| date < *bound),
        }
    }
}

/// Search the displayed card content, including custom labels. Walk the
/// stored fields directly so filtering never serializes or encodes a photo.
fn matches_contact_text(contact: &Contact, needle: &str) -> bool {
    let matches = |text: &str| text.to_lowercase().contains(needle);
    let label_matches = |label: Option<&str>, entry| {
        label.is_some_and(
            |label| matches!(project_label(label, entry), Label::Custom(text) if matches(text)),
        )
    };
    contact.display_name.as_deref().is_some_and(matches)
        || contact.notes.as_deref().is_some_and(matches)
        || contact.emails.iter().any(|email| {
            matches(&email.address) || label_matches(email.label.as_deref(), Entry::Email)
        })
        || contact.phones.iter().any(|phone| {
            matches(&phone.number) || label_matches(phone.kind.as_deref(), Entry::Phone)
        })
        || contact.organizations.iter().any(|org| {
            org.name.as_deref().is_some_and(matches) || org.title.as_deref().is_some_and(matches)
        })
        || contact.addresses.iter().any(|address| {
            address.formatted.as_deref().is_some_and(matches)
                || address
                    .street
                    .as_deref()
                    .is_some_and(|street| street.split('\n').any(matches))
                || [
                    &address.locality,
                    &address.region,
                    &address.postal_code,
                    &address.country,
                ]
                .into_iter()
                .flatten()
                .any(|part| matches(part))
                || label_matches(address.label.as_deref(), Entry::Address)
        })
}

fn parse_date_bound(key: &str, value: &Value) -> Result<Timestamp, Value> {
    let date = value
        .as_str()
        .ok_or_else(|| invalid_args(&format!("filter.{key} must be a UTCDate string")))?;
    crate::timeutil::parse_utc_date(date)
        .map_err(|err| invalid_args(&format!("filter.{key}: {err}")))
}

// `ContactCard/changes` (RFC 9610 section 2.5) is served by the shared
// JMAP `/changes` handler in `jmap.rs`.

// ── ContactCard/set ─────────────────────────────────────────────────

/// RFC 9610 §2.6. v0 accepts the create / update / destroy maps
/// the client's write-back drives. Mutations apply in-place, bump
/// `state`, and record `contact_*` transitions visible to the next
/// `ContactCard/changes` (and Graph `contacts/delta`). Every property a
/// create or update names is stored or refused (`invalidProperties`),
/// never dropped; see [`apply_card_fields`].
pub(crate) fn contact_card_set(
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
    let destroys = crate::jmap::destroy_ids(args)?;

    let mut created_out = Map::new();
    let mut not_created = Map::new();
    let mut updated_out = Map::new();
    let mut not_updated = Map::new();
    let mut destroyed_out: Vec<String> = Vec::new();
    let mut not_destroyed = Map::new();

    let old_state = fixture.state_for(&account_id).to_string();
    fixture.mutate(|fix| {
        let mut diff = MutationDiff::default();

        for (client_id, body) in &creates {
            match build_contact_from_create(fix, SetScope::new(&account_id, created), body) {
                Ok((server_id, contact)) => {
                    fix.contacts.push(contact);
                    diff.contact_created.push(server_id.clone());
                    created.insert(client_id, &server_id);
                    created_out.insert(
                        client_id.clone(),
                        json!({ "id": server_id, "uid": server_id }),
                    );
                }
                Err(err) => {
                    not_created.insert(client_id.clone(), err);
                }
            }
        }

        // RFC 8620 §5.3: ids are scoped to the request's account, so a
        // card that lives in another account is `notFound` here, exactly
        // as it is to `ContactCard/get`.
        let scope = SetScope::new(&account_id, created);
        let locate = |fix: &Fixture, raw: &str| {
            scope.record_id(raw).and_then(|id| {
                fix.contacts
                    .iter()
                    .position(|c| c.id == id && c.account_id == account_id)
                    .map(|idx| (id, idx))
            })
        };
        for (raw_id, patch) in &updates {
            let Some((id, idx)) = locate(fix, raw_id) else {
                not_updated.insert(raw_id.clone(), set_error("notFound", "no such contact"));
                continue;
            };
            match apply_contact_patch(fix, scope, &fix.contacts[idx], patch) {
                Ok(next) => {
                    // A folder move needs nothing extra: the change log
                    // derives where the contact sat at both ends.
                    let server_cleared_revision = fix.contacts[idx].updated_at.is_some()
                        && next.updated_at.is_none()
                        && !patch.get("updated").is_some_and(Value::is_null);
                    fix.contacts[idx] = next;
                    diff.contact_updated.push(id.clone());
                    updated_out.insert(
                        id,
                        if server_cleared_revision {
                            json!({"updated": null})
                        } else {
                            Value::Null
                        },
                    );
                }
                Err(err) => {
                    not_updated.insert(id, err);
                }
            }
        }

        for raw_id in &destroys {
            let Some((id, idx)) = locate(fix, raw_id) else {
                not_destroyed.insert(raw_id.clone(), set_error("notFound", "no such contact"));
                continue;
            };
            let parent = fix.contacts[idx].folder_id.clone();
            fix.contacts.remove(idx);
            diff.contact_destroyed.push(id.clone());
            diff.contact_destroyed_parents.push(parent);
            destroyed_out.push(id.clone());
        }

        diff
    });
    let new_state = fixture.state_for(&account_id).to_string();

    Ok(json!({
        "accountId": account_id,
        "oldState": old_state,
        "newState": new_state,
        "created": if created_out.is_empty() { Value::Null } else { Value::Object(created_out) },
        "notCreated": if not_created.is_empty() { Value::Null } else { Value::Object(not_created) },
        "updated": if updated_out.is_empty() { Value::Null } else { Value::Object(updated_out) },
        "notUpdated": if not_updated.is_empty() { Value::Null } else { Value::Object(not_updated) },
        "destroyed": if destroyed_out.is_empty() { Value::Null } else { Value::Array(destroyed_out.into_iter().map(Value::String).collect()) },
        "notDestroyed": if not_destroyed.is_empty() { Value::Null } else { Value::Object(not_destroyed) },
    }))
}

fn build_contact_from_create(
    fix: &mut Fixture,
    scope: SetScope<'_>,
    body: &Value,
) -> Result<(String, Contact), Value> {
    let obj = body
        .as_object()
        .ok_or_else(|| set_error("invalidProperties", "create body must be an object"))?;

    // The address book must exist AND belong to the request's account
    // (`SetScope::address_book`, the rule create and update share).
    if obj.get("addressBookIds").is_none() {
        return Err(invalid_property("addressBookIds", "missing addressBookIds"));
    }
    let raw_folder = SetScope::single_member(obj.get("addressBookIds"), "addressBookIds")?;
    let folder_id = scope.address_book(fix, &raw_folder, "addressBookIds")?;
    let mut contact = Contact {
        id: String::new(),
        account_id: scope.account_id.to_string(),
        folder_id,
        created_at: None,
        updated_at: None,
        display_name: None,
        name_parts: None,
        emails: Vec::new(),
        phones: Vec::new(),
        organizations: Vec::new(),
        addresses: Vec::new(),
        notes: None,
        photo: None,
        groups: Vec::new(),
        malformed_vcard: false,
        vcard: crate::fixture::VCardResidue::default(),
    };
    apply_card_fields(obj, None, &mut contact)?;
    contact.created_at = parse_card_date(obj.get("created"), "created")?;
    contact.updated_at = parse_card_date(obj.get("updated"), "updated")?;
    check_preferences(&contact)?;
    // Minted only once the card is known good, so a refused create never
    // burns an id.
    let server_id = fix.mint_contact_id();
    contact.id = server_id.clone();
    Ok((server_id, contact))
}

/// Start from the stored contact. Omitted properties can have no JMAP
/// representation or an ambiguous one, so only named properties go
/// through the write codec. Organizations and titles share one stored
/// list, so a patch of one half takes the other from the read projection.
fn apply_contact_patch(
    fix: &Fixture,
    scope: SetScope<'_>,
    contact: &Contact,
    patch: &Value,
) -> Result<Contact, Value> {
    let entries = parse_patch(patch)?;
    // The client moves a card by replacing the whole `addressBookIds`
    // map with its destination. Member paths are also accepted. Either
    // patch shape must leave exactly one book in the fixture model.
    let folder = scope
        .fold_single_membership(&contact.folder_id, &entries, "addressBookIds")?
        .map(|id| scope.address_book(fix, &id, "addressBookIds"))
        .transpose()?;
    let mut card = Map::new();
    for e in &entries {
        let head = e.path[0].as_str();
        if head == "addressBookIds" {
            continue;
        }
        if e.path.len() > 1 {
            // A pointer below a map would need the mock to keep the map
            // keys it derives from position, so it is refused rather
            // than silently dropped.
            return Err(invalid_property(
                head,
                &format!(
                    "mock does not apply sub-property patch {:?}; send the whole {head} value",
                    e.raw
                ),
            ));
        }
        card.insert(head.to_string(), e.value.clone());
    }
    if card.contains_key("organizations") != card.contains_key("titles") {
        fill_organization_properties(&mut card, &contact.organizations);
    }
    let mut next = contact.clone();
    apply_card_fields(&card, Some(contact), &mut next)?;
    if let Some(folder) = folder {
        next.folder_id = folder;
    }
    if let Some(created) = card.get("created") {
        next.created_at = parse_card_date(Some(created), "created")?;
    }
    let revised = card
        .get("updated")
        .map(|v| parse_card_date(Some(v), "updated"))
        .transpose()?;
    next.settle_revision(contact, revised);
    check_preferences(&next)?;
    Ok(next)
}

fn parse_card_date(value: Option<&Value>, key: &str) -> Result<Option<jiff::Timestamp>, Value> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(date)) => crate::timeutil::parse_utc_date(date)
            .map(Some)
            .map_err(|err| invalid_property(key, &err)),
        Some(_) => Err(invalid_property(key, "expected a UTCDateTime or null")),
    }
}

/// The final contact must hold at most one primary per list.
fn check_preferences(c: &Contact) -> Result<(), Value> {
    c.check_preferences().map_err(|msg| {
        let prop = msg.split_once(':').map_or("emails", |(p, _)| p);
        invalid_property(prop, &msg)
    })
}

/// Top-level Card properties the mock stores or checks. Anything else
/// (nicknames, onlineServices, anniversaries, ...) has no slot in the
/// model and is refused, never accepted and dropped.
const CARD_PROPS: &[&str] = &[
    "@type",
    "version",
    "id",
    "uid",
    "kind",
    "addressBookIds",
    "created",
    "updated",
    "name",
    "emails",
    "phones",
    "organizations",
    "titles",
    "addresses",
    "notes",
    "media",
];

/// Apply the supplied JSContact properties to an empty contact on
/// create, or to a copy of the stored contact on update. On update,
/// `stored` supplies the hidden parts of any replaced list and the
/// only acceptable `id` / `uid`.
fn apply_card_fields(
    card: &Map<String, Value>,
    stored: Option<&Contact>,
    next: &mut Contact,
) -> Result<(), Value> {
    let id = stored.map(|c| c.id.as_str());
    for key in card.keys() {
        if !CARD_PROPS.contains(&key.as_str()) {
            return Err(invalid_property(
                key,
                &format!("the mock contact has no slot for {key:?}"),
            ));
        }
    }
    expect_str(card, "@type", "Card")?;
    expect_str(card, "version", "1.0")?;
    expect_str(card, "kind", "individual")?;
    for key in ["id", "uid"] {
        match (card.get(key), id) {
            (None | Some(Value::Null), _) => {}
            (Some(Value::String(s)), Some(id)) if s == id => {}
            _ => {
                return Err(invalid_property(key, &format!("{key} is server-set")));
            }
        }
    }

    if let Some(name) = card.get("name") {
        next.display_name = parse_name(name)?;
    }
    if let Some(emails) = card.get("emails") {
        next.emails = parse_emails(emails)?;
        if let Some(stored) = stored {
            // JMAP has no email display name. Carry it by address.
            carry_hidden(
                &stored.emails,
                &mut next.emails,
                |e| e.address.clone(),
                |a, b| a.name == b.name,
                |s, i| i.name.clone_from(&s.name),
                "emails",
            )
            .map_err(|m| invalid_property("emails", &m))?;
        }
    }
    if let Some(phones) = card.get("phones") {
        next.phones = parse_phones(phones)?;
    }
    let (organizations, titles) = (card.get("organizations"), card.get("titles"));
    if organizations.is_some() || titles.is_some() {
        next.organizations = parse_organizations(organizations, titles)?;
        if let Some(stored) = stored {
            // Department has no JSContact slot. Match empty and absent
            // names the same way as the read projection.
            carry_hidden(
                &stored.organizations,
                &mut next.organizations,
                |o| o.name.as_ref().filter(|name| !name.is_empty()).cloned(),
                |a, b| a.department == b.department,
                |s, i| i.department.clone_from(&s.department),
                "organizations",
            )
            .map_err(|m| invalid_property("organizations", &m))?;
        }
    }
    if let Some(addresses) = card.get("addresses") {
        next.addresses = parse_addresses(addresses)?;
    }
    if let Some(notes) = card.get("notes") {
        next.notes = parse_notes(notes)?;
    }
    if let Some(media) = card.get("media") {
        next.photo = parse_media(media)?;
    }
    Ok(())
}

/// A fixed-value property (`@type`, `version`, `kind`): absent or the one
/// value the mock models.
fn expect_str(obj: &Map<String, Value>, key: &str, want: &str) -> Result<(), Value> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(()),
        Some(Value::String(s)) if s == want => Ok(()),
        Some(other) => Err(invalid_property(
            key,
            &format!("{key} must be {want:?}, got {other}"),
        )),
    }
}

/// Refuse any key of a map entry outside `allowed`.
fn check_keys(obj: &Map<String, Value>, allowed: &[&str], prop: &str) -> Result<(), Value> {
    match obj.keys().find(|k| !allowed.contains(&k.as_str())) {
        Some(k) => Err(invalid_property(
            prop,
            &format!("{prop}: the mock has no slot for {k:?}"),
        )),
        None => Ok(()),
    }
}

/// Map entries in list order: keys compared as (prefix, numeric suffix),
/// so `e2` precedes `e10` (the client keys from `e0` unpadded) and the
/// zero-padded keys the mock emits sort the same way.
fn ordered_entries<'a>(
    v: Option<&'a Value>,
    prop: &str,
) -> Result<Vec<&'a Map<String, Value>>, Value> {
    let obj = match v {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Object(o)) => o,
        Some(_) => return Err(invalid_property(prop, &format!("{prop} must be a map"))),
    };
    let mut entries: Vec<(&String, &Value)> = obj.iter().collect();
    entries.sort_by(|(a, _), (b, _)| natural_key(a).cmp(&natural_key(b)));
    entries
        .into_iter()
        .map(|(_, v)| {
            v.as_object()
                .ok_or_else(|| invalid_property(prop, &format!("{prop} entries must be objects")))
        })
        .collect()
}

fn natural_key(k: &str) -> (&str, Option<u64>, &str) {
    let split = k.trim_end_matches(|c: char| c.is_ascii_digit()).len();
    let (prefix, digits) = k.split_at(split);
    (prefix, digits.parse().ok(), k)
}

fn opt_str(obj: &Map<String, Value>, key: &str, prop: &str) -> Result<Option<String>, Value> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(invalid_property(
            prop,
            &format!("{prop}: {key} must be a string"),
        )),
    }
}

fn req_str(obj: &Map<String, Value>, key: &str, prop: &str) -> Result<String, Value> {
    opt_str(obj, key, prop)?
        .ok_or_else(|| invalid_property(prop, &format!("{prop}: missing {key}")))
}

/// `pref`: absent is not preferred, `1` is the primary. The model keeps
/// a boolean, not a rank, so any other value would be lost and is
/// refused.
fn parse_pref(obj: &Map<String, Value>, prop: &str) -> Result<bool, Value> {
    match obj.get("pref") {
        None | Some(Value::Null) => Ok(false),
        Some(v) if v.as_i64() == Some(1) => Ok(true),
        Some(v) => Err(invalid_property(
            prop,
            &format!("{prop}: pref {v} cannot be stored; only 1 (preferred) is modelled"),
        )),
    }
}

/// The single key of a JSContact boolean set (`contexts` / `features`),
/// or `None` when absent. More than one key cannot be held by the one
/// stored label and is refused.
fn single_key(obj: &Map<String, Value>, key: &str, prop: &str) -> Result<Option<String>, Value> {
    let set = match obj.get(key) {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::Object(m)) => m,
        Some(_) => {
            return Err(invalid_property(
                prop,
                &format!("{prop}: {key} must be a map"),
            ));
        }
    };
    if set.values().any(|v| v != &Value::Bool(true)) {
        return Err(invalid_property(
            prop,
            &format!("{prop}: {key} values must be true"),
        ));
    }
    match set.len() {
        0 => Ok(None),
        1 => Ok(set.keys().next().cloned()),
        _ => Err(invalid_property(
            prop,
            &format!("{prop}: more than one {key} entry cannot be stored as one label"),
        )),
    }
}

/// The inverse of [`emit_label`]: `contexts` `private` -> `home`, `work`
/// -> `work`, any other single context verbatim; a phone `features` key
/// verbatim; a `label` verbatim. Two sources on one entry -> refused.
fn parse_label(
    obj: &Map<String, Value>,
    entry: Entry,
    prop: &str,
) -> Result<Option<String>, Value> {
    let context = single_key(obj, "contexts", prop)?.map(|c| match c.as_str() {
        "private" => "home".to_string(),
        _ => c,
    });
    let feature = if entry == Entry::Phone {
        single_key(obj, "features", prop)?
    } else {
        None
    };
    let label = opt_str(obj, "label", prop)?;
    let mut found = [context, feature, label].into_iter().flatten();
    let first = found.next();
    if found.next().is_some() {
        return Err(invalid_property(
            prop,
            &format!("{prop}: an entry carries more than one label source; the mock stores one"),
        ));
    }
    Ok(first)
}

fn parse_name(v: &Value) -> Result<Option<String>, Value> {
    match v {
        Value::Null => Ok(None),
        Value::Object(o) => {
            check_keys(o, &["@type", "full"], "name")?;
            opt_str(o, "full", "name")
        }
        _ => Err(invalid_property("name", "name must be an object")),
    }
}

fn parse_emails(v: &Value) -> Result<Vec<ContactEmail>, Value> {
    const P: &str = "emails";
    ordered_entries(Some(v), P)?
        .into_iter()
        .map(|o| {
            check_keys(o, &["@type", "address", "contexts", "label", "pref"], P)?;
            Ok(ContactEmail {
                address: req_str(o, "address", P)?,
                name: None,
                label: parse_label(o, Entry::Email, P)?,
                primary: parse_pref(o, P)?,
            })
        })
        .collect()
}

fn parse_phones(v: &Value) -> Result<Vec<ContactPhone>, Value> {
    const P: &str = "phones";
    ordered_entries(Some(v), P)?
        .into_iter()
        .map(|o| {
            check_keys(
                o,
                &["@type", "number", "contexts", "features", "label", "pref"],
                P,
            )?;
            Ok(ContactPhone {
                number: req_str(o, "number", P)?,
                kind: parse_label(o, Entry::Phone, P)?,
                primary: parse_pref(o, P)?,
            })
        })
        .collect()
}

/// `organizations` + `titles`. Each title points at an organization by
/// `organizationId` (at most one title per organization; a dangling id is
/// refused); a title with no `organizationId` is a title-only
/// organization appended after the named ones. An empty organization
/// name reads back as none.
fn parse_organizations(
    orgs: Option<&Value>,
    titles: Option<&Value>,
) -> Result<Vec<ContactOrganization>, Value> {
    let org_ids: Vec<String> = match orgs {
        Some(Value::Object(m)) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort_by(|a, b| natural_key(a).cmp(&natural_key(b)));
            keys.into_iter().cloned().collect()
        }
        _ => Vec::new(),
    };
    let mut out = Vec::new();
    for o in ordered_entries(orgs, "organizations")? {
        check_keys(o, &["@type", "name"], "organizations")?;
        out.push(ContactOrganization {
            name: opt_str(o, "name", "organizations")?.filter(|n| !n.is_empty()),
            title: None,
            department: None,
        });
    }
    for t in ordered_entries(titles, "titles")? {
        check_keys(t, &["@type", "kind", "name", "organizationId"], "titles")?;
        expect_str(t, "kind", "title").map_err(|_| {
            invalid_property(
                "titles",
                "titles: only kind \"title\" is modelled (no roles)",
            )
        })?;
        let name = req_str(t, "name", "titles")?;
        match opt_str(t, "organizationId", "titles")? {
            Some(oid) => {
                let idx = org_ids.iter().position(|k| *k == oid).ok_or_else(|| {
                    invalid_property(
                        "titles",
                        &format!("titles: organizationId {oid:?} names no organization"),
                    )
                })?;
                if out[idx].title.is_some() {
                    return Err(invalid_property(
                        "titles",
                        &format!("titles: organization {oid:?} has more than one title"),
                    ));
                }
                out[idx].title = Some(name);
            }
            None => out.push(ContactOrganization {
                name: None,
                title: Some(name),
                department: None,
            }),
        }
    }
    Ok(out)
}

/// `addresses`: `name` components are street lines (newline-joined in
/// the model), `locality` / `region` / `postcode` / `country` the
/// scalars, `full` the formatted text. Any other component kind
/// (post-office box, apartment, district, ...) has no slot and is
/// refused, as is a scalar given twice.
fn parse_addresses(v: &Value) -> Result<Vec<ContactAddress>, Value> {
    const P: &str = "addresses";
    let mut out = Vec::new();
    for o in ordered_entries(Some(v), P)? {
        check_keys(
            o,
            &[
                "@type",
                "components",
                "isOrdered",
                "full",
                "contexts",
                "label",
                "pref",
            ],
            P,
        )?;
        let mut a = ContactAddress {
            label: parse_label(o, Entry::Address, P)?,
            formatted: opt_str(o, "full", P)?,
            primary: parse_pref(o, P)?,
            ..Default::default()
        };
        let mut street: Vec<String> = Vec::new();
        let components = match o.get("components") {
            None | Some(Value::Null) => &[][..],
            Some(Value::Array(c)) => c.as_slice(),
            Some(_) => {
                return Err(invalid_property(
                    P,
                    "addresses: components must be an array",
                ));
            }
        };
        for c in components {
            let c = c
                .as_object()
                .ok_or_else(|| invalid_property(P, "addresses: components must be objects"))?;
            check_keys(c, &["@type", "kind", "value"], P)?;
            let kind = req_str(c, "kind", P)?;
            let value = req_str(c, "value", P)?;
            let slot = match kind.as_str() {
                "name" => {
                    street.push(value);
                    continue;
                }
                "locality" => &mut a.locality,
                "region" => &mut a.region,
                "postcode" => &mut a.postal_code,
                "country" => &mut a.country,
                other => {
                    return Err(invalid_property(
                        P,
                        &format!("addresses: component kind {other:?} has no slot"),
                    ));
                }
            };
            if slot.is_some() {
                return Err(invalid_property(
                    P,
                    &format!("addresses: component {kind:?} given more than once"),
                ));
            }
            *slot = Some(value);
        }
        if !street.is_empty() {
            a.street = Some(street.join("\n"));
        }
        out.push(a);
    }
    Ok(out)
}

/// `notes`: one Note. More than one would need a list the model lacks.
fn parse_notes(v: &Value) -> Result<Option<String>, Value> {
    let entries = ordered_entries(Some(v), "notes")?;
    if entries.len() > 1 {
        return Err(invalid_property("notes", "notes: the mock stores one note"));
    }
    match entries.first() {
        None => Ok(None),
        Some(n) => {
            check_keys(n, &["@type", "note"], "notes")?;
            Ok(Some(req_str(n, "note", "notes")?))
        }
    }
}

/// `media`: at most one entry, of kind `photo`, read through
/// `ContactPhoto::from_uri` (a base64 `data:` URI must decode). Other
/// kinds (logo, sound) have no slot and are refused.
fn parse_media(v: &Value) -> Result<Option<ContactPhoto>, Value> {
    const P: &str = "media";
    let entries = ordered_entries(Some(v), P)?;
    if entries.len() > 1 {
        return Err(invalid_property(P, "media: the mock stores one photo"));
    }
    let Some(m) = entries.first() else {
        return Ok(None);
    };
    check_keys(m, &["@type", "kind", "uri"], P)?;
    let kind = req_str(m, "kind", P)?;
    if kind != "photo" {
        return Err(invalid_property(
            P,
            &format!("media: kind {kind:?} has no slot; only photo is stored"),
        ));
    }
    let uri = req_str(m, "uri", P)?;
    ContactPhoto::from_uri(&uri)
        .map(Some)
        .map_err(|e| invalid_property(P, &format!("media: {e}")))
}

// ── Shared helpers ──────────────────────────────────────────────────

fn get_response(account_id: &str, state: &str, list: Value, not_found: Value) -> Value {
    let mut out = Map::new();
    out.insert("accountId".into(), Value::String(account_id.to_string()));
    out.insert("state".into(), Value::String(state.to_string()));
    out.insert("list".into(), list);
    out.insert("notFound".into(), not_found);
    Value::Object(out)
}

fn require_account<'a>(fixture: &'a Fixture, args: &'a Value) -> Result<&'a str, Value> {
    let account_id = args
        .get("accountId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_args("missing accountId"))?;
    if fixture.account(account_id).is_none() {
        return Err(json!({
            "type": "accountNotFound",
            "description": format!("account {account_id:?} not found"),
        }));
    }
    Ok(account_id)
}

fn invalid_args(description: &str) -> Value {
    json!({"type": "invalidArguments", "description": description})
}
