# Pull Request — Required Compliance Record

## 0. MERGE BLOCKERS — all must be ticked

Opened as a **draft**: CI is green on the head commit, but §15 (reviewer
verification) is the reviewer's job and I have not marked the PR ready. All
other rows are ticked with pasted evidence.

- [x] §1–§16 are filled with real content (no blanks, no unjustified N/A).
- [x] §4 has one row per requirement bullet.
- [x] §6 has one numeric row per changed transform / hot path.
- [x] §6A has one row per shared cache/registry/background task (justified NOT APPLICABLE).
- [x] §6B has one row per client flow spanning more than one request (justified NOT APPLICABLE).
- [x] §6C has a baseline-vs-after row for every claimed speedup / allocation reduction.
- [x] §7 codec-lint attestation (A1) is ticked — `src/wbxml.rs` is in the codec set and changed.
- [x] §7 and §10 contain PASTED output, not assertions.
- [x] §11 lists every accepted risk with justification.
- [x] §12 is explicit and non-empty.
- [x] CI is green on the head commit; the run URL is pasted in §10. — CI, Coverage, Performance, Deployment connectivity, SonarCloud, SonarCloud Code Analysis and the A1/A8 protocol+dependency jobs are all **success** on `3afe3a5` (§10). The only red check in the PR's history is the Gemini reviewer crashing on its own stderr for `5da0ef5` (`review / review`, see §16); it did not re-run for this head.
- [x] Every review finding is triaged in §16 and every thread is resolved with a reply. — the automated reviewer produced no findings (it crashed); triaged in §16. No human review yet.
- [ ] §15 reviewer verification is complete before merge. — reviewer's job (this PR is a draft until then).
- [x] §16 has no unresolved review finding. — no findings were posted; the one red check is an infrastructure failure of the reviewer, triaged in §16.

## 1. Identity & scope

| Field | Value |
|---|---|
| Roadmap / issue item(s) | `docs/STALWART_EXCHANGE_REUSE.md` row **A2** — bounded WBXML (`WbxmlLimits` / `Segments` / `NulPolicy`), P0 safety goal |
| ROADMAP.md revision (commit) | `093234dfabae218e1e206b9ba50421749ba55d5b` (unchanged by this PR; delivered work is recorded in `docs/ARCHIVE.md`) |
| Base commit | `adce49e` |
| Head commit | `3afe3a5` |
| Author / agent | OpenHands agent on behalf of @Voornaamenachternaam |
| Date | 2027-01-01 |
| In scope | `src/wbxml.rs`: decode bounds (`WbxmlLimits`, `decode_with`, `WbxmlLimits::for_request_body`), NUL policy (`NulPolicy`, `encode_with`), segmented encode (`Segments`/`Part`/`SHARED_MIN_LEN`, `encode_segments[_with]`), `memchr`-based `STR_I` scan, one reused content buffer; `src/eas.rs`: request decode with body-derived limits (`decode_request_body`), response body that streams those segments with an exact length; tests, bench cases, docs |
| Explicitly OUT of scope | No new limit on the *response* side (the encoder is bounded by the handler-built XML it is given); no change to any tag/code-page table; no change to the `Wbxml::decode`/`Wbxml::encode` signatures; no compression change (public id / charset untouched); no work on the other A-rows in the reuse doc |

## 2. Diff inventory — one row per changed file

| File | +/- | Purpose | Public API? | DB schema? | Config/env? | Wire/protocol? | New dep / E→N→R→C |
|---|---|---|---|---|---|---|---|
| `src/wbxml.rs` | +460/−51, then +43/−18 and +30/−4 in the two follow-up commits | `WbxmlLimits`, `XmlOutput` (checked appends), `NulPolicy`, `EncodeSink`, `Segments`/`Part`, `decode_with`/`encode_with`/`encode_segments[_with]`, `memchr` scan | Yes — additive: `WbxmlLimits`, `NulPolicy`, `Segments`, `Part`, `SHARED_MIN_LEN`, `Wbxml::{decode_with, encode_with, encode_segments, encode_segments_with}`. `decode`/`encode` unchanged | No | No | Encode output is byte-identical for every document whose values are below `SHARED_MIN_LEN`; decode accepts exactly the same bodies (the bounds only refuse hostile ones) | `none` — uses the existing `memchr`, `bytes`, `smallvec`, `base64` deps (no new crate, no version change) |
| `src/eas.rs` | +68/−5, then +30/−5 | `SegmentBody` (`http_body::Body`), `wbxml_body`, `xml_or_wbxml_response` uses `encode_segments`, `decode_request_body` (body-derived limits); stale `MAX_BODY_SIZE` comment fixed (40 MiB → 1 MiB) | No (private) | No | No | Response body is several frames instead of one buffer; the bytes and `Content-Length` are identical | `none` — `http_body` is already a direct dep |
| `src/wbxml/tests.rs` | +396/−1, then +61/−0 | Limit/NUL/segment tests, two-sided output-ceiling proptest, request-limit derivation tests | No | No | No | No | `none` |
| `src/eas/tests.rs` | +113/−1, then +31/−0 | Streamed body equals `encode`, exact size hint, decode round-trip, 9 MiB attachment + tag bomb through `decode_request_body` | No | No | No | No | `none` |
| `benches/hot_paths.rs` | +27/−1, then +20/−0 | `wbxml_segments` group: `encode_large_body`, `encode_segments_large_body`, `encode_segments_small_document`; `wbxml_attachment` group: `encode_1mib_base64_body` (the byte-array hot path the in-place strip is measured on) | No | No | No | No | `none` |
| `docs/STALWART_EXCHANGE_REUSE.md` | +2/−2 | A2 row marked **implemented** with what landed | No | No | No | No | `none` |
| `docs/AGENTS.md` | +31/−0, then +9/−1 | Codec rules: bounded decode, output ceiling checked before append, NUL policy, segmentation + exact length hint, body-derived request limits | No | No | No | No | `none` |
| `docs/ARCHIVE.md` | +11/−0, then +1/−1 | Delivered-work record for the A-row series (A1, A4, A2), including the two review follow-ups | No | No | No | No | `none` |

