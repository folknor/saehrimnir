//! vCard 3.0 projection for the CardDAV mock.
//!
//! Emits a vCard 3.0 body from a fixture [`Contact`] on the read path
//! (`GET` / `REPORT`), and parses a written body on `PUT` into the
//! fields the model stores, refusing (rather than dropping) any value
//! the model cannot hold.
//!
//! The canonical vCard projects the contact's name, email addresses,
//! telephones, organizations and titles, postal addresses, notes, photo
//! and revision. It also carries UID and retained vCard lines.
//!
//! - `EMAIL` / `TEL` / `ADR` carry the label as `TYPE` values plus
//!   `TYPE=PREF` for the stored primary (`EMAIL;TYPE=work,PREF:`). On
//!   parse a `PREF` TYPE value or a `PREF=1` parameter is the
//!   preference, `INTERNET` is not a label, and the remaining TYPE
//!   values (comma-joined, lowercased) are the label.
//! - One organization is a plain `ORG:name;department` + `TITLE:`;
//!   several are adjacent `itemN.ORG` / `itemN.TITLE` pairs.
//! - `ADR` is `;;street;locality;region;postal;country`; post-office box
//!   and extended components have no model slot and are refused.
//! - `PHOTO` uses `ENCODING=b;TYPE=<SUBTYPE>` for supported image subtypes,
//!   or `VALUE=uri` (including data URIs for other inline media types).
//! - What the model has no slot for (`BDAY`, `URL`, `X-...`, a
//!   structured `N` the display name cannot restate) is kept on the
//!   contact as CardDAV-only residue and re-emitted after the modelled
//!   lines; an Apple `itemN.X-ABLabel` on an `EMAIL` / `TEL` / `ADR` is
//!   read as that entry's label. Anything a written card carries that
//!   neither the model nor the residue can hold is refused.
//!
//! Deliberate malformed affordance: a contact flagged
//! `malformed_vcard` serializes to a body carrying an unterminated quoted
//! EMAIL parameter. The client's parser rejects the card and hydration
//! records the resource in `failed_ids`.

use std::collections::{BTreeMap, BTreeSet};

use crate::fixture::{
    Contact, ContactAddress, ContactEmail, ContactOrganization, ContactPhone, ContactPhoto,
    DirectoryPerson, VCardLine, VCardName, VCardResidue,
};

/// Serialize a fixture [`Contact`] into a vCard 3.0 body (CRLF line
/// endings, lines folded at 75 octets, RFC 6350 escaping on text
/// values). When `contact.malformed_vcard` is set, the body is
/// deliberately unparseable so the client records the resource as
/// failed.
pub(crate) fn contact_to_vcard(contact: &Contact) -> String {
    if contact.malformed_vcard {
        return malformed_vcard(contact);
    }
    let display = contact.display_name.as_deref().unwrap_or("");
    let mut out = card_header(&contact.id, display, &served_n(contact));
    push_channels(&mut out, &contact.emails, &contact.phones);
    push_organizations(&mut out, &contact.organizations);
    for address in contact.addresses.iter().filter(|a| !a.is_formatted_only()) {
        push_line(&mut out, &adr_line(address));
    }
    if let Some(notes) = &contact.notes {
        push_line(&mut out, &format!("NOTE:{}", escape_text(notes)));
    }
    if let Some(photo) = &contact.photo {
        push_line(&mut out, &photo_line(photo));
    }
    if let Some(updated) = contact.updated_at {
        push_line(&mut out, &format!("REV:{updated}"));
    }
    push_residue(&mut out, contact);
    push_line(&mut out, "END:VCARD");
    out
}

/// The same vCard name, email, phone and organization projection for a directory row.
pub(super) fn directory_to_vcard(person: &DirectoryPerson) -> String {
    let display = person.display_name.as_deref().unwrap_or("");
    let mut out = card_header(&person.id, display, &derived_n(display));
    push_channels(&mut out, &person.emails, &person.phones);
    push_organizations(&mut out, &person.organizations);
    push_line(&mut out, "END:VCARD");
    out
}

fn card_header(id: &str, display: &str, structured_name: &str) -> String {
    let mut out = String::new();
    push_line(&mut out, "BEGIN:VCARD");
    push_line(&mut out, "VERSION:3.0");
    push_line(&mut out, &format!("UID:{}", escape_text(id)));
    push_line(&mut out, &format!("FN:{}", escape_text(display)));
    push_line(&mut out, &format!("N:{structured_name}"));
    out
}

fn push_channels(out: &mut String, emails: &[ContactEmail], phones: &[ContactPhone]) {
    for email in emails {
        push_line(
            out,
            &format!(
                "EMAIL{}:{}",
                type_params(email.label.as_deref(), email.primary),
                escape_text(&email.address)
            ),
        );
    }
    for phone in phones {
        push_line(
            out,
            &format!(
                "TEL{}:{}",
                type_params(phone.kind.as_deref(), phone.primary),
                escape_text(&phone.number)
            ),
        );
    }
}

/// The stored unmodelled lines, verbatim. A grouped line is regrouped as
/// `itemK`, K counting on from the groups the organization pairing uses,
/// one fresh name per stored group in first-appearance order: the group
/// still binds its own members and can never collide with a group the
/// serializer emits.
fn push_residue(out: &mut String, contact: &Contact) {
    let taken = if contact.organizations.len() > 1 {
        contact.organizations.len()
    } else {
        0
    };
    for line in &contact.vcard.lines {
        match line.group {
            None => push_line(out, &line.text),
            Some(group) => push_line(out, &format!("item{}.{}", taken + group + 1, line.text)),
        }
    }
}

