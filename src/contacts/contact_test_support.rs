use super::{
    ContactsBackend, HashSet, K_FILEAS, K_NAME, contact_change_key, contact_hash,
    contact_server_id, create_contact_jmap, create_contact_jmap_idempotent, delete_contact_jmap,
    existing_contact_is_jmap, get_contact_vcard_jmap, jmap_contact_etag, jmap_contacts_available,
    jmap_contacts_backend, list_contacts_jmap, rollback_contact_create, select_contact_backend,
    sweep_contact_cleanup, sync_contacts, update_contact_jmap,
};
use base64::Engine;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

pub(crate) type Store = Arc<Mutex<HashMap<String, serde_json::Value>>>;

/// Per-photo ceiling used by the contact listing tests (the production value
/// comes from `Config::max_attachment_bytes`).
const TEST_PHOTO_CAP: usize = 5 * 1024 * 1024;

pub(crate) fn session_json(base: &str) -> serde_json::Value {
    serde_json::json!({
        "apiUrl": format!("{base}/api"),
        "downloadUrl": format!("{base}/download/{{accountId}}/{{blobId}}"),
        "uploadUrl": format!("{base}/upload/{{accountId}}"),
        "eventSourceUrl": format!("{base}/eventsource"),
        "state": "s",
        "username": "u",
        "accounts": {},
        "primaryAccounts": { crate::jmap::JMAP_CONTACTS_CAPABILITY: "acct" },
        // A deliberately tiny `maxObjectsInGet` so every listing test
        // exercises the paged `ContactCard/query` walk.
        "capabilities": {
            "urn:ietf:params:jmap:core": { "maxObjectsInGet": 2 },
            crate::jmap::JMAP_CONTACTS_CAPABILITY: {}
        }
    })
}

async fn session(axum::Extension(base): axum::Extension<String>) -> axum::Json<serde_json::Value> {
    axum::Json(session_json(&base))
}

async fn api(
    axum::extract::State(store): axum::extract::State<Store>,
    axum::Json(req): axum::Json<serde_json::Value>,
) -> axum::Json<serde_json::Value> {
    let calls = req
        .get("methodCalls")
        .and_then(|c| c.as_array())
        .cloned()
        .unwrap_or_default();
    let mut responses = Vec::new();
    for call in calls {
        let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
        let args = call.get(1).cloned().unwrap_or(serde_json::Value::Null);
        let id = call.get(2).and_then(|v| v.as_str()).unwrap_or("x");
        let result = match name {
            // Test hook: a destroy naming a `boom…` card answers a
            // METHOD-LEVEL error (the whole call fails), which is what a
            // per-id server failure looks like on the wire.
            "ContactCard/set"
                if args
                    .get("destroy")
                    .and_then(|d| d.as_array())
                    .is_some_and(|d| {
                        d.iter()
                            .any(|id| id.as_str().is_some_and(|i| i.starts_with("boom")))
                    }) =>
            {
                responses.push(serde_json::json!([
                    "error",
                    serde_json::json!({"type": "serverFail", "description": "boom"}),
                    id
                ]));
                continue;
            }
            // Test hook: a stored `boomquery` card makes the LISTING fail
            // (method-level error), so the EAS Contacts Sync can be driven
            // through its "mutations applied, listing failed" path.
            "ContactCard/query" if store.lock().unwrap().contains_key("boomquery") => {
                responses.push(serde_json::json!([
                    "error",
                    serde_json::json!({"type": "serverFail", "description": "query boom"}),
                    id
                ]));
                continue;
            }
            "ContactCard/get" => stub_contact_card_get(&store, &args),
            "AddressBook/get" => serde_json::json!({
                "accountId": "acct",
                "state": "s",
                "list": [ { "id": "book1", "isDefault": true } ],
                "notFound": []
            }),
            "ContactCard/query" => stub_contact_card_query(&store, &args),
            "ContactCard/set" => stub_contact_card_set(&store, &args),
            _ => serde_json::json!({}),
        };
        responses.push(serde_json::json!([name, result, id]));
    }
    axum::Json(serde_json::json!({ "methodResponses": responses, "sessionState": "s" }))
}

/// All stored cards, sorted by id so responses are deterministic.
fn stub_sorted_cards(store: &Store) -> Vec<serde_json::Value> {
    let store = store.lock().unwrap();
    let mut v: Vec<_> = store.values().cloned().collect();
    v.sort_by_key(|c| {
        c.get("id")
            .and_then(|i| i.as_str())
            .unwrap_or("")
            .to_string()
    });
    v
}

fn stub_contact_card_query(store: &Store, args: &serde_json::Value) -> serde_json::Value {
    let list = stub_sorted_cards(store);
    let total = list.len();
    let position = args.get("position").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
    let limit = args
        .get("limit")
        .and_then(|v| v.as_u64())
        .map(|v| v as usize)
        .unwrap_or(total);
    let ids: Vec<serde_json::Value> = list
        .iter()
        .skip(position)
        .take(limit)
        .filter_map(|c| c.get("id").cloned())
        .collect();
    serde_json::json!({
        "accountId": "acct",
        "queryState": "q",
        "canCalculateChanges": false,
        "position": position,
        "ids": ids,
        "total": total
    })
}

fn stub_contact_card_get(store: &Store, args: &serde_json::Value) -> serde_json::Value {
    let list = stub_sorted_cards(store);
    match args.get("ids").and_then(|v| v.as_array()) {
        Some(ids) => {
            let mut found = Vec::new();
            let mut not_found = Vec::new();
            for want in ids.iter().filter_map(|v| v.as_str()) {
                match list
                    .iter()
                    .find(|c| c.get("id").and_then(|i| i.as_str()) == Some(want))
                {
                    Some(c) => found.push(c.clone()),
                    None => not_found.push(serde_json::Value::String(want.to_string())),
                }
            }
            serde_json::json!({ "accountId": "acct", "state": "s", "list": found, "notFound": not_found })
        }
        None => serde_json::json!({ "accountId": "acct", "state": "s", "list": list }),
    }
}

fn stub_contact_card_set(store: &Store, args: &serde_json::Value) -> serde_json::Value {
    if let Some(create) = args.get("create").and_then(|c| c.as_object()) {
        return stub_card_create(store, create);
    }
    if let Some(update) = args.get("update").and_then(|u| u.as_object()) {
        return stub_card_update(store, update);
    }
    if let Some(destroy) = args.get("destroy").and_then(|d| d.as_array()) {
        return stub_card_destroy(store, destroy);
    }
    serde_json::json!({ "accountId": "acct" })
}

fn stub_card_create(
    store: &Store,
    create: &serde_json::Map<String, serde_json::Value>,
) -> serde_json::Value {
    let mut store = store.lock().unwrap();
    let mut created = serde_json::Map::new();
    for (cid, card) in create.clone() {
        let new_id = format!("c{}", store.len() + 1);
        let mut card = card;
        card["id"] = serde_json::Value::String(new_id.clone());
        store.insert(new_id.clone(), card);
        created.insert(
            cid,
            serde_json::json!({ "id": new_id, "@etag": format!("\"{new_id}-etag\"") }),
        );
    }
    serde_json::json!({ "accountId": "acct", "created": created, "updated": {}, "destroyed": [] })
}

