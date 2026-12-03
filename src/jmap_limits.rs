//! The JMAP core limits the session advertises (RFC 8620 section 2), and
//! the one place each is enforced. `routes.rs` advertises these constants
//! and enforces the HTTP limits. `jmap.rs` applies the method limits, so the
//! advertised value and the enforced one cannot drift apart.
//!
//! - `maxCallsInRequest`: a request-level `urn:ietf:params:jmap:error:limit`
//!   (section 3.6.1), checked on the envelope's own `methodCalls` before
//!   any call runs. Implicit responses (`EmailSubmission/set`'s
//!   `Email/set`) are not calls.
//! - `maxObjectsInGet`: an explicit `ids` array longer than the limit is
//!   `requestTooLarge` before the handler runs; `ids: null` (all records)
//!   is `requestTooLarge` when the full result would exceed it (section
//!   5.1), never a truncated list.
//! - `maxObjectsInSet`: a `/set` call whose `create` + `update` +
//!   `destroy` entries together exceed it is `requestTooLarge` (section
//!   5.3). `EmailSubmission/set` counts its own maps, not the implicit
//!   `Email/set` its `onSuccess*` arguments cause. `Email/import` is not a
//!   `/set` and RFC 8621 section 4.8 lists no `requestTooLarge`, so it is
//!   not capped.
//! - `maxChanges` is a `/changes` request argument, not a session limit;
//!   [`max_changes`] validates it and `Fixture::jmap_changes` pages by it.
//!
//! The pre-handler checks run before a Lua `on("jmap", ...)` override, so
//! a script cannot mask them. The `ids: null` check needs the handler's
//! result, so a scripted override (which replaces the response whole)
//! takes precedence over it.

use serde_json::{Value, json};

pub const MAX_SIZE_REQUEST: usize = 10_000_000;
pub const MAX_SIZE_UPLOAD: usize = 50_000_000;
pub const MAX_CONCURRENT_REQUESTS: usize = 4;
pub const MAX_CONCURRENT_UPLOAD: usize = 4;
pub const MAX_CALLS_IN_REQUEST: usize = 16;
pub const MAX_OBJECTS_IN_GET: usize = 500;
pub const MAX_OBJECTS_IN_SET: usize = 500;

/// The true `/set` methods the dispatcher serves.
const SET_METHODS: &[&str] = &[
    "Email/set",
    "Mailbox/set",
    "CalendarEvent/set",
    "ContactCard/set",
    "Identity/set",
    "EmailSubmission/set",
];

fn too_large(what: &str, n: usize, limit: usize) -> Value {
    json!({
        "type": "requestTooLarge",
        "description": format!("{n} {what} exceeds the limit of {limit}"),
    })
}

/// Method-level checks that need only the call's arguments.
pub fn preflight(name: &str, args: &Value) -> Result<(), Value> {
    if name.ends_with("/get")
        && let Some(ids) = args.get("ids").and_then(Value::as_array)
        && ids.len() > MAX_OBJECTS_IN_GET
    {
        return Err(too_large("ids", ids.len(), MAX_OBJECTS_IN_GET));
    }
    if SET_METHODS.contains(&name) {
        let map_len = |k: &str| {
            args.get(k)
                .and_then(Value::as_object)
                .map_or(0, serde_json::Map::len)
        };
        let destroy = args
            .get("destroy")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        let n = map_len("create") + map_len("update") + destroy;
        if n > MAX_OBJECTS_IN_SET {
            return Err(too_large(
                "objects to create, update or destroy",
                n,
                MAX_OBJECTS_IN_SET,
            ));
        }
    }
    if name.ends_with("/changes") {
        max_changes(args)?;
    }
    Ok(())
}

/// After a `/get` handler ran: `ids: null` asks for every record, which
/// is only served when they fit `maxObjectsInGet`.
pub fn check_get_all(name: &str, args: &Value, response: &Value) -> Result<(), Value> {
    if !name.ends_with("/get") || !args.get("ids").is_none_or(Value::is_null) {
        return Ok(());
    }
    match response.get("list").and_then(Value::as_array) {
        Some(list) if list.len() > MAX_OBJECTS_IN_GET => Err(too_large(
            "records (ids: null)",
            list.len(),
            MAX_OBJECTS_IN_GET,
        )),
        _ => Ok(()),
    }
}

/// The `/changes` `maxChanges` argument (`UnsignedInt|null`, section 5.2):
/// absent or null is no cap; anything but a positive integer is
/// `invalidArguments`.
pub fn max_changes(args: &Value) -> Result<Option<usize>, Value> {
    match args.get("maxChanges") {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .filter(|n| *n > 0)
            .map(|n| Some(usize::try_from(n).unwrap_or(usize::MAX)))
            .ok_or_else(|| {
                json!({
                    "type": "invalidArguments",
                    "description": "maxChanges must be a positive integer or null",
                })
            }),
    }
}

/// The request-level `limit` problem for an envelope with too many calls,
/// or `None` when it fits.
pub fn calls_problem(calls: usize) -> Option<Value> {
    (calls > MAX_CALLS_IN_REQUEST).then(|| {
        limit_problem(
            "maxCallsInRequest",
            400,
            &format!("{calls} method calls exceed the limit of {MAX_CALLS_IN_REQUEST}"),
        )
    })
}

pub(crate) fn limit_problem(limit: &str, status: u16, detail: &str) -> Value {
    json!({
        "type": "urn:ietf:params:jmap:error:limit",
        "limit": limit,
        "status": status,
        "detail": detail,
    })
}
