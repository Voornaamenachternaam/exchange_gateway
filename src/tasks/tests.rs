use super::{
    MutationKind, MutationResult, NoteMirror, NoteMutation, NoteRow, TaskMirror, TaskMutation,
    TaskRow, VJOURNAL_MAPPED, VTODO_MAPPED, apply_note_mutations, apply_task_mutations,
    build_vjournal, build_vtodo, class_to_sensitivity, eas_datetime_to_ical_utc, escape_ical_text,
    fold_ical_document, ical_floating_to_eas, ical_utc_to_eas, importance_to_priority,
    inventory_differs, note_mirror_from_vjournal, note_mutation_receipt_bound,
    parse_note_mutations, parse_task_mutations, patch_component_ics, priority_to_importance,
    render_eas_note, render_eas_task, render_mutation_responses, resource_filename,
    sensitivity_to_class, task_mirror_from_vtodo, task_mutation_receipt_bound, unfolded_lines,
};
use std::sync::Arc;

#[test]
fn parse_task_mutation_add_with_body() {
    let xml = r#"<Collection>
            <Commands>
              <Add>
                <ClientId>client-1</ClientId>
                <ApplicationData>
                  <Tasks:Subject>Buy milk</Tasks:Subject>
                  <Tasks:Importance>2</Tasks:Importance>
                  <Tasks:Complete>0</Tasks:Complete>
                  <Tasks:Body>Remember the 2%</Tasks:Body>
                  <Tasks:Categories><Tasks:Category>Errands</Tasks:Category><Tasks:Category>Home</Tasks:Category></Tasks:Categories>
                </ApplicationData>
              </Add>
            </Commands>
          </Collection>"#;
    let muts = parse_task_mutations(xml).unwrap();
    assert_eq!(muts.len(), 1);
    let m = &muts[0];
    assert_eq!(m.kind, MutationKind::Add);
    assert_eq!(m.client_id.as_deref(), Some("client-1"));
    assert_eq!(m.fields.subject.as_deref(), Some("Buy milk"));
    assert_eq!(m.fields.importance, Some(2));
    assert_eq!(m.fields.complete, Some(0));
    assert_eq!(m.fields.body.as_deref(), Some("Remember the 2%"));
    assert_eq!(m.fields.categories.as_deref(), Some("Errands;Home"));
}

#[test]
fn parse_task_mutation_change_and_delete() {
    let xml = r#"<Collection>
            <Commands>
              <Change>
                <ServerId>task-abc</ServerId>
                <ApplicationData>
                  <Tasks:Subject>Updated</Tasks:Subject>
                  <Tasks:Complete>1</Tasks:Complete>
                </ApplicationData>
              </Change>
              <Delete>
                <ServerId>task-xyz</ServerId>
              </Delete>
            </Commands>
          </Collection>"#;
    let muts = parse_task_mutations(xml).unwrap();
    assert_eq!(muts.len(), 2);
    assert_eq!(muts[0].kind, MutationKind::Change);
    assert_eq!(muts[0].server_id, "task-abc");
    assert_eq!(muts[0].fields.subject.as_deref(), Some("Updated"));
    assert_eq!(muts[0].fields.complete, Some(1));
    assert_eq!(muts[1].kind, MutationKind::Delete);
    assert_eq!(muts[1].server_id, "task-xyz");
}

#[test]
fn parse_note_mutation_with_airsyncbody() {
    let xml = r#"<Collection>
            <Commands>
              <Add>
                <ClientId>c-1</ClientId>
                <ApplicationData>
                  <Notes:Subject>My note</Notes:Subject>
                  <Notes:MessageClass>IPM.StickyNote</Notes:MessageClass>
                  <AirSyncBase:Body>
                    <AirSyncBase:Type>1</AirSyncBase:Type>
                    <AirSyncBase:Data>Hello note body</AirSyncBase:Data>
                  </AirSyncBase:Body>
                  <Notes:Categories><Notes:Category>Ideas</Notes:Category></Notes:Categories>
                </ApplicationData>
              </Add>
            </Commands>
          </Collection>"#;
    let muts = parse_note_mutations(xml).unwrap();
    assert_eq!(muts.len(), 1);
    let m = &muts[0];
    assert_eq!(m.kind, MutationKind::Add);
    assert_eq!(m.fields.subject.as_deref(), Some("My note"));
    assert_eq!(m.fields.message_class.as_deref(), Some("IPM.StickyNote"));
    assert_eq!(m.fields.body.as_deref(), Some("Hello note body"));
    assert_eq!(m.fields.categories.as_deref(), Some("Ideas"));
}