/// Emit an EMAIL line whose TYPE parameter has an opening quote and no
/// closing quote, so parsing fails at the parameter value.
fn malformed_vcard(contact: &Contact) -> String {
    let mut out = String::new();
    push_line(&mut out, "BEGIN:VCARD");
    push_line(&mut out, "VERSION:3.0");
    push_line(&mut out, &format!("UID:{}", escape_text(&contact.id)));
    let display = contact.display_name.as_deref().unwrap_or("");
    push_line(&mut out, &format!("FN:{}", escape_text(display)));
    let addr = contact
        .emails
        .first()
        .map(|e| e.address.as_str())
        .unwrap_or("nobody@example.test");
    push_line(&mut out, &format!("EMAIL;TYPE=\"unterminated:{addr}"));
    push_line(&mut out, "END:VCARD");
    out
}

/// `;TYPE=<label values>[,PREF]`, or empty when neither applies. A
/// comma-joined label (`cell,voice`) emits as that many TYPE values,
/// which the parser joins back into the same label.
fn type_params(label: Option<&str>, primary: bool) -> String {
    let mut values: Vec<String> = label
        .unwrap_or("")
        .split(',')
        .filter(|v| !v.is_empty())
        .map(escape_param)
        .collect();
    if primary {
        values.push("PREF".to_string());
    }
    if values.is_empty() {
        String::new()
    } else {
        format!(";TYPE={}", values.join(","))
    }
}

/// One organization: plain `ORG` / `TITLE`. Several: each an adjacent
/// `itemN.ORG` / `itemN.TITLE` pair so the parser can pair them back
/// (a title-only organization is a lone `itemN.TITLE`).
fn push_organizations(out: &mut String, orgs: &[ContactOrganization]) {
    let grouped = orgs.len() > 1;
    for (i, org) in orgs.iter().enumerate() {
        let prefix = if grouped {
            format!("item{}.", i + 1)
        } else {
            String::new()
        };
        if org.name.is_some() || org.department.is_some() {
            let mut value = escape_text(org.name.as_deref().unwrap_or(""));
            if let Some(dept) = &org.department {
                value.push(';');
                value.push_str(&escape_text(dept));
            }
            push_line(out, &format!("{prefix}ORG:{value}"));
        }
        if let Some(title) = &org.title {
            push_line(out, &format!("{prefix}TITLE:{}", escape_text(title)));
        }
    }
}

fn adr_line(a: &ContactAddress) -> String {
    let part = |v: &Option<String>| escape_text(v.as_deref().unwrap_or(""));
    format!(
        "ADR{}:;;{};{};{};{};{}",
        type_params(a.label.as_deref(), a.primary),
        part(&a.street),
        part(&a.locality),
        part(&a.region),
        part(&a.postal_code),
        part(&a.country),
    )
}

fn photo_line(photo: &ContactPhoto) -> String {
    if let ContactPhoto::Inline(inline) = photo
        && let Some(subtype) = inline.media_type().strip_prefix("image/")
        && subtype
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
    {
        return format!(
            "PHOTO;ENCODING=b;TYPE={}:{}",
            subtype.to_ascii_uppercase(),
            crate::b64::encode(inline.data())
        );
    }
    // A URI value is not TEXT: no escaping.
    format!("PHOTO;VALUE=uri:{}", photo.uri())
}

/// Append one content line, folded at 75 octets (RFC 2425 5.8.1) on a
/// char boundary, continuation lines led by one SPACE.
fn push_line(out: &mut String, line: &str) {
    let mut rest = line;
    let mut first = true;
    loop {
        let budget = if first { 75 } else { 74 };
        if rest.len() <= budget {
            if !first {
                out.push(' ');
            }
            out.push_str(rest);
            out.push_str("\r\n");
            return;
        }
        let mut cut = budget;
        while !rest.is_char_boundary(cut) {
            cut -= 1;
        }
        if !first {
            out.push(' ');
        }
        out.push_str(&rest[..cut]);
        out.push_str("\r\n");
        rest = &rest[cut..];
        first = false;
    }
}

/// Escape an RFC 6350 text value: backslash, newline, `;` and `,`.
fn escape_text(value: &str) -> String {
    value
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace(';', "\\;")
        .replace(',', "\\,")
}

/// Escape one parameter value; quote it when it carries `;` or `:`.
fn escape_param(value: &str) -> String {
    let escaped = value.replace('"', "");
    if escaped.contains([';', ':', ',']) {
        format!("\"{escaped}\"")
    } else {
        escaped
    }
}

/// What the CardDAV mock stores from a written body. Every list is in
/// body order.
#[derive(Debug, Default, Clone)]
pub(crate) struct ParsedVCard {
    pub(crate) updated_at: Option<jiff::Timestamp>,
    pub(crate) uid: Option<String>,
    pub(crate) display_name: Option<String>,
    pub(crate) emails: Vec<ContactEmail>,
    pub(crate) phones: Vec<ContactPhone>,
    pub(crate) organizations: Vec<ContactOrganization>,
    /// Structured addresses only; `formatted` is always `None` (vCard
    /// 3.0 `ADR` carries no display text).
    pub(crate) addresses: Vec<ContactAddress>,
    pub(crate) notes: Option<String>,
    /// `None` when the body has no `PHOTO`: the vCard is a full
    /// representation, so that clears a stored photo.
    pub(crate) photo: Option<ContactPhoto>,
    /// What the model has no slot for, to be kept on the contact
    /// (`Contact::vcard`): the unmodelled lines and the structured `N`
    /// the canonical one would lose.
    pub(crate) residue: VCardResidue,
}

/// One unfolded content line.
struct ContentLine {
    /// The whole unfolded line as received.
    raw: String,
    group: Option<String>,
    /// Upper-cased property name, group stripped.
    name: String,
    /// Upper-cased keys; each value list in order, unquoted. A bare
    /// (`=`-less) parameter is a TYPE value (vCard 3.0 shorthand).
    params: Vec<(String, Vec<String>)>,
    /// Raw (still escaped) value.
    value: String,
}

impl ContentLine {
    fn param_values(&self, key: &str) -> impl Iterator<Item = &String> {
        self.params
            .iter()
            .filter(move |(k, _)| k == key)
            .flat_map(|(_, v)| v.iter())
    }
}

