//! Edited single occurrences (recurrence exceptions): a sparse patch per
//! occurrence slot, stored on the series master
//! ([`crate::fixture::Event::overrides`]) and keyed by the slot's
//! [`super::Stamp`], the identity its instance id carries.
//!
//! The rules (each settled deliberately):
//!
//! - A field holds a value only when a write explicitly assigned it;
//!   every unset field inherits LIVE from the master, so a later master
//!   edit reaches it (RFC 8984 `recurrenceOverrides` semantics). An
//!   explicit clear of a nullable field is `Some(None)`, which keeps the
//!   occurrence clear even when the master later gains a value.
//! - An override is never dropped because its values happen to equal
//!   the master's: it leaves only by explicit removal (deleting the
//!   occurrence, which turns it into an exclusion; a whole-resource
//!   replacement that omits it), or by pruning when the series no longer
//!   generates its slot ([`crate::fixture::Event::settle_overrides`]).
//! - A slot is in one state: inherited, overridden or excluded.
//! - Timing: `start` moves the occurrence; `end` pins its end as an
//!   instant or a nominal duration. With `start` set and no `end`, the
//!   occurrence ends by the master's end rule counted from the moved
//!   start, so a later master duration change reaches it.
//! - Participants: `participants` replaces the whole roster; `statuses` sets
//!   one participant's answer (keyed by calendar address identity) over whatever
//!   list is effective. A status whose address is not on the effective
//!   list is pruned, so re-adding the address never revives an old
//!   answer.

use std::collections::BTreeMap;

use jiff::Timestamp;

use crate::fixture::{
    EventAvailability, EventParticipant, EventStatus, ParticipationStatus, Reminder,
};

/// How CalDAV spells a timed endpoint. Inherited endpoints use the
/// event's zone (an inherited end of a floating start is floating). A
/// `Floating` endpoint is a civil label, its clock digits kept in a UTC
/// timestamp with no instant of its own: every range read frames it
/// ([`super::Series::in_frame`]), never reads the digits as UTC.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum EndpointSpelling {
    #[default]
    Inherited,
    Utc,
    Named(String),
    Floating,
}

/// How an overridden occurrence's end is pinned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OverrideEnd {
    Instant(Timestamp, EndpointSpelling),
    Duration(super::Nominal),
}

/// One edited occurrence; see the module docs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EventOverride {
    pub start: Option<Timestamp>,
    pub start_spelling: EndpointSpelling,
    /// The written wall clock of a moved start that landed in a DST gap
    /// (as [`crate::fixture::Event::written_start`]); only with `start`.
    pub written_start: Option<jiff::civil::DateTime>,
    pub end: Option<OverrideEnd>,
    pub status: Option<EventStatus>,
    pub availability: Option<EventAvailability>,
    pub subject: Option<String>,
    pub body_text: Option<Option<String>>,
    pub location: Option<Option<String>>,
    pub participants: Option<Vec<EventParticipant>>,
    pub statuses: BTreeMap<String, ParticipationStatus>,
    pub reminders: Option<Vec<Reminder>>,
}

impl EventOverride {
    /// Whether a write assigned any field at all.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}
