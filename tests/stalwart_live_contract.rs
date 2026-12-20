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
    let (ics_out, etag) = events.get(&id).expect("event present in the get result");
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
        .set_vacation_response(&account, &same, &user, &pass)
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

/// ROADMAP item 3: a message composed through the MAPI staging model (subject,
/// recipients, HTML body, inline CID image and a regular attachment) is
/// serialised to ONE RFC 5322 document, imported, and read back from Stalwart
/// with every part intact.
#[tokio::test]
async fn composed_draft_mime_roundtrip_via_import() {
    use exchange_gateway::mapi::compose::{ComposeMessage, RECIPIENT_CC, RECIPIENT_TO};

    let Some((client, user, pass)) = live() else {
        return skip("composed_draft_mime_roundtrip_via_import");
    };
    let account = client.get_account_id(&user, &pass).await.expect("account");
    let drafts = client
        .get_mailbox_ids_for_role(&account, "drafts", &user, &pass)
        .await
        .expect("Mailbox/query drafts");
    let Some(drafts_id) = drafts.into_iter().next() else {
        eprintln!("SKIP composed_draft_mime_roundtrip_via_import: no Drafts mailbox");
        return;
    };

    let subject = format!("gateway-compose-{}", std::process::id());
    let mut compose = ComposeMessage::new();
    compose.subject = subject.clone();
    assert!(compose.upsert_recipient(0, RECIPIENT_TO, "Recipient".into(), user.clone()));
    assert!(compose.upsert_recipient(1, RECIPIENT_CC, String::new(), user.clone()));
    compose.set_body(
        false,
        b"plain body from the gateway compose path".to_vec(),
        exchange_gateway::mapi::data::PropertyType::PTYP_STRING,
    );
    compose.set_body(
        true,
        b"<p>html body with <img src=\"cid:inline-1\"></p>".to_vec(),
        exchange_gateway::mapi::data::PropertyType::PTYP_BINARY,
    );
    let inline = compose.add_attachment().expect("inline slot");
    if let Some(att) = compose.attachment_mut(inline) {
        att.name = "inline.png".into();
        att.content_type = "image/png".into();
        att.content_id = Some("inline-1".into());
        att.disposition = Some("inline".into());
        att.data = Some(std::sync::Arc::new(vec![0x89, b'P', b'N', b'G']));
    }
    let regular = compose.add_attachment().expect("attachment slot");
    if let Some(att) = compose.attachment_mut(regular) {
        att.name = "report.txt".into();
        att.content_type = "text/plain".into();
        att.data = Some(std::sync::Arc::new(b"attachment payload".to_vec()));
    }
    let message_id = format!("<compose-{}@localhost>", std::process::id());
    let mime = compose
        .build_mime(&user, &message_id)
        .expect("the composed message serialises");

    let blob = client
        .upload_blob(&account, &mime, None, &user, &pass)
        .await
        .expect("Blob/upload of the composed message");
    let email_id = client
        .import_email_checked(
            &account,
            &blob,
            &[drafts_id],
            &["$draft"],
            None,
            &user,
            &pass,
        )
        .await
        .expect("Email/import of the composed message");

    let stored = client
        .get_email(&account, &email_id, &user, &pass, true)
        .await
        .expect("Email/get of the imported draft")
        .expect("the imported draft exists");
    assert_eq!(stored.subject.as_deref(), Some(subject.as_str()));
    let to = stored.to.as_deref().unwrap_or_default();
    assert!(
        to.iter().any(|a| a.email.as_deref() == Some(user.as_str())),
        "the To recipient must survive the import: {to:?}"
    );
    let cc = stored.cc.as_deref().unwrap_or_default();
    assert!(
        cc.iter().any(|a| a.email.as_deref() == Some(user.as_str())),
        "the Cc recipient must survive the import: {cc:?}"
    );
    let attachments = stored.attachments.clone().unwrap_or_default();
    assert_eq!(
        attachments.len(),
        2,
        "both parts must be present: {attachments:?}"
    );
    assert!(
        attachments
            .iter()
            .any(|a| a.name.as_deref() == Some("report.txt")),
        "the regular attachment must keep its name: {attachments:?}"
    );
    assert!(
        attachments
            .iter()
            .any(|a| a.cid.as_deref() == Some("inline-1")),
        "the inline part must keep its Content-ID: {attachments:?}"
    );
    let html = stored
        .body_values
        .as_ref()
        .map(|values| values.values().any(|v| v.value.contains("cid:inline-1")))
        .unwrap_or(false);
    assert!(html, "the HTML body must survive: {:?}", stored.body_values);

    client
        .destroy_emails(&account, &[email_id], &user, &pass)
        .await
        .expect("destroy the composed draft");
}