/// Parse a written vCard body. `Err` names the value the model cannot
/// store (the PUT answers 400 with it).
pub(crate) fn parse_vcard(body: &str) -> Result<ParsedVCard, String> {
    let (lines, v4) = frame(body)?;
    let (label_for, consumed) = classify_groups(&lines)?;
    for (i, line) in lines.iter().enumerate() {
        if line.name == "CREATED" {
            return Err(
                "CREATED: the mock serves vCard 3.0 and cannot round-trip this property".into(),
            );
        }
        if MODELLED.contains(&line.name.as_str()) {
            check_params(line)?;
        } else if v4 && !consumed.contains(&i) {
            return Err(format!(
                "{}: an unmodelled property in a vCard 4.0 body; the mock serves vCard 3.0 \
                 and cannot carry 4.0 semantics, so only modelled properties are accepted there",
                line.name
            ));
        }
    }
    check_singletons(&lines)?;

    let mut parsed = ParsedVCard::default();
    let mut residue_groups = BTreeMap::new();
    let mut structured_name: Option<String> = None;
    let mut fn_seen = false;
    let mut n_value: Option<String> = None;
    // Organization pairing state: the group each organization came
    // from, and the index of the last ungrouped ORG.
    let mut org_groups: Vec<Option<String>> = Vec::new();
    let mut last_ungrouped_org: Option<usize> = None;

    for (i, content) in lines.iter().enumerate() {
        let text = unescape_text(&content.value);
        // The Apple label grouped with this line, if any; it must land
        // on the entry this line produces.
        let apple = label_for
            .get(&i)
            .map(|&l| apple_label(&lines[l]))
            .transpose()?;
        let produced_before = parsed.emails.len() + parsed.phones.len() + parsed.addresses.len();
        match content.name.as_str() {
            "UID" if !text.is_empty() => parsed.uid = Some(text),
            "REV" => {
                if parsed.updated_at.is_some() || content.group.is_some() {
                    return Err("REV: expected a single ungrouped revision".into());
                }
                let expected = if v4 { "timestamp" } else { "date-time" };
                let values: Vec<_> = content.param_values("VALUE").collect();
                if !values.is_empty()
                    && !matches!(values.as_slice(), [v] if v.eq_ignore_ascii_case(expected))
                {
                    return Err(format!("REV: VALUE must be {expected}"));
                }
                parsed.updated_at = Some(parse_revision(&content.value)?);
            }
            "FN" => {
                fn_seen = true;
                if !text.is_empty() {
                    parsed.display_name = Some(text);
                }
            }
            "N" if !content.value.is_empty() => {
                // The mock and client compose a name from N in the same
                // component order.
                let name = display_name_from_n(&content.value);
                if !name.is_empty() {
                    structured_name = Some(name);
                }
                n_value = Some(content.value.clone());
            }
            "EMAIL" if !text.is_empty() => {
                let (label, primary) = label_and_pref(content, "EMAIL")?;
                parsed.emails.push(ContactEmail {
                    address: text,
                    label: merge_label(label, apple.clone(), "EMAIL")?,
                    primary,
                    ..Default::default()
                });
            }
            "TEL" if !text.is_empty() => {
                let (kind, primary) = label_and_pref(content, "TEL")?;
                parsed.phones.push(ContactPhone {
                    number: text,
                    kind: merge_label(kind, apple.clone(), "TEL")?,
                    primary,
                });
            }
            "ORG" => {
                let parts = split_components(&content.value);
                if parts.len() > 2 {
                    return Err(format!(
                        "ORG {:?}: only the organization name and one unit (department) can be stored",
                        content.value
                    ));
                }
                let name = parts.first().cloned().filter(|s| !s.is_empty());
                let department = parts.get(1).cloned().filter(|s| !s.is_empty());
                if name.is_none() && department.is_none() {
                    continue;
                }
                match &content.group {
                    Some(g) => {
                        // A grouped TITLE may have come first and opened
                        // a title-only entry for this group: fill it.
                        if let Some(i) = org_groups
                            .iter()
                            .position(|x| x.as_deref().is_some_and(|x| x.eq_ignore_ascii_case(g)))
                            && parsed.organizations[i].name.is_none()
                            && parsed.organizations[i].department.is_none()
                        {
                            parsed.organizations[i].name = name;
                            parsed.organizations[i].department = department;
                        } else {
                            parsed.organizations.push(ContactOrganization {
                                name,
                                department,
                                title: None,
                            });
                            org_groups.push(Some(g.clone()));
                        }
                    }
                    None => {
                        parsed.organizations.push(ContactOrganization {
                            name,
                            department,
                            title: None,
                        });
                        org_groups.push(None);
                        last_ungrouped_org = Some(parsed.organizations.len() - 1);
                    }
                }
            }
            "TITLE" if !text.is_empty() => {
                let target = match &content.group {
                    Some(g) => org_groups
                        .iter()
                        .position(|x| x.as_deref().is_some_and(|x| x.eq_ignore_ascii_case(g))),
                    None => last_ungrouped_org,
                }
                .filter(|&i| parsed.organizations[i].title.is_none());
                match target {
                    Some(i) => parsed.organizations[i].title = Some(text),
                    None => {
                        parsed.organizations.push(ContactOrganization {
                            title: Some(text),
                            ..Default::default()
                        });
                        org_groups.push(content.group.clone());
                    }
                }
                if content.group.is_none() {
                    // A TITLE consumes the pairing: a second ungrouped
                    // TITLE is a title-only organization of its own.
                    last_ungrouped_org = None;
                }
            }
            "ADR" if !content.value.is_empty() => {
                if let Some(mut address) = parse_adr(content)? {
                    address.label = merge_label(address.label.take(), apple.clone(), "ADR")?;
                    parsed.addresses.push(address);
                }
            }
            "NOTE" if !text.is_empty() => parsed.notes = Some(text),
            "PHOTO" if !content.value.is_empty() => {
                // The sync client can retain a URL and inline bytes independently.
                // The shared contact has one picture: Graph reads its inline bytes,
                // while People and JMAP read its URI projection. Keeping a second
                // PHOTO would require choosing what those readers see and what
                // their writes replace or clear. Reject the PUT before losing either.
                if parsed.photo.is_some() {
                    return Err("PHOTO: the contact holds one photo; the card carries more".into());
                }
                parsed.photo = Some(parse_photo(content)?);
            }
            name if !MODELLED.contains(&name) && !consumed.contains(&i) => {
                let (group, text) = match &content.group {
                    Some(name) => {
                        let next = residue_groups.len();
                        let group = *residue_groups
                            .entry(name.to_ascii_lowercase())
                            .or_insert(next);
                        (Some(group), content.raw[name.len() + 1..].to_string())
                    }
                    None => (None, content.raw.clone()),
                };
                parsed.residue.lines.push(VCardLine { group, text });
            }
            _ => {}
        }
        let produced_after = parsed.emails.len() + parsed.phones.len() + parsed.addresses.len();
        if apple.is_some() && produced_after == produced_before {
            return Err(format!(
                "X-ABLabel labels a {} that carries no value, so the label has nothing to stay on",
                content.name
            ));
        }
    }
    // An empty FN from a rename or clear request explicitly sets an
    // empty name, even if the request echoes the old N.
    if !fn_seen {
        parsed.display_name = structured_name;
    }
    // A structured N the canonical serialization (the display name in
    // the family slot) would lose is kept, bound to the name it arrived
    // with. A cleared name binds nothing.
    if let (Some(value), Some(display)) = (n_value, parsed.display_name.as_ref())
        && value != derived_n(display)
    {
        parsed.residue.name = Some(VCardName {
            display_name: display.clone(),
            value,
        });
    }
    crate::fixture::check_single_primary("EMAIL", parsed.emails.iter().map(|e| e.primary))?;
    crate::fixture::check_single_primary("TEL", parsed.phones.iter().map(|p| p.primary))?;
    crate::fixture::check_single_primary("ADR", parsed.addresses.iter().map(|a| a.primary))?;
    Ok(parsed)
}

