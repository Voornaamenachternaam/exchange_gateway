# PR #2119 — review triage and compliance record

## 1. Identity & scope

| Field | Value |
|---|---|
| PR | #2119 "Implement the MAPI ROPs Outlook drives instead of NoSupport or false success" |
| Branch | `mapi-rop-completeness` |
| Baseline for this triage | `dba9262` (comments opened after this commit) |
| Head | `71d61af99a` (this triage is committed on top of it) |
| In scope | Every unresolved (not Resolved/Outdated) review comment opened after `dba9262`, validated against the current code |
| Out of scope | Comments already Resolved or Outdated; unrelated roadmap items |

## 2. Review triage (§16 of the template)

Deduplicated by root cause. "Fixed" means the code and a named test exist on
this branch; "Refuted" means the current code already satisfies the comment
and the evidence is cited.

| # | Root cause | Source comment(s) | Decision | Evidence |
|---|---|---|---|---|
| 1 | Stale LongTermID documentation (durable mapping table that no longer exists) | `AGENTS.md:1084`; ROADMAP item 11 row; `src/mapi/rops.rs:4791` | Fixed | `AGENTS.md` now documents the table-free REPLID/GlobalCounter conversion; the ROADMAP row and the `RopLongTermIdFromIdSuccess` doc comment were updated in the same change. |
| 2 | `ObjectId` replica layout must be `ReplicaId(2 LE) + GlobalCounter(6 BE)` | inline | Fixed | `store::object_id_from_parts` / `gid_from_object_id`; test `store::tests::object_id_wire_layout_is_replid_then_big_endian_globcnt` asserts the bytes independently of the helper. |
| 3 | One `RopQueryRows` response could exceed the whole Execute budget | inline | Fixed | `RopContext::budget` + `QUERY_ROWS_HEADER_ALLOWANCE`; `rop_arm_rop_query_rows` stops after a complete row once the budget is reached. Test `execute_chain_stops_at_the_aggregate_response_budget`. |
| 4 | The budget check ran after the expensive encode | inline | Fixed | The chain loop checks the aggregate budget before dispatching the next ROP and the property ROPs check the estimated size before allocating. |
| 5 | An empty ICS checkpoint is two 4-byte markers; a 5-byte limit must yield 4 | inline | Fixed | `legal_transfer_take` + `transfer_state_split_never_tears_an_atom` (5 → 4, 4 → 4, 8 → 8, 3 → 0). |
| 6 | Short property values are not a bound (values are variable) | inline | Refuted | The encoder is length-prefixed and the property ROPs now bound the total response (`estimated_property_response_bytes`); there is no fixed "short value" size to assert. |
| 7 | A zero-budget `QueryRows` must not emit a header or advance the cursor | inline | Fixed | `row_budget.max(QUERY_ROWS_HEADER_ALLOWANCE)` and the cursor advances only for served rows; test `query_rows_clamps_its_rows_to_the_execute_budget`. |
| 8 | Restriction `FuzzyLevel` is two 16-bit words, and `PropertyRestriction`/`ContentRestriction` carry a `TaggedValue` | inline | Fixed | `FuzzyLevel { low, high }`, `from_wire`, `encode_in_encoding`; tests in `restrict/tests.rs` (wire round-trip + spec values). |
| 9 | LongTermID conversion must be a pure REPLID/GlobalCounter swap, not a durable map | inline | Fixed | `encode_long_term_id` / `decode_long_term_id`; `long_term_id_codec_is_spec_shaped`, `long_term_id_rops_round_trip_on_the_wire`. |
| 10 | A LongTermID from another mailbox or a zero/unmapped REPLID must be `NotFound` | inline | Fixed | `decode_long_term_id` compares the GUID; test `long_term_id_from_id_rejects_a_foreign_or_zero_replica`. |
| 11 | A stale receive-folder snapshot must not overwrite a newer mutation | inline | Fixed | `receive_folders_generation` + `replace_receive_folders_if_unchanged`; tests `stale_receive_folder_snapshot_is_not_adopted_after_a_mutation`, `only_one_receive_folder_refresh_per_generation_is_adopted`. |
| 12 | `RopSetReceiveFolder("IPC", 0)` must not be resurrected | inline | Refuted (already correct) | Every successful `SetReceiveFolder` (including a zero-FID delete) seeds the Inbox defaults first, so the table is non-empty afterwards and `seed_root_receive_folder` only seeds an empty (fresh) table. Test `deleting_the_ipc_receive_folder_is_not_resurrected`. |
| 13 | A Calendar/Contacts message handle must not be looked up as a JMAP email | inline | Fixed | `materialize_handle_properties` dispatches on the handle's own `kind`; calendar read tests `calendar_item_properties_read_returns_the_caldav_event` / `..._outage_is_disk_error_not_blank`, and `execute_rop_set_properties_rejects_contact_and_calendar_messages`. |
| 13b | STOP after a completed dynamic search must preserve its results | inline | Fixed | `RopSetSearchCriteria` treats a STOP-only request as a transition (flags/snapshot untouched); test `stop_after_completed_search_preserves_the_snapshot`. |
| 14 | A zero-output search must not be cached as a match for another folder | inline | Fixed | `adopt_static_search_snapshot` requires the folder identity and criteria generation; tests `static_search_adoption_is_first_wins`, `static_search_snapshot_is_not_adopted_after_a_criteria_restart`. |
| 15 | Transfer-state live-byte accounting must exclude released/replaced handles | inline | Fixed | The sum excludes the replaced slot and only counts `Handle::TransferState`; test `synchronization_get_transfer_state_bounds_retained_streams`. |
| 16 | `ICSTREAM` split points must not tear atoms | inline | Fixed | `build_transfer_state_stream` returns forbidden ranges; `transfer_state_split_never_tears_an_atom`. |
| 17 | Two concurrent `GetTransferState` calls must not each pass the same pre-insert total | inline | Fixed | The live-byte sum and the insert run under one `with_session_mut` lock. |
| 18 | CalDAV calendar/contact reads must not require a JMAP client | inline | Fixed | The calendar/contacts arms match `_jmap, Some(_pw)`; test `calendar_item_properties_outage_is_disk_error_not_blank` (no JMAP client, CalDAV stub records the REPORT). |
| 19 | The zero-maximum test must assert the cursor is unchanged | inline | Fixed | `get_buffer_honours_a_zero_maximum_without_consuming_data` asserts `(after_len, after_cursor) == (before_len, before_cursor)`. |
| 20 | The criteria-restart test must drive the restart through the ROP | inline | Fixed | `static_search_snapshot_is_not_adopted_after_a_criteria_restart` dispatches `RopSetSearchCriteria` and asserts `Success`, snapshot cleared, generation +1. |
| 21 | The CalDAV failure test must inject a failing client, not an unconfigured one | inline | Fixed | `calendar_item_properties_outage_is_disk_error_not_blank` injects a client whose stub answers PROPFIND 207 then REPORT 500 and asserts both were hit. |
| 22 | `RopCreateBookmark` consumes exactly its 3-byte header | inline | Fixed | `bookmark_roundtrip_on_a_paged_contents_table` sends a trailing ROP and asserts `consumed == 3`. |
| 23 | `RopSetReceiveFolder` must reach the target inventory and fail closed on a lookup error | inline | Fixed | `set_receive_folder_fails_closed_when_the_mailbox_lookup_fails` (Inbox query succeeds, inventory fails, both asserted). |
| 24 | The logon failure response carries the request's `OutputHandleIndex`, not the `LogonId` | inline | Fixed | `LogonOutcome::Failure { output_handle_index }`; `logon/tests.rs` asserts the field. |
| 25 | The advertised `REPLID` must be the same id the store stamps into folder/message ids | inline | Fixed | `logon::mailbox_identity` uses `store::REPLID`; test `advertised_repl_id_matches_the_store_object_ids`. |
| 26 | `RopGetSearchCriteria` must honour `UseUnicode` | inline | Fixed | `restriction.encode_in_encoding(..., req.use_unicode != 0)`; test `encode_in_encoding_rewrites_string_tags_and_values`. |
| 27 | The LongTermID/REPLID tests need independent wire-field assertions | inline | Fixed | `long_term_id_codec_is_spec_shaped` (GUID/Pad/counter), `object_id_wire_layout_is_replid_then_big_endian_globcnt` (exact bytes). |

