use super::{
    AppState, Arc, AttachmentEcho, CalendarIdentity, CalendarItem, ClientMutationResult, Duration,
    Engine, HashSet, PerformSyncParams, SecretString, SyncIdentityCache, SyncOptions, Utc,
    apply_client_sync_mutations, calendar_event_deleted, fallback_absence_confirmed,
    generate_server_id, perform_sync, query_all_calendar_events,
    render_calendar_app_data_with_options, render_calendar_body_xml,
    render_client_mutation_responses, resource_identity, resource_identity_owned,
};
use chrono::TimeZone;
use std::fmt::Write;

#[test]
fn tombstone_only_when_snapshot_or_explicitly_destroyed() {
    // Full snapshot (initial sync or CalDAV fallback): an omitted stored
    // event is genuinely deleted.
    assert!(calendar_event_deleted(false, &HashSet::new(), "sid-1"));
    // Partial delta: an event merely absent from the change set survives.
    assert!(!calendar_event_deleted(true, &HashSet::new(), "sid-1"));
    // Partial delta: an explicitly destroyed event is removed.
    let mut destroyed = HashSet::new();
    destroyed.insert("sid-2".to_string());
    assert!(calendar_event_deleted(true, &destroyed, "sid-2"));
    assert!(!calendar_event_deleted(true, &destroyed, "sid-3"));
}

/// The CalDAV fallback's snapshot REPORT is time-filtered, so an event
/// outside the window is omitted without being deleted. Only the
/// collection's unbounded href inventory may authorize the tombstone.
#[test]
fn fallback_deletion_requires_absence_from_the_unbounded_inventory() {
    let mut live: HashSet<String> = HashSet::new();
    live.insert("/dav/cal/u/Default/old.ics".to_string());

    // Live in the inventory (an event older than the filter window): the
    // omission from the snapshot must NOT delete it.
    assert!(!fallback_absence_confirmed(
        false,
        Some(&live),
        Some("/dav/cal/u/Default/old.ics")
    ));
    // The inventory (same host, absolute URL form) still resolves to the
    // same canonical path.
    assert!(!fallback_absence_confirmed(
        false,
        Some(&live),
        Some("http://h/dav/cal/u/Default/old.ics")
    ));
    // Absent from the inventory: a confirmed deletion.
    assert!(fallback_absence_confirmed(
        false,
        Some(&live),
        Some("/dav/cal/u/Default/gone.ics")
    ));
    // A candidate whose `item_map` row is already gone (another scope's
    // confirmed deletion) stays authoritative.
    assert!(fallback_absence_confirmed(false, Some(&live), None));
    // A failed inventory read proves nothing.
    assert!(!fallback_absence_confirmed(
        true,
        Some(&live),
        Some("/dav/cal/u/Default/gone.ics")
    ));
    assert!(!fallback_absence_confirmed(true, None, None));
    // A JMAP-path caller never reaches here, but the default without a
    // stored href/inventory must stay permissive for the no-inventory case
    // the JMAP path never populates.
    assert!(fallback_absence_confirmed(false, None, None));
}

fn eastern_item() -> CalendarItem {
    CalendarItem {
        uid: "eas-tz-001".to_string(),
        subject: "Eastern Meeting".to_string(),
        // 09:00 EST = 14:00 UTC on 2025-03-02 (before DST).
        start: chrono::Utc.with_ymd_and_hms(2025, 3, 2, 14, 0, 0).unwrap(),
        end: chrono::Utc.with_ymd_and_hms(2025, 3, 2, 15, 0, 0).unwrap(),
        all_day: false,
        dtstamp: Some(chrono::Utc.with_ymd_and_hms(2025, 3, 2, 14, 0, 0).unwrap()),
        timezone: Some("America/New_York".to_string()),
        ..Default::default()
    }
}

/// [MS-ASWBXML] code page 4 (Calendar) has no token slots for
/// <Calendar:StartTimeZone>/<EndTimeZone> — the only time-zone
/// representation on the wire is the <Calendar:Timezone> byte-array
/// blob ([MS-ASCAL] §2.2.3.9). The renderer MUST NOT emit
/// StartTimeZone/EndTimeZone at all: in a WBXML response they could
/// only appear as literal inline text, which the target clients do not
/// parse as structured data. The Timezone blob itself stays mandatory
/// for non-UTC events and must carry the correct Eastern bias.
#[test]
fn eas_calendar_never_emits_startendtimezone_only_timezone_blob() {
    let item = eastern_item();
    let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
    let xml = render_calendar_app_data_with_options(&item, &options);
    assert!(
        !xml.contains("StartTimeZone"),
        "StartTimeZone must never be emitted (no code-page-4 token):\n{xml}"
    );
    assert!(
        !xml.contains("EndTimeZone"),
        "EndTimeZone must never be emitted (no code-page-4 token):\n{xml}"
    );
    // The authoritative zone carrier is still present as a real base64
    // TZI blob with the correct Eastern standard bias.
    let blob = extract_element_text(&xml, "Calendar:Timezone").unwrap();
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(blob.trim())
        .expect("Timezone is not valid base64");
    assert_eq!(
        bytes.len(),
        crate::timezone::TZ_BLOB_LEN,
        "EAS timezone blob is not the documented TZ_BLOB_LEN"
    );
    let bias = i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    assert_eq!(bias, 300, "Eastern standard bias = +300");
}

/// §14 wire-level proof: the rendered `<Calendar:Timezone>` base64 blob
/// is the authoritative zone carrier for EAS, so it must round-trip —
/// decode back to the SAME IANA id the item stores, and carry the full
/// DST rules, not just a bias: a January and a July wall clock evaluated
/// through the blob must reproduce `chrono_tz`'s ground-truth offsets
/// (which differ by the DST delta for DST zones).
#[test]
fn eas_calendar_timezone_blob_round_trips_zone_and_dst() {
    use chrono::NaiveDate;
    use chrono::Offset;
    use chrono_tz::Tz;

    for zone in [
        "America/Los_Angeles",
        "America/New_York",
        "Europe/Berlin",
        "Australia/Sydney",
        "Asia/Kolkata",
    ] {
        let tz: Tz = zone.parse().expect("valid IANA id");
        let item = CalendarItem {
            uid: format!("eas-tz-{zone}"),
            subject: "TZ round trip".to_string(),
            start: chrono::Utc.with_ymd_and_hms(2025, 1, 15, 12, 0, 0).unwrap(),
            end: chrono::Utc.with_ymd_and_hms(2025, 1, 15, 13, 0, 0).unwrap(),
            all_day: false,
            timezone: Some(zone.to_string()),
            ..Default::default()
        };
        let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
        let xml = render_calendar_app_data_with_options(&item, &options);
        let blob_b64 = extract_element_text(&xml, "Calendar:Timezone")
            .unwrap_or_else(|| panic!("{zone}: no Timezone blob rendered:\n{xml}"));
        let iana = crate::timezone::eas_timezone_blob_to_iana(&blob_b64)
            .unwrap_or_else(|| panic!("{zone}: blob decodes to no IANA id"));
        assert_eq!(iana, zone, "{zone}: blob round-trip mismatch");

        let blob = crate::timezone::decode_eas_timezone_blob(&blob_b64)
            .unwrap_or_else(|| panic!("{zone}: blob does not decode"));
        for (month, day) in [(1, 15), (7, 15)] {
            let naive = NaiveDate::from_ymd_opt(2025, month, day)
                .and_then(|d| d.and_hms_opt(12, 0, 0))
                .expect("sample date");
            let blob_minutes = crate::timezone::tzi_offset_minutes_at(&blob, naive);
            let chrono_minutes = naive
                .and_local_timezone(tz)
                .earliest()
                .map(|dt| dt.offset().fix().local_minus_utc() / 60)
                .unwrap_or_else(|| panic!("{zone}: {naive} has no chrono mapping"));
            assert_eq!(
                blob_minutes, chrono_minutes,
                "{zone}: {month:02}-{day:02} blob/chrono offset drift"
            );
        }
    }
}

/// A UTC event (no stored zone) omits the <Calendar:Timezone> blob
/// entirely — EAS clients treat a UTC event's times as absolute
/// instants, and the blob's all-zero transitions read as a failure to
/// some clients.
#[test]
fn eas_calendar_omits_timezone_blob_for_utc_event() {
    let item = CalendarItem {
        uid: "utc-001".to_string(),
        subject: "UTC Meeting".to_string(),
        start: chrono::Utc.with_ymd_and_hms(2025, 1, 1, 9, 0, 0).unwrap(),
        end: chrono::Utc.with_ymd_and_hms(2025, 1, 1, 10, 0, 0).unwrap(),
        all_day: false,
        timezone: None,
        ..Default::default()
    };
    let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
    let xml = render_calendar_app_data_with_options(&item, &options);
    assert!(
        !xml.contains("<Calendar:Timezone>"),
        "UTC event should not carry a Timezone blob:\n{xml}"
    );
    assert!(
        !xml.contains("StartTimeZone"),
        "UTC event should not carry a StartTimeZone:\n{xml}"
    );
}

fn extract_element_text(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    Some(xml[start..end].to_string())
}

/// Collection-scoped Options apply to exception bodies exactly as to the
/// parent item's body ([MS-ASCMD] §2.2.3.125.6): a negotiated Type 2
/// (HTML) preference must wrap the exception description in the
/// minimal-HTML document, and a TruncationSize must cut the exception
/// Data too.
#[test]
fn eas_calendar_exception_body_honors_negotiated_options() {
    use crate::eas_sync_options::{EasBodyPreference, EasSyncCollectionOptions};

    let item = CalendarItem {
        exceptions: vec![crate::calendar::CalendarException {
            exception_start: chrono::Utc.with_ymd_and_hms(2025, 3, 9, 14, 0, 0).unwrap(),
            deleted: false,
            subject: Some("Moved meeting".to_string()),
            description: Some("Exception description body".to_string()),
            ..Default::default()
        }],
        ..eastern_item()
    };
    let options = EasSyncCollectionOptions {
        body_preferences: vec![EasBodyPreference {
            body_type: 2,
            truncation_size: Some(1024),
            ..Default::default()
        }],
        ..Default::default()
    };
    let xml = render_calendar_app_data_with_options(&item, &options);
    let exception =
        extract_element_text(&xml, "Calendar:Exception").expect("no exception rendered");
    assert!(
        exception.contains("<AirSyncBase:Type>2</AirSyncBase:Type>"),
        "exception body must honor the negotiated HTML preference:\n{exception}"
    );
    assert!(
        exception.contains("&lt;html&gt;&lt;body&gt;&lt;div&gt;Exception description body"),
        "exception body must be served as a minimal HTML document (XML-escaped):\n{exception}"
    );
    // And with no preferences the native plain text is served.
    let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
    let xml = render_calendar_app_data_with_options(&item, &options);
    let exception =
        extract_element_text(&xml, "Calendar:Exception").expect("no exception rendered");
    assert!(
        exception.contains("<AirSyncBase:Type>1</AirSyncBase:Type>"),
        "default options must serve the native plain text:\n{exception}"
    );
}

