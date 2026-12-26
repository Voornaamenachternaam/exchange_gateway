# Proposed changes to `exchange_gateway` from Stalwart Mailserver v1.3.2

**Status:** proposal / analysis record. Nothing here changes the deployed
behaviour by itself.

**Purpose:** catalogue concrete, in-scope improvements to `exchange_gateway`
that can be obtained by *copying, porting, mimicking or adapting* Exchange
functionality now present in Stalwart Mailserver **v1.3.2**. Everything is
checked against the two hard constraints below.

---

## 0. At-a-glance summary

### Key discovery (v1.3.2 vs v1.1.0)

Stalwart Mailserver **v1.3.2** ships two crates that **do not exist in
v1.1.0/v1.1.1** (they were introduced in **v1.2.0**):

- `crates/exchange-proto` (~87k LOC) — standalone wire codecs (WBXML, EWS
  schema/types, MAPI props/ROP, NSPI, OAB, ICS/FX, RTF, TNEF, iCal/vCard/MIME,
  ids, Autodiscover). **No backend coupling** → portable.
- `crates/exchange` (~117k LOC) — business logic bound to Stalwart internals
  (`common`/`store`/`email`/`groupware`/`registry`) → **mimic only, don't copy**.

Two constraints shape everything: **(a)** the backend must stay Stalwart
v1.1.0, so behaviour needing a v1.2.0+ backend (registry-stored working hours,
JMAP `Mdn`, managed Sieve sender lists, group mailboxes) can only be
re-implemented gateway-side; **(b)** Stalwart is **AGPL-3.0-only** and the
gateway declares **no licence**, so literal "copy" requires a licensing
decision — the safe default is to mimic from the in-tree `exchange_protocols/`
`[MS-*]` specs.

### Proposed changes (condensed)

| # | Area | Stalwart v1.3.2 source | Gateway today | Action | Pri |
|---|---|---|---|---|---|
| A1 | Strict codec lints (`indexing_slicing` / `arithmetic_side_effects` / `cast_possible_truncation`) | codec modules in `exchange-proto` | only crate-wide never-crash lints | Mimic | **P0** |
| A4 | HTML allow-list sanitiser + reconstruction budget (`ammonia`) | `ews/html.rs`, `ews/html/budget.rs` | **none** (security gap) | Port | **P0** |
| A2 | Bounded WBXML (`WbxmlLimits` / `Segments` / `NulPolicy`) | `eas/wbxml/*` | `src/wbxml.rs` | Port/Mimic | **P0** |
| A3 | Bounded KQL (`MAX_KQL_DEPTH=8`, `MAX_KQL_TERMS=16`) | `eas/kql.rs` | `src/eas.rs` (depth 32, no term cap) | Port | P1 |
| B2 | **RDATE** recurring events | `convert/ical/{occurrences,series,to_message}.rs` | **absent** (uses `rrule` only) | Mimic/Adapt | **P0** |
| E2 | Calendar/task HTML bodies as `STYLED-DESCRIPTION` | `convert/ical/to_message.rs` | **absent** (flattened) | Port | P1 |
| E3 | Files on calendar items/tasks over EWS/MAPI | `convert/ical/attach.rs` | EAS only | Extend/Port | P1 |
| E4 | Meeting-notes/series/propose-new-time delivery to organiser | `ews/calendar/*`, `eas/meeting_response.rs` | partial (`src/meeting/*`) | Verify/Mimic | P1 |
| E5 | Mailbox-owned **working hours** | `exchange/src/work_hours.rs` | fixed 08:00–17:00 block | Mimic (+gateway store) | P1 |
| E9 | Accent/case-insensitive `ResolveNames` over all address books | `ews/directory.rs` | `to_lowercase().contains` | Mimic | P1 |
| F5 | **Read receipts / MDN** | `receipt.rs`, `convert/mime/mdn.rs` | **absent** | Port + Mimic | P1 |
| I1 | Persisted **blocked/safe sender lists** (MarkAsJunk) | `junk.rs`, `junk_rule.rs` | documented not persisted | Mimic (+gateway store) | P1 |
| D1 | MAPI canonical/named-prop seed tables | `mapi/prop/*` | `src/mapi/data.rs`, `namedprops.rs` | Port | P1 |
| D2 | ICS/FX decoder/encoder | `ics/fx/*` | `src/mapi/fxics.rs` | Port | P1 |
| D4/D8 | MAPI message state + hierarchy notifications | `emsmdb/message/*`, `emsmdb/notify/*` | thinner | Verify/Mimic | P1 |
| C1 | EWS response-code/enum/field-URI tables | `ews/schema/*` | hand-written strings | Port | P2 |
| E7 | Contact extended fields (IM, phonetic, gender, office) | `convert/vcard/*` | partial | Extend | P2 |
| E8 | Contact photo as `IsContactPhoto` attachment | `convert/vcard/photo.rs` | only Get/SetUserPhoto | Port | P2 |
| D6/D7/F1/F2/G1 | NSPI / OAB-LZX / RTF / TNEF / Autodiscover-v2 parity | respective crates | present, verify | Verify/Port | P2 |