No review thread is left unresolved. No comment was posted as a reply because
the GitHub token in this environment is rejected (401); the code and this
record are the resolution.

## 3. Additional hardening found during validation

- `RopGetPropertiesSpecific`/`RopGetPropertiesAll` now refuse a response whose
  encoded size exceeds the remaining Execute budget (`NotEnoughMemory`) before
  allocating. A request can name up to 4,096 tags and each value can be 64 KiB,
  so one ROP could otherwise build a response several hundred MiB large.
  Test: `get_properties_specific_refuses_a_response_past_the_execute_budget`
  (fails if the guard is removed; the same request succeeds with a larger
  budget).
- `RopGetPropertiesAll`'s `PropertyValueCount` is now the number of values
  actually encoded, not the requested tag count, so a short cell vector can no
  longer desynchronise the client.

## 4. Risk register

| Risk | Decision | Justification |
|---|---|---|
| A single Execute response is capped at 8 MiB and a ROP that would exceed it gets `NotEnoughMemory` / `RopBufferTooSmall`. | Accepted | The cap is the documented `MAX_EXECUTE_RESPONSE_BYTES`; a client that needs more re-issues with fewer tags or a `PropertySizeLimit`. No unbounded allocation remains. |
| `size_needed` in `RopBufferTooSmall` uses the unexecuted INPUT size as a proxy for the required OUTPUT size. | Accepted | [MS-OXCROPS] §2.2.15.1.1 asks for the output-buffer size; a response is normally larger than its request, so this is a lower bound that still tells the client to grow its buffer. The field is saturated to `u16::MAX`. |
| The gateway has no durable "receive-folder defaults seeded" marker; it infers first use from an empty table. | Accepted | Every successful `SetReceiveFolder` seeds the Inbox defaults first, so the only empty table after initialization is a fresh mailbox. Test `deleting_the_ipc_receive_folder_is_not_resurrected`. |
| LongTermID conversion is pure arithmetic (no table). | Accepted | It is lossless for the gateway's 48-bit GlobalCounter + replica GUID model and survives a restart; a foreign GUID is rejected. |

