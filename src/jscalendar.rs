// src/jscalendar.rs
//
// Reconstruct iCalendar from the JSCalendar object Stalwart returns in the
// JMAP `iCalendar` property.
//
// Stalwart's `CalendarEvent/get` does NOT return an ICS string in
// `iCalendar`. It returns the JSCalendar *representation of the ICS
// component* — `{"convertedProperties":…,"name":"vevent","properties":[…]}` —
// with every standard JSCalendar property (`title`, `start`, `duration`,
// `recurrenceRule`, …) as a *sibling* of it in the same event object. The
// gateway renders EWS/EAS items from ICS, so the whole event object is
// reassembled and converted with `calcard` — the exact library Stalwart uses
// to produce it — which reproduces the source component (DTSTART/DTEND,
// RRULE/EXDATE/RECURRENCE-ID overrides, VALARM, ATTENDEE/ORGANIZER, and the
// original X-properties carried in the `iCalendar` fragment) without loss.
//
// Converted live against Stalwart's own calcard producer for the full event
// shape matrix: simple/attendee/organizer events, RRULE with COUNT/UNTIL/BYDAY,
// EXDATE, moved RECURRENCE-ID overrides, all-day (single and multi-day),
// DURATION-only, CATEGORIES/CLASS/STATUS/TRANSP, VALARM, TZID and custom
// VTIMEZONE zones, X-MS-* properties, cancellation and sequence/priority.

use serde_json::{Map, Value, json};

/// JMAP-only `CalendarEvent` properties. They are part of the JMAP object but
/// have no iCalendar counterpart, so `calcard` would otherwise emit them as
/// non-standard `JSPROP;JSPTR=…` lines.
const JMAP_ONLY_PROPERTIES: &[&str] = &[
    "id",
    "baseEventId",
    "calendarIds",
    "isDraft",
    "isOrigin",
    "mayInviteSelf",
    "mayInviteOthers",
    "hideAttendees",
    "useDefaultAlerts",
    "utcStart",
    "utcEnd",
    // Requested from Stalwart and retained on `JmapCalendarEvent::etag` for
    // concurrency tracking; it has no iCalendar counterpart.
    "@etag",
];

/// Convert a JSCalendar event (a whole `CalendarEvent/get` object, or the
/// `iCalendar` property value) into an iCalendar document.
///
/// Accepts a literal ICS string (returned verbatim) or a JSCalendar object.
/// Returns `None` when the value is neither, when it is empty, or when the
/// conversion does not produce a component.
pub fn jscalendar_event_to_ics(event: &Value) -> Option<String> {
    if let Some(ics) = event.as_str() {
        return (!ics.is_empty()).then(|| ics.to_string());
    }
    let obj = event.as_object()?;
    let entry = sanitize_event(obj);
    // Reject an object that carries no event data at all (only the `@type`
    // we defaulted, optionally `version`): it would convert to an empty
    // VEVENT, which is never useful to a caller.
    if entry.keys().all(|k| k == "@type" || k == "version") {
        return None;
    }
    let wrapped = json!({ "@type": "Group", "entries": [Value::Object(entry)] }).to_string();
    let parsed = calcard::jscalendar::JSCalendar::<String, String>::parse(&wrapped).ok()?;
    let ics = parsed.into_icalendar()?;
    let rendered = ics.to_string();
    rendered.contains("BEGIN:VEVENT").then_some(rendered)
}

/// Convert an iCalendar (ICS) document into the JSCalendar `Event` object that
/// Stalwart's `CalendarEvent/set` expects as its write payload.
///
/// Stalwart v1.1.0 **silently discards** a raw `iCalendar` string supplied to
/// `CalendarEvent/set`: the create is accepted, the event is stored, and every
/// content property (title/start/duration/…) is dropped. The write therefore
/// has to be expressed as structured JSCalendar properties, which is exactly
/// what `calcard` — the library Stalwart itself uses — produces from the same
/// ICS the gateway renders. This runs the ICS → JSCalendar half of the
/// round-trip that [`jscalendar_event_to_ics`] reverses, so the payload the
/// gateway writes is the same shape Stalwart reads back.
///
/// Returns `None` when the ICS cannot be parsed or yields no event entry.
pub fn ics_to_jscalendar_event(ics: &str) -> Option<Value> {
    let parsed = calcard::icalendar::ICalendar::parse(ics).ok()?;
    let group = parsed.into_jscalendar::<String, String>();
    let json = serde_json::to_value(group.into_inner()).ok()?;
    let entry = json.get("entries")?.as_array()?.first()?.clone();
    entry.is_object().then_some(entry)
}

