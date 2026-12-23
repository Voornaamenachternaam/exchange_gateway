-- sqlite_schema.sql
-- Idempotent schema for Exchange Gateway SQLite database

-- WAL mode for concurrent reads during sync operations.
-- journal_mode is the ONLY file-persistent pragma here — set once on first
-- init and inherited by every later connection.
PRAGMA journal_mode = WAL;

-- busy_timeout and foreign_keys are PER-CONNECTION pragmas: a value set here
-- would apply only to the one connection that executed this script, so the
-- gateway sets both through `SqliteConnectOptions` for every pooled connection
-- (see `Storage::connect`). Do not add them back here — an override would
-- silently replace the configured timeout on whichever connection ran the
-- schema.

CREATE TABLE IF NOT EXISTS sync_state (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    owner TEXT NOT NULL,
    collection_id TEXT NOT NULL,
    sync_key TEXT NOT NULL,
    token TEXT,
    journal_seq INTEGER,
    protocol_version TEXT DEFAULT '16.1',
    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    UNIQUE(owner, collection_id)
);

CREATE TABLE IF NOT EXISTS item_map (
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
);

-- Per-(device,collection) EAS calendar delivery ledger.
--
-- `item_map` is owner-global (no collection column): it records that SOME
-- collection delivered an item, not that THIS SyncKey stream (a single
-- device's collection) delivered it. An EAS `<Add>`/`<Change>` decision —
-- and the ETag-change filter — must be scoped to the exact device+collection
-- SyncKey stream, so each folder (and each device) receives its OWN Adds and
-- Updates. Two devices sharing one account, or one event that belongs to two
-- calendars (`calendarIds`), otherwise make a fresh prime emit `<Change>` for
-- an item the client never held, and make a per-collection edit invisible to
-- the other collection because the shared ETag already matched.
--
-- `scope_id` is the device-scoped `state_collection_id`
-- ("{visible_collection_id}::{device_id}") — the unit an EAS SyncKey
-- identifies. The row carries the ETag the scope last delivered for
-- `server_id`; a delta emits `<Change>` only when the backend ETag moved.
CREATE TABLE IF NOT EXISTS calendar_delivery_map (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    owner TEXT NOT NULL,
    scope_id TEXT NOT NULL,
    server_id TEXT NOT NULL,
    etag TEXT,
    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    UNIQUE(owner, scope_id, server_id)
);

-- Durable JMAP-ID-to-canonical-ServerId alias for calendar events.
--
-- An event created through CalDAV is keyed on `generate_server_id(caldav_href)`,
-- while the SAME event read back through JMAP derives a different ServerId from
-- its `jmap://calendar/{account}/{id}` pseudo-href. When `CalendarEvent/changes`
-- later reports that JMAP id as destroyed, the deletion sweep must resolve it to
-- the SAME canonical ServerId the scope delivered under, or the `<Delete>` is
-- never emitted and the provider token advances past it. This table persists that
-- association: `resource_href` is the JMAP pseudo-href, `server_id` the canonical
-- identity it maps to.
CREATE TABLE IF NOT EXISTS jmap_id_alias (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    owner TEXT NOT NULL,
    resource_href TEXT NOT NULL,
    server_id TEXT NOT NULL,
    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    UNIQUE(owner, resource_href)
);

CREATE TABLE IF NOT EXISTS deleted_item_tombstone (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    owner TEXT NOT NULL,
    server_id TEXT NOT NULL,
    instance_id TEXT,
    deleted_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    UNIQUE(owner, server_id)
);

CREATE TABLE IF NOT EXISTS change_journal (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    owner TEXT NOT NULL,
    server_id TEXT NOT NULL,
    op TEXT NOT NULL,
    resource_href TEXT,
    instance_id TEXT,
    created_at DATETIME DEFAULT CURRENT_TIMESTAMP
);

-- High-water mark of change_journal pruning, per owner. Every journal id at or
-- below `pruned_through` has been deleted and can never be replayed, so a sync
-- whose stored watermark is below it can no longer reconstruct its delta and
-- MUST be told to re-prime (EAS Sync status 3) instead of silently resuming
-- from a re-keyed gap. See `Storage::prune_change_journal`.
CREATE TABLE IF NOT EXISTS journal_prune_state (
    owner TEXT PRIMARY KEY,
    pruned_through INTEGER NOT NULL DEFAULT 0,
    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP
);

CREATE TABLE IF NOT EXISTS client_sync_command (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    owner TEXT NOT NULL,
    collection_id TEXT NOT NULL,
    client_id TEXT NOT NULL,
    server_id TEXT,
    instance_id TEXT,
    status TEXT NOT NULL,
    created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    UNIQUE(owner, collection_id, client_id)
);

CREATE TABLE IF NOT EXISTS provision_state (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    owner TEXT NOT NULL,
    device_id TEXT NOT NULL,
    policy_key TEXT NOT NULL,
    policy_status TEXT NOT NULL,
    policy_type TEXT DEFAULT 'MS-EAS-Provisioning-WBXML',
    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    UNIQUE(owner, device_id)
);

CREATE TABLE IF NOT EXISTS ews_sync_state (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    user_email TEXT NOT NULL,
    folder_id TEXT NOT NULL,
    sync_state TEXT NOT NULL,
    jmap_state TEXT,
    created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    UNIQUE(user_email, folder_id)
);

-- EWS email delta response replay cache.
--
-- An EWS `SyncFolderItems` email delta returns a new `SyncState` the client
-- echoes on its next call. The delta's in-place flag updates (read/flagged)
-- come from a rotating keyword scan whose baseline is advanced when the
-- response is built — so if the HTTP response is LOST and the client retries
-- with the SAME incoming `SyncState`, the membership feed is quiet and the
-- scan no longer sees a difference: the flag `<t:Update>` would be lost
-- forever. This row remembers the exact response rendered for an incoming
-- `SyncState` (the `<Changes>` XML and the `IncludesLastItemInRange` flag) so
-- a retry with that same cursor replays the identical response instead of
-- recomputing an empty one. The row is REPLACED when the client moves on (a
-- new incoming cursor) and deleted when the delta is an initial/forced prime.
CREATE TABLE IF NOT EXISTS ews_delta_replay (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    user_email TEXT NOT NULL,
    folder_id TEXT NOT NULL,
    incoming_state TEXT NOT NULL,
    new_state TEXT NOT NULL,
    changes_xml TEXT NOT NULL,
    includes_last INTEGER NOT NULL,
    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    UNIQUE(user_email, folder_id)
);

-- EAS email initial-sync windowing cursor (MS-ASCMD §2.2.3.199 WindowSize /
-- §2.2.3.116 MoreAvailable).
--
-- The initial email Sync (SyncKey "0") pages JMAP `Email/query` with
-- `position`/`limit`. When a window fills before the mailbox is drained
-- (`position + delivered < total`), the response MUST carry
-- `<MoreAvailable/>` and the next Sync (with the new SyncKey) MUST resume
-- where this window stopped — otherwise everything beyond the first window
-- is silently never delivered. This row persists that resume point, plus the
-- JMAP Email data-type `state` token captured when the initial sync began,
-- which becomes the delta base once the cursor drains.
CREATE TABLE IF NOT EXISTS email_sync_cursor (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    owner TEXT NOT NULL,
    collection_id TEXT NOT NULL,
    position INTEGER NOT NULL,
    state_token TEXT,
    -- The id of the LAST message delivered by the first initial-sync window.
    -- A continuation re-queries with RFC 8620 §5.5 `anchor`/`anchorOffset` on
    -- it so a message deleted from the mailbox during paging cannot shift the
    -- tail below the numeric `position` and be skipped forever (`position`
    -- remains the fallback for when the anchor itself is gone).
    anchor_id TEXT,
    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    UNIQUE(owner, collection_id)
);

-- EAS email delta-sync overflow queue (MS-ASCMD §2.2.3.199 WindowSize /
-- §2.2.3.116 MoreAvailable).
--
-- When `Email/changes` reports more changed messages than the client's
-- WindowSize, only the first window is returned with `<MoreAvailable/>`.
-- The remainder is stashed here as a JSON array of `{"op":"add|change|delete",
-- "id":"<jmap id>"}` entries together with the JMAP state token that follows
-- the full accumulated change set. The stored sync-state token is NOT
-- advanced while the queue is non-empty, so nothing is re-delivered or lost;
-- once the queue drains, the stored token advances to `base_state` and the
-- next Sync re-diffs from there.
CREATE TABLE IF NOT EXISTS email_sync_pending (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    owner TEXT NOT NULL,
    collection_id TEXT NOT NULL,
    ops_json TEXT NOT NULL,
    base_state TEXT NOT NULL,
    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    UNIQUE(owner, collection_id)
);

-- EAS email delta-sync flag (keyword) baseline, per collection.
--
-- `Email/queryChanges` reports only query-set membership (RFC 8620 §5.6), so a
-- message whose keywords change WITHOUT entering or leaving the mailbox (mark
-- read/flagged, ...) never appears in its added/removed lists. The EAS delta
-- diffs the live mailbox's keyword state against this baseline to recover those
-- as `<Change>`. One row per message (`email_id` is the JMAP Email id) so a
-- delta upserts only the ids it observed in its bounded scan (see
-- `email_keyword_scan`).
CREATE TABLE IF NOT EXISTS email_keyword_baseline (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    owner TEXT NOT NULL,
    collection_id TEXT NOT NULL,
    email_id TEXT NOT NULL,
    keywords_json TEXT NOT NULL,
    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    UNIQUE(owner, collection_id, email_id)
);

-- Delivered-membership ledger for the EAS/EWS email delta.
--
-- `Email/queryChanges` reports an id in BOTH `added` and `removed` whenever a
-- mutable filter property changed. For a message NEWLY arriving in the mailbox
-- that is a `Create`; for one the client already holds it is an in-place
-- `Update`. The two cannot be told apart from the keyword baseline: the bounded
-- flag scan records a baseline row for a message it merely OBSERVED (a first
-- observation, no `<Change>`), and a full baseline capture records rows for the
-- whole mailbox — neither proves the client ever received the message. This
-- table records membership the client was actually DELIVERED: a `Create`/`Add`
-- (and an initial-prime `<Add>`) writes a row; the scan and baseline capture do
-- NOT. The overlap decision therefore consults THIS ledger, so an observed-only
-- message is correctly classified as a new `Create`.
CREATE TABLE IF NOT EXISTS email_delivered_membership (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    owner TEXT NOT NULL,
    collection_id TEXT NOT NULL,
    email_id TEXT NOT NULL,
    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    UNIQUE(owner, collection_id, email_id)
);

-- Rotating cursor for the bounded per-delta flag (keyword) scan.
--
-- The scan that detects flag-only edits is bounded per delta: it walks the
-- mailbox in pages from `position`, examines at most a fixed number of pages,
-- and stores the next `position` here. It wraps to 0 once it reaches the end,
-- so every message is re-examined once per sweep without the delta ever
-- paying O(mailbox) in JMAP calls.
CREATE TABLE IF NOT EXISTS email_keyword_scan (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    owner TEXT NOT NULL,
    collection_id TEXT NOT NULL,
    position INTEGER NOT NULL DEFAULT 0,
    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    UNIQUE(owner, collection_id)
);

-- EAS gateway-local (Tasks/Notes) initial-sync keyset continuation
-- (MS-ASCMD §2.2.3.199 WindowSize / §2.2.3.116 MoreAvailable).
--
-- When the live Tasks/Notes set does not fit the client's window, the
-- response carries <MoreAvailable/> and `last_key` records the highest
-- server_id (server_id ASC ordering) already delivered, so the client's
-- follow-up Sync resumes strictly after it. Keyset pagination is stable
-- while items are inserted or removed concurrently.
--
-- `base_seq` is the change-journal head captured when the SyncKey "0"
-- window started. Every continuation window anchors its consumed journal
-- position to it instead of the current head: mutations recorded while the
-- initial sync is paginating stay ABOVE `base_seq`, so the first delta
-- after the cursor drains re-delivers them (and the journal pruner, which
-- floors on the stored `seq:` watermarks, never erases them).
CREATE TABLE IF NOT EXISTS local_sync_cursor (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    owner TEXT NOT NULL,
    collection_id TEXT NOT NULL,
    last_key TEXT NOT NULL,
    base_seq INTEGER NOT NULL DEFAULT 0,
    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    UNIQUE(owner, collection_id)
);

-- Sticky Sync <Options> per device-scoped collection ([MS-ASCMD]
-- §2.2.3.125.6): "If the Options block is not included in a request, the
-- previous Options block is used." Stores the resolved negotiation state
-- (FilterType, BodyPreference chain, MIMESupport, ...) as JSON so it
-- survives gateway restarts mid-session.
CREATE TABLE IF NOT EXISTS sync_collection_options (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    owner TEXT NOT NULL,
    collection_id TEXT NOT NULL,
    options_json TEXT NOT NULL,
    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    UNIQUE(owner, collection_id)
);


CREATE TABLE IF NOT EXISTS device_info (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    user_email TEXT NOT NULL,
    device_id TEXT NOT NULL,
    friendly_name TEXT,
    model TEXT,
    os TEXT,
    os_version TEXT,
    phone_number TEXT,
    imei TEXT,
    user_agent TEXT,
    protocol_version TEXT DEFAULT '16.1',
    last_seen DATETIME DEFAULT CURRENT_TIMESTAMP,
    UNIQUE(user_email, device_id)
);

CREATE TABLE IF NOT EXISTS api_idempotency (
    idempotency_key TEXT PRIMARY KEY,
    route_name TEXT NOT NULL,
    created_at DATETIME DEFAULT CURRENT_TIMESTAMP
);

CREATE TABLE IF NOT EXISTS schema_version (
    version INTEGER PRIMARY KEY,
    description TEXT NOT NULL,
    applied_at DATETIME DEFAULT CURRENT_TIMESTAMP
);

CREATE TABLE IF NOT EXISTS meeting_response (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    owner TEXT NOT NULL,
    request_id TEXT NOT NULL,
    calendar_id TEXT NOT NULL,
    user_response INTEGER NOT NULL,
    created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    UNIQUE(owner, request_id)
);

CREATE TABLE IF NOT EXISTS calendar_exceptions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    owner TEXT NOT NULL,
    parent_server_id TEXT NOT NULL,
    exception_start TEXT NOT NULL,
    server_id TEXT,
    is_deleted INTEGER DEFAULT 0,
    created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    UNIQUE(owner, parent_server_id, exception_start)
);

