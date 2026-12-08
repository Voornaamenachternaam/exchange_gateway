use super::{
    AddressBookRpc, HeaderMap, HeaderValue, MAX_MAPI_BODY_BYTES, MapiRequestType, MapiResponse,
    ResponseCode, RpcKind, parse_request, parse_request_with_limit, response_code_table,
    valid_request_id,
};

#[test]
fn parse_request_type_exact_match() {
    assert_eq!(
        MapiRequestType::parse("Connect"),
        Some(MapiRequestType::Connect)
    );
    assert_eq!(MapiRequestType::parse("PING"), Some(MapiRequestType::Ping));
    // Case-sensitive per the spec table.
    assert_eq!(MapiRequestType::parse("connect"), None);
    assert_eq!(MapiRequestType::parse("ping"), None);
    assert_eq!(MapiRequestType::parse("garbage"), None);
}

#[test]
fn request_id_validation() {
    assert!(valid_request_id(
        "{E2EA6C1C-E61B-49E9-9CFB-38184F907552}:123456"
    ));
    assert!(!valid_request_id("no-colon"));
    assert!(!valid_request_id("guid:"));
    assert!(!valid_request_id(":123"));
    assert!(!valid_request_id("guid:abc")); // non-digit counter
}

#[test]
fn address_book_rpcs_recognised_for_dispatch() {
    // The transport recognises every NSPI request type the gateway serves
    // so it dispatches to `mapi::nspi` rather than rejecting with a missing
    // handler. Mailbox verbs and garbage are NOT accepted here.
    assert_eq!(AddressBookRpc::parse("Bind"), Some(AddressBookRpc::Bind));
    assert_eq!(
        AddressBookRpc::parse(" ResolveNames "),
        Some(AddressBookRpc::ResolveNames)
    );
    assert_eq!(
        AddressBookRpc::parse("QueryRows"),
        Some(AddressBookRpc::QueryRows)
    );
    assert_eq!(AddressBookRpc::parse("connect"), None);
    assert_eq!(AddressBookRpc::parse("Bogus"), None);
    // Legacy spellings collapse to the canonical RPC.
    assert_eq!(
        AddressBookRpc::parse("DnToMId"),
        Some(AddressBookRpc::DnToMinId)
    );
    assert_eq!(
        AddressBookRpc::parse("DNToMId"),
        Some(AddressBookRpc::DnToMinId)
    );
}

#[test]
fn address_book_rpc_as_str_round_trips_through_parse() {
    // The wire-identical string `as_str` returns MUST be re-accepted by
    // `parse` (so a diagnostic/echo round-trip never produces a renamed
    // verb the client cannot match). Catches the `CompareMIds`/
    // `CompareMIDs` echo-mismatch class of bug.
    const ALL: &[AddressBookRpc] = &[
        AddressBookRpc::Bind,
        AddressBookRpc::Unbind,
        AddressBookRpc::CompareMIds,
        AddressBookRpc::DnToMinId,
        AddressBookRpc::GetMatches,
        AddressBookRpc::GetPropList,
        AddressBookRpc::GetProps,
        AddressBookRpc::GetSpecialTable,
        AddressBookRpc::GetTemplateInfo,
        AddressBookRpc::ModLinkAtt,
        AddressBookRpc::ModProps,
        AddressBookRpc::QueryColumns,
        AddressBookRpc::QueryRows,
        AddressBookRpc::ResolveNames,
        AddressBookRpc::ResortRestriction,
        AddressBookRpc::SeekEntries,
        AddressBookRpc::UpdateStat,
        AddressBookRpc::GetMailboxUrl,
        AddressBookRpc::GetAddressBookUrl,
    ];
    for rpc in ALL {
        let s = rpc.as_str();
        assert_eq!(
            AddressBookRpc::parse(s),
            Some(*rpc),
            "as_str()=\"{}\" did not round-trip through parse()",
            s
        );
    }
}

fn headers_with(ct: &str, rt: &str, rid: &str) -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert("content-type", HeaderValue::from_str(ct).unwrap());
    h.insert("x-requesttype", HeaderValue::from_str(rt).unwrap());
    h.insert("x-requestid", HeaderValue::from_str(rid).unwrap());
    h
}

#[test]
fn parse_request_happy_path() {
    let h = headers_with("application/mapi-http", "Connect", "{GUID}:1");
    let req = parse_request(&h, Vec::new(), true).expect("parse");
    assert_eq!(req.kind, RpcKind::Mailbox(MapiRequestType::Connect));
    assert_eq!(req.request_id, "{GUID}:1");
    assert!(req.client_application.is_none());
    assert!(req.client_info.is_none());
}

#[test]
fn parse_request_missing_header() {
    let mut h = HeaderMap::new();
    h.insert(
        "content-type",
        HeaderValue::from_static("application/mapi-http"),
    );
    // no X-RequestType
    h.insert("x-requestid", HeaderValue::from_static("{GUID}:1"));
    let err = parse_request(&h, Vec::new(), true).unwrap_err();
    assert_eq!(err.to_response_code(), ResponseCode::MissingHeader);
}