/// JMAP `CalendarEvent` properties the gateway must never send in a write
/// payload: they are server-managed or immutable. `method`, `isOrigin` and
/// `baseEventId` are rejected outright by Stalwart with
/// `invalidProperties`/`This property is immutable`, while `id`,
/// `calendarIds`, `@etag`, `created`, `updated`, `sequence` and `isDraft`
/// are assigned by the server (sending a stale `sequence`/`updated` would
/// fight the server's own bookkeeping).
const SERVER_MANAGED_WRITE_PROPERTIES: &[&str] = &[
    "id",
    "baseEventId",
    "calendarIds",
    "isDraft",
    "isOrigin",
    "method",
    "created",
    "updated",
    "sequence",
    "@etag",
];

/// Optional `CalendarEvent` properties that a *replacement* update must clear
/// when the new event no longer carries them. Stalwart's `CalendarEvent/set`
/// update is a **partial patch** (verified live against v1.1.0): a property
/// absent from the patch keeps its previous value. The gateway renders a
/// complete event from ICS, so any property the fresh event does not set must
/// be explicitly nulled or stale content (a removed description, a dropped
/// attendee roster, a cancelled RRULE) would survive the update.
const CLEARABLE_ON_UPDATE_PROPERTIES: &[&str] = &[
    "description",
    "locations",
    "keywords",
    "status",
    "privacy",
    "freeBusyStatus",
    "priority",
    "recurrenceRule",
    "recurrenceOverrides",
    "participants",
    "organizerCalendarAddress",
    "alerts",
    "useDefaultAlerts",
    "relatedTo",
    // `links` is deliberately NOT cleared: Stalwart v1.3.2 stores calendar
    // attachments as `links` with a `blobId`, and the gateway's ICS rendering
    // cannot express a blob-only link. Nulling the property on every update
    // would silently destroy attachments the user can see. Attachments the
    // gateway *can* express (`href`, relayed as `ATTACH` in both directions by
    // calcard) are still replaced when the new event carries them.
    "virtualLocations",
    "color",
    "showWithoutTime",
    "timeZone",
];

/// Build the JSCalendar payload for a `CalendarEvent/set` create or update
/// from the `Event` object produced by [`ics_to_jscalendar_event`].
///
/// For an update (`for_update = true`) every [`CLEARABLE_ON_UPDATE_PROPERTIES`]
/// entry the new event does not set is inserted as an explicit `null`, turning
/// Stalwart's partial patch into a faithful replacement of the event's content.
pub fn jscalendar_write_payload(entry: &Value, for_update: bool) -> Value {
    let mut obj = entry.as_object().cloned().unwrap_or_default();
    for key in SERVER_MANAGED_WRITE_PROPERTIES {
        obj.remove(*key);
    }
    obj.entry("@type")
        .or_insert_with(|| Value::String("Event".to_string()));
    if for_update {
        for key in CLEARABLE_ON_UPDATE_PROPERTIES {
            obj.entry((*key).to_string()).or_insert(Value::Null);
        }
    }
    let mut out = Value::Object(obj);
    // Client-supplied text (SUMMARY/DESCRIPTION/LOCATION/…) reaches this payload
    // through the ICS parser; strip control characters the backend's stricter
    // v1.3.2 calendar parser refuses.
    crate::util::strip_control_chars_json(&mut out);
    out
}