INSERT OR IGNORE INTO schema_version (version, description) VALUES (1, 'initial gateway typed schema');

CREATE INDEX IF NOT EXISTS idx_api_idempotency_created ON api_idempotency(created_at);
CREATE INDEX IF NOT EXISTS idx_item_map_owner_time ON item_map(owner, updated_at);
CREATE INDEX IF NOT EXISTS idx_item_map_resource ON item_map(owner, resource_href);
CREATE INDEX IF NOT EXISTS idx_item_map_uid ON item_map(owner, uid);
CREATE INDEX IF NOT EXISTS idx_item_map_instance ON item_map(owner, instance_id);
-- `get_item_owner` resolves an owner from a ServerId ALONE (an EAS
-- GetAttachment / ItemOperations target, an EWS GetItem, a calendar item read),
-- once per item. The UNIQUE(owner, server_id) b-tree below cannot serve that:
-- its leftmost column is `owner`, so a server_id-only predicate degraded to a
-- full scan of the covering index. This index makes it a seek.
CREATE INDEX IF NOT EXISTS idx_item_map_server ON item_map(server_id);
-- The UNIQUE(owner, server_id) constraint already provides a b-tree on that
-- column pair, covering keyset pagination (`WHERE owner = ? AND server_id > ?
-- ORDER BY server_id ASC`) and point lookups (`WHERE owner = ? AND server_id =
-- ?`). No redundant index is added here; write amplification matters on the hot
-- sync path.
CREATE INDEX IF NOT EXISTS idx_deleted_owner_time ON deleted_item_tombstone(owner, deleted_at);
CREATE INDEX IF NOT EXISTS idx_change_journal_owner ON change_journal(owner, id);
CREATE INDEX IF NOT EXISTS idx_change_journal_op ON change_journal(owner, op, id);
CREATE INDEX IF NOT EXISTS idx_change_journal_server ON change_journal(owner, server_id);
CREATE INDEX IF NOT EXISTS idx_ews_sync_lookup ON ews_sync_state(user_email, folder_id);
CREATE INDEX IF NOT EXISTS idx_provision_lookup ON provision_state(owner, device_id);
CREATE INDEX IF NOT EXISTS idx_device_info_owner ON device_info(user_email);
CREATE INDEX IF NOT EXISTS idx_meeting_response_owner ON meeting_response(owner);
CREATE INDEX IF NOT EXISTS idx_calendar_exceptions_parent ON calendar_exceptions(owner, parent_server_id);

