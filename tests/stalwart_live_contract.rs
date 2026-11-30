//! Live contract suite against a running **Stalwart v1.1.0** backend
//! (AUDIT.md §7).
//!
//! Gated on the same triple the deploy test uses:
//!
//! ```sh
//! STALWART_JMAP_URL=https://mail.example.com \
//! STALWART_JMAP_USER=user@example.com \
//! STALWART_JMAP_PASS=… \
//!   cargo test --test stalwart_live_contract -- --nocapture
//! ```
//!
//! Without those variables every test prints `SKIP` and passes, so `cargo test`
//! never needs a backend. The stub-driven half of the same contract lives in
//! `tests/stalwart_v1_1_contract.rs`.

use exchange_gateway::jmap::{JmapClient, VacationResponse};
use secrecy::SecretString;
use serde_json::json;

fn live() -> Option<(JmapClient, String, SecretString)> {
    let url = std::env::var("STALWART_JMAP_URL").ok()?;
    let user = std::env::var("STALWART_JMAP_USER").ok()?;
    let pass = std::env::var("STALWART_JMAP_PASS").ok()?;
    if url.trim().is_empty() || user.trim().is_empty() || pass.is_empty() {
        return None;
    }
    let client = JmapClient::new(&url).expect("valid JMAP base URL");
    Some((client, user, SecretString::from(pass)))
}

fn skip(test: &str) {
    eprintln!("SKIP {test}: STALWART_JMAP_URL/STALWART_JMAP_USER/STALWART_JMAP_PASS not set");
}

/// §7.1: the session advertises the capabilities and limits the gateway
/// depends on, and every advertised limit is non-zero.
#[tokio::test]
async fn session_capabilities_and_limits() {
    let Some((client, user, pass)) = live() else {
        return skip("session_capabilities_and_limits");
    };
    let session = client
        .get_session(&user, &pass)
        .await
        .expect("JMAP session");
    for cap in [
        "urn:ietf:params:jmap:core",
        "urn:ietf:params:jmap:mail",
        "urn:ietf:params:jmap:submission",
    ] {
        assert!(
            session.capabilities.contains_key(cap),
            "Stalwart v1.1.0 must advertise {cap}: {:?}",
            session.capabilities
        );
    }
    let limits = client.session_limits(&user, &pass).await.expect("limits");
    assert!(
        limits.max_size_upload > 0,
        "maxSizeUpload must be advertised"
    );
    assert!(
        limits.max_size_request > 0,
        "maxSizeRequest must be advertised"
    );
    assert!(limits.max_objects_in_get > 0);
    eprintln!(
        "limits: upload={} request={} get={}",
        limits.max_size_upload, limits.max_size_request, limits.max_objects_in_get
    );
}

/// §7.1: `Identity/get` returns at least the user's own identity and a From
/// outside the identity set is refused with the typed error (never a silent
/// SMTP fallback).
#[tokio::test]
async fn identities_resolve_and_reject_unknown_from() {
    let Some((client, user, pass)) = live() else {
        return skip("identities_resolve_and_reject_unknown_from");
    };
    let account = client.get_account_id(&user, &pass).await.expect("account");
    let identities = client
        .get_identities(&account, &user, &pass)
        .await
        .expect("Identity/get");
    assert!(
        !identities.is_empty(),
        "Stalwart v1.1.0 exposes at least one identity per account"
    );
    let identity = client
        .resolve_identity(&account, &user, &user, &pass)
        .await
        .expect("resolve the user's own identity");
    assert!(
        identity
            .email
            .as_deref()
            .is_some_and(|e| e.eq_ignore_ascii_case(&user)),
        "resolved identity must match the authenticated address: {identity:?}"
    );
    let bogus = client
        .resolve_identity(&account, "nobody@invalid.example", &user, &pass)
        .await;
    assert!(
        bogus.is_err(),
        "a From outside the identity set must be refused, got {bogus:?}"
    );
}