/// A Type 2 (HTML) preference that fits the plain description can be
/// AllOrNone-skipped once the minimal-HTML wrapper grows it past the
/// limit: [MS-ASAIRS] §2.2.2.3.2 forbids serving the truncated body, so
/// the re-negotiation must withhold the Data — and if a Type 1 fallback
/// exists in the chain, the served format must switch to it with the
/// Type 1 limit, never an HTML body truncated at the plain limit.
#[test]
fn eas_calendar_all_or_none_uses_converted_body_size() {
    use crate::eas_sync_options::{EasBodyPreference, EasSyncCollectionOptions};

    let mut item = CalendarItem {
        uid: "aon-001".to_string(),
        subject: "Review".to_string(),
        start: chrono::Utc.with_ymd_and_hms(2025, 3, 4, 9, 0, 0).unwrap(),
        end: chrono::Utc.with_ymd_and_hms(2025, 3, 4, 10, 0, 0).unwrap(),
        ..Default::default()
    };
    // The plain description is 100 bytes, so the first negotiation picks
    // the Type 2 preference (100 <= 120); plain_to_minimal_html grows it
    // past 120, so the re-negotiation skips it.
    let description = "d".repeat(100);
    let converted_len = crate::email::plain_to_minimal_html(&description).len();
    assert!(
        converted_len > 120,
        "fixture must convert past the all-or-none limit: {converted_len}"
    );
    item.description.clone_from(&description);

    // No fallback: the client forbade truncated HTML, so no Data.
    let options = EasSyncCollectionOptions {
        body_preferences: vec![EasBodyPreference {
            body_type: 2,
            truncation_size: Some(120),
            all_or_none: Some(true),
            ..Default::default()
        }],
        ..Default::default()
    };
    let xml = render_calendar_body_xml(&item.description, &options);
    assert!(
        xml.contains("<AirSyncBase:Type>1</AirSyncBase:Type>"),
        "the withheld announcement must carry the native type:\n{xml}"
    );
    assert!(
        !xml.contains("<AirSyncBase:Data>"),
        "AllOrNone must withhold the Data of a converted body that grew past the limit:\n{xml}"
    );
    assert!(
        !xml.contains("<AirSyncBase:Truncated>1"),
        "nothing was served, so Truncated must be absent:\n{xml}"
    );

    // With a truncatable Type 1 fallback the chain falls back to plain
    // text at the TYPE 1 limit — the HTML conversion is abandoned.
    let options = EasSyncCollectionOptions {
        body_preferences: vec![
            EasBodyPreference {
                body_type: 2,
                truncation_size: Some(120),
                all_or_none: Some(true),
                ..Default::default()
            },
            EasBodyPreference {
                body_type: 1,
                truncation_size: Some(50),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let xml = render_calendar_body_xml(&item.description, &options);
    assert!(
        xml.contains("<AirSyncBase:Type>1</AirSyncBase:Type>"),
        "fallback must serve the native plain type after the Type 2 skip:\n{xml}"
    );
    assert!(
        xml.matches('d').count() >= 50,
        "the plain fallback serves the description itself:\n{xml}"
    );
    assert!(
        xml.contains("<AirSyncBase:Truncated>1"),
        "the 100-byte description cut at the Type 1 limit of 50 is truncated:\n{xml}"
    );
}

#[test]
fn eas_calendar_omits_bonus_timezone_elements_for_explicit_utc_zone() {
    // An event whose stored timezone is an explicit UTC id (not just an
    // absent `timezone`) must still omit `Timezone`. The canonical UTC
    // ids carry no offset/DST, so emitting a zeroed TZI blob would be
    // redundant (and several EAS clients reject it). Guards the
    // `is_utc_zone` gate added for C6.
    for utc_id in ["UTC", "Etc/UTC", "GMT"] {
        let item = CalendarItem {
            uid: format!("utc-002-{utc_id}"),
            subject: "UTC Meeting".to_string(),
            start: chrono::Utc.with_ymd_and_hms(2025, 1, 1, 9, 0, 0).unwrap(),
            end: chrono::Utc.with_ymd_and_hms(2025, 1, 1, 10, 0, 0).unwrap(),
            all_day: false,
            timezone: Some(utc_id.to_string()),
            ..Default::default()
        };
        let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
        let xml = render_calendar_app_data_with_options(&item, &options);
        assert!(
            !xml.contains("<Calendar:Timezone>"),
            "explicit UTC ({utc_id}) event must omit <Calendar:Timezone>:\n{xml}"
        );
    }
}

// ---- Calendar delta-path end-to-end tests (AUDIT3 findings #5/#6/#7) ----

use serde_json::{Value, json};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// Shared state for the scripted calendar JMAP stub.
#[derive(Clone)]
struct CalStub {
    base: String,
    /// Scripted `CalendarEvent/changes` response argument objects, served
    /// in order; the last one repeats if a call exceeds the script.
    changes_pages: std::sync::Arc<Mutex<Vec<Value>>>,
    change_idx: std::sync::Arc<AtomicUsize>,
    /// Full event objects returned by `CalendarEvent/get`.
    events: std::sync::Arc<Mutex<Vec<Value>>>,
    query_state: std::sync::Arc<String>,
    get_state: std::sync::Arc<String>,
    /// Every parsed request body, for assertions.
    recorded: std::sync::Arc<Mutex<Vec<Value>>>,
    /// When set, `CalendarEvent/changes` answers with this method error.
    changes_error: std::sync::Arc<Option<String>>,
    /// Reported `CalendarEvent/query` total; 0 means "use the event count".
    query_total: std::sync::Arc<AtomicUsize>,
    /// When true, `CalendarEvent/query` honours `position`/`limit` like the
    /// real backend (paging a sorted id list), instead of returning the
    /// whole list on every call.
    honour_position: std::sync::Arc<AtomicBool>,
    /// When true, each `CalendarEvent/query` page reports a DIFFERENT
    /// `queryState` (the position is appended), modelling a result set that
    /// changes while it is paged.
    query_state_drift: std::sync::Arc<AtomicBool>,
    /// Calendar objects returned by `Calendar/get`, used by the folder
    /// scoping path (`resolve_calendar_id_for_href`).
    calendars: std::sync::Arc<Mutex<Vec<Value>>>,
    /// CalDAV surface calls (method, path) recorded by the fallback route.
    dav_calls: std::sync::Arc<Mutex<Vec<(String, String)>>>,
    /// Scripted `REPORT` answers `(status, body)` served in order; the last
    /// one repeats. Empty means "207 with an empty multistatus" (the default
    /// for tests whose CalDAV collection holds nothing). The SNAPSHOT script
    /// answers a `calendar-query` asking for `calendar-data`; the INVENTORY
    /// script answers the etag-only query, so the two are scripted
    /// independently of call order.
    dav_reports: std::sync::Arc<Mutex<Vec<(u16, String)>>>,
    dav_report_idx: std::sync::Arc<AtomicUsize>,
    dav_inventory: std::sync::Arc<Mutex<Vec<(u16, String)>>>,
    dav_inventory_idx: std::sync::Arc<AtomicUsize>,
    /// Body served for a CalDAV `GET` of a resource (the stored event the
    /// mutation Change path re-reads).
    dav_get_body: std::sync::Arc<Mutex<Option<String>>>,
}

impl CalStub {
    fn with_calendars(self, calendars: Vec<Value>) -> Self {
        // Mutate the shared `Calendar/get` list in place: the router holds a
        // clone of this stub, so replacing the `Arc` would not reach it.
        *self.calendars.lock().unwrap() = calendars;
        self
    }

    /// Script the CalDAV SNAPSHOT `REPORT` answers in call order.
    fn with_report_script(self, reports: Vec<(u16, String)>) -> Self {
        *self.dav_reports.lock().unwrap() = reports;
        self.dav_report_idx
            .store(0, std::sync::atomic::Ordering::SeqCst);
        self
    }

    /// Script the CalDAV etag-only INVENTORY `REPORT` answers in call order.
    fn with_inventory_script(self, reports: Vec<(u16, String)>) -> Self {
        *self.dav_inventory.lock().unwrap() = reports;
        self.dav_inventory_idx
            .store(0, std::sync::atomic::Ordering::SeqCst);
        self
    }

    /// Script the body a CalDAV `GET` of a resource returns (the stored event
    /// the mutation Change path re-reads).
    fn with_get_body(self, body: &str) -> Self {
        *self.dav_get_body.lock().unwrap() = Some(body.to_string());
        self
    }

    /// Replace the scripted `CalendarEvent/changes` pages and reset the page
    /// cursor, so a second `Sync` in the same test can script a new delta.
    fn set_changes(&self, pages: Vec<Value>) {
        *self.changes_pages.lock().unwrap() = pages;
        self.change_idx
            .store(0, std::sync::atomic::Ordering::SeqCst);
    }
}

async fn spawn_calendar_stub(
    changes_pages: Vec<Value>,
    events: Vec<Value>,
    query_state: &str,
    get_state: &str,
    changes_error: Option<String>,
) -> CalStub {
    use axum::response::Response;
    use axum::routing::{any, get, post};

    async fn session(axum::Extension(s): axum::Extension<CalStub>) -> axum::Json<Value> {
        axum::Json(json!({
            "apiUrl": s.base,
            "downloadUrl": format!("{}/download/{{accountId}}/{{blobId}}", s.base),
            "uploadUrl": format!("{}/upload/{{accountId}}", s.base),
            "eventSourceUrl": format!("{}/eventsource", s.base),
            "state": "s",
            "username": "u",
            "accounts": {
                "acct": { "name": "u", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {} }
            },
            "primaryAccounts": { crate::jmap::JMAP_CAL_CAPABILITY: "acct" },
            "capabilities": {
                crate::jmap::JMAP_CORE_CAPABILITY: { "maxObjectsInGet": 500 },
                crate::jmap::JMAP_CAL_CAPABILITY: {},
            },
        }))
    }

    async fn api(
        axum::Extension(s): axum::Extension<CalStub>,
        axum::Json(body): axum::Json<Value>,
    ) -> axum::Json<Value> {
        s.recorded.lock().unwrap().push(body.clone());
        let calls = body
            .get("methodCalls")
            .and_then(|c| c.as_array())
            .cloned()
            .unwrap_or_default();
        let mut responses = Vec::new();
        for call in calls {
            let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
            let args = call.get(1).cloned().unwrap_or(Value::Null);
            let id = call.get(2).and_then(|v| v.as_str()).unwrap_or("x");
            match name {
                "CalendarEvent/changes" => {
                    if let Some(err) = s.changes_error.as_ref() {
                        responses.push(json!([
                            "error",
                            { "type": err, "description": "scripted" },
                            id
                        ]));
                        continue;
                    }
                    let idx = s.change_idx.fetch_add(1, Ordering::SeqCst);
                    let pages = s.changes_pages.lock().unwrap();
                    let page = pages
                        .get(idx)
                        .or_else(|| pages.last())
                        .cloned()
                        .unwrap_or_else(|| json!({}));
                    responses.push(json!(["CalendarEvent/changes", page, id]));
                }
                "CalendarEvent/query" => {
                    // Honour `filter.inCalendarIds` (draft-ietf-jmap-
                    // calendars §5.11.1) so a scoped query sees only its
                    // own calendar's events, matching a real backend.
                    let want_cal: Vec<String> = args
                        .get("filter")
                        .and_then(|f| f.get("inCalendarIds"))
                        .and_then(|v| v.as_array())
                        .map(|a| {
                            a.iter()
                                .filter_map(|v| v.as_str())
                                .map(String::from)
                                .collect()
                        })
                        .unwrap_or_default();
                    let mut ids: Vec<String> = s
                        .events
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|e| {
                            want_cal.is_empty()
                                || e.get("calendarIds")
                                    .and_then(|v| v.as_object())
                                    .map(|m| want_cal.iter().any(|c| m.contains_key(c)))
                                    .unwrap_or(false)
                        })
                        .filter_map(|e| e.get("id").and_then(|v| v.as_str()).map(String::from))
                        .collect();
                    ids.sort();
                    let total = s.query_total.load(Ordering::SeqCst);
                    let total = if total == 0 { ids.len() } else { total };
                    let page_ids = if s.honour_position.load(Ordering::SeqCst) {
                        let position =
                            args.get("position").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                        let limit =
                            args.get("limit").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                        let end = position.saturating_add(limit).min(ids.len());
                        let start = position.min(ids.len());
                        ids[start..end].to_vec()
                    } else {
                        ids
                    };
                    let position = args.get("position").and_then(|v| v.as_u64()).unwrap_or(0);
                    let query_state = if s.query_state_drift.load(Ordering::SeqCst) {
                        format!("{}-{position}", s.query_state)
                    } else {
                        s.query_state.as_str().to_string()
                    };
                    responses.push(json!([
                        "CalendarEvent/query",
                        { "ids": page_ids, "total": total, "queryState": query_state },
                        id
                    ]));
                }
                "CalendarEvent/get" => {
                    // Resolve the `#ids` back-reference (RFC 8620 §5.5) to
                    // the earlier `CalendarEvent/query` result, so a scoped
                    // query's `filter.inCalendarIds` is actually honoured.
                    // Without this the stub returns EVERY event and a
                    // scoping regression (query construction vs. response
                    // rendering) stays invisible.
                    let want: Vec<String> =
                        if let Some(arr) = args.get("ids").and_then(|v| v.as_array()) {
                            // An explicitly empty `ids` array selects nothing:
                            // an empty calendar must not receive another
                            // calendar's events.
                            if arr.is_empty() {
                                Vec::new()
                            } else {
                                arr.iter()
                                    .filter_map(|v| v.as_str())
                                    .map(String::from)
                                    .collect()
                            }
                        } else if let Some(result_of) = args
                            .get("#ids")
                            .and_then(|v| v.get("resultOf"))
                            .and_then(|v| v.as_str())
                        {
                            responses
                                .iter()
                                .find(|r| r.get(2).and_then(|v| v.as_str()) == Some(result_of))
                                .and_then(|r| r.get(1))
                                .and_then(|r| r.get("ids"))
                                .and_then(|v| v.as_array())
                                .map(|a| {
                                    a.iter()
                                        .filter_map(|v| v.as_str())
                                        .map(String::from)
                                        .collect()
                                })
                                .unwrap_or_default()
                        } else {
                            Vec::new()
                        };
                    let list: Vec<Value> = s
                        .events
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|e| {
                            want.is_empty()
                                || e.get("id")
                                    .and_then(|v| v.as_str())
                                    .map(|i| want.iter().any(|w| w == i))
                                    .unwrap_or(false)
                        })
                        .cloned()
                        .collect();
                    responses.push(json!([
                            "CalendarEvent/get",
                            { "accountId": "acct", "state": s.get_state.as_str(), "list": list, "notFound": [] },
                            id
                        ]));
                }
                "Calendar/get" => {
                    let list = s.calendars.lock().unwrap().clone();
                    responses.push(json!([
                        "Calendar/get",
                        { "accountId": "acct", "state": "cs", "list": list },
                        id
                    ]));
                }
                _ => {}
            }
        }
        axum::Json(json!({ "methodResponses": responses }))
    }

    /// CalDAV fallback surface: records PUT/PROPFIND and answers PROPFIND
    /// with the collections `find_user_calendars` expects.
    async fn dav(
        axum::Extension(s): axum::Extension<CalStub>,
        method: axum::http::Method,
        uri: axum::http::Uri,
        body: String,
    ) -> Response {
        s.dav_calls
            .lock()
            .unwrap()
            .push((method.as_str().to_string(), uri.path().to_string()));
        if method.as_str() == "PROPFIND" {
            let names: Vec<String> = s
                .calendars
                .lock()
                .unwrap()
                .iter()
                .filter_map(|c| c.get("id").and_then(|v| v.as_str()).map(String::from))
                .collect();
            let mut responses = String::new();
            for name in names {
                let _ = write!(
                    responses,
                    "<D:response><D:href>{}/{}/</D:href><D:propstat><D:prop>\
<D:resourcetype><D:collection/><C:calendar/></D:resourcetype>\
<D:displayname>{name}</D:displayname></D:prop><D:status>HTTP/1.1 200 OK</D:status>\
</D:propstat></D:response>",
                    uri.path().trim_end_matches('/'),
                    name
                );
            }
            let body = format!(
                "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
<D:multistatus xmlns:D=\"DAV:\" xmlns:C=\"urn:ietf:params:xml:ns:caldav\">{responses}</D:multistatus>"
            );
            return Response::builder()
                .status(207)
                .header("content-type", "application/xml; charset=utf-8")
                .body(axum::body::Body::from(body))
                .unwrap();
        }
        if method.as_str() == "REPORT" {
            // RFC 4791 §7.8: a `calendar-query` REPORT answers 207 with a
            // DAV multistatus. The default snapshot is empty (events are
            // delivered over JMAP by the other tests); a test that needs a
            // specific snapshot or inventory scripts it. The two queries are
            // told apart by the requested props: the inventory asks for
            // `getetag` alone, the snapshot also asks for `calendar-data`.
            let scripted = {
                let (script, cursor) = if body.contains("calendar-data") {
                    (&s.dav_reports, &s.dav_report_idx)
                } else {
                    (&s.dav_inventory, &s.dav_inventory_idx)
                };
                let reports = script.lock().unwrap();
                if reports.is_empty() {
                    None
                } else {
                    let idx = cursor.fetch_add(1, Ordering::SeqCst);
                    Some(
                        reports
                            .get(idx)
                            .or_else(|| reports.last())
                            .cloned()
                            .unwrap(),
                    )
                }
            };
            let (status, body) = scripted.unwrap_or_else(|| {
                (
                    207,
                    "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
<D:multistatus xmlns:D=\"DAV:\" />"
                        .to_string(),
                )
            });
            return Response::builder()
                .status(status)
                .header("content-type", "application/xml; charset=utf-8")
                .body(axum::body::Body::from(body))
                .unwrap();
        }
        if method.as_str() == "GET" {
            let body = s.dav_get_body.lock().unwrap().clone().unwrap_or_default();
            return Response::builder()
                .status(200)
                .header("etag", "\"dav-etag\"")
                .header("content-type", "text/calendar; charset=utf-8")
                .body(axum::body::Body::from(body))
                .unwrap();
        }
        if method.as_str() == "PUT" {
            return Response::builder()
                .status(201)
                .header("etag", "\"dav-etag\"")
                .body(axum::body::Body::from(body))
                .unwrap();
        }
        Response::builder()
            .status(200)
            .body(axum::body::Body::empty())
            .unwrap()
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
    let stub = CalStub {
        base: base.clone(),
        changes_pages: std::sync::Arc::new(Mutex::new(changes_pages)),
        change_idx: std::sync::Arc::new(AtomicUsize::new(0)),
        events: std::sync::Arc::new(Mutex::new(events)),
        query_state: std::sync::Arc::new(query_state.to_string()),
        get_state: std::sync::Arc::new(get_state.to_string()),
        recorded: std::sync::Arc::new(Mutex::new(Vec::new())),
        changes_error: std::sync::Arc::new(changes_error),
        query_total: std::sync::Arc::new(AtomicUsize::new(0)),
        honour_position: std::sync::Arc::new(AtomicBool::new(false)),
        query_state_drift: std::sync::Arc::new(AtomicBool::new(false)),
        calendars: std::sync::Arc::new(Mutex::new(Vec::new())),
        dav_calls: std::sync::Arc::new(Mutex::new(Vec::new())),
        dav_reports: std::sync::Arc::new(Mutex::new(Vec::new())),
        dav_report_idx: std::sync::Arc::new(AtomicUsize::new(0)),
        dav_inventory: std::sync::Arc::new(Mutex::new(Vec::new())),
        dav_inventory_idx: std::sync::Arc::new(AtomicUsize::new(0)),
        dav_get_body: std::sync::Arc::new(Mutex::new(None)),
    };
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api))
        .fallback(any(dav))
        .layer(axum::Extension(stub.clone()));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    stub
}

fn stub_event(id: &str, uid: &str, title: &str) -> Value {
    json!({
        "id": id,
        "uid": uid,
        "title": title,
        "start": "2026-01-05T09:00:00",
        "timeZone": "Europe/Berlin",
        "duration": "PT1H",
        "iCalendar": {
            "convertedProperties": { "duration": { "name": "dtend" } },
            "name": "vevent"
        }
    })
}

/// A stub event carrying an explicit `calendarIds` membership, so the
/// scoped prime/delta paths can filter by calendar.
fn scoped_event(id: &str, uid: &str, title: &str, calendar_id: &str) -> Value {
    let mut event = stub_event(id, uid, title);
    event["calendarIds"] = json!({ calendar_id: true });
    event
}