/// The properties the model stores. Everything else (bar the framing
/// lines) is residue.
const MODELLED: &[&str] = &[
    "UID", "FN", "N", "EMAIL", "TEL", "ORG", "TITLE", "ADR", "NOTE", "PHOTO", "REV",
];

/// Normalize vCard date-time spellings before validating the shared instant.
fn parse_revision(value: &str) -> Result<jiff::Timestamp, String> {
    let invalid = || "REV: expected a complete date-time with an explicit offset".to_string();
    let (date, time) = value.split_once('T').ok_or_else(invalid)?;
    let zone_start = time.find(['Z', '+', '-']).ok_or_else(invalid)?;
    let (time, zone) = time.split_at(zone_start);
    let (clock, fraction) = time
        .split_once(['.', ','])
        .map_or((time, String::new()), |(clock, digits)| {
            (clock, format!(".{digits}"))
        });
    let date_time = match (date.len(), clock.len()) {
        (8, 6)
            if date
                .bytes()
                .chain(clock.bytes())
                .all(|byte| byte.is_ascii_digit()) =>
        {
            format!(
                "{}-{}-{}T{}:{}:{}",
                &date[..4],
                &date[4..6],
                &date[6..],
                &clock[..2],
                &clock[2..4],
                &clock[4..],
            )
        }
        (10, 8) => format!("{date}T{clock}"),
        _ => return Err(invalid()),
    };
    let zone = match zone.as_bytes() {
        [b'+' | b'-', _, _] if zone.is_ascii() => format!("{zone}:00"),
        [b'+' | b'-', _, _, _, _] if zone.is_ascii() => {
            format!("{}:{}", &zone[..3], &zone[3..])
        }
        _ => zone.to_string(),
    };
    crate::timeutil::parse_wire_instant(&format!("{date_time}{fraction}{zone}"))
        .map_err(|err| format!("REV: {err}"))
}

/// Validate the framing and split the content lines. A resource holds
/// exactly one card: `BEGIN:VCARD` first, `END:VCARD` last, nothing
/// outside them, at most one `VERSION` (3.0 or 4.0; none reads as 3.0).
/// The body is also checked for characters XML 1.0 cannot carry, since
/// a multiget embeds the served card in a multistatus. Returns the
/// lines and whether the card is vCard 4.0, whose RFC 6868 parameter
/// escapes (`^n`, `^^`, `^'`) are decoded here.
fn frame(body: &str) -> Result<(Vec<ContentLine>, bool), String> {
    if let Some(c) = body.chars().find(|&c| {
        (c.is_control() && !matches!(c, '\t' | '\n' | '\r')) || matches!(c, '\u{fffe}' | '\u{ffff}')
    }) {
        return Err(format!(
            "the card carries {c:?}, which no XML multistatus can embed"
        ));
    }
    let mut lines = Vec::new();
    let mut version: Option<String> = None;
    let mut opened = false;
    let mut closed = false;
    for raw in unfold(body) {
        if raw.trim().is_empty() {
            continue;
        }
        let line = split_content_line(&raw)?;
        let bare = |v: &str| {
            line.group.is_none()
                && line.params.is_empty()
                && line.value.trim().eq_ignore_ascii_case(v)
        };
        if closed {
            return Err("content after END:VCARD; a resource holds one card".into());
        }
        match line.name.as_str() {
            "BEGIN" if !opened && bare("VCARD") => opened = true,
            "BEGIN" => {
                return Err("a second BEGIN; a resource holds exactly one card".into());
            }
            _ if !opened => return Err("the body must open with BEGIN:VCARD".into()),
            "END" if bare("VCARD") => closed = true,
            "END" => return Err(format!("END:{} does not close the card", line.value)),
            "VERSION" => {
                if line.group.is_some() || !line.params.is_empty() {
                    return Err("VERSION carries a group or parameter the card cannot keep".into());
                }
                let v = line.value.trim();
                if version.is_some() {
                    return Err("VERSION appears more than once".into());
                }
                if v != "3.0" && v != "4.0" {
                    return Err(format!("VERSION:{v} is not a vCard version the mock reads"));
                }
                version = Some(v.to_string());
            }
            _ => lines.push(line),
        }
    }
    if !closed {
        return Err("the card has no END:VCARD".into());
    }
    let v4 = version.as_deref() == Some("4.0");
    if v4 {
        for line in &mut lines {
            for (_, values) in &mut line.params {
                for v in values.iter_mut() {
                    *v = decode_caret(v);
                }
            }
        }
    }
    Ok((lines, v4))
}

