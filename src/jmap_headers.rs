//! RFC 8621 §4.1.3 custom header properties on `Email/get`:
//! `header:{name}[:as{Form}][:all]`.
//!
//! Every value is read out of the ASSEMBLED message's header block - the
//! same bytes IMAP `BODY[HEADER]` and the `blob-<id>` download serve - so
//! a header property can never disagree with the wire. For an ordinary
//! fixture email that block is rendered from the canonical fields; for a
//! `body_raw_bytes` / raw-delivery email it is the raw block verbatim
//! (while the convenience properties `from`, `subject`, ... stay
//! canonical: the documented raw-bytes escape hatch in
//! `reference/fixture-format.md`).
//!
//! Only header properties the request NAMES are served; the mock emits
//! none unprompted. Each one is validated up front (syntax, known form,
//! and the form being permitted for that header by §4.1.2), so a bad
//! request is `invalidArguments` even when `ids` is empty.

use serde_json::{Map, Value, json};

/// One requested header property.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HeaderProperty {
    /// The property name exactly as requested; it is the response key.
    key: String,
    /// Header field name, compared case-insensitively.
    name: String,
    form: Form,
    all: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Form {
    Raw,
    Text,
    Addresses,
    GroupedAddresses,
    MessageIds,
    Date,
    Urls,
}

/// Header fields RFC 5322 / RFC 2369 define, each with the parsed forms
/// §4.1.2 permits on it (`Raw` is permitted everywhere). A field not
/// listed here may be requested in any form.
const DEFINED: &[(&str, &[Form])] = &[
    ("Subject", &[Form::Text]),
    ("Comments", &[Form::Text]),
    ("Keywords", &[Form::Text]),
    ("From", &[Form::Addresses, Form::GroupedAddresses]),
    ("Sender", &[Form::Addresses, Form::GroupedAddresses]),
    ("Reply-To", &[Form::Addresses, Form::GroupedAddresses]),
    ("To", &[Form::Addresses, Form::GroupedAddresses]),
    ("Cc", &[Form::Addresses, Form::GroupedAddresses]),
    ("Bcc", &[Form::Addresses, Form::GroupedAddresses]),
    ("Resent-From", &[Form::Addresses, Form::GroupedAddresses]),
    ("Resent-Sender", &[Form::Addresses, Form::GroupedAddresses]),
    ("Resent-To", &[Form::Addresses, Form::GroupedAddresses]),
    ("Resent-Cc", &[Form::Addresses, Form::GroupedAddresses]),
    ("Resent-Bcc", &[Form::Addresses, Form::GroupedAddresses]),
    ("Message-ID", &[Form::MessageIds]),
    ("In-Reply-To", &[Form::MessageIds]),
    ("References", &[Form::MessageIds]),
    ("Resent-Message-ID", &[Form::MessageIds]),
    ("Date", &[Form::Date]),
    ("Resent-Date", &[Form::Date]),
    ("Return-Path", &[]),
    ("Received", &[]),
    ("List-Help", &[Form::Urls]),
    ("List-Unsubscribe", &[Form::Urls]),
    ("List-Subscribe", &[Form::Urls]),
    ("List-Post", &[Form::Urls]),
    ("List-Owner", &[Form::Urls]),
    ("List-Archive", &[Form::Urls]),
];

fn form_permitted(name: &str, form: Form) -> bool {
    if form == Form::Raw {
        return true;
    }
    match DEFINED.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)) {
        Some((_, forms)) => forms.contains(&form),
        None => true,
    }
}

fn invalid(description: impl Into<String>) -> Value {
    let description: String = description.into();
    json!({ "type": "invalidArguments", "description": description })
}