#[test]
fn render_task_roundtrip_fields() {
    let row = TaskRow {
        id: 1,
        owner: "u".to_string(),
        server_id: "task-1".to_string(),
        subject: Some("Test".to_string()),
        importance: Some(2),
        sensitivity: None,
        start_date: Some("2026-09-03".to_string()),
        due_date: Some("2026-09-04".to_string()),
        utc_start_date: None,
        utc_due_date: None,
        complete: 0,
        date_completed: None,
        reminder_set: 1,
        reminder_time: Some("2026-09-03T09:00:00Z".to_string()),
        categories: Some("A;B".to_string()),
        body: Some("body text".to_string()),
        caldav_href: None,
        etag: None,
        uid: None,
        updated_at: None,
    };
    let rendered = render_eas_task(&row);
    assert!(rendered.contains("<Tasks:Subject>Test</Tasks:Subject>"));
    assert!(rendered.contains("<Tasks:Importance>2</Tasks:Importance>"));
    assert!(rendered.contains("<Tasks:Complete>0</Tasks:Complete>"));
    assert!(rendered.contains("<Tasks:ReminderSet>1</Tasks:ReminderSet>"));
    assert!(rendered.contains("<Tasks:ReminderTime>2026-09-03T09:00:00Z</Tasks:ReminderTime>"));
    assert!(rendered.contains("<Tasks:Body>body text</Tasks:Body>"));
    assert!(rendered.contains("<Tasks:Category>A</Tasks:Category>"));
    assert!(rendered.contains("<Tasks:Category>B</Tasks:Category>"));
}

#[test]
fn render_note_defaults_message_class() {
    let row = NoteRow {
        id: 1,
        owner: "u".to_string(),
        server_id: "note-1".to_string(),
        subject: Some("S".to_string()),
        message_class: None,
        body: Some("B".to_string()),
        categories: None,
        last_modified_date: None,
        caldav_href: None,
        etag: None,
        uid: None,
        updated_at: None,
    };
    let rendered = render_eas_note(&row);
    assert!(rendered.contains("<Notes:MessageClass>IPM.StickyNote</Notes:MessageClass>"));
    assert!(rendered.contains("<Notes:Subject>S</Notes:Subject>"));
    assert!(rendered.contains("<AirSyncBase:Data>B</AirSyncBase:Data>"));
}

// ===================== §15 CalDAV bridge tests =====================

fn sample_task_mirror() -> TaskMirror {
    TaskMirror {
        subject: Some("Ship the bridge; check lists, and alarms".to_string()),
        importance: Some(2),
        sensitivity: Some(2),
        start_date: Some("2026-09-03T09:00:00.000".to_string()),
        due_date: Some("2026-09-04T17:00:00.000".to_string()),
        utc_start_date: Some("2026-09-03T07:00:00.000Z".to_string()),
        utc_due_date: Some("2026-09-04T15:00:00.000Z".to_string()),
        complete: 0,
        date_completed: None,
        reminder_set: 1,
        reminder_time: Some("2026-09-03T08:45:00.000Z".to_string()),
        categories: Some("Errands;Home, Sweet".to_string()),
        body: Some("Line one\nLine two, with comma".to_string()),
        uid: Some("task-roundtrip".to_string()),
    }
}

#[test]
fn vtodo_build_parse_roundtrip_preserves_projection() {
    let mirror = sample_task_mirror();
    let ics = build_vtodo("task-roundtrip", &mirror);
    assert!(ics.contains("BEGIN:VTODO"));
    // Folded output must re-unfold into the same logical lines.
    let parsed = task_mirror_from_vtodo(&ics).expect("round-trip parse");
    assert_eq!(
        parsed.subject.as_deref(),
        Some("Ship the bridge; check lists, and alarms")
    );
    assert_eq!(parsed.importance, Some(2));
    assert_eq!(parsed.sensitivity, Some(2));
    assert_eq!(
        parsed.start_date.as_deref(),
        Some("2026-09-03T09:00:00.000")
    );
    assert_eq!(parsed.due_date.as_deref(), Some("2026-09-04T17:00:00.000"));
    assert_eq!(
        parsed.utc_start_date.as_deref(),
        Some("2026-09-03T07:00:00.000Z")
    );
    assert_eq!(
        parsed.utc_due_date.as_deref(),
        Some("2026-09-04T15:00:00.000Z")
    );
    assert_eq!(parsed.complete, 0);
    assert!(parsed.date_completed.is_none());
    assert_eq!(parsed.reminder_set, 1);
    assert_eq!(
        parsed.reminder_time.as_deref(),
        Some("2026-09-03T08:45:00.000Z")
    );
    assert_eq!(parsed.categories.as_deref(), Some("Errands;Home, Sweet"));
    assert_eq!(
        parsed.body.as_deref(),
        Some("Line one\nLine two, with comma")
    );
    assert_eq!(parsed.uid.as_deref(), Some("task-roundtrip"));
}