INSERT OR IGNORE INTO schema_version (version, description)
VALUES (2, 'v2: change_journal.resource_href inline; additional indexes');

INSERT OR IGNORE INTO schema_version (version, description)
VALUES (3, 'v3: device_info expanded with model, os, phone_number, imei, user_agent columns');

INSERT OR IGNORE INTO schema_version (version, description)
VALUES (4, 'v4: Added protocol_version, instance_id, meeting_response, calendar_exceptions for protocol 16.1 compatibility');


CREATE TABLE IF NOT EXISTS meeting_state (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    uid TEXT NOT NULL,
    owner TEXT NOT NULL,
    sequence INTEGER DEFAULT 0,
    state TEXT NOT NULL DEFAULT 'Draft',
    state_flags INTEGER DEFAULT 0,
    is_organizer INTEGER DEFAULT 0,
    organizer_email TEXT,
    organizer_name TEXT,
    subject TEXT,
    location TEXT,
    start_time DATETIME NOT NULL,
    end_time DATETIME NOT NULL,
    timezone TEXT,
    created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    last_sequence_time DATETIME,
    UNIQUE(owner, uid)
);

CREATE TABLE IF NOT EXISTS meeting_attendee (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    meeting_uid TEXT NOT NULL,
    owner TEXT NOT NULL,
    email TEXT NOT NULL,
    name TEXT,
    status INTEGER DEFAULT 0,
    role INTEGER DEFAULT 1,
    response_time DATETIME,
    proposed_start DATETIME,
    proposed_end DATETIME,
    sequence INTEGER DEFAULT 0,
    created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    UNIQUE(owner, meeting_uid, email)
);