All verified gaps, file/line references, the full table (three grouped tables +
out-of-scope + sequencing + verification plan + provenance) are in §4–§6; the
detailed row IDs, exclusions and the already-aligned set follow below.

### Notable nuances captured

- **Already aligned (verify only), not re-invented:** Exchange2016 reporting,
  tz-less datetimes via `TimeZoneContext`, EAS Ping supersede, "Junk Email"
  name, empty-Recurrence→single, NSPI `?MailboxId=`, NativeBody/RtfInSync,
  EffectiveRights, KQL search, multipart WBXML.
- **`calcard`**: the gateway already pins the published `0.3.14` (crates.io
  max); Stalwart's in-tree calcard is an **unpublished** 1.3.2, so RDATE /
  occurrence fixes are *not* reachable by a simple bump — they must be
  ported/mimicked.
- **Excluded on purpose** (to respect "may not change the use-case"): group
  mailboxes/shared folders, Apple clients, Outlook-for-Mac schedule send, New
  Outlook, EAS < 16.1, and backend-only sharing features.

Recommended order: safety (A1→A2→A4→A3) → calendar (B2/E2/E4) → Classic
Outlook depth (D1/D2/D4/D8) → email/contacts completeness (F5/I1/E9/E3/E7/E8) →
parity polish.

---

## 1. Hard constraints (read first)

| Constraint | Meaning for this document |
| --- | --- |
| **Use-case is fixed** | Only **Classic Outlook for Windows (2408, 16.0.17932.21056, 64-bit)** over POX Autodiscover + MAPI/HTTP + EWS + NSPI/OAB, and **Outlook Android 5.2645.1** over mobile Autodiscover + **EAS 16.1**, for *minimal email + calendar*. Proposals that only help Outlook for Mac, Apple Mail/Calendar/Contacts/Notes, New Outlook for Windows, generic IMAP, or EAS < 16.1 are excluded (§7). |
| **Backend stays Stalwart v1.1.0** | The gateway keeps translating to **Stalwart v1.1.0** over JMAP-first, with CalDAV/CardDAV fallback. Any Stalwart v1.3.2 behaviour that depends on a **v1.2.0+ backend capability** cannot be copied; it must be re-implemented gateway-side or dropped. |

> The v1.3.2 `exchange` and `exchange-proto` crates did **not exist** in v1.1.0
> or v1.1.1 — they were introduced in **v1.2.0 (2026-11-23)** and matured
> through **v1.3.2 (2026-12-21)**. The gateway is an independent Rust
> re-implementation of the same protocol surface; this document is the plan
> for pulling it closer to the mature reference **without** moving the server.

---

## 2. What is reusable, and how (the "copy vs mimic" rule)

Stalwart splits Exchange support into two crates with very different portability:

| Crate (v1.3.2) | LOC | Backend coupling | Reuse verdict |
| --- | ---: | --- | --- |
| `crates/exchange-proto` | ~87 k | **None** — pure wire codecs (WBXML, EWS XML schema/types, MAPI property/ROP codecs, NSPI, OAB, ICS/FX, RTF, TNEF, iCalendar/vCard/MIME conversion, ids, Autodiscover). Dependencies are ordinary crates (`quick-xml`, `calcard`, `mail-parser`, `ammonia`, …). | **Port / adapt directly** — the sweet spot. |
| `crates/exchange` | ~117 k | **Heavy** — 187 `use common::`, 113 `use store::`, 75 `use email::`, 63 `use groupware::`, 25 `use registry::`. Business logic bound to Stalwart's internal store/JMAP model. | **Mimic semantics only** — re-implement against JMAP/CalDAV v1.1.0; do not lift code. |

`exchange-proto` also carries the strongest safety posture in either codebase:
the byte codecs (`eas/wbxml`, `convert/rtf`, `convert/tnef`, `ics`, `mapi`,
`common`, `ids`) start with

```rust
#![deny(clippy::indexing_slicing, clippy::arithmetic_side_effects, clippy::cast_possible_truncation)]
```

which is *stricter* than the gateway's current never-crash lint gate (that gate
covers `unwrap`/`expect`/`panic`/`unreachable`/`todo`/`unimplemented` but not
indexing, arithmetic or casts).

### 2.1 Licence boundary (a real blocker for literal "copy")

Stalwart is **AGPL-3.0-only** (dual-licensed with the Stalwart Enterprise
License). The `exchange-proto` crate is explicitly `license = "AGPL-3.0-only"`.
`exchange_gateway` currently declares **no licence** (`Cargo.toml` has no
`license` field and there is no `LICENSE` file).

Consequences for the *Action* column in §4–§6:

* **`Port`** (lift code/tables) is only acceptable if the project adopts
  `AGPL-3.0-only` (a distribution decision the maintainer must make). Until
  then, treat `Port` entries as *"re-derive from the in-tree MS specs"*.
* **`Mimic` / `Adapt` / `Extend` / `Verify`** are always acceptable: the
  gateway already ships the authoritative specifications under
  `exchange_protocols/` (the `[MS-*]` PDFs as `.txt`), so behaviour can be
  re-derived clean-room from those documents.
* The one library both projects already share, **`calcard`**, is Stalwart's own
  iCalendar/vCard/JSCalendar crate and is the cleanest way to inherit
  conversion fixes without copying app code — but note the *published* crate is
  `0.3.14` (what the gateway pins) while v1.3.2's in-tree `calcard` is an
  internal, **unpublished** `1.3.2` (§5, row G0).

### 2.2 Backend-capability boundary (a real blocker for some rows)

These v1.3.2 behaviours need a backend the gateway does not have on v1.1.0, so
they are **gateway-side re-implementations at most**, never copies:

* Working hours stored in Stalwart's registry and shared with JMAP/CalDAV
  (`groupware::calendar::working_hours`, `registry::schema::WorkingHours`).
* JMAP `Mdn` object / SMTP MDN queue (`jmap_proto::object::mdn`,
  `smtp::reporting::mdn`).
* Managed Sieve sender lists (`email::sieve::rules::SenderList`).
* Group-mailbox / shared-folder data model.

---

## 3. Action legend

| Tag | Meaning |
| --- | --- |
| **Port** | Lift a data table / codec / algorithm into the gateway and adapt types. No backend dependency. *(AGPL caveat §2.1.)* |
| **Mimic** | Re-implement the behaviour from the `[MS-*]` spec (already in `exchange_protocols/`); no verbatim code. |
| **Adapt** | Get the behaviour by using a library the gateway already depends on (`calcard`, `quick-xml`, `mail-parser`); any new library (e.g. `ammonia` for A4) is introduced under that row's audit per `docs/AGENTS.md`. |
| **Extend** | Add a feature the gateway lacks, modelled on Stalwart's design. |
| **Verify** | Confirm parity with a conformance test; change only if divergent. |
| **Skip** | Out of scope for this use-case (§7). |

Priority: **P0** = correctness/security affecting the target clients today;
**P1** = meaningful target-client improvement; **P2** = polish/parity.
Effort: **S** ≤ 1 day, **M** ≈ days, **L** ≈ weeks.

---