#[test]
fn vtodo_completed_roundtrip_and_reset() {
    let mut mirror = sample_task_mirror();
    mirror.complete = 1;
    mirror.date_completed = Some("2026-09-05T10:00:00.000Z".to_string());
    mirror.reminder_set = 0;
    mirror.reminder_time = None;
    let ics = build_vtodo("done-1", &mirror);
    assert!(ics.contains("STATUS:COMPLETED"));
    let parsed = task_mirror_from_vtodo(&ics).expect("parse");
    assert_eq!(parsed.complete, 1);
    assert_eq!(
        parsed.date_completed.as_deref(),
        Some("2026-09-05T10:00:00.000Z")
    );

    // Un-completing a previously completed task resets STATUS.
    let mut mirror2 = mirror.clone();
    mirror2.complete = 0;
    mirror2.date_completed = None;
    let patched = patch_component_ics(
        &ics,
        "VTODO",
        VTODO_MAPPED,
        &mirror2.vtodo_lines(Some(&ics)),
        Some("done-1"),
    )
    .expect("patch");
    assert!(patched.contains("STATUS:NEEDS-ACTION"));
    assert!(!patched.contains("STATUS:COMPLETED"));
    let reparsed = task_mirror_from_vtodo(&patched).expect("re-parse");
    assert_eq!(reparsed.complete, 0);
    assert!(reparsed.date_completed.is_none());
}

#[test]
fn vtodo_uncomplete_preserves_foreign_status() {
    // A foreign non-COMPLETED status (e.g. IN-PROCESS) must survive an
    // EAS Change that reports the task as not complete, rather than being
    // dropped because EAS has no projection for it.
    let ics = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VTODO\r\nUID:keep-uid\r\nDTSTAMP:20250101T000000Z\r\nSUMMARY:Old\r\nSTATUS:IN-PROCESS\r\nEND:VTODO\r\nEND:VCALENDAR\r\n";
    let mirror = TaskMirror {
        subject: Some("New".to_string()),
        complete: 0,
        uid: Some("keep-uid".to_string()),
        ..Default::default()
    };
    let patched = patch_component_ics(
        ics,
        "VTODO",
        VTODO_MAPPED,
        &mirror.vtodo_lines(Some(ics)),
        Some("keep-uid"),
    )
    .expect("patch");
    assert!(patched.contains("STATUS:IN-PROCESS"));
    assert!(!patched.contains("STATUS:NEEDS-ACTION"));
}

#[test]
fn patch_vtodo_preserves_foreign_properties() {
    let ics = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//foreign//EN\r\nBEGIN:VTODO\r\nUID:keep-uid\r\nDTSTAMP:20250101T000000Z\r\nSUMMARY:Old subject\r\nDUE;TZID=Europe/Berlin:20260904T170000\r\nRRULE:FREQ=WEEKLY;BYDAY=MO\r\nATTENDEE;CN=Alice:mailto:alice@example.com\r\nURL:https://example.com/info\r\nX-COMPANY-CODE:ABC-123\r\nBEGIN:VALARM\r\nACTION:DISPLAY\r\nTRIGGER;VALUE=DATE-TIME:20260903T080000Z\r\nEND:VALARM\r\nEND:VTODO\r\nEND:VCALENDAR\r\n";
    let mirror = TaskMirror {
        subject: Some("New subject".to_string()),
        importance: Some(1),
        uid: Some("keep-uid".to_string()),
        ..Default::default()
    };
    let patched = patch_component_ics(
        ics,
        "VTODO",
        VTODO_MAPPED,
        &mirror.vtodo_lines(Some(ics)),
        Some("keep-uid"),
    )
    .expect("patch");
    // Foreign properties survive verbatim.
    assert!(patched.contains("RRULE:FREQ=WEEKLY;BYDAY=MO"));
    assert!(patched.contains("ATTENDEE;CN=Alice:mailto:alice@example.com"));
    assert!(patched.contains("URL:https://example.com/info"));
    assert!(patched.contains("X-COMPANY-CODE:ABC-123"));
    // Mapped properties are replaced, not duplicated.
    assert!(patched.contains("SUMMARY:New subject"));
    assert!(!patched.contains("Old subject"));
    assert!(patched.matches("SUMMARY:").count() == 1);
    // The whole VALARM block is rewritten as a unit (no reminder in the
    // new mirror → the block is gone, ACTION:DISPLAY gone with it).
    assert!(!patched.contains("BEGIN:VALARM"));
    // The gateway-owned DUE is replaced by the (empty) mirror's — no
    // stale DUE survives when EAS has none.
    assert!(!patched.contains("DUE;TZID="));
    // UID preserved, DTSTAMP refreshed past the original.
    assert!(patched.contains("UID:keep-uid"));
    assert!(!patched.contains("DTSTAMP:20250101T000000Z"));
    // And the patched document still parses.
    assert!(task_mirror_from_vtodo(&patched).is_some());
}