/// RFC 6868 parameter value decoding (vCard 4.0).
fn decode_caret(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    let mut chars = v.chars();
    while let Some(c) = chars.next() {
        if c != '^' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('^') => out.push('^'),
            Some('\'') => out.push('"'),
            Some(other) => {
                out.push('^');
                out.push(other);
            }
            None => out.push('^'),
        }
    }
    out
}

/// Classify every group (case-insensitively). A group of only modelled
/// properties (the `itemN.ORG` / `itemN.TITLE` pairing) or of only
/// unmodelled ones (Apple's `item1.URL` + `item1.X-ABLabel`, kept
/// together as residue) is fine. Mixing the two is refused - the
/// residue is re-emitted under a group of its own, so its binding to a
/// modelled property could not survive - with one exception: an
/// `X-ABLabel` whose group holds exactly one `EMAIL` / `TEL` / `ADR` is
/// that entry's label. Returns target line -> label line, and the set
/// of label lines consumed that way.
fn classify_groups(
    lines: &[ContentLine],
) -> Result<(BTreeMap<usize, usize>, BTreeSet<usize>), String> {
    let mut groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (i, line) in lines.iter().enumerate() {
        if let Some(g) = &line.group {
            groups.entry(g.to_ascii_lowercase()).or_default().push(i);
        }
    }
    let mut label_for = BTreeMap::new();
    let mut consumed = BTreeSet::new();
    for (group, members) in &groups {
        let (modelled, unmodelled): (Vec<usize>, Vec<usize>) = members
            .iter()
            .partition(|&&i| MODELLED.contains(&lines[i].name.as_str()));
        if modelled.is_empty() || unmodelled.is_empty() {
            continue;
        }
        // A parameter on the label line would be lost with it.
        if let ([target], [label]) = (modelled.as_slice(), unmodelled.as_slice())
            && matches!(lines[*target].name.as_str(), "EMAIL" | "TEL" | "ADR")
            && lines[*label].name == "X-ABLABEL"
            && lines[*label].params.is_empty()
        {
            label_for.insert(*target, *label);
            consumed.insert(*label);
            continue;
        }
        return Err(format!(
            "group {group}: {} is grouped with {}, a binding the stored contact cannot keep",
            lines[unmodelled[0]].name, lines[modelled[0]].name
        ));
    }
    Ok((label_for, consumed))
}

/// Parameters a modelled property may carry; any other has no slot to
/// be stored in, so it is refused rather than dropped.
fn check_params(line: &ContentLine) -> Result<(), String> {
    let allowed: &[&str] = match line.name.as_str() {
        "EMAIL" | "TEL" | "ADR" => &["TYPE", "PREF"],
        "PHOTO" => &["ENCODING", "TYPE", "VALUE", "MEDIATYPE"],
        "REV" => &["VALUE"],
        _ => &[],
    };
    match line
        .params
        .iter()
        .find(|(k, _)| !allowed.contains(&k.as_str()))
    {
        Some((k, _)) => Err(format!(
            "{};{k}: the stored contact has no slot for this parameter",
            line.name
        )),
        None => Ok(()),
    }
}

/// The single-valued properties: a card carrying two that differ would
/// keep only one, so it is refused.
fn check_singletons(lines: &[ContentLine]) -> Result<(), String> {
    let mut seen: BTreeMap<&str, &str> = BTreeMap::new();
    for line in lines {
        if matches!(line.name.as_str(), "UID" | "FN" | "N" | "NOTE")
            && let Some(prev) = seen.insert(&line.name, &line.value)
            && prev != line.value
        {
            return Err(format!(
                "{} appears twice with different values; the contact holds one",
                line.name
            ));
        }
    }
    Ok(())
}

/// An Apple `X-ABLabel` value as a label: `_$!<Work>!$_` unwraps to
/// `work`, lowercased like a TYPE label. Refused when the canonical TYPE
/// serialization could not carry it back unchanged.
fn apple_label(line: &ContentLine) -> Result<String, String> {
    let text = unescape_text(&line.value);
    let inner = text
        .strip_prefix("_$!<")
        .and_then(|t| t.strip_suffix(">!$_"))
        .unwrap_or(&text);
    let label = inner.to_ascii_lowercase();
    if label.is_empty()
        || label != label.trim()
        || label.contains([',', '"'])
        || label.chars().any(char::is_control)
        || label == "pref"
        || label == "internet"
    {
        return Err(format!(
            "X-ABLabel {:?} cannot be stored as a label that reads back the same",
            line.value
        ));
    }
    Ok(label)
}

/// Combine an entry's TYPE label with its Apple label: they must agree
/// when both are present (one slot cannot hold two labels).
fn merge_label(
    label: Option<String>,
    apple: Option<String>,
    prop: &str,
) -> Result<Option<String>, String> {
    match (label, apple) {
        (Some(t), Some(a)) if t != a => Err(format!(
            "{prop}: TYPE label {t:?} and X-ABLabel {a:?} disagree; the entry holds one label"
        )),
        (t, a) => Ok(a.or(t)),
    }
}