/// Parse one `header:` property name. `None` when `prop` is not a
/// header property at all; `Some(Err)` when it is one but malformed or
/// names a form §4.1.2 forbids on that header.
fn parse_property(prop: &str) -> Option<Result<HeaderProperty, Value>> {
    let rest = prop.strip_prefix("header:")?;
    let mut parts: Vec<&str> = rest.split(':').collect();
    let all = parts.last().is_some_and(|p| *p == "all") && parts.len() > 1;
    if all {
        parts.pop();
    }
    let (name, form) = match parts.as_slice() {
        [name] => (*name, Form::Raw),
        [name, form] => {
            let form = match *form {
                "asRaw" => Form::Raw,
                "asText" => Form::Text,
                "asAddresses" => Form::Addresses,
                "asGroupedAddresses" => Form::GroupedAddresses,
                "asMessageIds" => Form::MessageIds,
                "asDate" => Form::Date,
                "asURLs" => Form::Urls,
                other => {
                    return Some(Err(invalid(format!(
                        "property {prop:?}: unknown header form {other:?}"
                    ))));
                }
            };
            (*name, form)
        }
        _ => {
            return Some(Err(invalid(format!(
                "property {prop:?}: expected header:{{name}}[:as{{Form}}][:all]"
            ))));
        }
    };
    // RFC 5322 field-name: printable US-ASCII except colon.
    if name.is_empty() || !name.bytes().all(|b| (33..=126).contains(&b) && b != b':') {
        return Some(Err(invalid(format!(
            "property {prop:?}: invalid header field name"
        ))));
    }
    if !form_permitted(name, form) {
        return Some(Err(invalid(format!(
            "property {prop:?}: that form is not permitted on the {name} header (RFC 8621 section 4.1.2)"
        ))));
    }
    Some(Ok(HeaderProperty {
        key: prop.to_string(),
        name: name.to_string(),
        form,
        all,
    }))
}

/// The header properties `args.properties` names. A missing or `null`
/// list names none. A `properties` that is not an array of strings is
/// `invalidArguments`, as is any malformed or forbidden header property.
/// The other (standard) property names are accepted and not projected:
/// `Email/get` always emits its full standard set.
pub(crate) fn requested(args: &Value) -> Result<Vec<HeaderProperty>, Value> {
    let list = match args.get("properties") {
        None | Some(Value::Null) => return Ok(vec![]),
        Some(Value::Array(list)) => list,
        Some(_) => return Err(invalid("properties must be an array of strings or null")),
    };
    let mut out = Vec::new();
    for v in list {
        let Some(prop) = v.as_str() else {
            return Err(invalid("properties must be an array of strings or null"));
        };
        if let Some(parsed) = parse_property(prop) {
            out.push(parsed?);
        }
    }
    Ok(out)
}

/// Header fields an `Email/set` create may not name as a `header:*`
/// property. The first group has a convenience property the mock stores
/// in a structured slot (`sender` included: it is kept as a field but
/// spelled through its convenience property), so accepting the header
/// form as well would give one header two stores that could disagree;
/// raw carried fields are handled by the draft replacement path before
/// this encoder. `MIME-Version` is
/// emitted by the message assembler. `Content-*` is refused by RFC 8621
/// section 4.6 on the top-level Email.
const CREATE_REFUSED: &[&str] = &[
    "From",
    "Sender",
    "To",
    "Cc",
    "Bcc",
    "Reply-To",
    "Subject",
    "Date",
    "Message-ID",
    "In-Reply-To",
    "References",
    "MIME-Version",
];