#[test]
fn vjournal_build_parse_roundtrip() {
    let mirror = NoteMirror {
        subject: Some("Idea; keep it".to_string()),
        message_class: Some("IPM.StickyNote".to_string()),
        body: Some("Body, with; punctuation\nand newline".to_string()),
        categories: Some("Ideas;Later".to_string()),
        last_modified_date: Some("2026-09-03T07:00:00Z".to_string()),
        uid: Some("note-roundtrip".to_string()),
    };
    let ics = build_vjournal("note-roundtrip", &mirror);
    assert!(ics.contains("BEGIN:VJOURNAL"));
    let parsed = note_mirror_from_vjournal(&ics).expect("parse");
    assert_eq!(parsed.subject.as_deref(), Some("Idea; keep it"));
    assert_eq!(parsed.message_class.as_deref(), Some("IPM.StickyNote"));
    assert_eq!(
        parsed.body.as_deref(),
        Some("Body, with; punctuation\nand newline")
    );
    assert_eq!(parsed.categories.as_deref(), Some("Ideas;Later"));
    assert_eq!(parsed.uid.as_deref(), Some("note-roundtrip"));

    let patched = patch_component_ics(
        &ics,
        "VJOURNAL",
        VJOURNAL_MAPPED,
        &mirror.vjournal_lines(),
        Some("note-roundtrip"),
    )
    .expect("patch");
    assert!(patched.contains("BEGIN:VJOURNAL"));
    let reparsed = note_mirror_from_vjournal(&patched).expect("re-parse");
    assert_eq!(reparsed.subject.as_deref(), Some("Idea; keep it"));
}

#[test]
fn importance_priority_mapping_matrix() {
    for (imp, pri) in [(0, "9"), (1, "5"), (2, "1")] {
        assert_eq!(importance_to_priority(imp).to_string(), pri);
        assert_eq!(priority_to_importance(pri), Some(imp));
    }
    assert_eq!(priority_to_importance("0"), None);
    assert_eq!(priority_to_importance("10"), None);
}

#[test]
fn sensitivity_class_mapping_matrix() {
    for (sens, class) in [
        (0, "PUBLIC"),
        (1, "X-PERSONAL"),
        (2, "PRIVATE"),
        (3, "CONFIDENTIAL"),
    ] {
        assert_eq!(sensitivity_to_class(sens), class);
        assert_eq!(class_to_sensitivity(class), Some(sens));
    }
    assert_eq!(class_to_sensitivity("X-UNKNOWN"), None);
}

#[test]
fn eas_ical_datetime_conversions() {
    // UTC wire value → iCalendar → back, format preserved.
    assert_eq!(
        eas_datetime_to_ical_utc("2026-09-03T07:00:00.000Z").as_deref(),
        Some("20260903T070000Z")
    );
    assert_eq!(
        ical_utc_to_eas("20260903T070000Z").as_deref(),
        Some("2026-09-03T07:00:00.000Z")
    );
    // Zone-less EAS value is UTC per [MS-ASDTYPE].
    assert_eq!(
        eas_datetime_to_ical_utc("2026-09-03T07:00:00.000").as_deref(),
        Some("20260903T070000Z")
    );
    // Date-only → midnight UTC.
    assert_eq!(
        eas_datetime_to_ical_utc("2026-09-03").as_deref(),
        Some("20260903T000000Z")
    );
    // Floating parse of a foreign DTSTART keeps wall clock.
    assert_eq!(
        ical_floating_to_eas("20260903T070000").as_deref(),
        Some("2026-09-03T07:00:00.000")
    );
    assert!(eas_datetime_to_ical_utc("not a date").is_none());
}

#[test]
fn ical_text_escaping_roundtrips() {
    let raw = "semi;colon, comma\\ backslash\nnewline";
    let escaped = escape_ical_text(raw);
    assert!(escaped.contains("\\;"));
    assert!(escaped.contains("\\,"));
    assert!(escaped.contains("\\\\"));
    assert!(escaped.contains("\\n"));
    assert!(!escaped.contains('\n'));
    let unescaped = crate::ical_parser::unescape_ical_text(&escaped);
    assert_eq!(unescaped, raw);
}

#[test]
fn folded_document_unfolds_to_logical_lines() {
    let long = format!("DESCRIPTION:{}", "x".repeat(200));
    let doc = fold_ical_document(std::slice::from_ref(&long));
    for line in doc.lines() {
        assert!(line.len() <= 76, "folded line too long: {}", line.len());
    }
    assert_eq!(unfolded_lines(&doc), vec![long]);
}

#[test]
fn folding_preserves_trailing_whitespace() {
    // A value ending in a space (or with a space exactly at a fold
    // boundary) must survive the fold→unfold round-trip: RFC 5545 §3.1
    // unfolding only removes CRLF + one space, never content whitespace.
    for value in [
        "SUMMARY:ends with space ".to_string(),
        format!("DESCRIPTION:{} ", "y".repeat(74)),
        format!("DESCRIPTION:{} ", "y".repeat(80)),
    ] {
        let doc = fold_ical_document(std::slice::from_ref(&value));
        assert_eq!(
            unfolded_lines(&doc),
            vec![value.clone()],
            "trailing whitespace lost for {value:?}"
        );
    }
}