#[test]
fn parse_request_wrong_content_type() {
    let h = headers_with("text/xml", "Connect", "{GUID}:1");
    let err = parse_request(&h, Vec::new(), true).unwrap_err();
    assert_eq!(err.to_response_code(), ResponseCode::InvalidHeader);
}

#[test]
fn parse_request_content_type_with_parameters() {
    let h = headers_with(
        "application/mapi-http; charset=utf-8",
        "Connect",
        "{GUID}:1",
    );
    parse_request(&h, Vec::new(), true).expect("content-type params tolerated");
}

#[test]
fn parse_request_address_book_rpc_accepted_and_dispatched() {
    // Address-book RPCs (Bind/QueryRows/ResolveNames/…) are now served by
    // the NSPI dispatcher (`mapi::nspi`) over the operator-configured
    // directory (audit gap §2d). At the transport layer they parse to a
    // `RpcKind::AddressBook(<rpc>)` so the router can dispatch them to the
    // `/mapi/nspi` surface rather than rejecting them as an unknown verb.
    let h = headers_with("application/mapi-http", "Bind", "{GUID}:1");
    let req = parse_request(&h, Vec::new(), true).expect("Bind accepts at transport");
    match req.kind {
        RpcKind::AddressBook(AddressBookRpc::Bind) => {}
        other => panic!("expected AddressBook(Bind), got {other:?}"),
    }

    let h = headers_with("application/mapi-http", "ResolveNames", "{GUID}:2");
    let req = parse_request(&h, Vec::new(), true).expect("ResolveNames accepts");
    assert_eq!(req.kind, RpcKind::AddressBook(AddressBookRpc::ResolveNames));

    // Legacy spellings round-trip to the canonical RPC.
    let h = headers_with("application/mapi-http", "DnToMId", "{GUID}:3");
    let req = parse_request(&h, Vec::new(), true).expect("DnToMId becomes DnToMinId");
    assert_eq!(req.kind, RpcKind::AddressBook(AddressBookRpc::DnToMinId));
}

#[test]
fn parse_request_unknown_verb_still_rejected() {
    // A verb that is neither a mailbox RPC nor a recognised address-book
    // RPC is rejected at the transport layer with InvalidHeader (code 4).
    let h = headers_with("application/mapi-http", "Bogus", "{GUID}:1");
    let err = parse_request(&h, Vec::new(), true).unwrap_err();
    assert_eq!(err.to_response_code(), ResponseCode::InvalidHeader);
}

#[test]
fn parse_request_endpoint_disabled() {
    let h = headers_with("application/mapi-http", "Connect", "{GUID}:1");
    let err = parse_request(&h, Vec::new(), false).unwrap_err();
    assert_eq!(err.to_response_code(), ResponseCode::EndpointDisabled);
}

#[test]
fn parse_request_body_too_large() {
    let h = headers_with("application/mapi-http", "Connect", "{GUID}:1");
    let big = vec![0u8; MAX_MAPI_BODY_BYTES + 1];
    let err = parse_request(&h, big, true).unwrap_err();
    assert_eq!(err.to_response_code(), ResponseCode::TooLarge);
}

#[test]
fn parse_request_with_limit_honours_the_deployment_ceiling() {
    let h = headers_with("application/mapi-http", "Connect", "{GUID}:1");
    // A body that fits the configured ceiling is not rejected for size
    // (it may parse, or fail later on framing — never `TooLarge`).
    if let Err(err) = parse_request_with_limit(&h, vec![0u8; 32], true, 32) {
        assert_ne!(err.to_response_code(), ResponseCode::TooLarge);
    }
    let err = parse_request_with_limit(&h, vec![0u8; 32], true, 31).unwrap_err();
    assert_eq!(err.to_response_code(), ResponseCode::TooLarge);
}

#[test]
fn response_codes_are_distinct_and_complete() {
    let tbl = response_code_table();
    // All 19 codes are present and labelled.
    for n in 0u8..=18 {
        assert!(tbl.contains_key(&n), "code {n} missing");
    }
    assert_eq!(tbl.len(), 19);
}

#[test]
fn success_response_framing_includes_two_leading_crlfs() {
    let r = MapiResponse::success("{G}:1".into(), "Connect", None, b"payload".to_vec());
    let (_status, _h, _ct, body) = r.render();
    assert_eq!(&body[..4], b"\r\n\r\n");
    assert_eq!(&body[4..], b"payload");
}

#[test]
fn error_response_framing_emits_label() {
    let r = MapiResponse::error(ResponseCode::InvalidHeader, "{G}:1".into());
    let (_status, headers, _ct, body) = r.render();
    assert_eq!(
        headers.get("x-responsecode").unwrap().to_str().unwrap(),
        "4"
    );
    assert!(body.ends_with(b"invalid header"));
}

proptest::proptest! {
    #[test]
    fn request_id_roundtrip(counter in 0u64..u64::MAX) {
        let s = format!("{{E2EA6C1C-E61B-49E9-9CFB-38184F907552}}:{counter}");
        proptest::prop_assert!(valid_request_id(&s));
    }

    #[test]
    fn response_code_serialize_roundtrips(code in 0u8..18u8) {
        // Every code in range has a label; build the canonical map and
        // ensure the table lookup never misses.
        let tbl = response_code_table();
        proptest::prop_assert!(tbl.contains_key(&code));
    }
}
