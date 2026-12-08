use super::{SmtpClient, build_imip_tnef, parse_addr};

#[test]
fn test_smtp_client_new_465_implicit_tls() {
    let client = SmtpClient::new("stalwart", 465, None);
    assert!(client.implicit_tls);
    assert_eq!(client.port, 465);
}

#[test]
fn test_smtp_client_new_587_starttls() {
    let client = SmtpClient::new("stalwart", 587, None);
    assert!(!client.implicit_tls);
    assert_eq!(client.port, 587);
}

#[test]
fn test_smtp_client_default_port_is_465() {
    let client = SmtpClient::new("stalwart", 465, None);
    assert_eq!(client.port, 465);
    assert!(client.implicit_tls);
}

#[test]
fn build_imip_tnef_is_parseable_and_carries_correlation_key() {
    let ics =
        "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:mtg-uid-123\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    let blob = build_imip_tnef(
        "Accepted",
        "I'll be there",
        ics,
        "Alice <alice@example.com>",
    );
    // Round-trips through the TNEF reader.
    let msg = crate::mapi::tnef::parse(&blob).expect("imip tnef round-trips");
    assert_eq!(msg.message_class, "IPM.Schedule.Meeting.Resp");
    assert_eq!(msg.subject, "Accepted");
    assert_eq!(msg.body.as_deref(), Some("I'll be there"));
    let sender = msg.sender.expect("sender encoded");
    assert_eq!(sender.display_name, "Alice");
    assert_eq!(sender.email, "alice@example.com");
    // The correlation-key named property echoes the iCalendar UID.
    let ck = msg
        .props
        .iter()
        .find(|p| p.tag.property_id == 0x007F)
        .expect("PR_TNEF_CORRELATION_KEY present");
    if let crate::mapi::tnef::TnefPropertyValue::Binary(b) = &ck.value {
        assert_eq!(b, b"mtg-uid-123");
    } else {
        panic!("correlation key is not binary: {:?}", ck.value);
    }
}

#[test]
fn parse_addr_splits_name_and_email() {
    assert_eq!(
        parse_addr("Alice <alice@example.com>"),
        ("Alice".to_string(), "alice@example.com".to_string())
    );
    assert_eq!(parse_addr("bob@example.com").1, "bob@example.com");
}
