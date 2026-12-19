use super::{
    Arc, CalendarDeliveryWrite, EmailSubmissionClaim, EwsPrimeCursor, FolderUpsertParams,
    GidReserveError, KEYWORD_BASELINE_QUERY_CHUNK, MeetingRsvpRecord, Row, Storage, TaskFields,
    normalize_caldav_path,
};

async fn mem_storage() -> Storage {
    let storage = Storage::new("sqlite::memory:")
        .await
        .expect("in-memory storage");
    storage.init_schema().await.expect("schema init");
    storage
}

/// The receive-folder table ([MS-OXCSTOR] §2.2.1.4) round-trips a FID whose
/// high bit is set — `folder_id_from_backend` is a 64-bit hash, so a FID can
/// exceed `i64::MAX` and must survive the signed SQLite column unchanged — and
/// re-registration replaces the row instead of duplicating it.
#[tokio::test]
async fn mapi_receive_folders_round_trip_replace_and_scope() {
    let storage = mem_storage().await;
    let fid = 0xF123_4567_89AB_CDEFu64;
    storage
        .set_mapi_receive_folder("u@example.com", "ipm.note", "IPM.Note", fid, 42)
        .await
        .expect("insert");
    assert_eq!(
        storage
            .get_mapi_receive_folders("u@example.com")
            .await
            .expect("read"),
        vec![("ipm.note".to_string(), "IPM.Note".to_string(), fid, 42)]
    );

    storage
        .set_mapi_receive_folder("u@example.com", "ipm.note", "IPM.Note", 7, 99)
        .await
        .expect("replace");
    storage
        .set_mapi_receive_folder("other@example.com", "ipm.note", "IPM.Note", 8, 1)
        .await
        .expect("other owner");
    assert_eq!(
        storage
            .get_mapi_receive_folders("u@example.com")
            .await
            .expect("read"),
        vec![("ipm.note".to_string(), "IPM.Note".to_string(), 7, 99)],
        "the case-folded key replaces the row, and the owner is scoped"
    );

    storage
        .delete_mapi_receive_folder("u@example.com", "ipm.note")
        .await
        .expect("delete");
    assert!(
        storage
            .get_mapi_receive_folders("u@example.com")
            .await
            .expect("read")
            .is_empty()
    );
    assert_eq!(
        storage
            .get_mapi_receive_folders("other@example.com")
            .await
            .expect("read")
            .len(),
        1,
        "another mailbox's row is untouched"
    );
}

/// A legacy-layout replace is a CAS on the stored FID: it replaces the row
/// only while it still names the legacy FID, and ADOPTS (never clobbers) a
/// concurrent `SetReceiveFolder` that already re-pointed the class.
#[tokio::test]
async fn replace_receive_folder_is_a_cas_and_never_clobbers_a_newer_row() {
    let storage = mem_storage().await;
    let legacy = 0x0000_0000_0000_0011u64; // low-half ReplicaId: foreign layout
    storage
        .set_mapi_receive_folder("u@example.com", "x", "X", legacy, 1)
        .await
        .expect("seed");

    // CAS whose expected FID still matches replaces the row.
    let won = storage
        .replace_mapi_receive_folder_if_unchanged("u@example.com", "x", "X", legacy, 7, 2)
        .await
        .expect("cas")
        .expect("row present");
    assert_eq!(won, ("X".to_string(), 7, 2));
    assert_eq!(
        storage
            .get_mapi_receive_folders("u@example.com")
            .await
            .expect("read"),
        vec![("x".to_string(), "X".to_string(), 7, 2)]
    );

    // A stale CAS (the row no longer names `legacy`) must NOT overwrite; it
    // returns the winning row so the caller adopts that instead.
    let won = storage
        .replace_mapi_receive_folder_if_unchanged("u@example.com", "x", "X", legacy, 9, 3)
        .await
        .expect("cas")
        .expect("row present");
    assert_eq!(
        won,
        ("X".to_string(), 7, 2),
        "the newer row wins, not the stale seed"
    );
    assert_eq!(
        storage
            .get_mapi_receive_folders("u@example.com")
            .await
            .expect("read"),
        vec![("x".to_string(), "X".to_string(), 7, 2)],
        "storage is unchanged by the losing CAS"
    );
}

/// Deleting a folder subtree must drop exactly the registrations that pointed
/// into it, leaving other folders' rows and other owners untouched.
#[tokio::test]
async fn delete_mapi_receive_folders_in_drops_only_matching_targets() {
    let storage = mem_storage().await;
    let deleted_a = 0x1111_2222_3333_4444u64;
    let deleted_b = 0x5555_6666_7777_8888u64;
    let kept = 0x9999_AAAA_BBBB_CCCCu64;
    storage
        .set_mapi_receive_folder("u@example.com", "ipm.note", "IPM.Note", deleted_a, 1)
        .await
        .expect("insert a");
    storage
        .set_mapi_receive_folder("u@example.com", "ipm.post", "IPM.Post", deleted_b, 2)
        .await
        .expect("insert b");
    storage
        .set_mapi_receive_folder("u@example.com", "ipm.task", "IPM.Task", kept, 3)
        .await
        .expect("insert kept");
    storage
        .set_mapi_receive_folder("other@example.com", "ipm.note", "IPM.Note", deleted_a, 4)
        .await
        .expect("insert other owner");

    storage
        .delete_mapi_receive_folders_in("u@example.com", &[deleted_a, deleted_b])
        .await
        .expect("prune subtree");

    let remaining = storage
        .get_mapi_receive_folders("u@example.com")
        .await
        .expect("read");
    assert_eq!(
        remaining,
        vec![("ipm.task".to_string(), "IPM.Task".to_string(), kept, 3)],
        "only the registrations pointing into the deleted subtree are removed"
    );
    assert_eq!(
        storage
            .get_mapi_receive_folders("other@example.com")
            .await
            .expect("read")
            .len(),
        1,
        "another mailbox's registration is untouched"
    );
}

/// The random first-reservation seed must always leave room for the batch:
/// with `next_gid` unset, a seed near the top of the 48-bit space used to make
/// `reserve_replica_gids` report exhaustion for a mailbox with full capacity.
#[test]
fn gid_seed_always_leaves_room_for_the_batch() {
    let top = [0xFFu8; 16];
    for batch in [1u64, 2, 3, 1_000, u64::from(u32::MAX)] {
        let seed = super::gid_seed(&top, batch);
        assert!(seed >= 1, "the counter must start at 1 or above");
        assert!(
            seed + batch <= 1u64 << 48,
            "seed {seed} + batch {batch} must fit the 48-bit space"
        );
    }
    // A zero byte pattern yields the client-half BASE, not 0: a seed of 0
    // would be indistinguishable from "unset", and a reserved GID must never
    // start below 2^47 (the store-derived ObjectId half).
    assert_eq!(super::gid_seed(&[0u8; 16], 4), 1u64 << 47);
}

/// `RopGetLocalReplicaIds` ([MS-OXCROPS] §2.2.13.13): each reservation hands
/// out a distinct, non-overlapping, 48-bit range, and the counter is durable
/// across a fresh `Storage` handle on the same database.
#[tokio::test]
async fn replica_gid_reservations_never_overlap() {
    let storage = mem_storage().await;
    let first = storage
        .reserve_replica_gids("u@example.com", 3)
        .await
        .expect("reserve");
    let second = storage
        .reserve_replica_gids("u@example.com", 3)
        .await
        .expect("reserve");
    assert_eq!(second, first + 3, "ranges are contiguous and disjoint");
    assert!(first < (1u64 << 48) && second + 2 < (1u64 << 48));
    // The whole reservation lives in the CLIENT-GID half, which no
    // store-derived ObjectId may enter.
    assert!(
        first >= (1u64 << 47),
        "a reserved GID must start in the client half, got {first:#x}"
    );
    // The counter is PER MAILBOX: seed two mailbox counters to the SAME value,
    // advance one, and assert the other's next start is unchanged. This proves
    // isolation without depending on the distinct random seeds.
    let base = (1i64 << 47) + 1000;
    for owner in ["seed-a@example.com", "seed-b@example.com"] {
        sqlx::query(
            "INSERT INTO mapi_gid_counter (owner, next_gid) VALUES (?1, ?2) \
             ON CONFLICT(owner) DO UPDATE SET next_gid = ?2",
        )
        .bind(owner)
        .bind(base)
        .execute(&*storage.pool)
        .await
        .expect("seed counter");
    }
    let a = storage
        .reserve_replica_gids("seed-a@example.com", 1)
        .await
        .expect("reserve a");
    let b = storage
        .reserve_replica_gids("seed-b@example.com", 1)
        .await
        .expect("reserve b");
    assert_eq!(
        a, base as u64,
        "mailbox a starts at its own seeded counter, not b's"
    );
    assert_eq!(
        b, base as u64,
        "mailbox b's counter is independent and unchanged by a's advance"
    );
}

/// The counter is keyed by the NORMALIZED address (`ReplGuid` lowercases and
/// trims), so two spellings of one mailbox share one counter instead of
/// starting two independent random ranges that could overlap.
#[tokio::test]
async fn gid_counter_is_shared_across_case_variants_of_one_mailbox() {
    let storage = mem_storage().await;
    let first = storage
        .reserve_replica_gids("Alice@Example.com", 2)
        .await
        .expect("reserve mixed case");
    let second = storage
        .reserve_replica_gids("  alice@example.com ", 2)
        .await
        .expect("reserve lower case");
    assert_eq!(
        second,
        first + 2,
        "both spellings must advance ONE counter (got {first} then {second})"
    );
}

