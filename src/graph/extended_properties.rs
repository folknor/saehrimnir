//! The Graph `singleValueExtendedProperties` the mock models, and the
//! one rule per property that every surface goes through: the `$expand`
//! and nested-collection reads, the property `DELETE`, the draft
//! create and PATCH writes, and the message-list `$filter`.
//! See `docs/protocols/graph.md`.
//!
//! Each modelled property reads a fixture slot:
//!
//! - the two Exchange reaction properties, onto `Email::reaction_type` /
//!   `Email::reaction_count` (read and clear; written only by fixtures
//!   and the `email_reaction` change-script op);
//! - `Integer 0x1081` (`PidTagLastVerbExecuted`), a signed 32-bit
//!   message marker set by PATCH and cleared by DELETE;
//! - `String 0x1042` (`PidTagInReplyToId`) and `String 0x1039`
//!   (`PidTagInternetReferences`), the MAPI properties Exchange converts
//!   to and from the `In-Reply-To` and `References` header fields
//!   (MS-OXCMAIL). The property IS the header: a read returns the field
//!   as the message's assembled header block carries it, and a write
//!   lands in `Email::in_reply_to` / `Email::references`, which the
//!   shared renderer turns into that field. So a value written on a
//!   draft reaches every surface that reads the message (Graph `$value`
//!   and `internetMessageHeaders`, IMAP, JMAP, Gmail), and the Sent copy
//!   a send files carries it with no step of its own.
//!
//! Any other id is not modelled here. A JSON draft create keeps such
//! pairs verbatim in `Email::graph_extended_properties` for the
//! ambiguous-create recovery `$filter`; nothing else reads them.

use serde_json::{Value, json};

use super::search::{OTok, lex_odata};
use crate::fixture::{Email, Fixture, MutationDiff};

/// Named-property set GUID Exchange stores message reactions under. A
/// consumer filtering on the real id must match what we serve, so this
/// is the literal GUID real Graph uses, braces and upper case included.
const REACTIONS_GUID: &str = "{41F28F13-83F4-4114-A584-EEDB5A6B0BFF}";

/// RFC 5322 section 2.1.1: a line is at most 998 characters excluding
/// the CRLF. The shared renderer writes a threading field on one line,
/// unfolded, so a value it cannot fit is refused rather than emitted as
/// an overlong line.
const MAX_LINE: usize = 998;

/// One modelled extended property.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Property {
    OwnerReactionType,
    ReactionsCount,
    InReplyTo,
    References,
    LastVerbExecuted,
}

/// Every modelled property, in the order a projection emits them.
const ALL: [Property; 5] = [
    Property::OwnerReactionType,
    Property::ReactionsCount,
    Property::InReplyTo,
    Property::References,
    Property::LastVerbExecuted,
];

impl Property {
    /// The id real Graph echoes back for the property.
    fn canonical_id(self) -> String {
        match self {
            Self::OwnerReactionType => format!("String {REACTIONS_GUID} Name OwnerReactionType"),
            Self::ReactionsCount => format!("Integer {REACTIONS_GUID} Name ReactionsCount"),
            Self::InReplyTo => "String 0x1042".to_string(),
            Self::References => "String 0x1039".to_string(),
            Self::LastVerbExecuted => "Integer 0x1081".to_string(),
        }
    }