CREATE TABLE IF NOT EXISTS meeting_scheduling_queue (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    meeting_uid TEXT NOT NULL,
    owner TEXT NOT NULL,
    operation TEXT NOT NULL,
    sequence INTEGER DEFAULT 0,
    ical_data TEXT,
    status TEXT DEFAULT 'pending',
    attempts INTEGER DEFAULT 0,
    last_attempt DATETIME,
    error_message TEXT,
    created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    processed_at DATETIME
);

INSERT OR IGNORE INTO schema_version (version, description)
VALUES (5, 'v5: Meeting workflow - state machine, attendee tracking, RFC 6638 scheduling queue');

CREATE INDEX IF NOT EXISTS idx_meeting_state_owner ON meeting_state(owner);
CREATE INDEX IF NOT EXISTS idx_meeting_state_uid ON meeting_state(uid);
CREATE INDEX IF NOT EXISTS idx_meeting_state_organizer ON meeting_state(owner, organizer_email);
CREATE INDEX IF NOT EXISTS idx_meeting_state_time ON meeting_state(owner, start_time, end_time);
CREATE INDEX IF NOT EXISTS idx_meeting_attendee_meeting ON meeting_attendee(owner, meeting_uid);
CREATE INDEX IF NOT EXISTS idx_meeting_attendee_email ON meeting_attendee(owner, email);
CREATE INDEX IF NOT EXISTS idx_meeting_scheduling_pending ON meeting_scheduling_queue(owner, status);
CREATE INDEX IF NOT EXISTS idx_meeting_scheduling_uid ON meeting_scheduling_queue(meeting_uid);


CREATE TABLE IF NOT EXISTS calendar_permission (
    id TEXT PRIMARY KEY,
    folder_id TEXT NOT NULL,
    owner TEXT NOT NULL,
    user_email TEXT NOT NULL,
    user_name TEXT,
    rights INTEGER NOT NULL DEFAULT 0,
    is_default INTEGER NOT NULL DEFAULT 0,
    is_anonymous INTEGER NOT NULL DEFAULT 0,
    created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    UNIQUE(owner, folder_id, user_email)
);

CREATE TABLE IF NOT EXISTS calendar_delegate (
    id TEXT PRIMARY KEY,
    delegator TEXT NOT NULL,
    delegate_email TEXT NOT NULL,
    delegate_name TEXT,
    calendar_permission INTEGER NOT NULL DEFAULT 0,
    inbox_permission INTEGER NOT NULL DEFAULT 0,
    tasks_permission INTEGER NOT NULL DEFAULT 0,
    contacts_permission INTEGER NOT NULL DEFAULT 0,
    notes_permission INTEGER NOT NULL DEFAULT 0,
    journal_permission INTEGER NOT NULL DEFAULT 0,
    receive_copies INTEGER NOT NULL DEFAULT 0,
    receive_infos INTEGER NOT NULL DEFAULT 0,
    view_private INTEGER NOT NULL DEFAULT 0,
    created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    UNIQUE(delegator, delegate_email)
);

CREATE TABLE IF NOT EXISTS permission_audit (
    id TEXT PRIMARY KEY,
    folder_id TEXT NOT NULL,
    owner TEXT NOT NULL,
    actor_email TEXT NOT NULL,
    target_email TEXT NOT NULL,
    operation TEXT NOT NULL,
    old_rights INTEGER,
    new_rights INTEGER,
    created_at DATETIME DEFAULT CURRENT_TIMESTAMP
);