async fn calendar_sync_state(jmap_base: &str) -> Arc<AppState> {
    use crate::models::AppState;
    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .expect("in-memory storage");
    storage.init_schema().await.expect("schema init");
    let cfg = crate::config::Config {
        jmap_base: jmap_base.to_string(),
        email_enabled: true,
        prefer_jmap_calendar: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    Arc::new(AppState::new(cfg, Arc::new(storage)))
}

/// State whose CalDAV base points at the same stub, for the client-mutation
/// path (which writes through CalDAV).
async fn calendar_mutation_state(base: &str) -> Arc<AppState> {
    use crate::models::AppState;
    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .expect("in-memory storage");
    storage.init_schema().await.expect("schema init");
    let cfg = crate::config::Config {
        jmap_base: base.to_string(),
        caldav_base: base.to_string(),
        email_enabled: true,
        prefer_jmap_calendar: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    Arc::new(AppState::new(cfg, Arc::new(storage)))
}

/// State whose CalDAV base points at the stub with `prefer_jmap_calendar`
/// DISABLED, so a calendar `Sync` always takes the CalDAV fallback (which
/// queries exactly ONE collection).
async fn caldav_only_calendar_state(base: &str) -> Arc<AppState> {
    use crate::models::AppState;
    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .expect("in-memory storage");
    storage.init_schema().await.expect("schema init");
    let cfg = crate::config::Config {
        jmap_base: base.to_string(),
        caldav_base: base.to_string(),
        email_enabled: true,
        prefer_jmap_calendar: false,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    Arc::new(AppState::new(cfg, Arc::new(storage)))
}

async fn run_calendar_sync(state: &Arc<AppState>, incoming_sync_key: &str) -> String {
    run_calendar_sync_for(state, "calendar", "calendar", incoming_sync_key).await
}

/// Drive a calendar `Sync` for an explicit `collection_id` /
/// `state_collection_id` (a custom calendar-family folder uses its CalDAV
/// href as the CollectionId and a device-scoped state key).
async fn run_calendar_sync_for(
    state: &Arc<AppState>,
    collection_id: &str,
    state_collection_id: &str,
    incoming_sync_key: &str,
) -> String {
    let opts = SyncOptions {
        window_size: 100,
        get_changes: true,
        filter_start: Utc::now() - Duration::weeks(52),
        body_options: crate::eas_sync_options::EasSyncCollectionOptions::default(),
    };
    perform_sync(&PerformSyncParams {
        state: state.clone(),
        owner: "user@example.com",
        collection_id,
        state_collection_id,
        incoming_sync_key,
        content_class: "Calendar",
        opts,
        username: "user@example.com",
        password: "pw",
        client_mutation_responses: "",
        identity_cache: None,
    })
    .await
    .expect("perform_sync")
}

/// Finding #5: a `CalendarEvent/changes` chain that reports
/// `hasMoreChanges` must be drained to the FINAL `newState`, and every
/// page's events delivered. Storing an intermediate state would make the
/// next delta skip the undrained pages.
#[tokio::test]
async fn calendar_delta_drains_all_pages_and_stores_final_state() {
    let page1 = json!({
        "accountId": "acct", "oldState": "s0", "newState": "s1",
        "hasMoreChanges": true,
        "created": ["e1"], "updated": [], "destroyed": []
    });
    let page2 = json!({
        "accountId": "acct", "oldState": "s1", "newState": "s2",
        "hasMoreChanges": false,
        "created": ["e2"], "updated": [], "destroyed": []
    });
    let stub = spawn_calendar_stub(
        vec![page1, page2],
        vec![
            stub_event("e1", "uid-e1", "Event One"),
            stub_event("e2", "uid-e2", "Event Two"),
        ],
        "query-s",
        "get-s",
        None,
    )
    .await;
    let state = calendar_sync_state(&stub.base).await;
    state
        .storage
        .set_sync_key("user@example.com", "calendar", "key-1", Some("s0"))
        .await
        .unwrap();

    let xml = run_calendar_sync(&state, "key-1").await;
    assert!(xml.contains("uid-e1"), "page 1 event delivered:\n{xml}");
    assert!(xml.contains("uid-e2"), "page 2 event delivered:\n{xml}");

    let (_, token) = state
        .storage
        .get_sync_key("user@example.com", "calendar")
        .await
        .unwrap()
        .expect("sync key persisted");
    assert_eq!(
        token.as_deref(),
        Some("s2"),
        "final state, not an intermediate"
    );

    // The delta must have walked two `CalendarEvent/changes` pages.
    let rec = stub.recorded.lock().unwrap().clone();
    let changes_calls: Vec<_> = rec
        .iter()
        .filter(|b| b.to_string().contains("CalendarEvent/changes"))
        .collect();
    assert_eq!(changes_calls.len(), 2, "both pages requested");
}

/// Finding #7: the initial prime stores the `CalendarEvent/get` data-type
/// `state` — the token `CalendarEvent/changes` accepts — not the query's
/// `queryState`.
#[tokio::test]
async fn calendar_prime_stores_get_state_not_query_state() {
    let stub = spawn_calendar_stub(
        vec![],
        vec![stub_event("e1", "uid-e1", "Event One")],
        "query-7",
        "get-9",
        None,
    )
    .await;
    let state = calendar_sync_state(&stub.base).await;

    let xml = run_calendar_sync(&state, "0").await;
    assert!(xml.contains("uid-e1"), "prime delivers the event:\n{xml}");

    let (_, token) = state
        .storage
        .get_sync_key("user@example.com", "calendar")
        .await
        .unwrap()
        .expect("sync key persisted");
    assert_eq!(
        token.as_deref(),
        Some("get-9"),
        "the CalendarEvent/get state, not queryState"
    );
}

/// Finding #7: a `cannotCalculateChanges` reply re-primes from a full
/// query (instead of falling back to CalDAV) and stores the fresh state.
#[tokio::test]
async fn calendar_cannot_calculate_changes_reprimes() {
    let stub = spawn_calendar_stub(
        vec![],
        vec![stub_event("e1", "uid-e1", "Event One")],
        "query-7",
        "get-9",
        Some("cannotCalculateChanges".to_string()),
    )
    .await;
    let state = calendar_sync_state(&stub.base).await;
    state
        .storage
        .set_sync_key("user@example.com", "calendar", "key-1", Some("stale"))
        .await
        .unwrap();

    let xml = run_calendar_sync(&state, "key-1").await;
    assert!(
        xml.contains("uid-e1"),
        "re-prime must deliver the event:\n{xml}"
    );
    assert!(
        xml.contains("<Status>1</Status>"),
        "re-prime must succeed, not fall back to CalDAV:\n{xml}"
    );

    let (_, token) = state
        .storage
        .get_sync_key("user@example.com", "calendar")
        .await
        .unwrap()
        .expect("sync key persisted");
    assert_eq!(token.as_deref(), Some("get-9"), "fresh state stored");
}

/// Finding #6: the same event object yields the same content-hash etag on
/// the initial prime and a later delta, so etag-based change detection is
/// stable across both paths.
#[tokio::test]
async fn calendar_etag_is_stable_across_prime_and_delta() {
    let event = stub_event("e1", "uid-e1", "Event One");
    let expected = crate::jmap::calendar_event_etag(&event, None);

    // Prime.
    let prime = spawn_calendar_stub(vec![], vec![event.clone()], "q", "get-s", None).await;
    let prime_state = calendar_sync_state(&prime.base).await;
    run_calendar_sync(&prime_state, "0").await;
    let stored_prime = prime_state
        .storage
        .list_ews_items("user@example.com", 16, 0)
        .await
        .unwrap();
    assert_eq!(stored_prime.len(), 1);
    assert_eq!(stored_prime[0].etag.as_deref(), Some(expected.as_str()));

    // Delta.
    let page = json!({
        "accountId": "acct", "oldState": "s0", "newState": "s1",
        "hasMoreChanges": false,
        "created": [], "updated": ["e1"], "destroyed": []
    });
    let delta = spawn_calendar_stub(vec![page], vec![event], "q", "get-s", None).await;
    let delta_state = calendar_sync_state(&delta.base).await;
    delta_state
        .storage
        .set_sync_key("user@example.com", "calendar", "key-1", Some("s0"))
        .await
        .unwrap();
    run_calendar_sync(&delta_state, "key-1").await;
    let stored_delta = delta_state
        .storage
        .list_ews_items("user@example.com", 16, 0)
        .await
        .unwrap();
    assert_eq!(stored_delta.len(), 1);
    assert_eq!(
        stored_delta[0].etag.as_deref(),
        Some(expected.as_str()),
        "the delta etag must match the prime etag for unchanged content"
    );
}

/// A clipped delta window (MoreAvailable) must NOT advance the stored
/// token: the undelivered changes are still behind the old token, and the
/// next Sync re-derives them (the already-delivered ones are filtered by
/// the `item_map` etag comparison).
#[tokio::test]
async fn calendar_clipped_window_preserves_token() {
    let page = json!({
        "accountId": "acct", "oldState": "s0", "newState": "s1",
        "hasMoreChanges": false,
        "created": ["e1", "e2"], "updated": [], "destroyed": []
    });
    let stub = spawn_calendar_stub(
        vec![page],
        vec![
            stub_event("e1", "uid-e1", "Event One"),
            stub_event("e2", "uid-e2", "Event Two"),
        ],
        "q",
        "get-s",
        None,
    )
    .await;
    let state = calendar_sync_state(&stub.base).await;
    state
        .storage
        .set_sync_key("user@example.com", "calendar", "key-1", Some("s0"))
        .await
        .unwrap();

    // Window of 1: only one of the two changed events fits.
    let opts = SyncOptions {
        window_size: 1,
        get_changes: true,
        filter_start: Utc::now() - Duration::weeks(52),
        body_options: crate::eas_sync_options::EasSyncCollectionOptions::default(),
    };
    let xml = perform_sync(&PerformSyncParams {
        state: state.clone(),
        owner: "user@example.com",
        collection_id: "calendar",
        state_collection_id: "calendar",
        incoming_sync_key: "key-1",
        content_class: "Calendar",
        opts,
        username: "user@example.com",
        password: "pw",
        client_mutation_responses: "",
        identity_cache: None,
    })
    .await
    .expect("perform_sync");

    assert!(
        xml.contains("<MoreAvailable/>"),
        "a clipped window must signal MoreAvailable:\n{xml}"
    );
    let (_, token) = state
        .storage
        .get_sync_key("user@example.com", "calendar")
        .await
        .unwrap()
        .expect("sync key persisted");
    assert_eq!(
        token.as_deref(),
        Some("s0"),
        "a clipped window must keep the old token so the next delta re-derives the set"
    );
}

/// A prime whose query reports more events than it returned (a truncated
/// snapshot) must NOT tombstone stored events that are absent from it.
#[tokio::test]
async fn calendar_truncated_prime_does_not_tombstone() {
    let stub = spawn_calendar_stub(
        vec![],
        vec![stub_event("e2", "uid-e2", "Event Two")],
        "q",
        "get-s",
        None,
    )
    .await;
    // The server says there are more events than the page carries.
    stub.query_total.store(50, Ordering::SeqCst);
    let state = calendar_sync_state(&stub.base).await;
    // A stored event absent from the (truncated) page.
    state
        .storage
        .upsert_item_map(
            "user@example.com",
            "jmap://calendar/acct/e1",
            "jmap://calendar/acct/e1",
            "sid-e1",
            "uid-e1",
            "old-etag",
        )
        .await
        .unwrap();

    run_calendar_sync(&state, "0").await;

    let stored = state
        .storage
        .list_ews_items("user@example.com", 16, 0)
        .await
        .unwrap();
    let ids: Vec<&str> = stored.iter().map(|r| r.server_id.as_str()).collect();
    assert!(
        ids.contains(&"sid-e1"),
        "a truncated prime must not delete the event it did not return: {ids:?}"
    );
}

/// `query_all_calendar_events` must page `CalendarEvent/query` by
/// `position` until every id in `total` has been seen, so a backend that
/// caps query page size never silently truncates the prime snapshot.
#[tokio::test]
async fn calendar_prime_pages_query_by_position() {
    let stub = spawn_calendar_stub(
        vec![],
        vec![
            stub_event("e1", "uid-e1", "Event One"),
            stub_event("e2", "uid-e2", "Event Two"),
            stub_event("e3", "uid-e3", "Event Three"),
            stub_event("e4", "uid-e4", "Event Four"),
        ],
        "query-7",
        "get-9",
        None,
    )
    .await;
    stub.honour_position.store(true, Ordering::SeqCst);
    let state = calendar_sync_state(&stub.base).await;
    let xml = run_calendar_sync(&state, "0").await;

    let adds = xml.matches("<Add><ServerId>").count();
    assert_eq!(
        adds, 4,
        "all 4 events must be delivered across query pages:\n{xml}"
    );
    let recorded = stub.recorded.lock().unwrap().clone();
    let mut positions = Vec::new();
    for body in &recorded {
        let calls = body
            .get("methodCalls")
            .and_then(|c| c.as_array())
            .cloned()
            .unwrap_or_default();
        for call in calls.iter() {
            let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
            if name == "CalendarEvent/query"
                && let Some(position) = call
                    .get(1)
                    .and_then(|a| a.get("position"))
                    .and_then(|v| v.as_u64())
            {
                positions.push(position);
            }
        }
    }
    assert!(
        !positions.is_empty(),
        "the client must page the query by position: {recorded:?}"
    );
    assert_eq!(
        positions[0], 0,
        "the first query page starts at position 0: {recorded:?}"
    );
}

/// A snapshot walk whose `queryState` changes between pages describes a
/// result set that moved while it was read. Persisting its `state` would
/// make the next delta skip whatever arrived mid-walk, so the walk is
/// restarted and, after a bounded number of attempts, failed so the caller
/// falls back to CalDAV.
#[tokio::test]
async fn calendar_snapshot_rejects_query_state_drift() {
    // More than one page (PRIME_QUERY_PAGE_SIZE = 100) so the walk pages.
    let events: Vec<Value> = (0..150)
        .map(|n| stub_event(&format!("e{n}"), &format!("uid-e{n}"), "Event"))
        .collect();
    let stub = spawn_calendar_stub(vec![], events, "query-7", "get-9", None).await;
    stub.honour_position.store(true, Ordering::SeqCst);
    stub.query_state_drift.store(true, Ordering::SeqCst);
    let client = crate::jmap::JmapClient::new(&stub.base).unwrap();
    let pw = secrecy::SecretString::from("pw");
    let err = query_all_calendar_events(
        &client,
        "acct",
        None,
        "2026-01-01T00:00:00Z",
        "2027-01-01T00:00:00Z",
        "u",
        &pw,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("drifted"), "{err:?}");
}

/// A `CalendarEvent/changes` drain that stops at its cap with
/// `hasMoreChanges` set must signal `<MoreAvailable/>` even when the
/// accumulated changes fit the EAS window, and the INTERMEDIATE state
/// must be stored so the next delta resumes from `newState` rather
/// than re-delivering the same pages forever.
#[tokio::test]
async fn calendar_drain_cap_signals_more_available_and_keeps_intermediate_state() {
    let page1 = json!({
        "accountId": "acct", "oldState": "s0", "newState": "s1",
        "hasMoreChanges": true,
        "created": ["e1"], "updated": [], "destroyed": []
    });
    let page2 = json!({
        "accountId": "acct", "oldState": "s1", "newState": "s2",
        "hasMoreChanges": true,
        "created": ["e2"], "updated": [], "destroyed": []
    });
    let stub = spawn_calendar_stub(
        vec![page1, page2],
        vec![
            stub_event("e1", "uid-e1", "Event One"),
            stub_event("e2", "uid-e2", "Event Two"),
        ],
        "query-7",
        "get-9",
        None,
    )
    .await;
    let state = calendar_sync_state(&stub.base).await;
    state
        .storage
        .set_sync_key("user@example.com", "calendar", "key-1", Some("s0"))
        .await
        .unwrap();
    let xml = run_calendar_sync(&state, "key-1").await;

    assert!(
        xml.contains("<MoreAvailable/>"),
        "a capped drain must signal MoreAvailable:\n{xml}"
    );
    let (_, token) = state
        .storage
        .get_sync_key("user@example.com", "calendar")
        .await
        .unwrap()
        .expect("sync key persisted");
    assert_eq!(
        token.as_deref(),
        Some("s2"),
        "the intermediate newState from the capped drain must be persisted: {token:?}"
    );
}

/// A clipped PRIME window (MoreAvailable) must store a **per-prime**
/// cursor (`prime-cursor:<delivered-href>`) instead of a provider token,
/// and the follow-up Sync must make forward progress: it re-primes from
/// the cursor and force-delivers the remainder even when the shared
/// `item_map` already holds a matching etag (another device's completed
/// prime may have populated the map with events this device never saw).
/// Only the fully-delivered window stores the provider get-state token.
#[tokio::test]
async fn calendar_clipped_prime_reprimes_and_progresses() {
    let stub = spawn_calendar_stub(
        vec![],
        vec![
            stub_event("e1", "uid-e1", "Event One"),
            stub_event("e2", "uid-e2", "Event Two"),
        ],
        "query-7",
        "get-9",
        None,
    )
    .await;
    let state = calendar_sync_state(&stub.base).await;

    let make_opts = || SyncOptions {
        window_size: 1,
        get_changes: true,
        filter_start: Utc::now() - Duration::weeks(52),
        body_options: crate::eas_sync_options::EasSyncCollectionOptions::default(),
    };

    // First Sync: window clips after one event.
    let first = perform_sync(&PerformSyncParams {
        state: state.clone(),
        owner: "user@example.com",
        collection_id: "calendar",
        state_collection_id: "calendar",
        incoming_sync_key: "0",
        content_class: "Calendar",
        opts: make_opts(),
        username: "user@example.com",
        password: "pw",
        client_mutation_responses: "",
        identity_cache: None,
    })
    .await
    .expect("perform_sync");
    assert!(
        first.contains("<MoreAvailable/>"),
        "a clipped prime must signal MoreAvailable:\n{first}"
    );
    let (_, token) = state
        .storage
        .get_sync_key("user@example.com", "calendar")
        .await
        .unwrap()
        .expect("sync key persisted");
    assert!(
        token
            .as_deref()
            .is_some_and(|t| t.starts_with("prime-cursor:")),
        "a clipped prime must store a prime cursor, not a provider token: {token:?}"
    );
    let first_key = first
        .split("<SyncKey>")
        .nth(1)
        .and_then(|s| s.split("</SyncKey>").next())
        .expect("SyncKey in response")
        .to_string();
    assert_eq!(
        state
            .storage
            .list_ews_items("user@example.com", 16, 0)
            .await
            .unwrap()
            .len(),
        1,
        "only the delivered window is stored"
    );

    // Simulate a second device completing its own prime: delete this
    // device's item_map row so a re-prime that relied on etag filtering
    // would refill from empty — but the cursor continuation must
    // force-deliver the remainder regardless of item_map state.
    let stored_before = state
        .storage
        .list_ews_items("user@example.com", 16, 0)
        .await
        .unwrap();
    let stored_server_id = stored_before[0].server_id.clone();
    state
        .storage
        .delete_item_by_server_id("user@example.com", &stored_server_id)
        .await
        .unwrap();
    assert_eq!(
        state
            .storage
            .list_ews_items("user@example.com", 16, 0)
            .await
            .unwrap()
            .len(),
        0,
        "item_map wiped to force the etag-filter would have nothing to match"
    );

    // Follow-up Sync resumes the prime from the cursor and delivers the
    // remaining event.
    let second = perform_sync(&PerformSyncParams {
        state: state.clone(),
        owner: "user@example.com",
        collection_id: "calendar",
        state_collection_id: "calendar",
        incoming_sync_key: &first_key,
        content_class: "Calendar",
        opts: make_opts(),
        username: "user@example.com",
        password: "pw",
        client_mutation_responses: "",
        identity_cache: None,
    })
    .await
    .expect("perform_sync");
    assert!(
        !second.contains("<MoreAvailable/>"),
        "the second window completes the set:\n{second}"
    );
    let (_, token) = state
        .storage
        .get_sync_key("user@example.com", "calendar")
        .await
        .unwrap()
        .expect("sync key persisted");
    assert_eq!(
        token.as_deref(),
        Some("get-9"),
        "the completed prime stores the get state"
    );
    assert_eq!(
        state
            .storage
            .list_ews_items("user@example.com", 16, 0)
            .await
            .unwrap()
            .len(),
        1,
        "only the forced remainder event is stored after the cursor continuation"
    );
}

/// A SyncKey 0 re-prime must DISCARD any `prime-cursor:` token left by an
/// earlier clipped prime: the client was told to forget everything, so the
/// restarted stream must deliver the complete snapshot from the head — not
/// skip every href at/before the stale cursor. Otherwise the head events
/// would never be re-delivered on the fresh prime.
#[tokio::test]
async fn calendar_synckey_zero_discards_stale_prime_cursor() {
    let stub = spawn_calendar_stub(
        vec![],
        vec![
            stub_event("e1", "uid-e1", "Event One"),
            stub_event("e2", "uid-e2", "Event Two"),
        ],
        "query-7",
        "get-9",
        None,
    )
    .await;
    let state = calendar_sync_state(&stub.base).await;

    // A prior clipped prime left a `prime-cursor:` token. The stub's event
    // hrefs sort BELOW this sentinel, so if the stale cursor survived the
    // re-prime, EVERY event would be skipped as "already delivered".
    state
        .storage
        .set_sync_key(
            "user@example.com",
            "calendar",
            "prior-key",
            Some("prime-cursor:zzzz"),
        )
        .await
        .unwrap();

    let xml = perform_sync(&PerformSyncParams {
        state: state.clone(),
        owner: "user@example.com",
        collection_id: "calendar",
        state_collection_id: "calendar",
        incoming_sync_key: "0",
        content_class: "Calendar",
        opts: SyncOptions {
            window_size: 100,
            get_changes: true,
            filter_start: Utc::now() - Duration::weeks(52),
            body_options: crate::eas_sync_options::EasSyncCollectionOptions::default(),
        },
        username: "user@example.com",
        password: "pw",
        client_mutation_responses: "",
        identity_cache: None,
    })
    .await
    .expect("perform_sync");

    assert!(
        xml.contains("uid-e1") && xml.contains("uid-e2"),
        "a SyncKey 0 re-prime must deliver the WHOLE snapshot, not skip past \
             the stale prime cursor:\n{xml}"
    );
}

/// An incomplete prime snapshot must store NO token, so the next Sync
/// re-primes from the full snapshot rather than attempting a delta.
#[tokio::test]
async fn calendar_incomplete_prime_stores_no_token() {
    let stub = spawn_calendar_stub(
        vec![],
        vec![stub_event("e2", "uid-e2", "Event Two")],
        "q",
        "get-s",
        None,
    )
    .await;
    stub.query_total.store(50, Ordering::SeqCst);
    let state = calendar_sync_state(&stub.base).await;

    let xml = run_calendar_sync(&state, "0").await;
    assert!(
        !xml.contains("<MoreAvailable/>"),
        "an unclipped incomplete prime must not signal MoreAvailable:\n{xml}"
    );
    let (_, token) = state
        .storage
        .get_sync_key("user@example.com", "calendar")
        .await
        .unwrap()
        .expect("sync key persisted");
    assert!(
        token.is_none(),
        "an incomplete snapshot must store no delta token: {token:?}"
    );
}

/// A destroyed item whose `<Delete>` was clipped away must be RETAINED
/// in `item_map` so the held-token retry re-queues its delete, and the
/// row must be removed only once the `<Delete>` is actually emitted.
#[tokio::test]
async fn calendar_clipped_destroy_retains_row_until_delete_emitted() {
    let page = json!({
        "accountId": "acct", "oldState": "s0", "newState": "s1",
        "hasMoreChanges": false,
        "created": ["e1"], "updated": [], "destroyed": ["e9"]
    });
    let stub = spawn_calendar_stub(
        vec![page],
        vec![stub_event("e1", "uid-e1", "Event One")],
        "q",
        "get-s",
        None,
    )
    .await;
    let state = calendar_sync_state(&stub.base).await;
    let href_e9 = "jmap://calendar/acct/e9";
    let sid_e9 = generate_server_id(state.cfg.hmac_secret(), href_e9);
    state
        .storage
        .upsert_item_map(
            "user@example.com",
            href_e9,
            href_e9,
            &sid_e9,
            "uid-e9",
            "old-etag",
        )
        .await
        .unwrap();
    state
        .storage
        .set_sync_key("user@example.com", "calendar", "key-1", Some("s0"))
        .await
        .unwrap();

    let make_opts = || SyncOptions {
        window_size: 1,
        get_changes: true,
        filter_start: Utc::now() - Duration::weeks(52),
        body_options: crate::eas_sync_options::EasSyncCollectionOptions::default(),
    };
    let run = |key: String| {
        let state = state.clone();
        async move {
            perform_sync(&PerformSyncParams {
                state,
                owner: "user@example.com",
                collection_id: "calendar",
                state_collection_id: "calendar",
                incoming_sync_key: &key,
                content_class: "Calendar",
                opts: make_opts(),
                username: "user@example.com",
                password: "pw",
                client_mutation_responses: "",
                identity_cache: None,
            })
            .await
            .expect("perform_sync")
        }
    };

    // Window of 1: the Add fills the window, so the Delete is clipped.
    let first = run("key-1".to_string()).await;
    assert!(
        first.contains("<MoreAvailable/>"),
        "the clipped delete must signal MoreAvailable:\n{first}"
    );
    assert!(
        !first.contains("<Delete>"),
        "the delete must not be emitted in the clipped window:\n{first}"
    );
    assert!(
        state
            .storage
            .list_ews_items("user@example.com", 16, 0)
            .await
            .unwrap()
            .iter()
            .any(|r| r.server_id == sid_e9),
        "the destroyed row must be RETAINED until its Delete is emitted"
    );
    let (_, first_token) = state
        .storage
        .get_sync_key("user@example.com", "calendar")
        .await
        .unwrap()
        .expect("sync key persisted");
    assert_eq!(
        first_token.as_deref(),
        Some("s0"),
        "a clipped delta must keep the old token"
    );
    let first_key = first
        .split("<SyncKey>")
        .nth(1)
        .and_then(|s| s.split("</SyncKey>").next())
        .expect("SyncKey in response")
        .to_string();

    // Retry with the held token: the retained row is re-queued and the
    // Delete is now emitted (e1 is unchanged, so it is filtered out).
    let second = run(first_key).await;
    assert!(
        second.contains("<Delete>"),
        "the retry must emit the Delete:\n{second}"
    );
    assert!(
        second.contains(&sid_e9),
        "the emitted Delete must name the destroyed event:\n{second}"
    );
    assert!(
        !state
            .storage
            .list_ews_items("user@example.com", 16, 0)
            .await
            .unwrap()
            .iter()
            .any(|r| r.server_id == sid_e9),
        "the row must be removed after its Delete is emitted"
    );
}

/// A client Add into a user-created calendar-family folder must land in
/// THAT folder's CalDAV collection, resolved from the folder's stored
/// href. The mutation path receives the device-scoped CollectionId
/// (`{visible}::{device}`), so the href lookup must strip that suffix.
#[tokio::test]
async fn calendar_add_scopes_put_to_the_folders_own_collection() {
    let stub = spawn_calendar_stub(vec![], vec![], "query-s", "get-s", None)
        .await
        .with_calendars(vec![json!({
            "id": "cal-side",
            "name": "Side Project",
            "href": "/dav/cal/user@example.com/Side%20Project/"
        })]);
    let state = calendar_mutation_state(&stub.base).await;
    let owner = "user@example.com";
    let folder_href = "/dav/cal/user@example.com/Side%20Project/";
    state
        .storage
        .upsert_folder_journaled(
            crate::storage::FolderUpsertParams {
                owner,
                server_id: folder_href,
                parent_id: "0",
                display_name: "Side Project",
                folder_type: 13,
                backend_kind: "caldav",
                backend_id: folder_href,
            },
            "folder-add",
        )
        .await
        .unwrap();

    let xml = "<Sync><Collections><Collection><Class>Calendar</Class>\
<CollectionId>/dav/cal/user@example.com/Side%20Project/</CollectionId>\
<Add><ClientId>c1</ClientId><ApplicationData>\
<Calendar:Subject>Scoped</Calendar:Subject>\
<Calendar:StartTime>2026-01-05T09:00:00Z</Calendar:StartTime>\
<Calendar:EndTime>2026-01-05T10:00:00Z</Calendar:EndTime>\
</ApplicationData></Add></Collection></Collections></Sync>";
    let results = apply_client_sync_mutations(
        state.clone(),
        owner,
        &crate::eas::scoped_collection_id(folder_href, "dev1"),
        owner,
        "pw",
        xml,
    )
    .await
    .expect("mutations apply");
    assert!(
        matches!(
            results.as_slice(),
            [ClientMutationResult::Add { status: "1", .. }]
        ),
        "the Add must succeed: {results:?}"
    );
    let puts: Vec<String> = stub
        .dav_calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(m, _)| m == "PUT")
        .map(|(_, p)| p.clone())
        .collect();
    assert!(
        puts.iter().any(|p| p.contains("Side%20Project")),
        "the PUT must target the folder's own collection, got {puts:?}"
    );
}
/// Regression test for the fail-closed `?` on the folder lookup in
/// `apply_client_sync_mutations`: when the `folder_map` read itself fails,
/// the mutation must NOT fall back to the default calendar — an Add would
/// otherwise be written to a collection the folder does not own. The
/// lookup error propagates so the caller answers a retryable Status 6 and
/// no PUT reaches the CalDAV stub.
#[tokio::test]
async fn calendar_add_fails_closed_when_folder_lookup_fails() {
    let stub = spawn_calendar_stub(vec![], vec![], "query-s", "get-s", None)
        .await
        .with_calendars(vec![json!({
            "id": "cal-default",
            "name": "Calendar",
            "href": "/dav/cal/user@example.com/Calendar/"
        })]);
    let state = calendar_mutation_state(&stub.base).await;
    let owner = "user@example.com";
    let folder_href = "/dav/cal/user@example.com/Side%20Project/";

    // Poison the folder_map read so `collection_folder_href` errors.
    sqlx::query("DROP TABLE folder_map")
        .execute(state.storage.pool())
        .await
        .unwrap();

    let xml = "<Sync><Collections><Collection><Class>Calendar</Class>\
<CollectionId>/dav/cal/user@example.com/Side%20Project/</CollectionId>\
<Add><ClientId>c1</ClientId><ApplicationData>\
<Calendar:Subject>Scoped</Calendar:Subject>\
<Calendar:StartTime>2026-01-05T09:00:00Z</Calendar:StartTime>\
<Calendar:EndTime>2026-01-05T10:00:00Z</Calendar:EndTime>\
</ApplicationData></Add></Collection></Collections></Sync>";
    let result = apply_client_sync_mutations(
        state.clone(),
        owner,
        &crate::eas::scoped_collection_id(folder_href, "dev1"),
        owner,
        "pw",
        xml,
    )
    .await;
    assert!(
        result.is_err(),
        "a folder-lookup failure must fail the mutation closed: {result:?}"
    );
    assert!(
        stub.dav_calls
            .lock()
            .unwrap()
            .iter()
            .all(|(m, _)| m != "PUT"),
        "no Add may reach a calendar when the folder cannot be resolved"
    );
}

/// A user-created calendar-family folder must sync ONLY its own calendar:
/// the prime resolves the folder's CalDAV href to its JMAP calendar id and
/// scopes the query to it, so events from other calendars never reach the
/// folder.
#[tokio::test]
async fn calendar_scoped_folder_prime_only_delivers_its_own_calendar() {
    let stub = spawn_calendar_stub(
        vec![],
        vec![
            scoped_event("e-mine", "uid-mine", "Mine", "cal-side"),
            scoped_event("e-other", "uid-other", "Other", "cal-default"),
        ],
        "query-s",
        "get-s",
        None,
    )
    .await
    .with_calendars(vec![json!({
        "id": "cal-side",
        "name": "Side Project",
        "href": "/dav/cal/user@example.com/Side%20Project/"
    })]);
    let state = calendar_mutation_state(&stub.base).await;
    let owner = "user@example.com";
    let folder_href = "/dav/cal/user@example.com/Side%20Project/";
    state
        .storage
        .upsert_folder_journaled(
            crate::storage::FolderUpsertParams {
                owner,
                server_id: folder_href,
                parent_id: "0",
                display_name: "Side Project",
                folder_type: 13,
                backend_kind: "caldav",
                backend_id: folder_href,
            },
            "folder-add",
        )
        .await
        .unwrap();

    let xml =
        run_calendar_sync_for(&state, folder_href, &format!("{folder_href}::dev1"), "0").await;
    assert!(
        xml.contains("uid-mine"),
        "the folder's own event must be delivered:\n{xml}"
    );
    // The isolation boundary must hold end-to-end: the stub resolves the
    // `#ids` back-reference to the scoped `CalendarEvent/query` result, so a
    // scoping regression between query construction and response rendering
    // would leak the other calendar's event into the response.
    assert!(
        !xml.contains("uid-other"),
        "another calendar's event must NOT be delivered:\n{xml}"
    );

    // The scoped prime must issue its `CalendarEvent/query` with
    // `filter.inCalendarIds` naming ONLY the folder's own calendar, so a
    // real backend never returns another calendar's events.
    let scoped = stub.recorded.lock().unwrap().iter().any(|body| {
        body.get("methodCalls")
            .and_then(|c| c.as_array())
            .map(|calls| {
                calls.iter().any(|c| {
                    c.get(0).and_then(|v| v.as_str()) == Some("CalendarEvent/query")
                        && c.get(1)
                            .and_then(|a| a.get("filter"))
                            .and_then(|f| f.get("inCalendarIds"))
                            .and_then(|v| v.as_array())
                            .map(|ids| ids.iter().any(|i| i.as_str() == Some("cal-side")))
                            .unwrap_or(false)
                })
            })
            .unwrap_or(false)
    });
    assert!(
        scoped,
        "the folder's prime must scope the query to its own calendar id"
    );
}

/// Finding E: `CalendarEvent/changes` is ACCOUNT-wide, so a destroyed id in
/// a scoped (custom-calendar) folder may belong to a DIFFERENT calendar.
/// Because `item_map` is owner-global (no collection column), tombstoning
/// such an id would emit a `<Delete>` in this folder for an event the
/// client never held AND remove the shared row before the event's own
/// collection could deliver its Delete. A scoped folder must not infer
/// deletions from the account feed.
#[tokio::test]
async fn scoped_calendar_delta_does_not_tombstone_foreign_destroyed_event() {
    let folder_href = "/dav/cal/user@example.com/Side%20Project/";
    let stub = spawn_calendar_stub(
        vec![json!({
            "accountId": "acct", "oldState": "s0", "newState": "s1",
            "hasMoreChanges": false,
            "created": [], "updated": [], "destroyed": ["e-other"]
        })],
        // The destroyed event is still fetchable in this stub (the destroy
        // and the get race on a real backend); the folder must not care.
        vec![scoped_event("e-other", "uid-other", "Other", "cal-default")],
        "query-s",
        "get-s",
        None,
    )
    .await
    .with_calendars(vec![json!({
        "id": "cal-side",
        "name": "Side Project",
        "href": folder_href
    })]);
    let state = calendar_mutation_state(&stub.base).await;
    let owner = "user@example.com";
    state
        .storage
        .upsert_folder_journaled(
            crate::storage::FolderUpsertParams {
                owner,
                server_id: folder_href,
                parent_id: "0",
                display_name: "Side Project",
                folder_type: 13,
                backend_kind: "caldav",
                backend_id: folder_href,
            },
            "folder-add",
        )
        .await
        .unwrap();

    // A stored event that lives in ANOTHER calendar, mirrored in the shared
    // item_map.
    let foreign_href = "jmap://calendar/acct/e-other";
    let foreign_server_id = generate_server_id(state.cfg.hmac_secret(), foreign_href);
    state
        .storage
        .upsert_item_map(
            owner,
            foreign_href,
            foreign_href,
            &foreign_server_id,
            "uid-other",
            "etag",
        )
        .await
        .unwrap();

    let state_collection_id = format!("{folder_href}::dev1");
    state
        .storage
        .set_sync_key(owner, &state_collection_id, "key-1", Some("s0"))
        .await
        .unwrap();
    // Prime an empty custom-calendar stream so the guard at sync.rs:2278
    // does not short-circuit this test with Status 3 before reaching the
    // deletion sweep.
    state
        .storage
        .set_calendar_stream_init(owner, &state_collection_id)
        .await
        .unwrap();

    let xml = run_calendar_sync_for(&state, folder_href, &state_collection_id, "key-1").await;
    assert!(
        !xml.contains("<Delete>"),
        "a scoped folder must not delete an event from another calendar:\n{xml}"
    );
    assert!(
        state
            .storage
            .get_ews_item_by_server_id(owner, &foreign_server_id)
            .await
            .unwrap()
            .is_some(),
        "the shared item_map row of the foreign calendar's event must survive"
    );
    assert!(
        state
            .storage
            .list_deleted_since(owner, 0)
            .await
            .unwrap()
            .is_empty(),
        "no tombstone may be recorded for a foreign calendar's destroyed id"
    );
}

/// A scoped (custom-calendar) folder MUST deliver the deletion of an event
/// IT previously delivered: the `CalendarEvent/changes` feed is account-wide,
/// and the event's own calendar reported it destroyed, so the scoped folder
/// that holds it must emit `<Delete>` (using its own delivery ledger to
/// identify the event as its own) rather than leave it on the client until a
/// re-prime.
#[tokio::test]
async fn scoped_calendar_delta_delivers_own_destroyed_event() {
    let folder_href = "/dav/cal/user@example.com/Side%20Project/";
    let stub = spawn_calendar_stub(
        vec![json!({
            "accountId": "acct", "oldState": "s0", "newState": "s1",
            "hasMoreChanges": false,
            "created": [], "updated": [], "destroyed": ["e-mine"]
        })],
        vec![],
        "query-s",
        "get-s",
        None,
    )
    .await
    .with_calendars(vec![json!({
        "id": "cal-side",
        "name": "Side Project",
        "href": folder_href
    })]);
    let state = calendar_mutation_state(&stub.base).await;
    let owner = "user@example.com";
    state
        .storage
        .upsert_folder_journaled(
            crate::storage::FolderUpsertParams {
                owner,
                server_id: folder_href,
                parent_id: "0",
                display_name: "Side Project",
                folder_type: 13,
                backend_kind: "caldav",
                backend_id: folder_href,
            },
            "folder-add",
        )
        .await
        .unwrap();

    let mine_href = "jmap://calendar/acct/e-mine";
    let mine_server_id = generate_server_id(state.cfg.hmac_secret(), mine_href);
    state
        .storage
        .upsert_item_map(
            owner,
            mine_href,
            mine_href,
            &mine_server_id,
            "uid-mine",
            "etag",
        )
        .await
        .unwrap();
    let state_collection_id = format!("{folder_href}::dev1");
    // This scope DELIVERED the event earlier (its ledger row exists).
    state
        .storage
        .upsert_calendar_delivery(owner, &state_collection_id, &mine_server_id, "etag")
        .await
        .unwrap();
    state
        .storage
        .set_sync_key(owner, &state_collection_id, "key-1", Some("s0"))
        .await
        .unwrap();
    // The scope was initialized before the ledger was introduced.
    state
        .storage
        .set_calendar_stream_init(owner, &state_collection_id)
        .await
        .unwrap();

    let xml = run_calendar_sync_for(&state, folder_href, &state_collection_id, "key-1").await;
    assert!(
        xml.contains(&format!(
            "<Delete><ServerId>{mine_server_id}</ServerId></Delete>"
        )),
        "a scoped folder must delete an event it delivered:\n{xml}"
    );
    assert!(
        state
            .storage
            .get_ews_item_by_server_id(owner, &mine_server_id)
            .await
            .unwrap()
            .is_none(),
        "the delivered deletion's item_map row must be removed"
    );
}

/// A scoped folder's PRIME is a snapshot of ONE calendar, not the account.
/// The full-snapshot tombstone sweep must not treat another calendar's
/// stored event (owner-global `item_map`) as deleted just because this
/// calendar's snapshot omits it.
#[tokio::test]
async fn scoped_calendar_prime_does_not_tombstone_foreign_event() {
    let folder_href = "/dav/cal/user@example.com/Side%20Project/";
    let stub = spawn_calendar_stub(
        vec![],
        vec![scoped_event("e-mine", "uid-mine", "Mine", "cal-side")],
        "query-s",
        "get-s",
        None,
    )
    .await
    .with_calendars(vec![json!({
        "id": "cal-side",
        "name": "Side Project",
        "href": folder_href
    })]);
    let state = calendar_mutation_state(&stub.base).await;
    let owner = "user@example.com";
    state
        .storage
        .upsert_folder_journaled(
            crate::storage::FolderUpsertParams {
                owner,
                server_id: folder_href,
                parent_id: "0",
                display_name: "Side Project",
                folder_type: 13,
                backend_kind: "caldav",
                backend_id: folder_href,
            },
            "folder-add",
        )
        .await
        .unwrap();
    let foreign_href = "jmap://calendar/acct/e-other";
    let foreign_server_id = generate_server_id(state.cfg.hmac_secret(), foreign_href);
    state
        .storage
        .upsert_item_map(
            owner,
            foreign_href,
            foreign_href,
            &foreign_server_id,
            "uid-other",
            "etag",
        )
        .await
        .unwrap();

    let state_collection_id = format!("{folder_href}::dev1");
    let xml = run_calendar_sync_for(&state, folder_href, &state_collection_id, "0").await;
    assert!(xml.contains("uid-mine"), "own event delivered:\n{xml}");
    assert!(
        !xml.contains("<Delete>"),
        "a scoped prime must not delete another calendar's event:\n{xml}"
    );
    assert!(
        state
            .storage
            .get_ews_item_by_server_id(owner, &foreign_server_id)
            .await
            .unwrap()
            .is_some(),
        "the foreign calendar's item_map row must survive the scoped prime"
    );
    assert!(
        state
            .storage
            .list_deleted_since(owner, 0)
            .await
            .unwrap()
            .is_empty(),
        "no tombstone may be recorded for a foreign calendar's event"
    );
}

/// A fresh prime (SyncKey 0) on ONE device+collection scope must emit
/// `<Add>` for every event it delivers, even when the owner-global
/// `item_map` already holds the row from another device's completed prime
/// of the SAME calendar. The old decision read the shared `item_map`, so the
/// second device's prime emitted `<Change>` for an item it never held — the
/// client then ignored/garbled the calendar. Regression for the per-scope
/// delivery ledger (`calendar_delivery_map`).
#[tokio::test]
async fn scoped_prime_emits_add_when_another_device_already_stored_event() {
    let stub = spawn_calendar_stub(
        vec![],
        vec![stub_event("e1", "uid-e1", "Shared")],
        "query-s",
        "get-s",
        None,
    )
    .await;
    let state = calendar_sync_state(&stub.base).await;

    // Device A primes the default calendar; its row lands in the shared
    // `item_map`.
    let a = run_calendar_sync_for(&state, "1", "1::devA", "0").await;
    assert!(a.contains("<Add>"), "device A prime must Add:\n{a}");

    // Device B primes the SAME calendar on a fresh stream: it never
    // delivered this event, so it must be an `<Add>` for device B.
    let b = run_calendar_sync_for(&state, "1", "1::devB", "0").await;
    assert!(
        b.contains("<Add>") && !b.contains("<Change>"),
        "a fresh prime must emit Add (not Change) even when another device \
             already stored the event:\n{b}"
    );
}

/// The SAME event written through CalDAV and later read through JMAP must
/// resolve to ONE ServerId. A client Add keys the delivery ledger on the
/// CalDAV-href ServerId; a later JMAP delta derives
/// `generate_server_id("jmap://calendar/...")`. Without a canonical identity
/// the ledger lookup misses and the delta re-emits a duplicate `<Add>`.
#[tokio::test]
async fn caldav_created_event_is_not_re_added_by_jmap_delta() {
    let stub = spawn_calendar_stub(
        vec![json!({
            "accountId": "acct", "oldState": "s0", "newState": "s1",
            "hasMoreChanges": false,
            "created": ["e1"], "updated": [], "destroyed": []
        })],
        vec![stub_event("e1", "uid-e1", "Shared")],
        "query-s",
        "get-s",
        None,
    )
    .await;
    let state = calendar_mutation_state(&stub.base).await;
    let owner = "user@example.com";
    let scope = "1::devA";

    // Simulate a client Add: the delivery ledger and item_map carry the
    // CalDAV-href-derived ServerId, and the scope already holds a SyncKey.
    let caldav_href = "/dav/cal/user@example.com/Default/e1.ics";
    let caldav_server_id = generate_server_id(state.cfg.hmac_secret(), caldav_href);
    state
        .storage
        .upsert_item_map(
            owner,
            caldav_href,
            caldav_href,
            &caldav_server_id,
            "uid-e1",
            "etag",
        )
        .await
        .unwrap();
    state
        .storage
        .upsert_calendar_delivery(owner, scope, &caldav_server_id, "etag")
        .await
        .unwrap();
    state
        .storage
        .set_sync_key(owner, scope, "key-1", Some("s0"))
        .await
        .unwrap();

    // A JMAP delta of the same scope reads the event under its jmap:// href;
    // the canonical identity must resolve it to the SAME ServerId, so it is
    // delivered as `<Change>` (the scope already holds it), never a second
    // `<Add>`.
    let xml = run_calendar_sync_for(&state, "1", scope, "key-1").await;
    assert!(
        xml.contains(&caldav_server_id),
        "the JMAP delta must reuse the stored ServerId:\n{xml}"
    );
    assert!(
        !xml.contains("<Add>"),
        "an event already delivered under its CalDAV identity must not be \
             re-added:\n{xml}"
    );
    assert!(
        xml.contains("<Change>"),
        "the event must be delivered as a Change:\n{xml}"
    );
}

/// A deletion confirmed by ONE scope must still be delivered to ANOTHER
/// scope that holds the same event. The confirming scope removes the shared
/// `item_map` row when it emits the `<Delete>`, so the second scope's sweep
/// (which otherwise iterates `item_map`) would never enumerate the id — and
/// the tombstone sits at or below the second scope's captured journal head,
/// so the tombstone feed cannot recover it either. The second scope would
/// keep the deleted event indefinitely. The sweep must therefore also
/// consider THIS scope's delivery ledger, where the id is a confirmed
/// deletion once its `item_map` row is gone.
#[tokio::test]
async fn deletion_confirmed_by_one_scope_is_delivered_to_another() {
    let stub = spawn_calendar_stub(
        vec![],
        vec![stub_event("e1", "uid-e1", "Shared")],
        "query-s",
        "get-s",
        None,
    )
    .await;
    let state = calendar_sync_state(&stub.base).await;

    // Both devices prime the SAME calendar, so both hold e1 in their ledgers
    // and e1 lives in the shared `item_map`.
    let a = run_calendar_sync_for(&state, "1", "1::devA", "0").await;
    assert!(
        a.contains("<Add>") && a.contains("uid-e1"),
        "device A prime:\n{a}"
    );
    let b = run_calendar_sync_for(&state, "1", "1::devB", "0").await;
    assert!(
        b.contains("<Add>") && b.contains("uid-e1"),
        "device B prime:\n{b}"
    );

    // The event is deleted on the backend: the calendar feed now reports it
    // destroyed, and it is gone from the snapshot.
    *stub.events.lock().unwrap() = vec![];
    let deleted_page = json!({
        "accountId": "acct", "oldState": "s0", "newState": "s1",
        "hasMoreChanges": false,
        "created": [], "updated": [], "destroyed": ["e1"]
    });
    *stub.changes_pages.lock().unwrap() = vec![deleted_page];

    // Device A's delta confirms the deletion: it emits the Delete and removes
    // the shared `item_map` row.
    let a_key = sync_key_of(&a);
    let a_delta = run_calendar_sync_for(&state, "1", "1::devA", &a_key).await;
    assert!(
        a_delta.contains("<Delete>"),
        "device A must emit the Delete for the confirmed deletion:\n{a_delta}"
    );

    // Device B has NOT synced since. Its own ledger still holds e1, but the
    // shared `item_map` row is gone, so its next delta must STILL emit the
    // Delete (the tombstone is already behind its journal head).
    let b_key = sync_key_of(&b);
    let b_delta = run_calendar_sync_for(&state, "1", "1::devB", &b_key).await;
    assert!(
        b_delta.contains("<Delete>") && !b_delta.contains("<Add>"),
        "device B must receive the deletion another scope confirmed:\n{b_delta}"
    );
}

/// The CalDAV fallback (`prefer_jmap_calendar=false`) queries EXACTLY ONE
/// collection (the first calendar for the unscoped default folder). Its
/// empty snapshot must NOT be treated as an account-wide deletion: a stored
/// event that belongs to ANOTHER calendar (a different collection the
/// fallback never queried) must survive, and no tombstone may be recorded
/// for it. Regression for the owner-global `item_map` deletion authority.
#[tokio::test]
async fn caldav_default_fallback_does_not_delete_other_calendars_events() {
    let stub = spawn_calendar_stub(vec![], vec![], "query-s", "get-s", None)
            .await
            .with_calendars(vec![
                json!({"id": "cal-default", "name": "Default", "href": "/dav/cal/user@example.com/Default/"}),
                json!({"id": "cal-side", "name": "Side", "href": "/dav/cal/user@example.com/Side/"}),
            ]);
    let state = caldav_only_calendar_state(&stub.base).await;
    let owner = "user@example.com";

    // A stored event that lives in the OTHER calendar (never queried by the
    // default-calendar fallback), mirrored in the shared `item_map`.
    let foreign_href = "jmap://calendar/acct/e-other";
    let foreign_server_id = generate_server_id(state.cfg.hmac_secret(), foreign_href);
    state
        .storage
        .upsert_item_map(
            owner,
            foreign_href,
            foreign_href,
            &foreign_server_id,
            "uid-other",
            "etag",
        )
        .await
        .unwrap();

    // A non-prime Sync takes the delta path but still runs the deletion
    // sweep; the fallback snapshot is empty.
    state
        .storage
        .set_sync_key(owner, "calendar", "key-1", Some("s0"))
        .await
        .unwrap();
    let xml = run_calendar_sync(&state, "key-1").await;
    assert!(
        !xml.contains("<Delete>"),
        "a single-calendar fallback snapshot must not delete another calendar's event:\n{xml}"
    );
    assert!(
        state
            .storage
            .get_ews_item_by_server_id(owner, &foreign_server_id)
            .await
            .unwrap()
            .is_some(),
        "the foreign calendar's shared item_map row must survive"
    );
    assert!(
        state
            .storage
            .list_deleted_since(owner, 0)
            .await
            .unwrap()
            .is_empty(),
        "no tombstone may be recorded for a foreign calendar's event"
    );
}

/// The fallback snapshot REPORT is time-filtered, so an event older than the
/// window is merely omitted from it. Only the collection's UNBOUNDED etag
/// inventory proves a deletion: an old event the inventory still lists must
/// survive, the same event must be deleted once the inventory omits it, and
/// a failed inventory must delete nothing.
#[tokio::test]
async fn caldav_fallback_deletion_uses_the_unbounded_inventory() {
    const HREF: &str = "/cal/user@example.com/cal-default/old.ics";
    fn multistatus(calendar_data: Option<&str>, hrefs: &[&str]) -> String {
        let mut body = String::from(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?><D:multistatus xmlns:D=\"DAV:\" xmlns:C=\"urn:ietf:params:xml:ns:caldav\">",
        );
        if let Some(data) = calendar_data {
            let _ = write!(
                body,
                "<D:response><D:href>{HREF}</D:href><D:propstat><D:prop><D:getetag>\"e1\"</D:getetag><C:calendar-data>{data}</C:calendar-data></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>"
            );
        }
        for href in hrefs {
            let _ = write!(
                body,
                "<D:response><D:href>{href}</D:href><D:propstat><D:prop><D:getetag>\"e1\"</D:getetag></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>"
            );
        }
        body.push_str("</D:multistatus>");
        body
    }
    const ICS: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//t//EN\r\nBEGIN:VEVENT\r\nUID:uid-old\r\nDTSTART:20200101T090000Z\r\nDTEND:20200101T100000Z\r\nSUMMARY:Old\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";

    // REPORT #1 primes with the event; #2 is a LATER time-filtered snapshot
    // that no longer covers it; #3 is the unbounded inventory still listing
    // it; #4 (failure) is unreadable; #5 lists it again; #6/#7 omit it.
    let stub = spawn_calendar_stub(vec![], vec![], "query-s", "get-s", None)
            .await
            .with_calendars(vec![
                json!({"id": "cal-default", "name": "Default", "href": "/dav/cal/user@example.com/Default/"}),
            ])
            .with_report_script(vec![
                (207, multistatus(Some(ICS), &[])),
                (207, multistatus(None, &[])),
            ])
            .with_inventory_script(vec![
                // The prime reads the inventory too (it has no candidates, so
                // the answer is unused).
                (207, multistatus(None, &[HREF])),
                (207, multistatus(None, &[HREF])),
                (500, String::from("boom")),
                (207, multistatus(None, &[HREF])),
                (207, multistatus(None, &[])),
            ]);
    let state = caldav_only_calendar_state(&stub.base).await;
    let owner = "user@example.com";
    let server_id = generate_server_id(state.cfg.hmac_secret(), HREF);

    let prime = run_calendar_sync(&state, "0").await;
    assert!(
        prime.contains("<Add>") && prime.contains(&server_id),
        "the prime must deliver the event:\n{prime}"
    );

    // Still in the unbounded inventory: the omission from the filtered
    // snapshot is NOT a deletion.
    let alive = run_calendar_sync(&state, &sync_key_of(&prime)).await;
    assert!(
        !alive.contains("<Delete>"),
        "an event the inventory still lists must survive:\n{alive}"
    );
    assert!(
        state
            .storage
            .get_ews_item_by_server_id(owner, &server_id)
            .await
            .unwrap()
            .is_some(),
        "the row must survive"
    );

    // A failed inventory proves nothing.
    let failed = run_calendar_sync(&state, &sync_key_of(&alive)).await;
    assert!(
        !failed.contains("<Delete>"),
        "a failed inventory must suppress the deletion:\n{failed}"
    );

    // Inventory still lists it after the failure: still alive.
    let alive2 = run_calendar_sync(&state, &sync_key_of(&failed)).await;
    assert!(
        !alive2.contains("<Delete>"),
        "the event is still alive:\n{alive2}"
    );

    // Absent from BOTH the snapshot and the inventory: deleted.
    let gone = run_calendar_sync(&state, &sync_key_of(&alive2)).await;
    assert!(
        gone.contains("<Delete>") && gone.contains(&server_id),
        "an event absent from the unbounded inventory is deleted:\n{gone}"
    );
    assert!(
        state
            .storage
            .list_deleted_since(owner, 0)
            .await
            .unwrap()
            .iter()
            .any(|sid| sid == &server_id),
        "the tombstone must be durable"
    );
}

/// An event created through CalDAV is delivered under its CalDAV-href
/// ServerId; a later JMAP `CalendarEvent/changes` reports it DESTROYED by
/// its JMAP id. The deletion sweep must resolve that JMAP id to the SAME
/// canonical ServerId the scope delivered under (via the durable
/// `jmap_id_alias` persisted when the JMAP delivery was committed), or the
/// scope advances its token without delivering the `<Delete>` and the client
/// keeps the deleted event forever.
#[tokio::test]
async fn jmap_destroyed_id_resolves_to_caldav_canonical_identity() {
    // First delta: the JMAP feed reports `e1` created (the event created via
    // CalDAV, read back through JMAP). Second delta: destroyed by JMAP id.
    let stub = spawn_calendar_stub(
        vec![
            json!({
                "accountId": "acct", "oldState": "s0", "newState": "s1",
                "hasMoreChanges": false,
                "created": ["e1"], "updated": [], "destroyed": []
            }),
            json!({
                "accountId": "acct", "oldState": "s1", "newState": "s2",
                "hasMoreChanges": false,
                "created": [], "updated": [], "destroyed": ["e1"]
            }),
        ],
        vec![stub_event("e1", "uid-e1", "Shared")],
        "query-s",
        "get-s",
        None,
    )
    .await;
    let state = calendar_mutation_state(&stub.base).await;
    let owner = "user@example.com";
    let scope = "1::devA";

    // The event was created through CalDAV: its canonical identity is the
    // CalDAV-href-derived ServerId, held in this scope's delivery ledger and
    // the shared `item_map`.
    let caldav_href = "/dav/cal/user@example.com/Default/e1.ics";
    let caldav_server_id = generate_server_id(state.cfg.hmac_secret(), caldav_href);
    state
        .storage
        .upsert_item_map(
            owner,
            caldav_href,
            caldav_href,
            &caldav_server_id,
            "uid-e1",
            "etag",
        )
        .await
        .unwrap();
    state
        .storage
        .upsert_calendar_delivery(owner, scope, &caldav_server_id, "etag")
        .await
        .unwrap();
    state
        .storage
        .set_sync_key(owner, scope, "key-1", Some("s0"))
        .await
        .unwrap();

    // The JMAP delta delivers `e1` (the UID join resolves it to the CalDAV
    // canonical ServerId) and the commit persists the JMAP-id alias.
    let first = run_calendar_sync_for(&state, "1", scope, "key-1").await;
    assert!(
        first.contains(&caldav_server_id),
        "the JMAP read must reuse the CalDAV canonical ServerId:\n{first}"
    );
    let second = run_calendar_sync_for(&state, "1", scope, &sync_key_of(&first)).await;
    assert!(
        second.contains("<Delete>") && second.contains(&caldav_server_id),
        "the destroyed JMAP id must resolve to the CalDAV canonical ServerId and be Deleted:\n{second}"
    );
}

/// Two DISTINCT events that share an iCalendar UID (the same UID in two
/// calendar collections, which CalDAV permits — UID uniqueness is per
/// C10(a): the owned-href form of `resource_identity` keeps the exact
/// comparison identity of the borrowed one — a path-only href is kept
/// verbatim (and MOVED into the key instead of copied), an absolute
/// `http(s)` URL is reduced to its path, and a JMAP pseudo-href stays
/// opaque.
#[test]
fn resource_identity_owned_matches_the_borrowed_form() {
    for href in [
        "/dav/cal/user@example.com/Default/e1.ics",
        "https://mail.example.com/dav/cal/user@example.com/Default/e1.ics",
        "jmap://calendar/acct/e1",
        "https://host",
        "/",
    ] {
        assert_eq!(
            resource_identity_owned(href.to_string()).as_ref(),
            resource_identity(href).as_ref(),
            "owned form must agree for {href}"
        );
    }
}

/// C10(b): the request-scoped identity cache hands out ONE snapshot per
/// owner until something invalidates it, and an invalidation makes the
/// next load see rows written in the meantime — the ServerId a client
/// already holds must never be shadowed by a stale snapshot.
#[tokio::test]
async fn identity_cache_reuses_one_snapshot_and_reloads_after_invalidation() {
    let state = calendar_sync_state("http://127.0.0.1:1").await;
    let owner = "user@example.com";
    let cache = SyncIdentityCache::new();

    let first = cache.get_or_load(&state, owner).await.unwrap();
    let second = cache.get_or_load(&state, owner).await.unwrap();
    assert!(
        Arc::ptr_eq(&first, &second),
        "a second collection must reuse the same snapshot"
    );

    // A mapping written after the snapshot was taken is invisible to it…
    let href = "/dav/cal/user@example.com/Default/e1.ics";
    state
        .storage
        .upsert_item_map(owner, href, href, "canonical-srv", "uid-e1", "etag")
        .await
        .unwrap();
    assert_eq!(
        cache
            .get_or_load(&state, owner)
            .await
            .unwrap()
            .for_href("secret", href),
        generate_server_id("secret", href),
        "the cached snapshot must still be the pre-write one"
    );

    // …and visible again once the writer invalidates.
    cache.invalidate();
    assert_eq!(
        cache
            .get_or_load(&state, owner)
            .await
            .unwrap()
            .for_href("secret", href),
        "canonical-srv"
    );
}

/// collection) must NOT be joined to one identity: an ambiguous UID is not
/// used for the UID join, so each event keeps its href-derived ServerId.
/// Joining them would make the delivery commit overwrite one event's mapping
/// with the other's, and a later Change/Delete would target the wrong
/// resource.
#[tokio::test]
async fn ambiguous_uid_does_not_join_distinct_calendar_resources() {
    let stub = spawn_calendar_stub(vec![], vec![], "query-s", "get-s", None).await;
    let state = calendar_sync_state(&stub.base).await;
    let owner = "user@example.com";
    let secret = state.cfg.hmac_secret();

    // Two `item_map` rows sharing UID `shared-uid` but with DIFFERENT
    // ServerIds (two distinct calendar resources).
    let href_a = "/dav/cal/user@example.com/A/e.ics";
    let href_b = "/dav/cal/user@example.com/B/e.ics";
    let sid_a = generate_server_id(secret, href_a);
    let sid_b = generate_server_id(secret, href_b);
    for (href, sid) in [(href_a, &sid_a), (href_b, &sid_b)] {
        state
            .storage
            .upsert_item_map(owner, href, href, sid, "shared-uid", "etag")
            .await
            .unwrap();
    }

    let identity = CalendarIdentity::load(&state, owner).await.unwrap();
    // The ambiguous UID must not resolve to either stored identity.
    assert_eq!(
        identity.for_event(secret, "shared-uid", href_a),
        sid_a,
        "an ambiguous UID must fall back to the href-derived identity (A)"
    );
    assert_eq!(
        identity.for_event(secret, "shared-uid", href_b),
        sid_b,
        "an ambiguous UID must fall back to the href-derived identity (B)"
    );
}

/// Extract the response `SyncKey` (the LAST `<SyncKey>` in the envelope) from
/// a rendered `Sync` response.
fn sync_key_of(xml: &str) -> String {
    xml.rsplit("<SyncKey>")
        .next()
        .and_then(|s| s.split("</SyncKey>").next())
        .expect("SyncKey in response")
        .to_string()
}

/// A UID stored under a CalDAV href must NOT be joined to a fetched event
/// that carries the SAME href KIND — a different CalDAV collection's
/// `/B/e.ics` is a DISTINCT resource even when only `/A/e.ics` is stored
/// (CalDAV requires UID uniqueness per collection, not per account). The UID
/// join exists only to bridge the JMAP and CalDAV representations of one
/// event, so it fires ONLY across backends; a same-kind match keeps its own
/// href-derived identity (joining would collapse B's mapping onto A's, and a
/// later Change/Delete would target the wrong resource).
#[tokio::test]
async fn single_mapped_uid_does_not_join_same_kind_caldav_resource() {
    let stub = spawn_calendar_stub(vec![], vec![], "query-s", "get-s", None).await;
    let state = calendar_sync_state(&stub.base).await;
    let owner = "user@example.com";
    let secret = state.cfg.hmac_secret();

    // Only A (a CalDAV href) is stored for UID `shared-uid`.
    let href_a = "/dav/cal/user@example.com/A/e.ics";
    let href_b = "/dav/cal/user@example.com/B/e.ics";
    let sid_a = generate_server_id(secret, href_a);
    let sid_b = generate_server_id(secret, href_b);
    state
        .storage
        .upsert_item_map(owner, href_a, href_a, &sid_a, "shared-uid", "etag")
        .await
        .unwrap();

    let identity = CalendarIdentity::load(&state, owner).await.unwrap();
    // Fetching B (same kind: a real CalDAV href) must NOT reuse A's id.
    assert_eq!(
        identity.for_event(secret, "shared-uid", href_b),
        sid_b,
        "a same-kind (CalDAV↔CalDAV) UID match must not join to A"
    );
    // A cross-kind join (fetched `jmap://`) still bridges to the stored id.
    assert_eq!(
        identity.for_event(secret, "shared-uid", "jmap://calendar/acct/e1"),
        sid_a,
        "a cross-backend (CalDAV↔JMAP) UID match must still join"
    );
    // A re-fetch of the SAME href also keeps its own id (A).
    assert_eq!(identity.for_event(secret, "shared-uid", href_a), sid_a);
}

/// An event that belongs to TWO calendars (JMAP `calendarIds` with two
/// entries) must be delivered as `<Add>` in each calendar's scoped folder —
/// the second calendar's prime sees the owner-global `item_map` row from the
/// first, but its own scope never delivered it. Regression for the per-scope
/// delivery ledger.
#[tokio::test]
async fn shared_event_is_added_in_each_scoped_calendar() {
    let folder_a = "/dav/cal/user@example.com/A/";
    let folder_b = "/dav/cal/user@example.com/B/";
    let mut shared = scoped_event("e-shared", "uid-shared", "Shared", "cal-a");
    shared["calendarIds"]["cal-b"] = json!(true);
    let stub = spawn_calendar_stub(vec![], vec![shared], "query-s", "get-s", None)
        .await
        .with_calendars(vec![
            json!({"id": "cal-a", "name": "A", "href": folder_a}),
            json!({"id": "cal-b", "name": "B", "href": folder_b}),
        ]);
    let state = calendar_mutation_state(&stub.base).await;
    let owner = "user@example.com";
    for (href, name) in [(folder_a, "A"), (folder_b, "B")] {
        state
            .storage
            .upsert_folder_journaled(
                crate::storage::FolderUpsertParams {
                    owner,
                    server_id: href,
                    parent_id: "0",
                    display_name: name,
                    folder_type: 13,
                    backend_kind: "caldav",
                    backend_id: href,
                },
                "folder-add",
            )
            .await
            .unwrap();
    }

    let a = run_calendar_sync_for(&state, folder_a, &format!("{folder_a}::dev1"), "0").await;
    assert!(
        a.contains("<Add>") && a.contains("uid-shared"),
        "calendar A prime must Add the shared event:\n{a}"
    );
    let b = run_calendar_sync_for(&state, folder_b, &format!("{folder_b}::dev1"), "0").await;
    assert!(
        b.contains("<Add>") && b.contains("uid-shared") && !b.contains("<Change>"),
        "calendar B prime must Add the shared event (its own scope never \
             delivered it), not Change:\n{b}"
    );
}

/// Upgrade/continuity: a scope that has no delivery-ledger rows yet (the
/// ledger table is new, or was never written for this scope) treats its
/// first DELTA's change set as new to the stream and re-delivers it as
/// `<Add>` — including an event the client already holds (its shared
/// `item_map` ETag matching does NOT suppress it, which is exactly what keeps
/// a per-collection change from being silently dropped for a scope that has
/// not recorded it). EAS keys items by ServerId, so re-`<Add>` updates the
/// client's existing copy in place. A per-collection change is likewise
/// re-reported as `<Add>` — never skipped.
#[tokio::test]
async fn delta_without_ledger_redelivers_change_set_as_add() {
    // Delta reports one event already held (e1) and one new event (e2).
    let page = json!({
        "accountId": "acct", "oldState": "s0", "newState": "s1",
        "hasMoreChanges": false,
        "created": [], "updated": ["e1", "e2"], "destroyed": []
    });
    let e1 = stub_event("e1", "uid-e1", "Event One");
    let e2 = stub_event("e2", "uid-e2", "Event Two");
    let stub = spawn_calendar_stub(vec![page], vec![e1.clone(), e2], "q", "get-s", None).await;
    let state = calendar_sync_state(&stub.base).await;
    let owner = "user@example.com";

    // The client already holds e1 (shared item_map row, CURRENT etag), but NO
    // delivery-ledger row exists for this scope yet.
    let href_e1 = "jmap://calendar/acct/e1";
    let sid_e1 = generate_server_id(state.cfg.hmac_secret(), href_e1);
    let etag_e1 = crate::jmap::calendar_event_etag(&e1, None);
    state
        .storage
        .upsert_item_map(owner, href_e1, href_e1, &sid_e1, "uid-e1", &etag_e1)
        .await
        .unwrap();
    state
        .storage
        .set_sync_key(owner, "calendar", "key-1", Some("s0"))
        .await
        .unwrap();

    let xml = run_calendar_sync(&state, "key-1").await;
    assert!(
        xml.contains("uid-e1") && xml.contains("uid-e2"),
        "the whole delta change set is delivered without a ledger:\n{xml}"
    );
    assert!(
        !xml.contains("<Change>"),
        "an empty ledger treats every event as new to the stream (no Change):\n{xml}"
    );

    // Once the ledger is recorded, a repeat delta with the same ETags skips
    // both events (no churn).
    let page2 = json!({
        "accountId": "acct", "oldState": "s1", "newState": "s2",
        "hasMoreChanges": false,
        "created": [], "updated": ["e1", "e2"], "destroyed": []
    });
    stub.set_changes(vec![page2]);
    // Use the SyncKey the first sync RETURNED (the completed sync rotates
    // it); an arbitrary key would be answered with Status 3 and the negative
    // assertions below would pass vacuously without exercising suppression.
    let next_key = sync_key_of(&xml);
    let xml2 = run_calendar_sync(&state, &next_key).await;
    assert!(
        xml2.contains("<Status>1</Status>"),
        "the delta must succeed (not be rejected as an invalid key):\n{xml2}"
    );
    assert!(
        !xml2.contains("uid-e1") && !xml2.contains("uid-e2"),
        "unchanged events recorded in the ledger are skipped:\n{xml2}"
    );
}

/// The delivery ledger and the SyncKey the client is handed advance in the
/// SAME commit (the P1 fix): after a successful Sync the scope's ledger
/// records exactly the delivered events, and the stored SyncKey is the new
/// key — never a ledger ahead of a stale SyncKey (which would make the
/// client's retry skip an event it never received).
#[tokio::test]
async fn successful_sync_advances_ledger_and_sync_key_together() {
    let page = json!({
        "accountId": "acct", "oldState": "s0", "newState": "s1",
        "hasMoreChanges": false,
        "created": ["e1"], "updated": [], "destroyed": []
    });
    let e1 = stub_event("e1", "uid-e1", "Event One");
    let stub = spawn_calendar_stub(vec![page], vec![e1.clone()], "q", "get-s", None).await;
    let state = calendar_sync_state(&stub.base).await;
    let owner = "user@example.com";
    state
        .storage
        .set_sync_key(owner, "calendar", "key-1", Some("s0"))
        .await
        .unwrap();

    let xml = run_calendar_sync(&state, "key-1").await;
    assert!(xml.contains("uid-e1"), "the delta must deliver e1:\n{xml}");

    // The response's SyncKey is persisted. It must equal the SyncKey the
    // response actually rendered to the client — not just any different key.
    let (stored_key, _) = state
        .storage
        .get_sync_key(owner, "calendar")
        .await
        .unwrap()
        .expect("sync key persisted");
    let response_key = sync_key_of(&xml);
    assert_eq!(
        stored_key, response_key,
        "persisted key {stored_key} must equal the rendered response key {response_key}"
    );

    // And the scope ledger records the delivered event with its ETag.
    let href = "jmap://calendar/acct/e1";
    let sid = generate_server_id(state.cfg.hmac_secret(), href);
    let ledger = state
        .storage
        .list_calendar_deliveries(owner, "calendar")
        .await
        .unwrap();
    assert_eq!(
        ledger.get(&sid).map(String::as_str),
        Some(crate::jmap::calendar_event_etag(&e1, None).as_str()),
        "the ledger row is written by the same commit that stores the SyncKey"
    );

    // The delivery also journals a change (`op='upsert'`) so Ping,
    // GetItemEstimate and EWS SyncFolderItems detect the event — without it
    // an event first delivered here would never wake another client.
    let journal = state
        .storage
        .list_journal_since_seq(owner, 0)
        .await
        .unwrap();
    assert!(
        journal
            .iter()
            .any(|r| r.server_id == sid && r.op == "upsert"),
        "a delivered event must journal a change for other clients"
    );

    // The stored journal watermark is the PRE-sync head, not the head at
    // commit time: the commit's own delivery row sits above it, so a change
    // another device journals between the snapshot and the commit stays
    // visible to Ping/GetItemEstimate (the wake-up is merely delayed by one
    // extra Ping, never lost).
    let head_after = state.storage.get_latest_change_seq().await.unwrap();
    assert!(
        head_after > 0,
        "the delivery must have journaled a row above the watermark"
    );
    assert_eq!(
        state
            .storage
            .journal_watermark(owner, "calendar")
            .await
            .unwrap(),
        Some(0),
        "a full drain must hold the pre-sync head (0 here), never the commit-time head"
    );
}

/// The DEFAULT (unscoped) calendar folder owns the whole account feed, so a
/// destroyed id IS tombstoned — the Finding E guard must not over-suppress.
#[tokio::test]
async fn unscoped_calendar_delta_tombstones_destroyed_event() {
    let stub = spawn_calendar_stub(
        vec![json!({
            "accountId": "acct", "oldState": "s0", "newState": "s1",
            "hasMoreChanges": false,
            "created": [], "updated": [], "destroyed": ["e1"]
        })],
        vec![stub_event("e1", "uid-e1", "Event One")],
        "query-s",
        "get-s",
        None,
    )
    .await;
    let state = calendar_sync_state(&stub.base).await;
    let owner = "user@example.com";
    let href = "jmap://calendar/acct/e1";
    let server_id = generate_server_id(state.cfg.hmac_secret(), href);
    state
        .storage
        .upsert_item_map(owner, href, href, &server_id, "uid-e1", "etag")
        .await
        .unwrap();
    state
        .storage
        .set_sync_key(owner, "calendar", "key-1", Some("s0"))
        .await
        .unwrap();

    let xml = run_calendar_sync(&state, "key-1").await;
    assert!(
        xml.contains(&format!(
            "<Delete><ServerId>{server_id}</ServerId></Delete>"
        )),
        "the default calendar must deliver the deletion:\n{xml}"
    );
    assert!(
        state
            .storage
            .get_ews_item_by_server_id(owner, &server_id)
            .await
            .unwrap()
            .is_none(),
        "the deleted event's item_map row must be removed"
    );
}

/// A transient `folder_map` read failure while resolving a custom calendar
/// folder must FAIL the Sync closed, not be conflated with "unmapped" (which
/// `perform_sync` treats as an unscoped collection and would serve the
/// default calendar's / account-wide events under the custom folder). The
/// failure is induced by dropping the `folder_map` table after the device
/// has primed its sync key, so the request reaches the resolver.
#[tokio::test]
async fn custom_calendar_folder_resolution_failure_fails_closed() {
    let stub = spawn_calendar_stub(vec![], vec![], "query-s", "get-s", None).await;
    let state = calendar_sync_state(&stub.base).await;
    let owner = "user@example.com";
    let folder_href = "/dav/cal/user@example.com/Side%20Project/";
    let state_collection_id = format!("{folder_href}::dev1");
    // A primed device: the incoming non-zero key matches the stored key, so
    // the request proceeds past the invalid-key guard to the folder
    // resolver.
    state
        .storage
        .set_sync_key(owner, &state_collection_id, "key-1", Some("s0"))
        .await
        .unwrap();
    // Poison the `folder_map` read.
    sqlx::query("DROP TABLE folder_map")
        .execute(state.storage.pool())
        .await
        .unwrap();

    let opts = SyncOptions {
        window_size: 100,
        get_changes: true,
        filter_start: Utc::now() - Duration::weeks(52),
        body_options: crate::eas_sync_options::EasSyncCollectionOptions::default(),
    };
    let result = perform_sync(&PerformSyncParams {
        state: state.clone(),
        owner,
        collection_id: folder_href,
        state_collection_id: &state_collection_id,
        incoming_sync_key: "key-1",
        content_class: "Calendar",
        opts,
        username: owner,
        password: "pw",
        client_mutation_responses: "",
        identity_cache: None,
    })
    .await;
    assert!(
        result.is_err(),
        "a folder_map read failure must fail the Sync closed, got: {result:?}"
    );
}

/// A calendar CollectionId with no `folder_map` row: the SYSTEM ids keep
/// the default-calendar behavior, while any other id (a user-created folder
/// whose mapping vanished) fails closed — treating it as "unscoped" would
/// silently sync the DEFAULT calendar into that folder.
#[test]
fn unmapped_calendar_collection_fails_closed_for_user_folders() {
    for system in ["1", "7", "calendar", "Calendar"] {
        assert_eq!(
            super::unmapped_calendar_collection(system).expect("system ids resolve"),
            None,
            "{system} is a system collection"
        );
    }
    for user in ["mb-custom", "/dav/cal/u/Team/", "f-user-1"] {
        let err = super::unmapped_calendar_collection(user)
            .expect_err("an unmapped user collection must fail closed");
        assert!(
            err.to_string()
                .contains("not mapped to a CalDAV collection"),
            "unexpected error for {user}: {err}"
        );
    }
}

// ---- P0 calendar data loss: an attachment is part of the logical mutation ----

const CAL_ICS: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//test//EN\r\nBEGIN:VEVENT\r\nUID:uid-1\r\nDTSTAMP:20260105T080000Z\r\nDTSTART:20260105T090000Z\r\nDTEND:20260105T100000Z\r\nSUMMARY:Original\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";

fn add_with_attachment_xml(client_id: &str, att_client_id: &str, content: &str) -> String {
    format!(
        "<Sync><Collections><Collection><Class>Calendar</Class>\
<CollectionId>calendar</CollectionId>\
<Add><ClientId>{client_id}</ClientId><ApplicationData>\
<Calendar:Subject>New</Calendar:Subject>\
<Calendar:StartTime>2026-01-05T09:00:00Z</Calendar:StartTime>\
<Calendar:EndTime>2026-01-05T10:00:00Z</Calendar:EndTime>\
<AirSyncBase:Attachments><AirSyncBase:Add>\
<AirSyncBase:ClientId>{att_client_id}</AirSyncBase:ClientId>\
<AirSyncBase:DisplayName>f.txt</AirSyncBase:DisplayName>\
<AirSyncBase:ContentType>text/plain</AirSyncBase:ContentType>\
<AirSyncBase:Method>1</AirSyncBase:Method>\
<AirSyncBase:Content>{content}</AirSyncBase:Content>\
</AirSyncBase:Add></AirSyncBase:Attachments>\
</ApplicationData></Add></Collection></Collections></Sync>"
    )
}

fn change_with_attachment_xml(server_id: &str, att_client_id: &str, content: &str) -> String {
    format!(
        "<Sync><Collections><Collection><Class>Calendar</Class>\
<CollectionId>calendar</CollectionId>\
<Change><ServerId>{server_id}</ServerId><ApplicationData>\
<Calendar:Subject>Updated</Calendar:Subject>\
<AirSyncBase:Attachments><AirSyncBase:Add>\
<AirSyncBase:ClientId>{att_client_id}</AirSyncBase:ClientId>\
<AirSyncBase:DisplayName>f.txt</AirSyncBase:DisplayName>\
<AirSyncBase:ContentType>text/plain</AirSyncBase:ContentType>\
<AirSyncBase:Method>1</AirSyncBase:Method>\
<AirSyncBase:Content>{content}</AirSyncBase:Content>\
</AirSyncBase:Add></AirSyncBase:Attachments>\
</ApplicationData></Change></Collection></Collections></Sync>"
    )
}

fn delete_xml(server_id: &str) -> String {
    format!(
        "<Sync><Collections><Collection><Class>Calendar</Class>\
<CollectionId>calendar</CollectionId>\
<Delete><ServerId>{server_id}</ServerId></Delete>\
</Collection></Collections></Sync>"
    )
}

async fn stub_with_default_calendar() -> CalStub {
    spawn_calendar_stub(vec![], vec![], "query-s", "get-s", None)
        .await
        .with_calendars(vec![json!({
            "id": "cal-default",
            "name": "Calendar",
            "href": "/dav/cal/user@example.com/Calendar/"
        })])
}

#[tokio::test]
async fn calendar_add_with_attachment_persists_it_and_succeeds() {
    let stub = stub_with_default_calendar().await;
    let state = calendar_mutation_state(&stub.base).await;
    let owner = "user@example.com";
    let results = apply_client_sync_mutations(
        state.clone(),
        owner,
        "calendar",
        owner,
        "pw",
        &add_with_attachment_xml("c1", "att-1", "aGVsbG8="),
    )
    .await
    .expect("mutations apply");
    let (server_id, echo) = match results.as_slice() {
        [
            ClientMutationResult::Add {
                status: "1",
                server_id: Some(sid),
                attachments,
                ..
            },
        ] => {
            assert_eq!(attachments.len(), 1, "the added attachment must be echoed");
            (sid.clone(), attachments[0].clone())
        }
        other => panic!("unexpected result: {other:?}"),
    };
    let atts = state
        .storage
        .get_calendar_attachments_for_item(owner, &server_id)
        .await
        .unwrap();
    assert_eq!(atts.len(), 1);
    assert_eq!(atts[0].content_base64, "aGVsbG8=");
    // [MS-ASAIRS] §2.2.2.7/§2.2.2.14: the response echoes ClientId + the
    // FileReference the client needs to delete the attachment later.
    assert_eq!(echo.client_id, "att-1");
    assert_eq!(echo.file_reference, atts[0].id);
}

#[tokio::test]
async fn calendar_add_rejects_invalid_attachment_before_creating_the_event() {
    let stub = stub_with_default_calendar().await;
    let state = calendar_mutation_state(&stub.base).await;
    let owner = "user@example.com";
    let results = apply_client_sync_mutations(
        state.clone(),
        owner,
        "calendar",
        owner,
        "pw",
        &add_with_attachment_xml("c1", "att-1", "!!!not-base64!!!"),
    )
    .await
    .expect("mutations apply");
    assert!(
        matches!(
            results.as_slice(),
            [ClientMutationResult::Add {
                status: "6",
                server_id: None,
                ..
            }]
        ),
        "a malformed attachment must fail the Add before any write: {results:?}"
    );
    assert!(
        stub.dav_calls
            .lock()
            .unwrap()
            .iter()
            .all(|(m, _)| m != "PUT"),
        "no event may be written for a rejected attachment"
    );
}

#[tokio::test]
async fn calendar_add_attachment_persistence_failure_is_not_status_one_and_retry_does_not_duplicate()
 {
    let stub = stub_with_default_calendar().await;
    let state = calendar_mutation_state(&stub.base).await;
    let owner = "user@example.com";
    // Inject a transient storage failure on the post-PUT attachment write.
    sqlx::query("DROP TABLE calendar_attachment")
        .execute(state.storage.pool())
        .await
        .unwrap();

    let first = apply_client_sync_mutations(
        state.clone(),
        owner,
        "calendar",
        owner,
        "pw",
        &add_with_attachment_xml("c1", "att-1", "aGVsbG8="),
    )
    .await
    .expect("mutations apply");
    assert!(
        matches!(
            first.as_slice(),
            [ClientMutationResult::Add { status: "5", .. }]
        ),
        "an incomplete attachment write must not be Status 1: {first:?}"
    );
    let completion = state
        .storage
        .get_client_sync_command(owner, "calendar", "c1")
        .await
        .unwrap();
    assert!(
        !matches!(completion, Some((_, ref s)) if s.as_str() == "1"),
        "the durable completion record must not be written before the attachment"
    );

    // Restore the table and replay the SAME request.
    state.storage.init_schema().await.unwrap();
    let second = apply_client_sync_mutations(
        state.clone(),
        owner,
        "calendar",
        owner,
        "pw",
        &add_with_attachment_xml("c1", "att-1", "aGVsbG8="),
    )
    .await
    .expect("mutations apply");
    let server_id = match second.as_slice() {
        [
            ClientMutationResult::Add {
                status: "1",
                server_id: Some(sid),
                ..
            },
        ] => sid.clone(),
        other => panic!("unexpected retry result: {other:?}"),
    };
    let atts = state
        .storage
        .get_calendar_attachments_for_item(owner, &server_id)
        .await
        .unwrap();
    assert_eq!(
        atts.len(),
        1,
        "a retried Add must not duplicate the attachment"
    );

    // A completed replay must recompute the SAME FileReference so a client
    // whose first response was lost still learns the mapping.
    let third = apply_client_sync_mutations(
        state.clone(),
        owner,
        "calendar",
        owner,
        "pw",
        &add_with_attachment_xml("c1", "att-1", "aGVsbG8="),
    )
    .await
    .expect("mutations apply");
    let echo = match third.as_slice() {
        [
            ClientMutationResult::Add {
                status: "1",
                server_id: Some(sid),
                attachments,
                ..
            },
        ] => {
            assert_eq!(sid, &server_id, "the replay must reuse the ServerId");
            assert_eq!(attachments.len(), 1);
            attachments[0].clone()
        }
        other => panic!("unexpected replay result: {other:?}"),
    };
    assert_eq!(echo.client_id, "att-1");
    assert_eq!(
        echo.file_reference, atts[0].id,
        "the replay echo must match the persisted FileReference"
    );
}

#[tokio::test]
async fn calendar_change_replayed_attachment_add_is_idempotent_by_client_id() {
    let stub = stub_with_default_calendar().await.with_get_body(CAL_ICS);
    let state = calendar_mutation_state(&stub.base).await;
    let owner = "user@example.com";
    let server_id = "srv-1";
    let href = "/dav/cal/user@example.com/Calendar/ev.ics";
    state
        .storage
        .upsert_item_map(
            owner,
            "/dav/cal/user@example.com/Calendar/",
            href,
            server_id,
            "uid-1",
            "\"dav-etag\"",
        )
        .await
        .unwrap();

    let xml = change_with_attachment_xml(server_id, "att-1", "aGVsbG8=");
    for _ in 0..2 {
        let results =
            apply_client_sync_mutations(state.clone(), owner, "calendar", owner, "pw", &xml)
                .await
                .expect("mutations apply");
        assert!(
            matches!(
                results.as_slice(),
                [ClientMutationResult::Change { status: "1", .. }]
            ),
            "the replayed Change must succeed: {results:?}"
        );
    }
    let atts = state
        .storage
        .get_calendar_attachments_for_item(owner, server_id)
        .await
        .unwrap();
    assert_eq!(
        atts.len(),
        1,
        "replaying the same attachment add must upsert, not duplicate"
    );
}

#[tokio::test]
async fn calendar_change_attachment_persistence_failure_is_not_status_one_and_retry_does_not_duplicate()
 {
    let stub = stub_with_default_calendar().await.with_get_body(CAL_ICS);
    let state = calendar_mutation_state(&stub.base).await;
    let owner = "user@example.com";
    let server_id = "srv-2";
    let href = "/dav/cal/user@example.com/Calendar/ev2.ics";
    state
        .storage
        .upsert_item_map(
            owner,
            "/dav/cal/user@example.com/Calendar/",
            href,
            server_id,
            "uid-2",
            "\"dav-etag\"",
        )
        .await
        .unwrap();
    sqlx::query("DROP TABLE calendar_attachment")
        .execute(state.storage.pool())
        .await
        .unwrap();

    let xml = change_with_attachment_xml(server_id, "att-1", "aGVsbG8=");
    let first = apply_client_sync_mutations(state.clone(), owner, "calendar", owner, "pw", &xml)
        .await
        .expect("mutations apply");
    assert!(
        matches!(
            first.as_slice(),
            [ClientMutationResult::Change { status: "5", .. }]
        ),
        "an incomplete attachment write must not be Status 1: {first:?}"
    );

    state.storage.init_schema().await.unwrap();
    let second = apply_client_sync_mutations(state.clone(), owner, "calendar", owner, "pw", &xml)
        .await
        .expect("mutations apply");
    assert!(
        matches!(
            second.as_slice(),
            [ClientMutationResult::Change { status: "1", .. }]
        ),
        "the retry must complete: {second:?}"
    );
    let atts = state
        .storage
        .get_calendar_attachments_for_item(owner, server_id)
        .await
        .unwrap();
    assert_eq!(
        atts.len(),
        1,
        "a retried Change must not duplicate the attachment"
    );
}

#[tokio::test]
async fn calendar_delete_removes_attachments_and_commits_the_cascade() {
    let stub = stub_with_default_calendar().await;
    let state = calendar_mutation_state(&stub.base).await;
    let owner = "user@example.com";
    let server_id = "srv-del";
    let href = "/dav/cal/user@example.com/Calendar/del.ics";
    state
        .storage
        .upsert_item_map(
            owner,
            "/dav/cal/user@example.com/Calendar/",
            href,
            server_id,
            "uid-del",
            "\"dav-etag\"",
        )
        .await
        .unwrap();
    state
        .attachment_manager
        .create_file_attachment(&crate::attachment::CreateAttachmentParams {
            owner,
            parent_item_server_id: server_id,
            name: "f.txt",
            content_type: "text/plain",
            content_base64: "aGVsbG8=",
            is_inline: false,
            content_id: None,
            content_location: None,
        })
        .await
        .expect("seed attachment");

    let results = apply_client_sync_mutations(
        state.clone(),
        owner,
        "calendar",
        owner,
        "pw",
        &delete_xml(server_id),
    )
    .await
    .expect("mutations apply");
    assert!(
        matches!(
            results.as_slice(),
            [ClientMutationResult::Delete { status: "1", .. }]
        ),
        "the Delete must succeed: {results:?}"
    );
    assert!(
        state
            .storage
            .get_calendar_attachments_for_item(owner, server_id)
            .await
            .unwrap()
            .is_empty(),
        "the item's attachments must be removed with it"
    );
    assert!(
        state
            .storage
            .get_ews_item_by_server_id(owner, server_id)
            .await
            .unwrap()
            .is_none(),
        "the item_map row must be removed"
    );
}

#[tokio::test]
async fn calendar_delete_cascade_failure_is_retryable_and_leaves_state_intact() {
    let stub = stub_with_default_calendar().await;
    let state = calendar_mutation_state(&stub.base).await;
    let owner = "user@example.com";
    let server_id = "srv-del-2";
    let href = "/dav/cal/user@example.com/Calendar/del2.ics";
    state
        .storage
        .upsert_item_map(
            owner,
            "/dav/cal/user@example.com/Calendar/",
            href,
            server_id,
            "uid-del-2",
            "\"dav-etag\"",
        )
        .await
        .unwrap();
    state
        .attachment_manager
        .create_file_attachment(&crate::attachment::CreateAttachmentParams {
            owner,
            parent_item_server_id: server_id,
            name: "f.txt",
            content_type: "text/plain",
            content_base64: "aGVsbG8=",
            is_inline: false,
            content_id: None,
            content_location: None,
        })
        .await
        .expect("seed attachment");
    sqlx::query("DROP TABLE calendar_attachment")
        .execute(state.storage.pool())
        .await
        .unwrap();

    let first = apply_client_sync_mutations(
        state.clone(),
        owner,
        "calendar",
        owner,
        "pw",
        &delete_xml(server_id),
    )
    .await
    .expect("mutations apply");
    assert!(
        matches!(
            first.as_slice(),
            [ClientMutationResult::Delete { status: "5", .. }]
        ),
        "a failed local cascade must be retryable, not Status 1: {first:?}"
    );
    // The transaction rolled back: the item_map row survives for the retry.
    assert!(
        state
            .storage
            .get_ews_item_by_server_id(owner, server_id)
            .await
            .unwrap()
            .is_some()
    );

    state.storage.init_schema().await.unwrap();
    let second = apply_client_sync_mutations(
        state.clone(),
        owner,
        "calendar",
        owner,
        "pw",
        &delete_xml(server_id),
    )
    .await
    .expect("mutations apply");
    assert!(
        matches!(
            second.as_slice(),
            [ClientMutationResult::Delete { status: "1", .. }]
        ),
        "the retry must complete: {second:?}"
    );
    assert!(
        state
            .storage
            .get_ews_item_by_server_id(owner, server_id)
            .await
            .unwrap()
            .is_none()
    );
}

#[test]
fn render_client_mutation_responses_echoes_added_attachments() {
    let results = vec![
        ClientMutationResult::Add {
            client_id: Some("c1".into()),
            server_id: Some("s1".into()),
            status: "1",
            attachments: vec![AttachmentEcho {
                client_id: "att-1".into(),
                file_reference: "att-ref-1".into(),
            }],
        },
        ClientMutationResult::Change {
            server_id: "s2".into(),
            status: "1",
            attachments: vec![AttachmentEcho {
                client_id: "att-2".into(),
                file_reference: "att-ref-2".into(),
            }],
        },
        ClientMutationResult::Add {
            client_id: Some("c3".into()),
            server_id: Some("s3".into()),
            status: "1",
            attachments: Vec::new(),
        },
    ];
    let xml = render_client_mutation_responses(&results);
    assert!(
        xml.contains(
            "<Add><ClientId>c1</ClientId><ServerId>s1</ServerId><ApplicationData><AirSyncBase:Attachments><AirSyncBase:Attachment><AirSyncBase:ClientId>att-1</AirSyncBase:ClientId><AirSyncBase:FileReference>att-ref-1</AirSyncBase:FileReference></AirSyncBase:Attachment></AirSyncBase:Attachments></ApplicationData><Status>1</Status></Add>"
        ),
        "Add echo missing: {xml}"
    );
    assert!(
        xml.contains(
            "<Change><ServerId>s2</ServerId><ApplicationData><AirSyncBase:Attachments><AirSyncBase:Attachment><AirSyncBase:ClientId>att-2</AirSyncBase:ClientId><AirSyncBase:FileReference>att-ref-2</AirSyncBase:FileReference></AirSyncBase:Attachment></AirSyncBase:Attachments></ApplicationData><Status>1</Status></Change>"
        ),
        "Change echo missing: {xml}"
    );
    assert!(
        xml.contains("<Add><ClientId>c3</ClientId><ServerId>s3</ServerId><Status>1</Status></Add>"),
        "an attachment-less Add must not carry ApplicationData: {xml}"
    );
}

/// The prepared attachment batch holds every base64 payload until the event
/// PUT, so its aggregate size must be bounded (not only each attachment). A
/// batch whose base64 total exceeds the request-body ceiling is rejected before
/// any event is written.
#[tokio::test]
async fn prepared_attachment_batch_is_bounded_by_the_request_budget() {
    use crate::attachment::ParsedEasAttachmentAdd;
    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .expect("in-memory storage");
    storage.init_schema().await.expect("schema init");
    let cfg = crate::config::Config {
        jmap_base: "http://127.0.0.1:1".to_string(),
        caldav_base: "http://127.0.0.1:1".to_string(),
        email_enabled: true,
        prefer_jmap_calendar: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        max_body_bytes: 100,
        ..Default::default()
    };
    let state = Arc::new(AppState::new(cfg, Arc::new(storage)));
    let add = |n: usize| ParsedEasAttachmentAdd {
        display_name: "f.txt".into(),
        method: 1,
        estimated_data_size: 0,
        content_type: "text/plain".into(),
        content_id: None,
        content_location: None,
        client_id: None,
        is_inline: false,
        content_base64: "A".repeat(n),
    };
    // Two 60-byte payloads sum to 120 > the 100-byte budget.
    match super::prepare_attachments(&state, vec![add(60), add(60)]) {
        Ok(_) => panic!("an over-budget batch must be rejected"),
        Err(e) => assert!(e.to_string().contains("budget"), "unexpected error: {e}"),
    }
    // A single 60-byte payload fits.
    assert!(super::prepare_attachments(&state, vec![add(60)]).is_ok());
}