## 4. Ported / mimicked protocol codecs (from `exchange-proto`)

| # | Area | Stalwart v1.3.2 source | Gateway today | Action | Constraint / rationale | Pri | Effort |
| --- | --- | --- | --- | --- | --- | --- | --- |
| A1 | Strict codec lints | `#![deny(indexing_slicing, arithmetic_side_effects, cast_possible_truncation)]` on `eas/wbxml`, `convert/rtf`, `convert/tnef`, `ics`, `mapi`, `common`, `ids` | Crate-wide never-crash lints only; no indexing/arithmetic/cast lints (`Cargo.toml` `[lints]`) | **Mimic** (add the lints per codec module) | Directly serves the repo's "untrusted input / never crash" policy; no protocol or backend dependency. Gate: the codec modules must reach 0 under these lints with no `#[allow]`. | **P0** | S |
| A2 | WBXML bounded streaming decode | `eas/wbxml/{decoder,encoder,segments,dom}.rs` with `WbxmlLimits`, `Segments`, `NulPolicy` | `src/wbxml.rs` (single-file table codec) | **Port/Mimic** the `WbxmlLimits` + `Segments` + `NulPolicy` ideas | Bounds malformed WBXML (attacker-authored); no backend dependency. | **P0** | M |
| A3 | Bounded KQL/AQS parser | `eas/kql.rs` — `MAX_KQL_DEPTH = 8`, `MAX_KQL_TERMS = 16`, typed `KqlNode` | `src/eas.rs` `kql_condition_depth` (depth 32, **no term cap**) + `src/ews_search.rs` | **Port** the term/depth caps and typed AST | Android `Search`/`Find` is in scope; caps query cost. | **P1** | S |
| A4 | HTML sanitisation + budget | `ews/html.rs` + `ews/html/budget.rs` (ammonia allow-list + `MAX_RECONSTRUCTION_COST` + text fallback) | **None** (no HTML allow-list sanitiser in `src/`; `ammonia` is not a dependency) | **Port** ("`ammonia`" is a fit maintained crate) | Security: external invitations/mail bodies are attacker-authored and currently pass through un-filtered (`docs/AGENTS.md` → "Untrusted input & resource bounds"). | **P0** | M |
| B1 | Full WBXML token tables | `eas/tokens/table.rs` (696 lines, spec-table-driven) | inline token table in `src/wbxml.rs` | **Verify/Port** with a spec-table conformance diff | Enables the "WBXML full-table diff" conformance test the repo already prizes. | P2 | S |
| C1 | EWS response-code / enum / field-URI tables | `ews/schema/{response_code,enums,field_uri,version,prop_type}.rs` (generated `name_enum!`) | `src/xml_fields.rs` (357) + hand-written strings in `src/ews.rs` | **Port** the tables | Gives correct, complete error codes and enum tokens; no backend dependency. | P2 | M |
| D1 | MAPI property codec + canonical/seed tables | `mapi/prop/{tag,value,canonical,owned,row,name,codec,tagged,seed,seed_table}.rs` (the `seed_table.rs` includes named props such as `urn:schemas:calendar:rdate`) | `src/mapi/data.rs` (711), `src/mapi/namedprops.rs` (311), `src/mapi/converters.rs` (1151) | **Port** the canonical-property + named-prop seed tables | Fixes named-property/named-prop gaps in Classic Outlook; no backend dependency. | **P1** | M–L |
| D2 | ICS/FX decoder + encoder | `ics/fx/{decoder,encoder,marker,copy}.rs` (~3.8 k) + `exchange/src/mapi/emsmdb/ics/*` | `src/mapi/fxics.rs` (511) + `src/mapi/fxics_apply.rs` (1179) | **Port** decoder/encoder; mimic the upload/plan split | Robustness of Classic Outlook cached-mode bulk sync, incl. large (>32 KiB) props; no backend dependency. | **P1** | L |
| D6 | NSPI minid/stat/table | `mapi/nspi/{abk,arrays,minid,stat,tags,verbs}.rs` | `src/mapi/nspi.rs` (1857) | **Verify** against tables; port `stat/minid` gaps | GAL browse in Classic Outlook. | P2 | M |
| D7 | OAB LZX + manifest | `oab/{lzx,manifest,writer,path}.rs` + `exchange/src/oab/*` | `src/oab.rs` (1138) | **Verify** LZX streaming parity; port gaps | OAB download in Classic Outlook. | P2 | S |
| F1 | RTF LZFu + RTF-to-HTML/text | `convert/rtf/{lzfu,html,text,encode}.rs` | `src/mapi/rtf.rs` (708) + `compressed-rtf` crate | **Port** `lzfu`/`html` to retire the `compressed-rtf` dependency path | `docs/AGENTS.md` already records the `compressed-rtf` unchecked-slice hazard; Stalwart's own codec is bounded. | P2 | M |
| F2 | TNEF | `convert/tnef/{message,props}.rs` | `src/mapi/tnef.rs` (1325) | **Verify/Port** | `winmail.dat` rendering in Classic Outlook. | P2 | M |
| G1 | Autodiscover v2 (JSON) + mobile-sync + headers | `autodiscover/{v2,mobilesync,headers,settings}.rs`, `exchange/src/autodiscover/*` | `src/autodiscover.rs` (928) | **Verify**; **Extend** mobile-sync/v2 if divergent | Both target clients use Autodiscover; no backend dependency. | P2 | S |