fn stub_card_update(
    store: &Store,
    update: &serde_json::Map<String, serde_json::Value>,
) -> serde_json::Value {
    let mut store = store.lock().unwrap();
    let mut updated = serde_json::Map::new();
    for (uid, patch) in update.clone() {
        if let Some(existing) = store.get_mut(&uid) {
            if let Some(obj) = patch.as_object() {
                for (k, v) in obj {
                    if v.is_null() {
                        existing.as_object_mut().map(|m| m.remove(k));
                    } else {
                        existing[k] = v.clone();
                    }
                }
            }
            updated.insert(
                uid.clone(),
                serde_json::json!({ "@etag": format!("\"{uid}-etag2\"") }),
            );
        }
    }
    serde_json::json!({ "accountId": "acct", "updated": updated, "created": {}, "destroyed": [] })
}

fn stub_card_destroy(store: &Store, destroy: &[serde_json::Value]) -> serde_json::Value {
    let mut store = store.lock().unwrap();
    let mut destroyed = Vec::new();
    let mut not_destroyed = serde_json::Map::new();
    for d in destroy {
        if let Some(did) = d.as_str() {
            // RFC 8620 §5.3: destroying an id the server does not hold is a
            // `notFound` SetError, not a `destroyed` entry.
            if store.remove(did).is_some() {
                destroyed.push(serde_json::Value::String(did.to_string()));
            } else {
                not_destroyed.insert(did.to_string(), serde_json::json!({ "type": "notFound" }));
            }
        }
    }
    serde_json::json!({
        "accountId": "acct",
        "destroyed": destroyed,
        "notDestroyed": not_destroyed,
        "created": {},
        "updated": {},
    })
}

/// Spawn a stub JMAP contacts server backed by an in-memory card store and
/// return its base URL plus the shared store handle.
pub(crate) async fn spawn_stub_contacts_server(seed: Vec<serde_json::Value>) -> (String, Store) {
    let mut map = HashMap::new();
    for card in seed {
        if let Some(id) = card.get("id").and_then(|v| v.as_str()) {
            map.insert(id.to_string(), card);
        }
    }
    let store: Store = Arc::new(Mutex::new(map));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
    let app = axum::Router::new()
        .route("/session", axum::routing::get(session))
        .route("/", axum::routing::post(api))
        .with_state(store.clone())
        .layer(axum::Extension(base.clone()));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (base, store)
}

pub(crate) async fn state_for(base: &str) -> Arc<crate::models::AppState> {
    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .expect("in-memory storage");
    storage.init_schema().await.expect("schema init");
    let cfg = crate::config::Config {
        jmap_base: base.to_string(),
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: secrecy::SecretString::from("a".repeat(32)),
        prefer_jmap_contacts: true,
        ..Default::default()
    };
    Arc::new(crate::models::AppState::new(cfg, Arc::new(storage)))
}

pub(crate) fn seed_card() -> serde_json::Value {
    serde_json::json!({
        "id": "c1",
        "uid": "uid-1",
        "name": { "@type": "Name", "full": "Jane Doe", "components": [
            { "kind": "given", "value": "Jane" },
            { "kind": "surname", "value": "Doe" }
        ]},
        "emails": { "e1": { "address": "jane@example.com" } }
    })
}

#[tokio::test]
async fn list_contacts_jmap_returns_jmap_hrefs_and_vcards() {
    let (base, _store) = spawn_stub_contacts_server(vec![seed_card()]).await;
    let state = state_for(&base).await;
    let client = state.jmap_client.as_ref().unwrap();

    assert!(
        jmap_contacts_available(&state, "u", "pw").await,
        "stub advertises the contacts capability"
    );

    let contacts = list_contacts_jmap(client, "u", "pw", TEST_PHOTO_CAP)
        .await
        .expect("list");
    assert_eq!(contacts.len(), 1);
    assert_eq!(contacts[0].href, "jmap://contacts/c1");
    assert!(contacts[0].vcard.contains("Jane Doe"));
    assert!(contacts[0].vcard.contains("jane@example.com"));
}

#[tokio::test]
async fn get_contact_vcard_jmap_roundtrips_and_reports_missing() {
    let (base, _store) = spawn_stub_contacts_server(vec![seed_card()]).await;
    let state = state_for(&base).await;
    let client = state.jmap_client.as_ref().unwrap();

    let v = get_contact_vcard_jmap(client, "u", "pw", "jmap://contacts/c1")
        .await
        .expect("get")
        .expect("present");
    assert!(v.contains("jane@example.com"));

    let missing = get_contact_vcard_jmap(client, "u", "pw", "jmap://contacts/nope")
        .await
        .expect("get missing");
    assert!(missing.is_none());

    assert!(
        get_contact_vcard_jmap(client, "u", "pw", "not-a-jmap-href")
            .await
            .is_err()
    );
}

/// A retried EAS `Add` (same `ClientId`) must ADOPT the card its earlier
/// attempt created instead of minting a duplicate contact; a different
/// ClientId still creates a new card.
#[tokio::test]
async fn retried_add_with_the_same_client_id_adopts_the_created_card() {
    let (base, store) = spawn_stub_contacts_server(Vec::new()).await;
    let state = state_for(&base).await;

    let vcard_in = "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Jane Doe\r\nN:Doe;Jane;;;\r\nEMAIL:jane@example.com\r\nEND:VCARD\r\n";
    let (first_id, _) = create_contact_jmap_idempotent(&state, "u", "pw", vcard_in, Some("7"))
        .await
        .expect("first create");
    assert_eq!(store.lock().unwrap().len(), 1, "one card after the create");

    // The client retries the SAME item (same ClientId): adopt, no duplicate.
    let (retry_id, stored) = create_contact_jmap_idempotent(&state, "u", "pw", vcard_in, Some("7"))
        .await
        .expect("retry adopts");
    assert_eq!(retry_id, first_id, "the retry must reuse the same ServerId");
    assert_eq!(
        store.lock().unwrap().len(),
        1,
        "a retried Add must not create a second contact"
    );
    assert!(stored.contains("jane@example.com"));

    // A DIFFERENT ClientId is a different contact: a new card is created.
    let (other_id, _) = create_contact_jmap_idempotent(&state, "u", "pw", vcard_in, Some("8"))
        .await
        .expect("second contact");
    assert_ne!(other_id, first_id);
    assert_eq!(store.lock().unwrap().len(), 2);
}

/// A ledger row whose card the client later edited into a DIFFERENT
/// contact (a reused ClientId) must not rewrite that unrelated card.
#[tokio::test]
async fn a_reused_client_id_does_not_rewrite_an_unrelated_card() {
    let (base, store) = spawn_stub_contacts_server(Vec::new()).await;
    let state = state_for(&base).await;
    let vcard_in = "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Jane Doe\r\nN:Doe;Jane;;;\r\nEMAIL:jane@example.com\r\nEND:VCARD\r\n";
    let (first_id, _) = create_contact_jmap_idempotent(&state, "u", "pw", vcard_in, Some("7"))
        .await
        .expect("first create");

    // The live card now belongs to somebody else (different UID).
    {
        let mut store = store.lock().unwrap();
        let card = store.values_mut().next().expect("one card");
        card["uid"] = serde_json::json!("somebody-else");
        card["name"] = serde_json::json!({"components": [{"kind": "given", "value": "Bob"}]});
    }
    let (new_id, _) = create_contact_jmap_idempotent(&state, "u", "pw", vcard_in, Some("7"))
        .await
        .expect("a reused ClientId creates a fresh card");
    assert_ne!(new_id, first_id, "the unrelated card must not be adopted");
    let store = store.lock().unwrap();
    assert_eq!(store.len(), 2);
    let untouched = store
        .values()
        .find(|c| c["uid"] == serde_json::json!("somebody-else"))
        .expect("the unrelated card still exists");
    assert_eq!(
        untouched["name"]["components"][0]["value"],
        serde_json::json!("Bob"),
        "the unrelated card's content must be untouched"
    );
}

