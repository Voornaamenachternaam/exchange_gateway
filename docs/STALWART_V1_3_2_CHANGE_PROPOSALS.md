# Proposed changes to exchange_gateway driven by Stalwart Mailserver v1.3.2

**Status:** proposal + implementation log. §10 records what has landed (gateway-only code and
tests; the backend pin stays v1.1.0 and no use case changes).
**Shipped backend:** Stalwart Mailserver **v1.1.0** (unchanged; `tests/stalwart/bootstrap.sh:37`
digest `…:v1.1.0@sha256:f772aa6e…`).
**Use case:** unchanged — Classic Outlook for Windows (POX Autodiscover → MAPI/HTTP + NSPI/OAB +
EWS + OAB) and Outlook Android 5.2645.1 (mobile Autodiscover → EAS 16.1), translated to
JMAP-first Stalwart APIs with CalDAV/CardDAV only for the verified fallback paths.

## 1. Ground rules applied to every row

1. **The gateway stays.** Stalwart v1.2.0 added its own EWS / MAPI-over-HTTP / ActiveSync /
   Autodiscover stack (`x:Exchange`, disabled by default). Adopting it would delete the gateway
   and change the use case, so every proposal keeps the backend's Exchange stack **off** and
   keeps the gateway as the only Exchange front end (§5, C1).
2. **v1.1.0 keeps working.** Nothing here may require 1.3.2. Every change is either
   version-neutral or gated on what the live session advertises/presents
   (`Session.capabilities`, an `x:*` object probe). The existing `supports_calendar` /
   `supports_contacts` / `supports_availability` probes (`src/jmap.rs:8317`, `:9917`, `:8330`)
   are the pattern.
3. **1.3.2 is the only valid forward target.** Tags `v1.2.0` … `v1.3.1` are published as
   **withdrawn** ("Please upgrade to v1.3.2"). Any compatibility claim is made against v1.3.2.
4. **No feature is fixed by removing a guard.** All existing caps, fail-closed checks and the
   never-crash lint set stay intact.

**Sources:** GitHub release notes for `v1.1.0` (2026-11-09) … `v1.3.2` (2026-12-21), read in full
(`stalwartlabs/stalwart` releases API), plus a code survey of this tree.

## 2. Priority scale

| Priority | Meaning |
|---|---|
| **P0** | On 1.3.2 the gateway is *wrong or silently broken* (data loss, rules stop working, send refused, wrong answer) although tests stay green. |
| **P1** | On 1.3.2 the gateway returns the wrong error, falls back to a misleading path, or wastes backend resources; behaviour is still recoverable. |
| **P2** | Parity/robustness improvement that keeps the two backends behaving the same for the supported clients. |

---

## 3. A — Correctness / compatibility (must land before any v1.3.2 backend is qualified)