## 3. Summary

WBXML decode expanded an attacker's body with no bound of its own. The EAS ingress caps a *request* at 1 MiB (`MAX_BODY_SIZE`), but 1 MiB of one-byte tag tokens (`0x45`) expands to roughly 16 MiB of `<Collection>…`, and a `STR_I`/`OPAQUE` value could be as large as the whole body — so "bounded input" was not "bounded output".

Before / after on the decode path (`src/wbxml.rs`):

```diff
-        let mut output =
-            String::with_capacity(XML_DECL.len().saturating_add(bytes.len().saturating_mul(2)));
-        output.push_str(XML_DECL);
+        let mut output = XmlOutput::new(
+            limits.max_output_bytes,
+            XML_DECL.len().saturating_add(bytes.len().saturating_mul(2)),
+        );
+        output.push_str(XML_DECL)?;                  // checked BEFORE the copy
...
+                    if element_count >= limits.max_elements { return Err(...) }
+                    if has_content && xml_stack.len() >= limits.max_depth { return Err(...) }
```

Encode had a second, quieter problem: an element text containing a NUL (quick-xml resolves `&#0;`, and the A4 HTML path can emit `&#x0;`) was written verbatim into a `STR_I` whose value ends at the first NUL, so everything after it silently disappeared on the wire. And a large value (a message body, an attachment) was always copied into the encoder's one inline buffer, then copied again into the response.

`WbxmlLimits` / `Segments` / `NulPolicy` address the three concerns. `Wbxml::decode` and `Wbxml::encode` keep their signatures (`decode` = `decode_with(&WbxmlLimits::DEFAULT, …)`, `encode` = `encode_with(NulPolicy::Strip, …)`), so none of the call sites changed.

Two follow-ups from reviewing this diff, both in the branch:

* **The encoder dropped its content buffer after every element.** `write_pending_content` moved the accumulated text out with `mem::take` and dropped it, so a 192-element response reallocated ~192 times. The buffer is now reused; a value at or above `SHARED_MIN_LEN` moves it into its segment, a byte-array value gives it up so an attachment's base64 text does not stay resident, and the base64 whitespace strip runs in place (`String::retain`) instead of building a second copy of the whole value — 2.4029 ms → 1.9807 ms on a 1 MiB attachment (§6C).
* **The fixed limits would have refused a legitimate `SendMail`.** The 1 MiB ingress cap is not the only ceiling: `eas::handle` admits a MIME-carrying command up to the derived attachment ceiling (25 MiB × 4/3 + 1 MiB by default), and a 9 MiB attachment is one OPAQUE value larger than the 8 MiB per-value default — a body the gateway had just accepted would have been answered "Invalid body". The request path now derives its limits from the body length (`WbxmlLimits::for_request_body`); the element and depth ceilings do not scale, so a tag bomb is still refused (§7).

Two things worth a reviewer's attention:

1. The response body streams segments but must still declare an **exact** length. `axum::body::Body::from_stream` reports no length, and `validation::guard_response_size` only bounds a body whose length it can read (a declared `Content-Length` or `size_hint().exact()`). A naive streaming change would have removed that ceiling. `eas::SegmentBody` therefore yields one frame per segment and reports `SizeHint::with_exact(remaining)`.
2. The output ceiling now holds on the plain-XML passthrough too, which makes "no decoded document is larger than the limit" a property of the decoder rather than of one fixture (the proptest asserts it two-sidedly).

## 4. Requirement → change → test — one row per requirement bullet

| # | Requirement (verbatim bullet) | Change (file::symbol) | Test name(s) | Observable asserted |
|---|---|---|---|---|
| R1 | "Port … proposal item **A2** (`WbxmlLimits` …): bound malformed/attacker-authored WBXML during decode" | `src/wbxml.rs::WbxmlLimits`, `XmlOutput`, `Wbxml::decode_with` | `decode_limits_bound_depth_elements_and_expansion`, `decode_limits_bound_strings_string_table_and_opaque_values`, `decode_output_never_exceeds_the_limit`, `decode_default_limits_stop_a_hostile_expanding_body`, `decode_default_limits_accept_a_maximal_send_mail_request` | A body one element/byte past a cap returns `Err` naming that cap; a body at the cap decodes; the expansion of a hostile body is refused, not returned |
| R2 | "… and avoid copying large values into one inline buffer during encode" (`Segments`) | `src/wbxml.rs::{Segments, Part, SHARED_MIN_LEN}`, `EncodeSink`, `Wbxml::encode_segments_with`, `write_inline_string`, `write_element_content` | `large_values_encode_as_shared_segments`, `segment_split_starts_exactly_at_the_shared_minimum`, `opaque_values_above_the_threshold_are_shared_segments`, `empty_segments_are_well_formed`, `src/eas/tests.rs::wbxml_body_streams_exactly_the_concatenated_segments` | A value ≥ 4096 bytes is `Part::Shared` and the inline ranges total less than the value length; concatenated segments byte-equal `encode`; the streamed body reports the exact length |
| R3 | "… (`NulPolicy`)" | `src/wbxml.rs::NulPolicy`, `Wbxml::encode_with`, `write_inline_string` | `encode_reject_policy_refuses_a_nul`, `encode_strips_nul_from_inline_strings`, `byte_array_values_keep_their_nuls` | `Reject` returns `Err`; `Strip` round-trips `"ab"` for `a&#0;b`; OPAQUE payloads keep every NUL under both policies |
| R4 | "existing public API (`Wbxml::decode` / `Wbxml::encode`) must keep working for all call sites" | `src/wbxml.rs::Wbxml::{decode, encode}` are wrappers | whole suite (2647 tests) + the existing `wbxml` round-trip corpus | `cargo test` passes with no call-site edit; the diff touches no other call site |
| R5 | Repo invariant: a cap on input is not a cap on output; state the worst case and prove the bound | `src/wbxml.rs::XmlOutput::push_str` (check before append), `decode_with` reserve clamp, passthrough check | `decode_output_never_exceeds_the_limit`, `decode_default_limits_stop_a_hostile_expanding_body` | The decoded document is never larger than `max_output_bytes`, whatever the body and whatever the limit |
| R6 | Repo invariant: every `MAX_*`/cap has boundary tests at the limit **and** one past | `WbxmlLimits` fields | `decode_limits_bound_depth_elements_and_expansion`, `decode_limits_bound_strings_string_table_and_opaque_values`, `segment_split_starts_exactly_at_the_shared_minimum` | Both sides of every comparison |
| R8 | Repo invariant: a limit must not refuse input the gateway already accepted (a cap is a policy, not a trap) | `WbxmlLimits::for_request_body`, `eas::decode_request_body` | `request_limits_accept_an_attachment_the_fixed_defaults_refuse`, `request_limits_never_tighten_the_defaults`, `request_body_limits_follow_the_accepted_body_size`, `request_body_limits_still_refuse_a_tag_bomb` | A 9 MiB attachment body decodes through the request path (and is refused by the fixed defaults, which is why the derivation exists); the derived limits never widen the element/depth caps |
| R7 | Response must keep its framing and its size ceiling while streaming | `src/eas.rs::{SegmentBody, wbxml_body}`, `xml_or_wbxml_response` | `large_wbxml_responses_stream_their_shared_segments`, `wbxml_body_streams_exactly_the_concatenated_segments` | `size_hint().exact() == Some(encoded len)`, streamed bytes equal `encode`, decode round-trips |