/// Content-bearing JSCalendar properties whose written value must survive the
/// `CalendarEvent/set` read-back. `title` is deliberately absent: it is the
/// content marker, handled separately (see [`verify_write_round_trip`]). Only
/// properties the event actually carries are checked, so a field the gateway
/// does not write is never required on the read-back.
const VERIFIED_CONTENT_PROPERTIES: &[&str] = &[
    "description",
    "locations",
    "keywords",
    "status",
    "privacy",
    "freeBusyStatus",
    "priority",
    "recurrenceRule",
    "recurrenceOverrides",
    "participants",
    "organizerCalendarAddress",
    "alerts",
    "links",
    "virtualLocations",
    "color",
    "showWithoutTime",
    "timeZone",
    "start",
    "duration",
];

/// Why a `CalendarEvent/set` read-back failed verification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteVerificationFailure {
    /// The backend accepted the write but stored an *empty* event — the
    /// content marker (`title`, or `start` when the event has no title) is
    /// missing. This is the only condition that proves the JMAP calendar
    /// write path is lossy on this backend.
    Discarded,
    /// The content marker survived but another written content field did not
    /// match the read-back. This is NOT proof of a lossy write path (a backend
    /// may legitimately normalise a value the gateway cannot enumerate), so
    /// callers must not disable JMAP writes for it.
    Mismatch,
}

/// A failed `CalendarEvent/set` read-back verification.
///
/// The [`Display`](std::fmt::Display) text names the failing property and the
/// failure class only — never the event's title/description/etc. Event content
/// is user data and must not reach logs or deploy reports (the error is logged
/// by the EWS/RSVP call sites and embedded in the deploy probe's issue text).
#[derive(Debug, Clone, thiserror::Error)]
#[error("{message}")]
pub struct WriteVerificationError {
    kind: WriteVerificationFailure,
    message: String,
}

impl WriteVerificationError {
    /// The failure class, for callers that branch on it.
    pub fn kind(&self) -> WriteVerificationFailure {
        self.kind
    }

    /// Whether this failure proves the backend discarded the event payload.
    pub fn is_discarded(&self) -> bool {
        self.kind == WriteVerificationFailure::Discarded
    }

    fn discarded(reason: &str) -> Self {
        Self {
            kind: WriteVerificationFailure::Discarded,
            message: format!(
                "CalendarEvent/set payload was not applied ({reason}); the backend discarded the event content"
            ),
        }
    }

    fn mismatch(property: &str) -> Self {
        Self {
            kind: WriteVerificationFailure::Mismatch,
            message: format!(
                "CalendarEvent/set read-back does not match the written event (property: {property})"
            ),
        }
    }
}

/// Verify that a `CalendarEvent/get` read-back carries the content the gateway
/// just wrote. Used to fail the write path closed: if the backend accepted the
/// `CalendarEvent/set` but did not apply the payload, the caller must surface
/// an error so create/update traffic falls back to CalDAV instead of silently
/// losing the event.
///
/// Two failures are distinguished (see [`WriteVerificationFailure`]):
/// - `Discarded` — the content marker is missing from the read-back. Only this
///   proves the write path is lossy.
/// - `Mismatch` — a written content field does not match the read-back. Never
///   disables JMAP writes.
///
/// Every content field the event carries ([`VERIFIED_CONTENT_PROPERTIES`]) is
/// compared, not just the marker, so a read-back that keeps the title but
/// drops the description/locations/attendees is still caught. The comparison
/// tolerates the benign normalisations a JSCalendar backend may apply: object
/// key order (`serde_json` objects compare as maps), surrounding whitespace on
/// strings, and an omitted `@type` on nested objects.
pub fn verify_write_round_trip(
    read_back: &Value,
    entry: &Value,
) -> Result<(), WriteVerificationError> {
    // Content marker: the title, or `start` when the event has no title.
    let expected_title = entry
        .get("title")
        .and_then(Value::as_str)
        .filter(|t| !t.trim().is_empty());
    if let Some(expected) = expected_title {
        let got = read_back.get("title").and_then(Value::as_str).unwrap_or("");
        if got.trim().is_empty() {
            return Err(WriteVerificationError::discarded(
                "the read-back event has no title",
            ));
        }
        if got.trim() != expected.trim() {
            return Err(WriteVerificationError::mismatch("title"));
        }
    } else if entry.get("start").is_some() && read_back.get("start").is_none() {
        return Err(WriteVerificationError::discarded(
            "the read-back event has no start",
        ));
    }

    for key in VERIFIED_CONTENT_PROPERTIES {
        let Some(expected) = entry.get(*key).filter(|v| !v.is_null()) else {
            continue;
        };
        match read_back.get(*key) {
            Some(actual) if values_equivalent(key, expected, actual) => {}
            _ => return Err(WriteVerificationError::mismatch(key)),
        }
    }
    Ok(())
}