/// ROADMAP item 18 (B2): an OVER-CEILING live response is a typed
/// `ApiResponseTooLarge`, never an empty result.
///
/// A real `Mailbox/query`+`Mailbox/get` body against Stalwart is far larger
/// than a 1 KiB ceiling, so a client capped at 1 KiB must fail with the typed
/// error rather than decode a truncated body or answer "no mailboxes" (which
/// the EAS FolderSync path would render as an empty hierarchy).
#[tokio::test]
async fn oversized_live_response_is_a_typed_error_not_an_empty_result() {
    let Some((client, user, pass)) = live() else {
        return skip("oversized_live_response_is_a_typed_error_not_an_empty_result");
    };
    // WARM the session cache at the NORMAL ceiling first: otherwise the 1 KiB
    // cap could be refusing the `/session` document itself and the test would
    // never exercise the oversized `Mailbox/query`+`Mailbox/get` body it claims
    // to pin. The cache is shared across the `with_max_response_bytes` move.
    client
        .get_account_id(&user, &pass)
        .await
        .expect("warm the session cache at the default ceiling");
    assert!(
        client.session_cache_entries() >= 1,
        "the session must be cached before the ceiling is lowered"
    );
    let capped = client.with_max_response_bytes(1024);
    let err = capped
        .query_mailboxes(&user, &pass)
        .await
        .expect_err("a live body past a 1 KiB ceiling must be refused");
    assert!(
        err.downcast_ref::<exchange_gateway::jmap::ApiResponseTooLarge>()
            .is_some(),
        "expected the typed oversized-response error, got: {err}"
    );
}

/// ROADMAP item 18 (B2): a live `Email/get` for an id Stalwart does not have
/// answers an explicit `notFound` (typed `Ok(None)`), NOT an unaccounted row.
/// The two must stay distinguishable: `Ok(None)` lets a caller report "gone",
/// while an unaccounted id is a retryable server error.
#[tokio::test]
async fn unknown_email_id_is_an_explicit_not_found() {
    let Some((client, user, pass)) = live() else {
        return skip("unknown_email_id_is_an_explicit_not_found");
    };
    let account = client.get_account_id(&user, &pass).await.expect("account");
    let result = client
        .get_email_strict(
            &account,
            "definitely-not-an-id-0123456789",
            &user,
            &pass,
            false,
        )
        .await
        .expect("an explicit notFound is not an error");
    assert!(
        result.is_none(),
        "an unknown id must decode as Ok(None), not a phantom row"
    );
}

/// ROADMAP item 18 (B1): the identity cache is bounded and expiring against a
/// LIVE backend too — repeated resolution for one account reuses the entry and
/// the cache count stays at one rather than growing per call.
#[tokio::test]
async fn identity_cache_is_reused_and_bounded_live() {
    let Some((client, user, pass)) = live() else {
        return skip("identity_cache_is_reused_and_bounded_live");
    };
    let account = client.get_account_id(&user, &pass).await.expect("account");
    for _ in 0..5 {
        client
            .get_identities(&account, &user, &pass)
            .await
            .expect("Identity/get");
    }
    assert_eq!(
        client.identity_cache_entries(),
        1,
        "one account must occupy exactly one identity cache entry"
    );
}