/// A destroy that errors for ONE card must not stop the sweep: the later
/// records are independent, and breaking out left every one of them queued
/// behind a single bad id forever.
#[tokio::test]
async fn sweep_continues_past_a_per_id_destroy_error() {
    let boom = serde_json::json!({
        "id": "boom1",
        "uid": "uid-boom",
        "name": { "@type": "Name", "full": "Bad Card", "components": [
            { "kind": "given", "value": "Bad" }
        ]}
    });
    let good = serde_json::json!({
        "id": "c2",
        "uid": "uid-good",
        "name": { "@type": "Name", "full": "Good Card", "components": [
            { "kind": "given", "value": "Good" }
        ]}
    });
    let (base, store) = spawn_stub_contacts_server(vec![boom.clone(), good.clone()]).await;
    let state = state_for(&base).await;
    for card in [&boom, &good] {
        let id = card["id"].as_str().unwrap();
        let fp = jmap_contact_etag(card, None).expect("fingerprint");
        state
            .storage
            .enqueue_contact_cleanup("u", id, Some(&fp))
            .await
            .expect("enqueue");
    }

    let secret = secrecy::SecretString::from("pw".to_string());
    sweep_contact_cleanup(&state, "u", &secret).await;

    let remaining: Vec<String> = store.lock().unwrap().keys().cloned().collect();
    assert_eq!(
        remaining,
        vec!["boom1".to_string()],
        "only the failing card survives"
    );
    let pending = state
        .storage
        .pending_contact_cleanup("u", 10)
        .await
        .expect("pending");
    assert_eq!(
        pending.len(),
        1,
        "the failing record stays queued: {pending:?}"
    );
    assert_eq!(pending[0].0, "boom1");
}

/// An ACKNOWLEDGED update whose verification read fails has an UNKNOWN
/// outcome: reporting success would tell the client its edit is saved when
/// the backend may hold something else, and suppress the retry that would
/// fix it. The update must fail retryably.
#[tokio::test]
async fn an_acknowledged_but_unverifiable_update_fails_retryably() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
    // The FIRST read is the pre-update snapshot; every later read fails,
    // so the verification read is what breaks.
    let gets = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let app = axum::Router::new()
        .route("/session", axum::routing::get(session))
        .route(
            "/",
            axum::routing::post(
                |axum::extract::State(gets): axum::extract::State<
                    std::sync::Arc<std::sync::atomic::AtomicUsize>,
                >,
                 axum::Json(req): axum::Json<serde_json::Value>| async move {
                    let mut responses = Vec::new();
                    for call in req
                        .get("methodCalls")
                        .and_then(|c| c.as_array())
                        .cloned()
                        .unwrap_or_default()
                    {
                        let name = call
                            .get(0)
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let id = call
                            .get(2)
                            .and_then(|v| v.as_str())
                            .unwrap_or("x")
                            .to_string();
                        let result = match name.as_str() {
                            "ContactCard/get" => {
                                if gets.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                                    serde_json::json!({
                                        "accountId": "acct",
                                        "state": "s0",
                                        "list": [seed_card()],
                                        "notFound": []
                                    })
                                } else {
                                    // Neither the card nor an explicit
                                    // notFound: the outcome is unknown.
                                    serde_json::json!({ "accountId": "acct" })
                                }
                            }
                            "ContactCard/set" => serde_json::json!({
                                "accountId": "acct",
                                "oldState": "s0",
                                "newState": "s1",
                                "updated": { "c1": null }
                            }),
                            _ => serde_json::json!({}),
                        };
                        responses.push(serde_json::json!([name, result, id]));
                    }
                    axum::Json(
                        serde_json::json!({ "methodResponses": responses, "sessionState": "s" }),
                    )
                },
            ),
        )
        .with_state(gets.clone())
        .layer(axum::Extension(base.clone()));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let state = state_for(&base).await;
    let server_id = contact_server_id("jmap://contacts/c1");
    state
        .storage
        .upsert_contact(
            "u",
            "jmap://contacts/c1",
            &server_id,
            Some("etag0"),
            Some("BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Jane Doe\r\nUID:uid-1\r\nEND:VCARD\r\n"),
        )
        .await
        .expect("seed contact row");

    let vcard_up = "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Jane Roe\r\nN:Roe;Jane;;;\r\nEND:VCARD\r\n";
    let err = update_contact_jmap(&state, "u", "pw", &server_id, vcard_up, &HashSet::new())
        .await
        .expect_err("an unverifiable update must not report success");
    assert!(
        format!("{err:#}").contains("could not be verified"),
        "unexpected error: {err:#}"
    );

    // The mirror keeps the SENT state with an UNKNOWN etag so the next
    // contact sync re-reads the authoritative card and converges.
    let row = state
        .storage
        .get_contact("u", &server_id)
        .await
        .expect("db")
        .expect("row present");
    assert_eq!(row.etag, None, "an unverified write must not claim an etag");
    let vcard = row.vcard.clone().unwrap_or_default();
    assert!(vcard.contains("Jane Roe"), "{vcard}");
}

#[tokio::test]
async fn create_update_delete_contact_jmap_persist_roundtrip() {
    let (base, _store) = spawn_stub_contacts_server(Vec::new()).await;
    let state = state_for(&base).await;

    let vcard_in = "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Jane Doe\r\nN:Doe;Jane;;;\r\nEMAIL:jane@example.com\r\nEND:VCARD\r\n";
    let (server_id, _stored) = create_contact_jmap(&state, "u", "pw", vcard_in)
        .await
        .expect("create");
    assert!(server_id.starts_with("contact-"));

    let row = state
        .storage
        .get_contact("u", &server_id)
        .await
        .expect("db")
        .expect("row present");
    assert!(row.carddav_href.starts_with("jmap://contacts/"));

    // Update: full replace (empty present set) with a new email.
    let vcard_up = "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Jane Roe\r\nN:Roe;Jane;;;\r\nEMAIL:jane.roe@example.com\r\nEND:VCARD\r\n";
    let (etag, stored) =
        update_contact_jmap(&state, "u", "pw", &server_id, vcard_up, &HashSet::new())
            .await
            .expect("update");
    assert!(etag.is_some());
    assert!(stored.contains("jane.roe@example.com"));

    // Delete removes the row.
    delete_contact_jmap(&state, "u", "pw", &server_id)
        .await
        .expect("delete");
    assert!(
        state
            .storage
            .get_contact("u", &server_id)
            .await
            .expect("db")
            .is_none()
    );
}

