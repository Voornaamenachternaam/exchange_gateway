//! SQLite pool concurrency contract (ROADMAP item 14, AUDIT.md §19).
//!
//! The pool is the single writer for every session, so its guarantees are
//! load-bearing: (a) it really serves `POOL_SIZE` connections, (b) every pooled
//! connection carries the busy timeout, so a writer WAITS for a concurrent
//! writer instead of failing with `SQLITE_BUSY`, and (c) reads never block on
//! the writer (WAL) and never fail under more readers than connections.
//!
//! Unlike the §19 mix test, these drive the pool DIRECTLY so a pool
//! misconfiguration is what fails, not a timing assumption about a handler.

use super::Storage;
use std::time::Duration;

fn temp_db_url(tag: &str) -> (std::path::PathBuf, String) {
    let dir = std::env::temp_dir().join(format!(
        "gateway-pool-{tag}-{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let db = dir.join("gateway.db");
    let url = format!("sqlite://{}?mode=rwc", db.display());
    (dir, url)
}

async fn file_storage(tag: &str) -> (std::path::PathBuf, Storage) {
    let (dir, url) = temp_db_url(tag);
    let storage = Storage::new(&url).await.expect("storage");
    storage.init_schema().await.expect("init schema");
    (dir, storage)
}

/// The pool must actually hand out `POOL_SIZE` connections at once, and no
/// more. Mutation caught: a pool configured with one connection (the
/// `:memory:` branch applied to file DBs) makes the concurrent acquire fail.
#[tokio::test]
async fn pool_serves_exactly_its_configured_connection_count() {
    let (_dir, storage) = file_storage("size").await;
    let mut conns = Vec::new();
    for i in 0..Storage::POOL_SIZE {
        let conn = tokio::time::timeout(Duration::from_secs(5), storage.pool().acquire())
            .await
            .unwrap_or_else(|_| panic!("connection {i} was not served within 5s"))
            .expect("acquire");
        conns.push(conn);
    }
    // One more must NOT be served while all of them are held.
    assert!(
        tokio::time::timeout(Duration::from_millis(200), storage.pool().acquire())
            .await
            .is_err(),
        "the pool must not exceed its configured size"
    );
    // `clear` drops each held connection (releasing its pool slot); `drop` on
    // the Vec is the same thing but reads as a no-op to linters.
    conns.clear();
    // Released connections are reusable.
    let _again = tokio::time::timeout(Duration::from_secs(5), storage.pool().acquire())
        .await
        .expect("released connections must be reusable")
        .expect("acquire");
}

/// A writer must WAIT OUT a concurrent write transaction and then succeed.
///
/// This is the busy-timeout contract: without `busy_timeout` on the pooled
/// connection, the second writer fails immediately with `SQLITE_BUSY` instead
/// of waiting, which surfaces as a spurious `DiskError` on a Sync write.
#[tokio::test]
async fn a_writer_waits_for_a_concurrent_transaction_instead_of_failing() {
    let (_dir, storage) = file_storage("busy").await;

    // Connection 1 takes the write lock and holds it.
    let mut holder = storage.pool().acquire().await.expect("acquire holder");
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut *holder)
        .await
        .expect("begin immediate");
    sqlx::query(
        "INSERT INTO sync_state (owner, collection_id, sync_key, token) VALUES ('holder', 'f', 'k', NULL)",
    )
    .execute(&mut *holder)
    .await
    .expect("holder write");

    // Connection 2 tries to write. It must be BLOCKED, not failed.
    let writer = {
        let storage = storage.clone();
        tokio::spawn(async move {
            storage
                .set_sync_key("waiter@example.com", "inbox", "key-1", None)
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert!(
        !writer.is_finished(),
        "the second writer must be waiting on the write lock, not failing"
    );

    sqlx::query("COMMIT")
        .execute(&mut *holder)
        .await
        .expect("holder commit");
    drop(holder);

    let result = tokio::time::timeout(Duration::from_secs(10), writer)
        .await
        .expect("the waiting writer must complete once the lock is released")
        .expect("writer task");
    result.expect("the waiting writer must succeed, not surface SQLITE_BUSY");

    // Both writes are durable.
    let holder_key: String =
        sqlx::query_scalar("SELECT sync_key FROM sync_state WHERE owner = 'holder'")
            .fetch_one(storage.pool())
            .await
            .expect("holder row");
    assert_eq!(holder_key, "k");
    let waiter_key: String =
        sqlx::query_scalar("SELECT sync_key FROM sync_state WHERE owner = 'waiter@example.com'")
            .fetch_one(storage.pool())
            .await
            .expect("waiter row");
    assert_eq!(waiter_key, "key-1");
}

/// More concurrent READERS than pooled connections must all be served, and a
/// concurrent writer must not make any read fail or see a partial result.
///
/// Mutation caught: a non-WAL journal (readers block on / fail against the
/// writer) or a pool smaller than the read fan-out with no queueing.
#[tokio::test]
async fn reads_are_served_past_the_connection_count_and_never_fail() {
    const READERS: usize = 40; // 4× the pool size
    const WRITES: i64 = 25;

    let (_dir, storage) = file_storage("readers").await;
    storage
        .set_sync_key("owner@example.com", "inbox", "k0", None)
        .await
        .expect("seed");

    let mut handles = Vec::new();
    for _ in 0..READERS {
        let storage = storage.clone();
        handles.push(tokio::spawn(async move {
            for _ in 0..10 {
                let key = storage
                    .get_sync_key("owner@example.com", "inbox")
                    .await
                    .expect("a concurrent read must never fail");
                assert!(key.is_some(), "the seeded row must stay visible");
            }
        }));
    }
    let writer = {
        let storage = storage.clone();
        tokio::spawn(async move {
            for i in 0..WRITES {
                tokio::time::sleep(Duration::from_millis(1)).await;
                storage
                    .set_sync_key("owner@example.com", "inbox", &format!("k{i}"), None)
                    .await
                    .expect("a concurrent write must never fail");
            }
        })
    };
    for handle in handles {
        handle.await.expect("reader panicked");
    }
    writer.await.expect("writer panicked");

    let (final_key, _token) = storage
        .get_sync_key("owner@example.com", "inbox")
        .await
        .expect("read")
        .expect("row");
    assert_eq!(
        final_key, "k24",
        "every write must be applied in order without a lost update"
    );
}