## 5. Untrusted-input inventory

| Input | Source | Max size assumed | Response-body bound before decode/retain | Bound / parse guard | Failure mode (typed error?) |
|---|---|---|---|---|---|
| EAS request body (WBXML) | Client → `eas::handle` | 1 MiB (`MAX_BODY_SIZE`), or the derived attachment ceiling for `SendMail`/`SmartReply`/`SmartForward`; both refused before decode | n/a (request) | `WbxmlLimits::for_request_body(body.len())` — per-value and output ceilings scale with the accepted body, `max_elements`/`max_depth` do not | `anyhow` error → the existing EAS error path (no partial document) |
| WBXML string table (header length) | Attacker (length is attacker-chosen) | ≤ body (1 MiB) | n/a | `max_string_table_len` 1 MiB + `checked_add` for the end offset | `Err("… string table … exceeds …")` |
| `STR_I` value | Attacker | ≤ body | n/a | `max_string_len` 8 MiB; the `memchr` scan cannot run past the slice | `Err("inline string … exceeds …")` / `Err("Unterminated STR_I string")` |
| `STR_T` value | Attacker | ≤ string table | n/a | `max_string_len` + `get(offset..end)` (never `[i]`) | `Err("STR_T slice outside string table")` |
| `OPAQUE` value | Attacker | ≤ body | n/a | `max_opaque_len` 8 MiB; `checked_add` + `get(pos..end)` | `Err("OPAQUE data exceeds payload")` |
| Tag tokens / `SWITCH_PAGE` / `END` | Attacker | ≤ body | n/a | `max_elements` 100 000, `max_depth` 64 | `Err("… element limit")` / `… depth limit` / `END with no open element` |
| `<`-prefixed plain XML | Attacker | ≤ body | n/a | `max_output_bytes` (new) + `str::from_utf8` | `Err("… output limit")` / UTF-8 error |
| Response XML handed to `Wbxml::encode` | Gateway handlers (backend-derived, attacker-authored content already parsed and escaped by the handler) | Handler budgets against `max_response_bytes` | n/a (we build it) | Encoder is 1:1 or shrinking (base64 → raw); `Segments` avoids a second copy | `Err` → 500 with a trace id, never a partial body |

## 6. Resource & performance analysis — one numeric row per changed transform / hot path

| Path (file::fn) | Max input | Worst-case OUTPUT = f(input) | Expansion factor | Peak allocation | Time complexity | Loop/recursion bound | Pinning test |
|---|---|---|---|---|---|---|---|
| `wbxml::Wbxml::decode_with` | 1 MiB (ingress cap) | `min(2·input + decl, 16 MiB)` — the ceiling is checked before each append, so the buffer cannot exceed it; the token transient is ≤ `max_string_len`/`max_opaque_len` (8 MiB) | ≤ 16× of a 1 MiB body (1 MiB of `0x45` → ~16 MiB) | `min(2·input, 16 MiB)` for the buffer + one token transient (≤ 8 MiB) | O(input) | `while pos < bytes.len()` (every token advances ≥ 1 byte) + `max_elements`/`max_depth` | `decode_output_never_exceeds_the_limit`, `decode_default_limits_stop_a_hostile_expanding_body` |
| `wbxml::XmlOutput::push_str` | any token | refuses before the copy | n/a | none (no temp) | O(1) + memcpy | n/a | same two tests |
| `eas::decode_request_body` → `WbxmlLimits::for_request_body` | the accepted body (≤ 34.3 MiB by default) | per-value ≤ body; output ≤ max(16 MiB, 4/3 · body + 1 MiB) | ≤ 4/3 + envelope for a base64 payload, ≤ 16× for tag tokens (bounded by the unchanged element cap) | none (the limits are three `usize`s) | O(1) | n/a | `request_limits_never_tighten_the_defaults`, `request_body_limits_still_refuse_a_tag_bomb` |
| `wbxml::Wbxml::read_inline_str` | 1 MiB | ≤ input | 1× | none | O(n) `memchr` (was a per-byte loop with a bounds check per byte) | ends at the first NUL or the slice end | whole decode corpus |
| `wbxml::Wbxml::encode_segments_with` | handler-built XML (≤ `max_response_bytes`) | ≤ input + 2 bytes/element + 4-byte header (base64 values shrink to 3/4) | ~1× | inline buffer (≤ output) + one `Bytes` handle per value ≥ 4096 (~32 B) | O(input) | one pass over the token stream; `event_buf`/`pending`/`byte_array_stack` reused | `large_values_encode_as_shared_segments`, `wbxml_body_streams_exactly_the_concatenated_segments` |
| `wbxml::write_inline_string` (Strip path) | one value | `STR_I` + value-without-NULs + `0x00` | ≤ 1× | ≥ 4096-byte values are sliced, never copied | O(value) via `memchr_iter` | one pass over the value | `encode_strips_nul_from_inline_strings` |
| `wbxml::Segments::{len, into_vec, into_bytes}` | parts count | ≤ sum of parts | 1× | **zero** extra when the document is one inline range; otherwise one buffer of the exact total | O(parts) | `for part in &parts` | `empty_segments_are_well_formed`, `wbxml_body_streams_exactly_the_concatenated_segments` |
| `eas::wbxml_body` / `SegmentBody::poll_frame` | parts count | ≤ sum of parts | 1× | one `VecDeque<Bytes>` node per part; the payload is not copied | O(1) per frame | one frame per poll | `large_wbxml_responses_stream_their_shared_segments` |

