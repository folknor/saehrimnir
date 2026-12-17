//! Floating events on the surfaces that cannot spell one.
//!
//! Only CalDAV writes a floating time (a DTSTART / DTEND with no zone and
//! no `Z`; a CalDAV client writes them and a floating PUT is stored, never
//! refused). Graph and Google have no floating time at all, and JMAP
//! reads one as `timeZone: null`; each frames it in a zone of its own
//! (see [`super::Series::in_frame`] for the range rule).
//!
//! The rules (each settled deliberately):
//!
//! - Reads: Graph and Google project a floating event as it reads in its
//!   calendar's zone ([`projected`] for the record, a framed series for
//!   its occurrences, [`materialize_framed`] for one occurrence). Instance
//!   ids keep the civil slot key (`{id}_{YYYYMMDDTHHMMSS}`), so an id
//!   names the same slot whatever zone the calendar has.
//! - A write that only edits metadata or excludes an occurrence keeps the
//!   floating kind (it works in the label domain).
//! - A Graph, Google or JMAP write of the record's TIMING first commits
//!   the projection the client saw: [`concretize`] the whole record in the
//!   calendar zone, then apply the write. Those clients never saw a
//!   floating value, so nothing they can observe changes; and since only
//!   CalDAV can then hold a mixed floating / zoned pair, no override on a
//!   mixed master is ever left inheriting a frame-dependent end from a
//!   non-CalDAV write (CalDAV pins every such end, `ical::apply_detached`).
//! - Converting a floating series re-keys each retained slot (an
//!   exclusion, an edited occurrence) by its CIVIL key into the zoned
//!   series, and refuses the write when two of them land on one slot (a
//!   DST gap) rather than merging them. A floating `UNTIL` becomes the
//!   UTC bound of the last instant whose wall clock reads at or before it
//!   ([`super::Until::last_instant`], whole seconds), so generation and the
//!   lowered iCalendar `UNTIL` agree from then on.

use std::borrow::Cow;
use std::collections::BTreeMap;

use jiff::Timestamp;
use jiff::tz::TimeZone;

use super::{EndpointSpelling, EventOverride, OverrideEnd, Series, Stamp, Until};
use crate::fixture::Event;

/// A floating label (civil digits stored as UTC) read in `tz` by the
/// compatible rule every wire write uses.
pub fn label_in(ts: Timestamp, tz: &TimeZone) -> Timestamp {
    crate::timeutil::local_to_instant(crate::timeutil::civil_utc(ts), tz).unwrap_or(ts)
}

/// The zone of `e`'s calendar (`Calendar::time_zone`, else UTC): where
/// Graph, Google and a JMAP get read a floating time.
pub fn calendar_zone(fix: &crate::fixture::Fixture, e: &Event) -> TimeZone {
    fix.calendars
        .iter()
        .find(|c| c.id == e.calendar_id && c.account_id == e.account_id)
        .map_or(TimeZone::UTC, crate::fixture::Calendar::zone)
}

/// Whether anything of `e` is a floating label.
pub fn has_floating(e: &Event) -> bool {
    !e.is_all_day
        && (e.start_is_floating()
            || e.end_is_floating()
            || e.overrides.values().any(|o| {
                o.start_spelling == EndpointSpelling::Floating
                    || matches!(
                        &o.end,
                        Some(OverrideEnd::Instant(_, EndpointSpelling::Floating))
                    )
            }))
}

/// Whether every endpoint of `e` (master and edited occurrences) has the
/// master start's kind: all floating, or none. JMAP spells only such an
/// event as written (`timeZone: null` for the floating one).
pub fn uniform(e: &Event) -> bool {
    use EndpointSpelling::Floating;
    if e.is_all_day {
        return true;
    }
    let f = e.start_is_floating();
    !e.mixed_endpoints()
        && e.overrides.values().all(|o| {
            (o.start.is_none() || (o.start_spelling == Floating) == f)
                && match &o.end {
                    Some(OverrideEnd::Instant(_, s)) => (*s == Floating) == f,
                    _ => true,
                }
        })
}

/// `e` as it reads in `frame` (Graph and Google projections): unchanged
/// when nothing floats, else its [`concretize`]d copy. A copy whose
/// slots collide in the frame keeps the conversion's first reading of
/// each (a read never fails).
pub fn projected<'e>(e: &'e Event, frame: &TimeZone) -> Cow<'e, Event> {
    if !has_floating(e) {
        return Cow::Borrowed(e);
    }
    // A non-strict conversion fails only at the edge of the date domain;
    // there the record is served unconverted.
    match converted(e, frame, false, false) {
        Ok(copy) => Cow::Owned(copy),
        Err(_) => Cow::Borrowed(e),
    }
}