INSERT OR IGNORE INTO schema_version (version, description)
VALUES (6, 'v6: Calendar permissions, delegate management, and audit trail based on MS-OXCPERM');

CREATE INDEX IF NOT EXISTS idx_permission_folder ON calendar_permission(owner, folder_id);
CREATE INDEX IF NOT EXISTS idx_permission_user ON calendar_permission(owner, user_email);
CREATE INDEX IF NOT EXISTS idx_permission_default ON calendar_permission(owner, folder_id, is_default);
CREATE INDEX IF NOT EXISTS idx_permission_anonymous ON calendar_permission(owner, folder_id, is_anonymous);

CREATE INDEX IF NOT EXISTS idx_delegate_delegator ON calendar_delegate(delegator);
CREATE INDEX IF NOT EXISTS idx_delegate_email ON calendar_delegate(delegate_email);
CREATE INDEX IF NOT EXISTS idx_delegate_delegator_email ON calendar_delegate(delegator, delegate_email);

CREATE INDEX IF NOT EXISTS idx_permission_audit_folder ON permission_audit(owner, folder_id);
CREATE INDEX IF NOT EXISTS idx_permission_audit_actor ON permission_audit(actor_email);
CREATE INDEX IF NOT EXISTS idx_permission_audit_target ON permission_audit(target_email);
CREATE INDEX IF NOT EXISTS idx_permission_audit_time ON permission_audit(owner, created_at);

CREATE TABLE IF NOT EXISTS calendar_attachment (
    id TEXT PRIMARY KEY,
    parent_item_server_id TEXT NOT NULL,
    owner TEXT NOT NULL,
    name TEXT NOT NULL DEFAULT '',
    content_type TEXT NOT NULL DEFAULT 'application/octet-stream',
    content_size INTEGER NOT NULL DEFAULT 0,
    content_base64 TEXT NOT NULL DEFAULT '',
    is_inline INTEGER NOT NULL DEFAULT 0,
    content_id TEXT,
    content_location TEXT,
    attachment_type TEXT NOT NULL DEFAULT 'file',
    last_modified_time DATETIME,
    created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP
);

CREATE INDEX IF NOT EXISTS idx_attachment_parent ON calendar_attachment(owner, parent_item_server_id);
CREATE INDEX IF NOT EXISTS idx_attachment_owner ON calendar_attachment(owner);
CREATE INDEX IF NOT EXISTS idx_attachment_id ON calendar_attachment(id);

INSERT OR IGNORE INTO schema_version (version, description) VALUES (7, 'v7: Attachment support - CreateAttachment/GetAttachment/DeleteAttachment with base64 content storage');

CREATE TABLE IF NOT EXISTS room_list (
    id TEXT PRIMARY KEY,
    email TEXT NOT NULL,
    name TEXT NOT NULL,
    created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    UNIQUE(email)
);

CREATE TABLE IF NOT EXISTS room (
    id TEXT PRIMARY KEY,
    room_list_email TEXT,
    email TEXT NOT NULL,
    name TEXT NOT NULL,
    capacity INTEGER DEFAULT 0,
    is_available INTEGER NOT NULL DEFAULT 1,
    created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    UNIQUE(email)
);

CREATE INDEX IF NOT EXISTS idx_room_list_email ON room_list(email);
CREATE INDEX IF NOT EXISTS idx_room_email ON room(email);
CREATE INDEX IF NOT EXISTS idx_room_room_list ON room(room_list_email);

INSERT OR IGNORE INTO schema_version (version, description) VALUES (8, 'v8: Room/resource booking - GetRoomLists/GetRooms with room mailbox support');


-- Contacts: mapping between Exchange server IDs and CardDAV hrefs/etags
CREATE TABLE IF NOT EXISTS contact_map (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    owner TEXT NOT NULL,
    carddav_href TEXT NOT NULL,
    server_id TEXT NOT NULL,
    etag TEXT,
    vcard TEXT,
    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    UNIQUE(owner, server_id)
);

CREATE INDEX IF NOT EXISTS idx_contact_map_owner ON contact_map(owner);
CREATE INDEX IF NOT EXISTS idx_contact_map_href ON contact_map(owner, carddav_href);

-- Durable cleanup queue for a JMAP ContactCard whose create was rolled back
-- but whose `ContactCard/set destroy` also failed (the backend went away
-- between the create and the rollback). Without this the card id is lost and
-- a client retry creates a second contact (AUDIT.MD §29). The next contact
-- create/update for the owner runs a BOUNDED sweep, which may leave a record
-- queued when the card still exists and the create supplied no fingerprint;
-- such a record is RETAINED for reconciliation and is never destroyed on
-- suspicion. This queue does not itself prevent a duplicate Add — that is
-- `contact_add_map`'s job (the retried Add adopts the recorded card).
-- `fingerprint` is the ETag (or, without a server-issued ETag, the content
-- hash) of the abandoned card as the backend stored it when the create was
-- rolled back. The sweep re-reads the card and destroys it ONLY while the
-- fingerprint still matches: a card someone edited since is live data, not an
-- abandoned orphan.
CREATE TABLE IF NOT EXISTS contact_cleanup (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    owner TEXT NOT NULL,
    card_id TEXT NOT NULL,
    fingerprint TEXT,
    created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    UNIQUE(owner, card_id)
);

CREATE INDEX IF NOT EXISTS idx_contact_cleanup_owner ON contact_cleanup(owner);

