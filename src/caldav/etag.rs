//! `If-Match` evaluation (RFC 9110 section 13.1.1), shared by the CalDAV
//! verbs and the Google Calendar write verbs.
//!
//! The field is either a bare `*` or a comma-separated list of entity
//! tags, each an optional `W/` and a QUOTED opaque string (which may
//! itself hold commas). If-Match uses strong comparison, so a weak tag
//! never matches, and `"*"` in quotes is an ordinary tag, not the
//! wildcard. A list member that is not an entity tag matches nothing.
//! bifrost sends `*` bare and every tag quoted (`dav-core` `etag.rs`,
//! and the Google client forwards the server's quoted `etag`).

/// Outcome of an If-Match precondition check.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum IfMatchOutcome {
    /// A listed tag strongly matched the current representation, or the
    /// field was `*` and the resource exists.
    Match,
    /// The field was `*` and the resource does not exist.
    WildcardNoResource,
    /// Nothing matched.
    NoMatch,
}

/// Evaluate `field` against `current`, the resource's quoted strong
/// ETag (`None` when the resource does not exist).
pub(crate) fn if_match(field: &str, current: Option<&str>) -> IfMatchOutcome {
    if field.trim() == "*" {
        return match current {
            Some(_) => IfMatchOutcome::Match,
            None => IfMatchOutcome::WildcardNoResource,
        };
    }
    let Some(current) = current.filter(|c| !c.starts_with("W/")) else {
        return IfMatchOutcome::NoMatch;
    };
    if entity_tags(field)
        .iter()
        .any(|(weak, tag)| !weak && *tag == current)
    {
        IfMatchOutcome::Match
    } else {
        IfMatchOutcome::NoMatch
    }
}

/// The `If-Match` field of a request: every field line joined as one
/// list (RFC 9110 5.3). `None` when absent. When any field line is not
/// visible ASCII the whole precondition is malformed and the field read
/// matches nothing (not even with `*` or a valid tag on another line),
/// so it fails closed instead of reading as no precondition.
pub(crate) fn if_match_field(headers: &axum::http::HeaderMap) -> Option<String> {
    let mut lines = headers.get_all("if-match").iter().peekable();
    lines.peek()?;
    let mut joined = Vec::new();
    for line in lines {
        match line.to_str() {
            Ok(s) => joined.push(s.trim().to_string()),
            // A lone non-tag member: no entity tag, and not `*`.
            Err(_) => return Some("\u{1}".to_string()),
        }
    }
    Some(joined.join(", "))
}

/// The entity tags of a list field, each as `(weak, "quoted tag")`.
/// Splitting is quote-aware. A member is an entity tag only when its
/// closing quote is followed by optional whitespace and then a comma or
/// the end of the field; anything else (`"tag"junk`, a bare token)
/// makes the member malformed, and a malformed member matches nothing.
fn entity_tags(field: &str) -> Vec<(bool, &str)> {
    let mut out = Vec::new();
    let mut rest = field;
    loop {
        rest = rest.trim_start_matches([' ', '\t', ',']);
        if rest.is_empty() {
            return out;
        }
        let (weak, body) = match rest.strip_prefix("W/") {
            Some(b) => (true, b),
            None => (false, rest),
        };
        if let Some(inner) = body.strip_prefix('"')
            && let Some(close) = inner.find('"')
        {
            let tag_len = close + 2;
            let after = body[tag_len..].trim_start_matches([' ', '\t']);
            if after.is_empty() || after.starts_with(',') {
                out.push((weak, &body[..tag_len]));
                rest = after;
                continue;
            }
        }
        // Not an entity tag: skip the member, quote-aware.
        rest = skip_member(body);
    }
}

/// What follows the list member `s` starts: everything after the first
/// comma outside a quoted string.
fn skip_member(s: &str) -> &str {
    let mut quoted = false;
    for (i, c) in s.char_indices() {
        match c {
            '"' => quoted = !quoted,
            ',' if !quoted => return &s[i + 1..],
            _ => {}
        }
    }
    ""
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strong_list_matching() {
        let cur = Some("\"v2\"");
        assert_eq!(if_match("\"v1\", \"v2\"", cur), IfMatchOutcome::Match);
        assert_eq!(if_match("W/\"v2\"", cur), IfMatchOutcome::NoMatch);
        assert_eq!(if_match("v2", cur), IfMatchOutcome::NoMatch);
        assert_eq!(if_match("*", cur), IfMatchOutcome::Match);
        assert_eq!(if_match("*", None), IfMatchOutcome::WildcardNoResource);
        // A quoted star is an ordinary tag.
        assert_eq!(if_match("\"*\"", cur), IfMatchOutcome::NoMatch);
        // A comma inside a quoted tag does not split it.
        assert_eq!(if_match("\"a,b\"", Some("\"a,b\"")), IfMatchOutcome::Match);
        assert_eq!(if_match("\"a\"", None), IfMatchOutcome::NoMatch);
        // Trailing junk after a matching tag is not that tag.
        assert_eq!(if_match("\"v2\"junk", cur), IfMatchOutcome::NoMatch);
        assert_eq!(if_match("\"x\"junk, \"v2\"", cur), IfMatchOutcome::Match);
    }

    #[test]
    fn field_lines_join_and_malformed_bytes_fail_closed() {
        use axum::http::{HeaderMap, HeaderValue};
        let mut h = HeaderMap::new();
        assert_eq!(if_match_field(&h), None);
        h.append("if-match", HeaderValue::from_static("\"v1\""));
        h.append("if-match", HeaderValue::from_static("\"v2\""));
        let field = if_match_field(&h).unwrap();
        assert_eq!(if_match(&field, Some("\"v2\"")), IfMatchOutcome::Match);
        // A malformed line voids the whole field, whatever its order with
        // a matching one.
        for first_bad in [true, false] {
            let mut h = HeaderMap::new();
            let bad = HeaderValue::from_bytes(b"\"v2\xff\"").unwrap();
            let good = HeaderValue::from_static("\"v2\"");
            if first_bad {
                h.append("if-match", bad);
                h.append("if-match", good);
            } else {
                h.append("if-match", good);
                h.append("if-match", bad);
            }
            let field = if_match_field(&h).unwrap();
            assert_eq!(if_match(&field, Some("\"v2\"")), IfMatchOutcome::NoMatch);
            assert_eq!(if_match(&field, None), IfMatchOutcome::NoMatch);
        }
    }
}
