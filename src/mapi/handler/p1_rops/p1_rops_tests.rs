//! Tests for the P1 feature-completeness ROP arms (ROADMAP item 11).
//!
//! Every test drives the REAL `execute_one_rop` dispatch (and, for the
//! alignment proofs, the full `handle()` Execute chain with a `RopRelease`
//! sentinel), so the assertions cover the exact response shapes: RopId echo,
//! handle index, `ReturnValue` and every trailing field of the documented
//! response buffers.

use super::super::{MapiState, RopContext};
use crate::auth::AuthVerifier;
use crate::config::Config;
use crate::mapi::rops::{Buf, RopErrorCode, RopId};
use crate::mapi::session::{FolderKind, Handle, SessionPrincipal, TableRow};
use uuid::Uuid;

/// Drive one ROP through `execute_one_rop`, returning its response bytes.
/// `body` is the RopId byte followed by the request buffer.
async fn dispatch(state: &MapiState, sid: &Uuid, body: &[u8]) -> Vec<u8> {
    let mut cur = Buf::new(body);
    cur.take_u8().ok(); // consume RopId (dispatcher convention)
    let mut out = Vec::new();
    let snap = state.sessions.get(sid).expect("session");
    super::super::execute_one_rop(
        RopId::from_u8(body[0]),
        &mut cur,
        &mut out,
        &RopContext {
            session_id: sid,
            sessions: &state.sessions,
            snap: &snap,
            jmap: None,
            caldav: None,
            carddav: None,
            cfg: &state.cfg,
            username: "u@example.com",
            password: None,
            logon_id: 0,
            subscription_manager: None,
            push_registry: &std::sync::Arc::new(crate::jmap_push::PushMonitorRegistry::new()),
            storage: state.storage.as_ref(),
        },
    )
    .await
    .expect("dispatch ok");
    out
}

/// The `ReturnValue` word of a response (bytes 2..6).
fn rv_of(out: &[u8]) -> u32 {
    assert!(out.len() >= 6, "response too short: {out:?}");
    u32::from_le_bytes([out[2], out[3], out[4], out[5]])
}

/// A session with a live Folder handle at index 3 (the probe-test layout).
fn state_with_folder_handle() -> (MapiState, Uuid) {
    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_enabled = true;
    let state = MapiState::new(cfg, std::sync::Arc::new(AuthVerifier::new(&Config::default())));
    let sid = state
        .sessions
        .create(SessionPrincipal {
            email: "u@example.com".into(),
            basic_auth: true,
        });
    install_folder(&state, &sid, 3, "I");
    (state, sid)
}

/// A session with a durable store (`sqlite::memory:`, schema applied).
async fn state_with_storage() -> (MapiState, Uuid) {
    let (state, sid) = state_with_folder_handle();
    let storage = std::sync::Arc::new(
        crate::storage::Storage::new("sqlite::memory:")
            .await
            .expect("open sqlite"),
    );
    storage.init_schema().await.expect("init schema");
    let state = state.with_storage(storage);
    (state, sid)
}

fn install_folder(state: &MapiState, sid: &Uuid, idx: u8, backend: &str) {
    state.sessions.with_session_mut(sid, |s| {
        s.set_handle(
            idx,
            Handle::Folder {
                backend_id: backend.into(),
                kind: FolderKind::Mail,
            },
        );
    });
}

/// Install a Table handle with `rows` at `idx`.
fn install_table(state: &MapiState, sid: &Uuid, idx: u8, rows: Vec<TableRow>) {
    let total = rows.len() as u64;
    state.sessions.with_session_mut(sid, |s| {
        s.set_handle(
            idx,
            Handle::Table {
                kind: FolderKind::Mail,
                parent_handle: 0,
                parent_backend_id: String::new(),
                column_set: Vec::new(),
                rows,
                window_start: 0,
                page_source: None,
                cursor: 0,
                total,
                restriction: crate::mapi::restrict::SRestriction::default(),
                sort_orders: Vec::new(),
                next_bookmark: 0,
            },
        );
    });
}

// ---------------------------------------------------------------------------
// LongTermId family
// ---------------------------------------------------------------------------

#[tokio::test]
async fn long_term_id_roundtrip_is_durable_and_starts_at_one() {
    let (state, sid) = state_with_storage().await;
    // First conversion of object id 7 allocates sequence 1.
    let mut body = vec![0x43, 0x00, 0x03];
    body.extend_from_slice(&7u64.to_le_bytes());
    let out = dispatch(&state, &sid, &body).await;
    assert_eq!(out[0], 0x43, "RopId echo");
    assert_eq!(out[1], 0x03, "InputHandleIndex echo");
    assert_eq!(rv_of(&out), 0, "first allocation succeeds");
    assert_eq!(&out[6..22], super::gateway_store_guid(), "store GUID");
    assert_eq!(&out[22..28], &1u64.to_le_bytes()[..6], "seq starts at 1");
    // The inverse maps back to the SAME object id.
    let mut body = vec![0x44, 0x00, 0x03];
    body.extend_from_slice(&super::gateway_store_guid());
    body.extend_from_slice(&1u64.to_le_bytes()[..6]);
    body.extend_from_slice(&[0, 0]);
    let out = dispatch(&state, &sid, &body).await;
    assert_eq!(rv_of(&out), 0, "inverse succeeds");
    assert_eq!(&out[6..14], &7u64.to_le_bytes(), "object id round-trips");
    // A second LongTermIdFromId of the same object returns the SAME seq.
    let mut body = vec![0x43, 0x00, 0x03];
    body.extend_from_slice(&7u64.to_le_bytes());
    let out = dispatch(&state, &sid, &body).await;
    assert_eq!(&out[22..28], &1u64.to_le_bytes()[..6], "seq is stable");
    // A new object id allocates the NEXT sequence.
    let mut body = vec![0x43, 0x00, 0x03];
    body.extend_from_slice(&9u64.to_le_bytes());
    let out = dispatch(&state, &sid, &body).await;
    assert_eq!(&out[22..28], &2u64.to_le_bytes()[..6], "seq advances");
}

