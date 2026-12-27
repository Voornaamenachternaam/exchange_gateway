use super::{
    OAB_VERSION_3, OabRecordOwned, build_oab_from_records, email_local_part, empty_oab,
    etag_matches, http_date, parse_single_range, synth_dn, versioned_data_file_name,
};
use axum::http::{StatusCode, header};

#[test]
fn test_email_local_part() {
    assert_eq!(
        email_local_part("alice@example.com").as_deref(),
        Some("alice")
    );
    assert_eq!(
        email_local_part("bob.name@example.org").as_deref(),
        Some("bob.name")
    );
    assert_eq!(email_local_part("@nope.com"), None);
    assert_eq!(email_local_part("norealat"), None);
}

#[test]
fn test_synth_dn_canonical() {
    let dn = synth_dn("Alice@example.com");
    assert_eq!(
        dn,
        "/o=Stalwart/ou=Exchange Administrative Group (FYDIBOHF23SPDLT)/cn=Recipients/cn=alice"
    );
}

#[test]
fn test_etag_matches_star_and_strong() {
    assert!(etag_matches("*", "\"abc\""));
    assert!(etag_matches("\"abc\"", "\"abc\""));
    assert!(!etag_matches("\"def\"", "\"abc\""));
    // Weak tag comparison: W/ prefix stripped.
    assert!(etag_matches("W/\"abc\"", "\"abc\""));
    // List.
    assert!(etag_matches("\"def\", \"abc\"", "\"abc\""));
}

#[test]
fn test_parse_single_range() {
    assert_eq!(parse_single_range("bytes=0-9", 100), Some((0, 9)));
    assert_eq!(parse_single_range("bytes=10-", 100), Some((10, 99)));
    assert_eq!(parse_single_range("bytes=-20", 100), Some((80, 99)));
    // Suffix larger than total ⇒ whole file.
    assert_eq!(parse_single_range("bytes=-200", 100), Some((0, 99)));
    // Unsatisfiable.
    assert_eq!(parse_single_range("bytes=200-300", 100), None);
    // Multi-range unsupported.
    assert_eq!(parse_single_range("bytes=0-1,2-3", 100), None);
    // Malformed.
    assert_eq!(parse_single_range("items=0-1", 100), None);
    assert_eq!(parse_single_range("bytes=abc", 100), None);
    assert_eq!(parse_single_range("bytes=0-1-2", 100), None);
    assert_eq!(parse_single_range("bytes=-0", 100), None);
}

#[test]
fn test_empty_oab_is_valid_header() {
    // A header-only OAB: 12 bytes — three little-endian u32s. The version
    // must be 3 (OAB_VERSION_3) and record count 0.
    let out = empty_oab();
    assert_eq!(out.len(), 12);
    assert_eq!(&out[0..4], &OAB_VERSION_3.to_le_bytes());
    assert_eq!(&out[8..12], &0u32.to_le_bytes());
}

#[test]
fn test_build_oab_from_records_encodes_one_recipient() {
    // Build a single-record OAB and verify the header + the B2 record wire
    // layout. The fixed B2 record header is 8×u32 + 2×u8 = 34 bytes, in this
    // exact order:
    //   oRDN, oDetails, cbDetails, bDispType, bObjType, oSmtp, oDispName,
    //   oAlias, oLocation, oSurname
    // (see MS-OXOAB §3.2.2). The variable-length details blob follows
    // immediately at offset 34, holding NUL-terminated: DN, SMTP, Disp,
    // Alias. Re-derive each offset from the actual bytes.
    let rec = OabRecordOwned {
        rdn: "/cn=x".to_string(),          // 5 bytes + NUL ⇒ ends at offset 6
        smtp: "a@b.com".to_string(),       // 7 bytes + NUL ⇒ ends 14
        display_name: "Alice".to_string(), // 5 + NUL ⇒ 6
        alias: "alice".to_string(),        // 5 + NUL ⇒ 6
    };
    let out = build_oab_from_records(&[rec]).expect("one record fits the ceiling");
    // Header.
    assert_eq!(&out[0..4], &OAB_VERSION_3.to_le_bytes());
    assert_eq!(&out[8..12], &1u32.to_le_bytes(), "ulTotRecs == 1");
    // B2 record begins at offset 12.
    let b2 = &out[12..];
    let o_rdn = u32::from_le_bytes([b2[0], b2[1], b2[2], b2[3]]);
    let _o_details = u32::from_le_bytes([b2[4], b2[5], b2[6], b2[7]]);
    let cb = u32::from_le_bytes([b2[8], b2[9], b2[10], b2[11]]);
    assert_eq!(o_rdn, 0);
    let b_disp = b2[12];
    let b_obj = b2[13];
    assert_eq!(b_disp, 0x00); // DT_MAIL_USER
    assert_eq!(b_obj, 0x06); // MAPI_MAILUSER
    let o_smtp = u32::from_le_bytes([b2[14], b2[15], b2[16], b2[17]]);
    let o_disp = u32::from_le_bytes([b2[18], b2[19], b2[20], b2[21]]);
    let o_alias = u32::from_le_bytes([b2[22], b2[23], b2[24], b2[25]]);
    let _o_location = u32::from_le_bytes([b2[26], b2[27], b2[28], b2[29]]);
    let _o_surname = u32::from_le_bytes([b2[30], b2[31], b2[32], b2[33]]);
    // Fixed B2 header is 34 bytes (7×u32 + 2×u8 + 2×u32); blob follows.
    let blob = &b2[34..34 + cb as usize];
    // DN: "/cn=x\0" (6 bytes) ⇒ SMTP offset = 6.
    assert_eq!(o_smtp, 6);
    assert_eq!(&blob[0..6], b"/cn=x\0".as_ref());
    // SMTP "a@b.com\0" is 8 bytes ⇒ disp offset = 6 + 8 = 14.
    assert_eq!(o_disp, 6 + 8);
    assert_eq!(
        &blob[o_smtp as usize..o_disp as usize],
        b"a@b.com\0".as_ref()
    );
    // DispName "Alice\0" is 6 bytes ⇒ alias offset = disp + 6.
    assert_eq!(o_alias, o_disp + 6);
    assert_eq!(
        &blob[o_disp as usize..o_alias as usize],
        b"Alice\0".as_ref()
    );
    assert_eq!(&blob[o_alias as usize..], b"alice\0".as_ref());
}