#[tokio::test]
async fn update_contact_jmap_merges_partial_change() {
    let (base, _store) = spawn_stub_contacts_server(vec![seed_card()]).await;
    let state = state_for(&base).await;

    // Seed the mapping row pointing at the stub's card c1.
    state
        .storage
        .insert_contact(
            "u",
            "jmap://contacts/c1",
            "contact-x",
            Some("etag"),
            Some("BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Jane Doe\r\nEND:VCARD\r\n"),
        )
        .await
        .expect("insert");

    // Partial Change touching only the name class; the email must survive.
    let vcard_patch = "BEGIN:VCARD\r\nVERSION:3.0\r\nN:Smith;Jane;;;\r\nEND:VCARD\r\n";
    let present: HashSet<String> = [K_NAME.to_string()].into_iter().collect();
    let (_etag, stored) =
        update_contact_jmap(&state, "u", "pw", "contact-x", vcard_patch, &present)
            .await
            .expect("update");
    assert!(stored.contains("Smith"), "name class applied: {stored}");
    assert!(
        stored.contains("jane@example.com"),
        "untouched email class preserved: {stored}"
    );
}

/// `keywords` carries the FileAs marker AND the user's vCard CATEGORIES
/// (Stalwart persists the map as CATEGORIES). An EAS/EWS contact write
/// models no categories, so a full replacement must carry the foreign
/// entries forward instead of nulling the property.
#[tokio::test]
async fn update_contact_jmap_keeps_foreign_keywords() {
    let mut card = seed_card();
    card["keywords"] = serde_json::json!({
        "file-as:Old, Name": true,
        "work": true,
    });
    let (base, store) = spawn_stub_contacts_server(vec![card]).await;
    let state = state_for(&base).await;
    state
        .storage
        .insert_contact("u", "jmap://contacts/c1", "contact-x", Some("etag"), None)
        .await
        .expect("insert");

    let vcard_patch = "BEGIN:VCARD\r\nVERSION:3.0\r\nN:Smith;Jane;;;\r\nEND:VCARD\r\n";
    let present: HashSet<String> = [K_NAME.to_string()].into_iter().collect();
    update_contact_jmap(&state, "u", "pw", "contact-x", vcard_patch, &present)
        .await
        .expect("update");

    // The client did not touch FileAs, so the marker it already had
    // survives — and so does its category.
    let stored = store.lock().unwrap().get("c1").cloned().expect("card");
    assert_eq!(
        stored["keywords"],
        serde_json::json!({ "file-as:Old, Name": true, "work": true })
    );

    // A Change that DOES rewrite FileAs replaces the marker only.
    let fileas_patch = "BEGIN:VCARD\r\nVERSION:3.0\r\nX-FILEAS:New, Name\r\nEND:VCARD\r\n";
    let present: HashSet<String> = [K_FILEAS.to_string()].into_iter().collect();
    update_contact_jmap(&state, "u", "pw", "contact-x", fileas_patch, &present)
        .await
        .expect("fileas update");
    let stored = store.lock().unwrap().get("c1").cloned().expect("card");
    assert_eq!(
        stored["keywords"],
        serde_json::json!({ "file-as:New, Name": true, "work": true })
    );
}

// ---- Contact identity + backend selection ------------------------------

/// A contact's mapping row decides the backend a later Change/Delete is
/// routed to, so a CardDAV-created contact keeps its CardDAV ServerId even
/// when JMAP becomes preferred. `None` (no row) falls back to the global
/// preference at the caller.
#[tokio::test]
async fn existing_contact_is_jmap_reads_the_mapping_row() {
    let (base, _store) = spawn_stub_contacts_server(Vec::new()).await;
    let state = state_for(&base).await;
    assert_eq!(
        existing_contact_is_jmap(&state, "u", "contact-missing").await,
        None
    );
    state
        .storage
        .insert_contact("u", "jmap://contacts/c1", "contact-j", Some("e"), Some("v"))
        .await
        .unwrap();
    state
        .storage
        .insert_contact("u", "/dav/card/u/a.vcf", "contact-d", Some("e"), Some("v"))
        .await
        .unwrap();
    assert_eq!(
        existing_contact_is_jmap(&state, "u", "contact-j").await,
        Some(true)
    );
    assert_eq!(
        existing_contact_is_jmap(&state, "u", "contact-d").await,
        Some(false)
    );
}

/// A retry of a queued destroy whose earlier response was LOST gets
/// `notFound` (RFC 8620 §5.3) — the card is gone, which is the cleanup's
/// goal. The sweep must drop that queue row and CONTINUE; previously the
/// error path `break`ed, leaving every later queued id unreachable forever.
#[tokio::test]
async fn sweep_contact_cleanup_drops_already_gone_cards_and_continues() {
    let (base, store) = spawn_stub_contacts_server(vec![seed_card()]).await;
    let state = state_for(&base).await;
    // "c1" is still present: give it a KNOWN fingerprint (the object the
    // rollback left behind). An unknown fingerprint must never destroy a
    // live card, so it would be left in place.
    let known = jmap_contact_etag(&seed_card(), None).expect("fingerprint");
    for (id, fp) in [
        ("gone-a", None),
        ("c1", Some(known.as_str())),
        ("gone-b", None),
    ] {
        state
            .storage
            .enqueue_contact_cleanup("u", id, fp)
            .await
            .unwrap();
    }

    let secret = secrecy::SecretString::from("pw".to_string());
    sweep_contact_cleanup(&state, "u", &secret).await;

    assert!(
        state
            .storage
            .pending_contact_cleanup("u", 10)
            .await
            .unwrap()
            .is_empty(),
        "an already-gone card must be dropped from the queue, not block it"
    );
    assert!(
        store.lock().unwrap().is_empty(),
        "the still-present card must have been destroyed"
    );
}

/// The sweep must destroy a queued card only while it is STILL the object
/// the rolled-back create left behind. The address book listing makes an
/// orphan reachable, so a card a client has since edited is live data: the
/// sweep keeps it and drops the queue row.
#[tokio::test]
async fn sweep_contact_cleanup_keeps_a_card_that_changed_since_the_rollback() {
    let (base, store) = spawn_stub_contacts_server(vec![seed_card()]).await;
    let state = state_for(&base).await;
    let unchanged = jmap_contact_etag(&seed_card(), None).expect("fingerprint");

    // Same fingerprint → the abandoned object → destroyed.
    state
        .storage
        .enqueue_contact_cleanup("u", "c1", Some(&unchanged))
        .await
        .unwrap();
    let secret = secrecy::SecretString::from("pw".to_string());
    sweep_contact_cleanup(&state, "u", &secret).await;
    assert!(
        store.lock().unwrap().is_empty(),
        "an untouched orphan must still be destroyed"
    );
    assert!(
        state
            .storage
            .pending_contact_cleanup("u", 10)
            .await
            .unwrap()
            .is_empty()
    );

    // A stale fingerprint → the card changed → kept, record dropped.
    store.lock().unwrap().insert("c1".to_string(), seed_card());
    state
        .storage
        .enqueue_contact_cleanup("u", "c1", Some("etag-from-the-rollback"))
        .await
        .unwrap();
    sweep_contact_cleanup(&state, "u", &secret).await;
    assert!(
        store.lock().unwrap().contains_key("c1"),
        "a card edited since the rollback must survive the sweep"
    );
    assert!(
        state
            .storage
            .pending_contact_cleanup("u", 10)
            .await
            .unwrap()
            .is_empty(),
        "the adopted card's cleanup record must be dropped, not retried forever"
    );
}