/// The occurrence `occ` of `master`, taken from a series framed in
/// `frame`, as a single concrete event in that frame (its instants are
/// already framed; the floating spellings go).
pub fn materialize_framed(master: &Event, occ: &super::Occurrence, frame: &TimeZone) -> Event {
    let mut e = master.materialize(occ);
    if e.start_is_floating() {
        e.time_zone = crate::timeutil::stored_zone_name(frame);
        e.start_spelling = EndpointSpelling::Inherited;
        e.written_start = None;
    }
    if e.end_spelling == EndpointSpelling::Floating {
        e.end_spelling = EndpointSpelling::Inherited;
    }
    e
}

/// Make every floating label of `e` the instant it reads in `tz`, and
/// the record a zoned one there (see the module docs). Refused when two
/// retained slots of a floating series land on one zoned slot.
pub fn concretize(e: &mut Event, tz: &TimeZone) -> Result<(), String> {
    concretize_for(e, tz, false)
}

/// [`concretize`] ahead of a write that `replaces` the schedule's dates
/// (a Graph or Google `recurrence`): those inclusions and exclusions are
/// dropped first, so they block nothing, and an edit whose slot only they
/// provided is converted by its civil key and kept for the write's
/// settle to judge against the replacement schedule. Collisions between
/// converted edits are still refused.
pub fn concretize_for(e: &mut Event, tz: &TimeZone, replaces: bool) -> Result<(), String> {
    if !has_floating(e) {
        return Ok(());
    }
    *e = converted(e, tz, true, replaces)?;
    Ok(())
}

/// Whether a Graph / Google / JMAP write to `e` must [`concretize`] it
/// first: when the write touches `timing`, or whenever `e` is not
/// [`uniform`] (a mixed record has no frame-free reading to edit, and
/// those surfaces were shown its calendar-zone projection).
pub fn must_concretize(e: &Event, timing: bool) -> bool {
    has_floating(e) && (timing || !uniform(e))
}

/// [`concretize`] `e`, then the slot `stamp` named in its floating form
/// re-resolved in the zoned series (an instance write addressed by a
/// floating instance id). Refused when that slot does not survive.
pub fn concretize_at(e: &mut Event, tz: &TimeZone, stamp: Stamp) -> Result<Stamp, String> {
    // Whether the addressed slot itself carried an edit or an exclusion:
    // if not, landing on a slot that now carries another one's (two
    // civil slots a gap resolves to one instant) would edit that one.
    let floating_series = Series::of(e);
    let own = e.overrides.contains_key(&stamp)
        || e.recurrence_exdates
            .iter()
            .any(|ex| floating_series.stamp_at(*ex) == stamp);
    concretize(e, tz)?;
    let Stamp::Floating(civil) = stamp else {
        return Ok(stamp);
    };
    let series = Series::of(e).slots_only();
    let new = series
        .slot_at_civil(civil)
        .map(|o| o.stamp())
        .ok_or("the occurrence has no slot once the series reads in its calendar zone")?;
    let taken = e.overrides.contains_key(&new)
        || e.recurrence_exdates
            .iter()
            .any(|ex| series.stamp_at(*ex) == new);
    if taken && !own {
        return Err(format!(
            "the occurrence shares its slot with another once the series reads in {}",
            tz.iana_name().unwrap_or("the calendar zone")
        ));
    }
    Ok(new)
}

/// The conversion of `src`, built whole and returned only on success.
fn converted(src: &Event, tz: &TimeZone, strict: bool, replaces: bool) -> Result<Event, String> {
    let mut old = src.clone();
    if replaces {
        old.recurrence_rdates.clear();
        old.recurrence_exdates.clear();
    }
    let mut e = old.clone();
    convert(&mut e, &old, tz, strict, replaces)?;
    Ok(e)
}

/// The civil readings that `tz` resolves to `t` (the compatible rule):
/// its own reading, and the skipped reading a gap just before it maps
/// there too.
fn readings_of(t: Timestamp, tz: &TimeZone) -> Vec<jiff::civil::DateTime> {
    let own = crate::timeutil::instant_to_local(t, tz);
    let mut out = vec![own];
    if let Some(tr) = tz
        .preceding(
            t.checked_add(jiff::SignedDuration::from_nanos(1))
                .unwrap_or(t),
        )
        .next()
    {
        let at = tr.timestamp();
        let before = tz.to_offset(
            at.checked_sub(jiff::SignedDuration::from_nanos(1))
                .unwrap_or(at),
        );
        let delta = i64::from(tr.offset().seconds()) - i64::from(before.seconds());
        let since = t.duration_since(at);
        if delta > 0
            && since >= jiff::SignedDuration::ZERO
            && since.as_secs() < delta
            && let Ok(skipped) = own.checked_sub(jiff::SignedDuration::from_secs(delta))
        {
            out.insert(0, skipped);
        }
    }
    out
}

