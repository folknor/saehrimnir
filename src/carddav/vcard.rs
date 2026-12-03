//! vCard 3.0 projection for the CardDAV mock.
//!
//! Emits a vCard 3.0 body from a fixture [`Contact`] on the read path
//! (`GET` / `REPORT`), and parses a written body on `PUT` into the
//! fields the model stores, refusing (rather than dropping) any value
//! the model cannot hold.
//!
//! bifrost's own vCard projection (`crates/carddav/src/vcard.rs`)
//! reads `FN` / `N` / `EMAIL` / `TEL` / `ORG` / `TITLE` / `ADR` /
//! `NOTE` / `PHOTO`, so the serializer emits exactly those. The rules:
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
//! - `PHOTO` is `ENCODING=b;TYPE=<SUBTYPE>` inline, or `VALUE=uri`.
//!
//! Deliberate malformed affordance: a contact flagged
//! `malformed_vcard` serializes to a body carrying an unterminated
//! quoted parameter, which bifrost's tokenizer rejects (missing closing
//! quote). bifrost then records the resource id in `Page::failed_ids`
//! rather than treating the absence as a deletion.

use crate::fixture::{
    Contact, ContactAddress, ContactEmail, ContactOrganization, ContactPhone, ContactPhoto,
};

/// Serialize a fixture [`Contact`] into a vCard 3.0 body (CRLF line
/// endings, lines folded at 75 octets, RFC 6350 escaping on text
/// values). When `contact.malformed_vcard` is set, the body is
/// deliberately unparseable so bifrost routes the resource to
/// `failed_ids`.
pub(crate) fn contact_to_vcard(contact: &Contact) -> String {
    if contact.malformed_vcard {
        return malformed_vcard(contact);
    }
    let mut out = String::new();
    push_line(&mut out, "BEGIN:VCARD");
    push_line(&mut out, "VERSION:3.0");
    push_line(&mut out, &format!("UID:{}", escape_text(&contact.id)));
    let display = contact.display_name.as_deref().unwrap_or("");
    push_line(&mut out, &format!("FN:{}", escape_text(display)));
    // N is mandatory in vCard 3.0; put the whole display name in the
    // family-name slot so a 3.0-strict parser accepts the card.
    push_line(&mut out, &format!("N:{};;;;", escape_text(display)));
    for email in &contact.emails {
        push_line(
            &mut out,
            &format!(
                "EMAIL{}:{}",
                type_params(email.label.as_deref(), email.primary),
                escape_text(&email.address)
            ),
        );
    }
    for phone in &contact.phones {
        push_line(
            &mut out,
            &format!(
                "TEL{}:{}",
                type_params(phone.kind.as_deref(), phone.primary),
                escape_text(&phone.number)
            ),
        );
    }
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
    push_line(&mut out, "END:VCARD");
    out
}

/// A body bifrost cannot tokenize: the EMAIL parameter opens a quoted
/// value that is never closed, which bifrost's `split_content_line`
/// rejects with "missing a closing quote".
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
    match photo {
        ContactPhoto::Inline { data, media_type } => {
            let subtype = media_type
                .rsplit_once('/')
                .map_or(media_type.as_str(), |(_, s)| s)
                .to_ascii_uppercase();
            format!(
                "PHOTO;ENCODING=b;TYPE={}:{}",
                escape_param(&subtype),
                crate::ews::xml::base64_standard(data)
            )
        }
        // A URI value is not TEXT: no escaping.
        ContactPhoto::Uri(uri) => format!("PHOTO;VALUE=uri:{uri}"),
    }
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
}

/// One unfolded content line.
struct ContentLine {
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
    let mut parsed = ParsedVCard::default();
    let mut structured_name: Option<String> = None;
    // Organization pairing state: the group each organization came
    // from, and the index of the last ungrouped ORG.
    let mut org_groups: Vec<Option<String>> = Vec::new();
    let mut last_ungrouped_org: Option<usize> = None;

    for line in unfold(body) {
        if line.trim().is_empty() {
            continue;
        }
        let content = split_content_line(&line)?;
        let text = unescape_text(&content.value);
        match content.name.as_str() {
            "UID" if !text.is_empty() => parsed.uid = Some(text),
            "FN" if !text.is_empty() => parsed.display_name = Some(text),
            "N" if !content.value.is_empty() => {
                let family = split_components(&content.value)
                    .into_iter()
                    .next()
                    .unwrap_or_default();
                if !family.is_empty() {
                    structured_name = Some(family);
                }
            }
            "EMAIL" if !text.is_empty() => {
                let (label, primary) = label_and_pref(&content, "EMAIL")?;
                parsed.emails.push(ContactEmail {
                    address: text,
                    label,
                    primary,
                    ..Default::default()
                });
            }
            "TEL" if !text.is_empty() => {
                let (kind, primary) = label_and_pref(&content, "TEL")?;
                parsed.phones.push(ContactPhone {
                    number: text,
                    kind,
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
                if let Some(address) = parse_adr(&content)? {
                    parsed.addresses.push(address);
                }
            }
            "NOTE" if !text.is_empty() => parsed.notes = Some(text),
            "PHOTO" if !content.value.is_empty() => {
                if parsed.photo.is_some() {
                    return Err("PHOTO: the contact holds one photo; the card carries more".into());
                }
                parsed.photo = Some(parse_photo(&content)?);
            }
            _ => {}
        }
    }
    if parsed.display_name.is_none() {
        parsed.display_name = structured_name;
    }
    crate::fixture::check_single_primary("EMAIL", parsed.emails.iter().map(|e| e.primary))?;
    crate::fixture::check_single_primary("TEL", parsed.phones.iter().map(|p| p.primary))?;
    crate::fixture::check_single_primary("ADR", parsed.addresses.iter().map(|a| a.primary))?;
    Ok(parsed)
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

fn parse_photo(line: &ContentLine) -> Result<ContactPhoto, String> {
    let inline = line
        .param_values("ENCODING")
        .any(|v| v.eq_ignore_ascii_case("b") || v.eq_ignore_ascii_case("base64"))
        || line
            .param_values("VALUE")
            .any(|v| v.eq_ignore_ascii_case("binary"));
    if inline {
        let data = crate::fixture::base64_decode_standard(&line.value)
            .filter(|d| !d.is_empty())
            .ok_or_else(|| "PHOTO: inline value is not valid base64".to_string())?;
        let media_type = line
            .param_values("TYPE")
            .chain(line.param_values("MEDIATYPE"))
            .next()
            .map(|t| {
                let t = t.to_ascii_lowercase();
                if t.contains('/') {
                    t
                } else {
                    format!("image/{t}")
                }
            })
            .or_else(|| ContactPhoto::sniff(&data).map(str::to_string))
            .unwrap_or_else(|| "application/octet-stream".to_string());
        return Ok(ContactPhoto::Inline { data, media_type });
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
        group,
        name: name.to_ascii_uppercase(),
        params,
        value: value.to_string(),
    })
}

/// Split a structured value on unescaped `;`, unescaping each component.
fn split_components(value: &str) -> Vec<String> {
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
        } else if ch == ';' {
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
            id: id.to_string(),
            account_id: "acct".to_string(),
            folder_id: "book".to_string(),
            display_name: Some("Ada Lovelace".to_string()),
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
        c.photo = Some(ContactPhoto::Inline {
            data: vec![0xff, 0xd8, 0xff, 1, 2, 3],
            media_type: "image/jpeg".into(),
        });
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
    fn parser_reads_bifrost_shapes() {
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