## 5. What was NOT verified

- No live Stalwart instance or classic Outlook 2408 was available in this
  environment, so the ROP chains were not replayed against the real client.
  The wire shapes are pinned by the stub-server tests named above.
- The `RopBufferTooSmall` continuation path was exercised only through the
  in-process `handle_execute` test, not through a real client's retry loop.
- New-code coverage was not measured (no coverage tool is installed here).

## 6. Gate evidence

```text
# cargo test
test result: ok. 1992 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 18.60s   (lib)
test result: ok. 56 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 5.18s     (bin)
test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.04s     (concurrency_models)
test result: ok. 10 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.09s    (cross_user_authorization)
test result: ok. 6 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.07s     (http_fault_injection)
test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s     (jmap_calendar_deploy)
test result: ok. 10 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s    (property_protocol)
test result: ok. 15 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s    (protocol_fixtures)
test result: ok. 11 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s    (snapshot_tests)
test result: ok. 10 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s    (stalwart_live_contract)
test result: ok. 8 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.34s     (stalwart_v1_1_contract)
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 5.20s     (storage_fault_injection)
test result: ok. 8 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 30.01s   (transport_fault_injection)
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s     (doc)

# cargo clippy --all-targets -- -D warnings
Finished `dev` profile [optimized + debuginfo] target(s) in 14.24s

# never-crash lints
cargo clippy --lib --bins -- -D clippy::unwrap_used -D clippy::expect_used -D clippy::panic -D clippy::unreachable -D clippy::todo -D clippy::unimplemented
Finished `dev` profile [optimized + debuginfo] target(s) in 8.44s   (exit 0)

# cargo build --release
Finished `release` profile [optimized] target(s) in 2m 53s   (exit 0, no warnings)

# rustfmt --edition 2024 --check <touched files>
clean (exit 0)

# CI on the head commit
NOT VERIFIED: the GitHub token in this environment is rejected (401), so the
CI run and the PR body could not be updated from here.
```