/// Compare a written JSCalendar value with its read-back, tolerating the
/// normalisations a backend may apply. Object key order is irrelevant because
/// `serde_json::Value` objects are maps; a nested `@type` may be dropped by the
/// server (Stalwart drops it from `relatedTo` values); and string values are
/// compared with surrounding whitespace stripped.
///
/// Every field the gateway wrote must survive unchanged. The read-back may
/// carry EXTRA keys only in the `participants` map (Stalwart adds the calendar
/// owner). Every other map — `keywords`, `locations`, `links`, `alerts`, … —
/// keeps EXACT key matching, so a backend that re-adds a removed entry is a
/// failed write. Arrays keep exact length so a dropped element (a removed
/// attendee) still fails.
fn values_equivalent(property: &str, expected: &Value, actual: &Value) -> bool {
    equivalent_at(expected, actual, property == "participants")
}

/// `lenient` marks the `participants` subtree (server-managed additions).
fn equivalent_at(expected: &Value, actual: &Value, lenient: bool) -> bool {
    match (expected, actual) {
        (Value::String(a), Value::String(b)) => a.trim() == b.trim(),
        (Value::Object(a), Value::Object(b)) => {
            let mut a = a.clone();
            let mut b = b.clone();
            a.remove("@type");
            b.remove("@type");
            let keys_match = a.keys().all(|k| b.contains_key(k))
                && (lenient || b.keys().all(|k| a.contains_key(k)));
            keys_match
                && a.iter().all(|(k, av)| {
                    let child_lenient = lenient || k == "participants";
                    b.get(k)
                        .is_some_and(|bv| equivalent_at(av, bv, child_lenient))
                })
        }
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(x, y)| equivalent_at(x, y, lenient))
        }
        _ => expected == actual,
    }
}

/// Prepare a JSCalendar event object for `calcard`'s exporter.
fn sanitize_event(obj: &Map<String, Value>) -> Map<String, Value> {
    let mut out = obj.clone();
    for key in JMAP_ONLY_PROPERTIES {
        out.remove(*key);
    }
    // `@type` is required by the JSCalendar parser; Stalwart always sets it,
    // but default it so a bare fragment still converts.
    out.entry("@type")
        .or_insert_with(|| Value::String("Event".to_string()));
    // `calcard`'s exporter asserts (in debug builds) that every participant
    // becomes either an ATTENDEE/ORGANIZER property or a PARTICIPANT
    // component. A participant with a `calendarAddress` becomes an ATTENDEE;
    // one without has neither, which trips the assertion (verified against
    // calcard 0.3.14, export/convert.rs:671) and would panic the request.
    // RFC 8984 §4.4.6 permits an addressless participant (e.g. a resource
    // booked by name), so rather than dropping it the participant is pinned to
    // a PARTICIPANT component by supplying the converted-component fragment
    // `calcard` keys on (`{"name":"participant"}`); calcard then preserves the
    // participant's name and remaining properties in the ICS instead of
    // panicking.
    if let Some(Value::Object(participants)) = out.get_mut("participants") {
        for participant in participants.values_mut() {
            let Some(obj) = participant.as_object_mut() else {
                continue;
            };
            let addressless = !obj.get("calendarAddress").is_some_and(|v| !v.is_null());
            if addressless && !obj.contains_key("iCalendar") {
                obj.insert("iCalendar".to_string(), json!({ "name": "participant" }));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests;