-- EAS `Add` idempotence ledger (MS-ASCMD §2.2.3.7.1 ClientId). A contact Add
-- creates a NEW backend card, so a retried Add would create a SECOND contact
-- whenever the first attempt's outcome could not be confirmed (the create
-- committed, then the read-back/rollback both failed — the abandoned card
-- survives as live data because an unverified fingerprint is never deleted).
-- The ledger records the card a ClientId produced so the retry ADOPTS that
-- card instead of minting a duplicate. `card_uid` is the vCard UID we created,
-- re-checked against the live card before adoption so a ClientId the client
-- later reuses for a different contact can never rewrite an unrelated card.
CREATE TABLE IF NOT EXISTS contact_add_map (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    owner TEXT NOT NULL,
    client_id TEXT NOT NULL,
    card_id TEXT NOT NULL,
    card_uid TEXT,
    created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    UNIQUE(owner, client_id)
);

CREATE INDEX IF NOT EXISTS idx_contact_add_map_owner ON contact_add_map(owner);


-- Tasks: mirror cache for EAS Tasks. Stalwart is the system of record: each
-- task is a CalDAV VTODO (RFC 5545 §3.6.2) in the user's Tasks collection
-- (/{cal}/{user}/Tasks/), created or patched through the gateway's write-through
-- path and reconciled back on every Tasks Sync. The MS-ASTASK column set is a
-- parsed projection of the VTODO for EAS rendering; `caldav_href` + `etag` are
-- the backend identity (resource path + server-issued ETag), and `uid` keeps
-- the iCalendar identity so an item recreated under a different href keeps its
-- EAS ServerId. Rows without `caldav_href` are pre-migration gateway-local
-- records waiting for their first reconcile push.
CREATE TABLE IF NOT EXISTS task_map (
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
    caldav_href TEXT,
    etag TEXT,
    uid TEXT,
    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    UNIQUE(owner, server_id)
);

CREATE INDEX IF NOT EXISTS idx_task_map_owner ON task_map(owner);
-- NOTE: the owner-scoped indexes on `caldav_href`/`uid` are created by
-- Storage::init_schema AFTER the PRAGMA-probed ALTER TABLEs add those columns
-- to pre-existing databases; declaring them here would abort schema execution
-- (no such column) before that migration could run.


-- Notes: mirror cache for EAS Notes. Stalwart is the system of record: each
-- note is a CalDAV VJOURNAL (RFC 5545 §3.6.3) in the user's Notes collection
-- (/{cal}/{user}/Notes/), written through and reconciled exactly like tasks.
CREATE TABLE IF NOT EXISTS note_map (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    owner TEXT NOT NULL,
    server_id TEXT NOT NULL,
    subject TEXT,
    message_class TEXT,
    body TEXT,
    categories TEXT,
    last_modified_date TEXT,
    caldav_href TEXT,
    etag TEXT,
    uid TEXT,
    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    UNIQUE(owner, server_id)
);

CREATE INDEX IF NOT EXISTS idx_note_map_owner ON note_map(owner);
-- The href/uid indexes are created by Storage::init_schema after the
-- PRAGMA-probed column migration (see the task_map note above).
-- Gateway-local user photo store (MS-OXWSPHOTO / EWS GetUserPhoto). Stalwart
-- has no native avatar/photo object, so recipient photos are stored locally as
-- an opaque binary blob keyed by the owning mailbox's normalized SMTP address.
-- Only a photo that the operator (or a future SetUserPhoto path) has explicitly
-- stored is served; lookups never consult the directory, so an authenticated
-- mailbox user cannot enumerate the account set via the Success/empty split.
CREATE TABLE IF NOT EXISTS user_photo (
    owner TEXT PRIMARY KEY,
    data BLOB NOT NULL,
    content_type TEXT NOT NULL,
    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP
);

-- Gateway-local EWS UserConfiguration store (MS-OXWSUSRCFG). Stalwart has no
-- native backing store for per-folder user configuration objects (folder view
-- settings, categories, reading-pane/sort state), so Set/Delete/GetUserConfiguration
-- persist the opaque Dictionary/XmlData/BinaryData payloads here, keyed by the
-- owning mailbox, the folder reference, and the configuration name. change_key
-- is a monotonically-bumped version echoed back to clients as the ChangeKey.
CREATE TABLE IF NOT EXISTS user_config (
    owner TEXT NOT NULL,
    folder_id TEXT NOT NULL,
    name TEXT NOT NULL,
    dictionary TEXT,
    xml_data TEXT,
    binary_data TEXT,
    change_key INTEGER NOT NULL DEFAULT 1,
    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    PRIMARY KEY (owner, folder_id, name)
);

CREATE INDEX IF NOT EXISTS idx_user_config_owner ON user_config(owner);

-- Gateway-local, directory-wide S/MIME certificate store (MS-ASCMD
-- ResolveRecipients `CertificateRetrieval` / `Certificates`). Stalwart's
-- directory does not carry per-user X.509 certificates, so the gateway
-- harvests them from S/MIME-signed mail that flows through it and from an
-- administrator-seeded DER/PEM directory (GATEWAY_SMIME_CERT_STORE_DIR).
-- Keyed by the lowercased email identity the certificate claims and the
-- SHA-256 fingerprint of its DER encoding.
CREATE TABLE IF NOT EXISTS smime_cert (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    email TEXT NOT NULL,
    sha256 TEXT NOT NULL,
    cert_der BLOB NOT NULL,
    not_before_unix INTEGER NOT NULL,
    not_after_unix INTEGER NOT NULL,
    first_seen DATETIME DEFAULT CURRENT_TIMESTAMP,
    last_seen DATETIME DEFAULT CURRENT_TIMESTAMP,
    UNIQUE(email, sha256)
);