/// The consumer's display name for an FN-less card: prefix, given,
/// additional, family, suffix, non-empty components space-joined.
fn display_name_from_n(value: &str) -> String {
    let parts = split_components(value);
    let get = |i: usize| parts.get(i).map(String::as_str).unwrap_or_default();
    [get(3), get(1), get(2), get(0), get(4)]
        .into_iter()
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// The `N` value the serializer derives from a display name.
fn derived_n(display: &str) -> String {
    format!("{};;;;", escape_text(display))
}

/// The `N` value a GET serves for `contact`: the stored structured name
/// while the contact still carries the display name it arrived with,
/// else the derived one.
pub(crate) fn served_n(contact: &Contact) -> String {
    match &contact.vcard.name {
        Some(n) if contact.display_name.as_deref() == Some(n.display_name.as_str()) => {
            n.value.clone()
        }
        _ => derived_n(contact.display_name.as_deref().unwrap_or("")),
    }
}

/// The label (TYPE values other than `PREF` / `INTERNET`, lowercased,
/// comma-joined) and the preference (`TYPE=PREF` or `PREF=1`). A `PREF`
/// rank other than 1 cannot be held by the boolean model: refused.
fn label_and_pref(line: &ContentLine, prop: &str) -> Result<(Option<String>, bool), String> {
    let mut primary = false;
    for rank in line.param_values("PREF") {
        if rank.trim() != "1" {
            return Err(format!(
                "{prop};PREF={rank}: only PREF=1 (the preferred entry) can be stored"
            ));
        }
        primary = true;
    }
    let mut labels: Vec<String> = Vec::new();
    for value in line.param_values("TYPE") {
        // A comma inside one TYPE token (`TYPE="work,PREF"`) would be
        // served as two tokens and read back differently.
        if value.contains(['"', ',']) || value.chars().any(char::is_control) {
            return Err(format!(
                "{prop};TYPE={value:?}: a label the stored card could not serve back unchanged"
            ));
        }
        let lower = value.trim().to_ascii_lowercase();
        if lower == "pref" {
            primary = true;
        } else if !lower.is_empty() && lower != "internet" && !labels.contains(&lower) {
            labels.push(lower);
        }
    }
    let label = (!labels.is_empty()).then(|| labels.join(","));
    Ok((label, primary))
}

fn parse_adr(line: &ContentLine) -> Result<Option<ContactAddress>, String> {
    let parts = split_components(&line.value);
    if parts.len() > 7 {
        return Err(format!("ADR {:?}: more than seven components", line.value));
    }
    let get = |i: usize| parts.get(i).cloned().filter(|s| !s.is_empty());
    if get(0).is_some() {
        return Err("ADR: the post-office box component cannot be stored".into());
    }
    if get(1).is_some() {
        return Err("ADR: the extended-address component cannot be stored".into());
    }
    let (label, primary) = label_and_pref(line, "ADR")?;
    let address = ContactAddress {
        label,
        formatted: None,
        street: get(2),
        locality: get(3),
        region: get(4),
        postal_code: get(5),
        country: get(6),
        primary,
    };
    // An ADR of only empty components carries nothing to store.
    Ok((!address.is_formatted_only()).then_some(address))
}

/// A `PHOTO` line. Inline is `ENCODING=b` (or `base64`, or
/// `VALUE=binary`). The CardDAV surface allows at most one binary hint,
/// even when two hints agree. RFC 2426 §3.1.4 uses `TYPE` for the binary
/// image format. RFC 6350 §§5.7 and 6.2.4 use `MEDIATYPE` to describe a
/// URI resource, and a `data:` URI can carry its own media type. The
/// sync client writes binary with an optional `TYPE` in vCard 3.0 and a
/// `data:` URI in vCard 4.0, so it needs no combined form. A URI photo
/// has no storage slot for a separate media-type hint.
fn parse_photo(line: &ContentLine) -> Result<ContactPhoto, String> {
    if let Some(enc) = line
        .param_values("ENCODING")
        .find(|v| !(v.eq_ignore_ascii_case("b") || v.eq_ignore_ascii_case("base64")))
    {
        return Err(format!("PHOTO;ENCODING={enc}: only base64 is stored"));
    }
    if let Some(value) = line
        .param_values("VALUE")
        .find(|v| !(v.eq_ignore_ascii_case("binary") || v.eq_ignore_ascii_case("uri")))
    {
        return Err(format!("PHOTO;VALUE={value}: only uri or binary is stored"));
    }
    let hints: Vec<&String> = line
        .param_values("TYPE")
        .chain(line.param_values("MEDIATYPE"))
        .collect();
    let encoded = line.param_values("ENCODING").next().is_some();
    let uri = line
        .param_values("VALUE")
        .any(|v| v.eq_ignore_ascii_case("uri"));
    if encoded && uri {
        return Err("PHOTO: VALUE=uri with an ENCODING is contradictory".into());
    }
    let inline = encoded
        || line
            .param_values("VALUE")
            .any(|v| v.eq_ignore_ascii_case("binary"));
    if inline {
        if hints.len() > 1 {
            return Err("PHOTO: more than one media type; the photo holds one".into());
        }
        let data = crate::b64::decode(&line.value)
            .filter(|d| !d.is_empty())
            .ok_or_else(|| "PHOTO: inline value is not valid base64".to_string())?;
        let media_type = match hints.first() {
            Some(hint) if !hint.contains('/') => format!("image/{hint}"),
            Some(hint) => (*hint).clone(),
            None => ContactPhoto::sniff(&data)
                .unwrap_or("application/octet-stream")
                .to_string(),
        };
        return ContactPhoto::inline(data, &media_type).map_err(|e| format!("PHOTO: {e}"));
    }
    if !hints.is_empty() {
        return Err("PHOTO: a media-type hint on a URI photo has no slot to be stored in".into());
    }
    // A URI value carries no escapes; unescaping tolerates writers that
    // TEXT-escaped it anyway (a literal backslash is not a URI char).
    ContactPhoto::from_uri(unescape_text(&line.value).trim()).map_err(|e| format!("PHOTO: {e}"))
}

/// Unfold physical lines: a line starting with SPACE or TAB is a
/// continuation of the previous logical line (RFC 6350 §3.2), with one
/// leading WSP removed.
fn unfold(body: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in body.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if (line.starts_with(' ') || line.starts_with('\t'))
            && let Some(last) = out.last_mut()
        {
            last.push_str(&line[1..]);
        } else {
            out.push(line.to_string());
        }
    }
    out
}