---

## 5. Calendar / contacts / meeting conversion (in scope for "email + calendar")

| # | Area | Stalwart v1.3.2 source | Gateway today | Action | Constraint / rationale | Pri | Effort |
| --- | --- | --- | --- | --- | --- | --- | --- |
| G0 | `calcard` conversion fixes (occurrences, series, vCard) | in-tree `crates/calcard` (v **1.3.2**, *unpublished*); `exchange-proto/src/convert/ical/{occurrences,series,signal}.rs` build on it | Gateway pins published `calcard = 0.3.14` and uses it in `calendar.rs`/`jscalendar.rs` | **Adapt** (track `calcard`; port occurrence logic on top of `0.3.14`) | `calcard` is Stalwart's own crate — upgrading *the library* is separate from "don't upgrade the mailserver", but the 1.3.2 fixes are not published yet, so RDATE handling must be re-derived until a release lands. | **P1** | M |
| B2 | **RDATE** recurring events | `convert/ical/occurrences.rs` (reads `ICalendarProperty::Rdate`), `series.rs`, `to_message.rs` (`has_rdate`) | **Absent** — `src/calendar.rs` uses the `rrule` crate; `grep RDATE` finds nothing | **Mimic/Adapt** (calcard property access + occurrence enumeration) | In scope: iOS/Android + Outlook must show every occurrence and edit them on the same event. No backend dependency. | **P0** | M |
| E2 | HTML bodies for calendar/task as `STYLED-DESCRIPTION` + derived plain text | `convert/ical/to_message.rs` + `convert/ical/task/*` + `ews/html.rs` | **Absent** — `grep STYLED-DESCRIPTION` finds nothing; bodies are flattened | **Port** (`calcard` STYLED-DESCRIPTION + sanitized HTML) | In scope: Outlook task/event HTML descriptions; pairs with A4 sanitisation. | **P1** | M |
| E3 | Files on calendar items and tasks (iCalendar `ATTACH`) over **EWS/MAPI** (EAS already partial) | `convert/ical/attach.rs` (`MAX_EVENT_FILES`, `EventAttachment`), `ews/calendar/*`, `mapi/emsmdb/message/event_files.rs` | EAS only: `src/calendar.rs` `attachment_adds/deletes`, `src/attachment.rs`; no EWS/MAPI event-file path | **Extend/Port** the `ATTACH` codec onto EWS/MAPI | In scope ("minimal email + calendar" still includes meeting attachments). No backend dependency. | **P1** | L |
| E4 | Meeting notes on RSVP reach organiser; recurring-meeting series fields; **propose-new-time** delivered to organiser Inbox | `exchange/src/ews/calendar/{invitation,write}.rs`, `exchange/src/eas/meeting_response.rs` | `src/meeting/*` (rsvp/attendee/scheduling/state); propose-new-time parsed (`src/eas.rs:3281`, `src/meeting/rsvp.rs:379`) | **Verify** end-to-end; **Mimic** delivery semantics if gaps | In scope: Outlook Android 16.1 propose-new-time; Outlook meeting replies. Backend-neutral. | **P1** | M |
| E5 | **Working hours** mailbox-owned | `exchange/src/work_hours.rs`, `convert/work_hours.rs` | **Fixed** block Mon–Fri 08:00–17:00 UTC (`src/ews.rs:14384-14610`), documented residual (ROADMAP item 19) | **Mimic** the period/TZ algorithm + **gateway-side per-user store** | In scope (free/busy, `SuggestionsViewOptions`). The *shared-with-JMAP/CalDAV* half needs a v1.2.0+ backend (§2.2) — implement storage in `src/storage.rs`, not the backend. | P1 | M |
| E6 | Availability **suggestions** quality | `exchange/src/ews/availability/suggest.rs` | `src/ews.rs:1988` builds `SuggestionDayResult`; real free/busy via `fetch_freebusy_jmap_eas` (`src/eas.rs:5656`) | **Verify/Mimic** suggestion ranking/confidence | In scope: meeting-scheduling assistant. | P2 | S |
| E7 | Contact extended fields (extra IM/web, phonetic names, nickname, companies, gender, office, identifiers) | `convert/vcard/{eas,props,patch,related,distlist}.rs` | `src/contacts.rs`/`src/vcard.rs` cover nickname/spouse/birthday/notes/picture/FileAs; extended set partial | **Extend** via `calcard` vCard props | In scope: contacts shown in Outlook; no backend dependency. | P2 | M |
| E8 | Contact **photo** as `IsContactPhoto` attachment | `convert/vcard/photo.rs`, `exchange/src/ews/contact/photo.rs` | `GetUserPhoto`/`SetUserPhoto` only (`src/ews.rs`); **no** `IsContactPhoto` | **Port** | Classic Outlook shows contact photos as item attachments; EAS contact photos already exist. No backend dependency. | P2 | M |
| E9 | Accent- and case-insensitive `ResolveNames` over **all** address books | `exchange/src/ews/directory.rs`, `eas/resolve_recipients.rs` | `src/directory.rs:420-422` uses plain `to_lowercase().contains(...)` | **Mimic** (fold + strip diacritics via `unicode-normalization`, already a dependency) | In scope: GAL autocomplete/`ResolveNames` for both clients. | **P1** | S |