## 6A. Concurrency, ordering & lifecycle — one row per shared cache / registry / background task

| Component | Writers/readers | Ordering rule (single-flight / generation / timestamp / lock) | Early-exit/panic cleanup | Restart path | Deterministic interleaving test |
|---|---|---|---|---|---|
| `NOT APPLICABLE: no shared cache, registry, background task or lock is added or changed. The diff is a pure codec plus a per-response body type; `SegmentBody` is owned by the response that created it and holds no shared state.` | — | — | — | — | — |

- [x] No older external read can overwrite a newer cached result. — N/A, no cache touched.
- [x] Every await in a credential-holding task is raced against its cancellation token. — N/A, no task touched.
- [x] A task that returns early removes/marks its registry entry so a later acquire restarts it. — N/A.
- [x] A registry insert cannot land after its owner's teardown. — N/A.
- [x] The test forces the interleaving with a barrier/hook/loom model; a stress loop alone is not accepted. — N/A.

## 6B. Multi-request client flows — one row per flow spanning more than one request

| Flow (e.g. manifest→data, discovery→fetch, list→get) | Requests | Snapshot/version pin | Idempotency | Test |
|---|---|---|---|---|
| `NOT APPLICABLE: no flow spans more than one request in this diff. Every EAS command still answers its own request with one WBXML document; the change only alters how that one document's bytes are produced and framed.` | — | — | — | — |

## 6C. Performance claims — baseline vs after (one row per claimed speedup / allocation reduction)

| Path (file::fn) | Bench case (`benches/hot_paths.rs`) | Baseline | After | Δ | Throughput | Allocations / op | Machine + profile | Retained table |
|---|---|---|---|---|---|---|---|---|
| `wbxml::Wbxml::encode_segments_with` (one 16 KiB `STR_I` value) | `wbxml_segments/encode_large_body` vs `wbxml_segments/encode_segments_large_body` | 1.9457 µs (the `encode` path, same run, same document) | 1.8331 µs | −5.8% | 7.86 → 8.34 GiB/s | one 16 KiB copy removed per document (allocation *count* unchanged: `Vec` + `Bytes`); not instrumented with a counting allocator | x86_64 Linux, `bench` profile, 20 samples | this table |
| `wbxml::write_element_content` (byte-array value, 1 MiB base64 body) | `wbxml_attachment/encode_1mib_base64_body` | 2.4029 ms / 312.13 MiB/s (whitespace strip into a second `String`) | 1.9807 ms / 378.67 MiB/s (`String::retain` in place) | −17.6% time (Criterion, measuring the other way round: the old build is +21.96%, p = 0.00) | 312.13 → 378.67 MiB/s | one full-size `String` allocation + copy removed per byte-array value | x86_64 Linux, `bench` profile, 20 samples | this table |
| `wbxml::write_pending_content` (192 content-bearing elements) | `wbxml_codec/encode_64_collections` | 48.095 µs / 44.179 MiB/s (`mem::take` per element, buffer discarded) | 47.154 µs / 45.061 MiB/s (buffer reused) | −2.0% (Criterion: **no change detected**, p = 0.15) | 44.18 → 45.06 MiB/s | ~192 allocations removed per document; not visible in wall time at this size, so it is claimed as an allocation reduction only | same | this table |
| `wbxml::Wbxml::encode_segments_with` (small control response, no shared value) | `wbxml_segments/encode_segments_small_document` | n/a — no baseline case for a small document on the `encode` path | 491 ns | — | 31.1 GiB/s | same as `encode` (one inline buffer, no `Bytes` handle) | same | this table |

- [x] Command pasted (same machine, same profile, `black_box`-guarded): `cargo bench --bench hot_paths -- wbxml_segments --warm-up-time 0.5 --measurement-time 3 --sample-size 20`
- [x] The benchmark case exercises the CHANGED path (a case that would pass with the change reverted is a finding). — `encode_segments_large_body` calls `encode_segments`, which does not exist before this PR; `encode_large_body` calls `encode`, so the two arms differ only in whether the 16 KiB value is copied into the inline buffer.
- [x] No per-iteration allocation was added on the changed hot path; the reused buffer / bound is named: the encoder's single `EncodeSink::buf` is reused across elements; a shared value costs one `Bytes` handle instead of a 16 KiB copy.
- [x] No `unsafe`/`core::arch`/`#[target_feature]` and no `-C target-cpu=native` was introduced (`unsafe_code = "forbid"` still holds).
- [x] `docs/Performance.md` updated for a structural change; otherwise `NOT APPLICABLE: no structural change` — NOT APPLICABLE: no profile, budget or algorithmic class changed (encode stays O(n) in one pass); the new bench group is registered in `benches/hot_paths.rs`.

## 7. Never-crash & hostile-input attestation (PASTE evidence)