#[tokio::test]
async fn id_from_long_term_id_rejects_foreign_guids() {
    let (state, sid) = state_with_storage().await;
    let mut foreign = vec![0x44, 0x00, 0x03];
    foreign.extend_from_slice(&[0x11u8; 16]);
    foreign.extend_from_slice(&3u64.to_le_bytes()[..6]);
    foreign.extend_from_slice(&[0, 0]);
    let out = dispatch(&state, &sid, &foreign).await;
    assert_eq!(
        RopErrorCode::from_u32(rv_of(&out)),
        RopErrorCode::NotFound,
        "a foreign database GUID names no gateway object"
    );
}

#[tokio::test]
async fn long_term_id_without_storage_fails_closed() {
    let (state, sid) = state_with_folder_handle();
    let mut body = vec![0x43, 0x00, 0x03];
    body.extend_from_slice(&7u64.to_le_bytes());
    let out = dispatch(&state, &sid, &body).await;
    assert_eq!(RopErrorCode::from_u32(rv_of(&out)), RopErrorCode::DiskError);
}

// ---------------------------------------------------------------------------
// Per-user family
// ---------------------------------------------------------------------------

#[tokio::test]
async fn per_user_family_answers_the_honest_empty_not_found_no_support() {
    let (state, sid) = state_with_folder_handle();
    // GetPerUserLongTermIds: the exact EMPTY set. The request carries the
    // header + DatabaseGuid(16) + Start(4) ([MS-OXCROPS] §2.2.3.10.1).
    let mut body = vec![0x60, 0x00, 0x03];
    body.extend_from_slice(&[0u8; 16]);
    body.extend_from_slice(&0u32.to_le_bytes());
    let out = dispatch(&state, &sid, &body).await;
    assert_eq!(out[0], 0x60);
    assert_eq!(rv_of(&out), 0);
    assert_eq!(&out[6..8], &0u16.to_le_bytes(), "LongTermIdCount = 0");
    // GetPerUserGuid: no per-user replica exists.
    let mut body = vec![0x61, 0x00, 0x03];
    body.extend_from_slice(&[0u8; 24]);
    let out = dispatch(&state, &sid, &body).await;
    assert_eq!(
        RopErrorCode::from_u32(rv_of(&out)),
        RopErrorCode::NotFound
    );
    // ReadPerUserInformation: no per-user data stored.
    let mut body = vec![0x63, 0x00, 0x03];
    body.extend_from_slice(&[0u8; 24]);
    body.push(0x00);
    body.extend_from_slice(&0u32.to_le_bytes());
    body.extend_from_slice(&0u16.to_le_bytes());
    let out = dispatch(&state, &sid, &body).await;
    assert_eq!(
        RopErrorCode::from_u32(rv_of(&out)),
        RopErrorCode::NotFound
    );
    // WritePerUserInformation: exact consumption then refusal.
    let mut body = vec![0x64, 0x00, 0x03];
    body.extend_from_slice(&[0u8; 24]);
    body.push(0x01);
    body.extend_from_slice(&0u32.to_le_bytes());
    body.extend_from_slice(&0u16.to_le_bytes());
    body.extend_from_slice(&[0u8; 16]);
    let out = dispatch(&state, &sid, &body).await;
    assert_eq!(
        RopErrorCode::from_u32(rv_of(&out)),
        RopErrorCode::NoSupport
    );
}

// ---------------------------------------------------------------------------
// Spooler / transport
// ---------------------------------------------------------------------------

#[tokio::test]
async fn spooler_lock_follows_set_spooler_gate_and_queue_semantics() {
    let (state, sid) = state_with_folder_handle();
    let lock = |id: u8, state: u8| {
        let mut b = vec![0x48, 0x00, 0x03];
        b.extend_from_slice(&(id as u64).to_le_bytes());
        b.push(state);
        b
    };
    // Before RopSetSpooler: ecNotSupported.
    let out = dispatch(&state, &sid, &lock(5, 0x01)).await;
    assert_eq!(
        RopErrorCode::from_u32(rv_of(&out)),
        RopErrorCode::NoSupport,
        "unmarked logon cannot lock"
    );
    // Mark the logon as the spooler.
    let out = dispatch(&state, &sid, &[0x47, 0x00, 0x03, 0x01]).await;
    assert_eq!(rv_of(&out), 0, "SetSpooler(1)");
    // Lock, re-lock, unlock, re-unlock.
    let out = dispatch(&state, &sid, &lock(5, 0x01)).await;
    assert_eq!(rv_of(&out), 0, "first lock");
    let out = dispatch(&state, &sid, &lock(5, 0x01)).await;
    assert_eq!(
        RopErrorCode::from_u32(rv_of(&out)),
        RopErrorCode::NotInQueue,
        "locking a locked id"
    );
    let out = dispatch(&state, &sid, &lock(5, 0x00)).await;
    assert_eq!(rv_of(&out), 0, "unlock");
    let out = dispatch(&state, &sid, &lock(5, 0x00)).await;
    assert_eq!(
        RopErrorCode::from_u32(rv_of(&out)),
        RopErrorCode::NotInQueue,
        "unlocking an unlocked id"
    );
    // Junk lock state.
    let out = dispatch(&state, &sid, &lock(5, 0x02)).await;
    assert_eq!(
        RopErrorCode::from_u32(rv_of(&out)),
        RopErrorCode::InvalidParameter
    );
}