#[test]
fn http_date_handles_extreme_system_times_without_panicking() {
    // A timestamp outside chrono's representable range must fall back to
    // UNIX_EPOCH instead of unwrapping a failed conversion.
    let far_future = std::time::UNIX_EPOCH + std::time::Duration::from_secs(u64::MAX / 2);
    assert!(!http_date(far_future).is_empty());
    let before_epoch = std::time::UNIX_EPOCH - std::time::Duration::from_secs(10);
    assert!(!http_date(before_epoch).is_empty());
}

#[tokio::test]
async fn data_file_response_uses_owned_headers_for_full_empty_and_ranges() {
    use axum::body::to_bytes;
    use axum::http::{HeaderMap, HeaderValue};

    // Item 8 (P0 - resource exhaustion): the OAB data responses used to
    // `Box::leak` their `Content-Length` / `Content-Range` strings, so every
    // authenticated poll added process-lifetime allocations. The response is
    // now built from OWNED header values; the source must contain no
    // `Box::leak(` (a leak would silently reintroduce the unbounded growth).
    let src = include_str!("../oab.rs");
    assert!(
        !src.contains("Box::leak("),
        "OAB responses must not leak header strings into 'static storage"
    );

    let payload = b"0123456789abcdef".to_vec();

    // Full file (no Range): 200, Content-Length, Accept-Ranges, body bytes.
    let full = resp(&payload, &HeaderMap::new());
    assert_eq!(full.status(), StatusCode::OK);
    assert_eq!(header_str(&full, header::CONTENT_LENGTH), Some("16"));
    assert_eq!(
        header_str(&full, header::CONTENT_TYPE),
        Some(super::OAB_DATA_CONTENT_TYPE)
    );
    assert_eq!(header_str(&full, header::ACCEPT_RANGES), Some("bytes"));
    let body = to_bytes(full.into_body(), usize::MAX).await.expect("body");
    assert_eq!(&body[..], &payload[..]);

    // Empty file (no Range): 200 with Content-Length 0 and an empty body.
    let empty = resp(&[], &HeaderMap::new());
    assert_eq!(empty.status(), StatusCode::OK);
    assert_eq!(header_str(&empty, header::CONTENT_LENGTH), Some("0"));
    let body = to_bytes(empty.into_body(), usize::MAX).await.expect("body");
    assert!(body.is_empty());

    // Normal range `bytes=2-5`.
    let mut h = HeaderMap::new();
    h.insert(header::RANGE, HeaderValue::from_static("bytes=2-5"));
    let r = resp(&payload, &h);
    assert_eq!(r.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(header_str(&r, header::CONTENT_RANGE), Some("bytes 2-5/16"));
    assert_eq!(header_str(&r, header::CONTENT_LENGTH), Some("4"));
    let body = to_bytes(r.into_body(), usize::MAX).await.expect("body");
    assert_eq!(&body[..], b"2345");

    // Suffix range `bytes=-3` (last 3 bytes).
    let mut h = HeaderMap::new();
    h.insert(header::RANGE, HeaderValue::from_static("bytes=-3"));
    let r = resp(&payload, &h);
    assert_eq!(r.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        header_str(&r, header::CONTENT_RANGE),
        Some("bytes 13-15/16")
    );
    let body = to_bytes(r.into_body(), usize::MAX).await.expect("body");
    assert_eq!(&body[..], b"def");

    // Open-ended range `bytes=14-`.
    let mut h = HeaderMap::new();
    h.insert(header::RANGE, HeaderValue::from_static("bytes=14-"));
    let r = resp(&payload, &h);
    assert_eq!(r.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        header_str(&r, header::CONTENT_RANGE),
        Some("bytes 14-15/16")
    );

    // Unsatisfiable range falls back to the whole file (200), never a panic.
    let mut h = HeaderMap::new();
    h.insert(header::RANGE, HeaderValue::from_static("bytes=16-20"));
    let r = resp(&payload, &h);
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(header_str(&r, header::CONTENT_LENGTH), Some("16"));

    // Empty file with any Range is unsatisfiable -> 200 + empty body.
    let mut h = HeaderMap::new();
    h.insert(header::RANGE, HeaderValue::from_static("bytes=0-"));
    let r = resp(&[], &h);
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(header_str(&r, header::CONTENT_LENGTH), Some("0"));

    // Conditional GET: a matching If-None-Match yields 304 with no body.
    let etag = super::payload_etag(&payload);
    let mut h = HeaderMap::new();
    h.insert(
        header::IF_NONE_MATCH,
        HeaderValue::from_str(&etag).expect("etag is a valid header value"),
    );
    let r = resp(&payload, &h);
    assert_eq!(r.status(), StatusCode::NOT_MODIFIED);
    let body = to_bytes(r.into_body(), usize::MAX).await.expect("body");
    assert!(body.is_empty());

    // A stale If-None-Match still serves the file.
    let mut h = HeaderMap::new();
    h.insert(header::IF_NONE_MATCH, HeaderValue::from_static("\"stale\""));
    let r = resp(&payload, &h);
    assert_eq!(r.status(), StatusCode::OK);
}

fn resp(payload: &[u8], headers: &axum::http::HeaderMap) -> super::Response {
    let bytes = super::Bytes::from(payload.to_vec());
    let etag = super::payload_etag(&bytes);
    super::data_file_response(bytes, &etag, headers)
}

fn header_str(resp: &super::Response, name: axum::http::header::HeaderName) -> Option<&str> {
    resp.headers().get(name).and_then(|v| v.to_str().ok())
}

// ---------------------------------------------------------------------------
// P0 GAL corruption risk (ROADMAP item 10). A directory outage must never be
// turned into a valid empty OAB: Outlook would replace a good cached GAL with
// the outage artifact. These tests drive the pure resolver with a fake
// directory so the outage / empty / truncated / last-known-good / version
// behaviours are exercised without a live backend.
// ---------------------------------------------------------------------------

use super::{OabCache, OabError, resolve_from_directory};
use crate::directory::{Contact, DirectoryError, DirectoryLookup, SearchResult};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

#[derive(Clone)]
enum FakeOutcome {
    Contacts(Vec<Contact>),
    Failure,
    Truncated(usize),
}

struct FakeDirectory {
    outcomes: Mutex<VecDeque<FakeOutcome>>,
    available: bool,
}

impl FakeDirectory {
    fn new(outcomes: Vec<FakeOutcome>) -> Arc<Self> {
        Arc::new(Self {
            outcomes: Mutex::new(outcomes.into()),
            available: true,
        })
    }

    fn unavailable() -> Arc<Self> {
        Arc::new(Self {
            outcomes: Mutex::new(VecDeque::new()),
            available: false,
        })
    }

    fn next(&self) -> FakeOutcome {
        let mut q = self.outcomes.lock().expect("fake outcomes lock");
        q.pop_front().unwrap_or(FakeOutcome::Failure)
    }
}

impl DirectoryLookup for FakeDirectory {
    fn search_blocking(
        &self,
        _query: &str,
        _limit: Option<usize>,
    ) -> Result<SearchResult, DirectoryError> {
        match self.next() {
            FakeOutcome::Failure => Err(DirectoryError::NetworkError("backend down".into())),
            FakeOutcome::Contacts(contacts) => Ok(SearchResult {
                total_estimate: contacts.len(),
                contacts,
                distribution_lists: Vec::new(),
                is_truncated: false,
            }),
            FakeOutcome::Truncated(total) => Ok(SearchResult {
                contacts: Vec::new(),
                distribution_lists: Vec::new(),
                is_truncated: true,
                total_estimate: total,
            }),
        }
    }

    fn resolve_email_blocking(&self, _email: &str) -> Result<Option<Contact>, DirectoryError> {
        Ok(None)
    }

    fn expand_dl_blocking(&self, _email: &str) -> Result<Vec<Contact>, DirectoryError> {
        Ok(Vec::new())
    }

    fn is_available(&self) -> bool {
        self.available
    }
}

fn contact(email: &str) -> Contact {
    Contact {
        display_name: email.to_string(),
        email: email.to_string(),
        title: None,
        office: None,
        phone: None,
        department: None,
        company: None,
        last_modified: None,
    }
}

fn directory(outcomes: Vec<FakeOutcome>) -> Option<Arc<dyn DirectoryLookup>> {
    Some(FakeDirectory::new(outcomes) as Arc<dyn DirectoryLookup>)
}

fn record_count(snapshot: &super::OabSnapshot) -> u32 {
    u32::from_le_bytes([
        snapshot.payload[8],
        snapshot.payload[9],
        snapshot.payload[10],
        snapshot.payload[11],
    ])
}

#[tokio::test]
async fn directory_outage_without_cache_is_a_retryable_error_not_an_empty_oab() {
    let cache = OabCache::new();
    let err = resolve_from_directory(directory(vec![FakeOutcome::Failure]), &cache)
        .await
        .expect_err("an outage must not produce a snapshot");
    assert_eq!(err, OabError::DirectoryUnavailable);
    assert_eq!(cache.cached_version(), None, "nothing adopted on failure");

    // The failure maps to a 503 with Retry-After and no auth challenge (an
    // auth challenge would make Outlook re-prompt for a password).
    let resp = super::oab_unavailable_response(err);
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        resp.headers()
            .get(header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok()),
        Some("300")
    );
    assert!(
        resp.headers().get(header::WWW_AUTHENTICATE).is_none(),
        "an outage must not be presented as an authentication failure"
    );
}