- [x] No `unwrap()/expect()/panic!/unreachable!/todo!/unimplemented!/unsafe` in non-test code.

      $ grep -rnE '\.(unwrap|expect)\(|panic!|unreachable!|todo!|unimplemented!|unsafe' src/wbxml.rs src/eas.rs
      (no output — 0 matches in the two changed production files)

      The same grep over the changed test files and the bench (`src/wbxml/tests.rs`, `src/eas/tests.rs`, `benches/hot_paths.rs`) matches 823 times; every match is in a `#[cfg(test)]`/bench harness, which is allowed.

      $ cargo clippy --lib --bins -- -D clippy::unwrap_used -D clippy::expect_used -D clippy::panic -D clippy::unreachable -D clippy::todo -D clippy::unimplemented
         Compiling exchange_gateway v0.1.0 (/workspace/project/exchange_gateway)
          Finished `dev` profile [optimized + debuginfo] target(s) in 8.54s

- [x] Every `MAX_*`/cap has boundary tests at the limit AND one past. Names: `decode_limits_bound_depth_elements_and_expansion` (depth 4 = ok / 5 = refused, plus one level past `DEFAULT.max_depth`; elements 3 = ok / 4 = refused), `decode_limits_bound_strings_string_table_and_opaque_values` (`max_string_len` 4 = ok / 5 = refused for both `STR_I` and `STR_T`; string table 4 = ok / 5 = refused; OPAQUE 4 = ok / 5 = refused), `segment_split_starts_exactly_at_the_shared_minimum` (4095 inline / 4096 shared), `request_limits_never_tighten_the_defaults` (0, 1 KiB, 1 MiB, 34 MiB and `usize::MAX` bodies, none of which may lower a default or widen the element/depth caps).
- [x] Every allocation bound asserts the produced size (not just "doesn't crash"). Names: `decode_output_never_exceeds_the_limit` (asserts `xml.len() <= max_output_bytes` and that refusal happens exactly when the unrestricted expansion does not fit), `decode_default_limits_stop_a_hostile_expanding_body` (a 100 002-element body is refused by the element cap and the message names it; it has depth 2 and no strings, so no other cap can be the one that fired), `large_values_encode_as_shared_segments` (asserts the inline ranges total less than the 8 KiB value).
- [x] Third-party crates on untrusted paths audited:

      | Crate | Version | Audited code (file:line) | Panic/alloc findings | Wrapper / mitigation |
      |---|---|---|---|---|
      | `memchr` | 2.x (existing direct dep) | `memchr::memchr` / `memchr_iter` in `src/wbxml.rs::read_inline_str`, `write_inline_string` | No panic, no allocation; positions are inside the slice it was given | Positions are used with `get(..)`/`slice(..)`; `from..at` ordering is guaranteed by the iterator |
      | `bytes` | 1.x (existing direct dep) | `Bytes::from`, `Bytes::slice` in `Segments::into_parts`, `write_inline_string` | `slice` panics on an out-of-range range | Ranges are produced only by `EncodeSink` from `buf.len()` boundaries of the same buffer and `Segments` has no public constructor taking a `Part` (documented on `into_parts`); every other accessor uses `get(range)` |
      | `smallvec` | 1.x (existing direct dep) | `SmallVec<[Part; 4]>` in `EncodeSink` | Spills to the heap past 4 parts; no panic | Bounded by the number of values in the document we ourselves built |
      | `base64` | 0.22 (existing direct dep) | `STANDARD.encode` / `decode` in `decode_with`, `write_element_content` | Returns `Result` on bad input; no panic | Decode failure becomes `Err("invalid base64 in byte-array element")` |
      | `http_body`/`axum` | existing | `SegmentBody::poll_frame`, `size_hint` | No panic; `SizeHint::with_exact` is total | `remaining` uses `saturating_sub` |