#[tokio::test]
async fn abort_submit_is_always_not_in_queue() {
    let (state, sid) = state_with_folder_handle();
    let mut body = vec![0x34, 0x00, 0x03];
    body.extend_from_slice(&[0u8; 16]);
    let out = dispatch(&state, &sid, &body).await;
    assert_eq!(out[0], 0x34);
    assert_eq!(
        RopErrorCode::from_u32(rv_of(&out)),
        RopErrorCode::NotInQueue,
        "submission is atomic; nothing can be pending"
    );
}

#[tokio::test]
async fn transport_new_mail_fails_closed_without_backend() {
    let (state, sid) = state_with_folder_handle();
    let mut body = vec![0x51, 0x00, 0x03];
    body.extend_from_slice(&[0u8; 16]);
    body.extend_from_slice(b"IPM.Note\0");
    body.extend_from_slice(&0u32.to_le_bytes());
    let out = dispatch(&state, &sid, &body).await;
    assert_eq!(
        RopErrorCode::from_u32(rv_of(&out)),
        RopErrorCode::DiskError,
        "no JMAP backend configured: fail closed, never a false ack"
    );
}

// ---------------------------------------------------------------------------
// Store / address info
// ---------------------------------------------------------------------------

#[tokio::test]
async fn address_types_owns_servers_ghosted_and_store_state() {
    let (state, sid) = state_with_folder_handle();
    // GetAddressTypes: exactly "SMTP".
    let out = dispatch(&state, &sid, &[0x49, 0x00, 0x03]).await;
    assert_eq!(out[0], 0x49);
    assert_eq!(rv_of(&out), 0);
    assert_eq!(&out[6..8], &1u16.to_le_bytes(), "AddressTypeCount = 1");
    assert_eq!(&out[8..10], &5u16.to_le_bytes(), "AddressTypeSize = 5");
    assert_eq!(&out[10..15], b"SMTP\0");
    // GetOwningServers: the empty private-store server set.
    let mut body = vec![0x42, 0x00, 0x03];
    body.extend_from_slice(&1u64.to_le_bytes());
    let out = dispatch(&state, &sid, &body).await;
    assert_eq!(rv_of(&out), 0);
    assert_eq!(&out[6..8], &0u16.to_le_bytes(), "OwningServersCount = 0");
    assert_eq!(&out[8..10], &0u16.to_le_bytes(), "CheapServersCount = 0");
    // PublicFolderIsGhosted: never ghosted in a private store.
    let mut body = vec![0x45, 0x00, 0x03];
    body.extend_from_slice(&1u64.to_le_bytes());
    let out = dispatch(&state, &sid, &body).await;
    assert_eq!(out[0], 0x45);
    assert_eq!(rv_of(&out), 0);
    assert_eq!(out[6], 0, "IsGhosted = 0");
    // GetStoreState: the steady state 0.
    let out = dispatch(&state, &sid, &[0x7B, 0x00, 0x03]).await;
    assert_eq!(out[0], 0x7B);
    assert_eq!(rv_of(&out), 0);
    assert_eq!(&out[6..10], &0u32.to_le_bytes(), "StoreState = 0");
}

#[tokio::test]
async fn get_transport_folder_fails_closed_without_backend() {
    let (state, sid) = state_with_folder_handle();
    let out = dispatch(&state, &sid, &[0x6D, 0x00, 0x03]).await;
    assert_eq!(
        RopErrorCode::from_u32(rv_of(&out)),
        RopErrorCode::DiskError,
        "no backend to resolve the queue folder: fail closed"
    );
}

// ---------------------------------------------------------------------------
// Local replica ids
// ---------------------------------------------------------------------------

#[tokio::test]
async fn local_replica_ids_allocate_monotonic_non_overlapping_ranges() {
    let (state, sid) = state_with_storage().await;
    let call = |count: u32| {
        let mut b = vec![0x7F, 0x00, 0x03];
        b.extend_from_slice(&count.to_le_bytes());
        b
    };
    // Zero requested ids is invalid.
    let out = dispatch(&state, &sid, &call(0)).await;
    assert_eq!(
        RopErrorCode::from_u32(rv_of(&out)),
        RopErrorCode::InvalidParameter
    );
    // First range.
    let out = dispatch(&state, &sid, &call(5)).await;
    assert_eq!(rv_of(&out), 0, "first allocation");
    assert_eq!(&out[6..22], super::gateway_store_guid());
    assert_eq!(&out[22..28], &0u64.to_le_bytes()[..6], "range starts at 0");
    // Second range starts exactly after the first (never overlapping).
    let out = dispatch(&state, &sid, &call(3)).await;
    assert_eq!(rv_of(&out), 0, "second allocation");
    assert_eq!(&out[22..28], &5u64.to_le_bytes()[..6], "advances by 5");
}