CREATE INDEX IF NOT EXISTS idx_smime_cert_email ON smime_cert(email);

-- Per-(owner, uid, instance) record of the attendee's last delivered iTIP
-- response. This is the duplicate-RSVP idempotence key ([MS-ASCMD] §2.2.1.11 /
-- RFC 5546 §3.6.2): a client retry that repeats the same decision for the
-- same meeting instance must not re-deliver a second REPLY email to the
-- organizer, while a genuinely changed decision (accept → decline) must.
-- `instance_key` is "" for a whole-series response, or the RFC 5545 UTC
-- RECURRENCE-ID string for a single-instance response. `sequence` stores the
-- REQUEST's iCalendar SEQUENCE that the recorded REPLY answered (RFC 5546
-- §3.2.1.4): an organizer reschedule raises SEQUENCE, and the attendee's
-- response to the new revision is a distinct delivery even when the decision
-- is unchanged.
CREATE TABLE IF NOT EXISTS meeting_rsvp (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    owner TEXT NOT NULL,
    uid TEXT NOT NULL,
    instance_key TEXT NOT NULL DEFAULT '',
    decision INTEGER NOT NULL,
    sequence INTEGER NOT NULL DEFAULT 0,
    message_id TEXT,
    calendar_server_id TEXT,
    responded_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    UNIQUE(owner, uid, instance_key)
);

CREATE INDEX IF NOT EXISTS idx_meeting_rsvp_owner ON meeting_rsvp(owner);

-- Persisted user-created folder registry for the EAS folder-mutation commands
-- ([MS-ASCMD] §2.2.1.3 FolderCreate, §2.2.1.4 FolderDelete, §2.2.1.6
-- FolderUpdate). Stalwart remains the system of record: mail folders are JMAP
-- `Mailbox` objects and calendar/tasks/notes/contacts folders are CalDAV
-- collections. This table is the authoritative mapping from the EAS ServerId
-- the client sees to the backend identity, so user-created folders survive
-- gateway restarts and surface in FolderSync/GetHierarchy.
--
-- `server_id` is the EAS ServerId (== the JMAP mailbox id for mail folders, or
-- the CalDAV collection href for calendar-family folders); `backend_kind` is
-- 'jmap' or 'caldav'; `backend_id` is the backend identity (JMAP mailbox id or
-- CalDAV collection href). `parent_id` is the EAS ParentId ('0' = root).
CREATE TABLE IF NOT EXISTS folder_map (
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
);

CREATE INDEX IF NOT EXISTS idx_folder_map_owner ON folder_map(owner);
-- FolderSync / GetHierarchy enumerate `WHERE owner = ? ORDER BY display_name
-- ASC, server_id ASC`. Without an index on the ordering column pair, SQLite
-- does a full-table scan plus a filesort on every folder sync. The (owner,
-- display_name, server_id) index serves both the filter and the sort, so the
-- response can be streamed in index order.
CREATE INDEX IF NOT EXISTS idx_folder_map_owner_name ON folder_map(owner, display_name, server_id);

-- Pending EAS folder-map prunes (deferred deletion work list).
--
-- A folder deletion first destroys the backing JMAP mailbox (or CalDAV
-- collection) and only then prunes the matching `folder_map` row and journals
-- a `folder-delete`. If that prune fails — a DB error, or a transport failure
-- after the mailbox was already destroyed — the destroyed ids are unrecoverable
-- from the live backend: JMAP no longer returns the mailbox, so a retry cannot
-- re-derive the id, and for a deep subtree only the ids destroyed so far are
-- known. This table records those ids in the SAME transaction as the JMAP
-- destroy's acknowledgement, so the next folder-sync read (`FolderSync`,
-- `GetHierarchy`, EWS `SyncFolderHierarchy`) re-runs the prune and journals the
-- `folder-delete` — the client then receives the Delete instead of EAS
-- advertising a folder that no longer exists. A row is deleted only once its
-- `folder_map` row is confirmed gone and the journal row written.
CREATE TABLE IF NOT EXISTS pending_folder_prune (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    owner TEXT NOT NULL,
    server_id TEXT NOT NULL,
    created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    UNIQUE(owner, server_id)
);

CREATE INDEX IF NOT EXISTS idx_pending_folder_prune_owner ON pending_folder_prune(owner);

INSERT OR IGNORE INTO schema_version (version, description)
VALUES (9, 'v9: meeting_rsvp idempotence table for MeetingResponse/iMIP integrity');

INSERT OR IGNORE INTO schema_version (version, description)
VALUES (10, 'v10: journal_prune_state tracks the pruned-through journal id per owner for stale-watermark forced resync');

INSERT OR IGNORE INTO schema_version (version, description)
VALUES (11, 'v11: folder_map persists user-created EAS folders (JMAP Mailbox / CalDAV collection) across restarts');

INSERT OR IGNORE INTO schema_version (version, description)
VALUES (12, 'v12: email_keyword_baseline tracks per-collection message keyword (flag) state so email deltas emit <Change> for in-place flag edits');

INSERT OR IGNORE INTO schema_version (version, description)
VALUES (13, 'v13: pending_folder_prune defers a folder-map prune whose backend destroy already succeeded, so a failed mirror retry still journals the folder-delete');