/// §7.1: `Blob/upload` + `Email/import` round-trip into Drafts, and the
/// imported message can be destroyed again.
#[tokio::test]
async fn blob_upload_and_email_import_roundtrip() {
    let Some((client, user, pass)) = live() else {
        return skip("blob_upload_and_email_import_roundtrip");
    };
    let account = client.get_account_id(&user, &pass).await.expect("account");
    let drafts = client
        .get_mailbox_ids_for_role(&account, "drafts", &user, &pass)
        .await
        .expect("Mailbox/query drafts");
    let Some(drafts_id) = drafts.into_iter().next() else {
        eprintln!("SKIP blob_upload_and_email_import_roundtrip: no Drafts mailbox");
        return;
    };
    let mime = format!(
        "From: {user}\r\nTo: {user}\r\nSubject: gateway-contract-{}\r\n\
         Date: Thu, 01 Jan 2026 00:00:00 +0000\r\nMessage-ID: <contract-{}@localhost>\r\n\
         MIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\n\r\ncontract body\r\n",
        std::process::id(),
        std::process::id()
    );
    let blob = client
        .upload_blob(&account, mime.as_bytes(), None, &user, &pass)
        .await
        .expect("Blob/upload");
    assert!(
        !blob.contains('{'),
        "the blob id must be the server's opaque id, not the raw JSON body: {blob}"
    );
    let email_id = client
        .import_email(&account, &blob, &[drafts_id], &user, &pass)
        .await
        .expect("Email/import");
    assert!(!email_id.is_empty());
    client
        .destroy_emails(&account, &[email_id], &user, &pass)
        .await
        .expect("destroy the imported draft");
}

/// §7.1: `Mailbox/get` exposes the standard roles the EAS/EWS folder map needs.
#[tokio::test]
async fn mailbox_roles_are_present() {
    let Some((client, user, pass)) = live() else {
        return skip("mailbox_roles_are_present");
    };
    let account = client.get_account_id(&user, &pass).await.expect("account");
    for role in ["inbox", "drafts", "sent", "trash"] {
        let ids = client
            .get_mailbox_ids_for_role(&account, role, &user, &pass)
            .await
            .unwrap_or_else(|e| panic!("Mailbox/query {role} failed: {e}"));
        assert!(
            !ids.is_empty(),
            "Stalwart v1.1.0 provisions the `{role}` role"
        );
    }
}

/// §7.1: `CalendarEvent/query|get` works, `@etag` is ABSENT, and a create →
/// read → destroy cycle round-trips through JSCalendar.
#[tokio::test]
async fn calendar_event_contract_and_etag_absence() {
    let Some((client, user, pass)) = live() else {
        return skip("calendar_event_contract_and_etag_absence");
    };
    if !client.supports_calendar(&user, &pass).await {
        eprintln!("SKIP calendar_event_contract_and_etag_absence: no JMAP calendars");
        return;
    }
    let account = client
        .get_calendar_account_id(&user, &pass)
        .await
        .expect("calendar account");
    let calendars = client
        .query_calendars(&user, &pass)
        .await
        .expect("Calendar/query");
    let Some(calendar_id) = calendars
        .calendars
        .iter()
        .find(|c| c.is_subscribed == Some(true))
        .or_else(|| calendars.calendars.first())
        .and_then(|c| c.id.clone())
    else {
        eprintln!("SKIP calendar_event_contract_and_etag_absence: no calendar");
        return;
    };

    let uid = format!("gateway-contract-{}@localhost", std::process::id());
    let ics = format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//gateway//contract//EN\r\n\
         BEGIN:VEVENT\r\nUID:{uid}\r\nDTSTAMP:20260101T000000Z\r\n\
         DTSTART:20260102T100000Z\r\nDTEND:20260102T110000Z\r\n\
         SUMMARY:gateway contract\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
    );
    let (id, _etag, _state) = client
        .set_calendar_event(exchange_gateway::jmap::SetCalendarEventParams {
            account_id: &account,
            calendar_id: Some(&calendar_id),
            event_id: None,
            ics: &ics,
            username: &user,
            password: &pass,
        })
        .await
        .expect("CalendarEvent/set create");

    let events = client
        .get_calendar_events(&account, std::slice::from_ref(&id), None, &user, &pass)
        .await
        .expect("CalendarEvent/get");
    assert_eq!(events.len(), 1, "the created event must be readable");
    let (etag, ics_out) = events.get(&id).expect("event present in the get result");
    assert!(!etag.is_empty(), "the get result carries an ETag");
    assert!(
        ics_out.contains(&uid),
        "the rendered iCalendar carries the UID: {ics_out}"
    );

    // `@etag` is not a supported property on Stalwart v1.1.0 (AUDIT.md §7).
    let api_url = client
        .get_session(&user, &pass)
        .await
        .expect("session")
        .api_url
        .clone();
    let raw = client
        .api_call(
            &api_url,
            &[
                "urn:ietf:params:jmap:core",
                "urn:ietf:params:jmap:calendars",
            ],
            vec![(
                "CalendarEvent/get",
                json!({"accountId": account, "ids": [id.clone()], "properties": ["@etag"]}),
                "c0",
            )],
            &user,
            &pass,
        )
        .await
        .expect("CalendarEvent/get @etag");
    let (_m, value, _cid) = raw.method_responses.first().expect("method response");
    let etag = value
        .get("list")
        .and_then(|l| l.as_array())
        .and_then(|l| l.first())
        .and_then(|e| e.get("@etag"));
    assert!(
        etag.is_none_or(|v| v.is_null()),
        "Stalwart v1.1.0 must not expose @etag: {etag:?}"
    );

    client
        .destroy_calendar_events(&account, &[id], &user, &pass)
        .await
        .expect("CalendarEvent/set destroy");
}