#[tokio::test]
async fn midset_deleted_validates_range_ordering() {
    let (state, sid) = state_with_folder_handle();
    // One range: min counter 1, max counter 2 (DatabaseGuid 16 zero bytes
    // + counter 6 + pad 2 each). Frame: DataSize(2) + count(4) + 48.
    let mut ok = vec![0x93, 0x00, 0x03];
    let data_size: u16 = 4 + 48;
    ok.extend_from_slice(&data_size.to_le_bytes());
    ok.extend_from_slice(&1u32.to_le_bytes());
    ok.extend_from_slice(&[0u8; 16]);
    ok.extend_from_slice(&1u64.to_le_bytes()[..6]);
    ok.extend_from_slice(&[0, 0]);
    ok.extend_from_slice(&[0u8; 16]);
    ok.extend_from_slice(&2u64.to_le_bytes()[..6]);
    ok.extend_from_slice(&[0, 0]);
    let out = dispatch(&state, &sid, &ok).await;
    assert_eq!(rv_of(&out), 0, "an ordered range is accepted");
    // min > max is ecInvalidParameter.
    let mut bad = vec![0x93, 0x00, 0x03];
    bad.extend_from_slice(&data_size.to_le_bytes());
    bad.extend_from_slice(&1u32.to_le_bytes());
    bad.extend_from_slice(&[0u8; 16]);
    bad.extend_from_slice(&3u64.to_le_bytes()[..6]);
    bad.extend_from_slice(&[0, 0]);
    bad.extend_from_slice(&[0u8; 16]);
    bad.extend_from_slice(&1u64.to_le_bytes()[..6]);
    bad.extend_from_slice(&[0, 0]);
    let out = dispatch(&state, &sid, &bad).await;
    assert_eq!(
        RopErrorCode::from_u32(rv_of(&out)),
        RopErrorCode::InvalidParameter
    );
}

// ---------------------------------------------------------------------------
// Receive folders
// ---------------------------------------------------------------------------

#[tokio::test]
async fn receive_folder_walks_class_hierarchy_most_specific_first() {
    let (state, sid) = state_with_storage().await;
    // An explicit assignment for "IPM.Note".
    state
        .storage
        .as_ref()
        .expect("storage")
        .set_mapi_receive_folder("u@example.com", "IPM.Note", "B")
        .await
        .expect("seed assignment");
    let get = |class: &str| {
        let mut b = vec![0x27, 0x00, 0x03];
        b.extend_from_slice(class.as_bytes());
        b.push(0);
        b
    };
    // Exact class: the assignment, echoed with ITS class.
    let out = dispatch(&state, &sid, &get("IPM.Note")).await;
    assert_eq!(rv_of(&out), 0);
    assert_eq!(
        &out[6..14],
        &crate::mapi::store::folder_id_from_backend("B").to_le_bytes()
    );
    // A more specific class inherits the ancestor assignment.
    let out = dispatch(&state, &sid, &get("IPM.Note.Microsoft")).await;
    assert_eq!(rv_of(&out), 0, "ancestor assignment applies");
    assert_eq!(
        &out[6..14],
        &crate::mapi::store::folder_id_from_backend("B").to_le_bytes()
    );
    // An unrelated class with no ancestor assignment needs the inbox: no
    // JMAP backend is wired, so it fails closed instead of inventing one.
    let out = dispatch(&state, &sid, &get("IPM.Voicemail")).await;
    assert_eq!(
        RopErrorCode::from_u32(rv_of(&out)),
        RopErrorCode::DiskError
    );
}

#[tokio::test]
async fn set_receive_folder_validates_class_and_fails_closed_without_backend() {
    let (state, sid) = state_with_folder_handle();
    let junk = |class: &[u8]| {
        let mut b = vec![0x26, 0x00, 0x03];
        b.extend_from_slice(&7u64.to_le_bytes());
        b.extend_from_slice(class);
        b.push(0);
        b
    };
    // A control byte in the class is junk.
    let out = dispatch(&state, &sid, &junk(b"IPM\x01Note")).await;
    assert_eq!(
        RopErrorCode::from_u32(rv_of(&out)),
        RopErrorCode::InvalidParameter
    );
    // A valid class without a JMAP backend fails closed (the folder id
    // cannot be resolved against a live hierarchy).
    let out = dispatch(&state, &sid, &junk(b"IPM.Note")).await;
    assert_eq!(RopErrorCode::from_u32(rv_of(&out)), RopErrorCode::DiskError);
}

#[tokio::test]
async fn receive_folder_table_lists_explicit_assignments_only() {
    let (state, sid) = state_with_storage().await;
    let storage = state.storage.as_ref().expect("storage");
    storage
        .set_mapi_receive_folder("u@example.com", "IPM.Note", "B")
        .await
        .expect("seed 1");
    storage
        .set_mapi_receive_folder("u@example.com", "IPM.Report", "C")
        .await
        .expect("seed 2");
    let out = dispatch(&state, &sid, &[0x68, 0x00, 0x03]).await;
    assert_eq!(out[0], 0x68);
    assert_eq!(rv_of(&out), 0);
    assert_eq!(
        &out[6..10],
        &2u32.to_le_bytes(),
        "RowCount(4) lists both explicit rows"
    );
    // No storage: fail closed with a typed DiskError envelope.
    let (plain, plain_sid) = state_with_folder_handle();
    let out = dispatch(&plain, &plain_sid, &[0x68, 0x00, 0x03]).await;
    assert_eq!(
        RopErrorCode::from_u32(rv_of(&out)),
        RopErrorCode::DiskError
    );
}