---

## 6. Settings / junk / receipts / MAPI state (mimicked from `exchange`)

| # | Area | Stalwart v1.3.2 source | Gateway today | Action | Constraint / rationale | Pri | Effort |
| --- | --- | --- | --- | --- | --- | --- | --- |
| F5 | **Read receipts / MDN** (displayed, deleted) | `exchange/src/receipt.rs`, `convert/mime/mdn.rs` | **Absent** — no MDN/`disposition-notification` generation (`grep` finds none) | **Port** the MIME MDN builder + **Mimic** the consent rules | In scope: both clients can request/send read receipts. The JMAP `Mdn` object + SMTP MDN queue are v1.2.0+ (§2.2), so build/send via the gateway's existing SMTP/JMAP submission path. | P1 | M |
| I1 | **Blocked/safe sender lists** from `MarkAsJunk` | `exchange/src/junk.rs`, `convert/mapi/junk_rule.rs` (`JunkLists`, `SenderDelta`) | `handle_mark_as_junk` (`src/ews.rs:13255`) moves to Junk but **documented: blocked-sender list not persisted** | **Mimic** → gateway-side store + apply via JMAP filter / Sieve if v1.1.0 supports it | In scope: Outlook "block sender", Android "report junk". Managed Sieve sender lists are v1.2.0+ (§2.2); storage must be gateway-owned (`src/storage.rs`). Capability-check at startup. | **P1** | M–L |
| I2 | Rules engine parity (Cc condition, template reply, junk lists, auto-reply suppression) | `exchange/src/rules/{mod,map,reply,sidecar}.rs`, `mapi/rule*.rs` | `src/mapi/rules.rs` (MS-OXORULE) | **Verify/Mimic** divergent conditions | In scope: Outlook rules. Blade/MTA-script coupling is backend-specific. | P2 | M |
| I3 | OOF / automatic replies parity | `exchange/src/vacation/{,window}.rs`, `convert/mime/auto_response.rs` | `src/oof.rs` | **Verify** | In scope; gateway already implements OOF + MailTips OOF lookup. | P2 | S |
| D4 | MAPI read/flag state on move/copy; interleaved recipient order; `NativeBody`/`RtfInSync`; draft body replacement | `exchange/src/mapi/emsmdb/message/{load,save,write,recipient_order}.rs` | `src/mapi/store.rs` (`NativeBody`/`RtfInSync` present), `src/mapi/rops.rs`, `src/mapi/handler.rs` | **Verify/Mimic** edge cases | In scope: Classic Outlook cached-mode consistency. Backend-neutral. | P1 | M |
| D8 | MAPI hierarchy/row notifications (top-level create/rename/delete, parent hierarchy revision) | `exchange/src/mapi/emsmdb/notify/{events,rows}.rs` | `src/notifications.rs` (EWS pull/streaming); MAPI notify path thinner | **Mimic** | In scope: Classic Outlook in cached mode reflects folder changes without restart. | P1 | M–L |
| C2 | Unknown EWS operation → `ErrorInvalidOperation` (not a SOAP fault); leave out unknown requested fields/mail tips | `exchange/src/ews/service.rs` | `src/ews.rs` has many `ErrorInvalidOperation` sites; needs a global fallback check | **Verify/Mimic** the catch-all | Improves forward-compat for both clients; backend-neutral. | P2 | S |
| C5 | Blank display name → bare address; `InternetMessageHeaders` RFC 2047 decode; `EffectiveRights` | `exchange/src/ews/item/{recipients,render}.rs`, `ews/contact/*` | `EffectiveRights` present; `InternetMessageHeaders` in `src/email.rs:709` (verify decoding); blank-name handling unverified | **Verify/Mimic** | Correctness of rendered items; backend-neutral. | P2 | S |
| K1 | EAS device list / remote wipe JSON API | `exchange/src/eas/{devices,device}.rs` | Only WBXML `Provision:RemoteWipe` token names exist (`src/wbxml.rs`); **no** device-list or remote-wipe action endpoint | **Skip** (optional) | Not required for "minimal email + calendar" on Outlook Android; device-admin/wipe is an operator policy feature outside this use-case. Keep only if IT asks for it. | — | — |
| C3 | WSDL + merged schema file serving | `exchange/src/ews/service.rs` | Serves `TimeZoneDefinitions` (`src/ews.rs:11868`); **no** real `Services.wsdl` schema set | **Skip** (low) | Only DavMail / Outlook-for-Mac consume WSDL; target clients do not. | — | — |
| C7 | EWS scheduled send | `exchange/src/ews/item/send.rs` | not modelled | **Skip** | Outlook-for-Mac "Schedule Send"; target clients use different paths. | — | — |