/// A concurrent GID burst must hand out DISJOINT ranges. The reservation is
/// one `INSERT … ON CONFLICT DO UPDATE … RETURNING` statement, so no caller
/// reads a counter that another caller has already advanced (the old
/// read-then-CAS upgraded a stale snapshot and surfaced as `DiskError`).
/// A file-backed pool is required: an in-memory pool is single-connection.
#[tokio::test]
async fn concurrent_replica_gid_reservations_never_overlap() {
    let dir =
        std::env::temp_dir().join(format!("gateway-storage-gid-race-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let url = format!("sqlite://{}?mode=rwc", dir.join("gateway.db").display());
    let storage = std::sync::Arc::new(Storage::new(&url).await.expect("file storage"));
    storage.init_schema().await.expect("schema init");

    let mut tasks = Vec::new();
    for _ in 0..24 {
        let storage = std::sync::Arc::clone(&storage);
        tasks.push(tokio::spawn(async move {
            storage.reserve_replica_gids("u@example.com", 3).await
        }));
    }
    let mut starts = Vec::new();
    for task in tasks {
        starts.push(task.await.expect("join").expect("reserve"));
    }
    starts.sort_unstable();
    for pair in starts.windows(2) {
        assert!(
            pair[1] >= pair[0] + 3,
            "ranges {}.. and {}.. overlap",
            pair[0],
            pair[1]
        );
    }
    assert_eq!(starts.len(), 24);
    drop(storage);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Concurrent default seeding must not lose a snapshot upgrade. The count and
/// the write share one statement, so a file-backed WAL pool cannot answer
/// `SQLITE_BUSY_SNAPSHOT` (the old deferred read-then-write did, which surfaced
/// as a `DiskError` on an initial receive-folder request).
#[tokio::test]
async fn concurrent_receive_folder_seeding_never_fails() {
    let dir = std::env::temp_dir().join(format!(
        "gateway-storage-recv-race-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let url = format!("sqlite://{}?mode=rwc", dir.join("gateway.db").display());
    let storage = std::sync::Arc::new(Storage::new(&url).await.expect("file storage"));
    storage.init_schema().await.expect("schema init");

    // Every task seeds a DIFFERENT class, so every one of them writes.
    let mut tasks = Vec::new();
    for i in 0..16u64 {
        let storage = std::sync::Arc::clone(&storage);
        tasks.push(tokio::spawn(async move {
            storage
                .insert_mapi_receive_folder_if_absent(
                    "u@example.com",
                    &format!("IPM.Seed{i}"),
                    "",
                    10 + i,
                    100 + i,
                )
                .await
        }));
    }
    for task in tasks {
        let (_, folder_id, _) = task.await.expect("join").expect("seed");
        assert!((10..26).contains(&folder_id));
    }
    // The same class seeded twice keeps ONE row.
    let (a, _, _) = storage
        .insert_mapi_receive_folder_if_absent("u@example.com", "IPM.Note", "", 7, 1)
        .await
        .expect("seed once");
    let (b, _, _) = storage
        .insert_mapi_receive_folder_if_absent("u@example.com", "IPM.Note", "", 9, 2)
        .await
        .expect("seed twice");
    assert_eq!(a, b, "an existing row is served unchanged");
    drop(storage);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The receive-folder table's cap ([MS-OXCSTOR] §2.2.1.4): exactly at the cap
/// is accepted, one past it is a typed error — never a silent drop.
#[tokio::test]
async fn receive_folder_cap_refuses_one_past_the_limit() {
    let storage = mem_storage().await;
    for i in 0..super::MAX_RECEIVE_FOLDER_ROWS {
        storage
            .set_mapi_receive_folder("u@example.com", &format!("class.{i}"), "Class", 1, 1)
            .await
            .expect("at-cap insert");
    }
    // Re-registering an EXISTING class at the cap is still allowed.
    storage
        .set_mapi_receive_folder("u@example.com", "class.0", "Class", 2, 2)
        .await
        .expect("replace at the cap");
    let over = storage
        .set_mapi_receive_folder("u@example.com", "class.overflow", "Class", 1, 1)
        .await;
    assert!(over.is_err(), "one past the cap is refused");
    assert_eq!(
        storage
            .get_mapi_receive_folders("u@example.com")
            .await
            .expect("read")
            .len(),
        super::MAX_RECEIVE_FOLDER_ROWS
    );
    // Insert-if-absent seeding is a no-op for an existing class and still
    // respects the cap for a new one.
    let (explicit, fid, _) = storage
        .insert_mapi_receive_folder_if_absent("u@example.com", "class.0", "Seeded", 9, 9)
        .await
        .expect("existing row");
    assert_eq!((explicit.as_str(), fid), ("Class", 2), "client value wins");
    assert!(
        storage
            .insert_mapi_receive_folder_if_absent("u@example.com", "class.seed", "Seeded", 9, 9)
            .await
            .is_err(),
        "seeding cannot bypass the cap"
    );
    // Even a table already over the cap (legacy data) must accept an UPDATE of
    // an existing class: the cap only refuses a NEW row.
    sqlx::query(
        "INSERT INTO mapi_receive_folder \
            (owner, message_class, explicit_class, folder_id, modified) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )
    .bind("u@example.com")
    .bind("legacy.extra")
    .bind("Class")
    .bind(1i64)
    .bind(1i64)
    .execute(storage.pool())
    .await
    .expect("legacy over-cap row");
    // A READ of a table already over the cap is a typed error, not a silent
    // truncation that would drop a registration.
    assert!(
        storage
            .get_mapi_receive_folders("u@example.com")
            .await
            .is_err(),
        "an over-cap table read fails closed"
    );
    storage
        .set_mapi_receive_folder("u@example.com", "class.1", "Class", 3, 3)
        .await
        .expect("update at over-cap");
}

/// P2-1: `get_item_owner` filters on `server_id` ALONE, and the
/// `UNIQUE(owner, server_id)` index cannot serve that predicate (its
/// leftmost column is `owner`), so before `idx_item_map_server` the query
/// scanned every row of the covering index. Pin the PLAN, not just the
/// result: a dropped index would still answer correctly, only slowly.
#[tokio::test]
async fn item_map_server_index_serves_get_item_owner_as_a_seek() {
    let storage = mem_storage().await;
    let plan = sqlx::query("EXPLAIN QUERY PLAN SELECT owner FROM item_map WHERE server_id = ?1")
        .bind("srv-1")
        .fetch_all(storage.pool())
        .await
        .expect("query plan")
        .iter()
        .map(|row| row.get::<String, _>("detail"))
        .collect::<Vec<_>>();
    assert!(
        plan.iter()
            .any(|step| step.contains("SEARCH item_map") && step.contains("idx_item_map_server")),
        "a server_id-only lookup must seek idx_item_map_server: {plan:?}"
    );

    storage
        .upsert_item_map(
            "owner@example.com",
            "res-1",
            "res-1",
            "srv-1",
            "uid-1",
            "etag-1",
        )
        .await
        .expect("mapping stored");
    assert_eq!(
        storage.get_item_owner("srv-1").await.expect("owner lookup"),
        Some("owner@example.com".to_string())
    );
}

/// A reminder action is keyed by (owner, item, occurrence): a Dismiss is
/// stored as `snooze_until = NULL`, a later Snooze for the same occurrence
/// replaces it in place, another occurrence of the same item is
/// independent, and the listing is owner-scoped.
#[tokio::test]
async fn reminder_state_is_per_occurrence_and_upserts() {
    let storage = mem_storage().await;
    let owner = "reminders@example.com";

    storage
        .set_reminder_state(owner, "item-1", "2026-03-01T08:45:00+00:00", None)
        .await
        .expect("dismiss recorded");
    let rows = storage.list_reminder_state(owner).await.expect("listing");
    assert_eq!(
        rows,
        vec![(
            "item-1".to_string(),
            "2026-03-01T08:45:00+00:00".to_string(),
            None
        )]
    );

    // A snooze of the SAME occurrence replaces the dismissal …
    storage
        .set_reminder_state(
            owner,
            "item-1",
            "2026-03-01T08:45:00+00:00",
            Some("2026-03-01T09:10:00+00:00"),
        )
        .await
        .expect("snooze recorded");
    // … and the next occurrence of the same item is a separate row.
    storage
        .set_reminder_state(owner, "item-1", "2026-03-02T08:45:00+00:00", None)
        .await
        .expect("next occurrence dismissed");
    let mut rows = storage.list_reminder_state(owner).await.expect("listing");
    rows.sort();
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows[0],
        (
            "item-1".to_string(),
            "2026-03-01T08:45:00+00:00".to_string(),
            Some("2026-03-01T09:10:00+00:00".to_string())
        )
    );
    assert_eq!(rows[1].2, None);
    // Another owner sees nothing.
    assert!(
        storage
            .list_reminder_state("other@example.com")
            .await
            .expect("listing")
            .is_empty()
    );
}

async fn journal_len(storage: &Storage, owner: &str) -> usize {
    storage
        .list_journal_since_seq(owner, 0)
        .await
        .expect("journal listing")
        .len()
}

/// The per-scope calendar delivery ledger isolates one SyncKey stream from
/// another: identical `server_id`s under two `scope_id`s are independent, an
/// upsert replaces the recorded ETag, a targeted delete removes one row, and
/// a full clear drops only the named scope.
#[tokio::test]
async fn calendar_delivery_ledger_is_scoped_and_idempotent() {
    let storage = mem_storage().await;
    let owner = "ledger-user@example.com";

    // Same event delivered under two device scopes.
    storage
        .upsert_calendar_delivery(owner, "1::devA", "srv-1", "etagA")
        .await
        .expect("upsert A");
    storage
        .upsert_calendar_delivery(owner, "1::devB", "srv-1", "etagB")
        .await
        .expect("upsert B");

    let a = storage
        .list_calendar_deliveries(owner, "1::devA")
        .await
        .unwrap();
    let b = storage
        .list_calendar_deliveries(owner, "1::devB")
        .await
        .unwrap();
    assert_eq!(a.get("srv-1").map(String::as_str), Some("etagA"));
    assert_eq!(b.get("srv-1").map(String::as_str), Some("etagB"));

    // Re-delivering to A with a new ETag updates only A's row.
    storage
        .upsert_calendar_delivery(owner, "1::devA", "srv-1", "etagA2")
        .await
        .expect("re-upsert A");
    let a2 = storage
        .list_calendar_deliveries(owner, "1::devA")
        .await
        .unwrap();
    assert_eq!(a2.get("srv-1").map(String::as_str), Some("etagA2"));
    assert_eq!(a2.len(), 1, "upsert must not duplicate the row");
    let b2 = storage
        .list_calendar_deliveries(owner, "1::devB")
        .await
        .unwrap();
    assert_eq!(
        b2.get("srv-1").map(String::as_str),
        Some("etagB"),
        "another scope's row is untouched"
    );

    // Targeted delete removes only the named scope's row.
    storage
        .delete_calendar_delivery(owner, "1::devA", "srv-1")
        .await
        .expect("delete A row");
    assert!(
        storage
            .list_calendar_deliveries(owner, "1::devA")
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        storage
            .list_calendar_deliveries(owner, "1::devB")
            .await
            .unwrap()
            .len(),
        1
    );

    // A fresh prime (initial_prime=true) drops B's whole ledger inside the
    // same atomic commit that advances its SyncKey; A's rows are untouched.
    storage
        .upsert_calendar_delivery(owner, "1::devA", "srv-2", "etagA2")
        .await
        .expect("seed A row for isolation check");
    storage
        .commit_calendar_sync(
            owner,
            "1::devB",
            "key-new",
            Some("t"),
            Some(0),
            true,
            &[],
            &[],
        )
        .await
        .expect("prime commit B");
    assert!(
        storage
            .list_calendar_deliveries(owner, "1::devB")
            .await
            .unwrap()
            .is_empty(),
        "a prime must clear the scope's ledger"
    );
    assert_eq!(
        storage
            .list_calendar_deliveries(owner, "1::devA")
            .await
            .unwrap()
            .len(),
        1,
        "another scope's ledger survives B's prime clear"
    );
}

/// A JMAP delivery of an event that already has a REAL CalDAV href must not
/// replace that href's ETag with a JMAP-derived token: the stored ETag is
/// the `If-Match` for an EAS client Change/Delete, and a JMAP hash is
/// meaningless to CalDAV (every conditional request would 412). The token
/// this delivery used belongs in the per-scope ledger, which is what the
/// delta compares.
#[tokio::test]
async fn commit_calendar_sync_keeps_dav_etag_with_its_href() {
    let storage = mem_storage().await;
    let owner = "etag-user@example.com";
    let scope = "1::dev";
    storage
        .upsert_item_map(owner, "dav-href", "dav-href", "srv-1", "uid-1", "dav-etag")
        .await
        .unwrap();

    let deliveries = [CalendarDeliveryWrite {
        server_id: "srv-1",
        resource_href: "jmap://calendar/a/e1",
        uid: "uid-1",
        etag: "jmap-hash",
    }];
    storage
        .commit_calendar_sync(
            owner,
            scope,
            "key-1",
            Some("tok"),
            Some(1),
            false,
            &deliveries,
            &[],
        )
        .await
        .expect("commit");

    let row = storage
        .get_ews_item_by_server_id(owner, "srv-1")
        .await
        .unwrap()
        .expect("row survives");
    assert_eq!(
        row.resource_href, "dav-href",
        "the real DAV href must win over the JMAP pseudo-href"
    );
    assert_eq!(
        row.etag.as_deref(),
        Some("dav-etag"),
        "the ETag must stay paired with the DAV href it belongs to"
    );
    let ledger = storage
        .list_calendar_deliveries(owner, scope)
        .await
        .unwrap();
    assert_eq!(
        ledger.get("srv-1").map(String::as_str),
        Some("jmap-hash"),
        "the delivery's own token is recorded in the scoped ledger"
    );
}

#[tokio::test]
async fn normalize_caldav_path_is_idempotent_and_keeps_encoded_delimiters() {
    // Raw → escaped.
    assert_eq!(
        normalize_caldav_path("/dav/cal/u/My Calendar/"),
        "/dav/cal/u/My%20Calendar"
    );
    // Already escaped → unchanged (no `%` → `%25` double-encoding).
    assert_eq!(
        normalize_caldav_path("/dav/cal/u/My%20Calendar/"),
        "/dav/cal/u/My%20Calendar"
    );
    // An encoded delimiter survives, so a live collection is not mistaken
    // for deleted.
    assert_eq!(
        normalize_caldav_path("/dav/cal/u/Side%2FProject"),
        "/dav/cal/u/Side%2FProject"
    );
    // A bare `%` is still escaped.
    assert_eq!(
        normalize_caldav_path("/dav/cal/u/100%"),
        "/dav/cal/u/100%25"
    );
    // Braces are escaped by every URL parser, so a RAW stored href and an
    // ESCAPED discovered href must normalize to the SAME form.
    assert_eq!(
        normalize_caldav_path("/dav/cal/u/Plan{A}"),
        "/dav/cal/u/Plan%7BA%7D"
    );
    assert_eq!(
        normalize_caldav_path("/dav/cal/u/Plan%7BA%7D"),
        "/dav/cal/u/Plan%7BA%7D"
    );
    // Non-ASCII is UTF-8 percent-encoded, so a RAW stored href and an
    // ESCAPED discovered href normalize to the SAME form — the invariant
    // that keeps a live collection from being mistaken for deleted. (A
    // fully unescaped form would not round-trip `%C3%9C`.)
    assert_eq!(
        normalize_caldav_path("/dav/cal/u/Kalender Ü"),
        "/dav/cal/u/Kalender%20%C3%9C"
    );
    assert_eq!(
        normalize_caldav_path("/dav/cal/u/Kalender%20%C3%9C"),
        "/dav/cal/u/Kalender%20%C3%9C"
    );
}

/// `commit_calendar_sync` writes the delivered ledger rows, the emitted
/// `<Delete>` removals, the new SyncKey + token and the watermark as ONE
/// unit, so the ledger can never advance ahead of the SyncKey the client is
/// told (the P1 fix): after the commit a later Sync sees exactly the state
/// the client was handed.
#[tokio::test]
async fn commit_calendar_sync_records_deliveries_and_sync_key_atomically() {
    let storage = mem_storage().await;
    let owner = "commit-user@example.com";
    let scope = "1::dev";

    // Pre-existing item that this response deletes.
    storage
        .upsert_item_map(owner, "h-old", "h-old", "srv-old", "uid-old", "e0")
        .await
        .unwrap();
    storage
        .upsert_calendar_delivery(owner, scope, "srv-old", "e0")
        .await
        .unwrap();
    storage
        .upsert_calendar_attachment(&crate::attachment::AttachmentRecord {
            id: "att-old".to_string(),
            parent_item_server_id: "srv-old".to_string(),
            owner: owner.to_string(),
            name: "a.txt".to_string(),
            content_type: "text/plain".to_string(),
            content_size: 1,
            content_base64: "YQ==".to_string(),
            is_inline: false,
            content_id: None,
            content_location: None,
            attachment_type: crate::attachment::AttachmentType::File,
            last_modified_time: None,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
        })
        .await
        .unwrap();
    assert_eq!(
        storage
            .get_calendar_attachments_for_item(owner, "srv-old")
            .await
            .unwrap()
            .len(),
        1
    );

    let deliveries = [CalendarDeliveryWrite {
        server_id: "srv-new",
        resource_href: "h-new",
        uid: "uid-new",
        etag: "e1",
    }];
    storage
        .commit_calendar_sync(
            owner,
            scope,
            "key-1",
            Some("tok"),
            Some(42),
            false,
            &deliveries,
            &["srv-old"],
        )
        .await
        .expect("commit");

    assert_eq!(
        storage.get_sync_key(owner, scope).await.unwrap(),
        Some(("key-1".to_string(), Some("tok".to_string())))
    );
    let ledger = storage
        .list_calendar_deliveries(owner, scope)
        .await
        .unwrap();
    assert_eq!(ledger.get("srv-new").map(String::as_str), Some("e1"));
    assert!(
        !ledger.contains_key("srv-old"),
        "the deleted event's ledger row is removed in the same commit"
    );
    let items = storage.list_ews_items(owner, 100, 0).await.unwrap();
    assert!(items.iter().any(|i| i.server_id == "srv-new"));
    assert!(
        !items.iter().any(|i| i.server_id == "srv-old"),
        "the deleted event's item_map row is removed in the same commit"
    );
    assert!(
        storage
            .get_calendar_attachments_for_item(owner, "srv-old")
            .await
            .unwrap()
            .is_empty(),
        "the deleted event's attachment rows are removed in the same commit"
    );

    // The delivery ALSO journals an `op='upsert'` row (the invariant
    // `upsert_item_map` upholds) so every change-detection consumer sees it:
    // `list_changes_since_seq` (Ping, GetItemEstimate) and
    // `list_journal_since_seq` (EWS SyncFolderItems).
    assert!(
        storage
            .list_journal_since_seq(owner, 0)
            .await
            .unwrap()
            .iter()
            .any(|r| r.server_id == "srv-new" && r.op == "upsert"),
        "a delivered event must journal an upsert row (EWS path)"
    );
    assert!(
        storage
            .list_changes_since_seq(owner, 0, 100)
            .await
            .unwrap()
            .iter()
            .any(|i| i.server_id == "srv-new"),
        "a delivered event must journal an upsert row (Ping/GetItemEstimate path)"
    );
    // A held watermark (clipped window) is stored verbatim.
    assert_eq!(
        storage.journal_watermark(owner, scope).await.unwrap(),
        Some(42)
    );

    // A full drain (journal_seq None) instead advances the watermark to the
    // journal head AS OF the commit — covering the just-written delivery
    // row, so the device is not woken by the very rows it delivered.
    storage
        .commit_calendar_sync(owner, scope, "key-2", Some("tok2"), None, false, &[], &[])
        .await
        .expect("full-drain commit");
    assert_eq!(
        storage.journal_watermark(owner, scope).await.unwrap(),
        Some(storage.get_latest_change_seq().await.unwrap())
    );
}

#[tokio::test]
async fn prune_change_journal_removes_rows_below_all_watermarks() {
    let storage = mem_storage().await;
    let owner = "prune-user@example.com";
    for i in 0..5 {
        storage
            .upsert_item_map(
                owner,
                &format!("http://cal/{i}"),
                "calendar/",
                &format!("cal-{i}"),
                &format!("uid-{i}"),
                "e",
            )
            .await
            .expect("journal upsert");
    }
    assert_eq!(journal_len(&storage, owner).await, 5);

    // Oldest device syncs at seq 3; everything at/below it is unreadable.
    storage
        .set_sync_key(owner, "1::device-b", "key-b", Some("seq:3"))
        .await
        .expect("store watermark");
    storage
        .set_sync_key(owner, "1::device-a", "key-a", Some("seq:5"))
        .await
        .expect("store watermark");
    // A non-seq token (JMAP state on the email folder) must not confuse
    // the watermark scan.
    storage
        .set_sync_key(owner, "4::device-a", "key-e", Some("s-1234"))
        .await
        .expect("store JMAP token");

    let removed = storage
        .prune_change_journal(owner)
        .await
        .expect("prune must succeed");
    assert_eq!(removed, 3, "rows 1..=3 are below every device watermark");
    assert_eq!(journal_len(&storage, owner).await, 2);

    // Ids keep advancing — AUTOINCREMENT never reuses pruned ids.
    storage
        .upsert_item_map(owner, "http://cal/9", "calendar/", "cal-9", "uid-9", "e9")
        .await
        .expect("journal upsert");
    assert_eq!(
        storage.get_latest_change_seq().await.expect("head"),
        6,
        "journal ids remain monotonic after pruning"
    );
}

#[tokio::test]
async fn prune_change_journal_without_watermark_keeps_everything() {
    let storage = mem_storage().await;
    let owner = "never-synced@example.com";
    storage
        .upsert_item_map(owner, "http://cal/1", "calendar/", "cal-1", "uid-1", "e1")
        .await
        .expect("journal upsert");
    // Malformed seq-shaped token (no digits) must also block pruning.
    storage
        .set_sync_key(owner, "1::dev", "key", Some("seq:"))
        .await
        .expect("store malformed watermark");
    assert_eq!(
        storage.prune_change_journal(owner).await.expect("prune"),
        0,
        "no usable watermark => full journal retained for restart replay"
    );
    assert_eq!(journal_len(&storage, owner).await, 1);
}

#[tokio::test]
async fn prune_change_journals_only_touches_the_owning_mailbox() {
    let storage = mem_storage().await;
    for i in 0..3 {
        storage
            .upsert_item_map(
                "a@example.com",
                &format!("h{i}a"),
                "calendar/",
                &format!("a-{i}"),
                "u",
                "e",
            )
            .await
            .expect("journal a");
        storage
            .upsert_item_map(
                "b@example.com",
                &format!("h{i}b"),
                "calendar/",
                &format!("b-{i}"),
                "u",
                "e",
            )
            .await
            .expect("journal b");
    }
    storage
        .set_sync_key("a@example.com", "1::dev", "key", Some("seq:100"))
        .await
        .expect("watermark a");
    // b has no watermark: fully retained.
    let removed = storage.prune_change_journals().await.expect("prune all");
    assert_eq!(removed, 3, "only owner a's rows are removable");
    assert_eq!(journal_len(&storage, "b@example.com").await, 3);
}

#[tokio::test]
async fn journal_watermark_combines_seq_token_and_column() {
    let storage = mem_storage().await;
    let owner = "wm-user@example.com";

    // No row at all.
    assert_eq!(
        storage
            .journal_watermark(owner, "1::dev")
            .await
            .expect("watermark query"),
        None
    );

    // Column-only watermark (provider state token — e.g. JMAP query_state).
    storage
        .set_sync_key(owner, "1::dev", "key", Some("query-state-x"))
        .await
        .expect("sync key");
    storage
        .set_journal_watermark(owner, "1::dev", 5)
        .await
        .expect("watermark");
    assert_eq!(
        storage
            .journal_watermark(owner, "1::dev")
            .await
            .expect("watermark query"),
        Some(5)
    );

    // Both present: the higher value wins (a stale seq token must not
    // resurrect already-journaled rows).
    storage
        .set_sync_key(owner, "1::dev", "key2", Some("seq:3"))
        .await
        .expect("sync key");
    assert_eq!(
        storage
            .journal_watermark(owner, "1::dev")
            .await
            .expect("watermark query"),
        Some(5)
    );
    // And seq tokens still count when higher than the column.
    storage
        .set_sync_key(owner, "1::dev", "key3", Some("seq:9"))
        .await
        .expect("sync key");
    assert_eq!(
        storage
            .journal_watermark(owner, "1::dev")
            .await
            .expect("watermark query"),
        Some(9)
    );
}

/// §16: pruning records the deleted floor per owner, and a sync resuming
/// from below it is detected as stale (its delta window is gone). A
/// watermark at exactly the floor is intact; the recorded floor only ever
/// advances.
#[tokio::test]
async fn prune_records_floor_and_detects_stale_windows() {
    let storage = mem_storage().await;
    let owner = "stale-wm@example.com";
    for i in 0..5 {
        storage
            .upsert_item_map(
                owner,
                &format!("http://cal/{i}"),
                "calendar/",
                &format!("cal-{i}"),
                &format!("uid-{i}"),
                "e",
            )
            .await
            .expect("journal upsert");
    }

    // Nothing pruned yet: every position is replayable.
    assert_eq!(storage.pruned_through(owner).await.expect("floor"), 0);
    assert!(
        !storage
            .journal_window_stale(owner, 0)
            .await
            .expect("stale check")
    );

    // Oldest device syncs at seq 3; everything at/below it is pruned.
    storage
        .set_sync_key(owner, "1::dev", "key", Some("seq:3"))
        .await
        .expect("watermark");
    assert_eq!(storage.prune_change_journal(owner).await.expect("prune"), 3);
    assert_eq!(
        storage.pruned_through(owner).await.expect("floor"),
        3,
        "the deleted floor is recorded"
    );

    // A watermark below the floor can no longer reconstruct its delta.
    assert!(
        storage
            .journal_window_stale(owner, 0)
            .await
            .expect("stale check"),
        "seq 0 is below the pruned floor"
    );
    assert!(
        storage
            .journal_window_stale(owner, 2)
            .await
            .expect("stale check"),
        "seq 2 is below the pruned floor"
    );
    // Exactly at the floor the window is intact (rows > floor remain).
    assert!(
        !storage
            .journal_window_stale(owner, 3)
            .await
            .expect("stale check")
    );
    assert!(
        !storage
            .journal_window_stale(owner, 9)
            .await
            .expect("stale check")
    );

    // A later, LOWER-but-positive floor (a fresh device syncing from a low
    // position) must not erase the recorded high-water mark. A `seq:0`
    // watermark would make the second prune's floor 0 and never exercise
    // the `MAX` conflict update, so use a positive value strictly below 3.
    storage
        .set_sync_key(owner, "2::fresh", "k2", Some("seq:1"))
        .await
        .expect("fresh watermark");
    // Rows at id <= 1 were already removed by the first prune, so this one
    // deletes nothing new; the floor upsert still runs and must not lower
    // the recorded high-water mark.
    assert_eq!(
        storage
            .prune_change_journal(owner)
            .await
            .expect("prune again"),
        0,
        "the second prune has no new rows to remove"
    );
    assert_eq!(
        storage.pruned_through(owner).await.expect("floor"),
        3,
        "the recorded floor is monotonic under a lower positive floor"
    );
    assert!(
        storage
            .journal_window_stale(owner, 1)
            .await
            .expect("stale check"),
        "seq 1 is still below the retained floor of 3"
    );
}

/// §16: pruning that cannot run (no watermark) must not fabricate a floor;
/// the full journal stays replayable and no window is reported stale.
#[tokio::test]
async fn prune_without_watermark_leaves_floor_unset() {
    let storage = mem_storage().await;
    let owner = "no-wm@example.com";
    storage
        .upsert_item_map(owner, "http://cal/1", "calendar/", "cal-1", "uid-1", "e1")
        .await
        .expect("journal upsert");
    assert_eq!(storage.prune_change_journal(owner).await.expect("prune"), 0);
    assert_eq!(storage.pruned_through(owner).await.expect("floor"), 0);
    assert!(
        !storage
            .journal_window_stale(owner, 0)
            .await
            .expect("stale check"),
        "nothing pruned => nothing stale"
    );
}

#[tokio::test]
async fn prune_respects_journal_seq_column_watermarks() {
    let storage = mem_storage().await;
    let owner = "col-wm@example.com";
    for i in 0..4 {
        storage
            .upsert_item_map(
                owner,
                &format!("http://cal/{i}"),
                "calendar/",
                &format!("cal-{i}"),
                &format!("uid-{i}"),
                "e",
            )
            .await
            .expect("journal upsert");
    }
    // Provider-state token plus a column watermark at 2: rows 1..=2 are
    // unreachable and prunable even though no `seq:` token exists.
    storage
        .set_sync_key(owner, "1::dev", "key", Some("jmap-query-state"))
        .await
        .expect("sync key");
    storage
        .set_journal_watermark(owner, "1::dev", 2)
        .await
        .expect("watermark");
    assert_eq!(storage.prune_change_journal(owner).await.expect("prune"), 2);
    assert_eq!(journal_len(&storage, owner).await, 2);
}

/// §16: the conditional cursor clear only removes the exact cursor it was
/// asked to abandon; a cursor advanced (or replaced by a new prime) in the
/// meantime is left intact, so a concurrent prime's continuation window is
/// never dropped by a stale-watermark guard.
#[tokio::test]
async fn clear_local_sync_cursor_if_is_compare_and_set() {
    let storage = mem_storage().await;
    let owner = "cas-cursor@example.com";
    let coll = "3::dev";
    storage
        .set_local_sync_cursor(owner, coll, "task-010", 7)
        .await
        .expect("persist cursor");

    // A mismatch (stale observed key) leaves the cursor untouched.
    storage
        .clear_local_sync_cursor_if(owner, coll, "task-005", 7)
        .await
        .expect("conditional clear");
    assert_eq!(
        storage
            .get_local_sync_cursor(owner, coll)
            .await
            .expect("read"),
        Some(("task-010".to_string(), 7)),
        "a stale expected key must not clear a newer cursor"
    );
    // A mismatch on base_seq also leaves it intact.
    storage
        .clear_local_sync_cursor_if(owner, coll, "task-010", 6)
        .await
        .expect("conditional clear");
    assert!(
        storage
            .get_local_sync_cursor(owner, coll)
            .await
            .expect("read")
            .is_some(),
        "a stale expected base_seq must not clear the cursor"
    );
    // An exact match clears it.
    storage
        .clear_local_sync_cursor_if(owner, coll, "task-010", 7)
        .await
        .expect("conditional clear");
    assert!(
        storage
            .get_local_sync_cursor(owner, coll)
            .await
            .expect("read")
            .is_none(),
        "an exact match must clear the cursor"
    );
}

/// §16: the keyset enumeration used to re-prime a pruned client lists live
/// `item_map` rows in server_id order, strictly after the cursor, bounded
/// by the limit.
#[tokio::test]
async fn list_changes_after_server_id_paginates_live_set() {
    let storage = mem_storage().await;
    let owner = "keyset@example.com";
    for id in ["a", "b", "c", "d"] {
        storage
            .upsert_item_map(
                owner,
                &format!("http://cal/{id}"),
                "calendar/",
                id,
                &format!("uid-{id}"),
                "e",
            )
            .await
            .expect("upsert");
    }
    let all = storage
        .list_changes_after_server_id(owner, None, 10)
        .await
        .expect("list");
    let ids: Vec<&str> = all.iter().map(|r| r.server_id.as_str()).collect();
    assert_eq!(ids, ["a", "b", "c", "d"], "server_id ASC order");

    let page = storage
        .list_changes_after_server_id(owner, Some("b"), 10)
        .await
        .expect("list");
    let ids: Vec<&str> = page.iter().map(|r| r.server_id.as_str()).collect();
    assert_eq!(ids, ["c", "d"], "strictly after the cursor");

    let limited = storage
        .list_changes_after_server_id(owner, None, 2)
        .await
        .expect("list");
    let ids: Vec<&str> = limited.iter().map(|r| r.server_id.as_str()).collect();
    assert_eq!(ids, ["a", "b"], "bounded by the limit");
}

#[tokio::test]
async fn local_sync_cursor_roundtrips_base_seq() {
    // Continuation windows read the journal base captured when the
    // initial sync started, so the cursor must persist and return it.
    let storage = mem_storage().await;
    let owner = "cursor-base@example.com";
    let coll = "7::dev";
    assert!(
        storage
            .get_local_sync_cursor(owner, coll)
            .await
            .expect("cursor read")
            .is_none()
    );
    storage
        .set_local_sync_cursor(owner, coll, "task-003", 42)
        .await
        .expect("cursor write");
    assert_eq!(
        storage
            .get_local_sync_cursor(owner, coll)
            .await
            .expect("cursor read"),
        Some(("task-003".to_string(), 42))
    );
    // Re-pointing the keyset cursor keeps updating base_seq atomically.
    storage
        .set_local_sync_cursor(owner, coll, "task-007", 42)
        .await
        .expect("cursor update");
    assert_eq!(
        storage
            .get_local_sync_cursor(owner, coll)
            .await
            .expect("cursor read"),
        Some(("task-007".to_string(), 42))
    );
    storage
        .clear_local_sync_cursor(owner, coll)
        .await
        .expect("cursor clear");
    assert!(
        storage
            .get_local_sync_cursor(owner, coll)
            .await
            .expect("cursor read")
            .is_none()
    );
}

#[tokio::test]
async fn list_tasks_after_honors_limit_for_windowed_fetch() {
    // The continuation window asks for window + 1 rows to detect
    // <MoreAvailable/>; the storage layer must honor the bound instead of
    // loading the whole remaining set.
    let storage = mem_storage().await;
    let owner = "keyset-limit@example.com";
    for i in 0..5 {
        storage
            .upsert_task(
                owner,
                &format!("task-{i:03}"),
                &TaskFields {
                    subject: Some(&format!("Task {i}")),
                    ..Default::default()
                },
            )
            .await
            .expect("seed task");
    }

    let from_start = storage
        .list_tasks_after(owner, None, 3)
        .await
        .expect("keyset query");
    assert_eq!(from_start.len(), 3);
    assert_eq!(from_start[0].server_id, "task-000");
    assert_eq!(from_start[2].server_id, "task-002");

    let resumed = storage
        .list_tasks_after(owner, Some("task-002"), 3)
        .await
        .expect("keyset query");
    assert_eq!(resumed.len(), 2, "only the remaining rows exist");
    assert_eq!(resumed[0].server_id, "task-003");

    let exact = storage
        .list_tasks_after(owner, None, 5)
        .await
        .expect("keyset query");
    assert_eq!(exact.len(), 5, "a limit past the set size returns all rows");

    let oversized = storage
        .list_tasks_after(owner, None, 10)
        .await
        .expect("keyset query");
    assert_eq!(oversized.len(), 5);
}

#[tokio::test]
async fn init_schema_migrates_pre_base_seq_cursors() {
    // Databases created before the base_seq column carried windowed
    // initial-sync cursors without the journal base; opening them must
    // add the column (defaulting legacy rows to 0) and keep them usable.
    let dir = std::env::temp_dir().join(format!(
        "gateway-storage-cursor-migrate-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let db = dir.join("gateway.db");
    let url = format!("sqlite://{}?mode=rwc", db.display());

    // Pre-create local_sync_cursor in its pre-migration shape.
    {
        let pool = sqlx::SqlitePool::connect(&url).await.expect("raw pool");
        sqlx::query(
            "CREATE TABLE local_sync_cursor (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    owner TEXT NOT NULL,
                    collection_id TEXT NOT NULL,
                    last_key TEXT NOT NULL,
                    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                    UNIQUE(owner, collection_id)
                )",
        )
        .execute(&pool)
        .await
        .expect("legacy cursor table");
        sqlx::query(
                "INSERT INTO local_sync_cursor (owner, collection_id, last_key) VALUES ('o', '7::dev', 'task-042')",
            )
            .execute(&pool)
            .await
            .expect("legacy cursor row");
        pool.close().await;
    }

    let storage = Storage::new(&url).await.expect("open db");
    storage.init_schema().await.expect("schema init migrates");
    // Running init twice must be safe (column now present).
    storage.init_schema().await.expect("re-init idempotent");
    assert_eq!(
        storage
            .get_local_sync_cursor("o", "7::dev")
            .await
            .expect("cursor after migration"),
        Some(("task-042".to_string(), 0)),
        "legacy cursor rows survive with the base_seq default"
    );
    // The migrated cursor stays fully functional.
    storage
        .set_local_sync_cursor("o", "7::dev", "task-050", 9)
        .await
        .expect("cursor update after migration");
    assert_eq!(
        storage
            .get_local_sync_cursor("o", "7::dev")
            .await
            .expect("cursor read"),
        Some(("task-050".to_string(), 9))
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn init_schema_migrates_pre_journal_seq_databases() {
    let dir =
        std::env::temp_dir().join(format!("gateway-storage-migrate-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let db = dir.join("gateway.db");
    let url = format!("sqlite://{}?mode=rwc", db.display());

    // Pre-create sync_state in its pre-migration shape (no journal_seq).
    {
        let pool = sqlx::SqlitePool::connect(&url).await.expect("raw pool");
        sqlx::query(
            "CREATE TABLE sync_state (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    owner TEXT NOT NULL,
                    collection_id TEXT NOT NULL,
                    sync_key TEXT NOT NULL,
                    token TEXT,
                    protocol_version TEXT DEFAULT '16.1',
                    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                    UNIQUE(owner, collection_id)
                )",
        )
        .execute(&pool)
        .await
        .expect("legacy table");
        sqlx::query(
                "INSERT INTO sync_state (owner, collection_id, sync_key, token) VALUES ('o', 'c', 'k', 'seq:4')",
            )
            .execute(&pool)
            .await
            .expect("legacy row");
        pool.close().await;
    }

    let storage = Storage::new(&url).await.expect("open db");
    storage.init_schema().await.expect("schema init migrates");
    // Running init twice must be safe (column now present).
    storage.init_schema().await.expect("re-init idempotent");
    assert_eq!(
        storage
            .journal_watermark("o", "c")
            .await
            .expect("watermark after migration"),
        Some(4),
        "existing rows survive the migration"
    );
    storage
        .set_journal_watermark("o", "c", 7)
        .await
        .expect("watermark after migration");
    assert_eq!(
        storage
            .journal_watermark("o", "c")
            .await
            .expect("watermark after migration"),
        Some(7)
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn init_schema_migrates_pre_backend_task_note_columns() {
    let dir = std::env::temp_dir().join(format!(
        "gateway-storage-tasknote-migrate-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let db = dir.join("gateway.db");
    let url = format!("sqlite://{}?mode=rwc", db.display());

    // Pre-create task_map/note_map in their true pre-§15 shape (the DDL as
    // it stood before this PR): every projected column present, but no
    // caldav_href/etag/uid. The href/uid indexes must NOT be declared as
    // top-level CREATE INDEX statements in the schema file, or schema
    // execution would abort with "no such column" here before the ALTERs.
    {
        let pool = sqlx::SqlitePool::connect(&url).await.expect("raw pool");
        sqlx::query(
            "CREATE TABLE task_map (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    owner TEXT NOT NULL,
                    server_id TEXT NOT NULL,
                    subject TEXT,
                    importance INTEGER,
                    sensitivity INTEGER,
                    start_date TEXT,
                    due_date TEXT,
                    utc_start_date TEXT,
                    utc_due_date TEXT,
                    complete INTEGER NOT NULL DEFAULT 0,
                    date_completed TEXT,
                    reminder_set INTEGER NOT NULL DEFAULT 0,
                    reminder_time TEXT,
                    categories TEXT,
                    body TEXT,
                    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                    UNIQUE(owner, server_id)
                )",
        )
        .execute(&pool)
        .await
        .expect("legacy task_map");
        sqlx::query(
            "CREATE TABLE note_map (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    owner TEXT NOT NULL,
                    server_id TEXT NOT NULL,
                    subject TEXT,
                    message_class TEXT,
                    body TEXT,
                    categories TEXT,
                    last_modified_date TEXT,
                    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                    UNIQUE(owner, server_id)
                )",
        )
        .execute(&pool)
        .await
        .expect("legacy note_map");
        for table in ["task_map", "note_map"] {
            sqlx::query(&format!(
                "INSERT INTO {table} (owner, server_id, subject) VALUES ('o', 's-1', 'legacy')"
            ))
            .execute(&pool)
            .await
            .expect("legacy row");
        }
        pool.close().await;
    }

    let storage = Storage::new(&url).await.expect("open db");
    storage.init_schema().await.expect("schema init migrates");
    // Running init twice must be safe (columns now present).
    storage.init_schema().await.expect("re-init idempotent");

    // The three backend-identity columns now exist and the legacy row
    // survives with NULL identity (pushed by the first reconcile).
    let task = storage
        .get_task("o", "s-1")
        .await
        .expect("task read")
        .expect("legacy task survives");
    assert!(task.caldav_href.is_none());
    assert!(task.etag.is_none());
    assert!(task.uid.is_none());
    let note = storage
        .get_note("o", "s-1")
        .await
        .expect("note read")
        .expect("legacy note survives");
    assert!(note.caldav_href.is_none());

    // The href/uid indexes exist on both tables.
    for table in ["task_map", "note_map"] {
        let indexes: Vec<String> = sqlx::query(&format!("PRAGMA index_list({table})"))
            .fetch_all(storage.pool())
            .await
            .expect("index list")
            .iter()
            .map(|row| row.get::<String, _>("name"))
            .collect();
        assert!(
            indexes.iter().any(|n| n == &format!("idx_{table}_href")),
            "{table} must have the href index: {indexes:?}"
        );
        assert!(
            indexes.iter().any(|n| n == &format!("idx_{table}_uid")),
            "{table} must have the uid index: {indexes:?}"
        );
    }
    std::fs::remove_dir_all(&dir).ok();
}

/// A database created before the per-scope calendar delivery ledger existed
/// must gain `calendar_delivery_map` on the next `init_schema` (the table is
/// declared with `CREATE TABLE IF NOT EXISTS`, so it is created on any open
/// that lacks it), and the re-init must stay idempotent.
#[tokio::test]
async fn init_schema_adds_calendar_delivery_map_to_legacy_db() {
    let dir =
        std::env::temp_dir().join(format!("gateway-storage-migrate-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let db = dir.join("gateway.db");
    let url = format!("sqlite://{}?mode=rwc", db.display());

    // Pre-create just `item_map` (a pre-ledger database shape) with a row.
    {
        let pool = sqlx::SqlitePool::connect(&url).await.expect("raw pool");
        sqlx::query(
            "CREATE TABLE item_map (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    owner TEXT NOT NULL,
                    caldav_href TEXT,
                    resource_href TEXT NOT NULL,
                    server_id TEXT NOT NULL,
                    uid TEXT,
                    etag TEXT,
                    instance_id TEXT,
                    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                    UNIQUE(owner, server_id)
                )",
        )
        .execute(&pool)
        .await
        .expect("legacy item_map");
        sqlx::query(
            "INSERT INTO item_map (owner, resource_href, server_id) VALUES ('o', 'href', 'srv-1')",
        )
        .execute(&pool)
        .await
        .expect("legacy row");
        pool.close().await;
    }

    let storage = Storage::new(&url).await.expect("open db");
    storage.init_schema().await.expect("schema init migrates");
    storage.init_schema().await.expect("re-init idempotent");

    // The ledger table now exists and is usable; the legacy item_map row
    // survives untouched.
    storage
        .upsert_calendar_delivery("o", "1::dev", "srv-1", "etag")
        .await
        .expect("ledger usable after migration");
    assert_eq!(
        storage
            .list_calendar_deliveries("o", "1::dev")
            .await
            .expect("ledger read")
            .get("srv-1")
            .map(String::as_str),
        Some("etag")
    );
    assert!(
        storage
            .get_ews_item_by_server_id("o", "srv-1")
            .await
            .expect("item read")
            .is_some(),
        "the pre-existing item_map row must survive the migration"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// A database created before `pending_folder_prune` existed must gain the
/// table on `init_schema` (CREATE TABLE IF NOT EXISTS), be re-initialisable
/// idempotently, and have the deferred-prune API usable afterwards.
#[tokio::test]
async fn init_schema_adds_pending_folder_prune_to_legacy_db() {
    let dir = std::env::temp_dir().join(format!(
        "gateway-storage-prune-migrate-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let db = dir.join("gateway.db");
    let url = format!("sqlite://{}?mode=rwc", db.display());

    // Pre-create just `folder_map` (a pre-v13 database shape) with a row.
    {
        let pool = sqlx::SqlitePool::connect(&url).await.expect("raw pool");
        sqlx::query(
            "CREATE TABLE folder_map (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    owner TEXT NOT NULL,
                    server_id TEXT NOT NULL,
                    parent_id TEXT NOT NULL DEFAULT '0',
                    display_name TEXT NOT NULL,
                    folder_type INTEGER NOT NULL DEFAULT 12,
                    backend_kind TEXT NOT NULL DEFAULT 'jmap',
                    backend_id TEXT NOT NULL,
                    created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                    UNIQUE(owner, server_id)
                )",
        )
        .execute(&pool)
        .await
        .expect("legacy folder_map");
        sqlx::query(
            "INSERT INTO folder_map (owner, server_id, display_name, backend_id) \
                 VALUES ('o', 'mb-1', 'Legacy', 'mb-1')",
        )
        .execute(&pool)
        .await
        .expect("legacy row");
        pool.close().await;
    }

    let storage = Storage::new(&url).await.expect("open db");
    storage.init_schema().await.expect("schema init migrates");
    storage.init_schema().await.expect("re-init idempotent");

    // The deferred-prune API is usable and the legacy mapping survives.
    storage
        .record_pending_folder_prunes("o", &["mb-1".to_string()])
        .await
        .expect("record after migration");
    assert_eq!(
        storage
            .list_pending_folder_prunes("o")
            .await
            .expect("list after migration"),
        vec!["mb-1".to_string()]
    );
    assert_eq!(
        storage
            .reconcile_pending_folder_prunes(
                "o",
                &["mb-1".to_string()],
                &std::collections::HashSet::new()
            )
            .await
            .expect("drain after migration"),
        1
    );
    assert!(
        storage
            .get_folder("o", "mb-1")
            .await
            .expect("folder read")
            .is_none(),
        "the drained prune must remove the legacy mapping row"
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn email_keyword_baseline_rows_roundtrip_and_scan_position() {
    let storage = Storage::new("sqlite::memory:").await.expect("open db");
    storage.init_schema().await.expect("schema init");
    let owner = "u@example.com";
    let coll = "2::dev-1";

    // No rows yet: baseline absent, position starts at 0.
    assert!(
        storage
            .get_email_keyword_baseline(owner, coll)
            .await
            .expect("baseline read")
            .is_none()
    );
    assert_eq!(
        storage
            .get_email_keyword_scan_position(owner, coll)
            .await
            .expect("position read"),
        0
    );

    // Incremental upserts land as one row per message.
    storage
        .upsert_email_keyword(owner, coll, "m1", &["$seen".to_string()])
        .await
        .expect("upsert m1");
    storage
        .upsert_email_keyword(owner, coll, "m2", &[])
        .await
        .expect("upsert m2");
    assert_eq!(
        storage
            .get_email_keyword(owner, coll, "m1")
            .await
            .expect("get m1"),
        Some(vec!["$seen".to_string()])
    );
    // Upsert replaces rather than duplicating.
    storage
        .upsert_email_keyword(
            owner,
            coll,
            "m1",
            &["$seen".to_string(), "$flagged".to_string()],
        )
        .await
        .expect("re-upsert m1");
    assert_eq!(
        storage
            .get_email_keyword(owner, coll, "m1")
            .await
            .expect("get m1 again"),
        Some(vec!["$seen".to_string(), "$flagged".to_string()])
    );

    // The JSON baseline view assembles the per-message rows.
    let json = storage
        .get_email_keyword_baseline(owner, coll)
        .await
        .expect("baseline read")
        .expect("baseline present");
    let map: std::collections::BTreeMap<String, Vec<String>> =
        serde_json::from_str(&json).expect("baseline json");
    assert_eq!(map.len(), 2);
    assert_eq!(
        map.get("m1").map(Vec::as_slice),
        Some(["$seen".to_string(), "$flagged".to_string()].as_slice())
    );

    // Whole-baseline replace clears dropped ids.
    storage
        .set_email_keyword_baseline(owner, coll, "{\"m3\":[\"$seen\"]}")
        .await
        .expect("replace baseline");
    assert!(
        storage
            .get_email_keyword(owner, coll, "m1")
            .await
            .expect("get m1 after replace")
            .is_none()
    );
    assert_eq!(
        storage
            .get_email_keyword(owner, coll, "m3")
            .await
            .expect("get m3"),
        Some(vec!["$seen".to_string()])
    );

    // Incremental delete drops a single row.
    storage
        .delete_email_keyword(owner, coll, "m3")
        .await
        .expect("delete m3");
    assert!(
        storage
            .get_email_keyword(owner, coll, "m3")
            .await
            .expect("get m3 after delete")
            .is_none()
    );

    // The rotating scan position round-trips and is collection-scoped.
    storage
        .set_email_keyword_scan_position(owner, coll, 1500)
        .await
        .expect("set position");
    assert_eq!(
        storage
            .get_email_keyword_scan_position(owner, coll)
            .await
            .expect("position read"),
        1500
    );
    assert_eq!(
        storage
            .get_email_keyword_scan_position(owner, "2::dev-2")
            .await
            .expect("other collection position"),
        0,
        "scan position is scoped per collection"
    );
}

/// A decode failure on a baseline row is a READ ERROR, not a missing row:
/// `get_email_keyword` must return `Err`, so the caller cannot mistake it
/// for "no baseline yet" and swallow a flag change.
#[tokio::test]
async fn get_email_keyword_propagates_decode_errors() {
    let storage = mem_storage().await;
    let owner = "decode@example.com";
    let coll = "2::dev-1";
    // A BLOB in the TEXT-affinity column cannot decode as `String`; SQLite
    // preserves BLOBs, so this reliably triggers the decode error.
    sqlx::query(
        "INSERT INTO email_keyword_baseline (owner, collection_id, email_id, keywords_json) \
             VALUES (?1, ?2, 'm1', x'00ff')",
    )
    .bind(owner)
    .bind(coll)
    .execute(storage.pool())
    .await
    .expect("seed blob row");
    assert!(
        storage.get_email_keyword(owner, coll, "m1").await.is_err(),
        "a decode failure must surface as Err, never a missing row"
    );
}

/// A row whose `keywords_json` is valid TEXT but not valid JSON is a READ
/// ERROR too: treating it as `None` would re-capture the live keywords and
/// silently swallow a flag-only change.
#[tokio::test]
async fn get_email_keyword_propagates_malformed_json() {
    let storage = mem_storage().await;
    let owner = "malformed@example.com";
    let coll = "2::dev-1";
    sqlx::query(
        "INSERT INTO email_keyword_baseline (owner, collection_id, email_id, keywords_json) \
             VALUES (?1, ?2, 'm1', 'not json')",
    )
    .bind(owner)
    .bind(coll)
    .execute(storage.pool())
    .await
    .expect("seed malformed row");
    assert!(
        storage.get_email_keyword(owner, coll, "m1").await.is_err(),
        "malformed baseline JSON must surface as Err, never a missing row"
    );
}

/// `upsert_folder_journaled` writes the folder mapping AND its
/// folder-hierarchy journal row in ONE transaction, so an already-primed
/// FolderSync can always learn about a create/rename. The atomic
/// `delete_folders_journaled` mirrors this for deletes.
#[tokio::test]
async fn folder_mutations_journal_atomically_with_the_mapping() {
    let storage = mem_storage().await;
    let owner = "folders@example.com";

    storage
        .upsert_folder_journaled(
            FolderUpsertParams {
                owner,
                server_id: "mb-1",
                parent_id: "0",
                display_name: "Inbox sub",
                folder_type: 1,
                backend_kind: "jmap",
                backend_id: "mb-1",
            },
            "folder-add",
        )
        .await
        .expect("journaled upsert");
    let row = storage
        .get_folder(owner, "mb-1")
        .await
        .expect("get folder")
        .expect("folder row present");
    assert_eq!(row.display_name, "Inbox sub");
    let journal = storage
        .list_folder_journal_since(owner, 0, i64::MAX)
        .await
        .expect("folder journal");
    assert_eq!(journal.len(), 1, "one folder-add journal row");
    assert_eq!(journal[0].op, "folder-add");
    assert_eq!(journal[0].server_id, "mb-1");

    // A rename journals a folder-update row alongside the mapping rewrite.
    storage
        .upsert_folder_journaled(
            FolderUpsertParams {
                owner,
                server_id: "mb-1",
                parent_id: "0",
                display_name: "Renamed",
                folder_type: 1,
                backend_kind: "jmap",
                backend_id: "mb-1",
            },
            "folder-update",
        )
        .await
        .expect("journaled update");
    assert_eq!(
        storage
            .get_folder(owner, "mb-1")
            .await
            .expect("get folder")
            .expect("folder row")
            .display_name,
        "Renamed"
    );
    let journal = storage
        .list_folder_journal_since(owner, 0, i64::MAX)
        .await
        .expect("folder journal");
    assert_eq!(journal.len(), 2);
    assert_eq!(journal[1].op, "folder-update");

    // The atomic delete removes the mapping AND journals every removed id.
    storage
        .delete_folders_journaled(owner, &["mb-1".to_string()])
        .await
        .expect("journaled delete");
    assert!(
        storage
            .get_folder(owner, "mb-1")
            .await
            .expect("get folder")
            .is_none(),
        "the mapping is gone"
    );
    let journal = storage
        .list_folder_journal_since(owner, 0, i64::MAX)
        .await
        .expect("folder journal");
    assert_eq!(journal.len(), 3);
    assert_eq!(journal[2].op, "folder-delete");
    assert_eq!(journal[2].server_id, "mb-1");
}

/// If the journal insert fails the WHOLE transaction must roll back: the
/// mapping is not written and the caller sees an error, so a mutation can
/// never be acknowledged without a durable journal row an already-primed
/// device can learn about. A regression that wrote the mapping first (or
/// outside the transaction) would leave the row behind and pass a
/// happy-path-only test.
#[tokio::test]
async fn upsert_folder_journaled_rolls_back_mapping_when_journal_insert_fails() {
    let storage = mem_storage().await;
    let owner = "rollback@example.com";
    // Force every `change_journal` insert to abort, so the journal half of
    // the transaction fails after the `folder_map` upsert has run.
    sqlx::query(
        "CREATE TRIGGER fail_folder_journal BEFORE INSERT ON change_journal \
             BEGIN SELECT RAISE(ABORT, 'journal insert refused'); END",
    )
    .execute(storage.pool())
    .await
    .expect("install failing trigger");

    let err = storage
        .upsert_folder_journaled(
            FolderUpsertParams {
                owner,
                server_id: "mb-1",
                parent_id: "0",
                display_name: "Rollback",
                folder_type: 12,
                backend_kind: "jmap",
                backend_id: "mb-1",
            },
            "folder-add",
        )
        .await;
    assert!(err.is_err(), "a failed journal insert must surface as Err");
    assert!(
        storage
            .get_folder(owner, "mb-1")
            .await
            .expect("get folder")
            .is_none(),
        "the mapping must roll back with the failed journal insert"
    );
    assert!(
        storage
            .list_folder_journal_since(owner, 0, i64::MAX)
            .await
            .expect("folder journal")
            .is_empty(),
        "no journal row may survive a rolled-back mutation"
    );
}

#[tokio::test]
async fn init_schema_migrates_pre_bounded_keyword_baseline() {
    // Databases created before the bounded flag scan stored the keyword
    // baseline as one JSON blob per collection (`baseline_json`). Opening
    // them must reshape the table to one row per message and expand each
    // stored map, so the delta's per-id upsert path works afterwards.
    let dir = std::env::temp_dir().join(format!(
        "gateway-storage-keyword-migrate-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let db = dir.join("gateway.db");
    let url = format!("sqlite://{}?mode=rwc", db.display());

    {
        let pool = sqlx::SqlitePool::connect(&url).await.expect("raw pool");
        sqlx::query(
            "CREATE TABLE email_keyword_baseline (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    owner TEXT NOT NULL,
                    collection_id TEXT NOT NULL,
                    baseline_json TEXT NOT NULL,
                    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                    UNIQUE(owner, collection_id)
                )",
        )
        .execute(&pool)
        .await
        .expect("legacy baseline table");
        sqlx::query(
            "INSERT INTO email_keyword_baseline (owner, collection_id, baseline_json)
                 VALUES ('o@example.com', '2::dev-1', '{\"m1\":[\"$seen\"],\"m2\":[]}')",
        )
        .execute(&pool)
        .await
        .expect("legacy baseline row");
        pool.close().await;
    }

    let storage = Storage::new(&url).await.expect("open db");
    storage.init_schema().await.expect("schema init migrates");
    storage.init_schema().await.expect("re-init idempotent");

    // The legacy map expanded into per-message rows.
    assert_eq!(
        storage
            .get_email_keyword("o@example.com", "2::dev-1", "m1")
            .await
            .expect("get m1"),
        Some(vec!["$seen".to_string()])
    );
    assert_eq!(
        storage
            .get_email_keyword("o@example.com", "2::dev-1", "m2")
            .await
            .expect("get m2"),
        Some(Vec::<String>::new())
    );
    // The new per-id upsert path works on the migrated table.
    storage
        .upsert_email_keyword("o@example.com", "2::dev-1", "m3", &["$flagged".to_string()])
        .await
        .expect("upsert after migration");
    assert_eq!(
        storage
            .get_email_keyword("o@example.com", "2::dev-1", "m3")
            .await
            .expect("get m3"),
        Some(vec!["$flagged".to_string()])
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn change_journal_survives_reopen_for_restart_replay() {
    let dir =
        std::env::temp_dir().join(format!("gateway-storage-restart-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let db = dir.join("gateway.db");
    let url = format!("sqlite://{}?mode=rwc", db.display());
    let owner = "restart-user@example.com";

    {
        let storage = Storage::new(&url).await.expect("open db");
        storage.init_schema().await.expect("schema init");
        storage
            .upsert_item_map(owner, "http://cal/1", "calendar/", "cal-1", "uid-1", "e1")
            .await
            .expect("journal upsert");
        storage
            .add_delete_tombstone(owner, "cal-0")
            .await
            .expect("journal delete");
        // Watermark before any journal row: on restart the full state
        // must replay above it.
        storage
            .set_sync_key(owner, "1::dev", "key", Some("seq:0"))
            .await
            .expect("watermark");
    }

    // Simulated container restart: reopen the same database file and
    // replay the journal from the persisted watermark.
    {
        let storage = Storage::new(&url).await.expect("reopen db");
        storage.init_schema().await.expect("schema idempotent");
        assert_eq!(
            storage.get_latest_change_seq().await.expect("head"),
            2,
            "journal ids persist across restart"
        );
        let upserts = storage
            .list_changes_since_seq(owner, 0, 1000)
            .await
            .expect("replay upserts");
        assert_eq!(upserts.len(), 1, "rows after the watermark replay");
        let deletes = storage
            .list_deleted_since_seq(owner, 0)
            .await
            .expect("replay deletes");
        assert_eq!(deletes.len(), 1, "tombstones after the watermark replay");

        storage
            .prune_change_journals()
            .await
            .expect("prune after restart");
        assert_eq!(
            storage.get_latest_change_seq().await.expect("head"),
            2,
            "pruning keeps ids monotonic after restart"
        );
    }

    std::fs::remove_dir_all(&dir).ok();
}

/// [MS-ASCMD] §2.2.1.11 duplicate-RSVP idempotence substrate: the store
/// keys on (owner, uid, instance_key) so a whole-series response and
/// per-instance responses for the same meeting coexist, a repeated
/// decision reads back equal, and a changed decision overwrites. The
/// recorded row also carries the REQUEST SEQUENCE the REPLY answered
/// (RFC 5546 §3.2.1.4): a reschedule bumps the revision, so the
/// (decision, sequence) pair — not the decision alone — is the
/// duplicate-detection key.
#[tokio::test]
async fn meeting_rsvp_store_keys_uid_and_instance_and_owner() {
    let storage = mem_storage().await;
    let owner = "attendee@example.com";
    let uid = "evt-1234";

    // Whole-series accept at SEQUENCE 0.
    storage
        .upsert_meeting_rsvp(&MeetingRsvpRecord {
            owner,
            uid,
            instance_key: "",
            decision: 1,
            sequence: 0,
            message_id: Some("<m1@example.com>"),
            calendar_server_id: Some("cal-1"),
        })
        .await
        .expect("series upsert");

    // Same meeting, one instance declined — a separate key.
    storage
        .upsert_meeting_rsvp(&MeetingRsvpRecord {
            owner,
            uid,
            instance_key: "20260710T090000Z",
            decision: 3,
            sequence: 0,
            message_id: Some("<m2@example.com>"),
            calendar_server_id: None,
        })
        .await
        .expect("instance upsert");

    let series = storage
        .get_meeting_rsvp(owner, uid, "")
        .await
        .expect("series read")
        .expect("series row");
    assert_eq!(series.decision, 1);
    assert_eq!(series.sequence, 0);
    assert_eq!(series.message_id.as_deref(), Some("<m1@example.com>"));
    assert_eq!(series.calendar_server_id.as_deref(), Some("cal-1"));

    let instance = storage
        .get_meeting_rsvp(owner, uid, "20260710T090000Z")
        .await
        .expect("instance read")
        .expect("instance row");
    assert_eq!(instance.decision, 3, "instance key is independent");
    assert_eq!(instance.message_id.as_deref(), Some("<m2@example.com>"));

    // A changed decision overwrites the stored row for that key.
    storage
        .upsert_meeting_rsvp(&MeetingRsvpRecord {
            owner,
            uid,
            instance_key: "",
            decision: 2,
            sequence: 0,
            message_id: Some("<m3@example.com>"),
            calendar_server_id: Some("cal-1"),
        })
        .await
        .expect("decision change");
    let changed = storage
        .get_meeting_rsvp(owner, uid, "")
        .await
        .expect("changed read")
        .expect("changed row");
    assert_eq!(changed.decision, 2);
    assert_eq!(changed.message_id.as_deref(), Some("<m3@example.com>"));

    // An organizer reschedule (RFC 5546 §3.2.1.4) raises SEQUENCE: the
    // attendee's unchanged-decision reply to the new revision must
    // overwrite the row, not be swallowed by an equal-decision check.
    storage
        .upsert_meeting_rsvp(&MeetingRsvpRecord {
            owner,
            uid,
            instance_key: "",
            decision: 2,
            sequence: 1,
            message_id: Some("<m4@example.com>"),
            calendar_server_id: Some("cal-1"),
        })
        .await
        .expect("sequence bump");
    let rescheduled = storage
        .get_meeting_rsvp(owner, uid, "")
        .await
        .expect("rescheduled read")
        .expect("rescheduled row");
    assert_eq!(rescheduled.decision, 2);
    assert_eq!(rescheduled.sequence, 1, "sequence follows the revision");
    assert_eq!(rescheduled.message_id.as_deref(), Some("<m4@example.com>"));

    // Owner scoping: another user's RSVP never leaks across accounts.
    let other = storage
        .get_meeting_rsvp("other@example.com", uid, "")
        .await
        .expect("other read");
    assert!(other.is_none(), "no cross-account RSVP leak");
}

/// Databases created before the `sequence` column existed (v9 table
/// created by an earlier build of this same PR's table) must be migrated
/// in place: `init_schema` probes and ALTERs rather than assuming the
/// CREATE TABLE from the current schema file ran.
#[tokio::test]
async fn meeting_rsvp_sequence_column_migrates_in_place() {
    let storage = mem_storage().await;
    // Simulate the pre-column table shape.
    sqlx::query("DROP TABLE meeting_rsvp")
        .execute(storage.pool())
        .await
        .expect("drop");
    sqlx::query(
        "CREATE TABLE meeting_rsvp (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                owner TEXT NOT NULL,
                uid TEXT NOT NULL,
                instance_key TEXT NOT NULL DEFAULT '',
                decision INTEGER NOT NULL,
                message_id TEXT,
                calendar_server_id TEXT,
                responded_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                UNIQUE(owner, uid, instance_key)
            )",
    )
    .execute(storage.pool())
    .await
    .expect("legacy table");

    // A legacy row records a delivered RSVP with no sequence.
    sqlx::query("INSERT INTO meeting_rsvp (owner, uid, instance_key, decision, message_id) VALUES ('attendee@example.com', 'evt-9', '', 1, '<m@example.com>')")
            .execute(storage.pool())
            .await
            .expect("legacy row");

    storage.init_schema().await.expect("migration");

    let columns = sqlx::query("PRAGMA table_info(meeting_rsvp)")
        .fetch_all(storage.pool())
        .await
        .expect("probe");
    assert!(
        columns
            .iter()
            .any(|c| c.get::<String, _>("name") == "sequence"),
        "sequence column added"
    );

    // The legacy row survives with the default sequence.
    let legacy = storage
        .get_meeting_rsvp("attendee@example.com", "evt-9", "")
        .await
        .expect("legacy read")
        .expect("legacy row");
    assert_eq!(legacy.decision, 1);
    assert_eq!(legacy.sequence, 0);

    // And the store keeps working through the migrated table.
    storage
        .upsert_meeting_rsvp(&MeetingRsvpRecord {
            owner: "attendee@example.com",
            uid: "evt-9",
            instance_key: "",
            decision: 2,
            sequence: 3,
            message_id: Some("<new@example.com>"),
            calendar_server_id: None,
        })
        .await
        .expect("post-migration upsert");
    let updated = storage
        .get_meeting_rsvp("attendee@example.com", "evt-9", "")
        .await
        .expect("post-migration read")
        .expect("post-migration row");
    assert_eq!(updated.decision, 2);
    assert_eq!(updated.sequence, 3);
}

fn temp_db_url(tag: &str) -> (std::path::PathBuf, String) {
    let dir = std::env::temp_dir().join(format!("gateway-storage-{tag}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let db = dir.join("gateway.db");
    let url = format!("sqlite://{}?mode=rwc", db.display());
    (dir, url)
}

#[tokio::test]
async fn new_pool_enables_wal_busy_timeout_and_foreign_keys_on_every_connection() {
    // busy_timeout and foreign_keys are PER-CONNECTION pragmas, so the pool
    // must set them via connect options for every connection; journal_mode=WAL
    // is file-persistent, so assert it took effect too (AUDIT §19). The schema
    // script deliberately carries neither per-connection pragma — it would
    // override the configured values on whichever connection ran it.
    let (_dir, url) = temp_db_url("pragmas");
    let storage = Storage::new(&url).await.expect("storage");
    storage.init_schema().await.expect("init schema");

    // Occupy every pooled connection at once so each live connection —
    // not just the one init_schema happened to run on — is inspected.
    let mut conns = Vec::new();
    for _ in 0..Storage::POOL_SIZE {
        conns.push(storage.pool().acquire().await.expect("acquire"));
    }
    for conn in &mut conns {
        let journal_mode: String = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(&mut **conn)
            .await
            .expect("journal_mode");
        assert_eq!(journal_mode, "wal", "every pooled connection sees WAL");
        let busy_timeout: i64 = sqlx::query_scalar("PRAGMA busy_timeout")
            .fetch_one(&mut **conn)
            .await
            .expect("busy_timeout");
        assert_eq!(
            busy_timeout,
            Storage::BUSY_TIMEOUT.as_millis() as i64,
            "every pooled connection waits out the writer lock"
        );
        let foreign_keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(&mut **conn)
            .await
            .expect("foreign_keys");
        assert_eq!(foreign_keys, 1, "foreign keys enabled per connection");
    }
}

#[tokio::test]
async fn init_schema_does_not_override_the_configured_busy_timeout() {
    // The schema script used to carry `PRAGMA busy_timeout = 5000` (and
    // `foreign_keys = ON`), which silently replaced the value configured
    // through the connect options on whichever pooled connection executed the
    // script — so a deployment that raised or lowered the timeout got 5s back.
    // A DISTINCT configured value must survive `init_schema` on every
    // connection.
    let (_dir, url) = temp_db_url("pragma-override");
    let configured = std::time::Duration::from_secs(60);
    let storage = Storage::with_busy_timeout(&url, configured)
        .await
        .expect("storage");
    storage.init_schema().await.expect("init schema");

    let mut conns = Vec::new();
    for _ in 0..Storage::POOL_SIZE {
        conns.push(storage.pool().acquire().await.expect("acquire"));
    }
    for conn in &mut conns {
        let busy_timeout: i64 = sqlx::query_scalar("PRAGMA busy_timeout")
            .fetch_one(&mut **conn)
            .await
            .expect("busy_timeout");
        assert_eq!(
            busy_timeout,
            configured.as_millis() as i64,
            "the schema must not override the configured busy timeout"
        );
    }
}

#[tokio::test]
async fn concurrent_sync_writes_and_ping_reads_never_fail_or_stall() {
    // AUDIT §19 load test, modeled on the production call sites: the
    // Ping per-folder journal check only READS (`journal_watermark` +
    // `list_journal_since_seq`), while the Sync delta path performs all
    // the writes (journaled item upserts + sync-key + journal-watermark,
    // exactly as `render_delta_collection_xml` does). WAL therefore
    // guarantees Ping never waits on the writer lock at all; busy_timeout
    // covers the writer-vs-writer races on the Sync path. Every read
    // must also return CONSISTENT data — a reader that silently returned
    // an empty journal while rows exist must fail this test.
    let (_dir, url) = temp_db_url("load");
    // A larger writer budget than production's 5s: this test runs two dozen
    // tasks against one database while the rest of the suite runs in parallel,
    // so a saturated runner can deschedule a writer past 5s wall time without
    // any lock-ordering defect. Every assertion below still fails on a real
    // starvation — only the point at which it is declared moves.
    let storage = Storage::with_busy_timeout(&url, std::time::Duration::from_secs(60))
        .await
        .expect("storage");
    storage.init_schema().await.expect("init schema");

    const PINGERS: i64 = 16; // concurrent long-polled Ping loops
    const SYNCERS: i64 = 8; // concurrent Sync writers
    const SYNC_ITERS: i64 = 50; // sync mutations per folder during the poll
    const POLL_TICKS: i64 = 40; // journal re-reads per ping
    let owner = "user@example.com";
    for ping in 0..PINGERS {
        storage
            .set_sync_key(owner, &format!("folder-{ping}"), "0", None)
            .await
            .expect("prime sync key");
    }
    let total_rows = (SYNCERS * SYNC_ITERS) as usize;

    let start = std::time::Instant::now();
    let mut handles = Vec::new();
    // Ping loops: the exact read mix of the production Ping tick —
    // watermark lookup + journal list — with per-tick monotonicity
    // asserted so a broken reader returning fewer rows than before
    // (e.g. Ok(vec![]) despite existing rows) is caught immediately.
    for ping in 0..PINGERS {
        let storage = storage.clone();
        handles.push(tokio::spawn(async move {
            let folder = format!("folder-{ping}");
            let mut last_seen = 0usize;
            for _ in 0..POLL_TICKS {
                storage
                    .journal_watermark(owner, &folder)
                    .await
                    .expect("ping watermark read");
                let rows = storage
                    .list_journal_since_seq(owner, 0)
                    .await
                    .expect("ping journal read");
                assert!(
                    rows.len() >= last_seen,
                    "journal read regressed: {} rows after having seen {}",
                    rows.len(),
                    last_seen
                );
                last_seen = rows.len();
            }
        }));
    }
    // Concurrent Sync loops: journaled item writes plus the sync-key and
    // journal-watermark writes the sync completion path performs. Each
    // iteration yields briefly: a real Sync request takes milliseconds of
    // backend round-trip between its writes — a lock-free busy loop
    // exercises nothing SQLite promises to survive (single-writer
    // fairness is not guaranteed) and confuses writer starvation with
    // a busy-timeout failure.
    for ping in 0..SYNCERS {
        let storage = storage.clone();
        handles.push(tokio::spawn(async move {
            let folder = format!("folder-{ping}");
            for i in 0..SYNC_ITERS {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                storage
                    .upsert_item_map(
                        owner,
                        "cal/user/evt.ics",
                        &format!("res-{ping}-{i}"),
                        &format!("srv-{ping}-{i}"),
                        "uid",
                        "\"etag\"",
                    )
                    .await
                    .expect("sync journal write");
                storage
                    .set_sync_key(owner, &folder, &format!("key-{i}"), None)
                    .await
                    .expect("sync key write");
                storage
                    .record_journal_watermark(owner, &folder)
                    .await
                    .expect("sync watermark write");
            }
        }));
    }
    for handle in handles {
        handle.await.expect("worker panicked");
    }
    let elapsed = start.elapsed();

    // Every journal row landed exactly once: no busy-error loss.
    let head = storage.get_latest_change_seq().await.expect("journal head");
    assert_eq!(head, SYNCERS * SYNC_ITERS);
    // And a complete read returns every one of them — the Ping-side read
    // path is verified, not just the Sync-side write path.
    let rows = storage
        .list_journal_since_seq(owner, 0)
        .await
        .expect("final journal read");
    assert_eq!(rows.len(), total_rows, "journal rows missing after load");
    // Busy_timeout is 5s; if writers serialized into real lock waits the
    // whole run lands in seconds, not tens of seconds. Generous bound to
    // stay true on loaded CI runners.
    assert!(
        elapsed < std::time::Duration::from_secs(30),
        "concurrent sync-state writes serialized into ping latency spikes: {:?}",
        elapsed
    );
}

/// `update_folder_journaled` writes ONLY the named columns on an EXISTING row
/// and journals a `folder-update`; a missing row is a no-op (`Ok(false)`) that
/// neither resurrects the mapping nor fabricates a journal row. This is the
/// targeted update the EWS rename/parent-mirror use so a concurrent delete is
/// never undone and unrelated columns are never clobbered.
#[tokio::test]
async fn update_folder_journaled_is_targeted_and_never_resurrects() {
    let storage = mem_storage().await;
    let owner = "u@example.com";
    storage
        .upsert_folder_journaled(
            FolderUpsertParams {
                owner,
                server_id: "mb-1",
                parent_id: "0",
                display_name: "Old",
                folder_type: 12,
                backend_kind: "jmap",
                backend_id: "mb-1",
            },
            "folder-add",
        )
        .await
        .expect("seed folder");

    // Rename only: parent_id and the other columns must be untouched.
    let updated = storage
        .update_folder_journaled(owner, "mb-1", None, Some("New"))
        .await
        .expect("rename");
    assert!(updated, "an existing row must be updated");
    let row = storage
        .get_folder(owner, "mb-1")
        .await
        .expect("db")
        .expect("row survives");
    assert_eq!(row.display_name, "New");
    assert_eq!(row.parent_id, "0", "a rename must not touch parent_id");
    assert_eq!(row.folder_type, 12, "a rename must not touch folder_type");
    assert_eq!(row.backend_id, "mb-1", "backend_id must be preserved");
    let journal = storage
        .list_folder_journal_since(owner, 0, i64::MAX)
        .await
        .expect("journal");
    assert_eq!(
        journal
            .iter()
            .filter(|r| r.op == "folder-update" && r.server_id == "mb-1")
            .count(),
        1,
        "a successful update must journal exactly one folder-update"
    );

    // Reparent only (display_name `None`): the name written by the rename
    // above must be preserved.
    let updated = storage
        .update_folder_journaled(owner, "mb-1", Some("mb-parent"), None)
        .await
        .expect("reparent");
    assert!(updated, "an existing row must be updated");
    let row = storage
        .get_folder(owner, "mb-1")
        .await
        .expect("db")
        .expect("row survives");
    assert_eq!(row.parent_id, "mb-parent", "the parent must move");
    assert_eq!(row.display_name, "New", "the name must be preserved");

    // A vanished row is a no-op: nothing written, nothing journaled.
    let before = storage
        .list_folder_journal_since(owner, 0, i64::MAX)
        .await
        .expect("journal")
        .len();
    let updated = storage
        .update_folder_journaled(owner, "mb-gone", None, Some("Ghost"))
        .await
        .expect("no-op update");
    assert!(!updated, "a missing row must report no update");
    assert!(
        storage
            .get_folder(owner, "mb-gone")
            .await
            .expect("db")
            .is_none(),
        "a missing row must never be resurrected"
    );
    let after = storage
        .list_folder_journal_since(owner, 0, i64::MAX)
        .await
        .expect("journal")
        .len();
    assert_eq!(
        before, after,
        "a no-op update must not fabricate a journal row"
    );
}

/// A deferred folder-map prune round-trips: recorded ids are listed and, on
/// drain, each still-mapped id is pruned + journaled as `folder-delete` and
/// its pending row cleared. Re-recording an id is idempotent.
#[tokio::test]
async fn pending_folder_prunes_roundtrip_and_drain() {
    let storage = mem_storage().await;
    let owner = "u@example.com";
    for server_id in ["mb-1", "mb-2"] {
        storage
            .upsert_folder_journaled(
                FolderUpsertParams {
                    owner,
                    server_id,
                    parent_id: "0",
                    display_name: server_id,
                    folder_type: 12,
                    backend_kind: "jmap",
                    backend_id: server_id,
                },
                "folder-add",
            )
            .await
            .expect("seed folder");
    }

    // Nothing pending initially.
    assert!(
        storage
            .list_pending_folder_prunes(owner)
            .await
            .expect("list")
            .is_empty()
    );
    assert_eq!(
        storage
            .reconcile_pending_folder_prunes(owner, &[], &std::collections::HashSet::new())
            .await
            .expect("drain"),
        0,
        "an empty work list drains nothing"
    );

    // Record both ids; a duplicate record is a no-op.
    storage
        .record_pending_folder_prunes(owner, &["mb-1".to_string(), "mb-2".to_string()])
        .await
        .expect("record");
    storage
        .record_pending_folder_prunes(owner, &["mb-1".to_string()])
        .await
        .expect("re-record is idempotent");
    let pending = storage
        .list_pending_folder_prunes(owner)
        .await
        .expect("list");
    assert_eq!(pending, vec!["mb-1".to_string(), "mb-2".to_string()]);

    // Drain: both mappings pruned + journaled, work list cleared.
    assert_eq!(
        storage
            .reconcile_pending_folder_prunes(owner, &pending, &std::collections::HashSet::new())
            .await
            .expect("drain"),
        2
    );
    assert!(
        storage
            .get_folder(owner, "mb-1")
            .await
            .expect("db")
            .is_none(),
        "a drained prune must remove the mapping"
    );
    assert!(
        storage
            .get_folder(owner, "mb-2")
            .await
            .expect("db")
            .is_none()
    );
    assert!(
        storage
            .list_pending_folder_prunes(owner)
            .await
            .expect("list")
            .is_empty(),
        "the work list must be cleared once drained"
    );
    let deletes = storage
        .list_folder_journal_since(owner, 0, i64::MAX)
        .await
        .expect("journal")
        .into_iter()
        .filter(|r| r.op == "folder-delete")
        .map(|r| r.server_id)
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(
        deletes,
        ["mb-1".to_string(), "mb-2".to_string()]
            .into_iter()
            .collect::<std::collections::HashSet<_>>(),
        "each drained prune must journal a folder-delete"
    );
}

/// A pending prune whose mapping row is already gone must still drain (a
/// no-op delete) and clear its work-list row, so it is not retried forever.
#[tokio::test]
async fn pending_folder_prune_without_mapping_drains_cleanly() {
    let storage = mem_storage().await;
    let owner = "u@example.com";
    storage
        .record_pending_folder_prunes(owner, &["mb-ghost".to_string()])
        .await
        .expect("record");
    assert_eq!(
        storage
            .reconcile_pending_folder_prunes(
                owner,
                &["mb-ghost".to_string()],
                &std::collections::HashSet::new()
            )
            .await
            .expect("drain"),
        1
    );
    assert!(
        storage
            .list_pending_folder_prunes(owner)
            .await
            .expect("list")
            .is_empty(),
        "an unmapped pending id must be cleared, not retried forever"
    );
    assert!(
        storage
            .list_folder_journal_since(owner, 0, i64::MAX)
            .await
            .expect("journal")
            .iter()
            .all(|r| r.op != "folder-delete"),
        "an unmapped pending id must not fabricate a folder-delete"
    );
}

/// `reconcile_pending_folder_prunes` must prune ONLY the intents whose
/// backend mailbox is confirmed gone, and RETAIN the intent of a folder the
/// live hierarchy still holds — a pending intent recorded before a destroy
/// that was refused (or is still in flight) must never drop a live folder's
/// mapping, nor lose the recovery record if that destroy then commits.
#[tokio::test]
async fn reconcile_pending_folder_prunes_spares_live_folders() {
    let storage = mem_storage().await;
    let owner = "u@example.com";
    for server_id in ["mb-live", "mb-dead"] {
        storage
            .upsert_folder_journaled(
                FolderUpsertParams {
                    owner,
                    server_id,
                    parent_id: "0",
                    display_name: server_id,
                    folder_type: 12,
                    backend_kind: "jmap",
                    backend_id: server_id,
                },
                "folder-add",
            )
            .await
            .expect("seed folder");
    }
    storage
        .record_pending_folder_prunes(owner, &["mb-live".to_string(), "mb-dead".to_string()])
        .await
        .expect("record");
    let candidates = storage
        .list_pending_folder_prunes(owner)
        .await
        .expect("list");

    // The live hierarchy still holds `mb-live`; `mb-dead` is gone.
    let live: std::collections::HashSet<String> = ["mb-live".to_string()].into_iter().collect();
    assert_eq!(
        storage
            .reconcile_pending_folder_prunes(owner, &candidates, &live)
            .await
            .expect("reconcile"),
        1,
        "only the confirmed deletion is pruned"
    );
    assert!(
        storage
            .get_folder(owner, "mb-live")
            .await
            .expect("db")
            .is_some(),
        "a live folder's mapping must survive the reconcile"
    );
    assert!(
        storage
            .get_folder(owner, "mb-dead")
            .await
            .expect("db")
            .is_none(),
        "a confirmed deletion's mapping must be pruned"
    );
    assert_eq!(
        storage
            .list_pending_folder_prunes(owner)
            .await
            .expect("list"),
        vec!["mb-live".to_string()],
        "the live folder's intent must be RETAINED until its destroy resolves"
    );
    let deletes = storage
        .list_folder_journal_since(owner, 0, i64::MAX)
        .await
        .expect("journal")
        .into_iter()
        .filter(|r| r.op == "folder-delete")
        .map(|r| r.server_id)
        .collect::<Vec<_>>();
    assert_eq!(
        deletes,
        vec!["mb-dead".to_string()],
        "only the confirmed deletion is journaled"
    );
}

/// Only the CANDIDATE set captured before the live query is reconciled: an
/// intent recorded AFTER the live read (a newer create whose mailbox the
/// older live set predates) must not be classified against that stale set.
#[tokio::test]
async fn reconcile_pending_folder_prunes_ignores_intents_after_capture() {
    let storage = mem_storage().await;
    let owner = "u@example.com";
    // `mb-new` is recorded as a pending intent but is LIVE; it was captured
    // after the live set used below was read, so it must NOT be pruned even
    // though the older `live` set omits it.
    for server_id in ["mb-new", "mb-dead"] {
        storage
            .upsert_folder_journaled(
                FolderUpsertParams {
                    owner,
                    server_id,
                    parent_id: "0",
                    display_name: server_id,
                    folder_type: 12,
                    backend_kind: "jmap",
                    backend_id: server_id,
                },
                "folder-add",
            )
            .await
            .expect("seed folder");
    }
    storage
        .record_pending_folder_prunes(owner, &["mb-new".to_string()])
        .await
        .expect("record");
    storage
        .record_pending_folder_prunes(owner, &["mb-dead".to_string()])
        .await
        .expect("record");

    // The CANDIDATE set is captured BEFORE `mb-new` was recorded, so it
    // names only `mb-dead`. The live set predates `mb-new` as well. The
    // reconcile must therefore prune exactly `mb-dead` and leave the newer
    // intent AND its mapping untouched — an EMPTY candidate set would make
    // this vacuous (the fast path returns before classifying anything).
    let candidates = vec!["mb-dead".to_string()];
    assert_eq!(
        storage
            .reconcile_pending_folder_prunes(owner, &candidates, &std::collections::HashSet::new())
            .await
            .expect("reconcile"),
        1,
        "only the captured candidate is reconciled"
    );
    assert!(
        storage
            .get_folder(owner, "mb-dead")
            .await
            .expect("db")
            .is_none(),
        "the captured dead candidate's mapping is pruned"
    );
    assert!(
        storage
            .get_folder(owner, "mb-new")
            .await
            .expect("db")
            .is_some(),
        "the newer intent's mapping must survive"
    );
    assert_eq!(
        storage
            .list_pending_folder_prunes(owner)
            .await
            .expect("list"),
        vec!["mb-new".to_string()],
        "the newer intent must remain for a later reconcile"
    );
}

/// An empty `live_ids` set (a caller that could not enumerate the backend)
/// prunes every candidate intent; the callers guard this by not calling with
/// an incomplete set — see `reconcile_deferred_folder_prunes`.
#[tokio::test]
async fn reconcile_pending_folder_prunes_with_empty_live_set_prunes_all() {
    let storage = mem_storage().await;
    let owner = "u@example.com";
    storage
        .upsert_folder_journaled(
            FolderUpsertParams {
                owner,
                server_id: "mb-1",
                parent_id: "0",
                display_name: "mb-1",
                folder_type: 12,
                backend_kind: "jmap",
                backend_id: "mb-1",
            },
            "folder-add",
        )
        .await
        .expect("seed folder");
    storage
        .record_pending_folder_prunes(owner, &["mb-1".to_string()])
        .await
        .expect("record");
    assert_eq!(
        storage
            .reconcile_pending_folder_prunes(
                owner,
                &["mb-1".to_string()],
                &std::collections::HashSet::new()
            )
            .await
            .expect("reconcile"),
        1
    );
    assert!(
        storage
            .get_folder(owner, "mb-1")
            .await
            .expect("db")
            .is_none()
    );
}

/// The EWS delivered-membership ledger must track EXACTLY what the client
/// holds: `set_ews_sync_state_with_seeds` records the ids it delivered as
/// `Create` AND prunes the ids it delivered as `Delete`, in the SAME
/// transaction as the new `SyncState`. A retained row for a departed id
/// would make a later re-arrival look like an in-place `Update` (the overlap
/// decision reads this ledger) instead of a `Create`.
#[tokio::test]
async fn ews_sync_state_records_and_prunes_delivered_membership() {
    let storage = mem_storage().await;
    let owner = "u@example.com";
    let folder = "inbox";

    // Prime-like delivery of `m1` (no departure).
    storage
        .set_ews_sync_state_with_seeds(
            owner,
            folder,
            "S1",
            &[("m1".to_string(), vec!["$seen".to_string()])],
            &["m1".to_string()],
            &[],
        )
        .await
        .expect("commit delivered");
    assert!(
        storage
            .has_email_delivered_membership(owner, folder, "m1")
            .await
            .expect("read"),
        "a delivered Create must be recorded"
    );

    // A later delta delivers `m1` as a Delete (it left the mailbox): the row
    // must be pruned in the same transaction.
    storage
        .set_ews_sync_state_with_seeds(owner, folder, "S2", &[], &[], &["m1".to_string()])
        .await
        .expect("commit departure");
    assert!(
        !storage
            .has_email_delivered_membership(owner, folder, "m1")
            .await
            .expect("read"),
        "a delivered Delete must prune its membership row"
    );
    assert_eq!(
        storage
            .get_ews_sync_state(owner, folder)
            .await
            .expect("state"),
        Some("S2".to_string()),
        "the prune commits with the new SyncState"
    );
}

/// A fresh EWS prime (`clear_email_delivered_membership`) drops the whole
/// folder's ledger, so a re-arrival of a previously-delivered id after the
/// client was told to forget the folder is a `Create`, not an `Update`.
#[tokio::test]
async fn clear_email_delivered_membership_resets_the_folder() {
    let storage = mem_storage().await;
    let owner = "u@example.com";
    let folder = "inbox";
    storage
        .record_email_delivered_membership(owner, folder, "m1")
        .await
        .expect("record");
    storage
        .record_email_delivered_membership(owner, folder, "m2")
        .await
        .expect("record");
    // A different folder's rows must be untouched.
    storage
        .record_email_delivered_membership(owner, "sent", "m9")
        .await
        .expect("record");

    storage
        .clear_email_delivered_membership(owner, folder)
        .await
        .expect("clear");

    assert!(
        !storage
            .has_email_delivered_membership(owner, folder, "m1")
            .await
            .expect("read")
    );
    assert!(
        !storage
            .has_email_delivered_membership(owner, folder, "m2")
            .await
            .expect("read")
    );
    assert!(
        storage
            .has_email_delivered_membership(owner, "sent", "m9")
            .await
            .expect("read"),
        "the clear is scoped to one folder"
    );
}

/// The shared folder-mutation lock must serialize two holders for the SAME
/// `(owner, backend folder)` (so a rename/move's backend write and its
/// `folder_map` mirror stay one ordered operation across ALL front doors),
/// while a DIFFERENT folder never contends. A held guard makes the
/// same-folder acquire Pending — deterministic, not timing-dependent.
#[tokio::test]
async fn folder_mutation_lock_serializes_same_folder_only() {
    let storage = mem_storage().await;
    let owner = "o@example.com";

    let held = storage.lock_folder_mutation(owner, "mb-1").await;
    let same = tokio::time::timeout(
        std::time::Duration::from_millis(50),
        storage.lock_folder_mutation(owner, "mb-1"),
    )
    .await;
    assert!(
        same.is_err(),
        "the same folder's lock must block while held"
    );
    // A DIFFERENT folder (or owner) must not contend.
    let other = tokio::time::timeout(
        std::time::Duration::from_millis(50),
        storage.lock_folder_mutation(owner, "mb-2"),
    )
    .await;
    assert!(other.is_ok(), "a different folder must not contend");
    let other_owner = tokio::time::timeout(
        std::time::Duration::from_millis(50),
        storage.lock_folder_mutation("other@example.com", "mb-1"),
    )
    .await;
    assert!(other_owner.is_ok(), "a different owner must not contend");
    drop(held);
    // After release the same folder is acquirable again.
    let again = tokio::time::timeout(
        std::time::Duration::from_millis(50),
        storage.lock_folder_mutation(owner, "mb-1"),
    )
    .await;
    assert!(again.is_ok(), "a released lock must be acquirable");
}

/// The EWS calendar prime's keyset cursor is written INSIDE the sync
/// commit. A cursor advanced ahead of the committed SyncState would make
/// the client's retry resume past the page it never received.
#[tokio::test]
async fn commit_ews_calendar_sync_applies_prime_cursor_atomically() {
    let storage = mem_storage().await;
    let owner = "ews-prime@example.com";
    let folder = "calendar";
    let scope = "calendar::dev-1";

    // A clipped prime: the continuation key lands with the state + ledger.
    storage
        .commit_ews_calendar_sync(
            owner,
            folder,
            scope,
            "state-1",
            true,
            &[("ev-1".to_string(), "etag-1".to_string())],
            &[],
            EwsPrimeCursor::Set {
                last_key: "ev-1",
                base_seq: 42,
            },
        )
        .await
        .expect("commit");
    assert_eq!(
        storage.get_ews_sync_state(owner, folder).await.unwrap(),
        Some("state-1".to_string())
    );
    assert_eq!(
        storage.get_local_sync_cursor(owner, folder).await.unwrap(),
        Some(("ev-1".to_string(), 42))
    );

    // A retry carrying Keep must NOT disturb the stored cursor.
    storage
        .commit_ews_calendar_sync(
            owner,
            folder,
            scope,
            "state-1",
            false,
            &[],
            &[],
            EwsPrimeCursor::Keep,
        )
        .await
        .expect("commit");
    assert_eq!(
        storage.get_local_sync_cursor(owner, folder).await.unwrap(),
        Some(("ev-1".to_string(), 42))
    );

    // A fully drained prime drops the continuation with the new state.
    storage
        .commit_ews_calendar_sync(
            owner,
            folder,
            scope,
            "state-2",
            false,
            &[],
            &[],
            EwsPrimeCursor::Clear,
        )
        .await
        .expect("commit");
    assert_eq!(
        storage.get_local_sync_cursor(owner, folder).await.unwrap(),
        None
    );
    assert_eq!(
        storage.get_ews_sync_state(owner, folder).await.unwrap(),
        Some("state-2".to_string())
    );
}

/// [MS-ASCMD] §2.2.3.28: the ClientId ledger is the ONLY thing preventing a
/// retried SendMail from submitting twice, so its claim must be atomic and
/// its cool-down must be refreshed by the resend it authorises.
#[tokio::test]
async fn claim_email_submission_is_atomic_and_honours_the_cool_down() {
    let storage = Storage::new("sqlite::memory:").await.unwrap();
    storage.init_schema().await.unwrap();
    let owner = "u@example.com";

    // A first attempt owns the send.
    assert_eq!(
        storage
            .claim_email_submission(owner, "cid", 300)
            .await
            .unwrap(),
        EmailSubmissionClaim::Claimed
    );
    // A repeat inside the cool-down does not.
    assert_eq!(
        storage
            .claim_email_submission(owner, "cid", 300)
            .await
            .unwrap(),
        EmailSubmissionClaim::InFlight
    );

    // A confirmed submission is never resent.
    storage
        .set_email_submission_state(owner, "cid", "submitted")
        .await
        .unwrap();
    assert_eq!(
        storage
            .claim_email_submission(owner, "cid", 300)
            .await
            .unwrap(),
        EmailSubmissionClaim::AlreadySubmitted
    );

    // A definitive failure may be retried immediately.
    storage
        .set_email_submission_state(owner, "cid", "rejected")
        .await
        .unwrap();
    assert_eq!(
        storage
            .claim_email_submission(owner, "cid", 300)
            .await
            .unwrap(),
        EmailSubmissionClaim::Claimed
    );

    // An unresolved attempt becomes retryable once the cool-down expires —
    // and the retry REFRESHES the window, so the next attempt is refused
    // instead of hammering the mail store on every client retry.
    sqlx::query(
        "UPDATE email_submission_log SET updated_at = ?1 WHERE owner = ?2 AND client_id = ?3",
    )
    .bind(chrono::Utc::now().timestamp() - 301)
    .bind(owner)
    .bind("cid")
    .execute(storage.pool())
    .await
    .unwrap();
    assert_eq!(
        storage
            .claim_email_submission(owner, "cid", 300)
            .await
            .unwrap(),
        EmailSubmissionClaim::Claimed
    );
    assert_eq!(
        storage
            .claim_email_submission(owner, "cid", 300)
            .await
            .unwrap(),
        EmailSubmissionClaim::InFlight
    );
    let (state, age) = storage
        .get_email_submission_state(owner, "cid")
        .await
        .unwrap()
        .expect("ledger row");
    assert_eq!(state, "pending");
    assert!(
        age <= 1,
        "the claim must refresh the timestamp, got age {age}"
    );
}

/// Two concurrent retries of one ClientId must not both reach the mail
/// store: the conditional upsert is the arbitration point.
#[tokio::test]
async fn concurrent_email_submission_claims_yield_exactly_one_owner() {
    let storage = Arc::new(Storage::new("sqlite::memory:").await.unwrap());
    storage.init_schema().await.unwrap();
    let mut set = tokio::task::JoinSet::new();
    for _ in 0..8 {
        let storage = storage.clone();
        set.spawn(async move {
            storage
                .claim_email_submission("u@example.com", "burst", 300)
                .await
                .unwrap()
        });
    }
    let mut claimed = 0;
    while let Some(result) = set.join_next().await {
        if result.unwrap() == EmailSubmissionClaim::Claimed {
            claimed += 1;
        }
    }
    assert_eq!(
        claimed, 1,
        "exactly one concurrent retry may own the submission"
    );
}

/// A pending calendar-create intent must stay replayable across repeated
/// lost responses (every successful replay refreshes the window) and only a
/// retention EXPIRY may end it — otherwise a client retrying a create whose
/// response was lost would fall out of reconciliation into a permanent
/// Status 2 name collision for a collection that exists and is mapped.
#[tokio::test]
async fn pending_calendar_create_intents_expire_and_refresh() {
    let storage = Storage::new("sqlite::memory:").await.unwrap();
    storage.init_schema().await.unwrap();
    let owner = "u@example.com";
    let href = "/dav/cal/u/Foo/";
    storage
        .record_pending_calendar_create(owner, href, "Foo")
        .await
        .unwrap();
    assert!(
        storage
            .get_pending_calendar_create(owner, href)
            .await
            .unwrap()
            .is_some()
    );

    // Older than the retention window: no longer replayable, and pruned by
    // the read so the table stays bounded.
    sqlx::query(
            "UPDATE pending_calendar_create SET created_at = datetime('now', '-8 days') WHERE owner = ?1",
        )
        .bind(owner)
        .execute(storage.pool())
        .await
        .unwrap();
    assert!(
        storage
            .get_pending_calendar_create(owner, href)
            .await
            .unwrap()
            .is_none(),
        "an expired intent must not be replayed"
    );
    let remaining: (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM pending_calendar_create WHERE owner = ?1")
            .bind(owner)
            .fetch_one(storage.pool())
            .await
            .unwrap();
    assert_eq!(remaining.0, 0, "the expired intent must be pruned");

    // Re-recording (a successful replay) restarts the window even for an
    // intent that had already aged out.
    sqlx::query(
        "INSERT INTO pending_calendar_create (owner, href, display_name, created_at)
             VALUES (?1, ?2, 'Foo', datetime('now', '-6 days'))",
    )
    .bind(owner)
    .bind(href)
    .execute(storage.pool())
    .await
    .unwrap();
    assert!(
        storage
            .get_pending_calendar_create(owner, href)
            .await
            .unwrap()
            .is_some(),
        "an intent inside the window is replayable"
    );
    storage
        .record_pending_calendar_create(owner, href, "Foo")
        .await
        .unwrap();
    sqlx::query(
            "UPDATE pending_calendar_create SET created_at = datetime('now', '-6 days') WHERE owner = ?1",
        )
        .bind(owner)
        .execute(storage.pool())
        .await
        .unwrap();
    storage
        .record_pending_calendar_create(owner, href, "Foo")
        .await
        .unwrap();
    assert!(
        storage
            .get_pending_calendar_create(owner, href)
            .await
            .unwrap()
            .is_some(),
        "a refresh must restart the retention window"
    );
}

/// A malformed baseline payload must be REJECTED, not silently treated as
/// an empty map: the empty branch DELETEs the stored baseline and reports
/// success, which would make the next flag scan treat every tracked message
/// as a first observation and swallow its flag change.
#[tokio::test]
async fn set_email_keyword_baseline_rejects_malformed_json() {
    let storage = mem_storage().await;
    let owner = "u@example.com";
    let collection = "1::device";
    storage
        .set_email_keyword_baseline(owner, collection, r#"{"m1":["$seen"]}"#)
        .await
        .expect("seed baseline");

    let err = storage
        .set_email_keyword_baseline(owner, collection, "not json")
        .await;
    assert!(err.is_err(), "malformed JSON must be a hard error");

    // The seeded baseline survives the rejected write.
    let row = storage
        .get_email_keyword(owner, collection, "m1")
        .await
        .expect("read baseline")
        .expect("the seeded row must survive");
    assert!(row.iter().any(|k| k == "$seen"));

    // `{}` is still the explicit way to clear it.
    storage
        .set_email_keyword_baseline(owner, collection, "{}")
        .await
        .expect("clear baseline");
    assert!(
        storage
            .get_email_keyword(owner, collection, "m1")
            .await
            .expect("read baseline")
            .is_none(),
        "an explicit empty map clears the baseline"
    );
}
#[tokio::test]
async fn get_email_keywords_batches_rows_chunks_and_fails_closed() {
    let storage = Storage::new("sqlite::memory:").await.unwrap();
    storage.init_schema().await.unwrap();

    // Present ids come back; absent ones are simply not in the map.
    storage
        .upsert_email_keyword("o", "c", "a", &["$seen".to_string()])
        .await
        .unwrap();
    storage
        .upsert_email_keyword("o", "c", "b", &[])
        .await
        .unwrap();
    // Another collection / owner must never leak into the batch.
    storage
        .upsert_email_keyword("o", "other", "c", &["$flagged".to_string()])
        .await
        .unwrap();
    storage
        .upsert_email_keyword("other", "c", "c", &["$flagged".to_string()])
        .await
        .unwrap();

    let ids = vec!["a".to_string(), "b".to_string(), "c".to_string()];
    let rows = storage.get_email_keywords("o", "c", &ids).await.unwrap();
    assert_eq!(rows.len(), 2, "only this collection's rows: {rows:?}");
    assert_eq!(rows.get("a").unwrap(), &vec!["$seen".to_string()]);
    assert_eq!(rows.get("b").unwrap(), &Vec::<String>::new());
    assert!(!rows.contains_key("c"), "other owners/collections excluded");

    // Chunking: more ids than one `IN (...)` batch still reads every row.
    let mut many = Vec::new();
    for i in 0..(KEYWORD_BASELINE_QUERY_CHUNK + 25) {
        let id = format!("m{i}");
        storage
            .upsert_email_keyword("o", "big", &id, &[format!("k{i}")])
            .await
            .unwrap();
        many.push(id);
    }
    let rows = storage.get_email_keywords("o", "big", &many).await.unwrap();
    assert_eq!(rows.len(), many.len(), "every chunk must be read");
    let last = many.len() - 1;
    assert_eq!(rows.get(&many[last]).unwrap(), &vec![format!("k{last}")]);

    // A corrupt row is a READ ERROR for the batch, never "no baseline".
    sqlx::query(
        "UPDATE email_keyword_baseline SET keywords_json = 'not json' WHERE email_id = 'a'",
    )
    .execute(storage.pool())
    .await
    .unwrap();
    let err = storage
        .get_email_keywords("o", "c", &ids)
        .await
        .expect_err("a decode failure must fail the batch");
    assert!(format!("{err}").contains("Decode error"), "{err}");
}

/// AUDIT.MD §28: an explicit photo clear writes a TOMBSTONE, not a row
/// delete. A delete would let the next `GetUserPhoto` store miss re-seed
/// the removed photo from the owner's contact; the tombstone keeps the
/// lazy seed suppressed until an explicit upload replaces it.
#[tokio::test]
async fn clear_user_photo_tombstones_and_blocks_the_lazy_seed() {
    let storage = mem_storage().await;
    storage
        .set_user_photo("user@example.com", b"photo", "image/png")
        .await
        .unwrap();

    storage.clear_user_photo("user@example.com").await.unwrap();
    let row = storage
        .get_user_photo("user@example.com")
        .await
        .unwrap()
        .expect("a tombstone row must remain");
    assert!(row.data.is_empty());
    assert!(row.content_type.is_empty());

    // The lazy contact-photo seed (INSERT-if-absent) must NOT resurrect it.
    assert!(
        !storage
            .set_user_photo_if_absent("user@example.com", b"from-contact", "image/png")
            .await
            .unwrap(),
        "a tombstone must suppress the lazy contact seed"
    );
    assert!(
        storage
            .get_user_photo("user@example.com")
            .await
            .unwrap()
            .expect("row")
            .data
            .is_empty()
    );

    // An explicit upload replaces the tombstone.
    storage
        .set_user_photo("user@example.com", b"new", "image/jpeg")
        .await
        .unwrap();
    let row = storage
        .get_user_photo("user@example.com")
        .await
        .unwrap()
        .expect("row");
    assert_eq!(row.data, b"new");
    assert_eq!(row.content_type, "image/jpeg");
}

/// A database created before `contact_cleanup.fingerprint` existed must
/// gain the column (the conditional sweep reads it) without losing its
/// queued records, and a second init must stay safe.
#[tokio::test]
async fn init_schema_migrates_pre_fingerprint_contact_cleanup() {
    let dir = std::env::temp_dir().join(format!(
        "gateway-storage-cleanup-migrate-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let db = dir.join("gateway.db");
    let url = format!("sqlite://{}?mode=rwc", db.display());
    {
        let pool = sqlx::SqlitePool::connect(&url).await.expect("raw pool");
        sqlx::query(
            "CREATE TABLE contact_cleanup (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    owner TEXT NOT NULL,
                    card_id TEXT NOT NULL,
                    created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                    UNIQUE(owner, card_id)
                )",
        )
        .execute(&pool)
        .await
        .expect("legacy cleanup table");
        sqlx::query("INSERT INTO contact_cleanup (owner, card_id) VALUES ('o', 'legacy-card')")
            .execute(&pool)
            .await
            .expect("legacy cleanup row");
        pool.close().await;
    }

    let storage = Storage::new(&url).await.expect("open db");
    storage.init_schema().await.expect("schema init migrates");
    storage.init_schema().await.expect("re-init idempotent");
    assert_eq!(
        storage
            .pending_contact_cleanup("o", 10)
            .await
            .expect("queue after migration"),
        vec![("legacy-card".to_string(), None)],
        "a pre-fingerprint record survives with no fingerprint (unconditional sweep)"
    );
    storage
        .enqueue_contact_cleanup("o", "new-card", Some("etag"))
        .await
        .expect("enqueue on the migrated table");
    assert_eq!(
        storage
            .pending_contact_cleanup("o", 10)
            .await
            .expect("queue"),
        vec![
            ("legacy-card".to_string(), None),
            ("new-card".to_string(), Some("etag".to_string())),
        ]
    );
    drop(storage);
    let _ = std::fs::remove_dir_all(&dir);
}

/// AUDIT.MD §28: the lazy contact-photo seed must never clobber a photo the
/// owner uploaded explicitly, and the cleanup queue must survive a restart
/// so a rolled-back contact create is not silently orphaned.
#[tokio::test]
async fn user_photo_insert_if_absent_and_contact_cleanup_queue() {
    let storage = mem_storage().await;

    assert!(
        storage
            .set_user_photo_if_absent("user@example.com", b"first", "image/jpeg")
            .await
            .unwrap(),
        "the first insert must win"
    );
    assert!(
        !storage
            .set_user_photo_if_absent("user@example.com", b"second", "image/png")
            .await
            .unwrap(),
        "an existing photo must not be overwritten"
    );
    let stored = storage
        .get_user_photo("user@example.com")
        .await
        .unwrap()
        .expect("photo");
    assert_eq!(stored.data, b"first");
    assert_eq!(stored.content_type, "image/jpeg");

    storage
        .enqueue_contact_cleanup("user@example.com", "card-a", Some("etag-a"))
        .await
        .unwrap();
    // Idempotent: the same orphan enqueued twice is one row, and the FIRST
    // fingerprint (the one describing the abandoned object) is kept.
    storage
        .enqueue_contact_cleanup("user@example.com", "card-a", Some("etag-later"))
        .await
        .unwrap();
    storage
        .enqueue_contact_cleanup("user@example.com", "card-b", None)
        .await
        .unwrap();
    storage
        .enqueue_contact_cleanup("other@example.com", "card-c", None)
        .await
        .unwrap();
    let pending = storage
        .pending_contact_cleanup("user@example.com", 10)
        .await
        .unwrap();
    assert_eq!(
        pending,
        vec![
            ("card-a".to_string(), Some("etag-a".to_string())),
            ("card-b".to_string(), None),
        ]
    );

    storage
        .delete_contact_cleanup("user@example.com", "card-a")
        .await
        .unwrap();
    let pending = storage
        .pending_contact_cleanup("user@example.com", 10)
        .await
        .unwrap();
    assert_eq!(pending, vec![("card-b".to_string(), None)]);
    // The limit is honoured oldest-first.
    assert_eq!(
        storage
            .pending_contact_cleanup("other@example.com", 1)
            .await
            .unwrap(),
        vec![("card-c".to_string(), None)]
    );
}

/// A refused cleanup must not starve the queue: rotating it moves it behind
/// every never-attempted row (the sweep re-selects the oldest `limit` ids).
#[tokio::test]
async fn rotate_contact_cleanup_moves_a_refused_id_to_the_back() {
    let storage = mem_storage().await;
    for id in ["a", "b", "c"] {
        storage
            .enqueue_contact_cleanup("u@example.com", id, None)
            .await
            .unwrap();
    }
    storage
        .rotate_contact_cleanup("u@example.com", "a", Some("etag-a"))
        .await
        .unwrap();
    assert_eq!(
        storage
            .pending_contact_cleanup("u@example.com", 10)
            .await
            .unwrap(),
        vec![
            ("b".to_string(), None),
            ("c".to_string(), None),
            ("a".to_string(), Some("etag-a".to_string())),
        ],
        "a refused id goes to the back without being lost, keeping its fingerprint"
    );
    // Rotation is idempotent in effect and never duplicates the row.
    storage
        .rotate_contact_cleanup("u@example.com", "a", Some("etag-a"))
        .await
        .unwrap();
    assert_eq!(
        storage
            .pending_contact_cleanup("u@example.com", 10)
            .await
            .unwrap(),
        vec![
            ("b".to_string(), None),
            ("c".to_string(), None),
            ("a".to_string(), Some("etag-a".to_string())),
        ]
    );
}

/// Rotating an id a concurrent sweep already completed must not revive it.
#[tokio::test]
async fn rotate_contact_cleanup_does_not_revive_a_completed_record() {
    let storage = mem_storage().await;
    storage
        .enqueue_contact_cleanup("u@example.com", "a", None)
        .await
        .unwrap();
    storage
        .delete_contact_cleanup("u@example.com", "a")
        .await
        .unwrap();
    storage
        .rotate_contact_cleanup("u@example.com", "a", None)
        .await
        .unwrap();
    assert!(
        storage
            .pending_contact_cleanup("u@example.com", 10)
            .await
            .unwrap()
            .is_empty(),
        "a row deleted by another sweep must not be re-inserted"
    );
}

/// A mailbox that has handed out its whole 48-bit space is a PERMANENT
/// exhaustion, reported as the typed `GidReserveError::Exhausted` so the ROP
/// answers `NotEnoughMemory` rather than a retryable `DiskError`.
#[tokio::test]
async fn exhausted_replica_gid_space_is_a_typed_error() {
    let storage = mem_storage().await;
    storage
        .reserve_replica_gids("u@example.com", 1)
        .await
        .expect("seed the counter row");
    sqlx::query("UPDATE mapi_gid_counter SET next_gid = ?1 WHERE owner = ?2")
        .bind((1i64 << 48) - 1)
        .bind("u@example.com")
        .execute(storage.pool())
        .await
        .expect("force the counter to the top");
    match storage.reserve_replica_gids("u@example.com", 10).await {
        Err(GidReserveError::Exhausted) => {}
        other => panic!("expected Exhausted, got {other:?}"),
    }
}

/// A stored counter BELOW the client half (bit 47 clear) is corruption: it
/// could alias a store-derived ObjectId, so the reservation is a storage
/// error (NOT `Exhausted`) and the counter is left untouched.
#[tokio::test]
async fn corrupt_gid_counter_below_the_client_half_is_refused() {
    let storage = mem_storage().await;
    sqlx::query("INSERT INTO mapi_gid_counter (owner, next_gid) VALUES (?1, 0)")
        .bind("u@example.com")
        .execute(storage.pool())
        .await
        .expect("seed corrupt counter");
    let err = storage
        .reserve_replica_gids("u@example.com", 3)
        .await
        .expect_err("a sub-client-half counter must be refused");
    assert!(
        matches!(err, super::GidReserveError::Storage(_)),
        "a corrupt counter is a storage error, not exhaustion"
    );
    let current: i64 = sqlx::query_scalar("SELECT next_gid FROM mapi_gid_counter WHERE owner = ?1")
        .bind("u@example.com")
        .fetch_one(storage.pool())
        .await
        .expect("read counter");
    assert_eq!(current, 0, "the corrupt counter is left unchanged");
}

/// Writer-vs-writer contention (the Sync completion path is the only writer,
/// but two devices/collections can finish at the same instant). Every write
/// must succeed within `busy_timeout` and the last value per key must be the
/// one that was written — a silently swallowed `SQLITE_BUSY` is a lost SyncKey.
#[tokio::test]
async fn concurrent_writers_never_fail_or_lose_a_sync_key() {
    let (_dir, url) = temp_db_url("writer-writer");
    let storage = Storage::new(&url).await.expect("storage");
    storage.init_schema().await.expect("schema");

    const WRITERS: usize = 8;
    const ITERS: usize = 40;
    let owner = "user@example.com";
    let mut handles = Vec::new();
    for writer in 0..WRITERS {
        let storage = storage.clone();
        handles.push(tokio::spawn(async move {
            let collection = format!("collection-{writer}");
            for i in 0..ITERS {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                storage
                    .set_sync_key(owner, &collection, &format!("key-{writer}-{i}"), None)
                    .await
                    .expect("concurrent sync-key write");
            }
        }));
    }
    for handle in handles {
        handle.await.expect("writer task");
    }
    for writer in 0..WRITERS {
        let (key, _) = storage
            .get_sync_key(owner, &format!("collection-{writer}"))
            .await
            .expect("read sync key")
            .expect("row exists");
        assert_eq!(
            key,
            format!("key-{writer}-{}", ITERS - 1),
            "writer {writer}'s final SyncKey must survive"
        );
    }
}

/// Writer-vs-reader contention: the Ping tick only reads. A reader must never
/// observe a partial/empty journal while committed rows exist, and its view
/// must be monotonic across the whole write burst (WAL snapshot isolation).
#[tokio::test]
async fn concurrent_reader_sees_a_monotonic_journal_while_a_writer_runs() {
    let (_dir, url) = temp_db_url("reader-writer");
    let storage = Storage::new(&url).await.expect("storage");
    storage.init_schema().await.expect("schema");

    const ROWS: usize = 60;
    let owner = "user@example.com";
    let writer = {
        let storage = storage.clone();
        tokio::spawn(async move {
            for i in 0..ROWS {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                storage
                    .upsert_item_map(
                        owner,
                        "cal/user/evt.ics",
                        &format!("res-{i}"),
                        &format!("srv-{i}"),
                        "uid",
                        "\"etag\"",
                    )
                    .await
                    .expect("journal write");
            }
        })
    };
    let reader = {
        let storage = storage.clone();
        tokio::spawn(async move {
            let mut last = 0usize;
            for _ in 0..80 {
                let rows = storage
                    .list_journal_since_seq(owner, 0)
                    .await
                    .expect("journal read");
                assert!(
                    rows.len() >= last,
                    "journal read regressed: {} after {}",
                    rows.len(),
                    last
                );
                last = rows.len();
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
            last
        })
    };
    writer.await.expect("writer");
    let seen = reader.await.expect("reader");
    assert!(seen > 0, "the reader must observe committed rows");
    let final_rows = storage
        .list_journal_since_seq(owner, 0)
        .await
        .expect("final journal read");
    assert_eq!(
        final_rows.len(),
        ROWS,
        "every committed journal row must be visible"
    );
}