// ---------------------------------------------------------------------------
// Search criteria
// ---------------------------------------------------------------------------

/// A SetSearchCriteria request body for `restriction` over `folder_ids`.
fn set_criteria(input: u8, restriction: &[u8], folder_ids: &[u64], flags: u32) -> Vec<u8> {
    let mut b = vec![0x30, 0x00, input];
    b.extend_from_slice(&u16::try_from(restriction.len()).unwrap_or(u16::MAX).to_le_bytes());
    b.extend_from_slice(restriction);
    b.extend_from_slice(&u16::try_from(folder_ids.len()).unwrap_or(u16::MAX).to_le_bytes());
    for fid in folder_ids {
        b.extend_from_slice(&fid.to_le_bytes());
    }
    b.extend_from_slice(&flags.to_le_bytes());
    b
}

#[tokio::test]
async fn set_search_criteria_validates_before_persisting() {
    let (state, sid) = state_with_storage().await;
    // The And([]) restriction: [resAnd=0x00, count=0x0000].
    const AND_EMPTY: &[u8] = &[0x00, 0x00, 0x00];
    // Empty restriction AND empty scope: ecNotInitialized (0x80040605).
    let out = dispatch(&state, &sid, &set_criteria(3, &[], &[], 0)).await;
    assert_eq!(
        RopErrorCode::from_u32(rv_of(&out)),
        RopErrorCode::NotInitialized
    );
    // Scope includes the search folder itself: scope violation (0x00000490).
    let self_fid = crate::mapi::store::folder_id_from_backend("I");
    let out = dispatch(
        &state,
        &sid,
        &set_criteria(3, AND_EMPTY, &[self_fid], 0),
    )
    .await;
    assert_eq!(
        RopErrorCode::from_u32(rv_of(&out)),
        RopErrorCode::SearchFolderScopeViolation
    );
    // RECURSIVE and SHALLOW are mutually exclusive.
    let other = 0xDEAD_BEEF_0000_0001;
    let out = dispatch(
        &state,
        &sid,
        &set_criteria(3, AND_EMPTY, &[other], 0x0000_0004 | 0x0000_0008),
    )
    .await;
    assert_eq!(
        RopErrorCode::from_u32(rv_of(&out)),
        RopErrorCode::InvalidParameter
    );
    // A malformed restriction packet is rejected here, not at read-back.
    let out = dispatch(&state, &sid, &set_criteria(3, &[0xFE, 0x00], &[other], 0)).await;
    assert_eq!(
        RopErrorCode::from_u32(rv_of(&out)),
        RopErrorCode::InvalidParameter
    );
    // A well-formed request reaches the scope resolution, which fails
    // closed without a JMAP backend.
    let out = dispatch(&state, &sid, &set_criteria(3, AND_EMPTY, &[other], 0)).await;
    assert_eq!(RopErrorCode::from_u32(rv_of(&out)), RopErrorCode::DiskError);
    // A non-Folder handle is the wrong object type.
    install_table(&state, &sid, 4, Vec::new());
    let out = dispatch(&state, &sid, &set_criteria(4, AND_EMPTY, &[other], 0)).await;
    assert_eq!(
        RopErrorCode::from_u32(rv_of(&out)),
        RopErrorCode::InvalidObject
    );
}

#[tokio::test]
async fn get_search_criteria_echoes_persisted_criteria_or_not_search_folder() {
    let (state, sid) = state_with_storage().await;
    // A plain folder has no criteria: ecNotSearchFolder (0x00000461).
    let out = dispatch(&state, &sid, &[0x31, 0x00, 0x03, 0x01, 0x01, 0x01]).await;
    assert_eq!(
        RopErrorCode::from_u32(rv_of(&out)),
        RopErrorCode::NotSearchFolder
    );
    // Seed criteria directly and read them back with all include flags.
    let restriction: Vec<u8> = vec![0x00, 0x00, 0x00];
    state
        .storage
        .as_ref()
        .expect("storage")
        .set_mapi_search_criteria(
            "u@example.com",
            "I",
            &restriction,
            &[77, 88],
            &["scA".to_string()],
            0x0000_0004,
        )
        .await
        .expect("seed criteria");
    let out = dispatch(&state, &sid, &[0x31, 0x00, 0x03, 0x01, 0x01, 0x01]).await;
    assert_eq!(out[0], 0x31);
    assert_eq!(rv_of(&out), 0);
    // RestrictionData echo: size(2) + bytes.
    let rsize = u16::from_le_bytes([out[6], out[7]]);
    assert_eq!(rsize as usize, restriction.len(), "restriction echo size");
    assert_eq!(&out[8..8 + rsize as usize], &restriction);
    // LogonId byte echoes the request's 0x00.
    assert_eq!(out[8 + rsize as usize], 0x00, "LogonId echo");
    // FolderIds echo.
    let fcount_off = 8 + rsize as usize + 1;
    let fcount = u16::from_le_bytes([out[fcount_off], out[fcount_off + 1]]);
    assert_eq!(fcount, 2, "scope echo count");
    assert_eq!(
        &out[fcount_off + 2..fcount_off + 10],
        &77u64.to_le_bytes()
    );
    assert_eq!(
        &out[fcount_off + 10..fcount_off + 18],
        &88u64.to_le_bytes()
    );
    // SearchFlags: SEARCH_COMPLETE (0x1000) | SEARCH_RECURSIVE (0x04).
    let fl = u32::from_le_bytes([
        out[fcount_off + 18],
        out[fcount_off + 19],
        out[fcount_off + 20],
        out[fcount_off + 21],
    ]);
    assert_eq!(fl, 0x0000_1004, "complete + recursive");
    // Include flags at 0: sizes return 0 regardless of stored values.
    let out = dispatch(&state, &sid, &[0x31, 0x00, 0x03, 0x00, 0x00, 0x00]).await;
    assert_eq!(rv_of(&out), 0);
    assert_eq!(&out[6..8], &0u16.to_le_bytes(), "RestrictionDataSize = 0");
}