#[tokio::test]
async fn unavailable_directory_without_cache_is_retryable() {
    let cache = OabCache::new();
    let err = resolve_from_directory(
        Some(FakeDirectory::unavailable() as Arc<dyn DirectoryLookup>),
        &cache,
    )
    .await
    .expect_err("self-reported unavailable must not produce an empty GAL");
    assert_eq!(err, OabError::DirectoryUnavailable);
}

#[tokio::test]
async fn empty_directory_is_a_valid_empty_book_distinct_from_failure() {
    let cache = OabCache::new();
    let snapshot =
        resolve_from_directory(directory(vec![FakeOutcome::Contacts(Vec::new())]), &cache)
            .await
            .expect("an empty directory is a success");
    assert_eq!(record_count(&snapshot), 0);
    assert_eq!(snapshot.payload.len(), 12, "header-only OAB");
    assert!(cache.cached_version().is_some(), "empty book is adopted");

    // Contrast: a FAILURE with the same (empty) cache has no snapshot.
    let cache2 = OabCache::new();
    assert!(
        resolve_from_directory(directory(vec![FakeOutcome::Failure]), &cache2)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn truncated_directory_is_refused_visibly() {
    let cache = OabCache::new();
    let err = resolve_from_directory(directory(vec![FakeOutcome::Truncated(25_000)]), &cache)
        .await
        .expect_err("a truncated GAL must not be published");
    assert_eq!(err, OabError::DirectoryTooLarge);
    assert_eq!(cache.cached_version(), None);
}

#[tokio::test]
async fn directory_above_the_old_5000_cap_is_served_completely() {
    // The old cap was 5,000; the OAB now supports up to the backend ceiling
    // (10,000). 6,000 recipients must be serialised, not truncated.
    let cache = OabCache::new();
    let contacts = (0..6_000)
        .map(|i| contact(&format!("user{i}@example.com")))
        .collect();
    let snapshot = resolve_from_directory(directory(vec![FakeOutcome::Contacts(contacts)]), &cache)
        .await
        .expect("6,000 recipients must be served");
    assert_eq!(record_count(&snapshot), 6_000);
}

#[tokio::test]
async fn outage_serves_last_known_good_with_stable_version_and_etag() {
    let cache = OabCache::new();
    let dir = directory(vec![
        FakeOutcome::Contacts(vec![contact("a@example.com"), contact("b@example.com")]),
        FakeOutcome::Failure,
        FakeOutcome::Truncated(25_000),
    ]);
    let first = resolve_from_directory(dir.clone(), &cache)
        .await
        .expect("first read succeeds");
    let version = first.content_version;
    let etag = first.etag.clone();

    // Both an outage and a truncated read fall back to the same good snapshot.
    for _ in 0..2 {
        let served = resolve_from_directory(dir.clone(), &cache)
            .await
            .expect("last known-good is served through the outage");
        assert_eq!(served.content_version, version, "version must not move");
        assert_eq!(served.etag, etag, "ETag must not move");
        assert_eq!(
            served.payload.as_ref(),
            first.payload.as_ref(),
            "the exact good GAL must be served"
        );
    }
}

#[tokio::test]
async fn version_changes_only_when_the_recipient_set_changes() {
    let cache = OabCache::new();
    let a = contact("a@example.com");
    let b = contact("b@example.com");
    let dir = directory(vec![
        FakeOutcome::Contacts(vec![a.clone(), b.clone()]),
        // Same SET, reversed order: deterministic sorting keeps it unchanged.
        FakeOutcome::Contacts(vec![b.clone(), a.clone()]),
        // A genuinely changed set.
        FakeOutcome::Contacts(vec![a.clone(), b.clone(), contact("c@example.com")]),
    ]);
    let first = resolve_from_directory(dir.clone(), &cache)
        .await
        .expect("first");
    let reordered = resolve_from_directory(dir.clone(), &cache)
        .await
        .expect("second");
    assert_eq!(
        reordered.content_version, first.content_version,
        "reordering the same recipients must not bump the version"
    );
    assert_eq!(reordered.etag, first.etag);

    let changed = resolve_from_directory(dir.clone(), &cache)
        .await
        .expect("third");
    assert!(
        changed.content_version > first.content_version,
        "a changed recipient set must bump the version"
    );
    assert_ne!(changed.etag, first.etag);
}

#[tokio::test]
async fn no_directory_configured_serves_a_stable_empty_book() {
    let cache = OabCache::new();
    let first = resolve_from_directory(None, &cache)
        .await
        .expect("empty book");
    let second = resolve_from_directory(None, &cache)
        .await
        .expect("empty book");
    assert_eq!(first.content_version, 1);
    assert_eq!(first.etag, second.etag);
    assert_eq!(first.payload.as_ref(), second.payload.as_ref());
    assert_eq!(
        cache.cached_version(),
        Some(1),
        "the stable empty book is cached so its versioned data file is servable"
    );
}

#[tokio::test]
async fn no_directory_manifest_names_a_servable_data_file() {
    let cache = OabCache::new();
    let snapshot = resolve_from_directory(None, &cache)
        .await
        .expect("empty book");
    assert_eq!(
        versioned_data_file_name(&snapshot),
        format!(
            "oab-{}-{}.oab",
            snapshot.content_version,
            snapshot.etag.trim_matches('"')
        )
    );
    assert!(
        cache
            .snapshot_for_version(snapshot.content_version, snapshot.etag.trim_matches('"'))
            .is_some(),
        "the data file named by a no-directory manifest must resolve in the cache"
    );
}

#[tokio::test]
async fn max_oab_contacts_at_limit_is_served_and_one_past_is_refused() {
    // AGENTS boundary rule: a cap needs a test AT the limit and one PAST it.
    // The fake directory reports `is_truncated: false` in both cases, so the
    // 10,001 case proves the gateway's OWN count guard (not just the backend
    // flag) refuses an oversized view.
    let at_limit: Vec<Contact> = (0..10_000)
        .map(|i| contact(&format!("user{i}@example.com")))
        .collect();
    // Exact output size is a function of the input: prove the built payload
    // equals it (and therefore stays within the documented ceiling).
    let recs = super::normalise_records(&at_limit);
    let expected_size = super::oab_payload_size(&recs).expect("size fits usize");
    assert!(expected_size <= super::MAX_OAB_BYTES);

    let cache = OabCache::new();
    let snapshot = resolve_from_directory(directory(vec![FakeOutcome::Contacts(at_limit)]), &cache)
        .await
        .expect("exactly MAX_OAB_CONTACTS is served");
    assert_eq!(record_count(&snapshot), 10_000);
    assert_eq!(
        snapshot.payload.len(),
        expected_size,
        "output size must equal the computed bound for the same input"
    );
    assert!(snapshot.payload.len() <= super::MAX_OAB_BYTES);

    let one_past: Vec<Contact> = (0..=10_000)
        .map(|i| contact(&format!("user{i}@example.com")))
        .collect();
    let err = resolve_from_directory(
        directory(vec![FakeOutcome::Contacts(one_past)]),
        &OabCache::new(),
    )
    .await
    .expect_err("MAX_OAB_CONTACTS + 1 must be refused even if is_truncated is false");
    assert_eq!(err, OabError::DirectoryTooLarge);
}

#[test]
fn oab_payload_ceiling_allows_exact_size_and_refuses_one_byte_less() {
    let rec = OabRecordOwned {
        rdn: "/cn=alice".to_string(),
        smtp: "alice@example.com".to_string(),
        display_name: "Alice".to_string(),
        alias: "alice".to_string(),
    };
    let size = super::oab_payload_size(std::slice::from_ref(&rec)).expect("size fits usize");
    let exact = super::build_oab_from_records_bounded(std::slice::from_ref(&rec), size)
        .expect("exactly at the ceiling is allowed");
    assert_eq!(exact.len(), size, "computed size and built buffer agree");
    let err = super::build_oab_from_records_bounded(std::slice::from_ref(&rec), size - 1)
        .expect_err("one byte under the ceiling must refuse");
    assert_eq!(err, OabError::SnapshotTooLarge);
}

#[test]
fn oversized_field_is_refused_before_the_payload_is_built() {
    // A bounded record COUNT does not bound the BYTES: one hostile 1 MiB
    // display name must be rejected by the size guard, not allocated into a
    // payload. The guard computes the size first and returns before
    // `Vec::with_capacity`.
    let rec = OabRecordOwned {
        rdn: "/cn=x".to_string(),
        smtp: "x@example.com".to_string(),
        display_name: "x".repeat(1024 * 1024),
        alias: "x".to_string(),
    };
    let err = super::build_oab_from_records_bounded(std::slice::from_ref(&rec), 1024)
        .expect_err("oversized output must be refused");
    assert_eq!(err, OabError::SnapshotTooLarge);
}

#[test]
fn oab_payload_size_uses_checked_arithmetic() {
    // Sanity-check the exact-size function on a known record so the ceiling
    // test above is meaningful (header 12 + fixed 34 + 4 NULs + string bytes).
    let rec = OabRecordOwned {
        rdn: "R".to_string(),
        smtp: "S".to_string(),
        display_name: "D".to_string(),
        alias: "A".to_string(),
    };
    assert_eq!(
        super::oab_payload_size(std::slice::from_ref(&rec)),
        Some(12 + 34 + 4 + 4)
    );
    assert_eq!(super::oab_payload_size(&[]), Some(12));
}

#[test]
fn contacts_payload_size_matches_the_built_payload() {
    // The pre-clone size guard must be exact, or it would either reject a GAL
    // that fits or let an oversized one reach the cloning step. Cover the
    // field-derivation edge cases: empty display name, no `@`, empty local
    // part, and non-ASCII bytes (lowercasing must not change byte length).
    let mut empty_display = contact("bob@example.com");
    empty_display.display_name.clear();
    let mut unicode = contact("üser@example.com");
    unicode.display_name = "Ünïcode Nàme".to_string();
    let cases = vec![
        contact("alice@example.com"),
        empty_display,
        contact("no-at-sign"),
        contact("@empty-local"),
        unicode,
    ];
    let recs = super::normalise_records(&cases);
    assert_eq!(
        super::contacts_payload_size(&cases),
        super::oab_payload_size(&recs),
        "the allocation-free guard must equal the exact serialised size"
    );
}

#[tokio::test]
async fn duplicate_contacts_are_serialised_without_panic() {
    // Boundary: duplicate recipient rows are the backend's view; the gateway
    // must not panic or silently drop them. (Exchange GALs do not normally
    // contain duplicates, so no dedup is attempted.)
    let contacts = vec![contact("dup@example.com"), contact("dup@example.com")];
    let snapshot = resolve_from_directory(
        directory(vec![FakeOutcome::Contacts(contacts)]),
        &OabCache::new(),
    )
    .await
    .expect("duplicate rows are not an error");
    assert_eq!(record_count(&snapshot), 2);
}

/// A directory whose reads block until the test releases them, so two
/// refreshes can be made to COMPLETE out of order deterministically.
struct GatedDirectory {
    next: Mutex<usize>,
    entered: std::sync::mpsc::Sender<usize>,
    gates: Mutex<Vec<Option<std::sync::mpsc::Receiver<()>>>>,
}

impl DirectoryLookup for GatedDirectory {
    fn search_blocking(
        &self,
        _query: &str,
        _limit: Option<usize>,
    ) -> Result<SearchResult, DirectoryError> {
        let idx = {
            let mut n = self.next.lock().expect("gated next");
            let idx = *n;
            *n = n.saturating_add(1);
            idx
        };
        let _ = self.entered.send(idx);
        let gate = self
            .gates
            .lock()
            .expect("gated gates")
            .get_mut(idx)
            .and_then(Option::take);
        if let Some(rx) = gate {
            let _ = rx.recv();
        }
        Ok(SearchResult {
            contacts: vec![contact(&format!("user{idx}@example.com"))],
            distribution_lists: Vec::new(),
            is_truncated: false,
            total_estimate: 1,
        })
    }

    fn resolve_email_blocking(&self, _email: &str) -> Result<Option<Contact>, DirectoryError> {
        Ok(None)
    }

    fn expand_dl_blocking(&self, _email: &str) -> Result<Vec<Contact>, DirectoryError> {
        Ok(Vec::new())
    }

    fn is_available(&self) -> bool {
        true
    }
}

/// A refresh that STARTED earlier but FINISHED later must not overwrite the
/// snapshot adopted by a newer refresh. This is a deterministic interleaving
/// (gated directory), not a stress loop.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn older_started_oab_refresh_never_overwrites_a_newer_one() {
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (gate0_tx, gate0_rx) = std::sync::mpsc::channel();
    let (gate1_tx, gate1_rx) = std::sync::mpsc::channel();
    let dir = Arc::new(GatedDirectory {
        next: Mutex::new(0),
        entered: entered_tx,
        gates: Mutex::new(vec![Some(gate0_rx), Some(gate1_rx)]),
    });
    let cache = Arc::new(OabCache::new());

    let first_dir = dir.clone();
    let first_cache = cache.clone();
    let first = tokio::spawn(async move {
        resolve_from_directory(Some(first_dir as Arc<dyn DirectoryLookup>), &first_cache).await
    });
    assert_eq!(
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("first read entered"),
        0,
        "the first-started refresh must reach the directory first"
    );

    let second_dir = dir.clone();
    let second_cache = cache.clone();
    let second = tokio::spawn(async move {
        resolve_from_directory(Some(second_dir as Arc<dyn DirectoryLookup>), &second_cache).await
    });
    assert_eq!(
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("second read entered"),
        1
    );

    // The NEWER refresh completes first and is adopted.
    gate1_tx.send(()).expect("release newer");
    let newer = second
        .await
        .expect("join newer")
        .expect("newer snapshot adopted");
    assert_eq!(record_count(&newer), 1);

    // The OLDER refresh now completes; it must serve the newer snapshot.
    gate0_tx.send(()).expect("release older");
    let older = first
        .await
        .expect("join older")
        .expect("older read returns a snapshot");
    assert_eq!(
        older.content_version, newer.content_version,
        "an earlier-started refresh must not replace the newer snapshot"
    );
    assert_eq!(older.etag, newer.etag);
    assert_eq!(cache.cached_version(), Some(newer.content_version));
}

fn manifest_field(xml: &str, tag: &str) -> String {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open).expect("field open") + open.len();
    let rest = &xml[start..];
    let end = rest.find(&close).expect("field close");
    rest[..end].to_string()
}