- [x] All external bytes handled with checked/saturating arithmetic, `get()` not `[i]`, char-boundary slicing, bounded loops/recursion. — `src/wbxml.rs` carries `#![deny(clippy::indexing_slicing, clippy::arithmetic_side_effects, clippy::cast_possible_truncation)]`, so this is compiler-enforced.
- [x] **Codec lint policy (A1)** — `src/wbxml.rs` is in the codec set and still starts with the `#![deny(...)]` set, is at 0 under it, and its only `#[allow]` is on the child `#[cfg(test)] mod tests;`.

      $ grep -nE 'clippy::(indexing_slicing|arithmetic_side_effects|cast_possible_truncation)' src/wbxml.rs
      3:    clippy::indexing_slicing,
      4:    clippy::arithmetic_side_effects,
      5:    clippy::cast_possible_truncation
      2483:    clippy::indexing_slicing,
      2484:    clippy::arithmetic_side_effects,
      2485:    clippy::cast_possible_truncation

      (lines 3–5 are the file's `#![deny(...)]`; 2483–2485 are the `#[cfg(test)] mod tests;` allow, the only accepted opt-out.)

      $ cargo clippy --lib --bins -- -D warnings
          Finished `dev` profile [optimized + debuginfo] target(s) in 12.02s

- [x] Test validity: for each new guard test, the mutation that must make it fail and the mechanism asserted.

      | Test | Mutation that must make it fail | Asserted mechanism |
      |---|---|---|
      | `decode_output_never_exceeds_the_limit` | remove the ceiling check in `XmlOutput::push_str` (`if false && …`) | **verified**: FAILED with `assertion failed: xml.len() <= max_output_bytes` (`minimal failing input: value = "<<&>A&.a. a", max_output_bytes = 0`) |
      | `decode_limits_bound_depth_elements_and_expansion` | `element_count >= max_elements` → `>`; `xml_stack.len() >= max_depth` → `>` | **verified**: the depth mutation was applied alone and the test FAILED; the element mutation failed in the batch |
      | `decode_limits_bound_strings_string_table_and_opaque_values` | drop the `str_table_len > max_string_table_len` check | **verified** in the same batch (FAILED) |
      | `encode_reject_policy_refuses_a_nul` | drop the `NulPolicy::Reject` branch in `write_inline_string` | **verified** in the same batch (FAILED) |
      | `segment_split_starts_exactly_at_the_shared_minimum` | `text.len() < SHARED_MIN_LEN` → `<=` | **verified** in the same batch (FAILED) |
      | `large_wbxml_responses_stream_their_shared_segments` | always concatenate (`Body::from(segments.into_bytes())`) | the body type and its `size_hint().exact()` are inspected, not only its bytes |
      | `wbxml_body_streams_exactly_the_concatenated_segments` | return `SizeHint::default()` from `SegmentBody::size_hint` | the exact-length assertion fails |
      | `request_body_limits_follow_the_accepted_body_size` | make `decode_request_body` pass `WbxmlLimits::DEFAULT` (i.e. drop the derivation) | **verified**: FAILED with the 9 MiB attachment refused; `request_body_limits_still_refuse_a_tag_bomb` still passes under the same mutation, so the test pins the derivation and not just "some limit fires" |
      | `request_limits_accept_an_attachment_the_fixed_defaults_refuse` | raise `DEFAULT.max_opaque_len` above 9 MiB (i.e. make the default fit the attachment) | the `expect_err` on the fixed-default decode fails: the test asserts the two limits differ, not only that the derived one works |

- [x] Exact-limit semantics: `max_output_bytes` is `>`, not `>=`, so a document of exactly `limit` bytes is complete and accepted (asserted: `full.len()` at the limit decodes, `full.len() - 1` is refused; the proptest asserts the same property for arbitrary bodies). `SHARED_MIN_LEN` is inclusive (`>=` shares), pinned at 4095 (inline) and 4096 (shared). `max_elements`/`max_depth` allow exactly the configured count.

## 8. Fail-closed / atomicity / idempotency — per write path

| Write path | Transaction / ordering | Failure mode | Retry idempotent? | Test |
|---|---|---|---|---|
| `NOT APPLICABLE: this diff has no persistence or mutation path — it is a codec plus a response body. The one behaviour worth naming is the response render path, which already fails closed and still does: `eas::xml_or_wbxml_response` returns 500 with a trace id when `encode_segments` errors, never a truncated body, because the whole document is encoded before the response starts.` | — | encode error → 500 + trace id, no partial body | n/a (handlers re-render from backend state) | existing `eas` response tests |

## 9. Spec fidelity

| Wire shape / status / field | Spec | Section | Spec quote / required value | Code value | In-repo spec file | Test |
|---|---|---|---|---|---|---|
| `STR_I` (0x03) value terminator | [WBXML1.2] (WAP-192) | §5.1 Character Encoding, §5.8.4.1 Strings | "all strings include an encoding-specific termination character (eg, a `NULL` terminator) … the `NULL` character must be used as the termination character" | A NUL inside a value cannot be carried: `NulPolicy::Strip` removes it, `Reject` refuses the document; the terminator is written once, at the end | no in-repo spec file (external normative reference) | `encode_strips_nul_from_inline_strings`, `encode_reject_policy_refuses_a_nul` |
| `OPAQUE` (0xC3) length prefix | [WBXML1.2] | §5.8.4.3 Opaque | The token is followed by an mb-uint byte count and then that many raw bytes | `write_mb_uint(buf, raw.len())` then the raw bytes; NULs inside the payload are preserved | no in-repo spec file | `byte_array_values_keep_their_nuls`, `opaque_values_above_the_threshold_are_shared_segments` |
| Tag token with/without content bit; `END` (0x01) | [MS-ASWBXML] | §2.1.3 (decode algorithm) | A token with the content bit (`0x40`) opens an element that must be closed by `END`; without it the element is empty | `token & 0x40` → `has_content`, pushed onto `xml_stack`; a self-closing token never charges the depth cap (it cannot nest) | no in-repo spec file | `decode_rejects_tag_tokens_with_attribute_bit`, `decode_truncation_error_names_outermost_element` |
| `SWITCH_PAGE` (0x00) | [MS-ASWBXML] | §2.1.3 | The following byte selects the code page for later tokens | `current_code_page` updated; unknown code pages are errors | no in-repo spec file | `decode_rejects_unknown_tags_and_unknown_code_pages` |

- [x] Every derived field (serial, version, count, sort key, offset, checksum) has a row with the exact spec quote and the code's value. — N/A: this diff produces no derived field; it changes bounds, not wire shape.
- [x] The produced bytes are parsed by an independent spec-based parser/test, not the builder's inverse. — The round-trip tests decode with the decoder *and* assert the raw token layout (the `STR_I`/`OPAQUE` token and terminator positions are inspected directly), and the pre-existing `wbxml_token_version_matrix_*` tests pin the tables.
- [x] Every MUST clause the code deviates from is in §11 with its spec section. — The one deviation (a NUL inside a value is unrepresentable) is in §11.

## 10. Gate evidence — PASTE real output

```text
# cargo test — every "test result:" line (head 3afe3a5)
test result: ok. 2464 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 21.43s
test result: ok. 78 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 5.18s
test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.04s
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.02s
test result: ok. 14 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.08s
test result: ok. 6 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.07s
test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s
test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.30s
test result: ok. 10 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.03s
test result: ok. 15 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
test result: ok. 11 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.02s
test result: ok. 22 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
test result: ok. 8 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.41s
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 5.18s
test result: ok. 8 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 30.06s
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
# 2651 passed, 0 failed (+4: the request-limit tests). Doctests: "all doctests ran in 1.14s; merged doctests compilation took 1.04s"

# cargo clippy --all-targets -- -D warnings
    Checking exchange_gateway v0.1.0 (/workspace/project/exchange_gateway)
    Finished `dev` profile [optimized + debuginfo] target(s) in 14.59s

# never-crash lints (see §7)
   Compiling exchange_gateway v0.1.0 (/workspace/project/exchange_gateway)
    Finished `dev` profile [optimized + debuginfo] target(s) in 7.33s

# cargo build --release
   Compiling exchange_gateway v0.1.0 (/workspace/project/exchange_gateway)
    Finished `release` profile [optimized] target(s) in 4m 20s

# codec lint attributes (A1) — required when a codec file is in the diff
grep -n 'clippy::indexing_slicing' src/wbxml.rs
3:    clippy::indexing_slicing,
2483:    clippy::indexing_slicing,
(the first is the file's `#![deny(...)]`; the second is the `#[cfg(test)] mod tests;` allow)

# cargo build --release
   Compiling exchange_gateway v0.1.0 (/workspace/project/exchange_gateway)
    Finished `release` profile [optimized] target(s) in 3m 06s

# rustfmt --edition 2024 --check <touched files>
$ rustfmt --edition 2024 --check src/wbxml.rs src/eas.rs src/wbxml/tests.rs src/eas/tests.rs benches/hot_paths.rs
(no output, exit 0)

# cargo bench --bench hot_paths -- wbxml_segments --warm-up-time 0.5 --measurement-time 3 --sample-size 20
wbxml_segments/encode_large_body
                        time:   [1.9144 µs 1.9457 µs 1.9819 µs]
                        thrpt:  [7.7141 GiB/s 7.8578 GiB/s 7.9862 GiB/s]
wbxml_segments/encode_segments_large_body
                        time:   [1.7822 µs 1.8331 µs 1.8746 µs]
                        thrpt:  [8.1558 GiB/s 8.3402 GiB/s 8.5787 GiB/s]
wbxml_segments/encode_segments_small_document
                        time:   [486.13 ns 491.44 ns 497.60 ns]
                        thrpt:  [30.725 GiB/s 31.110 GiB/s 31.450 GiB/s]
# A two-checkout Criterion baseline (--save-baseline before on base / --baseline before on
# head) is not possible for the new case: `encode_segments` does not exist on base.
# `encode_large_body` IS the baseline arm, measured in the same run, same binary.

# CI on the head commit (paste run URL + status) — head 3afe3a5
CI                      https://github.com/Voornaamenachternaam/exchange_gateway/actions/runs/53205928179  success
                        (jobs: "Run cargo test, clippy, fmt, and fuzz check" success,
                         "Supported-client protocol acceptance (A1 wire-level proxy)" success,
                         "Locked dependency set (A8)" success, "Vulnerability analysis" neutral,
                         SonarCloud success, SonarCloud Code Analysis success)
Coverage                https://github.com/Voornaamenachternaam/exchange_gateway/actions/runs/53205928120  success
Performance             https://github.com/Voornaamenachternaam/exchange_gateway/actions/runs/53205928206  success
                        ("Latency, throughput and memory stability")
Deployment connectivity https://github.com/Voornaamenachternaam/exchange_gateway/actions/runs/53205928101  success
Gemini Dispatch (review) did NOT run for this head (it ran for 5da0ef5 and crashed inside the reviewer:
                        "Gemini CLI stderr was not valid JSON" / exit 1, 0 reviews, 0 inline comments). Not a code finding; see §16.

# new-code coverage (tool + %) — `cargo llvm-cov` + `diff-cover` in the Coverage workflow
TOTAL                                  89502             29569    66.96%        8271              2245    72.86%       87945             27098    69.19%           0                 0         -
Diff Coverage
src/eas.rs (92.1%): Missing lines 1653-1655
src/wbxml.rs (95.6%): Missing lines 1425-1427,1656,1715,1756-1760,2502,2507
Total:   313 lines
Missing: 15 lines
Coverage: 95%
```

## 11. Risk register — cannot be empty

| Risk | Decision (fixed / accepted / deferred) | Justification | Why not fixed now | Owner | Tracking | Reviewer sign-off |
|---|---|---|---|---|---|---|
| A NUL inside an element's text cannot be represented in a `STR_I` ([WBXML1.2] §5.1/§5.8.4.1); the default policy **strips** it, so a value changes silently instead of failing | accepted | `encode` cannot gain a new error return without changing its signature (R4), the character is illegal in XML 1.0 anyway, and the only producer of such a value is our own HTML reconstruction path (A4) echoing a hostile `&#x0;`. `NulPolicy::Reject` exists for callers that prefer the error. | A `Reject`-by-default switch needs every response handler to decide what to do with an unrepresentable value — a separate behaviour change. | @Voornaamenachternaam | this PR + `docs/AGENTS.md` codec rules | pending |
| ~~`WbxmlLimits::DEFAULT` could refuse a legitimate request~~ — **found and fixed in this PR**: `SendMail` bodies are admitted up to the derived attachment ceiling (25 MiB × 4/3 + 1 MiB), and a 9 MiB attachment is one OPAQUE value above the 8 MiB default, so the fixed limits rejected a body the ingress had accepted | fixed | `WbxmlLimits::for_request_body(body.len())` scales the per-value ceilings to the body and the output ceiling to its base64 expansion, never below `DEFAULT`, and never widens `max_elements`/`max_depth`. Mutation-verified: reverting `eas::decode_request_body` to `DEFAULT` fails `request_body_limits_follow_the_accepted_body_size`. | — | @Voornaamenachternaam | `request_limits_*` tests + `docs/AGENTS.md` | pending |
| `max_elements` (100 000) does not scale with the body, so a legitimate document with more than 100 000 elements would be refused | accepted | An EAS request is structurally small — a maximal `SendMail` carries fewer than 100 elements, and the largest realistic Sync request is in the hundreds — so the cap is ~1000× the largest legitimate request. It is the only thing that stops a 1 MiB body of one-byte tag tokens. | Scaling it with the body would let a 34 MiB body carry 34 M elements. | @Voornaamenachternaam | this PR | pending |
| `Segments::into_parts` relies on `Bytes::slice` never receiving an out-of-range range | accepted | Ranges are created only by `EncodeSink` from `buf.len()` boundaries of the same buffer, and `Segments` has no public constructor that accepts a `Part`. `iter`/`into_vec`/`into_bytes` use `get(range)` so a hypothetical bug degrades to a short slice, not a panic. | Copying in `into_parts` would defeat its purpose. | @Voornaamenachternaam | `Segments::into_parts` doc | pending |
| Many medium values (just over 4096 bytes) produce many small frames: per-frame overhead in hyper | accepted | One `Bytes` handle + one frame per value (~32–64 B) against a ≥ 4096-byte payload; 10 000 such values would add ~0.5 MB of framing to 40 MB of payload. Below the threshold the value stays inline, so control responses are unaffected. | A higher threshold would leave real attachments copied; measuring showed the inline path is ~6% slower for a 16 KiB value. | @Voornaamenachternaam | §6C | pending |
| Response framing changes from one buffer to several frames; a proxy could mishandle a multi-frame body with a declared `Content-Length` | accepted | `Content-Length` is unchanged and exact, so the wire bytes are identical; the frames are an internal `http_body` detail. | Needs a live client/proxy to observe. | @Voornaamenachternaam | §12 | pending |

## 12. What was NOT verified

- No real EAS client (Classic Outlook 2408 / Outlook Android 5.2645.1) was driven against a streamed large WBXML response; streaming is verified at the `http_body` level (`size_hint`, frames, `to_bytes` round-trip), not through a client.
- No two-checkout Criterion baseline: the "before" arm is `encode_large_body` (the same document through `encode`) in the same run. `encode_segments` does not exist on the base commit, so `--save-baseline before` on base is impossible for the new case.
- Allocation *counts* were not instrumented with a counting allocator; only wall time/throughput are retained. The "one 16 KiB copy removed" claim follows from the code (a `Bytes` handle instead of `extend_from_slice`).
- The libFuzzer target was not re-run in this session; the bounds are covered by the boundary tests plus the two-sided proptest, and CI's fuzz job covers the rest.
- New-code coverage is 94% (292 changed lines, 15 missing) as measured by `cargo llvm-cov` + `diff-cover` in CI; the missing lines are error-only branches (`src/wbxml.rs` 1397-1399, 1627, 1686, 1727-1731, 2464, 2469 and `src/eas.rs` 1653-1655). No attempt was made to raise it with tests that only exist for the number.
- Benchmark numbers come from one sandbox, 20 samples, ±5% confidence intervals; directionally useful, not a production budget.

## 13. Deployment impact — every line must be answered

- [x] Cloudflare Zero-Trust routes: NONE
- [x] Stalwart v1.1.0 configuration: NONE
- [x] `docker-compose.yml`, placeholders, redacted values untouched; no `.env` file used.
- [x] Client compatibility assessed (Classic Outlook 2408 / Outlook Android 5.2645.1). — Wire bytes for every document whose values are below 4096 bytes are byte-identical to before (the round-trip tests compare against `encode`); a NUL-bearing value used to truncate and now carries the same visible prefix. No client-visible protocol change.
- [x] JMAP used where possible; every non-JMAP path justified: this diff adds no backend call at all — it only bounds and frames bytes the gateway already produced.

## 14. Documentation

- [x] `ROADMAP.md` row updated. — `NOT APPLICABLE: ROADMAP.md lists only outstanding work and carries no A-row; the A-series status lives in `docs/STALWART_EXCHANGE_REUSE.md` (row A2 marked implemented) and the delivered-work record is `docs/ARCHIVE.md` (new "Stalwart v1.3.2 reuse analysis" table with the A2 row).`
- [x] `AGENTS.md` updated if a new invariant/convention was introduced. — `docs/AGENTS.md` codec section: bounded decode, the output ceiling checked *before* each append, the NUL policy, and "keep the exact `size_hint` when streaming".
- [x] Grepped the repo for old limits/names touched by this diff and updated every comment/doc. — the `MAX_BODY_SIZE` comment in `eas::handle` said 40 MiB (corrected to 1 MiB); the WBXML string-termination citation corrected to §5.1/§5.8.4.1.
- [x] `Performance.md` updated if a structural performance change landed; `AGENTS.md` "Performance" consulted for the rules applied. — `NOT APPLICABLE: no structural performance change` (same O(n) single pass; only the copy is avoided); the new bench group is registered in `benches/hot_paths.rs`.

## 15. Reviewer verification

- [ ] Reviewer confirms §4 and §6 match the diff.
- [ ] Reviewer confirms §6A/§6B interleavings and multi-request pins are correct.
- [ ] Reviewer confirms §7 tests can fail (the named mutation would break them).
- [ ] Reviewer confirms any changed codec module still carries the A1 `#![deny(...)]` set and has no production `#[allow]`.
- [ ] Reviewer confirms §9 derived fields and MUST clauses.
- [ ] Reviewer confirms §11 risks and sign-offs.
- [ ] Reviewer confirms §6C numbers are real (command reproducible, same profile) and the case drives the changed path; and that §2 records the E→N→R→C dependency decision.

## 16. Merge readiness & review triage

| Root cause | Source comment(s) | Decision (fixed / refuted with evidence / duplicate) | Evidence / commit |
|---|---|---|---|
| The automated reviewer (`review / review`, Gemini Dispatch) failed before producing a review | none — 0 reviews, 0 inline comments (`GET /pulls/2171/reviews` and `/comments` both empty) | **refuted with evidence** (infrastructure failure, not a finding): the job's annotations are `Gemini CLI stderr was not valid JSON` and `Process completed with exit code 1`; no review content was produced | run https://github.com/Voornaamenachternaam/exchange_gateway/actions/runs/53192692157 |

- [x] No unresolved review finding remains; every thread has a reply and is resolved. — no findings were posted; there are no threads to resolve.
- [x] CI is green on the head commit (run URL in §10). — CI, Coverage, Performance, Deployment connectivity, SonarCloud ×2 and the A1/A8 jobs all `success` on `3afe3a5`; diff coverage 95% (15 missing lines, all `Result` error arms).
- [ ] §0 blockers confirmed by a reviewer.


@Voornaamenachternaam can click here to [continue refining the PR](https://app.all-hands.dev/canvas/conversations/12659dd9-3b4a-482a-b0e6-658a382d0007)

<!-- This is an auto-generated description by cubic. -->
<a href="https://cubic.dev/pr/Voornaamenachternaam/exchange_gateway/pull/2171?utm_source=github" target="_blank" rel="noopener noreferrer" data-no-image-dialog="true"><picture><source media="(prefers-color-scheme: dark)" srcset="https://www.cubic.dev/buttons/review-in-cubic-dark.svg"><source media="(prefers-color-scheme: light)" srcset="https://www.cubic.dev/buttons/review-in-cubic-light.svg"><img alt="View guided diff" src="https://www.cubic.dev/buttons/review-in-cubic-light.svg"></picture></a>
<!-- End of auto-generated description by cubic. -->