/// Draft replacements carry these message fields in raw form. Decode
/// into the same slots used by the corresponding compose properties.
type CarriedProperty = (&'static str, fn(&str) -> Value);

pub(crate) fn carried_property(prop: &str) -> Option<CarriedProperty> {
    let name = prop.strip_prefix("header:")?;
    let (_, key, form) = [
        ("From", "from", Form::Addresses),
        ("Sender", "sender", Form::Addresses),
        ("To", "to", Form::Addresses),
        ("Cc", "cc", Form::Addresses),
        ("Bcc", "bcc", Form::Addresses),
        ("Reply-To", "replyTo", Form::Addresses),
        ("Subject", "subject", Form::Text),
        ("In-Reply-To", "inReplyTo", Form::MessageIds),
        ("References", "references", Form::MessageIds),
    ]
    .into_iter()
    .find(|(field, _, _)| name.eq_ignore_ascii_case(field))?;
    Some((
        key,
        match form {
            Form::Addresses => addresses,
            Form::Text => |raw| Value::String(text(raw)),
            _ => message_ids,
        },
    ))
}

/// One `header:*` property of an `Email/set` create, encoded into the
/// field instances it stands for: `(name, raw value)`, the raw value
/// carrying its leading whitespace. `None` when `prop` is not a header
/// property. An error is the description of an `invalidProperties`
/// naming `prop`.
///
/// Without `:all` the value is one instance (or none, for `null`); with
/// it, an array of instances. Each form encodes its JMAP value back to
/// header text (RFC 8621 section 4.1.2), so reading the property back
/// in the same form returns the value written.
pub(crate) fn encode_create(
    prop: &str,
    value: &Value,
) -> Option<Result<(String, Vec<String>), String>> {
    let parsed = match parse_property(prop)? {
        Ok(p) => p,
        Err(err) => {
            let why = err["description"].as_str().unwrap_or("invalid").to_string();
            return Some(Err(why));
        }
    };
    if parsed.name.len() >= 8 && parsed.name[..8].eq_ignore_ascii_case("Content-") {
        return Some(Err(format!(
            "{prop}: Content-* header fields belong on body parts, not the Email (RFC 8621 section 4.6)"
        )));
    }
    if let Some(refused) = CREATE_REFUSED
        .iter()
        .find(|n| n.eq_ignore_ascii_case(&parsed.name))
    {
        return Some(Err(if *refused == "MIME-Version" {
            format!("{prop}: MIME-Version is set by the server")
        } else {
            format!(
                "{prop}: the mock stores {refused} through its convenience property; set that instead"
            )
        }));
    }
    let instances: Vec<&Value> = if parsed.all {
        match value {
            Value::Array(items) => items.iter().collect(),
            Value::Null => vec![],
            _ => return Some(Err(format!("{prop}: an :all value must be an array"))),
        }
    } else if value.is_null() {
        vec![]
    } else {
        vec![value]
    };
    let mut out = Vec::with_capacity(instances.len());
    for v in instances {
        match encode(v, parsed.form) {
            Ok(raw) => out.push(raw),
            Err(why) => return Some(Err(format!("{prop}: {why}"))),
        }
    }
    Some(Ok((parsed.name, out)))
}

/// Whether `raw` is safe as a header field value: no NUL, and every CR
/// or LF is part of a CRLF fold (CRLF followed by space or tab), so a
/// value cannot end its field and start another.
pub(crate) fn safe_raw_value(raw: &str) -> bool {
    let b = raw.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            0 => return false,
            b'\r' => {
                if b.get(i + 1) != Some(&b'\n') || !matches!(b.get(i + 2), Some(b' ' | b'\t')) {
                    return false;
                }
                i += 2;
            }
            b'\n' => return false,
            _ => {}
        }
        i += 1;
    }
    true
}

/// A text value with no line breaks at all, for structured pieces
/// (display names, addresses, message ids) where a fold has no meaning.
fn single_line(s: &str) -> Result<&str, String> {
    if s.contains(['\r', '\n', '\0']) {
        Err(format!("{s:?} contains a line break"))
    } else {
        Ok(s)
    }
}

/// RFC 2047 encoded word for non-ASCII text, the text itself otherwise.
fn encode_text(s: &str) -> String {
    if s.is_ascii() {
        s.to_string()
    } else {
        format!("=?UTF-8?B?{}?=", crate::b64::encode(s.as_bytes()))
    }
}

/// One `EmailAddress` (`{ name, email }`) as header text.
fn encode_mailbox(v: &Value) -> Result<String, String> {
    let email = single_line(
        v.get("email")
            .and_then(Value::as_str)
            .ok_or("an EmailAddress needs a string email")?,
    )?;
    if email.contains(['<', '>', ',', ' ']) {
        return Err(format!("{email:?} is not an address"));
    }
    match v.get("name") {
        None | Some(Value::Null) => Ok(email.to_string()),
        Some(Value::String(name)) => {
            let name = single_line(name)?;
            let display = if name.is_ascii() {
                format!("\"{}\"", name.replace('\\', "\\\\").replace('"', "\\\""))
            } else {
                encode_text(name)
            };
            Ok(format!("{display} <{email}>"))
        }
        Some(_) => Err("an EmailAddress name must be a string or null".into()),
    }
}

