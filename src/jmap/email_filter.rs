//! Filter conditions used by JMAP mail inventory and search.

use serde_json::{Value, json};

use crate::fixture::{Address, Email};

use super::{jmap_body_slots, unsupported_filter};

pub(super) enum Filter {
    And(Vec<Self>),
    Or(Vec<Self>),
    Not(Vec<Self>),
    After(jiff::Timestamp),
    Before(jiff::Timestamp),
    InMailbox(String),
    HasAttachment(bool),
    HasKeyword(String),
    Search(SearchField, String),
}

impl Filter {
    pub(super) fn parse(raw: Option<&Value>) -> Result<Self, Value> {
        match raw {
            None | Some(Value::Null) => Ok(Self::And(Vec::new())),
            Some(value) => Self::parse_node(value),
        }
    }

    fn parse_node(value: &Value) -> Result<Self, Value> {
        let object = value
            .as_object()
            .ok_or_else(|| invalid("filter must be an object"))?;
        if let Some(operator) = object.get("operator") {
            let conditions = object
                .get("conditions")
                .and_then(Value::as_array)
                .filter(|_| object.len() == 2)
                .ok_or_else(|| {
                    invalid("FilterOperator must contain only operator and a conditions array")
                })?;
            let combine = match operator.as_str() {
                Some("AND") => Self::And,
                Some("OR") => Self::Or,
                Some("NOT") => Self::Not,
                _ => return Err(invalid("operator must be AND, OR, or NOT")),
            };
            let children = conditions
                .iter()
                .map(Self::parse_node)
                .collect::<Result<Vec<_>, _>>()?;
            return Ok(combine(children));
        }
        if object.contains_key("conditions") {
            return Err(invalid("filter.conditions requires an operator"));
        }

        let children = object
            .iter()
            .map(|(key, value)| Self::parse_condition(key, value))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self::And(children))
    }

    fn parse_condition(key: &str, value: &Value) -> Result<Self, Value> {
        let string = || {
            value
                .as_str()
                .ok_or_else(|| invalid(format!("filter.{key} must be a string")))
        };
        let field = match key {
            "after" => return parse_utc_date(key, value).map(Self::After),
            "before" => return parse_utc_date(key, value).map(Self::Before),
            "inMailbox" => return Ok(Self::InMailbox(string()?.to_owned())),
            "hasKeyword" => return Ok(Self::HasKeyword(string()?.to_owned())),
            "hasAttachment" => {
                return value
                    .as_bool()
                    .map(Self::HasAttachment)
                    .ok_or_else(|| invalid("filter.hasAttachment must be a boolean"));
            }
            "text" => SearchField::Text,
            "from" => SearchField::From,
            "to" => SearchField::To,
            "cc" => SearchField::Cc,
            "bcc" => SearchField::Bcc,
            "subject" => SearchField::Subject,
            "body" => SearchField::Body,
            _ => {
                return Err(unsupported_filter(format!(
                    "Email/query does not support filter.{key}"
                )));
            }
        };
        Ok(Self::Search(field, lowercase(string()?)))
    }

    pub(super) fn matches(&self, email: &Email) -> bool {
        match self {
            Self::And(children) => children.iter().all(|child| child.matches(email)),
            Self::Or(children) => children.iter().any(|child| child.matches(email)),
            Self::Not(children) => !children.iter().any(|child| child.matches(email)),
            Self::After(after) => email.received_at >= *after,
            Self::Before(before) => email.received_at < *before,
            Self::InMailbox(id) => email.mailbox_ids.contains(id),
            Self::HasAttachment(want) => email.has_attachment == *want,
            Self::HasKeyword(keyword) => has_keyword(email, keyword),
            Self::Search(field, needle) => field.matches(email, needle),
        }
    }
}

pub(super) fn has_keyword(email: &Email, keyword: &str) -> bool {
    email
        .keywords
        .iter()
        .any(|name| name.eq_ignore_ascii_case(keyword))
}