    /// The property an id names, if the mock models it. The type must be
    /// the property's own (`Integer 0x1042` is a different property);
    /// the type, the hex tag, the GUID and the `Name` segment compare
    /// case-insensitively and any run of whitespace separates the parts,
    /// deliberately more liberal than real Graph (which is case-sensitive
    /// on the name) so a consumer spelling variant still resolves.
    pub(super) fn parse_id(id: &str) -> Option<Self> {
        let parts: Vec<&str> = id.split_whitespace().collect();
        match parts.as_slice() {
            [kind, tag] => {
                let hex = tag.strip_prefix("0x").or_else(|| tag.strip_prefix("0X"))?;
                match u32::from_str_radix(hex, 16).ok()? {
                    0x1042 if kind.eq_ignore_ascii_case("String") => Some(Self::InReplyTo),
                    0x1039 if kind.eq_ignore_ascii_case("String") => Some(Self::References),
                    0x1081 if kind.eq_ignore_ascii_case("Integer") => Some(Self::LastVerbExecuted),
                    _ => None,
                }
            }
            [kind, guid, name_kw, name]
                if guid.eq_ignore_ascii_case(REACTIONS_GUID)
                    && name_kw.eq_ignore_ascii_case("Name") =>
            {
                if kind.eq_ignore_ascii_case("String")
                    && name.eq_ignore_ascii_case("OwnerReactionType")
                {
                    Some(Self::OwnerReactionType)
                } else if kind.eq_ignore_ascii_case("Integer")
                    && name.eq_ignore_ascii_case("ReactionsCount")
                {
                    Some(Self::ReactionsCount)
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    fn bit(self) -> u8 {
        match self {
            Self::OwnerReactionType => 1,
            Self::ReactionsCount => 2,
            Self::InReplyTo => 4,
            Self::References => 8,
            Self::LastVerbExecuted => 16,
        }
    }

    /// The header field a threading property is a view of.
    fn header(self) -> Option<&'static str> {
        match self {
            Self::InReplyTo => Some("In-Reply-To"),
            Self::References => Some("References"),
            Self::OwnerReactionType | Self::ReactionsCount | Self::LastVerbExecuted => None,
        }
    }

    /// Whether this is one of the two reply-threading properties.
    pub(super) fn is_threading(self) -> bool {
        self.header().is_some()
    }

    /// The property's value on `e`, `None` when the item does not carry
    /// it. Absent is not present-but-empty: an absent property is omitted
    /// from every read, which is how a cleared one reads back.
    ///
    /// `value` is a string on every property, the count included: Graph's
    /// `singleValueLegacyExtendedProperty` types `value` as `String`
    /// regardless of the MAPI type.
    ///
    /// A threading property reads the field from the message's assembled
    /// header block, the bytes `$value` and IMAP serve: the first field of
    /// that name, its folds unfolded (the line break dropped, the
    /// whitespace after it kept) and the one space after the colon that
    /// the structured renderer writes stripped. So a value written through
    /// Graph reads back exactly, a raw-bytes message exposes its own
    /// header, and a field carried in `extra_headers` (a JMAP
    /// `header:In-Reply-To` create) is the one that is read, because it is
    /// the one the block renders. A present but empty field is
    /// `Some("")`.
    pub(super) fn value(self, e: &Email) -> Option<String> {
        match self {
            Self::OwnerReactionType => e.reaction_type.clone(),
            Self::ReactionsCount => e.reaction_count.map(|c| c.to_string()),
            Self::LastVerbExecuted => e.graph_last_verb_executed.map(|verb| verb.to_string()),
            Self::InReplyTo | Self::References => {
                let name = self.header()?;
                let block = crate::imap::assembled_rfc822_headers(e);
                let raw = crate::jmap_headers::split_fields(&block)
                    .into_iter()
                    .find(|(n, _)| n.eq_ignore_ascii_case(name))?
                    .1;
                let unfolded = raw.replace("\r\n", "").replace('\n', "");
                Some(unfolded.strip_prefix(' ').unwrap_or(&unfolded).to_string())
            }
        }
    }
}

/// Which modelled properties a read selected.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Selection(u8);

impl Selection {
    /// Every modelled property: a `singleValueExtendedProperties` read
    /// with no `$filter` asks for every extended property on the item.
    pub(super) const ALL: Self = Self(0b1_1111);

    fn insert(&mut self, p: Property) {
        self.0 |= p.bit();
    }

    fn contains(self, p: Property) -> bool {
        self.0 & p.bit() != 0
    }

    /// The union of two selections (two `$expand` clauses naming the
    /// navigation property).
    pub(super) fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

/// The `singleValueExtendedProperties` entries a read projects: every
/// selected property the item carries, in [`ALL`] order. A property the
/// read did not select is never emitted, even when the item carries it.
pub(super) fn project(e: &Email, selection: Selection) -> Vec<Value> {
    ALL.into_iter()
        .filter(|p| selection.contains(*p))
        .filter_map(|p| {
            p.value(e)
                .map(|v| json!({ "id": p.canonical_id(), "value": v }))
        })
        .collect()
}

/// The selection a `singleValueExtendedProperties` `$filter` makes.
///
/// The modelled grammar is the one the client sends: `id eq '<id>'`, any
/// number joined by `or`. An id that parses but names nothing the mock
/// models selects nothing; anything outside the grammar is an error the
/// caller answers 400, never an empty or full selection.
pub(super) fn parse_filter(filter: &str) -> Result<Selection, String> {
    let unsupported = || {
        format!(
            "singleValueExtendedProperties $filter {filter:?} is not supported; \
             the mock models `id eq '...'` joined by `or`"
        )
    };
    let toks = lex_odata(filter)?;
    let mut selection = Selection::default();
    let mut rest = toks.as_slice();
    loop {
        let [OTok::Word(id), OTok::Word(eq), OTok::Str(lit), tail @ ..] = rest else {
            return Err(unsupported());
        };
        if id != "id" || eq != "eq" {
            return Err(unsupported());
        }
        if let Some(p) = Property::parse_id(lit) {
            selection.insert(p);
        }
        match tail {
            [] => return Ok(selection),
            [OTok::Word(or), more @ ..] if or == "or" => rest = more,
            _ => return Err(unsupported()),
        }
    }
}

/// The selection the options of one `singleValueExtendedProperties`
/// `$expand` clause make: no options at all is every modelled property;
/// `$filter=...` goes through [`parse_filter`]; any other option is
/// unsupported.
pub(super) fn parse_expand_options(options: Option<&str>) -> Result<Selection, String> {
    let Some(options) = options else {
        return Ok(Selection::ALL);
    };
    let Some(filter) = options.trim().strip_prefix("$filter=") else {
        return Err(format!(
            "singleValueExtendedProperties expand option {options:?} is not supported; \
             the mock models `$filter=` only"
        ));
    };
    parse_filter(filter)
}

/// A refused extended-property write: the Graph error code and message
/// the caller answers 400 with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Refusal {
    pub(super) code: &'static str,
    pub(super) message: String,
}

impl Refusal {
    pub(super) fn invalid(message: String) -> Self {
        Self {
            code: "ErrorInvalidRequest",
            message,
        }
    }
}

/// The threading writes one create or PATCH body carries: per property,
/// the parsed ids to store. A property the body does not name is left
/// alone.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct ThreadingWrites {
    in_reply_to: Option<Vec<String>>,
    references: Option<Vec<String>>,
}

impl ThreadingWrites {
    /// The new `(in_reply_to, references)` vectors for a fresh draft.
    pub(super) fn into_vectors(self) -> (Vec<String>, Vec<String>) {
        (
            self.in_reply_to.unwrap_or_default(),
            self.references.unwrap_or_default(),
        )
    }
}

/// Split a body's `singleValueExtendedProperties` pairs into the
/// threading writes and every other pair, refusing what the mock cannot
/// store exactly.
///
/// A threading value is stored iff the rendered field reproduces it byte
/// for byte, so nothing is ever silently normalized (a test peer that
/// tidied a consumer's double space would hide the consumer's bug):
///
/// - no control character (a CR or LF would end the field and start
///   another), and not blank;
/// - single spaces between its ids, none leading or trailing: the value
///   is stored as its space-separated ids, which the renderer joins with
///   one space;
/// - `<Field>: <value>` fits one RFC 5322 line, since the renderer does
///   not fold.
///
/// No message-id grammar is imposed beyond that (the client imposes none,
/// and its compose ids may be bracketed or bare). The spacing rule is a
/// mock coverage limit: Exchange stores the string verbatim, so a valid
/// value such as a parent Message-ID carrying a comment with a double
/// space is refused here rather than mis-stored. The same threading
/// property twice in one body is refused too.
pub(super) fn plan(
    pairs: Vec<(String, String)>,
) -> Result<(ThreadingWrites, Vec<(String, String)>), Refusal> {
    let mut writes = ThreadingWrites::default();
    let mut others = Vec::new();
    for (id, value) in pairs {
        let Some(property) = Property::parse_id(&id).filter(|p| p.is_threading()) else {
            others.push((id, value));
            continue;
        };
        let ids = threading_ids(property, &value)?;
        let slot = match property {
            Property::InReplyTo => &mut writes.in_reply_to,
            _ => &mut writes.references,
        };
        if slot.replace(ids).is_some() {
            return Err(Refusal::invalid(format!(
                "singleValueExtendedProperties names {} more than once",
                property.canonical_id()
            )));
        }
    }
    Ok((writes, others))
}

fn threading_ids(property: Property, value: &str) -> Result<Vec<String>, Refusal> {
    let id = property.canonical_id();
    let name = property.header().unwrap_or_default();
    if value.chars().any(char::is_control) {
        return Err(Refusal::invalid(format!(
            "{id} value contains a control character"
        )));
    }
    if value.trim().is_empty() {
        return Err(Refusal::invalid(format!(
            "{id} value is blank; clear the property with DELETE instead"
        )));
    }
    let ids: Vec<String> = value.split(' ').map(str::to_string).collect();
    if ids.iter().any(String::is_empty) {
        return Err(Refusal::invalid(format!(
            "{id} value {value:?} has a leading, trailing or repeated space; the mock stores \
             message ids separated by single spaces"
        )));
    }
    if name.len() + 2 + value.len() > MAX_LINE {
        return Err(Refusal::invalid(format!(
            "{id} value is too long for one {name} header line ({MAX_LINE} characters)"
        )));
    }
    Ok(ids)
}

/// Whether a threading property of `e` may be written (set or cleared):
/// only on a structured draft, judged on the STORED message before any
/// other field of the same request applies (so a PATCH that also adds a
/// `$draft` category cannot let itself through). Elsewhere the write
/// would either rewrite a delivered message's header block (the message
/// no longer carries `$draft`), store a value the served bytes ignore (a
/// raw-bytes message renders its own block verbatim), or be shadowed by
/// a field carried in `extra_headers` (a JMAP `header:*` create), so it is
/// refused instead.
fn gate(e: &Email, property: Property) -> Result<(), Refusal> {
    let name = property.header().unwrap_or_default();
    let id = property.canonical_id();
    check_structured_draft(e, &id)?;
    check_header_slot(e, name)
}

pub(super) fn check_structured_draft(e: &Email, field: &str) -> Result<(), Refusal> {
    if !crate::fixture::has_system_keyword(&e.keywords, "$draft") {
        return Err(Refusal {
            code: "ErrorInvalidPropertyUpdateSentMessage",
            message: format!("{field} can only be written on a draft"),
        });
    }
    if e.raw_bytes.is_some() {
        return Err(Refusal::invalid(format!(
            "{field} cannot be written on a draft imported as raw MIME; the mock serves its \
             header block verbatim"
        )));
    }
    Ok(())
}

pub(super) fn check_header_slot(e: &Email, name: &str) -> Result<(), Refusal> {
    if e.extra_headers
        .iter()
        .any(|(n, _)| n.eq_ignore_ascii_case(name))
    {
        return Err(Refusal::invalid(format!(
            "{name} cannot be written on a draft whose field was given raw"
        )));
    }
    Ok(())
}

/// Check `writes` against the stored message `e` (see [`gate`]).
pub(super) fn check(e: &Email, writes: &ThreadingWrites) -> Result<(), Refusal> {
    if writes.in_reply_to.is_some() {
        gate(e, Property::InReplyTo)?;
    }
    if writes.references.is_some() {
        gate(e, Property::References)?;
    }
    Ok(())
}

impl ThreadingWrites {
    /// Apply the checked header writes to a proposed message.
    pub(super) fn apply(self, email: &mut Email) -> bool {
        let mut changed = false;
        if let Some(ids) = self.in_reply_to
            && email.in_reply_to != ids
        {
            email.in_reply_to = ids;
            changed = true;
        }
        if let Some(ids) = self.references
            && email.references != ids
        {
            email.references = ids;
            changed = true;
        }
        changed
    }
}

/// What clearing `property` on `e` does: `Ok(false)` when the item does
/// not carry it (the caller answers 404, real Graph's answer for a
/// navigation entry that is not there), `Ok(true)` when it can be
/// cleared, a refusal when it is present but may not be written.
pub(super) fn check_clear(e: &Email, property: Property) -> Result<bool, Refusal> {
    if property.value(e).is_none() {
        return Ok(false);
    }
    if property.is_threading() {
        gate(e, property)?;
    }
    Ok(true)
}

/// Clear a checked `property` on the email at `idx`, inside the caller's
/// transition, recording the change in `diff`. A reaction or last-verb slot is Graph
/// metadata, an update in place. A threading field is part of the
/// header block, so clearing it replaces the email under its Graph item
/// ([`Fixture::replace_email_content`]): a new email id for JMAP and
/// Gmail, fresh UIDs for IMAP, the same Graph id.
pub(super) fn clear(fix: &mut Fixture, idx: usize, property: Property, diff: &mut MutationDiff) {
    let mut email = fix.emails[idx].clone();
    match property {
        Property::OwnerReactionType => email.reaction_type = None,
        Property::ReactionsCount => email.reaction_count = None,
        Property::InReplyTo => email.in_reply_to.clear(),
        Property::References => email.references.clear(),
        Property::LastVerbExecuted => email.graph_last_verb_executed = None,
    }
    if property.is_threading() {
        fix.replace_email_content(idx, email, diff);
    } else {
        diff.email_updated.push(email.id.clone());
        fix.emails[idx] = email;
    }
}

/// Whether `e` matches the recovery search's
/// `singleValueExtendedProperties/any(ep:ep/id eq '<id>' and ep/value eq
/// '<value>')`. A modelled id compares against the property's
/// value. Opaque recovery pairs compare by exact id and value.
pub(super) fn search_matches(e: &Email, id: &str, value: &str) -> bool {
    match Property::parse_id(id) {
        Some(p) => p.value(e).as_deref() == Some(value),
        None => e
            .graph_extended_properties
            .iter()
            .any(|(entry_id, entry_value)| entry_id == id && entry_value == value),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_parse_by_type_tag_guid_and_name() {
        assert_eq!(
            Property::parse_id("String 0x1042"),
            Some(Property::InReplyTo)
        );
        assert_eq!(
            Property::parse_id("string  0X1039"),
            Some(Property::References)
        );
        assert_eq!(Property::parse_id("Integer 0x1042"), None);
        assert_eq!(Property::parse_id("String 0x1081"), None);
        assert_eq!(
            Property::parse_id("integer  0X1081"),
            Some(Property::LastVerbExecuted)
        );
        assert_eq!(Property::parse_id("String 0x3FEF"), None);
        assert_eq!(
            Property::parse_id(
                "String {41f28f13-83f4-4114-a584-eedb5a6b0bff} name ownerreactiontype"
            ),
            Some(Property::OwnerReactionType)
        );
        assert_eq!(
            Property::parse_id("String {41F28F13-83F4-4114-A584-EEDB5A6B0BFF} Name ReactionsCount"),
            None,
            "the count is Integer-typed"
        );
    }

    #[test]
    fn filter_grammar_is_an_or_of_id_equalities() {
        let both = parse_filter("id eq 'String 0x1042' or id eq 'String 0x1039'").unwrap();
        assert!(both.contains(Property::InReplyTo) && both.contains(Property::References));
        assert_eq!(
            parse_filter("id eq 'String 0x9999'").unwrap(),
            Selection::default()
        );
        assert!(parse_filter("id ne 'String 0x1042'").is_err());
        assert!(parse_filter("id eq 'String 0x1042' and id eq 'x'").is_err());
        assert!(parse_filter("").is_err());
    }

    #[test]
    fn threading_values_store_exactly_or_refuse() {
        let ok = |v: &str| threading_ids(Property::References, v);
        assert_eq!(
            ok("<a@x> <b@y>").unwrap(),
            vec!["<a@x>".to_string(), "<b@y>".to_string()]
        );
        assert!(ok("bare@id").is_ok());
        for bad in [
            "",
            "   ",
            " <a@x>",
            "<a@x> ",
            "<a@x>  <b@y>",
            "<a@x>\r\nBcc: x",
            "<a>\t<b>",
        ] {
            assert!(ok(bad).is_err(), "{bad:?} must be refused");
        }
        let long = format!("<{}@x>", "a".repeat(MAX_LINE));
        assert!(ok(&long).is_err());
    }
}