async fn backend_down_state() -> Arc<crate::models::AppState> {
    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .expect("in-memory storage");
    storage.init_schema().await.expect("schema init");
    let cfg = crate::config::Config {
        caldav_base: "http://127.0.0.1:1".to_string(),
        hmac_secret: secrecy::SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    Arc::new(crate::models::AppState::new(cfg, Arc::new(storage)))
}

async fn backend_off_state() -> Arc<crate::models::AppState> {
    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .expect("in-memory storage");
    storage.init_schema().await.expect("schema init");
    let cfg = crate::config::Config {
        hmac_secret: secrecy::SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    Arc::new(crate::models::AppState::new(cfg, Arc::new(storage)))
}

fn add_task_mutation() -> TaskMutation {
    let xml = r#"<Collection><Commands><Add><ClientId>c1</ClientId><ApplicationData><Tasks:Subject>Write-through me</Tasks:Subject><Tasks:Importance>1</Tasks:Importance></ApplicationData></Add></Commands></Collection>"#;
    parse_task_mutations(xml)
        .expect("parse")
        .into_iter()
        .next()
        .unwrap()
}

fn change_task_mutation(server_id: &str) -> TaskMutation {
    let xml = format!(
        r#"<Collection><Commands><Change><ServerId>{server_id}</ServerId><ApplicationData><Tasks:Subject>Changed while down</Tasks:Subject></ApplicationData></Change></Commands></Collection>"#
    );
    parse_task_mutations(&xml)
        .expect("parse")
        .into_iter()
        .next()
        .unwrap()
}

fn delete_task_mutation(server_id: &str) -> TaskMutation {
    let xml = format!(
        r#"<Collection><Commands><Delete><ServerId>{server_id}</ServerId></Delete></Commands></Collection>"#
    );
    parse_task_mutations(&xml)
        .expect("parse")
        .into_iter()
        .next()
        .unwrap()
}

async fn seed_mirrored_task(state: &crate::models::AppState, server_id: &str) {
    state
        .storage
        .upsert_task(
            "u@example.com",
            server_id,
            &crate::storage::TaskFields {
                subject: Some("Original"),
                importance: Some(1),
                caldav_href: Some("/cal/u@example.com/Tasks/task-x.ics"),
                etag: Some("etag-1"),
                uid: Some("task-x"),
                ..Default::default()
            },
        )
        .await
        .expect("seed");
}

#[tokio::test]
async fn task_add_fails_closed_when_backend_unreachable() {
    let state = backend_down_state().await;
    let results = apply_task_mutations(
        &state,
        "u@example.com",
        "pw",
        "7::dev",
        &[add_task_mutation()],
    )
    .await
    .expect("apply");
    assert_eq!(
        results[0].status, "6",
        "unreachable backend must fail closed"
    );
    let row = state
        .storage
        .get_task("u@example.com", &results[0].server_id)
        .await
        .expect("read");
    assert!(
        row.is_none(),
        "no local mirror may exist for a failed write-through"
    );
}

#[tokio::test]
async fn task_change_fails_closed_when_backend_unreachable() {
    let state = backend_down_state().await;
    seed_mirrored_task(&state, "task-x").await;
    let results = apply_task_mutations(
        &state,
        "u@example.com",
        "pw",
        "7::dev",
        &[change_task_mutation("task-x")],
    )
    .await
    .expect("apply");
    assert_eq!(results[0].status, "6");
    let row = state
        .storage
        .get_task("u@example.com", "task-x")
        .await
        .expect("read")
        .expect("row kept");
    assert_eq!(row.subject.as_deref(), Some("Original"), "mirror untouched");
}

#[tokio::test]
async fn task_delete_fails_closed_when_backend_unreachable() {
    let state = backend_down_state().await;
    seed_mirrored_task(&state, "task-x").await;
    let results = apply_task_mutations(
        &state,
        "u@example.com",
        "pw",
        "7::dev",
        &[delete_task_mutation("task-x")],
    )
    .await
    .expect("apply");
    assert_eq!(results[0].status, "6");
    let row = state
        .storage
        .get_task("u@example.com", "task-x")
        .await
        .expect("read");
    assert!(
        row.is_some(),
        "mirrored row must survive a failed backend delete"
    );
}

#[tokio::test]
async fn task_delete_of_unmirrored_row_works_without_backend() {
    // A legacy (never-pushed) row has no backend identity, so a Delete
    // stays local even when the backend is unreachable.
    let state = backend_down_state().await;
    state
        .storage
        .upsert_task(
            "u@example.com",
            "task-local",
            &crate::storage::TaskFields {
                subject: Some("Legacy"),
                ..Default::default()
            },
        )
        .await
        .expect("seed");
    let results = apply_task_mutations(
        &state,
        "u@example.com",
        "pw",
        "7::dev",
        &[delete_task_mutation("task-local")],
    )
    .await
    .expect("apply");
    assert_eq!(results[0].status, "1");
    let row = state
        .storage
        .get_task("u@example.com", "task-local")
        .await
        .expect("read");
    assert!(row.is_none());
}

#[tokio::test]
async fn task_mutation_local_when_backend_not_configured() {
    let state = backend_off_state().await;
    let results = apply_task_mutations(
        &state,
        "u@example.com",
        "pw",
        "7::dev",
        &[add_task_mutation()],
    )
    .await
    .expect("apply");
    assert_eq!(results[0].status, "1");
    let row = state
        .storage
        .get_task("u@example.com", &results[0].server_id)
        .await
        .expect("read")
        .expect("local add stored");
    assert_eq!(row.subject.as_deref(), Some("Write-through me"));
    assert!(row.caldav_href.is_none());
}

#[tokio::test]
async fn task_add_retry_same_client_id_is_idempotent() {
    // An EAS client that did not see our response re-sends the same
    // ClientId; the second Add must replay the first ServerId instead of
    // creating a second task.
    let state = backend_off_state().await;
    let first = apply_task_mutations(
        &state,
        "u@example.com",
        "pw",
        "7::dev",
        &[add_task_mutation()],
    )
    .await
    .expect("first apply");
    assert_eq!(first[0].status, "1");
    let server_id = first[0].server_id.clone();

    let retry = apply_task_mutations(
        &state,
        "u@example.com",
        "pw",
        "7::dev",
        &[add_task_mutation()],
    )
    .await
    .expect("retry apply");
    assert_eq!(retry[0].status, "1");
    assert_eq!(
        retry[0].server_id, server_id,
        "retry must replay the recorded ServerId"
    );

    let all = state
        .storage
        .get_all_tasks_for_owner("u@example.com")
        .await
        .expect("list");
    assert_eq!(all.len(), 1, "retry must not create a second task");
}

#[tokio::test]
async fn failed_task_add_is_not_cached_so_retry_reattempts() {
    // A failed Add must not be recorded as a permanent result: with the
    // backend reachable again, the same ClientId Add must go through rather
    // than replay a cached error. Nothing is written on failure, so the
    // retry finds no cached command and re-attempts.
    let state = backend_down_state().await;
    let failed = apply_task_mutations(
        &state,
        "u@example.com",
        "pw",
        "7::dev",
        &[add_task_mutation()],
    )
    .await
    .expect("apply");
    assert_eq!(failed[0].status, "6");
    assert_eq!(
        state
            .storage
            .get_client_sync_command("u@example.com", "7::dev", "c1")
            .await
            .expect("read"),
        None,
        "a failed Add must not be cached, so a retry re-attempts it"
    );
}

fn add_note_mutation() -> NoteMutation {
    let xml = r#"<Collection><Commands><Add><ClientId>c1</ClientId><ApplicationData><Notes:Subject>Note one</Notes:Subject><AirSyncBase:Body><AirSyncBase:Type>1</AirSyncBase:Type><AirSyncBase:Data>NB</AirSyncBase:Data></AirSyncBase:Body></ApplicationData></Add></Commands></Collection>"#;
    parse_note_mutations(xml)
        .expect("parse")
        .into_iter()
        .next()
        .unwrap()
}

fn delete_note_mutation(server_id: &str) -> NoteMutation {
    let xml = format!(
        r#"<Collection><Commands><Delete><ServerId>{server_id}</ServerId></Delete></Commands></Collection>"#
    );
    parse_note_mutations(&xml)
        .expect("parse")
        .into_iter()
        .next()
        .unwrap()
}

async fn seed_mirrored_note(state: &crate::models::AppState, server_id: &str) {
    state
        .storage
        .upsert_note(
            "u@example.com",
            server_id,
            &crate::storage::NoteFields {
                subject: Some("Original"),
                caldav_href: Some("/cal/u@example.com/Notes/note-x.ics"),
                etag: Some("etag-1"),
                uid: Some("note-x"),
                ..Default::default()
            },
        )
        .await
        .expect("seed");
}

#[tokio::test]
async fn note_add_fails_closed_when_backend_unreachable() {
    let state = backend_down_state().await;
    let results = apply_note_mutations(
        &state,
        "u@example.com",
        "pw",
        "10::dev",
        &[add_note_mutation()],
    )
    .await
    .expect("apply");
    assert_eq!(results[0].status, "6");
    let row = state
        .storage
        .get_note("u@example.com", &results[0].server_id)
        .await
        .expect("read");
    assert!(row.is_none());
}

#[tokio::test]
async fn note_delete_fails_closed_when_backend_unreachable() {
    let state = backend_down_state().await;
    seed_mirrored_note(&state, "note-x").await;
    let results = apply_note_mutations(
        &state,
        "u@example.com",
        "pw",
        "10::dev",
        &[delete_note_mutation("note-x")],
    )
    .await
    .expect("apply");
    assert_eq!(results[0].status, "6");
    let row = state
        .storage
        .get_note("u@example.com", "note-x")
        .await
        .expect("read");
    assert!(row.is_some());
}

#[tokio::test]
async fn note_mutation_local_when_backend_not_configured() {
    let state = backend_off_state().await;
    let results = apply_note_mutations(
        &state,
        "u@example.com",
        "pw",
        "10::dev",
        &[add_note_mutation()],
    )
    .await
    .expect("apply");
    assert_eq!(results[0].status, "1");
    let row = state
        .storage
        .get_note("u@example.com", &results[0].server_id)
        .await
        .expect("read")
        .expect("local note stored");
    assert_eq!(row.subject.as_deref(), Some("Note one"));
    assert!(row.caldav_href.is_none());
}

#[test]
fn inventory_diff_detects_every_divergence() {
    let m = |h: &str, e: &str| (h.to_string(), Some(e.to_string()));
    let mirror = vec![m("/cal/u/Tasks/a.ics", "e1"), m("/cal/u/Tasks/b.ics", "e2")];
    // Identical inventory: unchanged.
    assert!(!inventory_differs(
        &mirror,
        &[m("/cal/u/Tasks/a.ics", "e1"), m("/cal/u/Tasks/b.ics", "e2")]
    ));
    // Remote etag changed.
    assert!(inventory_differs(
        &mirror,
        &[m("/cal/u/Tasks/a.ics", "e1"), m("/cal/u/Tasks/b.ics", "eX")]
    ));
    // Remote object added.
    assert!(inventory_differs(
        &mirror,
        &[
            m("/cal/u/Tasks/a.ics", "e1"),
            m("/cal/u/Tasks/b.ics", "e2"),
            m("/cal/u/Tasks/c.ics", "e3")
        ]
    ));
    // Remote object deleted.
    assert!(inventory_differs(&mirror, &[m("/cal/u/Tasks/a.ics", "e1")]));
    // Both empty: unchanged.
    assert!(!inventory_differs(&[], &[]));
    // Mirror empty, remote has one: changed.
    assert!(inventory_differs(&[], &[m("/cal/u/Tasks/a.ics", "e1")]));
    // A resource the server reported WITHOUT an etag is no signal: the
    // probe must not report a permanent change (and reconcile-loop every
    // tick) for a resource that simply omitted getetag.
    assert!(!inventory_differs(
        &mirror,
        &[
            m("/cal/u/Tasks/a.ics", "e1"),
            ("/cal/u/Tasks/b.ics".to_string(), None)
        ]
    ));
    // Mirror row never fetched an etag vs remote etag: still no signal.
    assert!(!inventory_differs(
        &[
            m("/cal/u/Tasks/a.ics", "e1"),
            ("/cal/u/Tasks/b.ics".to_string(), None)
        ],
        &[m("/cal/u/Tasks/a.ics", "e1"), m("/cal/u/Tasks/b.ics", "e2")]
    ));
}

#[tokio::test]
async fn backend_inventory_probe_marks_unreachable_class_failed() {
    let state = backend_down_state().await;
    let probe = crate::tasks::backend_inventory_changed(&state, "u@example.com", "pw", true, false)
        .await
        .expect("client construction succeeds; per-class failure is reported in the probe");
    assert!(
        probe.tasks_failed,
        "unreachable Tasks collection must be marked failed"
    );
    assert!(!probe.tasks_changed);
    // The class is reported independently, so the caller can keep probing
    // the OTHER class while disabling only this one.
    assert!(!probe.notes_failed);
}

#[tokio::test]
async fn backend_inventory_probe_not_configured() {
    // caldav_base empty: the Ping caller guards on it, but if reached the
    // probe must fail closed per class rather than fabricate a change.
    let state = backend_off_state().await;
    let probe = crate::tasks::backend_inventory_changed(&state, "u@example.com", "pw", true, true)
        .await
        .expect("client construction succeeds even with an empty base");
    assert!(probe.tasks_failed);
    assert!(probe.notes_failed);
    assert!(!probe.tasks_changed);
    assert!(!probe.notes_changed);
}

#[test]
fn resource_filename_is_url_safe() {
    assert_eq!(resource_filename("task-abc_1.2"), "task-abc_1.2.ics");
    assert_ne!(resource_filename("task/../../etc"), "task/../../etc.ics");
    assert!(resource_filename("task/../../etc").ends_with(".ics"));
    assert!(resource_filename("").ends_with(".ics"));
}

/// A CalDAV stub whose MKCALENDAR succeeds, whose `calendar-query` REPORT
/// lists one resource with a CHANGED etag and no inline data (forcing a
/// targeted GET), and whose GET answers 500.
async fn spawn_caldav_report_then_get_500() -> String {
    use axum::http::StatusCode;
    use axum::response::Response;
    use axum::routing::any;

    const REPORT_BODY: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:response>
    <D:href>/cal/u@example.com/Tasks/x.ics</D:href>
    <D:propstat>
      <D:prop><D:getetag>"new-etag"</D:getetag></D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
</D:multistatus>"#;

    let handler = move |method: axum::http::Method| async move {
        let (status, body) = match method.as_str() {
            "MKCALENDAR" => (StatusCode::CREATED, String::new()),
            "REPORT" => (StatusCode::MULTI_STATUS, REPORT_BODY.to_string()),
            "GET" => (StatusCode::INTERNAL_SERVER_ERROR, String::new()),
            _ => (StatusCode::OK, String::new()),
        };
        Response::builder()
            .status(status)
            .body(axum::body::Body::from(body))
            .expect("stub response")
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let base = format!("http://127.0.0.1:{port}");
    let app = axum::Router::new().fallback(any(handler));
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });
    base
}

/// Finding #17: a targeted resource GET that FAILS (not 404) must fail the
/// whole reconcile closed — never acknowledge a stale mirror — and must NOT
/// delete the row (no silent data loss on a transient backend error).
#[tokio::test]
async fn reconcile_tasks_fails_closed_when_a_resource_get_fails() {
    let base = spawn_caldav_report_then_get_500().await;
    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .expect("in-memory storage");
    storage.init_schema().await.expect("schema init");
    let cfg = crate::config::Config {
        caldav_base: base,
        hmac_secret: secrecy::SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = Arc::new(crate::models::AppState::new(cfg, Arc::new(storage)));
    state
        .storage
        .upsert_task(
            "u@example.com",
            "task-x",
            &crate::storage::TaskFields {
                subject: Some("Original"),
                caldav_href: Some("/cal/u@example.com/Tasks/x.ics"),
                etag: Some("old-etag"),
                uid: Some("x"),
                ..Default::default()
            },
        )
        .await
        .expect("seed");

    let result = crate::tasks::reconcile_tasks(&state, "u@example.com", "pw").await;
    assert!(
        result.is_err(),
        "a resource GET 500 must fail the reconcile, not acknowledge a partial one"
    );
    let rows = state
        .storage
        .get_all_tasks_for_owner("u@example.com")
        .await
        .expect("rows");
    assert_eq!(rows.len(), 1, "a failed GET must not delete the row");
    assert_eq!(rows[0].server_id, "task-x");
}

/// The receipt bound must equal the bytes the WORST-CASE renderer emits: an
/// `Add`'s minted id and its echoed ClientId, plus a one-character Status. A
/// bound smaller than a real receipt lets the handler commit a mutation whose
/// acknowledgement the router then refuses.
#[test]
fn receipt_bound_matches_the_worst_case_rendered_receipts() {
    let mutations = vec![
        TaskMutation {
            kind: MutationKind::Add,
            client_id: Some("c&0".to_string()),
            server_id: String::new(),
            fields: Default::default(),
        },
        TaskMutation {
            kind: MutationKind::Change,
            client_id: None,
            server_id: "task-abc".to_string(),
            fields: Default::default(),
        },
        TaskMutation {
            kind: MutationKind::Delete,
            client_id: None,
            server_id: "task-def".to_string(),
            fields: Default::default(),
        },
    ];
    let results = vec![
        MutationResult {
            server_id: format!("task-{}", "0".repeat(32)),
            status: "1",
            kind: MutationKind::Add,
            client_id: Some("c&0".to_string()),
        },
        MutationResult {
            server_id: "task-abc".to_string(),
            status: "1",
            kind: MutationKind::Change,
            client_id: None,
        },
        MutationResult {
            server_id: "task-def".to_string(),
            status: "1",
            kind: MutationKind::Delete,
            client_id: None,
        },
    ];
    assert_eq!(
        task_mutation_receipt_bound(&mutations),
        render_mutation_responses(&results).len()
    );
}

/// An `Add` that FAILS echoes the client-supplied `<ServerId>` (the parser
/// accepts any string), so the bound must charge the LARGER of it and the
/// minted id.
#[test]
fn receipt_bound_charges_the_larger_add_server_id() {
    let client_server_id = "s".repeat(200);
    let mutations = vec![TaskMutation {
        kind: MutationKind::Add,
        client_id: None,
        server_id: client_server_id.clone(),
        fields: Default::default(),
    }];
    let results = vec![MutationResult {
        server_id: client_server_id,
        status: "1",
        kind: MutationKind::Add,
        client_id: None,
    }];
    assert_eq!(
        task_mutation_receipt_bound(&mutations),
        render_mutation_responses(&results).len()
    );
}

/// The renderer text-escapes (`&`/`<`/`>` and CR → `&#13;`) and leaves quotes
/// alone, so the bound must charge a CR as FIVE bytes — a FULL-escape length
/// (`email::xml_escaped_len`) counts it as one and would undercount.
#[test]
fn receipt_bound_is_exact_for_a_text_escaped_id() {
    let weird = "a\"b'c<d&e\rf".to_string();
    let mutations = vec![TaskMutation {
        kind: MutationKind::Change,
        client_id: None,
        server_id: weird.clone(),
        fields: Default::default(),
    }];
    let results = vec![MutationResult {
        server_id: weird,
        status: "1",
        kind: MutationKind::Change,
        client_id: None,
    }];
    assert_eq!(
        task_mutation_receipt_bound(&mutations),
        render_mutation_responses(&results).len()
    );
}

/// Notes mint `note-<32 hex>` ids, so their bound must use that prefix.
#[test]
fn note_receipt_bound_uses_the_note_id_prefix() {
    let mutations = vec![NoteMutation {
        kind: MutationKind::Add,
        client_id: Some("n0".to_string()),
        server_id: String::new(),
        fields: Default::default(),
    }];
    let results = vec![MutationResult {
        server_id: format!("note-{}", "0".repeat(32)),
        status: "1",
        kind: MutationKind::Add,
        client_id: Some("n0".to_string()),
    }];
    assert_eq!(
        note_mutation_receipt_bound(&mutations),
        render_mutation_responses(&results).len()
    );
}