/// A manifest must name an IMMUTABLE data file: after another poll adopts a
/// newer GAL, fetching the version the first manifest advertised must still
/// return the exact bytes (and ETag) that manifest's Size/Hash describe.
#[tokio::test]
async fn manifest_and_versioned_data_file_stay_one_snapshot() {
    let first_contacts = vec![contact("a@example.com")];
    let second_contacts = vec![contact("a@example.com"), contact("b@example.com")];
    let fake = FakeDirectory::new(vec![
        FakeOutcome::Contacts(first_contacts),
        FakeOutcome::Contacts(second_contacts),
    ]);

    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .expect("storage");
    storage.init_schema().await.expect("schema");
    let cfg = crate::config::Config {
        hmac_secret: secrecy::SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let mut state = crate::models::AppState::new(cfg, Arc::new(storage));
    state.directory = Some(fake.clone() as Arc<dyn DirectoryLookup>);
    let state = Arc::new(state);

    let headers = axum::http::HeaderMap::new();
    let manifest = super::serve_manifest(&state, &headers).await;
    assert_eq!(manifest.status(), StatusCode::OK);
    let body = axum::body::to_bytes(manifest.into_body(), usize::MAX)
        .await
        .expect("manifest body");
    let xml = String::from_utf8(body.to_vec()).expect("manifest utf8");
    let name = manifest_field(&xml, "Name");
    let version: u64 = manifest_field(&xml, "ContentVersion")
        .parse()
        .expect("version");
    let size: usize = manifest_field(&xml, "Size").parse().expect("size");
    let hash = manifest_field(&xml, "Hash");
    assert_eq!(
        name,
        format!("oab-{version}-{hash}.oab"),
        "the manifest must pin the data file to its content version AND payload digest"
    );

    // Another poll adopts a NEWER GAL, evicting the first from `current`.
    let newer = resolve_from_directory(state.directory.clone(), &state.oab_cache)
        .await
        .expect("second read succeeds");
    assert_ne!(newer.content_version, version);
    assert_eq!(
        state.oab_cache.cached_version(),
        Some(newer.content_version)
    );

    // The client still downloads the version its manifest named.
    let data = super::serve_data_file_version(&state, version, &hash, &headers).await;
    assert_eq!(data.status(), StatusCode::OK);
    assert_eq!(
        data.headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok()),
        Some(size.to_string().as_str()),
        "Content-Length must equal the manifest's Size"
    );
    assert_eq!(
        data.headers()
            .get(header::ETAG)
            .and_then(|v| v.to_str().ok()),
        Some(format!("\"{hash}\"").as_str()),
        "ETag must equal the manifest's Hash"
    );
    let body = axum::body::to_bytes(data.into_body(), usize::MAX)
        .await
        .expect("data body");
    assert_eq!(body.len(), size);
}