/// A create whose response carried no `newState` has no verified
/// precondition: rollback must NOT send an unguarded `destroy` (which could
/// delete a card a client adopted or edited since the create). It must keep
/// the acknowledged id queued for the fingerprint sweep instead.
#[tokio::test]
async fn rollback_without_create_state_queues_instead_of_an_unguarded_destroy() {
    let (base, store) = spawn_stub_contacts_server(vec![seed_card()]).await;
    let state = state_for(&base).await;
    let jmap = state.jmap_client.as_ref().expect("jmap client");
    let secret = secrecy::SecretString::from("pw".to_string());

    rollback_contact_create(&state, jmap, "u", &secret, "c1", None, Some("fp")).await;

    assert!(
        store.lock().unwrap().contains_key("c1"),
        "an unguarded destroy must never run without a create state"
    );
    assert_eq!(
        state
            .storage
            .pending_contact_cleanup("u", 10)
            .await
            .unwrap()
            .len(),
        1,
        "the id is retained for reconciliation"
    );
}

#[test]
fn contact_identity_is_href_based_and_change_key_is_canonical() {
    let href = "jmap://contacts/c1";
    let sid = contact_server_id(href);
    assert!(sid.starts_with("contact-"));
    assert_eq!(
        sid,
        contact_server_id(href),
        "ServerId must be deterministic"
    );
    assert_ne!(
        sid,
        contact_server_id("jmap://contacts/c2"),
        "distinct hrefs must map to distinct ServerIds"
    );

    assert_eq!(
        contact_change_key(&sid, Some("abc"), "X"),
        format!("{sid}-abc")
    );
    let content_key = contact_change_key(&sid, None, "BEGIN:VCARD");
    assert_eq!(
        content_key,
        format!("{sid}-{}", contact_hash("BEGIN:VCARD"))
    );
    // An empty ETag behaves like an absent one.
    assert_eq!(
        contact_change_key(&sid, Some(""), "BEGIN:VCARD"),
        content_key
    );
}

#[test]
fn jmap_contact_etag_prefers_native_then_hashes_content() {
    let card = serde_json::json!({"id":"c1","fullName":"Jane"});
    assert_eq!(
        jmap_contact_etag(&card, Some("native")),
        Some("native".to_string())
    );
    let hashed = jmap_contact_etag(&card, None).expect("content hash");
    let bytes = String::from_utf8(serde_json::to_vec(&card).unwrap()).unwrap();
    assert_eq!(hashed, contact_hash(&bytes));
    assert_eq!(
        Some(hashed),
        jmap_contact_etag(&card, None),
        "deterministic"
    );
}

/// Build an `AppState` with a custom config, for backend-selection tests.
async fn state_with_config(cfg: crate::config::Config) -> Arc<crate::models::AppState> {
    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .expect("in-memory storage");
    storage.init_schema().await.expect("schema init");
    Arc::new(crate::models::AppState::new(cfg, Arc::new(storage)))
}

fn contacts_cfg(jmap_base: &str, prefer: bool) -> crate::config::Config {
    crate::config::Config {
        jmap_base: jmap_base.to_string(),
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: secrecy::SecretString::from("a".repeat(32)),
        prefer_jmap_contacts: prefer,
        ..Default::default()
    }
}

#[tokio::test]
async fn jmap_contacts_backend_selects_jmap_for_advertised_capability() {
    let (base, _store) = spawn_stub_contacts_server(vec![seed_card()]).await;
    let state = state_with_config(contacts_cfg(&base, true)).await;
    assert_eq!(
        jmap_contacts_backend(&state, "u", "pw").await,
        ContactsBackend::Jmap
    );
}

#[tokio::test]
async fn jmap_contacts_backend_degrades_to_carddav_when_disabled() {
    let (base, _store) = spawn_stub_contacts_server(vec![seed_card()]).await;
    let state = state_with_config(contacts_cfg(&base, false)).await;
    assert_eq!(
        jmap_contacts_backend(&state, "u", "pw").await,
        ContactsBackend::Carddav
    );
}

#[tokio::test]
async fn jmap_contacts_backend_reports_unavailable_on_probe_error() {
    // A dead endpoint makes the capability probe fail; the backend must NOT
    // be reported as Carddav, which would silently change contact ids.
    let state = state_with_config(contacts_cfg("http://127.0.0.1:1", true)).await;
    assert_eq!(
        jmap_contacts_backend(&state, "u", "pw").await,
        ContactsBackend::BackendUnavailable
    );
}

/// A mapped CardDAV contact stays writable while the JMAP contacts probe
/// is failing; only an UNMAPPED mutation is refused during the outage.
#[test]
fn contact_backend_routing_prefers_the_mapping_over_the_probe() {
    use ContactsBackend::*;
    // The live bug: an outage answered every mutation with status 6,
    // including Change/Delete on contacts that live in CardDAV.
    assert_eq!(
        select_contact_backend(Some(false), BackendUnavailable),
        Some(false),
        "a CardDAV-mapped contact must still route to CardDAV during a JMAP outage"
    );
    assert_eq!(
        select_contact_backend(Some(true), BackendUnavailable),
        Some(true)
    );
    assert_eq!(
        select_contact_backend(None, BackendUnavailable),
        None,
        "an unmapped mutation must be retried, never silently written to CardDAV"
    );
    assert_eq!(select_contact_backend(None, Jmap), Some(true));
    assert_eq!(select_contact_backend(None, Carddav), Some(false));
    // The mapping wins over the global preference in both directions.
    assert_eq!(select_contact_backend(Some(false), Jmap), Some(false));
    assert_eq!(select_contact_backend(Some(true), Carddav), Some(true));
}

#[tokio::test]
async fn sync_contacts_errors_instead_of_falling_back_on_jmap_outage() {
    // JMAP selected but unreachable: sync must surface an error (EAS status
    // 6), never publish a CardDAV snapshot with different ServerIds.
    let state = state_with_config(contacts_cfg("http://127.0.0.1:1", true)).await;
    let result = sync_contacts(&state, "u", "pw", None, "dev1", None, 0).await;
    assert!(
        result.is_err(),
        "a JMAP outage must not silently fall back to CardDAV"
    );
}

#[tokio::test]
async fn create_contact_jmap_stores_href_id_and_list_consistent_etag() {
    let (base, _store) = spawn_stub_contacts_server(Vec::new()).await;
    let state = state_for(&base).await;
    let vcard = "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Jane Doe\r\nN:Doe;Jane;;;\r\nEMAIL:jane@example.com\r\nEND:VCARD\r\n";
    let (server_id, _stored) = create_contact_jmap(&state, "u", "pw", vcard)
        .await
        .expect("create");
    let row = state
        .storage
        .get_contact("u", &server_id)
        .await
        .expect("db")
        .expect("row present");

    // ServerId is the href-derived id, not a random uuid.
    assert_eq!(server_id, contact_server_id(&row.carddav_href));

    // The stored ETag must equal the one the read path reports, so
    // re-listing the contact does not change its ChangeKey.
    let client = state.jmap_client.as_ref().unwrap();
    let listed = list_contacts_jmap(client, "u", "pw", TEST_PHOTO_CAP)
        .await
        .expect("list");
    let card = listed
        .iter()
        .find(|c| c.href == row.carddav_href)
        .expect("contact listed");
    assert_eq!(card.etag, row.etag, "stored etag must equal listed etag");

    let ck_create = contact_change_key(&server_id, row.etag.as_deref(), "");
    let ck_list = contact_change_key(&server_id, card.etag.as_deref(), &card.vcard);
    assert_eq!(ck_create, ck_list, "ChangeKey stable across create→list");
}

