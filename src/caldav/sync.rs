//! RFC 6578 collection synchronization for calendar collections: the
//! `DAV:sync-token` property and the `sync-collection` REPORT.
//!
//! A token is a URI naming four things:
//! `urn:saehrimnir:caldav-sync:{owner}:{calendar}:{epoch}:{state}`, each
//! field percent-encoded. `state` is the owning account's change-log
//! state token at issue time, the position the next report walks from;
//! `owner` and `calendar` bind it to one collection (two accounts'
//! state tokens can coincide, and a calendar id freed by one account's
//! delete is not another's); `epoch` is the fixture's `reset_epoch`, so
//! a token issued before `POST /test/fixture/reset` never validates
//! against the rewound change log, whose counter would otherwise reach
//! the same state again on a different history.
//!
//! The position is the ACCOUNT's current state, not the calendar's last
//! touch: a quiet calendar in a busy account then keeps a valid token
//! until 256 account transitions pass without the client syncing, where
//! a last-touch token would be evicted from the bounded ring while the
//! calendar sat unchanged and force a needless resync.
//!
//! A report walks `Fixture::event_delta_since` (placement at the two
//! ends of the window, per calendar): created and updated members are
//! 200 rows with the requested properties, members gone from the
//! calendar (destroyed, or moved to another calendar) are status-only
//! 404 rows. A deleted-then-restored calendar needs no new lifetime:
//! its events keep their calendar id while it is unlisted, so the walk
//! from a pre-delete token reports exactly what changed in between.

use std::collections::HashMap;

use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;

use super::{
    Multistatus, ReportProps, bad_request, calendar_events, dav_error, event_href, segment, xml,
};

const PREFIX: &str = "urn:saehrimnir:caldav-sync:";

fn token(owner: &str, calendar_id: &str, epoch: u64, state: &str) -> String {
    format!(
        "{PREFIX}{}:{}:{epoch}:{}",
        segment(owner),
        segment(calendar_id),
        segment(state)
    )
}

/// The token a PROPFIND reports for `cal` now.
pub(super) fn current_token(
    fixture: &crate::fixture::Fixture,
    cal: &crate::fixture::Calendar,
) -> String {
    token(
        &cal.account_id,
        &cal.id,
        fixture.reset_epoch,
        fixture.state_for(&cal.account_id),
    )
}

/// The change-log state a token names, iff it was issued for
/// `{owner}`'s calendar `calendar_id` in this reset epoch.
fn token_state(
    fixture: &crate::fixture::Fixture,
    raw: &str,
    owner: &str,
    calendar_id: &str,
) -> Option<String> {
    let fields: Vec<&str> = raw.strip_prefix(PREFIX)?.split(':').collect();
    let [tok_owner, tok_cal, epoch, state] = fields.as_slice() else {
        return None;
    };
    use crate::dav::decode_segment;

    if decode_segment(tok_owner)? != owner
        || decode_segment(tok_cal)? != calendar_id
        || epoch.parse::<u64>().ok()? != fixture.reset_epoch
    {
        return None;
    }
    Some(decode_segment(state)?.into_owned())
}

/// A validated `sync-collection` body (RFC 6578 6.1): exactly one
/// text-only `sync-token` (empty for an initial sync), exactly one
/// `sync-level` of `1` or `infinite` (the same for a calendar, which
/// holds no child collections), one `prop`, and at most one `limit`
/// holding one numeric `nresults`.
struct SyncRequest {
    token: String,
    limit: Option<usize>,
}

fn parse_request(root: &xml::Element) -> Result<SyncRequest, String> {
    let token = root
        .sole_child(xml::DAV, "sync-token")?
        .ok_or("needs a sync-token")?
        .pcdata()?
        .trim()
        .to_string();
    let level = root
        .sole_child(xml::DAV, "sync-level")?
        .ok_or("needs a sync-level")?
        .pcdata()?
        .trim();
    if !matches!(level, "1" | "infinite") {
        return Err(format!("sync-level {level:?} is not 1 or infinite"));
    }
    let limit = match root.sole_child(xml::DAV, "limit")? {
        None => None,
        Some(limit) => Some(
            limit
                .sole_child(xml::DAV, "nresults")?
                .ok_or("limit needs a DAV:nresults")?
                .pcdata()?
                .trim()
                .parse::<usize>()
                .map_err(|_| "nresults is not a number")?,
        ),
    };
    Ok(SyncRequest { token, limit })
}

/// Serve `sync-collection` on `{user}`'s calendar `cal`.
pub(super) fn report(
    fixture: &crate::fixture::Fixture,
    user: &str,
    cal: &crate::fixture::Calendar,
    root: &xml::Element,
    headers: &HeaderMap,
) -> Response {
    // RFC 6578 3.2: the request is Depth 0 (absent defaults to 0).
    if headers
        .get("depth")
        .is_some_and(|d| d.to_str().map(str::trim).ok() != Some("0"))
    {
        return bad_request("sync-collection requires Depth: 0");
    }
    // See `calendar_props`: such a calendar advertises no token, and a
    // client that syncs it anyway is told the report is unsupported.
    if cal.caldav_empty_report {
        return dav_error(StatusCode::FORBIDDEN, "<D:supported-report/>");
    }
    let request = match parse_request(root) {
        Ok(r) => r,
        Err(msg) => return bad_request(&format!("sync-collection: {msg}")),
    };

    let props = match ReportProps::parse(root, true) {
        Ok(props) => props,
        Err(response) => return response,
    };

    // The calendar's members, indexed once: a delta resolves each
    // changed id against it rather than rescanning the event list.
    let members: HashMap<&str, &crate::fixture::Event> = calendar_events(fixture, user, &cal.id)
        .map(|e| (e.id.as_str(), e))
        .collect();
    let delta = if request.token.is_empty() {
        None
    } else {
        match token_state(fixture, &request.token, user, &cal.id)
            .and_then(|state| fixture.event_delta_since(&state, &cal.id))
        {
            Some(delta) => Some(delta),
            None => return dav_error(StatusCode::FORBIDDEN, "<D:valid-sync-token/>"),
        }
    };
    let rows = delta.as_ref().map_or(members.len(), |d| {
        d.created.len() + d.updated.len() + d.destroyed.len()
    });
    // RFC 6578 3.7: a result larger than the client's limit is refused
    // whole, before any of it is rendered. Returning part of it with the
    // head token would lose the rest.
    if request.limit.is_some_and(|n| rows > n) {
        return dav_error(
            StatusCode::INSUFFICIENT_STORAGE,
            "<D:number-of-matches-within-limits/>",
        );
    }

    let mut ms = Multistatus::new(xml::CALDAV);
    match &delta {
        // Initial synchronization: every member, in fixture order.
        None => {
            for ev in calendar_events(fixture, user, &cal.id) {
                let href = event_href(user, &cal.id, &ev.id);
                props.write_row(&mut ms, fixture, &href, ev);
            }
        }
        Some(delta) => {
            for id in delta.created.iter().chain(&delta.updated) {
                let href = event_href(user, &cal.id, id);
                match members.get(id.as_str()) {
                    Some(ev) => props.write_row(&mut ms, fixture, &href, ev),
                    None => ms.status(&href, "HTTP/1.1 404 Not Found"),
                }
            }
            for id in &delta.destroyed {
                ms.status(&event_href(user, &cal.id, id), "HTTP/1.1 404 Not Found");
            }
        }
    }
    ms.respond_with(&format!(
        "<D:sync-token>{}</D:sync-token>",
        xml::escape(&current_token(fixture, cal))
    ))
}
