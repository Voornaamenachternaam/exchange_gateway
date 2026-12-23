//! Durability across a gateway restart: every piece of state a client relies
//! on to avoid re-uploading or re-downloading data must survive closing and
//! reopening the SQLite database (the real restart path, not a second pool on
//! the same open handle).

use exchange_gateway::storage::{FolderUpsertParams, MeetingRsvpRecord, Storage};
use std::path::PathBuf;

struct TestDb {
    path: PathBuf,
    url: String,
}

impl TestDb {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let path = std::env::temp_dir().join(format!(
            "gw-durability-{tag}-{}-{nanos}.db",
            std::process::id()
        ));
        // Create the file EXCLUSIVELY: `mode=rwc` alone would silently reuse a
        // database left by a previous run with the same name, so the test could
        // pass against stale state instead of exercising a fresh gateway.
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .expect("create a fresh durability database");
        let url = format!("sqlite://{}?mode=rwc", path.display());
        Self { path, url }
    }

    async fn open(&self) -> Storage {
        let storage = Storage::new(&self.url).await.expect("open storage");
        storage.init_schema().await.expect("schema");
        storage
    }
}

impl Drop for TestDb {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.path.display()));
        }
    }
}

async fn close(storage: Storage) {
    storage.pool().close().await;
    drop(storage);
}

#[tokio::test]
async fn restart_preserves_sync_state_calendar_ledger_and_folders() {
    let db = TestDb::new("sync");
    {
        let storage = db.open().await;
        storage
            .set_sync_key(
                "alice@example.com",
                "collection-1",
                "key-42",
                Some("query-state-7"),
            )
            .await
            .expect("sync key");
        storage
            .set_calendar_stream_init("alice@example.com", "collection-1")
            .await
            .expect("stream init");
        storage
            .upsert_calendar_delivery("alice@example.com", "collection-1", "event-1", "etag-1")
            .await
            .expect("delivery");
        storage
            .upsert_folder_journaled(
                FolderUpsertParams {
                    owner: "alice@example.com",
                    server_id: "folder-1",
                    parent_id: "0",
                    display_name: "Projects",
                    folder_type: 12,
                    backend_kind: "jmap",
                    backend_id: "mbx-1",
                },
                "folder-add",
            )
            .await
            .expect("folder");
        close(storage).await;
    }

    let storage = db.open().await;
    let (key, token) = storage
        .get_sync_key("alice@example.com", "collection-1")
        .await
        .expect("read sync key")
        .expect("sync key exists");
    assert_eq!(key, "key-42");
    assert_eq!(token.as_deref(), Some("query-state-7"));
    assert!(
        storage
            .calendar_stream_init("alice@example.com", "collection-1")
            .await
            .expect("read stream init"),
        "the calendar stream must still be initialized"
    );
    let ledger = storage
        .list_calendar_deliveries("alice@example.com", "collection-1")
        .await
        .expect("read ledger");
    assert_eq!(ledger.get("event-1").map(String::as_str), Some("etag-1"));
    let folder = storage
        .get_folder("alice@example.com", "folder-1")
        .await
        .expect("read folder")
        .expect("folder exists");
    assert_eq!(folder.display_name, "Projects");
    assert_eq!(folder.backend_id, "mbx-1");
}

#[tokio::test]
async fn restart_preserves_mapi_mailbox_state() {
    let db = TestDb::new("mapi");
    {
        let storage = db.open().await;
        storage
            .set_mapi_receive_folder("alice@example.com", "IPM.Note", "IPM.Note", 0x1234, 99)
            .await
            .expect("receive folder");
        storage
            .set_mapi_draft_bcc(
                "alice@example.com",
                "draft-9",
                &["secret@example.com".to_string()],
            )
            .await
            .expect("draft bcc");
        storage
            .upsert_meeting_rsvp(&MeetingRsvpRecord {
                owner: "alice@example.com",
                uid: "meeting-9",
                instance_key: "",
                decision: 1,
                sequence: 2,
                message_id: Some("reply-9"),
                calendar_server_id: Some("event-9"),
            })
            .await
            .expect("rsvp");
        close(storage).await;
    }

    let storage = db.open().await;
    let folders = storage
        .get_mapi_receive_folders("alice@example.com")
        .await
        .expect("receive folders");
    assert_eq!(folders.len(), 1);
    assert_eq!(folders[0].2, 0x1234);
    assert_eq!(
        storage
            .get_mapi_draft_bcc("alice@example.com", "draft-9")
            .await
            .expect("draft bcc"),
        vec!["secret@example.com".to_string()]
    );
    let rsvp = storage
        .get_meeting_rsvp("alice@example.com", "meeting-9", "")
        .await
        .expect("rsvp read")
        .expect("rsvp row");
    assert_eq!(rsvp.decision, 1);
    assert_eq!(rsvp.sequence, 2);
}

/// An EWS `SetUserConfiguration` object (a calendar client's working hours, a
/// category list) is mailbox state: a gateway restart must serve the same
/// dictionary, not fall back to the gateway default.
#[tokio::test]
async fn restart_preserves_ews_user_configuration() {
    let db = TestDb::new("usercfg");
    let first_change_key = {
        let storage = db.open().await;
        let change_key = storage
            .put_user_config(
                "alice@example.com",
                "calendar",
                "WorkHours",
                None,
                Some("<t:WorkingHours/>"),
                None,
            )
            .await
            .expect("put user config");
        close(storage).await;
        change_key
    };

    let storage = db.open().await;
    let row = storage
        .get_user_config("alice@example.com", "calendar", "WorkHours")
        .await
        .expect("read user config")
        .expect("the object survives the restart");
    assert_eq!(row.xml_data.as_deref(), Some("<t:WorkingHours/>"));
    assert_eq!(
        row.change_key, first_change_key,
        "the persisted change key must be served unchanged"
    );
}

#[tokio::test]
async fn restart_never_reissues_a_reserved_gid_range() {
    let db = TestDb::new("gid");
    let first = {
        let storage = db.open().await;
        let first = storage
            .reserve_replica_gids("alice@example.com", 5)
            .await
            .expect("first reservation");
        close(storage).await;
        first
    };

    let storage = db.open().await;
    let second = storage
        .reserve_replica_gids("alice@example.com", 5)
        .await
        .expect("second reservation");
    // EXACT continuation, not merely "not lower": a reseed (a lost counter)
    // starts at a fresh random value that is usually HIGHER, so `>=` would
    // pass while the persisted counter was not honoured at all.
    assert_eq!(
        second,
        first + 5,
        "a restart must continue the persisted counter exactly: first={first}, second={second}"
    );
}