fn encode_mailboxes(v: &Value) -> Result<String, String> {
    let list = v.as_array().ok_or("expected an EmailAddress array")?;
    Ok(list
        .iter()
        .map(encode_mailbox)
        .collect::<Result<Vec<_>, _>>()?
        .join(", "))
}

fn string_list(v: &Value, what: &str) -> Result<Vec<String>, String> {
    v.as_array()
        .ok_or_else(|| format!("expected an array of {what}"))?
        .iter()
        .map(|s| {
            s.as_str()
                .ok_or_else(|| format!("expected an array of {what}"))
                .and_then(|s| single_line(s).map(str::to_string))
        })
        .collect()
}

/// Encode one field instance's JMAP value in `form` to its raw value
/// (leading space included).
fn encode(v: &Value, form: Form) -> Result<String, String> {
    let body = match form {
        Form::Raw => {
            let raw = v.as_str().ok_or("an asRaw value must be a string")?;
            if !safe_raw_value(raw) {
                return Err("a raw value may hold CR or LF only as a CRLF fold".into());
            }
            return Ok(raw.to_string());
        }
        Form::Text => encode_text(single_line(
            v.as_str().ok_or("an asText value must be a string")?,
        )?),
        Form::Addresses => encode_mailboxes(v)?,
        Form::GroupedAddresses => {
            let groups = v.as_array().ok_or("expected an EmailAddressGroup array")?;
            let mut parts = Vec::new();
            for g in groups {
                let members = encode_mailboxes(
                    g.get("addresses")
                        .ok_or("an EmailAddressGroup needs addresses")?,
                )?;
                match g.get("name") {
                    None | Some(Value::Null) => {
                        if !members.is_empty() {
                            parts.push(members);
                        }
                    }
                    Some(Value::String(name)) => {
                        let name = single_line(name)?;
                        if name.contains([':', ';', ',', '"']) {
                            return Err(format!("group name {name:?} needs quoting"));
                        }
                        parts.push(format!("{}: {members};", encode_text(name)));
                    }
                    Some(_) => return Err("a group name must be a string or null".into()),
                }
            }
            parts.join(", ")
        }
        Form::MessageIds => string_list(v, "message ids")?
            .iter()
            .map(|id| format!("<{id}>"))
            .collect::<Vec<_>>()
            .join(" "),
        Form::Date => {
            let s = v.as_str().ok_or("an asDate value must be a string")?;
            let ts = crate::timeutil::parse_wire_instant(s)?;
            crate::timeutil::rfc2822(ts)
        }
        Form::Urls => string_list(v, "URLs")?
            .iter()
            .map(|u| format!("<{u}>"))
            .collect::<Vec<_>>()
            .join(", "),
    };
    Ok(format!(" {body}"))
}

/// Insert each requested header property into `obj`, read out of the
/// assembled header block `block` (field lines, each CRLF-terminated).
pub(crate) fn project(block: &str, props: &[HeaderProperty], obj: &mut Map<String, Value>) {
    if props.is_empty() {
        return;
    }
    let fields = split_fields(block);
    for p in props {
        let raws: Vec<&str> = fields
            .iter()
            .filter(|(n, _)| n.eq_ignore_ascii_case(&p.name))
            .map(|(_, v)| *v)
            .collect();
        let value = if p.all {
            Value::Array(raws.iter().map(|raw| decode(raw, p.form)).collect())
        } else {
            raws.last().map_or(Value::Null, |raw| decode(raw, p.form))
        };
        obj.insert(p.key.clone(), value);
    }
}