/// C4: contact photos are downloaded CONCURRENTLY, and the returned list
/// keeps the backend's card order.
///
/// The stub makes each blob finish in REVERSE card order (c0 slowest), so a
/// serial implementation would return them reversed; it also records the
/// peak number of simultaneous downloads. The PHOTO must still be inside the
/// vCard (it is hashed into the contact `ChangeKey`), and a failed download
/// must still omit PHOTO without dropping the contact.
#[tokio::test]
async fn list_contacts_jmap_downloads_photos_concurrently_in_input_order() {
    use axum::response::Response;
    use std::sync::Arc as StdArc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const CARDS: usize = 8;
    const FAILING: usize = 7;

    let in_flight = StdArc::new(AtomicUsize::new(0));
    let peak = StdArc::new(AtomicUsize::new(0));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let session_base = base.clone();
    let route_in_flight = in_flight.clone();
    let route_peak = peak.clone();
    let app = axum::Router::new()
        .route(
            "/session",
            axum::routing::get(move || {
                let base = session_base.clone();
                async move {
                    axum::Json(serde_json::json!({
                        // The client normalises `apiUrl` to its origin and
                        // POSTs to `/` (see `JmapClient::get_session`).
                        "apiUrl": base.clone(),
                        "downloadUrl": format!("{base}/download/{{accountId}}/{{blobId}}"),
                        "uploadUrl": format!("{base}/upload/{{accountId}}"),
                        "eventSourceUrl": format!("{base}/eventsource"),
                        "state": "s",
                        "username": "u",
                        "accounts": {},
                        "primaryAccounts": { crate::jmap::JMAP_CONTACTS_CAPABILITY: "acct" },
                        "capabilities": { crate::jmap::JMAP_CONTACTS_CAPABILITY: {} }
                    }))
                }
            }),
        )
        .route(
            "/",
            axum::routing::post(
                move |axum::Json(req): axum::Json<serde_json::Value>| async move {
                    let cards: Vec<serde_json::Value> = (0..CARDS)
                        .map(|i| {
                            serde_json::json!({
                                "id": format!("c{i}"),
                                "fullName": format!("Card {i}"),
                                "media": { "p": { "kind": "photo", "blobId": format!("b{i}") } }
                            })
                        })
                        .collect();
                    let mut responses = Vec::new();
                    for call in req
                        .get("methodCalls")
                        .and_then(|c| c.as_array())
                        .cloned()
                        .unwrap_or_default()
                    {
                        let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
                        let id = call.get(2).and_then(|v| v.as_str()).unwrap_or("x");
                        let result = if name == "ContactCard/query" {
                            serde_json::json!({
                                "accountId": "acct",
                                "queryState": "q",
                                "canCalculateChanges": false,
                                "position": 0,
                                "ids": (0..CARDS).map(|i| format!("c{i}")).collect::<Vec<_>>(),
                                "total": CARDS
                            })
                        } else {
                            serde_json::json!({
                                "accountId": "acct",
                                "state": "s",
                                "list": cards,
                                "notFound": []
                            })
                        };
                        responses.push(serde_json::json!([name, result, id]));
                    }
                    axum::Json(
                        serde_json::json!({ "methodResponses": responses, "sessionState": "s" }),
                    )
                },
            ),
        )
        .route(
            "/download/{account}/{blob}",
            axum::routing::get(
                move |axum::extract::Path((_account, blob)): axum::extract::Path<(
                    String,
                    String,
                )>| {
                    let in_flight = route_in_flight.clone();
                    let peak = route_peak.clone();
                    async move {
                        let index: usize = blob
                            .trim_start_matches('b')
                            .parse()
                            .expect("blob id is b<index>");
                        let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                        peak.fetch_max(now, Ordering::SeqCst);
                        // Reverse latency: c0 finishes LAST.
                        let delay = (CARDS - index) as u64 * 20;
                        tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                        in_flight.fetch_sub(1, Ordering::SeqCst);
                        if index == FAILING {
                            return Response::builder()
                                .status(500)
                                .body(axum::body::Body::from("boom"))
                                .unwrap();
                        }
                        Response::builder()
                            .status(200)
                            .body(axum::body::Body::from(format!("photo-{index}")))
                            .unwrap()
                    }
                },
            ),
        );
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let state = state_for(&base).await;
    let client = state.jmap_client.as_ref().unwrap();
    let contacts = list_contacts_jmap(client, "u", "pw", TEST_PHOTO_CAP)
        .await
        .expect("list");

    assert_eq!(contacts.len(), CARDS);
    for (i, contact) in contacts.iter().enumerate() {
        assert_eq!(
            contact.href,
            format!("jmap://contacts/c{i}"),
            "the returned order must be the backend's card order"
        );
    }
    assert!(
        peak.load(Ordering::SeqCst) >= 4,
        "photo downloads must run concurrently (peak in flight = {})",
        peak.load(Ordering::SeqCst)
    );
    for (i, contact) in contacts.iter().enumerate() {
        if i == FAILING {
            assert!(
                !contact.vcard.contains("PHOTO"),
                "a failed download must omit PHOTO, not fabricate one"
            );
        } else {
            let b64 = base64::engine::general_purpose::STANDARD.encode(format!("photo-{i}"));
            assert!(
                contact.vcard.contains(&b64),
                "card {i} must carry ITS OWN photo bytes: {}",
                contact.vcard
            );
        }
    }
}

/// A photo over the per-photo cap is refused BEFORE it is buffered (the stub
/// declares the oversized `Content-Length`), and the contact is still listed
/// without PHOTO. Mutation caught: an unbounded `download_blob` buffers the
/// whole blob (and base64-inflates it into the vCard).
#[tokio::test]
async fn list_contacts_jmap_refuses_a_photo_over_the_cap() {
    use axum::response::Response;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let session_base = base.clone();
    let app = axum::Router::new()
        .route(
            "/session",
            axum::routing::get(move || {
                let base = session_base.clone();
                async move {
                    axum::Json(serde_json::json!({
                        "apiUrl": base.clone(),
                        "downloadUrl": format!("{base}/download/{{accountId}}/{{blobId}}"),
                        "uploadUrl": format!("{base}/upload/{{accountId}}"),
                        "eventSourceUrl": format!("{base}/eventsource"),
                        "state": "s",
                        "username": "u",
                        "accounts": {},
                        "primaryAccounts": { crate::jmap::JMAP_CONTACTS_CAPABILITY: "acct" },
                        "capabilities": { crate::jmap::JMAP_CONTACTS_CAPABILITY: {} }
                    }))
                }
            }),
        )
        .route(
            "/",
            axum::routing::post(
                |axum::Json(req): axum::Json<serde_json::Value>| async move {
                    let mut responses = Vec::new();
                    for call in req
                        .get("methodCalls")
                        .and_then(|c| c.as_array())
                        .cloned()
                        .unwrap_or_default()
                    {
                        let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
                        let id = call.get(2).and_then(|v| v.as_str()).unwrap_or("x");
                        let result = if name == "ContactCard/query" {
                            serde_json::json!({
                                "accountId": "acct",
                                "queryState": "q",
                                "canCalculateChanges": false,
                                "position": 0,
                                "ids": ["c1"],
                                "total": 1
                            })
                        } else {
                            serde_json::json!({
                                "accountId": "acct",
                                "state": "s",
                                "list": [{
                                    "id": "c1",
                                    "fullName": "Jane Doe",
                                    "media": { "p": { "kind": "photo", "blobId": "b0" } }
                                }],
                                "notFound": []
                            })
                        };
                        responses.push(serde_json::json!([name, result, id]));
                    }
                    axum::Json(
                        serde_json::json!({ "methodResponses": responses, "sessionState": "s" }),
                    )
                },
            ),
        )
        .route(
            "/download/{account}/{blob}",
            axum::routing::get(|| async {
                Response::builder()
                    .status(200)
                    .body(axum::body::Body::from(vec![b'x'; 32]))
                    .unwrap()
            }),
        );
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let state = state_for(&base).await;
    let client = state.jmap_client.as_ref().unwrap();
    let contacts = list_contacts_jmap(client, "u", "pw", 16)
        .await
        .expect("list");
    assert_eq!(contacts.len(), 1, "the contact must still be listed");
    assert!(
        !contacts[0].vcard.contains("PHOTO"),
        "an over-cap photo must be omitted, not buffered: {}",
        contacts[0].vcard
    );
}