fn convert(
    e: &mut Event,
    old: &Event,
    tz: &TimeZone,
    strict: bool,
    replaces: bool,
) -> Result<(), String> {
    let start_floating = old.start_is_floating();
    if start_floating {
        e.time_zone = crate::timeutil::stored_zone_name(tz);
        let civil = crate::timeutil::civil_utc(old.start);
        let (at, written) = crate::timeutil::written_instant(civil, Some(tz))
            .ok_or("the floating start reaches out of range")?;
        e.set_written_start(at, written.or(Some(civil)));
        if let Some(rule) = &old.recurrence_rule {
            e.recurrence_rule = Some(rewrite_until(rule, |u| match u {
                // The same whole-second cutoff the wire lowering serves.
                Until::Floating(_) => u.lowered(false, Some(tz)),
                other => Some(other),
            }));
        }
    }
    if old.end_is_floating() {
        e.end = label_in(old.end, tz);
        e.end_spelling = EndpointSpelling::Inherited;
    }
    if e.duration.is_some() {
        e.recompute_end()
            .ok_or("the duration reaches out of range")?;
    }
    e.end = e.end.max(e.start);
    let zone_label = tz.iana_name().unwrap_or("the calendar zone");
    // Inclusions first: the zoned series must hold them before any
    // retained state is re-keyed into it. Each civil label becomes the
    // instant it reads in the zone; a strict conversion refuses one that
    // falls in a gap, precedes the converted start, or lands on another
    // slot (an inclusion or a generated slot of a different civil key),
    // since a zoned series could not keep the two apart. A projection
    // merges and drops instead.
    if start_floating {
        let mut rdates = Vec::new();
        for r in &old.recurrence_rdates {
            let civil = crate::timeutil::civil_utc(*r);
            let (at, written) = crate::timeutil::written_instant(civil, Some(tz))
                .ok_or("an extra occurrence reaches out of range")?;
            if strict && written.is_some() {
                return Err(format!(
                    "an extra occurrence falls in a daylight-saving gap of {zone_label}"
                ));
            }
            if at < e.start {
                if strict {
                    return Err(format!(
                        "an extra occurrence precedes the series start once it reads in {zone_label}"
                    ));
                }
                continue;
            }
            rdates.push(at);
        }
        rdates.sort_unstable();
        let count = rdates.len();
        rdates.dedup();
        if strict && rdates.len() != count {
            return Err(format!(
                "two extra occurrences land on one instant in {zone_label}"
            ));
        }
        e.recurrence_rdates = rdates;
        if strict {
            let rule = Series::of(e);
            let rule = rule.rule_slots();
            for r in &e.recurrence_rdates {
                if let Some(slot) = rule.slot_at(&rule.stamp_at(*r))
                    && slot.civil.first() != Some(&crate::timeutil::instant_to_local(*r, tz))
                {
                    return Err(format!(
                        "an extra occurrence lands on a generated one in {zone_label}"
                    ));
                }
            }
        }
    }
    // Each retained slot (an exclusion, an edit), re-keyed by its civil
    // key into the zoned series. Slots that land on one zoned slot are
    // judged as a unit: a strict conversion refuses them; a projection
    // takes the first LIVE source in civil order (stateless sources, such
    // as a plain generated reading, included) and excludes the slot only
    // when every source was excluded. Only the
    // start and liveness of the winner survive such a collision: the
    // interval is the zoned slot's.
    let old_series = Series::of(old);
    let excluded_old: std::collections::BTreeSet<Stamp> = old
        .recurrence_exdates
        .iter()
        .map(|x| old_series.stamp_at(*x))
        .collect();
    let mut groups: BTreeMap<Stamp, Vec<Stamp>> = BTreeMap::new();
    {
        let new = Series::of(e).slots_only();
        let stateful: std::collections::BTreeSet<Stamp> = old
            .overrides
            .keys()
            .copied()
            .chain(excluded_old.iter().copied())
            .collect();
        for s in stateful {
            let target = match s {
                Stamp::Floating(civil) => match new.slot_at_civil(civil) {
                    Some(slot) => Some(slot.stamp()),
                    // Under a replacement the edit's slot may come from the
                    // replacement schedule: its civil key converts directly
                    // and the write's settle judges it.
                    None if replaces && old.overrides.contains_key(&s) => {
                        crate::timeutil::local_to_instant(civil, tz).map(Stamp::Utc)
                    }
                    None => None,
                },
                other => Some(other),
            };
            match target {
                Some(t) => groups.entry(t).or_default().push(s),
                // An edit whose slot the zoned series no longer generates
                // (a floating gap start resolves past a slot the floating
                // series had): refused rather than silently lost. An
                // exclusion of such a slot excludes nothing, and goes.
                None if strict && old.overrides.contains_key(&s) => {
                    return Err(format!(
                        "an edited occurrence has no slot once the series reads in {zone_label}"
                    ));
                }
                None => {}
            }
        }
    }
    let mut overrides = BTreeMap::new();
    let mut exdates = Vec::new();
    {
        let new = Series::of(e).slots_only();
        // A converted endpoint is spelled in the master's zone when that
        // is the frame (the master was floating), else named by the frame,
        // so it never borrows a different zone's clock.
        let spelled = if start_floating {
            EndpointSpelling::Inherited
        } else {
            match tz.iana_name() {
                Some(name) => EndpointSpelling::Named(name.to_string()),
                None => EndpointSpelling::Utc,
            }
        };
        for (key, mut sources) in groups {
            if strict && sources.len() > 1 {
                return Err(format!(
                    "two occurrences of the floating series land on one slot in {zone_label}"
                ));
            }
            if !strict
                && start_floating
                && let Stamp::Utc(t) = key
            {
                for c in readings_of(t, tz) {
                    let s = Stamp::Floating(c);
                    if !sources.contains(&s) && old_series.slot_at(&s).is_some() {
                        sources.push(s);
                    }
                }
            }
            sources.sort();
            let Some(winner) = sources
                .iter()
                .find(|s| !excluded_old.contains(s))
                .or_else(|| sources.first())
                .copied()
            else {
                continue;
            };
            if excluded_old.contains(&winner) {
                if let Some(slot) = new.slot_at(&key) {
                    exdates.push(slot.slot);
                }
                continue;
            }
            let Some(ov) = old.overrides.get(&winner) else {
                continue;
            };
            let mut ov = if sources.len() == 1 {
                ov.clone()
            } else {
                if ov.start.is_none() {
                    continue;
                }
                EventOverride {
                    start: ov.start,
                    start_spelling: ov.start_spelling.clone(),
                    written_start: ov.written_start,
                    ..EventOverride::default()
                }
            };
            if ov.start.is_some() && ov.start_spelling == EndpointSpelling::Floating {
                let civil = crate::timeutil::civil_utc(ov.start.unwrap_or(old.start));
                let (at, written) = crate::timeutil::written_instant(civil, Some(tz))
                    .ok_or("an edited occurrence reaches out of range")?;
                // A DURATION counted from a floating start beside a zoned
                // master was counted in the frame; the master's zone would
                // count it differently, so its end is pinned.
                if !start_floating && let Some(OverrideEnd::Duration(d)) = ov.end {
                    let end = d
                        .end_from(at, civil, Some(tz))
                        .ok_or("an edited occurrence reaches out of range")?;
                    ov.end = Some(OverrideEnd::Instant(end.max(at), spelled.clone()));
                }
                ov.start = Some(at);
                ov.written_start = written.filter(|_| start_floating);
                ov.start_spelling = spelled.clone();
            }
            if let Some(OverrideEnd::Instant(t, EndpointSpelling::Floating)) = &ov.end {
                ov.end = Some(OverrideEnd::Instant(label_in(*t, tz), spelled.clone()));
            }
            overrides.insert(key, ov);
        }
    }
    exdates.sort_unstable();
    exdates.dedup();
    // An edit whose ends the frame inverted (a floating start beside a
    // zoned end) read as a point at its start; that reading is what is
    // committed, never a refused inversion.
    {
        let series = Series::of(e).slots_only();
        for (key, ov) in &mut overrides {
            let Some(OverrideEnd::Instant(t, _)) = &ov.end else {
                continue;
            };
            let start = match ov.start {
                Some(s) => Some(s),
                None => series.slot_at(key).map(|o| o.slot),
            };
            if let Some(start) = start
                && *t < start
            {
                ov.end = Some(OverrideEnd::Instant(start, ov.start_spelling.clone()));
            }
        }
    }
    e.overrides = overrides;
    e.recurrence_exdates = exdates;
    Ok(())
}

/// Rewrite the `UNTIL` part of a raw RRULE through `f`, every other part
/// byte for byte (as [`super::lower_rrule`] does).
fn rewrite_until(raw: &str, f: impl Fn(Until) -> Option<Until>) -> String {
    raw.split(';')
        .map(|part| {
            let Some((key, val)) = part.split_once('=') else {
                return part.to_string();
            };
            if !key.trim().eq_ignore_ascii_case("UNTIL") {
                return part.to_string();
            }
            match Until::parse(val.trim()).and_then(&f) {
                Some(u) => format!("{key}={}", u.token()),
                None => part.to_string(),
            }
        })
        .collect::<Vec<_>>()
        .join(";")
}