/// The `Email/get` `sender` property: by RFC 8621 section 4.1.4 it is
/// `header:Sender:asAddresses`, so it is read from the same block (the
/// last instance), `null` when the message has no Sender field.
pub(crate) fn sender(block: &str) -> Value {
    split_fields(block)
        .iter()
        .rev()
        .find(|(n, _)| n.eq_ignore_ascii_case("Sender"))
        .map_or(Value::Null, |(_, raw)| addresses(raw))
}

/// Every mailbox of every `name` field in the block, in order, as a JMAP
/// `EmailAddress[]` (`{ name, email }`), `null` when there is none: the
/// `Email/get` `from` / `to` of an opaque fixture override.
pub(crate) fn field_mailboxes(block: &str, name: &str) -> Value {
    let list: Vec<Value> = split_fields(block)
        .iter()
        .filter(|(n, _)| n.eq_ignore_ascii_case(name))
        .flat_map(|(_, raw)| match addresses(raw) {
            Value::Array(list) => list,
            _ => vec![],
        })
        .collect();
    if list.is_empty() {
        Value::Null
    } else {
        Value::Array(list)
    }
}

/// Every mailbox address of every `name` field in the block, in order.
/// A member the parser found no address in (a bare display name, an
/// empty field) is skipped, never returned as `""`.
///
/// Addresses come from `mail-parser`, which keeps a quoted local part
/// spelled as written (`"a b"@x`). Known limit of mail-parser 1.0.6: in
/// the angle-addr form (`Name <"a>b"@x>`) it closes the address at the
/// first `>` even inside the quoted local part, so that address comes
/// back broken; the bare addr-spec form (`"a>b"@x`) is read whole. Every
/// path that parses a raw header through this module shares the limit.
pub(crate) fn field_addresses(block: &str, name: &str) -> Vec<String> {
    split_fields(block)
        .iter()
        .filter(|(n, _)| n.eq_ignore_ascii_case(name))
        .flat_map(|(_, raw)| mailbox_addresses(raw))
        .collect()
}

/// The first mailbox address of the LAST `name` field in the block, the
/// address RFC 8621 section 7 derives an envelope MAIL FROM from: `None`
/// when the block has no such field, `Some(None)` when the last one is
/// present but yields no address.
pub(crate) fn last_field_first_address(block: &str, name: &str) -> Option<Option<String>> {
    let (_, raw) = split_fields(block)
        .into_iter()
        .rev()
        .find(|(n, _)| n.eq_ignore_ascii_case(name))?;
    Some(mailbox_addresses(raw).into_iter().next())
}

/// The non-empty mailbox addresses of one address field value.
fn mailbox_addresses(raw: &str) -> Vec<String> {
    match addresses(raw) {
        Value::Array(list) => list
            .iter()
            .filter_map(|m| m["email"].as_str())
            .filter(|e| !e.is_empty())
            .map(str::to_string)
            .collect(),
        _ => vec![],
    }
}

/// Every field of a header block, in order, as `(name, value)` with the
/// value unfolded and its leading whitespace dropped: the shape a header
/// list such as Graph `internetMessageHeaders` serves. Shares the field
/// splitter with the JMAP `header:*` projection, so both read the same
/// fields out of the same block.
pub(crate) fn unfolded_fields(block: &str) -> Vec<(&str, String)> {
    split_fields(block)
        .into_iter()
        .map(|(name, raw)| (name, unfold(raw).trim_start().to_string()))
        .collect()
}

/// Split a header block into `(name, raw value)` pairs in order. The raw
/// value runs from the octet after the colon up to, not including, the
/// field's terminating CRLF: leading whitespace and internal folds are
/// kept (RFC 8621 §4.1.2.1).
pub(crate) fn split_fields(block: &str) -> Vec<(&str, &str)> {
    // Field spans: a field starts on a line that does not begin with
    // whitespace and ends just before the CRLF that precedes the next
    // field start (or the end of the block).
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut pos = 0;
    while pos < block.len() {
        let next = block[pos..].find('\n').map_or(block.len(), |i| pos + i);
        let line_end = next - usize::from(next > pos && block.as_bytes()[next - 1] == b'\r');
        let continuation = matches!(block.as_bytes()[pos], b' ' | b'\t');
        match spans.last_mut() {
            Some(last) if continuation => last.1 = line_end,
            _ if line_end == pos => break,
            _ => spans.push((pos, line_end)),
        }
        pos = next + 1;
    }
    spans
        .into_iter()
        .filter_map(|(from, to)| {
            let (name, value) = block[from..to].split_once(':')?;
            Some((name.trim_end(), value))
        })
        .collect()
}