/// A client that cached an old manifest requests a version the cache no longer
/// retains: the REAL handler must answer a retryable 503 (re-read the
/// manifest), never another snapshot's bytes. Driving the handler (not
/// `oab_unavailable_response`) is what proves the evicted-version path is
/// wired.
#[tokio::test]
async fn versioned_data_file_for_an_evicted_snapshot_is_retryable() {
    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .expect("storage");
    storage.init_schema().await.expect("schema");
    let cfg = crate::config::Config {
        hmac_secret: secrecy::SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = crate::models::AppState::new(cfg, Arc::new(storage));

    let evicted = state.oab_cache.adopt(1, vec![1, 2, 3]);
    let digest = evicted.etag.trim_matches('"').to_string();
    // Push the first snapshot out of the retained history (a changed payload
    // per adopt, so each one advances the version).
    for i in 0..(super::OAB_SNAPSHOT_HISTORY_ENTRIES + 2) {
        state.oab_cache.adopt(2 + i as u64, vec![i as u8; 8]);
    }

    let resp = super::serve_data_file_version(
        &state,
        evicted.content_version,
        &digest,
        &axum::http::HeaderMap::new(),
    )
    .await;
    assert_eq!(
        resp.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "an evicted version must be a retryable 503"
    );
    assert_eq!(
        resp.headers()
            .get(axum::http::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok()),
        Some("300"),
        "the client must be told when to retry"
    );
}

/// A version REUSED by a restarted process must never serve different bytes:
/// the data-file identity is the version AND the payload digest, so a stale URL
/// whose digest no longer matches the retained snapshot answers
/// `SnapshotExpired` (503, retry the manifest) instead of a mismatched body the
/// client would validate and discard.
#[tokio::test]
async fn a_reused_version_with_a_different_digest_is_snapshot_expired() {
    let cache = OabCache::new();
    let snapshot = cache.adopt(1, vec![1, 2, 3]);
    let digest = snapshot.etag.trim_matches('"').to_string();
    assert!(
        cache
            .snapshot_for_version(snapshot.content_version, &digest)
            .is_some()
    );
    assert!(
        cache
            .snapshot_for_version(snapshot.content_version, &"f".repeat(64))
            .is_none(),
        "a version must not resolve to a payload with a different digest"
    );
}

// ---------------------------------------------------------------------------
// Mutation-testing follow-up (A4): these pin the exact behaviour of the
// `OabCache::adopt` guard conditions, the error strings and the handler
// surface, so the corresponding mutants are caught rather than surviving.
// ---------------------------------------------------------------------------

#[test]
fn oab_error_strings_are_exact() {
    assert_eq!(
        OabError::DirectoryUnavailable.as_str(),
        "directory unavailable"
    );
    assert_eq!(
        OabError::DirectoryTooLarge.as_str(),
        "directory too large for one OAB"
    );
    assert_eq!(
        OabError::SnapshotTooLarge.as_str(),
        "OAB payload exceeds the size ceiling"
    );
    assert_eq!(
        OabError::SnapshotExpired.as_str(),
        "OAB snapshot expired from the cache"
    );
}

/// A refresh with the SAME start ticket as the last adopted one is still
/// adopted when its payload changed: the stale-read guard is strictly `seq <
/// last_adopted_seq`, not `<=`.
#[test]
fn adopt_with_the_same_start_ticket_accepts_a_changed_payload() {
    let cache = OabCache::new();
    let first = cache.adopt(1, vec![1, 2, 3]);
    let second = cache.adopt(1, vec![4, 5, 6]);
    assert_ne!(
        second.content_version, first.content_version,
        "a same-ticket refresh with a changed payload must be adopted"
    );
    assert_eq!(second.payload.as_ref(), [4u8, 5, 6].as_slice());
    assert_eq!(cache.cached_version(), Some(second.content_version));
}

/// The snapshot history is trimmed to the entry cap even when the byte budget
/// is nowhere near its ceiling (exercises the `len > ENTRIES` term and the
/// `||` between the two terms). Enough payloads are adopted that the history
/// would exceed the cap by more than one entry if the trim were skipped.
#[test]
fn history_is_trimmed_to_the_entry_cap() {
    let cache = OabCache::new();
    for i in 0..12u8 {
        cache.adopt(u64::from(i) + 1, vec![i, i, i]);
    }
    let guard = cache.state.lock();
    assert_eq!(
        guard.history.len(),
        super::OAB_SNAPSHOT_HISTORY_ENTRIES,
        "history must be trimmed to the entry cap"
    );
}

/// The history is trimmed at the BYTE budget: nine 8 MiB payloads leave eight
/// retained entries totalling exactly the 64 MiB ceiling, which the `>`
/// comparison keeps (a `>=` or `==` mutant would wrongly drop one).
#[test]
fn history_is_trimmed_at_the_byte_budget() {
    const PER_PAYLOAD: usize = 8 * 1024 * 1024;
    let cache = OabCache::new();
    for i in 0..9u8 {
        cache.adopt(u64::from(i) + 1, vec![i; PER_PAYLOAD]);
    }
    let guard = cache.state.lock();
    assert_eq!(
        guard.history.len(),
        super::OAB_SNAPSHOT_HISTORY_ENTRIES,
        "an exactly-full byte budget must not trim an entry"
    );
    let bytes: usize = guard.history.iter().map(|s| s.payload.len()).sum();
    assert_eq!(
        bytes,
        super::OAB_SNAPSHOT_HISTORY_BYTES,
        "the retained history must sit exactly at the byte ceiling"
    );
}

/// The byte-budget trim must fire ONE BYTE past the ceiling while the entry
/// count is still legal — the exactly-at-the-ceiling case above never makes the
/// byte predicate true, so removing it would leave that test green.
#[test]
fn history_is_trimmed_one_byte_past_the_byte_budget() {
    const PER: usize = 8 * 1024 * 1024;
    let cache = OabCache::new();
    // History holds the PREVIOUS snapshots: seven full-size payloads plus one
    // one-byte-larger payload is 64 MiB + 1 across 8 entries (the entry cap).
    for i in 0..7u8 {
        cache.adopt(u64::from(i) + 1, vec![i; PER]);
    }
    cache.adopt(8, vec![7u8; PER + 1]);
    let current = cache.adopt(9, vec![8u8; PER]);
    assert_eq!(current.payload.len(), PER, "the current snapshot survives");

    let guard = cache.state.lock();
    let bytes: usize = guard.history.iter().map(|s| s.payload.len()).sum();
    assert!(
        bytes <= super::OAB_SNAPSHOT_HISTORY_BYTES,
        "retained history {bytes} exceeds the {} ceiling",
        super::OAB_SNAPSHOT_HISTORY_BYTES
    );
    assert!(
        guard.history.len() < super::OAB_SNAPSHOT_HISTORY_ENTRIES,
        "the byte predicate must have trimmed an entry"
    );
    assert!(
        !guard
            .history
            .iter()
            .any(|s| s.payload.first() == Some(&0u8)),
        "the OLDEST version is the one evicted"
    );
}

/// The handler rejects an unknown OAB virtual-directory GUID with 404 before
/// any authentication, so a probe of `/OAB/anything/...` is not confirmed.
#[tokio::test]
async fn handle_oab_rejects_an_unknown_guid_with_404() {
    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .expect("storage");
    storage.init_schema().await.expect("schema");
    let cfg = crate::config::Config {
        hmac_secret: secrecy::SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = Arc::new(crate::models::AppState::new(cfg, Arc::new(storage)));
    let resp = super::handle_oab(
        axum::extract::State(state),
        "not-the-oab-guid".to_string(),
        "oab.xml".to_string(),
        axum::http::HeaderMap::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

/// The manifest validator must move when the CONTENT VERSION moves, even for
/// byte-identical GAL bytes: the manifest body names an immutable
/// `oab-<version>-<digest>.oab`, so a restart (same bytes, new version) that
/// answered 304 would leave the client pinned to a data URL the cache no
/// longer serves. `<Hash>` stays the payload digest.
/// Mutation caught: validating the manifest with the payload ETag alone.
#[tokio::test]
async fn manifest_etag_moves_with_the_content_version() {
    let make = |version: u64| {
        let payload = bytes::Bytes::from_static(b"identical");
        super::OabSnapshot {
            etag: super::payload_etag(&payload),
            payload,
            content_version: version,
        }
    };
    let snapshot_a = make(7);
    let snapshot_b = make(8);
    assert_eq!(
        snapshot_a.etag, snapshot_b.etag,
        "the payloads are byte-identical, so the payload ETags match"
    );
    assert_ne!(
        super::manifest_etag(&snapshot_a),
        super::manifest_etag(&snapshot_b),
        "a new content version must produce a new manifest validator"
    );
    assert_eq!(
        super::manifest_etag(&snapshot_a),
        super::manifest_etag(&snapshot_a),
        "an unchanged snapshot keeps a stable validator (so a poll gets 304)"
    );
}

/// The REAL handler must revalidate with the version-aware validator: an old
/// manifest ETag (same payload, earlier version) gets a 200 naming the CURRENT
/// versioned data file, and the current ETag gets a 304. A pure-function test
/// alone cannot catch `serve_manifest` regressing to the payload ETag.
/// Mutation caught: `serve_manifest` validating with `snapshot.etag`.
#[tokio::test]
async fn serve_manifest_revalidates_with_the_version_aware_etag() {
    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .expect("storage");
    storage.init_schema().await.expect("schema");
    let cfg = crate::config::Config {
        hmac_secret: secrecy::SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = crate::models::AppState::new(cfg, Arc::new(storage));

    let snapshot_a = state.oab_cache.adopt(1, b"identical".to_vec());
    let _snapshot_b = state.oab_cache.adopt(2, b"changed".to_vec());
    let snapshot_c = state.oab_cache.adopt(3, b"identical".to_vec());
    assert_eq!(
        snapshot_a.etag, snapshot_c.etag,
        "the payloads are byte-identical, so the payload ETags match"
    );
    let old_etag = super::manifest_etag(&snapshot_a);
    let current_etag = super::manifest_etag(&snapshot_c);
    assert_ne!(old_etag, current_etag);

    // The OLD validator must NOT 304 (it would pin the client to an obsolete
    // data URL); it must serve a manifest naming the CURRENT versioned file.
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        axum::http::header::IF_NONE_MATCH,
        old_etag.parse().expect("etag header"),
    );
    let resp = super::serve_manifest(&state, &headers).await;
    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "an old manifest validator must revalidate to the current manifest"
    );
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("manifest body");
    let body = String::from_utf8(body.to_vec()).expect("utf8");
    assert!(
        body.contains(&format!("oab-{}-", snapshot_c.content_version)),
        "the current versioned file must be advertised: {body}"
    );

    // The CURRENT validator gets a 304.
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        axum::http::header::IF_NONE_MATCH,
        current_etag.parse().expect("etag header"),
    );
    let resp = super::serve_manifest(&state, &headers).await;
    assert_eq!(
        resp.status(),
        StatusCode::NOT_MODIFIED,
        "the current validator must answer 304"
    );
}

proptest::proptest! {
    #[test]
    fn range_parser_never_panics(header in "[ -~]{0,48}", total in 0u64..=u32::MAX as u64) {
        let _ = parse_single_range(&header, total);
    }
}