---

## 7. Explicitly excluded (would change the use-case or need a newer backend)

These rows are recorded so the boundary is auditable. They are **not**
recommended for this deployment.

| Excluded item (v1.3.2) | Why excluded |
| --- | --- |
| Group mailboxes / shared folders over EWS/EAS (`exchange/src/folders/shared.rs`, `ews/folder/shared.rs`, `groupware_move.rs`) | Personal-mailbox use-case; needs a backend group model not present on v1.1.0. |
| Apple clients: Apple Notes over EWS, Apple Mail folder list (`PR_ENTRYID`/`PR_ATTR_HIDDEN`), Apple Contacts photo, WSDL for DavMail | Clients outside the fixed support matrix. |
| Outlook for Mac behaviours (Schedule Send, CU23 reporting for Mac) | Mac is out of scope; the gateway already reports `Exchange2016` / `15.2.2562.45` (`src/version.rs`), which is sufficient and unchanged. |
| New Outlook for Windows | Explicitly unsupported for on-prem Exchange (README). |
| Working hours *shared with JMAP/CalDAV/web-admin* | Requires v1.2.0+ registry/groupware (`§2.2`); only gateway-side storage is portable (see E5). |
| JMAP `Mdn` object / SMTP MDN queue, managed Sieve `SenderList` | Backend objects added after v1.1.0; only gateway-side re-implementation is possible (see F5, I1). |
| EAS versions below 16.1, older Outlook, Mac, generic IMAP/POP | Outside the deployment contract. |