fn decode(raw: &str, form: Form) -> Value {
    match form {
        Form::Raw => Value::String(raw.replace('\0', "")),
        Form::Text => Value::String(text(raw)),
        Form::Addresses => addresses(raw),
        Form::GroupedAddresses => grouped_addresses(raw),
        Form::MessageIds => message_ids(raw),
        Form::Date => date(raw),
        Form::Urls => urls(raw),
    }
}

/// Unfold: remove every CRLF that precedes whitespace.
fn unfold(raw: &str) -> String {
    raw.replace("\r\n", "").replace('\n', "")
}

/// `mail-parser`'s standalone decoder for one header value in `form`.
/// The value must run to its field end, hence the restored CRLF.
fn parse_with<T>(
    form: mail_parser::HeaderForm,
    raw: &str,
    read: impl FnOnce(mail_parser::HeaderValue<'_>) -> T,
) -> T {
    let field = format!("{raw}\r\n");
    let parsed = form.parse(field.as_bytes());
    read(parsed.value())
}

/// §4.1.2.2: unfold, decode RFC 2047 encoded words, trim, NFC.
fn text(raw: &str) -> String {
    let decoded = parse_with(mail_parser::HeaderForm::Text, raw, |v| match v {
        mail_parser::HeaderValue::Text(t) => t.trim().to_string(),
        _ => unfold(raw).trim().to_string(),
    });
    icu_normalizer::ComposingNormalizerBorrowed::new_nfc()
        .normalize(&decoded)
        .into_owned()
}

fn mailbox_value(m: mail_parser::Mailbox<'_>) -> Value {
    json!({
        "name": m.name().map_or(Value::Null, |n| Value::String(n.to_string())),
        "email": m.address().unwrap_or_default(),
    })
}

/// §4.1.2.3: the addresses with any group structure flattened away.
fn addresses(raw: &str) -> Value {
    parse_with(mail_parser::HeaderForm::Addresses, raw, |v| match v {
        mail_parser::HeaderValue::Address(list) => {
            Value::Array(list.mailboxes().map(mailbox_value).collect())
        }
        _ => Value::Array(vec![]),
    })
}

/// §4.1.2.4: `[{ name, addresses }]`, ungrouped runs under `name: null`.
fn grouped_addresses(raw: &str) -> Value {
    parse_with(mail_parser::HeaderForm::Addresses, raw, |v| match v {
        mail_parser::HeaderValue::Address(list) => Value::Array(
            list.groups()
                .map(|(name, run)| {
                    json!({
                        "name": name.map_or(Value::Null, |n| Value::String(n.to_string())),
                        "addresses": run.map(mailbox_value).collect::<Vec<_>>(),
                    })
                })
                .collect(),
        ),
        _ => Value::Array(vec![]),
    })
}

/// §4.1.2.5: the msg-ids without angle brackets, or `null` when the
/// value does not parse as one.
fn message_ids(raw: &str) -> Value {
    parse_with(mail_parser::HeaderForm::MessageIds, raw, |v| match v {
        mail_parser::HeaderValue::TextList(ids) => {
            let ids: Vec<Value> = ids.iter().map(|id| Value::String(id.to_string())).collect();
            if ids.is_empty() {
                Value::Null
            } else {
                Value::Array(ids)
            }
        }
        _ => Value::Null,
    })
}

/// §4.1.2.6: an RFC 3339 `Date`, or `null` when it does not parse.
fn date(raw: &str) -> Value {
    parse_with(mail_parser::HeaderForm::Date, raw, |v| match v {
        mail_parser::HeaderValue::DateTime(d) => Value::String(d.to_rfc3339()),
        _ => Value::Null,
    })
}

/// §4.1.2.7: each `<...>` URL, in order, or `null` when there is none.
fn urls(raw: &str) -> Value {
    let unfolded = unfold(raw);
    let urls: Vec<Value> = unfolded
        .split('<')
        .skip(1)
        .filter_map(|s| s.split_once('>').map(|(u, _)| u))
        .map(|u| Value::String(u.chars().filter(|c| !c.is_whitespace()).collect()))
        .collect();
    if urls.is_empty() {
        Value::Null
    } else {
        Value::Array(urls)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn props(list: &[&str]) -> Vec<HeaderProperty> {
        requested(&json!({ "properties": list })).expect("valid properties")
    }

    #[test]
    fn raw_form_keeps_leading_space_and_folds_but_not_the_final_crlf() {
        let block = "X-Test: one\r\n two\r\nSubject: s\r\n";
        let mut obj = Map::new();
        project(block, &props(&["header:X-Test"]), &mut obj);
        assert_eq!(obj["header:X-Test"], json!(" one\r\n two"));
    }

    #[test]
    fn last_instance_unless_all_and_key_echoes_request_spelling() {
        let block = "X-A: 1\r\nx-a: 2\r\n";
        let mut obj = Map::new();
        project(
            block,
            &props(&[
                "header:X-a:asText",
                "header:x-A:asText:all",
                "header:Missing:all",
            ]),
            &mut obj,
        );
        assert_eq!(obj["header:X-a:asText"], json!("2"));
        assert_eq!(obj["header:x-A:asText:all"], json!(["1", "2"]));
        assert_eq!(obj["header:Missing:all"], json!([]));
    }

    #[test]
    fn text_form_decodes_encoded_words_and_normalizes_nfc() {
        let block = "X-T: =?utf-8?q?caf=C3=A9?=\r\nX-D: cafe\u{301}\r\n";
        let mut obj = Map::new();
        project(
            block,
            &props(&["header:X-T:asText", "header:X-D:asText"]),
            &mut obj,
        );
        assert_eq!(obj["header:X-T:asText"], json!("caf\u{e9}"));
        assert_eq!(obj["header:X-D:asText"], json!("caf\u{e9}"));
    }

    #[test]
    fn structured_forms() {
        let block = "List-Unsubscribe: <mailto:u@x.example>, <https://x.example/u>\r\n\
                     Disposition-Notification-To: Ann <ann@x.example>\r\n\
                     References: <a@x> <b@x>\r\n\
                     Date: Tue, 01 Dec 2026 10:00:00 +0000\r\n";
        let mut obj = Map::new();
        project(
            block,
            &props(&[
                "header:List-Unsubscribe:asURLs",
                "header:Disposition-Notification-To:asAddresses",
                "header:References:asMessageIds",
                "header:Date:asDate",
            ]),
            &mut obj,
        );
        assert_eq!(
            obj["header:List-Unsubscribe:asURLs"],
            json!(["mailto:u@x.example", "https://x.example/u"])
        );
        assert_eq!(
            obj["header:Disposition-Notification-To:asAddresses"],
            json!([{ "name": "Ann", "email": "ann@x.example" }])
        );
        assert_eq!(obj["header:References:asMessageIds"], json!(["a@x", "b@x"]));
        assert_eq!(obj["header:Date:asDate"], json!("2026-12-01T10:00:00Z"));
    }

    #[test]
    fn refusals() {
        for bad in [
            json!({ "properties": "header:X" }),
            json!({ "properties": ["header:X", 7] }),
            json!({ "properties": ["header:X:asNothing"] }),
            json!({ "properties": ["header:List-Unsubscribe:asText"] }),
            json!({ "properties": ["header:Subject:asAddresses"] }),
            json!({ "properties": ["header:"] }),
            json!({ "properties": ["header:A:asText:all:extra"] }),
        ] {
            let err = requested(&bad).expect_err(&bad.to_string());
            assert_eq!(err["type"], "invalidArguments", "{bad}");
        }
        assert!(props(&["id", "subject"]).is_empty());
    }
}