/// §7.1: `SieveScript/get|set` round-trips the active script through a blob.
#[tokio::test]
async fn sieve_script_roundtrip() {
    let Some((client, user, pass)) = live() else {
        return skip("sieve_script_roundtrip");
    };
    let Some(current) = client
        .get_sieve_script(&user, &pass)
        .await
        .expect("SieveScript/get")
    else {
        eprintln!("SKIP sieve_script_roundtrip: no active Sieve script");
        return;
    };
    client
        .set_sieve_script(&current, &user, &pass)
        .await
        .expect("SieveScript/set round-trip");
    let after = client
        .get_sieve_script(&user, &pass)
        .await
        .expect("SieveScript/get after set");
    assert_eq!(
        after.as_deref(),
        Some(current.as_str()),
        "the script content must survive the blob round-trip"
    );
}

/// §7.1: the `VacationResponse` singleton reads and writes by id.
#[tokio::test]
async fn vacation_response_roundtrip() {
    let Some((client, user, pass)) = live() else {
        return skip("vacation_response_roundtrip");
    };
    let account = client.get_account_id(&user, &pass).await.expect("account");
    let before = client
        .get_vacation_response(&account, &user, &pass)
        .await
        .expect("VacationResponse/get");
    let same = VacationResponse {
        is_enabled: before.is_enabled,
        from_date: before.from_date.clone(),
        to_date: before.to_date.clone(),
        subject: before.subject.clone(),
        text_body: before.text_body.clone(),
        html_body: before.html_body.clone(),
    };
    client
        .set_vacation_response(&account, &same, true, &user, &pass)
        .await
        .expect("VacationResponse/set");
    let after = client
        .get_vacation_response(&account, &user, &pass)
        .await
        .expect("VacationResponse/get");
    assert_eq!(
        after.is_enabled, before.is_enabled,
        "an identical patch must not change the singleton"
    );
}

/// §7.1: `Email/queryChanges` answers added/removed/newState and stays usable
/// as the EAS/EWS membership feed.
#[tokio::test]
async fn email_query_changes_semantics() {
    let Some((client, user, pass)) = live() else {
        return skip("email_query_changes_semantics");
    };
    let account = client.get_account_id(&user, &pass).await.expect("account");
    let state = client
        .get_email_state(&account, &user, &pass)
        .await
        .expect("Email/get state");
    let inbox = client
        .get_mailbox_ids_for_role(&account, "inbox", &user, &pass)
        .await
        .expect("Mailbox/query inbox")
        .into_iter()
        .next()
        .expect("inbox id");
    let changed = client
        .query_email_changes(&account, &inbox, &state, &user, &pass, None)
        .await
        .expect("Email/queryChanges");
    assert!(
        changed
            .created
            .iter()
            .chain(changed.updated.iter())
            .all(|id| !id.is_empty()),
        "change ids must be non-empty"
    );
    assert!(!changed.new_state.is_empty(), "newState must be returned");
}

/// §7.1: `ContactCard/get` is served for accounts with the contacts
/// capability (contacts are JMAP-first here).
#[tokio::test]
async fn contact_cards_are_readable_when_advertised() {
    let Some((client, user, pass)) = live() else {
        return skip("contact_cards_are_readable_when_advertised");
    };
    if !client.supports_contacts(&user, &pass).await {
        eprintln!("SKIP contact_cards_are_readable_when_advertised: no JMAP contacts");
        return;
    }
    let _account = client
        .get_contacts_account_id(&user, &pass)
        .await
        .expect("contacts account");
    let book = client
        .get_default_address_book_id(&user, &pass)
        .await
        .expect("AddressBook/get");
    assert!(
        !book.is_empty(),
        "a default address book must exist when contacts are advertised"
    );
    let (cards, _state) = client
        .list_contact_cards(&user, &pass)
        .await
        .expect("ContactCard/get");
    eprintln!("contacts: {} cards in the default book", cards.len());
}