---

## 8. Items already aligned — verify only (do **not** re-implement)

These were checked during this analysis and already exist in the gateway; keep
them as regression tests rather than treating them as gaps:

| Behaviour | Gateway location |
| --- | --- |
| `Exchange2016` / `15.2.2562.45` version reporting | `src/version.rs` |
| Timezone-less item datetimes resolved via item TZ → `TimeZoneContext` → UTC | `src/calendar.rs:512-688` |
| EAS Ping supersede (new Ping ends same-device older Ping) | `src/eas.rs:85-148` |
| `Junk Email` EAS display name (legacy type 1) | `src/eas.rs:6626`, `src/eas_folders.rs:236` |
| Empty `Recurrence` → single event | `src/calendar.rs:327` |
| NSPI `?MailboxId=` `MailboxUrl`/`AddressBookUrl`, matching Autodiscover | `src/mapi/nspi.rs:1840`, `src/autodiscover.rs:803` |
| `PidTagNativeBody` / `PidTagRtfInSync` | `src/mapi/store.rs:75-682` |
| EWS `EffectiveRights` | `src/ews.rs`, `src/ews_folders.rs` |
| EAS Find/Search reads KQL | `src/eas.rs:6972`, `src/ews_search.rs` |
| Multipart WBXML `ItemOperations` | `src/eas.rs:4150` |

---

## 9. Recommended sequencing

1. **Safety first (P0, no backend risk):** A1 (codec lints) → A2 (WBXML
   limits) → A4 (HTML sanitiser) → A3 (KQL caps). These serve the repo's
   "never crash / untrusted input" precedence and need no protocol decision.
2. **Calendar correctness (P0–P1):** B2 (RDATE) and G0 (calcard tracking),
   then E2 (calendar/task HTML) and E4 (meeting note/series/propose delivery).
3. **Classic Outlook depth (P1):** D1 (MAPI property tables), D2 (ICS/FX),
   D4 (message state), D8 (hierarchy notifications).
4. **Email/contacts completeness (P1–P2):** F5 (read receipts), I1 (junk
   lists), E9 (accent-insensitive resolve), E3 (event files), E7/E8.
5. **Parity polish (P2):** C1, C2, C5, B1, D6, D7, F1, F2, G1, E6.

## 10. Verification plan (per `docs/AGENTS.md`)

* Every ported guard/bound gets a boundary test at the limit and one past
  (typed error / `None` / documented truncation), asserting the observable,
  not just absence of a crash.
* Runner/loop bound tests must fail if the bound is removed (state the mutation
  they catch).
* Add a one-row-per-behaviour **conformance** test pairing each `Verify` item
  with a `[MS-*]` section reference from `exchange_protocols/`, mirroring the
  existing WBXML full-table diff precedent.
* Keep the never-crash gate green, and (if A1 lands) extend it with
  `-D clippy::indexing_slicing -D clippy::arithmetic_side_effects
  -D clippy::cast_possible_truncation` on the codec modules.

## 11. Provenance

* Analysed Stalwart tag **v1.3.2** (shallow clone) — `crates/exchange` and
  `crates/exchange-proto`; v1.1.0/v1.1.1 confirmed to lack both crates (the
  `exchange` crate first appears in **v1.2.0**).
* Feature deltas cross-checked against Stalwart `CHANGELOG.md` sections
  v1.2.0–v1.3.2 (Exchange Added/Changed/Fixed).
* Gateway state verified by `grep`/source reads at `HEAD = e2c2f3e` against the
  listed `src/…` files.
* Stalwart is **AGPL-3.0-only**; `exchange_gateway` declares no licence — see
  §2.1 before any `Port` row.