fn invalid(description: impl Into<String>) -> Value {
    json!({"type": "invalidArguments", "description": description.into()})
}

/// Use a strict JMAP UTCDate, or legacy Unix seconds for inventory callers.
fn parse_utc_date(field: &str, value: &Value) -> Result<jiff::Timestamp, Value> {
    let bad = || {
        invalid(format!(
            "filter.{field} must be an RFC 8620 UTCDate string or unix-seconds integer"
        ))
    };
    if let Some(seconds) = value.as_i64() {
        return jiff::Timestamp::from_second(seconds).map_err(|_| bad());
    }
    if let Some(date) = value.as_str() {
        return crate::timeutil::parse_utc_date(date).map_err(|_| bad());
    }
    Err(bad())
}

pub(super) enum SearchField {
    Text,
    From,
    To,
    Cc,
    Bcc,
    Subject,
    Body,
}

impl SearchField {
    fn matches(&self, email: &Email, needle: &str) -> bool {
        match self {
            Self::Text => [
                Self::Subject,
                Self::From,
                Self::To,
                Self::Cc,
                Self::Bcc,
                Self::Body,
            ]
            .iter()
            .any(|field| field.matches(email, needle)),
            Self::From => projected_addresses_match(email, "From", &email.from, needle),
            Self::To => projected_addresses_match(email, "To", &email.to, needle),
            Self::Cc => addresses_match(&email.cc, needle),
            Self::Bcc => addresses_match(&email.bcc, needle),
            Self::Subject => email
                .subject
                .as_deref()
                .is_some_and(|s| contains(s, needle)),
            Self::Body => body_matches(email, needle),
        }
    }
}

fn lowercase(text: &str) -> String {
    text.chars().flat_map(char::to_lowercase).collect()
}

fn contains(text: &str, needle: &str) -> bool {
    lowercase(text).contains(needle)
}

fn mailbox_matches(name: Option<&str>, address: &str, needle: &str) -> bool {
    contains(address, needle)
        || name.is_some_and(|name| {
            contains(name, needle) || contains(&format!("{name} <{address}>"), needle)
        })
}

fn addresses_match(addresses: &[Address], needle: &str) -> bool {
    addresses
        .iter()
        .any(|a| mailbox_matches(a.name.as_deref(), &a.email, needle))
}

fn projected_addresses_match(
    email: &Email,
    field: &str,
    addresses: &[Address],
    needle: &str,
) -> bool {
    // Like Email/get, take From and To from the wire for opaque overrides.
    if email.raw_bytes.is_some() && email.raw_mime.is_none() {
        let headers = crate::imap::assembled_rfc822_headers(email);
        return crate::jmap_headers::field_mailboxes(&headers, field)
            .as_array()
            .is_some_and(|mailboxes| {
                mailboxes.iter().any(|mailbox| {
                    mailbox_matches(
                        mailbox["name"].as_str(),
                        mailbox["email"].as_str().unwrap_or_default(),
                        needle,
                    )
                })
            });
    }
    addresses_match(addresses, needle)
}

fn body_matches(email: &Email, needle: &str) -> bool {
    let matches = |text: &str, html| {
        if html {
            contains(&mail_parser::html_to_text(text), needle)
        } else {
            contains(text, needle)
        }
    };
    if let Some(root) = &email.raw_mime {
        let mut leaves = Vec::new();
        root.leaves(&mut leaves);
        return leaves.iter().any(|leaf| {
            leaf.raw_text
                .as_deref()
                .is_some_and(|text| matches(text, leaf.role == crate::mime::Role::Html))
        });
    }
    if let Some(raw) = &email.raw_bytes {
        // This override bypasses MIME parsing. Search its body slice as
        // text, without treating the wire headers as part of the body.
        let (_, body) = crate::imap::split_raw(raw);
        return contains(&String::from_utf8_lossy(body), needle);
    }
    jmap_body_slots(email)
        .into_iter()
        .any(|(_, mime, text)| text.is_some_and(|text| matches(text, mime == "text/html")))
}