/// Split `[group.]NAME[;param]*:value`, honouring quoted parameter
/// values (which may hold `:` `;` `,`) and comma-separated value lists.
fn split_content_line(line: &str) -> Result<ContentLine, String> {
    let name_end = line
        .find([';', ':'])
        .ok_or_else(|| format!("vCard line {line:?} has no ':' separator"))?;
    let raw_name = &line[..name_end];
    if raw_name.is_empty() {
        return Err(format!("vCard line {line:?} has no property name"));
    }
    let (group, name) = match raw_name.rsplit_once('.') {
        Some((g, n)) => (Some(g.to_string()), n),
        None => (None, raw_name),
    };
    let mut rest = &line[name_end..];
    let mut params: Vec<(String, Vec<String>)> = Vec::new();
    while let Some(stripped) = rest.strip_prefix(';') {
        rest = stripped;
        let key_end = rest
            .find(['=', ';', ':'])
            .ok_or_else(|| format!("vCard line {line:?}: parameter has no delimiter"))?;
        let key = rest[..key_end].to_ascii_uppercase();
        if rest.as_bytes()[key_end] != b'=' {
            rest = &rest[key_end..];
            if !key.is_empty() {
                params.push(("TYPE".to_string(), vec![key]));
            }
            continue;
        }
        rest = &rest[key_end + 1..];
        let mut values = Vec::new();
        loop {
            if let Some(q) = rest.strip_prefix('"') {
                let (v, after) = q
                    .split_once('"')
                    .ok_or_else(|| format!("vCard line {line:?}: unterminated quoted parameter"))?;
                values.push(v.to_string());
                rest = after;
            } else {
                let end = rest
                    .find([',', ';', ':'])
                    .ok_or_else(|| format!("vCard line {line:?}: parameter has no delimiter"))?;
                values.push(rest[..end].to_string());
                rest = &rest[end..];
            }
            match rest.strip_prefix(',') {
                Some(r) => rest = r,
                None => break,
            }
        }
        params.push((key, values));
    }
    let value = rest
        .strip_prefix(':')
        .ok_or_else(|| format!("vCard line {line:?} has no value"))?;
    Ok(ContentLine {
        raw: line.to_string(),
        group,
        name: name.to_ascii_uppercase(),
        params,
        value: value.to_string(),
    })
}

/// Text values of the served card, grouped by property occurrence.
pub(super) fn search_values(body: &str) -> Option<Vec<(String, Vec<String>)>> {
    unfold(body)
        .into_iter()
        .filter(|line| !line.is_empty())
        .map(|line| {
            let line = split_content_line(&line).ok()?;
            let values = match line.name.as_str() {
                "N" | "ADR" | "ORG" => split_components(&line.value),
                "NICKNAME" | "CATEGORIES" => split_values(&line.value, ','),
                _ => vec![unescape_text(&line.value)],
            };
            Some((line.name, values))
        })
        .collect()
}

/// Split a structured value on unescaped `;`, unescaping each component.
fn split_components(value: &str) -> Vec<String> {
    split_values(value, ';')
}

fn split_values(value: &str, delimiter: char) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut escaped = false;
    for ch in value.chars() {
        if escaped {
            current.push('\\');
            current.push(ch);
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == delimiter {
            out.push(unescape_text(&current));
            current.clear();
        } else {
            current.push(ch);
        }
    }
    if escaped {
        current.push('\\');
    }
    out.push(unescape_text(&current));
    out
}