/// A Contacts Sync page is bounded by the response ceiling as well as by the
/// item count. A page the router would refuse is never delivered, and because
/// this diff compares against the committed contact_map (not the client's
/// key) its rows would be lost forever. Mutation caught: a count-only window.
#[tokio::test]
async fn contacts_delivery_page_is_bounded_by_the_response_budget() {
    let mut cfg = contacts_cfg("http://127.0.0.1:1", true);
    cfg.max_response_bytes = 8192;
    let state = state_with_config(cfg).await;

    let cards: Vec<super::CarddavContact> = (0..40)
        .map(|i| super::CarddavContact {
            href: format!("/dav/card/u/c{i}.vcf"),
            etag: Some(format!("\"{i}\"")),
            vcard: format!(
                "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Contact {i}\r\nEMAIL:c{i}@example.com\r\nEND:VCARD\r\n"
            ),
        })
        .collect();
    // The SAME reservation the EAS Sync handler passes: the Sync wrapper, the
    // Contacts `<Collection>` skeleton and the echoed mutation responses.
    let reserved = crate::eas::contacts_sync_reserved_bytes("8", 32, 0, 0);
    let budget = super::contacts_sync_budget(8192, reserved);

    let mut page = super::diff_contacts(&state, "u", "dev1", &cards, None, reserved, None)
        .await
        .expect("first page");
    assert!(
        page.more_available,
        "a page that cannot hold every contact must be clipped"
    );
    assert!(
        page.commands_xml.len() <= budget,
        "the fragment ({} bytes) must fit the {budget}-byte page budget",
        page.commands_xml.len()
    );
    assert!(
        page.commands_xml.len() + reserved <= 8192,
        "the fragment ({}) plus the {reserved}-byte envelope must fit the 8192-byte ceiling",
        page.commands_xml.len()
    );
    let mut delivered = page.commands_xml.matches("<Add>").count();
    assert!(delivered > 0 && delivered < cards.len());
    assert_eq!(
        state
            .storage
            .get_all_contacts_for_owner("u")
            .await
            .expect("rows")
            .len(),
        delivered,
        "only DELIVERED contacts may enter the diff state"
    );

    for _ in 0..50 {
        if !page.more_available {
            break;
        }
        page = super::diff_contacts(&state, "u", "dev1", &cards, None, reserved, None)
            .await
            .expect("next page");
        delivered += page.commands_xml.matches("<Add>").count();
    }
    assert!(
        !page.more_available,
        "the follow-up pages must drain the set"
    );
    assert_eq!(
        delivered,
        cards.len(),
        "every contact is delivered exactly once"
    );
    assert_eq!(
        state
            .storage
            .get_all_contacts_for_owner("u")
            .await
            .expect("rows")
            .len(),
        cards.len()
    );
}

/// A single contact larger than the page budget can never be delivered, so it
/// is a typed error (EAS Status 6) instead of an endless `<MoreAvailable/>`
/// loop — and nothing is committed, so a raised ceiling delivers it later.
#[tokio::test]
async fn a_single_contact_over_the_response_budget_is_a_typed_error() {
    let mut cfg = contacts_cfg("http://127.0.0.1:1", true);
    cfg.max_response_bytes = 4096;
    let state = state_with_config(cfg).await;

    let cards = vec![super::CarddavContact {
        href: "/dav/card/u/big.vcf".to_string(),
        etag: Some("\"1\"".to_string()),
        vcard: format!(
            "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Big\r\nNOTE:{}\r\nEND:VCARD\r\n",
            "x".repeat(8192)
        ),
    }];
    let reserved = crate::eas::contacts_sync_reserved_bytes("8", 32, 0, 0);
    let err = super::diff_contacts(&state, "u", "dev1", &cards, None, reserved, None)
        .await
        .expect_err("an undeliverable contact must fail the sync, not loop");
    assert!(err.to_string().contains("budget"), "{err}");
    assert!(
        state
            .storage
            .get_all_contacts_for_owner("u")
            .await
            .expect("rows")
            .is_empty(),
        "a refused page must commit nothing"
    );
}

/// The page budget must reserve the REAL envelope, not a percentage guess.
///
/// At the 1 KiB floor the old rule reserved 256 bytes while the actual Sync
/// wrapper + `<Collection>` skeleton is ~452, so an Add that fit the guessed
/// 768-byte fragment budget produced a ~1.2 KiB response: the router refused it
/// with a 500 AFTER `diff_contacts` committed the contact row and the SyncKey,
/// and the committed row then suppressed the redelivery on the client's retry
/// (a permanently missing contact). Mutation caught: any reservation smaller
/// than the true envelope.
#[tokio::test]
async fn contacts_page_reserves_the_real_envelope_at_the_response_floor() {
    let mut cfg = contacts_cfg("http://127.0.0.1:1", true);
    cfg.max_response_bytes = 1024;
    let state = state_with_config(cfg).await;

    let reserved = crate::eas::contacts_sync_reserved_bytes("8", 32, 0, 0);
    let budget = super::contacts_sync_budget(1024, reserved);
    let make = |note_len: usize| super::CarddavContact {
        href: "/dav/card/u/a.vcf".to_string(),
        etag: Some("\"1\"".to_string()),
        vcard: format!(
            "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:A\r\nNOTE:{}\r\nEND:VCARD\r\n",
            "n".repeat(note_len)
        ),
    };
    let server_id = super::contact_server_id("/dav/card/u/a.vcf");

    // The control: a small contact whose rendered Add fits the REAL budget is
    // delivered, and the fragment plus the envelope stays inside the ceiling.
    let control = make(0);
    let rendered = super::render_eas_add(&server_id, &control).len();
    assert!(
        rendered <= budget,
        "the control Add ({rendered} bytes) must fit the {budget}-byte budget"
    );
    let page = super::diff_contacts(&state, "u", "dev1", &[control], None, reserved, None)
        .await
        .expect("a deliverable contact must be delivered");
    assert!(!page.more_available);
    assert!(
        page.commands_xml.len() + reserved <= 1024,
        "the fragment ({}) plus the {reserved}-byte envelope must fit the 1024-byte ceiling",
        page.commands_xml.len()
    );
    state
        .storage
        .delete_contact("u", &server_id)
        .await
        .expect("reset the diff state");

    // One byte of NOTE past the REAL budget — but still far inside the ceiling
    // on its own, so the OLD guessed budget would have accepted and committed
    // it, and the router would then have refused the response.
    let too_big = make(budget - rendered + 1);
    let too_big_len = super::render_eas_add(&server_id, &too_big).len();
    assert!(too_big_len > budget);
    assert!(
        too_big_len < 1024,
        "the contact alone ({too_big_len} bytes) fits the ceiling: the refusal must come from the envelope reservation"
    );
    let err = super::diff_contacts(&state, "u", "dev1", &[too_big], None, reserved, None)
        .await
        .expect_err("a command that cannot fit the real envelope is a typed error");
    assert!(err.to_string().contains("budget"), "{err}");
    assert!(
        state
            .storage
            .get_all_contacts_for_owner("u")
            .await
            .expect("rows")
            .is_empty(),
        "a refused page must commit nothing"
    );
}