| ID | Stalwart change (version introduced) | Gateway evidence today | Proposed gateway change | v1.1.0-safe? | Prio |
|---|---|---|---|---|---|
| **A1** | `x:MailRule` rules + vacation are compiled into one **read-only** Sieve script named `managed` (1.2.0). `SieveScript/set` reports `sieveIsActive` and refuses unsupported `require`s (1.2.1, 1.2.2). | `JmapClient::get_sieve_script` picks the **active** script (`src/jmap.rs:6386-6392`); `set_sieve_script` updates the **active** script (`src/jmap.rs:6432-6448`). MAPI Outlook rules read-modify-write that script (`src/mapi/handler.rs:11706`, `:11734`). On 1.3.2, any server-side rule/vacation makes `managed` active → the gateway reads the wrong script and its write is refused (surfaced as `DiskError`). | Select the gateway-owned script **by name** (`SIEVE_SCRIPT_NAME = "exchange-gateway"`, `src/jmap.rs:6244`) and never `managed`/read-only; only the gateway's own script may be updated/activated. When `x:MailRule` exists, translate MAPI rules to `x:MailRule` and let Stalwart own the active script (see B2). Keep the Sieve path for 1.1.0. | Yes — name-scoped selection is strictly safer. | **P0** |
| **A2** | Unknown entries in `using` now answer `unknownCapability` (1.2.2). Previously an unadvertised URN did not fail the request. | Every call passes a hardcoded `using` array, e.g. `["…:core","…:submission"]` (`src/jmap.rs:6509-6515`), Sieve (`:6447`), availability (`:10570`); the `supports_*` probes gate *features*, not per-call `using`. A deployment with a disabled capability (Sieve, contacts, calendars) now fails the whole method call. | Build `using` from the cached session's advertised capabilities ∩ requested set (plus `core`); log skipped URNs; fail with a typed `CapabilityMissing` only when a *required* capability is absent. Add a stub-session test per capability. | Yes (same request shape where all are advertised). | **P1** |
| **A3** | `Email/set` rejects `invalidPatch` for a keyword/mailbox pointer deeper than one level and for an update that both replaces and patches `keywords`/`mailboxIds` (1.2.1); `/get` dedupes repeated ids (1.2.1). | All current patches are one-level (`keywords/$seen` `src/jmap.rs:5031`, `mailboxIds/<id>` `src/jmap.rs:1668`, `src/email.rs:1945`, move helper `src/jmap.rs:10857`), but nothing prevents a future/combined update object from mixing a full `mailboxIds` map with `mailboxIds/...` pointers. | Centralise membership/keyword patches in the existing helpers; add a debug assertion + unit test that no update object mixes the map and the pointer form; map `invalidPatch` to a typed client error (EAS status 6, EWS `ErrorInvalidUpdate`) instead of a retry. | Yes. | **P1** |
| **A4** | Mailbox names containing control characters are refused over JMAP/Sieve/Exchange (1.2.2); `Mailbox/set` refuses two same-named siblings in one request (1.2.1) and returns the stored (whitespace-trimmed) name (1.2.3). The calendar/contact parser is stricter about unknown parameters and control characters (1.3.2). | `eas_folders::create_folder` trims and length-limits but never rejects control characters (`src/eas_folders.rs:271-320`); `JmapClient::create_mailbox` reads only `created.c0.id` (`src/jmap.rs:5938-6007`), so a server-trimmed name diverges from the folder map. | Reject CR/LF/other control characters (and names that trim to empty) **before** the JMAP write with the protocol error (EAS FolderCreate status 6 / EWS `ErrorInvalidOperation`); adopt `created.c0.name` when present and persist it; sanitise control characters out of client-supplied iCalendar/vCard values before `CalendarEvent/set` / `ContactCard/set`. | Yes. | **P1** |
| **A5** | Creating an `EmailSubmission` requires `emailSend` (1.2.2); EWS/EAS/MAPI enforce create/update/destroy permissions of app passwords, API keys and roles (1.2.3); cancelling a delivered submission answers `cannotUnsend` (1.2.2). | `SubmissionAck::from_responses` (`src/jmap.rs:1939-2000`) flattens every `notCreated` into a plain string; callers may then fall back to SMTP submission. A `forbidden` therefore looks like a transient JMAP failure and triggers a transport that will be refused for the same permission. | Classify SetErrors (`forbidden`, `accountReadOnly`, `notFound`, `cannotUnsend`) into typed permanent errors; on `forbidden` **do not** fall back to SMTP (same permission) — answer EAS status 6 / EWS `ErrorAccessDenied`. Document the required role/app-password permissions in `DEPLOY_RUNBOOK.md` (`emailSend`, `jmapEmailGet`, mailbox create/update/destroy). | Yes (v1.1.0 never returns `forbidden` there; classification is a no-op). | **P0** |
| **A6** | `Principal/getAvailability` returns `forbidden` instead of an empty list when the caller may not see the principal's free/busy (1.3.2); `shareFreeBusy` + per-account working hours land in `x:CalendarSettings` (1.2.0); tenant isolation of availability (1.3.1). | `get_availability` returns `Err` for a method-level `error` (`src/jmap.rs:10533-10595`); callers then fall back to an event query, so an authorization refusal is reported as "no busy periods" instead of "not permitted". EWS refuses every non-self mailbox outright (`src/ews.rs:11515-11530`). EAS `ResolveRecipients` authenticates as **each recipient using the caller's password** (`src/eas.rs:6027-6040` → `:5764`), which always fails for a third party and burns a failed login against that account; the recipient's availability is then silently empty. | Treat `forbidden` as a distinct `AvailabilityForbidden` (never fall back to an event query, which turns a refusal into "free"; return the EWS per-mailbox error / EAS empty availability instead). Where the backend permits it (1.3.2 `shareFreeBusy`), answer cross-principal free/busy with the **caller's** credentials via `Principal/getAvailability`, and use it for EAS `ResolveRecipients` instead of authenticating as the recipient. | Yes (capability-gated; 1.1.0 path unchanged). | **P1** |
| **A7** | Blob downloads honour a single HTTP `Range` (`206` + `Content-Range`, `416`) and carry a strong `ETag` checked by `If-Range` (1.2.2). | `download_blob_range` downloads the **whole** blob and discards bytes outside the window; no `Range` header is sent (`src/jmap.rs:2647-2760`). | Send `Range: bytes=start-end-1`, validate `206`/`Content-Range`, map `416` to EAS Fetch status 8, keep the current streaming/slice path for a `200` (server ignored Range → v1.1.0). Cache the ETag for `If-Range` resumption. | Yes (200 fallback). | **P1** |
| **A8** | `/set` and `Blob/upload` calls over `maxObjectsInSet` are refused **before** creation references are resolved (1.3.2). | `SessionLimits` parses only `maxSizeUpload`, `maxSizeRequest`, `maxConcurrentRequests` (`src/jmap.rs:178-196`); `maxObjectsInSet` is never read; `COPY_BATCH` is a hard-coded 500 (`src/jmap.rs:7781`). | Parse `maxObjectsInSet` (default 500, floor 1) and clamp every create/set/destroy batch (`Email/set`, `Email/import`, `ContactCard/set`, `CalendarEvent/set`, `Mailbox/set`) to `min(hard cap, advertised)`; never carry `#c0` creation references across batch boundaries. | Yes. | **P1** |
| **A9** | `Email.maxHeaderSize` is capped at 1 MiB; larger configured values are treated as 1 MiB (1.3.2). | No header-section size check before `Email/import`; `submit_raw_mime` only compares total bytes to `maxSizeUpload` (`src/jmap.rs:6708-6735`); `InternetMessageHeaders` renders whatever the raw header blob holds (`src/email.rs:709`). | Validate the header section (bytes up to the first empty line) against `min(configured cap, backend maxHeaderSize)` — read `x:EmailSettings` when present, else assume 1 MiB — **before** upload; map to EAS SendMail status 6 / EWS `ErrorInvalidMessage`. Apply the same cap to structured `Email/set` custom headers. | Yes (1.1.0's default is larger, so no legitimate message is newly refused). | **P2** |
| **A10** | The `id`/`recurrenceId` of a changed occurrence follow the series time zone, also when the stored `RECURRENCE-ID` names another zone or UTC (1.3.2); a cancelled instance keeps duration/participants on the attendee copy (1.3.0). | Overrides are never inspected in Rust: `recurrence_overrides` is parsed and then unused (`src/jmap.rs:1217`, `:1315-1362`, no consumer), so the ICS served to clients is calcard's JSCalendar→ICS export of `recurrenceOverrides`, while the ICS the gateway writes comes from its own instant-based `RECURRENCE-ID` parsing (`src/calendar.rs:928`, `:1059`). The two paths assume the same zone convention. | Verify against 1.3.2 that the opaque `recurrenceOverrides` keys calcard exports and the `RECURRENCE-ID` values the gateway writes denote the same instants (normalise to an absolute instant against the parent `start` + `timeZone` before comparing/emitting); add a live round-trip test for a UTC series with a zone-qualified override and the inverse, plus the cancelled-instance case. | Yes (test/hardening; v1.1.0 convention unchanged). | **P1** |
| **A11** | Calendar items and tasks carry files as **iCalendar attachments** (`ATTACH`) over EWS/MAPI/EAS (1.3.2). | Calendar/task attachments live only in the gateway's own SQLite store (`crate::attachment::FileAttachment`, served at `src/eas.rs:3894-3935`); nothing in `src/jscalendar.rs` maps JSCalendar `links`, and `to_ics` (`src/jmap.rs:1265`) is calcard's export (its `links` handling is unverified). An event edited by the gateway can therefore drop attachments 1.3.2 stored on the event, and nothing outside the gateway sees gateway attachments. | Dual-path: when the event carries `links` (1.3.2), fetch via `Blob/get`/`downloadUrl` and render `ATTACH` for EAS/EWS; when the gateway writes an event with attachments, upload blobs and write JSCalendar `links` as well as (or instead of) the local store. Keep the local store as the v1.1.0 path. Round-trip test byte-for-byte. | Yes (local store remains the fallback). | **P1** |
| **A12** | Recurring events with `RDATE` dates store and show every occurrence, and edits land on the same event (1.3.2). | No `RDATE` handling anywhere (absent from `src/calendar.rs`, `src/jscalendar.rs`); the gateway's own occurrence expansion uses the `rrule` crate only (`src/ews.rs:13577`), so RDATE instants are not expanded; `render_ics` emits `RRULE`/`EXDATE`. | Parse, expand and render `RDATE` (TZID and `VALUE=DATE`), include RDATE instants in occurrence expansion (EAS Sync/Find, EWS `FindItem` expansion, free/busy), and mirror it on write; verify against a 1.3.2 instance. | Yes (no RDATE stored today; additive). | **P2** |
| **A13** | iTIP `COUNTER` (propose-new-time) is recorded on the organizer's event and `COMMENT` reaches the organizer (1.3.2). | `meeting/rsvp.rs` already builds/sends a COUNTER over SMTP but deliberately does not record it (`src/meeting/rsvp.rs:45-52`); attendee copies pin `SCHEDULE-AGENT=CLIENT` so Stalwart's scheduler never re-emits (`:36`). On 1.3.2 the organizer's server now records the COUNTER itself, so the organizer copy (server-applied) and the attendee copy (gateway-applied) are updated by two different actors; the two could diverge, and a duplicate application would corrupt the instance state. | Re-validate the pipeline against 1.3.2: assert the counter is applied exactly once and that the attendee copy converges with the organizer's stored state; store the counter state on the attendee copy; carry the EWS `AcceptItem`/`DeclineItem` comment into the REPLY `COMMENT` (1.3.2 surfaces it). Add a live assertion for the resulting organizer event. | Yes (no server-side COUNTER handling on 1.1.0; the guard is inert). | **P2** |

---

## 4. B — Feature parity that keeps the same use case (optional, additive)

| ID | Stalwart 1.3.2 capability (introduced) | Gateway evidence today | Proposed gateway change | v1.1.0-safe? | Prio |
|---|---|---|---|---|---|
| **B1** | `MDN/send` + `MDN/parse` (RFC 9007, `urn:ietf:params:jmap:mdn`) (1.2.0); read/deleted receipts sent by the Exchange stack (1.3.2). | No read-receipt path at all: no `MDN`, `Disposition-Notification`, or `DispositionNotification` anywhere in `src/`. | Implement EAS `Settings`/`SendMail` read-receipt requests and EWS receipt requests via `MDN/send` when the capability is advertised; on 1.1.0 keep today's "not supported" behaviour (or an SMTP `Disposition-Notification-To` fallback, if the runbook allows it). | Yes (capability-gated). | P2 |
| **B2** | `x:MailRule` server-side rules + `x:BlockedSender`/`x:SafeSender` lists, permissions `sysMailRule*`, `sysBlockedSender*`, `sysSafeSender*` (1.2.0); `MarkAsJunk` updates those lists (1.3.2). | MAPI rules are rendered to a Sieve script (`src/mapi/rules.rs`, `modify_rules_apply`); EWS `MarkAsJunk` only moves the item (`src/ews.rs:13267`). | Translate MAPI rule rows to `x:MailRule` and `MarkAsJunk` to blocked/safe sender updates when those objects exist (probe returns non-`unknownMethod`); keep Sieve on 1.1.0. This is also the long-term fix for A1. | Yes (probe-gated). | P2 |
| **B3** | Working hours in `x:CalendarSettings`, shared with JMAP/CalDAV/EWS (1.2.0, 1.3.2). | The gateway has no working-hours store: EWS `GetUserConfiguration` (`OWA.WorkHours`) returns a static Mon–Fri 08:00–17:00 UTC block (`src/ews.rs:14390-14400`, `:14607`), and `GetUserAvailability` never emits `WorkingHours` at all — its `FreeBusyView` carries only `MergedFreeBusy` + `CalendarEventArray` (`src/ews.rs:11535-11550`). | Read/write working hours from `x:CalendarSettings` when available and emit them in `GetUserConfiguration` and in the `GetUserAvailability` `FreeBusyView`; keep the static block on 1.1.0. | Yes (probe-gated). | P2 |
| **B4** | Resource accounts for rooms/equipment with capacity and location (1.2.0); room-finder data in the address book, `FindPeople`, `ResolveNames` (1.3.2). | `GetRoomLists`/`GetRooms` are served from a local `room_list` table (`src/storage.rs:4275`, `src/room.rs`), never from the backend. | Populate room lists/rooms from Stalwart resource accounts (`x:Resource*`) when present so Outlook's room finder matches the backend; keep the local table on 1.1.0. | Yes (probe-gated). | P2 |
| **B5** | Contacts keep phonetic names, nickname, gender, office location, additional IM/web addresses and identifiers; an Outlook save keeps fields Outlook does not show (1.3.2). vCard 4.0 dates preserved (1.3.1). | EAS updates already merge partial fields and preserve unknown vCard properties (`merge_vcards`, `src/contacts.rs:820-863`), but the write step converts vCard → JSCard (`vcard_to_jscard`, `src/jscard.rs`) and that mapping only covers the fields the gateway models (no phonetic names, `GENDER`, office location). The conversion is the lossy step. | Extend the vCard ↔ JSCard mapping so unmodelled properties survive a gateway write (round-trip test with 1.3.2's richer card); keep mangled/unknown `X-*` properties verbatim as today. | Yes (additive mapping). | P2 |
| **B6** | Address book and `ResolveNames` sort ignoring case and accents, and search every address book (1.3.2); `Principal/query` `text`/`name` filter semantics changed (1.1.1). | GAL/EWS lookup sorts by raw/ASCII-lowercased keys (`src/mapi/nspi.rs:811`), and directory search uses the admin `x:Account/*` extension. | Apply Unicode case/accent folding to GAL/`ResolveNames`/`FindPeople` ordering and include every address book the caller may read; add fixtures with accented names. | Yes (result-set improvement only). | P2 |
| **B7** | HTML bodies of calendar items and tasks stay HTML (`STYLED-DESCRIPTION` + derived plain text) (1.3.0); Outlook shows task HTML and the RTF view of HTML bodies (1.3.2). | No `descriptionContentType` handling in `src/jscalendar.rs`; the gateway writes a plain `description` only, and relies on calcard's export for `STYLED-DESCRIPTION` precedence (unverified). | Carry `descriptionContentType: text/html` on write (EWS/EAS HTML bodies) and render the HTML body (plus the derived plain text) on read; verify calcard's `STYLED-DESCRIPTION` handling and add a round-trip test. | Yes (plain text remains correct on 1.1.0). | P2 |
| **B8** | ActiveSync devices see the Junk folder as "Junk Email" (1.2.4). | EAS `FolderSync` exposes the backend mailbox name for the `junk` role. | Render the `junk` role as "Junk Email" in EAS folder listings (Exchange parity); localised via the same display-name path as other system folders. | Yes. | P2 |
| **B9** | EWS recipients/senders with a blank display name are written as a bare address (1.3.2). | EWS/EAS address rendering builds `Name <addr>` unconditionally in places (`src/email.rs` address helpers). | Emit a bare address when the display name is empty, matching Exchange. | Yes. | P2 |

---

## 5. C — Operations / deployment (no code path change to the protocol surface)

| ID | Stalwart change | Why it matters to this deployment | Proposed action | Prio |
|---|---|---|---|---|
| **C1** | `x:Exchange` (EWS, MAPI/HTTP, EAS 14.1/16.1, Autodiscover) added to Stalwart, **disabled by default** (1.2.0); WSDL/`ErrorInvalidOperation`/64 MiB `/413` refinements (1.3.2). | If it is ever enabled, the backend claims the same protocol endpoints and shares the same stores with a second implementation — outside the use case and untested by this suite. | Add a startup/deploy guard: when the admin session exposes `x:Exchange`, read it and refuse to start (or log a hard error) if `enable` is true. Document in `DEPLOY_RUNBOOK.md` that the backend Exchange stack must remain disabled. Do not add any route that points at the backend's Exchange endpoints. | **P1** |
| **C2** | New default-role permissions: `sysMailRule*`, `sysBlockedSender*`, `sysSafeSender*`, `sysCalendarSettings*`, `sysExchangeGet/Update` (1.2.0); `sysBranding*`, `sysMessagingGateway*` (1.2.4); `sysPasskey*` (1.1.0). Upgrades need one restart with `STALWART_UPDATE_ROLE_PERMISSIONS=true`. | B2/B3 and the C1 guard need those permissions; without them the probe answers `forbidden` and the gateway must degrade, not fail. | Document the upgrade step; add a startup capability/permission probe that logs exactly which optional features are unavailable. Keep the gateway's admin directory account limited to `sysAccountGet/Query` + `sysMailingList*`. | P2 |
| **C3** | Configuration migrations run once at startup (1.2.4); settings renames/removals: `archiveDeletedItemsFor` (1.2.3), relay `auth` creds (1.2.2), `httpRsvpUrl`/`trustedProvider` (1.3.0), `emailTemplate` (1.2.4); SIGHUP reloads TLS/settings (1.2.2). | The gateway must not depend on any of these settings, and the operator needs a correct upgrade order if the backend is ever moved. | Add a "backend version/upgrade" section to `DEPLOY_RUNBOOK.md` listing these migrations and the SIGHUP reload; assert the gateway's config does not reference removed settings. | P2 |
| **C4** | Open sessions end on OAuth revocation/credential expiry (1.2.2, 1.2.4); EventSource notifications are limited to data types the app password/API key may read (1.3.0). | The EAS `Ping`/MAPI notify path depends on the SSE monitor (`src/jmap_push.rs`); a revoked app password would make it reconnect forever. | Treat repeated `401/403` on the SSE stream as a credential failure: stop the monitor, invalidate the cached auth probe, and let the client re-authenticate (no busy reconnect). Keep the polling fallback for deployments that use restricted app passwords. | P2 |
| **C5** | `book`, `poll`, `video`, `rsvp` become reserved application path prefixes on the backend (1.3.0); RSVP links move to `/rsvp#i=…` (1.3.0, restored for old links in 1.3.1). | Public routing (Cloudflare ingress) must not collide, and the gateway must not mint `/rsvp` links. | Confirm no ingress rule or gateway route uses those prefixes; keep the gateway's iMIP-REPLY design (no link minting). | P2 |
| **C6** | `v1.2.0` … `v1.3.1` are withdrawn releases. | Forward-compat work must not be validated against an intermediate tag. | Pin the forward-compat test image to `v1.3.2` by digest only. | P1 |

---

## 6. D — Qualification and tests (proves the rows above without changing the shipped pin)

| ID | Proposed change | Notes |
|---|---|---|
| **D1** | Add `tests/stalwart_v1_3_contract.rs` (stub, request-wire assertions) next to the existing `tests/stalwart_v1_1_contract.rs`. | The v1.1.0 file stays authoritative for the shipped backend; the 1.3.2 file pins the new shapes (`Range`/206, `maxObjectsInSet` batching, `using` filtering, `forbidden` availability, `x:MailRule` probe). |
| **D2** | Add an **opt-in** live job that boots `stalwartlabs/stalwart:v1.3.2@sha256:…` via the existing `tests/stalwart/bootstrap.sh` (the script already accepts `STALWART_IMAGE`), on `workflow_dispatch`/label, running `stalwart_live_contract` + `jmap_calendar_deploy`. | Does not touch `.github/workflows/live-stalwart.yml`'s v1.1.0 job or the production pin; no scheduled drift risk. |
| **D3** | New live/contract cases for: managed-Sieve coexistence (a server rule + an Outlook rule), a `forbidden` availability answer, a `Range` download, calendar attachment `links`, `RDATE`, `recurrenceId` time zone, control-character folder names, oversized `Email.maxHeaderSize`, a `notCreated/forbidden` submission, and `maxObjectsInSet` refusal. | Each case names the mutation it catches (e.g. removing the `using` filter must fail the disabled-capability test). |
| **D4** | Capability-matrix unit test over a stub session that omits exactly one capability per run; assert unrelated methods still work and the degraded feature reports its typed outcome. | Pins A2 and prevents a regression to hardcoded `using` arrays. |
| **D5** | Extend `src/jmap/tests.rs` for A3/A4/A8/A10 with pure unit tests (no live backend). | Keeps the default `cargo test` suite able to catch the 1.3.2-shape defects. |

---

## 7. E — Explicitly no action (so the release notes are covered, not ignored)

| Release-note area | Reason for no action |
|---|---|
| Stalwart's own EWS/MAPI/EAS/Autodiscover and `x:Exchange` behaviour (1.2.0–1.3.2: WSDL, `ErrorInvalidOperation`, 64 MiB/413, `EffectiveRights`, Outlook-for-Mac compatibility, Schedule Send, mail tips, group mailboxes) | Not the gateway's code path; the use case requires the gateway. Only C1 (keep it disabled) and B-items that consume shared data apply. |
| Booking pages, polls, video providers (`x:Booking*`, `x:Poll`) (1.3.0) | New backend product features; outside the Outlook/EAS translation contract. |
| `FileNode`/`FileStorage.maxSize` (1.3.2) | The gateway never calls `FileNode/*` (verified: no reference in `src/`). |
| `EmailSubmission.smtpReply` format change (1.3.0) | Never read; `SubmissionAck` decides on `created`/`notCreated` only (`src/jmap.rs:1939-2060`). |
| `ParticipantIdentity/get` `accountId` (1.3.0) | Method not used. |
| WebSocket push / push-subscription destruction on 404/410 (1.2.2, 1.3.0) | The gateway uses SSE `eventSourceUrl` with `types=Email` (`src/jmap_push.rs:310`), not WebSocket or `PushSubscription/*`. |
| `sentAt`/`header:Date:asDate` now `null` for out-of-range dates (1.2.2) | `sent_at` is `Option<String>` and every consumer uses `unwrap_or("")`/`Option` (`src/jmap.rs:580`, `src/email.rs:52`) — already null-safe. |
| `Mailbox/get` `shareWith` default/null and `urn:ietf:params:jmap:mail:share` (1.2.2) | `share_with` is already `Option` (`src/jmap.rs:750-754`) and is only read when explicitly requested. |
| `Mailbox/changes` first-state fix (1.1.1); `Email/set` keyword patch rules (A3 excepted) | `Mailbox/changes` is not used; keyword/mailbox patches are one-level and covered by A3. |
| `CalendarEvent/parse`/`ContactCard/parse` `notParsable` (1.3.2) | `parse` is never called (`CalendarEvent/parse` appears only in a module comment, `src/jmap.rs:18`). |
| IMAP, POP3, SMTP/MTA, DKIM/DKIM2, DMARC, spam filter, ACME, telemetry, storage/backup, cluster, OAuth-provider changes | Outside the gateway's JMAP/CalDAV/CardDAV/SMTP-submission contract. |
| `Principal/query` `text`/`name` semantics (1.1.1) | The gateway filters only on `accountIds` (`src/jmap.rs:10478-10490`). |
| `Email.maxHeaderSize`, `maxObjectsInSet`, `Range` … | Covered above (A7–A9), not "no action". |

---

## 8. Suggested landing order

1. **D1/D4/D5** (contract + unit tests) — they can be written against v1.1.0 and fail only once 1.3.2 behaviour is simulated.
2. **A1, A5** — the two P0 silent-breakage fixes (rules, submission permissions).
3. **A2, A3, A4, A6, A7, A8, A10, A11** — P1 batch; each with its unit/stub test.
4. **C1, C6, D2** — deployment guard + the opt-in 1.3.2 live job.
5. **A9, A12, A13, B1–B9, C2–C5** — parity/robustness.

## 9. What was NOT verified

* No v1.3.2 instance was run in this session: every 1.3.2 behaviour claim comes from the official
  release notes, not from live probing. Rows A7/A11/A12 in particular need a live check.
* calcard's `JSCalendar → iCalendar` export behaviour for `links`/`ATTACH` and
  `descriptionContentType`/`STYLED-DESCRIPTION` was not exercised (A11, B7).
* Line references are from the current tree and will drift; they identify the function, not a
  permanent anchor.
* The `x:EmailSettings` / `x:CalendarSettings` object shapes for A9/B3 were not read from a live
  server; the proposals assume a `get` probe with `unknownMethod` meaning "absent".

---

## 10. Implementation log (gateway-side, v1.1.0-safe)

Everything below is forward-compatibility hardening: no Stalwart upgrade, no use-case change, and
each change is either version-neutral or a no-op on v1.1.0. Gate after this batch:
`cargo test` 2,391 lib + all integration suites green, `cargo clippy --all-targets -- -D warnings`
clean, `cargo fmt` applied.

| Row | State | What landed | Still open |
|---|---|---|---|
| **A1** | done | Script selection is name-scoped: `SieveScriptRef` carries `name`, `is_server_managed()` detects the backend-owned `managed` script, `rule_script()` never picks a server-managed script, and MAPI reports `RulesManagedByServer` instead of a blanket `DiskError`. | Translating MAPI rules to `x:MailRule` (B2) — the long-term fix; not needed while v1.1.0 is the backend. |
| **A2** | done | `using` is built from the cached session's advertised capabilities ∩ requested URNs (plus `core`); a required-but-missing capability is a typed `CapabilityMissing`, optional ones are logged and skipped. | — |
| **A3** | done | `validate_email_update_patch` rejects the ambiguous pointer forms (`keywords/$x/$y`, `mailboxIds/<id>/x`, map+pointer in one update) before the write; the directive `invalidPatch` maps to a typed client error (EAS 6 / EWS `ErrorInvalidUpdate`) instead of a retry. | — |
| **A4** | done | Control characters (C0/C1, minus TAB/CR/LF) are rejected before the JMAP write: EAS `FolderCreate` → status 10, EWS `CreateFolder`/rename → `ErrorInvalidProperty`; a shared `util` sanitizer also strips them from client-supplied iCalendar/vCard values. The stored (server-trimmed) mailbox name is adopted when returned. | — |
| **A5** | done | `SubmissionAck.rejected` is a typed `JmapSetError`; `forbidden`/`accountReadOnly`/`notFound`/`cannotUnsend` are permanent (no SMTP fallback, EAS 6 / EWS `ErrorAccessDenied`), and a `MessageTooLarge` header-section rejection is classified permanent too. | Documenting the exact role/permission set in `DEPLOY_RUNBOOK.md`. |
| **A6** | partial | Availability method errors are typed: `AvailabilityUnsupported` (`unknownMethod`/`unknownCapability`/`notFound`) and `AvailabilityForbidden` (`forbidden`, never treated as "free"). `Principal/query` failures are logged instead of silently falling back to the account id. | Cross-principal free/busy via `shareFreeBusy` and using it for EAS `ResolveRecipients` (needs a live 1.3.2 probe of the principal/account shape). |
| **A7** | done | Blob downloads send `Range: bytes=start-end`, accept `206` + `Content-Range`, keep the `200` slice path for a server that ignores `Range`, and map `416` to the EAS "out of range" status. | `If-Range` resumption from a cached ETag. |
| **A8** | done | `maxObjectsInSet` is parsed (default 500, floor 1) and every `Email/set` path is bounded by `min(COPY_BATCH, advertised)`: `destroy_emails`, `destroy_emails_checked`, `update_email_checked` chunk and merge their outcomes, and the copy/import batch is bounded by both `maxObjectsInGet` and `maxObjectsInSet`. Creation references never cross a batch boundary. | — |
| **A9** | done (gateway side) | The rendered Sieve script is capped at `MAX_SIEVE_SCRIPT_BYTES` (64 KiB) and trimmed to its `require` block when it does not fit. A raw message's header section is checked against `MAX_EMAIL_HEADER_BYTES` (1 MiB) before upload; oversize is a permanent, typed `HeaderSectionTooLarge` (EAS 6 / EWS `ErrorInvalidMessage`, no SMTP fallback). | Reading the live `x:EmailSettings` `maxHeaderSize` and applying it to structured `Email/set` custom headers. |
| **A10** | done | A cancelled occurrence is rendered as an override with `STATUS:CANCELLED` **and** its own `DTSTART`/`DTEND`/participants (it used to be dropped entirely, resurrection on the next read); an instance already excluded by `EXDATE` is not duplicated. Override `RECURRENCE-ID` is emitted in the event's own `TZID`, matching the series zone. | A live round-trip test against 1.3.2 for a UTC series with a zone-qualified override. |
| **A11** | partial | Verified that calcard maps `ATTACH` ↔ JSCalendar `links` (`rel=enclosure`) both ways, so an ATTACH the client sends survives the gateway's JSCalendar round-trip (unit-tested). `links` is no longer nulled on update, so a gateway-rendered write cannot destroy attachments Stalwart stored as blob links. | Rendering blob-only `links` as `ATTACH` for EAS/EWS (needs a `downloadUrl` base + account id at conversion time) and uploading gateway-side attachments as blobs. |
| **A12** | done | `RDATE` is parsed (`TZID` and `VALUE=DATE`), stored on `CalendarItem.rdates`, re-emitted by `render_ics`, accepted as an existing occurrence by the RSVP instance check, and included in the EWS reminder recurrence walk. | Free/busy expansion (the JMAP path uses the backend's own expansion). |
| **A13** | done | The EWS `AcceptItem`/`DeclineItem`/`TentativelyAcceptItem` note is carried into the iTIP REPLY as `COMMENT` (RFC 5545 §3.1 escaping); blank notes add nothing. Attending copies still pin `SCHEDULE-AGENT=CLIENT`, so the REPLY is applied exactly once. | A live assertion that the organizer event converges on 1.3.2. |

Notes gathered while implementing:

* calcard **does** handle `links`: `rel=enclosure` → `ATTACH` (and back). A `blobId`-only link has no
  `href` and therefore no ICS expression — which is why `links` must not be cleared on update.
* The `rrule` crate's `RRuleSet` accepts `RDATE`, so both the reminder walk and the RSVP instance
  check reuse the same expansion inputs as `EXDATE`.
* `clippy::assertions_on_constants` rejects a constant-only `assert!` in tests; assert a relationship
  instead.