// ---------------------------------------------------------------------------
// Table-object ROPs
// ---------------------------------------------------------------------------

#[tokio::test]
async fn get_properties_list_serves_exact_per_handle_tag_sets() {
    let (state, sid) = state_with_folder_handle();
    // Folder handle: the 9-tag folder set.
    let out = dispatch(&state, &sid, &[0x09, 0x00, 0x03]).await;
    assert_eq!(out[0], 0x09);
    assert_eq!(rv_of(&out), 0);
    let count = u16::from_le_bytes([out[6], out[7]]);
    assert_eq!(count, 9, "the folder tag set");
    // Unbound index: ecNotFound.
    let out = dispatch(&state, &sid, &[0x09, 0x00, 0x07]).await;
    assert_eq!(RopErrorCode::from_u32(rv_of(&out)), RopErrorCode::NotFound);
    // A Table handle is not a property object: ecNotSupported.
    install_table(&state, &sid, 4, Vec::new());
    let out = dispatch(&state, &sid, &[0x09, 0x00, 0x04]).await;
    assert_eq!(RopErrorCode::from_u32(rv_of(&out)), RopErrorCode::NoSupport);
}

#[tokio::test]
async fn query_columns_all_serves_tables_only() {
    let (state, sid) = state_with_folder_handle();
    install_table(
        &state,
        &sid,
        4,
        vec![TableRow {
            row_id: 0x11,
            cells: Vec::new(),
            source: None,
        }],
    );
    let out = dispatch(&state, &sid, &[0x37, 0x00, 0x04]).await;
    assert_eq!(out[0], 0x37);
    assert_eq!(rv_of(&out), 0);
    let count = u16::from_le_bytes([out[6], out[7]]);
    assert_eq!(
        count as usize,
        crate::mapi::store::all_message_tags().len(),
        "a source-less row falls back to the message set"
    );
    // The Folder handle: a Table-object ROP on a non-Table handle.
    let out = dispatch(&state, &sid, &[0x37, 0x00, 0x03]).await;
    assert_eq!(RopErrorCode::from_u32(rv_of(&out)), RopErrorCode::NoSupport);
    // Unbound: ecNotFound.
    let out = dispatch(&state, &sid, &[0x37, 0x00, 0x07]).await;
    assert_eq!(RopErrorCode::from_u32(rv_of(&out)), RopErrorCode::NotFound);
}

#[tokio::test]
async fn abort_reports_table_complete() {
    let (state, sid) = state_with_folder_handle();
    install_table(&state, &sid, 4, Vec::new());
    let out = dispatch(&state, &sid, &[0x38, 0x00, 0x04]).await;
    assert_eq!(out[0], 0x38);
    assert_eq!(rv_of(&out), 0);
    assert_eq!(out[6], 0x00, "TBLSTAT_COMPLETE");
    assert_eq!(out.len(), 7, "the documented 7-byte response");
}

#[tokio::test]
async fn expand_collapse_row_on_flat_table_is_not_found() {
    let (state, sid) = state_with_folder_handle();
    install_table(&state, &sid, 4, Vec::new());
    let mut body = vec![0x59, 0x00, 0x04];
    body.extend_from_slice(&10u16.to_le_bytes());
    body.extend_from_slice(&0x11u64.to_le_bytes());
    let out = dispatch(&state, &sid, &body).await;
    assert_eq!(
        RopErrorCode::from_u32(rv_of(&out)),
        RopErrorCode::NotFound,
        "a flat table has no category rows"
    );
    let mut body = vec![0x5A, 0x00, 0x04];
    body.extend_from_slice(&0x11u64.to_le_bytes());
    let out = dispatch(&state, &sid, &body).await;
    assert_eq!(RopErrorCode::from_u32(rv_of(&out)), RopErrorCode::NotFound);
}