/// B15 live smoke for the open EAS/EWS features against the real backend:
/// folder management (`Mailbox/set` create/rename/destroy), the Find backend
/// (`Email/query` filtered by mailbox + subject), and the ExportItems backend
/// (raw RFC 5322 MIME via `Email/get` + blob download). ValidateCert has no
/// backend dependency (it validates a supplied X.509 chain locally), so it is
/// covered by the `eas_cert` unit suite rather than a live probe.
#[tokio::test]
async fn find_export_and_folder_management_backend_roundtrip() {
    use exchange_gateway::jmap::{MailboxDestroyOutcome, QueryEmailsParams};

    let Some((client, user, pass)) = live() else {
        return skip("find_export_and_folder_management_backend_roundtrip");
    };
    let session = client.get_session(&user, &pass).await.expect("session");
    let account = session
        .primary_accounts
        .get("urn:ietf:params:jmap:mail")
        .expect("primary mail account")
        .clone();

    let unique = format!("gw-live-{}", uuid::Uuid::new_v4().simple());
    let mime = format!(
        "Subject: {unique}\r\nFrom: {user}\r\nTo: {user}\r\nMessage-ID: <{unique}@example.com>\r\n\r\nBody {unique}\r\n"
    );
    let blob = client
        .upload_blob_bytes(
            &account,
            bytes::Bytes::from(mime.into_bytes()),
            &user,
            &pass,
        )
        .await
        .expect("blob upload");
    let mailbox = client
        .create_mailbox(&account, &unique, None, &user, &pass)
        .await
        .expect("mailbox create");
    let email_id = client
        .import_email_full(
            &account,
            &blob,
            std::slice::from_ref(&mailbox),
            &["$seen"],
            None,
            &user,
            &pass,
        )
        .await
        .expect("email import");

    // Stalwart indexes `subject` matches asynchronously (the `inMailbox`
    // filter is synchronous; the full-text `subject` filter is not). Poll the
    // query for a short bounded window so a message imported a moment ago is
    // not reported missing by a race in the backend's indexer.
    let mut query = None;
    for _ in 0..50 {
        let q = client
            .query_emails(QueryEmailsParams {
                account_id: &account,
                filter: Some(json!({"inMailbox": mailbox, "subject": unique})),
                sort: None,
                position: 0,
                limit: 10,
                anchor: None,
                anchor_offset: 0,
                username: &user,
                password: &pass,
            })
            .await
            .expect("Find backend query");
        let found = q
            .emails
            .iter()
            .any(|e| e.id.as_deref() == Some(email_id.as_str()));
        query = Some(q);
        if found {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let query = query.expect("the Find query ran");
    let email = client
        .get_email(&account, &email_id, &user, &pass, false)
        .await
        .expect("Email/get")
        .expect("imported email");
    let exported = match email.blob_id.as_deref() {
        Some(blob_id) => client
            .download_blob(&account, blob_id, &user, &pass)
            .await
            .expect("ExportItems backend blob download"),
        None => Vec::new(),
    };
    let renamed = client
        .update_mailbox(
            &account,
            &mailbox,
            Some(&format!("{unique}-renamed")),
            None,
            &user,
            &pass,
        )
        .await
        .expect("mailbox rename");
    let destroyed = client
        .destroy_mailbox(&account, &mailbox, true, &user, &pass)
        .await
        .expect("mailbox destroy");

    assert!(
        query
            .emails
            .iter()
            .any(|e| e.id.as_deref() == Some(email_id.as_str())),
        "the imported message must be found by mailbox + subject (want {email_id}, total {}, ids {:?})",
        query.total,
        query
            .emails
            .iter()
            .map(|e| e.id.clone())
            .collect::<Vec<_>>()
    );
    assert!(
        String::from_utf8_lossy(&exported).contains(&unique),
        "the exported blob must carry the raw message"
    );
    assert!(renamed, "the folder rename must be applied");
    assert!(
        matches!(
            destroyed,
            MailboxDestroyOutcome::Destroyed | MailboxDestroyOutcome::AlreadyGone
        ),
        "the test folder must be gone after cleanup: {destroyed:?}"
    );
}

/// RFC 8621 §7: `EmailSubmission/set` accepts a stored draft and moves it to
/// Sent on success. This is the live half of the gateway send path
/// (`JmapClient::submit_existing_email`); no other live test exercises
/// submission (the compose test only imports a draft). Self-send keeps it to
/// one account: the envelope From/To are the account's own identity.
#[tokio::test]
async fn email_submission_roundtrip() {
    let Some((client, user, pass)) = live() else {
        return skip("email_submission_roundtrip");
    };
    let account = client.get_account_id(&user, &pass).await.expect("account");
    let drafts = client
        .get_mailbox_ids_for_role(&account, "drafts", &user, &pass)
        .await
        .expect("Mailbox/query drafts");
    let Some(drafts_id) = drafts.into_iter().next() else {
        eprintln!("SKIP email_submission_roundtrip: no Drafts mailbox");
        return;
    };
    let subject = format!("gateway-submission-{}", std::process::id());
    let mime = format!(
        "From: {user}\r\nTo: {user}\r\nSubject: {subject}\r\n\
         Date: Thu, 01 Jan 2026 00:00:00 +0000\r\nMessage-ID: <submission-{}@localhost>\r\n\
         MIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nsubmission body\r\n",
        std::process::id()
    );
    let blob = client
        .upload_blob(&account, mime.as_bytes(), None, &user, &pass)
        .await
        .expect("Blob/upload");
    let email_id = client
        .import_email_checked(
            &account,
            &blob,
            &[drafts_id],
            &["$draft"],
            None,
            &user,
            &pass,
        )
        .await
        .expect("Email/import of the draft to submit");

    // A missing identityId makes EVERY submission fail (RFC 8621 §7.5), so a
    // confirmed submission here proves the identity + envelope path resolves.
    client
        .submit_existing_email(
            &account,
            &email_id,
            &user,
            std::slice::from_ref(&user),
            &user,
            &pass,
        )
        .await
        .expect("EmailSubmission/set must accept the draft (submission row)");

    // Best-effort cleanup: a successful submission moved the draft to Sent
    // (same email id). The delivery copy in the recipient Inbox is left to the
    // throwaway instance.
    let _ = client
        .destroy_emails(&account, &[email_id], &user, &pass)
        .await;
}

/// RFC 8620 §5.5 / RFC 8621 §4.4: a mailbox holding MORE than the
/// `maxObjectsInGet` cap (500) must page correctly — `Email/query` returns 500
/// ids plus an authoritative `total`, and an `anchor`-based continuation
/// returns the remainder with no duplicate or skipped id. Pins the gateway's
/// >500-object paging against the real backend (the A2 ">500 objects" row).
#[tokio::test]
async fn email_query_pages_past_five_hundred_objects() {
    use exchange_gateway::jmap::QueryEmailsParams;
    let Some((client, user, pass)) = live() else {
        return skip("email_query_pages_past_five_hundred_objects");
    };
    let account = client.get_account_id(&user, &pass).await.expect("account");
    let folder = client
        .create_mailbox(
            &account,
            &format!("gateway-500-{}", std::process::id()),
            None,
            &user,
            &pass,
        )
        .await
        .expect("create the >500 test mailbox");

    const TOTAL: usize = 501;
    const CHUNK: usize = 100;
    let mime = format!(
        "From: {user}\r\nTo: {user}\r\nSubject: gateway-500\r\n\
         Date: Thu, 01 Jan 2026 00:00:00 +0000\r\nMessage-ID: <gateway-500-{}@localhost>\r\n\
         MIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nbody\r\n",
        std::process::id()
    );
    let blob = client
        .upload_blob(&account, mime.as_bytes(), None, &user, &pass)
        .await
        .expect("Blob/upload");
    let api_url = client
        .get_session(&user, &pass)
        .await
        .expect("session")
        .api_url
        .clone();

    // Import TOTAL copies of one blob in chunks, each with a DISTINCT
    // `receivedAt` so the `receivedAt desc` sort is deterministic and the
    // anchor paging below is stable.
    let mut imported = 0usize;
    let mut start = 0usize;
    let mut mailbox_ids = serde_json::Map::new();
    mailbox_ids.insert(folder.clone(), json!(true));
    let mailbox_ids = serde_json::Value::Object(mailbox_ids);
    while start < TOTAL {
        let end = (start + CHUNK).min(TOTAL);
        let mut emails = serde_json::Map::new();
        for i in start..end {
            emails.insert(
                format!("e{i}"),
                json!({
                    "blobId": blob,
                    "mailboxIds": mailbox_ids.clone(),
                    "keywords": {},
                    "receivedAt": format!("2026-01-01T00:{:02}:{:02}Z", i / 60, i % 60),
                }),
            );
        }
        let calls = vec![(
            "Email/import",
            json!({ "accountId": account, "emails": serde_json::Value::Object(emails) }),
            "i0",
        )];
        let resp = client
            .api_call(
                &api_url,
                &["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
                calls,
                &user,
                &pass,
            )
            .await
            .expect("Email/import batch");
        let entry = resp
            .method_responses
            .iter()
            .find(|(m, _, _)| m.as_str() == "Email/import")
            .map(|(_, d, _)| d)
            .expect("Email/import response entry");
        assert!(
            entry
                .get("notCreated")
                .is_none_or(|v| v.is_null() || v.as_object().is_some_and(|o| o.is_empty())),
            "no import in the batch may fail: {entry}"
        );
        let created = entry
            .get("created")
            .and_then(|v| v.as_object())
            .map(|o| o.len())
            .unwrap_or(0);
        assert_eq!(created, end - start, "every import in the chunk is created");
        imported += created;
        start = end;
    }
    assert_eq!(imported, TOTAL, "all 501 objects were imported");

    let (first, total, _) = client
        .query_email_ids_total(QueryEmailsParams {
            account_id: &account,
            filter: Some(json!({ "inMailbox": folder })),
            sort: None,
            position: 0,
            limit: 500,
            anchor: None,
            anchor_offset: 0,
            username: &user,
            password: &pass,
        })
        .await
        .expect("Email/query page 1");
    assert_eq!(
        total, TOTAL as u64,
        "calculateTotal reports all 501 objects"
    );
    assert_eq!(first.len(), 500, "the first page is capped at 500");

    let anchor = first.last().cloned().expect("first page is non-empty");
    let (second, total2, _) = client
        .query_email_ids_total(QueryEmailsParams {
            account_id: &account,
            filter: Some(json!({ "inMailbox": folder })),
            sort: None,
            position: 0,
            limit: 500,
            anchor: Some(anchor.as_str()),
            anchor_offset: 1,
            username: &user,
            password: &pass,
        })
        .await
        .expect("Email/query page 2");
    assert_eq!(total2, TOTAL as u64);
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    assert_eq!(first.len(), 500, "the first page carries 500 ids");
    for id in first {
        assert!(
            seen.insert(id),
            "the first page must not repeat an id (a short page would)"
        );
    }
    assert_eq!(seen.len(), 500, "the first page holds 500 DISTINCT ids");
    for id in second {
        assert!(
            seen.insert(id),
            "paging delivered a DUPLICATE id (anchorOffset 0 instead of 1?)"
        );
    }
    assert_eq!(
        seen.len(),
        TOTAL,
        "paging covers every one of the 501 objects exactly once"
    );

    client
        .destroy_mailbox(&account, &folder, true, &user, &pass)
        .await
        .expect("destroy the >500 test mailbox");
}