CREATE TABLE IF NOT EXISTS pending_calendar_create (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    owner TEXT NOT NULL,
    href TEXT NOT NULL,
    display_name TEXT NOT NULL,
    created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    UNIQUE(owner, href)
);

CREATE INDEX IF NOT EXISTS idx_pending_calendar_create_owner ON pending_calendar_create(owner);

INSERT OR IGNORE INTO schema_version (version, description)
VALUES (14, 'v14: pending_calendar_create records the create intent AFTER MKCALENDAR succeeds, so a retry whose EAS response was lost reconciles instead of returning Status 2 for an orphan (it cannot recover a lost CalDAV reply, where the gateway never learned MKCALENDAR succeeded)');

-- Per-user reminder action state ([MS-OXRWSMTGS] §3.1.4.7.4.1): a Dismiss or
-- Snooze targets one reminder OCCURRENCE (the reminder-due instant the gateway
-- computed), so the key includes it. `snooze_until` NULL = dismissed for that
-- occurrence; otherwise the reminder re-surfaces at that instant.
CREATE TABLE IF NOT EXISTS reminder_state (
    owner TEXT NOT NULL,
    item_server_id TEXT NOT NULL,
    occurrence TEXT NOT NULL,
    snooze_until TEXT,
    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
    PRIMARY KEY (owner, item_server_id, occurrence)
);

CREATE INDEX IF NOT EXISTS idx_reminder_state_owner ON reminder_state(owner);

INSERT OR IGNORE INTO schema_version (version, description)
VALUES (15, 'v15: reminder_state persists EWS Dismiss/Snooze per reminder occurrence so GetReminders honours it');

-- Per-user SendMail ClientId ledger ([MS-ASCMD] §2.2.3.28): the ClientId
-- identifies one send request, so a retry of the SAME request must not submit
-- the message a second time. `state` is 'pending' (attempt recorded, outcome
-- unknown), 'submitted' (JMAP/SMTP accepted it) or 'rejected' (a definitive
-- failure, safe to resend).
CREATE TABLE IF NOT EXISTS email_submission_log (
    owner TEXT NOT NULL,
    client_id TEXT NOT NULL,
    state TEXT NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (owner, client_id)
);

CREATE INDEX IF NOT EXISTS idx_email_submission_log_owner ON email_submission_log(owner, updated_at);

-- Bcc recipients of a MAPI-composed draft.
--
-- Classic Outlook keeps Bcc recipients in the message's recipient table, but
-- RFC 5322 §3.6.3 means they must never be transmitted: the stored MIME is
-- what the submission sends, so a `Bcc:` header in the draft would disclose
-- every Bcc address to every recipient. The gateway therefore keeps them here
-- (keyed by the draft's backend id, which is stable across a re-save) so a
-- reopened draft still shows its Bcc recipients and the send envelope carries
-- them, while the message itself never contains them.
CREATE TABLE IF NOT EXISTS mapi_draft_bcc (
    owner TEXT NOT NULL,
    draft_id TEXT NOT NULL,
    bcc TEXT NOT NULL,
    PRIMARY KEY (owner, draft_id)
);

-- Receive-folder table ([MS-OXCSTOR] §2.2.1.4/§3.2.5.3): one row per
-- message class registered by a MAPI client, mailbox-scoped. The table is
-- durable store state, not per-connection state, so a registration made by
-- Outlook survives a reconnect, a session expiry or a gateway restart.
-- `message_class` is the case-folded lookup key; `explicit_class` keeps the
-- spelling the client used so `RopGetReceiveFolder` can echo it.
CREATE TABLE IF NOT EXISTS mapi_receive_folder (
    owner TEXT NOT NULL,
    message_class TEXT NOT NULL,
    explicit_class TEXT NOT NULL,
    folder_id INTEGER NOT NULL,
    modified INTEGER NOT NULL,
    PRIMARY KEY (owner, message_class)
);

INSERT OR IGNORE INTO schema_version (version, description)
VALUES (17, 'v17: mapi_receive_folder persists the MAPI receive-folder table per mailbox (MS-OXCSTOR 3.2.3)');

-- `RopLongTermIdFromId`/`RopIdFromLongTermId` ([MS-OXCROPS] §2.2.3.8/§2.2.3.9)
-- need no table: an ObjectId is `REPLID(16) · GlobalCounter(48)`
-- ([MS-OXCDATA] §2.2.1.3.1), so the conversion keeps the counter and swaps the
-- replica GUID in both directions ([MS-OXCSTOR] §3.2.5.8/§3.2.5.9). The
-- former `mapi_long_term_id` mapping table is dropped on upgrade.
DROP TABLE IF EXISTS mapi_long_term_id;

-- Per-mailbox `RopGetLocalReplicaIds` counter ([MS-OXCROPS] §2.2.13.13). A
-- process-local clock-seeded counter restarts at a fresh random base, which can
-- hand a client a GID range it already holds; persisting the next value makes
-- allocation collision-free across gateway restarts.
CREATE TABLE IF NOT EXISTS mapi_gid_counter (
    owner TEXT NOT NULL PRIMARY KEY,
    next_gid INTEGER NOT NULL
);

INSERT OR IGNORE INTO schema_version (version, description)
VALUES (18, 'v18: mapi_long_term_id + mapi_gid_counter make MAPI identity allocation restart-safe (MS-OXCROPS 2.2.3.8/2.2.13.13)');

INSERT OR IGNORE INTO schema_version (version, description)
VALUES (19, 'v19: LongTermID conversions are pure REPLID+GlobalCounter arithmetic; mapi_long_term_id dropped (MS-OXCSTOR 3.2.5.8/3.2.5.9)');