#[tokio::test]
async fn collapse_state_round_trips_through_validated_blob_and_bookmark() {
    let (state, sid) = state_with_folder_handle();
    install_table(
        &state,
        &sid,
        4,
        vec![TableRow {
            row_id: 0x11,
            cells: Vec::new(),
            source: None,
        }],
    );
    // A row the table does not serve: ecNotFound.
    let mut body = vec![0x6B, 0x00, 0x04];
    body.extend_from_slice(&0x99u64.to_le_bytes());
    body.extend_from_slice(&0u32.to_le_bytes());
    let out = dispatch(&state, &sid, &body).await;
    assert_eq!(RopErrorCode::from_u32(rv_of(&out)), RopErrorCode::NotFound);
    // Snapshot the served row.
    let mut body = vec![0x6B, 0x00, 0x04];
    body.extend_from_slice(&0x11u64.to_le_bytes());
    body.extend_from_slice(&0u32.to_le_bytes());
    let out = dispatch(&state, &sid, &body).await;
    assert_eq!(rv_of(&out), 0);
    let size = u16::from_le_bytes([out[6], out[7]]);
    assert_eq!(size, 25, "the 25-byte gateway collapse-state token");
    let blob = out[8..8 + 25].to_vec();
    // Restore it: the bookmark pins the same row (low 32 bits, the
    // RopCreateBookmark encoding).
    let mut body = vec![0x6C, 0x00, 0x04];
    body.extend_from_slice(&25u16.to_le_bytes());
    body.extend_from_slice(&blob);
    let out = dispatch(&state, &sid, &body).await;
    assert_eq!(out[0], 0x6C);
    assert_eq!(rv_of(&out), 0);
    let bsize = u16::from_le_bytes([out[6], out[7]]);
    assert_eq!(bsize, 4);
    assert_eq!(&out[8..12], &(0x11u32).to_le_bytes());
    // A corrupted blob is never an invented bookmark.
    let mut evil = blob.clone();
    evil[9] ^= 0xFF;
    let mut body = vec![0x6C, 0x00, 0x04];
    body.extend_from_slice(&25u16.to_le_bytes());
    body.extend_from_slice(&evil);
    let out = dispatch(&state, &sid, &body).await;
    assert_eq!(
        RopErrorCode::from_u32(rv_of(&out)),
        RopErrorCode::InvalidParameter
    );
}

// ---------------------------------------------------------------------------
// Streams
// ---------------------------------------------------------------------------

fn install_stream(state: &MapiState, sid: &Uuid, idx: u8, data: &[u8], read_only: bool) {
    state.sessions.with_session_mut(sid, |s| {
        s.set_handle(
            idx,
            Handle::Stream {
                source_handle_index: 0,
                kind: FolderKind::Mail,
                backend_id: String::new(),
                mailbox_id: String::new(),
                property_tag: crate::mapi::data::PropertyTag::new(
                    crate::mapi::data::PropertyType::PTYP_BINARY,
                    crate::mapi::store::PR_BODY,
                ),
                data: Some(data.to_vec()),
                known_len: None,
                cursor: 0,
                is_dirty: false,
                read_only,
            },
        );
    });
}

#[tokio::test]
async fn clone_stream_installs_a_real_second_handle() {
    let (state, sid) = state_with_folder_handle();
    install_stream(&state, &sid, 1, b"hello", false);
    // CloneStream: handle 1 → handle 2.
    let out = dispatch(&state, &sid, &[0x3B, 0x00, 0x01, 0x02]).await;
    assert_eq!(out[0], 0x3B);
    assert_eq!(out[1], 0x02, "ack echoes the OUTPUT handle index");
    assert_eq!(rv_of(&out), 0);
    // The clone exists as a real handle with its own buffer copy.
    let cloned = state
        .sessions
        .with_handle(&sid, 2, |h| match h {
            Handle::Stream { data, .. } => data.clone(),
            _ => None,
        })
        .flatten()
        .expect("clone handle installed");
    assert_eq!(cloned, b"hello");
    // A non-stream source is ecNotFound.
    let out = dispatch(&state, &sid, &[0x3B, 0x00, 0x03, 0x05]).await;
    assert_eq!(RopErrorCode::from_u32(rv_of(&out)), RopErrorCode::NotFound);
}

#[tokio::test]
async fn write_and_commit_stream_rewrites_only_the_rop_id() {
    let (state, sid) = state_with_folder_handle();
    install_stream(&state, &sid, 1, b"", false);
    let mut body = vec![0x90, 0x00, 0x01];
    body.extend_from_slice(&2u16.to_le_bytes());
    body.extend_from_slice(b"hi");
    let out = dispatch(&state, &sid, &body).await;
    assert_eq!(out[0], 0x90, "the 0x90 RopId, not RopWriteStream's 0x30");
    assert_eq!(out[1], 0x01);
    assert_eq!(rv_of(&out), 0, "write accepted");
    assert_eq!(&out[6..8], &2u16.to_le_bytes(), "WrittenSize = 2");
    // The bytes landed in the stream buffer and it is dirty.
    let (data, dirty) = state
        .sessions
        .with_handle(&sid, 1, |h| match h {
            Handle::Stream { data, is_dirty, .. } => (data.clone(), *is_dirty),
            _ => (None, false),
        })
        .unwrap_or((None, false));
    assert_eq!(data.as_deref(), Some(&b"hi"[..]));
    assert!(dirty, "the buffer is marked for SaveChanges");
    // A read-only stream is refused.
    install_stream(&state, &sid, 1, b"old", true);
    let mut body = vec![0x90, 0x00, 0x01];
    body.extend_from_slice(&2u16.to_le_bytes());
    body.extend_from_slice(b"hi");
    let out = dispatch(&state, &sid, &body).await;
    assert_eq!(
        RopErrorCode::from_u32(rv_of(&out)),
        RopErrorCode::AccessDenied
    );
}