/// `<MoreAvailable/>` is charged only while a change remains UNDELIVERED: the
/// last command of a page may use those 16 bytes. Mutation caught: always
/// reserving the tag in the fixed envelope, which refuses a page that would
/// have delivered everything (Status 6 for a command that fits).
#[tokio::test]
async fn the_more_available_tag_is_charged_only_while_changes_remain() {
    const CEILING: usize = 4096;
    let (base, _store) = spawn_stub_contacts_server(Vec::new()).await;
    let mut cfg = contacts_cfg(&base, true);
    cfg.max_response_bytes = CEILING;
    let state = state_with_config(cfg).await;
    let reserved = crate::eas::contacts_sync_reserved_bytes("8", 32, 0, 0);
    let budget = super::contacts_sync_budget(CEILING, reserved);

    let card = |href: &str, note_len: usize| super::CarddavContact {
        href: href.to_string(),
        etag: Some("\"1\"".to_string()),
        vcard: format!(
            "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Edge\r\nNOTE:{}\r\nEND:VCARD\r\n",
            "n".repeat(note_len)
        ),
    };
    let rendered_len = |href: &str, note_len: usize| {
        super::render_eas_add(&super::contact_server_id(href), &card(href, note_len)).len()
    };
    let mut note_len = 0usize;
    while rendered_len("/dav/card/u/a.vcf", note_len) < budget {
        note_len += 1;
    }
    if rendered_len("/dav/card/u/a.vcf", note_len) > budget {
        note_len -= 1;
    }
    let edge = rendered_len("/dav/card/u/a.vcf", note_len);
    assert!(
        edge <= budget && edge + super::CONTACTS_MORE_AVAILABLE_TAG.len() > budget,
        "the fixture must sit between budget-tag and budget ({edge} vs {budget})"
    );

    // A page that delivers EVERYTHING: the exact-fit command is served.
    let single = vec![card("/dav/card/u/a.vcf", note_len)];
    let result = super::diff_contacts(&state, "u", "dev1", &single, None, reserved, None)
        .await
        .expect("a final command that fits the budget must be delivered");
    assert!(
        !result.more_available,
        "the page delivered everything, so no <MoreAvailable/> is emitted"
    );

    // The SAME command with a second change pending must reserve the tag, so it
    // no longer fits and NOTHING is committed.
    let mut cfg = contacts_cfg(&base, true);
    cfg.max_response_bytes = CEILING;
    let state = state_with_config(cfg).await;
    let two = vec![
        card("/dav/card/u/a.vcf", note_len),
        card("/dav/card/u/b.vcf", note_len),
    ];
    let err = super::diff_contacts(&state, "u", "dev1", &two, None, reserved, None)
        .await
        .expect_err("the tag must be charged while a change remains");
    assert!(
        err.downcast_ref::<super::ContactsPageBudgetExceeded>()
            .is_some(),
        "the refusal must be the typed page-budget error: {err}"
    );
    assert!(
        state
            .storage
            .get_all_contacts_for_owner("u")
            .await
            .expect("rows")
            .is_empty(),
        "a refused page must commit nothing"
    );
}

/// The SINGLE-card read bounds its photo blob by the caller's cap, exactly like
/// the listing: a photo past the cap is omitted, never buffered whole.
/// Mutation caught: the unbounded `download_blob` this path used before (which
/// accepted the 8-byte image under a 4-byte cap).
#[tokio::test]
async fn single_card_read_bounds_the_photo_blob() {
    use axum::response::Response;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let session_base = base.clone();
    let app = axum::Router::new()
        .route(
            "/session",
            axum::routing::get(move || {
                let base = session_base.clone();
                async move {
                    axum::Json(serde_json::json!({
                        "apiUrl": base.clone(),
                        "downloadUrl": format!("{base}/download/{{accountId}}/{{blobId}}"),
                        "uploadUrl": format!("{base}/upload/{{accountId}}"),
                        "eventSourceUrl": format!("{base}/eventsource"),
                        "state": "s",
                        "username": "u",
                        "accounts": {},
                        "primaryAccounts": { crate::jmap::JMAP_CONTACTS_CAPABILITY: "acct" },
                        "capabilities": { crate::jmap::JMAP_CONTACTS_CAPABILITY: {} }
                    }))
                }
            }),
        )
        .route(
            "/",
            axum::routing::post(
                |axum::Json(req): axum::Json<serde_json::Value>| async move {
                    let mut responses = Vec::new();
                    for call in req
                        .get("methodCalls")
                        .and_then(|c| c.as_array())
                        .cloned()
                        .unwrap_or_default()
                    {
                        let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
                        let id = call.get(2).and_then(|v| v.as_str()).unwrap_or("x");
                        let result = serde_json::json!({
                            "accountId": "acct",
                            "state": "s",
                            "list": [{
                                "id": "c1",
                                "fullName": "Jane Doe",
                                "media": { "p": { "kind": "photo", "blobId": "b0" } }
                            }],
                            "notFound": []
                        });
                        responses.push(serde_json::json!([name, result, id]));
                    }
                    axum::Json(
                        serde_json::json!({ "methodResponses": responses, "sessionState": "s" }),
                    )
                },
            ),
        )
        .route(
            "/download/{account}/{blob}",
            axum::routing::get(|| async {
                // Minimal structurally valid JPEG: SOI, SOF0, EOI.
                let jpeg = [0xFFu8, 0xD8, 0xFF, 0xC0, 0x00, 0x02, 0xFF, 0xD9];
                Response::builder()
                    .status(200)
                    .body(axum::body::Body::from(jpeg.to_vec()))
                    .unwrap()
            }),
        );
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let state = state_for(&base).await;
    let client = state.jmap_client.as_ref().unwrap();
    let under =
        super::get_contact_vcard_jmap_opt(client, "u", "pw", "jmap://contacts/c1", true, 64)
            .await
            .expect("read")
            .expect("card");
    assert!(
        under.contains("PHOTO"),
        "a photo under the cap must be inlined: {under}"
    );
    let over = super::get_contact_vcard_jmap_opt(client, "u", "pw", "jmap://contacts/c1", true, 4)
        .await
        .expect("read")
        .expect("card");
    assert!(
        !over.contains("PHOTO"),
        "a photo past the cap must be omitted, not buffered: {over}"
    );
}
