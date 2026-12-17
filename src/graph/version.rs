//! Graph conditional writes use the shared fixture's durable record revisions.

use axum::http::{HeaderMap, header::IF_MATCH};

use crate::fixture::{Fixture, RecordKind};

/// Bind the revision to a Graph resource. An occurrence uses the
/// series' stored id for the revision and its own id for the binding.
pub(super) fn change_key(
    fixture: &Fixture,
    account: &str,
    kind: RecordKind,
    stored_id: &str,
    resource_id: &str,
) -> String {
    let revision = fixture.dav_record_tag(account, kind, stored_id);
    let resource = crate::b64::encode_url(resource_id.as_bytes());
    format!("{kind:?}.{revision}.{resource}")
}

pub(super) fn etag(key: &str) -> String {
    format!("W/\"{key}\"")
}

pub(super) fn if_match_header(headers: &HeaderMap) -> Option<String> {
    headers
        .get(IF_MATCH)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
}

/// Call after resolving an existing resource. Graph's weak write token
/// is compared as an opaque value, including its wire framing.
pub(super) fn matches(if_match: Option<&str>, current: impl FnOnce() -> String) -> bool {
    if_match.is_none_or(|value| {
        let value = value.trim();
        value == "*" || value == current()
    })
}