#[tokio::test]
async fn no_replicate_pairs_replay_through_the_real_arms() {
    let (state, sid) = state_with_folder_handle();
    // SetPropertiesNoReplicate with an empty value set against an unbound
    // handle: the REAL SetProperties arm's error acknowledgement, with the
    // emitted RopId rewritten to 0x79.
    let mut body = vec![0x79, 0x00, 0x07];
    body.extend_from_slice(&2u16.to_le_bytes()); // PropertyValueSize
    body.extend_from_slice(&0u16.to_le_bytes()); // PropertyValueCount
    let out = dispatch(&state, &sid, &body).await;
    assert_eq!(out[0], 0x79, "the NoReplicate RopId, not 0x06");
    assert_ne!(rv_of(&out), 0, "an unbound handle is an error");
    // DeletePropertiesNoReplicate: zero tags, unbound handle → 0x7A + the
    // real arm's NotFound.
    let mut body = vec![0x7A, 0x00, 0x07];
    body.extend_from_slice(&0u16.to_le_bytes()); // PropertyTagCount
    let out = dispatch(&state, &sid, &body).await;
    assert_eq!(out[0], 0x7A, "the NoReplicate RopId, not 0x08");
    assert_eq!(RopErrorCode::from_u32(rv_of(&out)), RopErrorCode::NotFound);
}

// ---------------------------------------------------------------------------
// ICS collector family
// ---------------------------------------------------------------------------

#[tokio::test]
async fn collector_handles_are_real_objects_with_lifecycle() {
    let (state, sid) = state_with_folder_handle();
    // Open a contents collector against the folder handle 3 → handle 4.
    let out = dispatch(&state, &sid, &[0x7E, 0x00, 0x03, 0x04, 0x01]).await;
    assert_eq!(out[0], 0x7E);
    assert_eq!(out[1], 0x04, "ack echoes the OUTPUT handle index");
    assert_eq!(rv_of(&out), 0);
    let (folder_backend, is_contents) = state
        .sessions
        .with_handle(&sid, 4, |h| match h {
            Handle::SynchronizationCollector {
                folder_backend_id,
                is_contents,
                ..
            } => (folder_backend_id.clone(), *is_contents),
            _ => (String::new(), false),
        })
        .unwrap_or((String::new(), false));
    assert_eq!(folder_backend, "I", "bound to the folder");
    assert!(is_contents, "contents selector");
    // GetTransferState accepts the collector.
    let out = dispatch(&state, &sid, &[0x82, 0x00, 0x04, 0x00]).await;
    assert_eq!(rv_of(&out), 0, "transfer state: completed");
    // ...but not a Folder handle.
    let out = dispatch(&state, &sid, &[0x82, 0x00, 0x03, 0x00]).await;
    assert_eq!(
        RopErrorCode::from_u32(rv_of(&out)),
        RopErrorCode::InvalidObject
    );
    // RopRelease frees the collector; a following use is ecNotFound.
    state
        .sessions
        .with_session_mut(&sid, |s| s.free_handle(4));
    let out = dispatch(&state, &sid, &[0x82, 0x00, 0x04, 0x00]).await;
    assert_eq!(RopErrorCode::from_u32(rv_of(&out)), RopErrorCode::NotFound);
    // OpenCollector on an unbound input: ecNotFound.
    let out = dispatch(&state, &sid, &[0x7E, 0x00, 0x07, 0x04, 0x01]).await;
    assert_eq!(RopErrorCode::from_u32(rv_of(&out)), RopErrorCode::NotFound);
}

// ---------------------------------------------------------------------------
// Full Execute-chain alignment proof
// ---------------------------------------------------------------------------

/// A full `handle()` Execute chain: the GetAddressTypes success response is
/// followed IMMEDIATELY by the RopRelease sentinel's Success, proving the
/// arm consumed exactly its own bytes and the chain stayed aligned.
#[tokio::test]
async fn p1_rops_stay_aligned_in_a_full_execute_chain() {
    use crate::mapi::transport::{MapiRequest, MapiRequestType, ResponseCode, RpcKind};
    let (state, sid) = state_with_folder_handle();
    // GetAddressTypes (0x49) on handle 3 + RopRelease sentinel on handle 3.
    let mut full = vec![0x49, 0x00, 0x03];
    full.extend_from_slice(&[0x01, 0x00, 0x03]);
    let req = MapiRequest {
        kind: RpcKind::Mailbox(MapiRequestType::Execute),
        request_id: "{G}:1".into(),
        client_application: None,
        client_info: Some(format!("{{{}}}:0", sid.as_hyphenated())),
        username: None,
        password: None,
        cookies: Vec::new(),
        body: full.into(),
    };
    let resp = super::super::handle(req, &state).await;
    assert_eq!(resp.code, ResponseCode::Success);
    let (_status, _h, _ct, body_out) = resp.render();
    let payload = &body_out[4..];
    // GetAddressTypes response: 0x49 · 3 · Success(4) · 1 · 5 · "SMTP\0".
    assert_eq!(payload[0], 0x49);
    assert_eq!(payload[1], 0x03);
    assert_eq!(rv_of(payload), 0);
    assert_eq!(&payload[6..8], &1u16.to_le_bytes());
    assert_eq!(&payload[8..10], &5u16.to_le_bytes());
    assert_eq!(&payload[10..15], b"SMTP\0");
    // The sentinel follows immediately.
    let sentinel = &payload[15..21];
    assert_eq!(sentinel[0], 0x01, "sentinel RopId");
    assert_eq!(sentinel[1], 0x03, "sentinel handle");
    assert_eq!(rv_of(sentinel), 0, "sentinel Success — no over/under-read");
    assert_eq!(payload.len(), 21, "exactly two responses");
}
