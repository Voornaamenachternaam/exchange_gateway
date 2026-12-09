use super::{
    OAB_VERSION_3, OabRecordOwned, build_oab_from_records, email_local_part, empty_oab,
    etag_matches, http_date, parse_single_range, synth_dn,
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
    // layout. The fixed B2 record header written by `build_oab_from_records`
    // is 7×u32 + 2×u8 = 30 bytes, in this exact order:
    //   oRDN, oDetails, cbDetails, bDispType, bObjType, oSmtp, oDispName,
    //   oAlias, oLocation, oSurname
    // (see MS-OXOAB §3.2.2). The variable-length details blob follows
    // immediately at offset 30, holding NUL-terminated: DN, SMTP, Disp,
    // Alias. Re-derive each offset from the actual bytes.
    let rec = OabRecordOwned {
        rdn: "/cn=x".to_string(),          // 5 bytes + NUL ⇒ ends at offset 6
        smtp: "a@b.com".to_string(),       // 7 bytes + NUL ⇒ ends 14
        display_name: "Alice".to_string(), // 5 + NUL ⇒ 6
        alias: "alice".to_string(),        // 5 + NUL ⇒ 6
    };
    let out = build_oab_from_records(&[rec]);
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
    use super::data_file_response;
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
    let full = data_file_response(payload.clone(), &HeaderMap::new());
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
    let empty = data_file_response(Vec::new(), &HeaderMap::new());
    assert_eq!(empty.status(), StatusCode::OK);
    assert_eq!(header_str(&empty, header::CONTENT_LENGTH), Some("0"));
    let body = to_bytes(empty.into_body(), usize::MAX).await.expect("body");
    assert!(body.is_empty());

    // Normal range `bytes=2-5`.
    let mut h = HeaderMap::new();
    h.insert(header::RANGE, HeaderValue::from_static("bytes=2-5"));
    let r = data_file_response(payload.clone(), &h);
    assert_eq!(r.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(header_str(&r, header::CONTENT_RANGE), Some("bytes 2-5/16"));
    assert_eq!(header_str(&r, header::CONTENT_LENGTH), Some("4"));
    let body = to_bytes(r.into_body(), usize::MAX).await.expect("body");
    assert_eq!(&body[..], b"2345");

    // Suffix range `bytes=-3` (last 3 bytes).
    let mut h = HeaderMap::new();
    h.insert(header::RANGE, HeaderValue::from_static("bytes=-3"));
    let r = data_file_response(payload.clone(), &h);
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
    let r = data_file_response(payload.clone(), &h);
    assert_eq!(r.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        header_str(&r, header::CONTENT_RANGE),
        Some("bytes 14-15/16")
    );

    // Unsatisfiable range falls back to the whole file (200), never a panic.
    let mut h = HeaderMap::new();
    h.insert(header::RANGE, HeaderValue::from_static("bytes=16-20"));
    let r = data_file_response(payload.clone(), &h);
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(header_str(&r, header::CONTENT_LENGTH), Some("16"));

    // Empty file with any Range is unsatisfiable -> 200 + empty body.
    let mut h = HeaderMap::new();
    h.insert(header::RANGE, HeaderValue::from_static("bytes=0-"));
    let r = data_file_response(Vec::new(), &h);
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(header_str(&r, header::CONTENT_LENGTH), Some("0"));

    // Conditional GET: a matching If-None-Match yields 304 with no body.
    let etag = super::payload_etag(&payload);
    let mut h = HeaderMap::new();
    h.insert(
        header::IF_NONE_MATCH,
        HeaderValue::from_str(&etag).expect("etag is a valid header value"),
    );
    let r = data_file_response(payload.clone(), &h);
    assert_eq!(r.status(), StatusCode::NOT_MODIFIED);
    let body = to_bytes(r.into_body(), usize::MAX).await.expect("body");
    assert!(body.is_empty());

    // A stale If-None-Match still serves the file.
    let mut h = HeaderMap::new();
    h.insert(header::IF_NONE_MATCH, HeaderValue::from_static("\"stale\""));
    let r = data_file_response(payload, &h);
    assert_eq!(r.status(), StatusCode::OK);
}

fn header_str(resp: &super::Response, name: axum::http::header::HeaderName) -> Option<&str> {
    resp.headers().get(name).and_then(|v| v.to_str().ok())
}