fn unescape_text(value: &str) -> String {
    let mut out = String::new();
    let mut escaped = false;
    for ch in value.chars() {
        if escaped {
            match ch {
                'n' | 'N' => out.push('\n'),
                '\\' | ';' | ',' => out.push(ch),
                other => {
                    out.push('\\');
                    out.push(other);
                }
            }
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else {
            out.push(ch);
        }
    }
    if escaped {
        out.push('\\');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contact(id: &str) -> Contact {
        Contact {
            created_at: None,
            updated_at: None,
            id: id.to_string(),
            account_id: "acct".to_string(),
            folder_id: "book".to_string(),
            display_name: Some("Ada Lovelace".to_string()),
            name_parts: None,
            emails: vec![ContactEmail {
                address: "ada@example.test".to_string(),
                ..Default::default()
            }],
            phones: vec![ContactPhone {
                number: "+123".to_string(),
                kind: Some("mobile".to_string()),
                primary: false,
            }],
            organizations: vec![ContactOrganization {
                name: Some("Analytical Engines".to_string()),
                title: Some("Programmer".to_string()),
                department: None,
            }],
            addresses: Vec::new(),
            notes: Some("first algorithm".to_string()),
            photo: None,
            groups: Vec::new(),
            malformed_vcard: false,
            vcard: VCardResidue::default(),
        }
    }

    #[test]
    fn serialize_then_parse_round_trips_enriched_fields() {
        let c = contact("ada");
        let body = contact_to_vcard(&c);
        assert!(body.contains("FN:Ada Lovelace"));
        assert!(body.contains("EMAIL:ada@example.test"));
        assert!(body.contains("TEL;TYPE=mobile:+123"));
        assert!(body.contains("ORG:Analytical Engines\r\n"));
        assert!(body.contains("TITLE:Programmer"));
        assert!(body.contains("NOTE:first algorithm"));

        let parsed = parse_vcard(&body).unwrap();
        assert_eq!(parsed.uid.as_deref(), Some("ada"));
        assert_eq!(parsed.display_name.as_deref(), Some("Ada Lovelace"));
        assert_eq!(parsed.emails, c.emails);
        assert_eq!(parsed.phones, c.phones);
        assert_eq!(parsed.organizations, c.organizations);
        assert_eq!(parsed.notes.as_deref(), Some("first algorithm"));
        assert!(parsed.photo.is_none());
    }

    #[test]
    fn labels_preference_orgs_addresses_and_photo_round_trip() {
        let mut c = contact("ada");
        c.emails = vec![
            ContactEmail {
                address: "w@example.test".into(),
                label: Some("work".into()),
                primary: true,
                ..Default::default()
            },
            ContactEmail {
                address: "h@example.test".into(),
                label: Some("home".into()),
                ..Default::default()
            },
        ];
        c.phones[0].primary = true;
        c.organizations = vec![
            ContactOrganization {
                name: Some("Acme; Inc".into()),
                title: Some("Engineer".into()),
                department: Some("R&D".into()),
            },
            ContactOrganization {
                title: Some("Author".into()),
                ..Default::default()
            },
        ];
        c.addresses = vec![ContactAddress {
            label: Some("home".into()),
            street: Some("1 Main St\nUnit 2".into()),
            locality: Some("Town".into()),
            country: Some("UK".into()),
            primary: true,
            ..Default::default()
        }];
        c.photo =
            Some(ContactPhoto::inline(vec![0xff, 0xd8, 0xff, 1, 2, 3], "IMAGE/JPEG").unwrap());
        let body = contact_to_vcard(&c);
        assert!(
            body.contains("EMAIL;TYPE=work,PREF:w@example.test"),
            "{body}"
        );
        assert!(body.contains("TEL;TYPE=mobile,PREF:+123"), "{body}");
        assert!(body.contains("item1.ORG:Acme\\; Inc;R&D\r\n"), "{body}");
        assert!(body.contains("item1.TITLE:Engineer"), "{body}");
        assert!(body.contains("item2.TITLE:Author"), "{body}");
        assert!(
            body.contains("ADR;TYPE=home,PREF:;;1 Main St\\nUnit 2;Town;;;UK"),
            "{body}"
        );
        assert!(body.contains("PHOTO;ENCODING=b;TYPE=JPEG:"), "{body}");
        let parsed = parse_vcard(&body).unwrap();
        assert_eq!(parsed.emails, c.emails);
        assert_eq!(parsed.phones, c.phones);
        assert_eq!(parsed.organizations, c.organizations);
        assert_eq!(parsed.addresses, c.addresses);
        assert_eq!(parsed.photo, c.photo);
    }

    #[test]
    fn parser_reads_grouped_and_quoted_parameter_shapes() {
        let body = "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Ada\r\n\
            item1.EMAIL;TYPE=INTERNET;TYPE=work;TYPE=PREF:a@example.test\r\n\
            EMAIL;PREF=1;TYPE=\"a:b\":b@example.test\r\n\
            TEL;WORK;VOICE:+1\r\n\
            ORG:Acme;Lab\r\nTITLE:Boss\r\nTITLE:Author\r\n\
            standalone.TITLE:Poet\r\n\
            PHOTO;VALUE=URI:https://example.test/a.jpg\r\nEND:VCARD\r\n";
        let err = parse_vcard(body).unwrap_err();
        assert!(err.contains("EMAIL"), "{err}");
        let body = body.replace("EMAIL;PREF=1;", "EMAIL;");
        let p = parse_vcard(&body).unwrap();
        assert_eq!(p.emails[0].label.as_deref(), Some("work"));
        assert!(p.emails[0].primary);
        assert_eq!(p.emails[1].label.as_deref(), Some("a:b"));
        assert_eq!(p.phones[0].kind.as_deref(), Some("work,voice"));
        assert_eq!(p.organizations.len(), 3);
        assert_eq!(p.organizations[0].department.as_deref(), Some("Lab"));
        assert_eq!(p.organizations[0].title.as_deref(), Some("Boss"));
        assert_eq!(p.organizations[1].name, None);
        assert_eq!(p.organizations[1].title.as_deref(), Some("Author"));
        assert_eq!(p.organizations[2].title.as_deref(), Some("Poet"));
        assert_eq!(
            p.photo,
            Some(ContactPhoto::Uri("https://example.test/a.jpg".into()))
        );
    }

    #[test]
    fn parser_refuses_what_the_model_cannot_hold() {
        let wrap = |l: &str| format!("BEGIN:VCARD\r\nFN:A\r\n{l}\r\nEND:VCARD\r\n");
        for line in [
            "ADR:PO 1;;St;;;;",
            "ADR:;Suite;St;;;;",
            "ORG:A;B;C",
            "EMAIL;PREF=2:a@x.test",
            "PHOTO;ENCODING=b;TYPE=PNG:!!!",
            "PHOTO:data:image/png;base64,!!!",
            "PHOTO;ENCODING=b;TYPE=image/:YQ==",
            "PHOTO;ENCODING=b;TYPE=image/png/extra:YQ==",
            "PHOTO;VALUE=uri:data:image/png;charset=utf-8;base64,YQ==",
        ] {
            assert!(parse_vcard(&wrap(line)).is_err(), "{line}");
        }
        let two = "TEL;TYPE=PREF:+1\r\nTEL;PREF=1:+2";
        assert!(parse_vcard(&wrap(two)).is_err());
    }

    #[test]
    fn long_lines_fold_and_unfold() {
        let mut c = contact("ada");
        c.notes = Some("x".repeat(300));
        let body = contact_to_vcard(&c);
        assert!(body.split("\r\n").all(|l| l.len() <= 75));
        assert_eq!(parse_vcard(&body).unwrap().notes, c.notes);
    }

    #[test]
    fn malformed_body_has_unterminated_quote() {
        let mut c = contact("bad");
        c.malformed_vcard = true;
        let body = contact_to_vcard(&c);
        // Opening quote with no closing quote before the line ends.
        assert!(body.contains("EMAIL;TYPE=\"unterminated:"));
        assert_eq!(body.matches('"').count(), 1);
    }
}
