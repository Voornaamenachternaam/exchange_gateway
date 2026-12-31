use super::{
    EasEmailMutation, EasEmailMutationResult, EwsMessage, HashMap, JmapEmail, MessageDisposition,
    apply_eas_email_mutations, contains_ci_unfolded, eas_collection_id_to_mailbox_role,
    eas_email_folders_xml, eas_folder_type, email_server_id_from_jmap_id,
    email_server_id_from_send_result, ews_message_xml_upper_bound, extract_jmap_body,
    inject_collection_responses, is_eas_email_collection_id, is_email_server_id,
    jmap_id_from_email_server_id, mime_header_id_list, parse_eas_email_flag_patch,
    parse_eas_email_mutations, parse_eas_sendmail, parse_ews_message, parse_mime_for_send,
    render_eas_email_mutation_responses, render_ews_message_item_xml,
    render_jmap_email_as_eas_application_data, render_jmap_email_as_ews_message,
    render_jmap_email_as_ews_message_with_mime, rewrite_mime_headers, unescape_xml_text,
};

#[test]
fn contains_ci_unfolded_matches_across_folding_and_case() {
    assert!(contains_ci_unfolded(
        b"Content-Type: application/pkcs7-mime; smime-type=signed-data",
        b"pkcs7"
    ));
    assert!(contains_ci_unfolded(
        b"Content-Type: Application/X-PKCS7-MIME",
        b"pkcs7"
    ));
    assert!(contains_ci_unfolded(
        b"Content-Type: multipart/\r\n signed;\r\n\tboundary=\"x\"",
        b"multipart/signed"
    ));
    assert!(contains_ci_unfolded(
        b"Content-Type: Multipart/ Signed",
        b"multipart/signed"
    ));
    assert!(!contains_ci_unfolded(
        b"Content-Type: text/plain\r\n\r\nhello",
        b"pkcs7"
    ));
    assert!(!contains_ci_unfolded(b"", b"pkcs7"));
}

#[test]
fn test_parse_ews_message_basic() {
    let xml = r#"
        <t:Message>
            <t:Subject>Test Email</t:Subject>
            <t:Body BodyType="Text">Hello World</t:Body>
            <t:ToRecipients>
                <t:Mailbox><t:EmailAddress>user@example.com</t:EmailAddress></t:Mailbox>
            </t:ToRecipients>
            <t:Importance>Normal</t:Importance>
        </t:Message>"#;

    let msg = parse_ews_message(xml).expect("Should parse message");
    assert_eq!(msg.subject, "Test Email");
    assert_eq!(msg.body, "Hello World");
    assert_eq!(msg.body_type, "Text");
    assert_eq!(msg.to_recipients, vec!["user@example.com"]);
    assert_eq!(msg.importance, "Normal");
}

#[test]
fn test_parse_ews_message_with_cc_bcc() {
    let xml = r#"
        <t:Message>
            <t:Subject>Multi-recipient</t:Subject>
            <t:ToRecipients>
                <t:Mailbox><t:EmailAddress>to1@example.com</t:EmailAddress></t:Mailbox>
                <t:Mailbox><t:EmailAddress>to2@example.com</t:EmailAddress></t:Mailbox>
            </t:ToRecipients>
            <t:CcRecipients>
                <t:Mailbox><t:EmailAddress>cc@example.com</t:EmailAddress></t:Mailbox>
            </t:CcRecipients>
            <t:BccRecipients>
                <t:Mailbox><t:EmailAddress>bcc@example.com</t:EmailAddress></t:Mailbox>
            </t:BccRecipients>
        </t:Message>"#;

    let msg = parse_ews_message(xml).expect("Should parse message");
    assert_eq!(msg.to_recipients.len(), 2);
    assert_eq!(msg.cc_recipients.len(), 1);
    assert_eq!(msg.bcc_recipients.len(), 1);
}

#[test]
fn test_parse_ews_message_no_subject() {
    // Per RFC 5322 §3.6.5, Subject is optional. A missing <t:Subject>
    // must not cause parse_ews_message to return None — that would make
    // CreateItem fall through to calendar handling (silent misdispatch)
    // or SendItem return a false error.
    let xml = r#"
<t:Message>
    <t:Body BodyType="Text">No subject email</t:Body>
    <t:ToRecipients>
        <t:Mailbox><t:EmailAddress>user@example.com</t:EmailAddress></t:Mailbox>
    </t:ToRecipients>
</t:Message>"#;

    let msg = parse_ews_message(xml).expect("Should parse message without Subject");
    assert_eq!(msg.subject, "");
    assert_eq!(msg.body, "No subject email");
    assert_eq!(msg.to_recipients, vec!["user@example.com"]);
}

#[test]
fn test_message_disposition_parsing() {
    assert_eq!(
        MessageDisposition::parse("SaveOnly"),
        Some(MessageDisposition::SaveOnly)
    );
    assert_eq!(
        MessageDisposition::parse("SendOnly"),
        Some(MessageDisposition::SendOnly)
    );
    assert_eq!(
        MessageDisposition::parse("SendAndSaveCopy"),
        Some(MessageDisposition::SendAndSaveCopy)
    );
    assert_eq!(MessageDisposition::parse("Invalid"), None);
}

#[test]
fn test_render_ews_message_item_xml() {
    let msg = EwsMessage {
        subject: "Hello".to_string(),
        importance: "Normal".to_string(),
        ..Default::default()
    };
    let xml = render_ews_message_item_xml("id123", "ck456", &msg);
    assert!(xml.contains("id123"));
    assert!(xml.contains("ck456"));
    assert!(xml.contains("Hello"));
    assert!(xml.contains("<t:Message>"));
}

#[test]
fn render_ews_message_places_base64_mime_content_before_item_id() {
    let email = JmapEmail {
        subject: Some("With MIME".to_string()),
        ..Default::default()
    };
    let raw = b"From: a@example.com\r\nSubject: With MIME\r\n\r\nBody\r\n";
    let xml = render_jmap_email_as_ews_message_with_mime(&email, "em-1", "ck-1", Some(raw));
    let mime_start = xml.find("<t:MimeContent").expect("MimeContent element");
    let item_id = xml.find("<t:ItemId").expect("ItemId element");
    assert!(
        mime_start < item_id,
        "MimeContent must precede ItemId in MessageType: {xml}"
    );
    let encoded = {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.encode(raw)
    };
    assert!(xml.contains(&encoded));

    // Without MIME content the element is absent.
    let plain = render_jmap_email_as_ews_message(&email, "em-1", "ck-1");
    assert!(!plain.contains("MimeContent"));
}

fn html_only_email(html: &str) -> JmapEmail {
    let mut values = HashMap::new();
    values.insert(
        "html".to_string(),
        crate::jmap::JmapBodyValue {
            value: html.to_string(),
            is_encoding_problem: None,
            is_truncated: None,
        },
    );
    JmapEmail {
        subject: Some("html body".to_string()),
        body_values: Some(values),
        html_body: Some(vec![crate::jmap::JmapBodyPart {
            part_id: "html".to_string(),
            blob_id: None,
            size: None,
            content_type: Some("text/html".to_string()),
            charset: Some("utf-8".to_string()),
        }]),
        ..Default::default()
    }
}

#[test]
fn ews_html_body_is_sanitised_before_render() {
    let email = html_only_email(r#"<p onclick="alert(1)">Hi<script>alert(2)</script></p>"#);
    let xml = render_jmap_email_as_ews_message(&email, "em-1", "ck-1");
    // The sanitised body is XML-escaped as character data, so the client sees
    // "<p>Hi</p>" after XML decoding.
    assert!(xml.contains("&lt;p&gt;Hi&lt;/p&gt;"), "got {xml}");
    assert!(!xml.contains("onclick"), "got {xml}");
    assert!(!xml.contains("script"), "got {xml}");
    assert!(xml.contains(r#"<t:Body BodyType="HTML">"#), "got {xml}");
}

#[test]
fn ews_html_body_upper_bound_covers_the_sanitised_body() {
    // Attribute quoting grows the sanitised body relative to the stored value,
    // so the pre-render guard must count the filtered bytes it will emit.
    let email = html_only_email(r#"<a href=x>link</a>"#);
    let bound = ews_message_xml_upper_bound(&email, "em-1", "ck-1", 0);
    let actual = render_jmap_email_as_ews_message(&email, "em-1", "ck-1").len();
    assert!(bound >= actual, "upper bound {bound} must be >= {actual}");
}

#[test]
fn eas_html_body_is_sanitised_before_negotiation() {
    let email = html_only_email(r#"<p onclick="alert(1)">Hi<script>alert(2)</script></p>"#);
    let options = crate::eas_sync_options::EasSyncCollectionOptions {
        body_preferences: vec![crate::eas_sync_options::EasBodyPreference {
            body_type: 2,
            truncation_size: None,
            all_or_none: None,
            preview: Some(200),
        }],
        ..Default::default()
    };
    let xml = super::render_negotiated_eas_body(&email, &options, true);
    assert!(
        xml.contains("<AirSyncBase:Type>2</AirSyncBase:Type>"),
        "got {xml}"
    );
    assert!(xml.contains("&lt;p&gt;Hi&lt;/p&gt;"), "got {xml}");
    assert!(!xml.contains("onclick"), "got {xml}");
    assert!(!xml.contains("script"), "got {xml}");
}

#[test]
fn eas_html_body_that_sanitizes_empty_falls_back_to_plain() {
    let mut email = html_only_email("<script>alert(1)</script>");
    if let Some(values) = email.body_values.as_mut() {
        values.insert(
            "text".to_string(),
            crate::jmap::JmapBodyValue {
                value: "plain body".to_string(),
                is_encoding_problem: None,
                is_truncated: None,
            },
        );
    }
    email.text_body = Some(vec![crate::jmap::JmapBodyPart {
        part_id: "text".to_string(),
        blob_id: None,
        size: None,
        content_type: Some("text/plain".to_string()),
        charset: Some("utf-8".to_string()),
    }]);
    let options = crate::eas_sync_options::EasSyncCollectionOptions {
        body_preferences: vec![crate::eas_sync_options::EasBodyPreference {
            body_type: 2,
            truncation_size: None,
            all_or_none: None,
            preview: None,
        }],
        ..Default::default()
    };
    let xml = super::render_negotiated_eas_body(&email, &options, true);
    assert!(
        xml.contains("<AirSyncBase:Type>2</AirSyncBase:Type>"),
        "got {xml}"
    );
    assert!(xml.contains("plain body"), "got {xml}");
    assert!(!xml.contains("script"), "got {xml}");
}

#[test]
fn eas_estimated_data_size_uses_the_sanitized_html_length() {
    let raw = r#"<a href=x>link</a>"#;
    let mut email = html_only_email(raw);
    if let Some(parts) = email.html_body.as_mut()
        && let Some(part) = parts.first_mut()
    {
        part.size = Some(raw.len() as u64);
    }
    let options = crate::eas_sync_options::EasSyncCollectionOptions {
        body_preferences: vec![crate::eas_sync_options::EasBodyPreference {
            body_type: 2,
            truncation_size: None,
            all_or_none: None,
            preview: None,
        }],
        ..Default::default()
    };
    let xml = super::render_negotiated_eas_body(&email, &options, true);
    let sanitized_len = crate::html::sanitize_html(raw).len();
    assert!(
        xml.contains(&format!(
            "<AirSyncBase:EstimatedDataSize>{sanitized_len}</AirSyncBase:EstimatedDataSize>"
        )),
        "got {xml}"
    );
    assert!(sanitized_len > raw.len(), "the test must exercise growth");
}

#[test]
fn eas_body_part_extracts_the_quote_marker_before_sanitizing() {
    let email = html_only_email(r#"<p>New</p><div id="divRplyFwdMsg">Old</div>"#);
    let pref = crate::eas_sync_options::EasBodyPartPreference {
        body_type: 2,
        truncation_size: None,
        all_or_none: None,
        preview: None,
    };
    let xml = super::render_eas_body_part(&email, &pref);
    assert!(xml.contains("New"), "got {xml}");
    assert!(!xml.contains("Old"), "quoted history must be cut: {xml}");

    let email = html_only_email(r#"<p>New</p><div id='divRplyFwdMsg'>Old</div>"#);
    let xml = super::render_eas_body_part(&email, &pref);
    assert!(xml.contains("New"), "got {xml}");
    assert!(!xml.contains("Old"), "quoted history must be cut: {xml}");
}

#[test]
fn eas_body_part_ignores_quote_markers_inside_raw_text_and_comments() {
    for body in [
        r#"<script>id="divRplyFwdMsg"</script><p>Real</p>"#,
        r#"<script id="divRplyFwdMsg">x</script><p>Real</p>"#,
        r#"<!-- id="divRplyFwdMsg" --><p>Real</p>"#,
        r#"<style>.x{content:"divRplyFwdMsg"}</style><p>Real</p>"#,
        r#"<svg>id="divRplyFwdMsg"</svg><p>Real</p>"#,
        r#"<object>id="divRplyFwdMsg"</object><p>Real</p>"#,
    ] {
        let email = html_only_email(body);
        let pref = crate::eas_sync_options::EasBodyPartPreference {
            body_type: 2,
            truncation_size: None,
            all_or_none: None,
            preview: None,
        };
        let xml = super::render_eas_body_part(&email, &pref);
        assert!(xml.contains("Real"), "got {xml} for {body}");
        assert!(!xml.contains("divRplyFwdMsg"), "got {xml} for {body}");
    }
}

#[test]
fn eas_body_part_keeps_body_after_a_marker_in_a_dropped_subtree() {
    let email = html_only_email(r#"<p>Real</p><svg>id="divRplyFwdMsg"</svg><p>After</p>"#);
    let pref = crate::eas_sync_options::EasBodyPartPreference {
        body_type: 2,
        truncation_size: None,
        all_or_none: None,
        preview: None,
    };
    let xml = super::render_eas_body_part(&email, &pref);
    assert!(xml.contains("Real"), "got {xml}");
    assert!(xml.contains("After"), "got {xml}");
    assert!(!xml.contains("divRplyFwdMsg"), "got {xml}");
}

#[test]
fn eas_body_part_extracts_past_a_self_closing_foreign_element() {
    let email = html_only_email(r#"<p>real</p><svg/><div id="divRplyFwdMsg">quoted</div>"#);
    let pref = crate::eas_sync_options::EasBodyPartPreference {
        body_type: 2,
        truncation_size: None,
        all_or_none: None,
        preview: None,
    };
    let xml = super::render_eas_body_part(&email, &pref);
    assert!(xml.contains("real"), "got {xml}");
    assert!(!xml.contains("quoted"), "got {xml}");
}

#[test]
fn eas_body_part_masks_a_nested_dropped_subtree_to_its_outer_close() {
    let email =
        html_only_email(r#"<p>real</p><svg><svg></svg><div id="divRplyFwdMsg">quoted</div></svg>"#);
    let pref = crate::eas_sync_options::EasBodyPartPreference {
        body_type: 2,
        truncation_size: None,
        all_or_none: None,
        preview: None,
    };
    let xml = super::render_eas_body_part(&email, &pref);
    assert!(xml.contains("real"), "got {xml}");
    assert!(!xml.contains("quoted"), "got {xml}");
}

#[test]
fn eas_body_part_ignores_quote_marker_text_and_attribute_values() {
    for body in [
        r#"<p>New</p><p>id="divRplyFwdMsg"</p><p>Old</p>"#,
        r#"<p>New</p><div title='id="divRplyFwdMsg"'>Old</div>"#,
        r#"<p>New</p><div title='"gmail_quote"'>Old</div>"#,
        r#"<p>New</p><div title="-----original message-----">Old</div>"#,
    ] {
        let email = html_only_email(body);
        let pref = crate::eas_sync_options::EasBodyPartPreference {
            body_type: 2,
            truncation_size: None,
            all_or_none: None,
            preview: None,
        };
        let xml = super::render_eas_body_part(&email, &pref);
        assert!(xml.contains("New"), "got {xml} for {body}");
        assert!(xml.contains("Old"), "got {xml} for {body}");
    }
}

#[test]
fn eas_body_part_does_not_treat_plain_text_as_quote_markup() {
    let mut values = HashMap::new();
    values.insert(
        "text".to_string(),
        crate::jmap::JmapBodyValue {
            value: r#"before id="divRplyFwdMsg" after"#.to_string(),
            is_encoding_problem: None,
            is_truncated: None,
        },
    );
    let email = JmapEmail {
        subject: Some("plain body".to_string()),
        body_values: Some(values),
        text_body: Some(vec![crate::jmap::JmapBodyPart {
            part_id: "text".to_string(),
            blob_id: None,
            size: None,
            content_type: Some("text/plain".to_string()),
            charset: Some("utf-8".to_string()),
        }]),
        ..Default::default()
    };
    let pref = crate::eas_sync_options::EasBodyPartPreference {
        body_type: 2,
        truncation_size: None,
        all_or_none: None,
        preview: None,
    };
    let xml = super::render_eas_body_part(&email, &pref);
    assert!(xml.contains("before"), "got {xml}");
    assert!(xml.contains("after"), "got {xml}");
}

#[test]
fn ews_message_xml_upper_bound_accounts_for_per_header_markup() {
    // Many SHORT header fields: the rendered size grows with the header COUNT
    // (~64 bytes of markup each), which `src × 6` cannot see because the markup
    // is not part of any source string. The bound must cover the actual render
    // so ExportItems rejects an oversized export BEFORE building the buffer.
    let header_raw = "X: v\r\n".repeat(20_000);
    let email = JmapEmail {
        subject: Some("subject".to_string()),
        header_raw: Some(header_raw),
        ..Default::default()
    };
    let mime = vec![b'a'; 4096];
    let bound = ews_message_xml_upper_bound(&email, "em-1", "ck-1", mime.len());
    let actual =
        render_jmap_email_as_ews_message_with_mime(&email, "em-1", "ck-1", Some(&mime)).len();
    assert!(
        bound >= actual,
        "upper bound {bound} must be >= the actual render {actual}"
    );
}

#[test]
fn test_email_server_id_round_trip() {
    let jmap_id = "Mbe4a2b";
    let server_id = email_server_id_from_jmap_id(jmap_id);
    assert!(server_id.starts_with("em-"), "Must have em- prefix");
    assert_eq!(jmap_id_from_email_server_id(&server_id), Some(jmap_id));
    assert!(is_email_server_id(&server_id));
}

#[test]
fn test_email_server_id_deterministic() {
    let a = email_server_id_from_jmap_id("email-1");
    let b = email_server_id_from_jmap_id("email-1");
    assert_eq!(a, b, "Same inputs must produce same server ID");

    let c = email_server_id_from_jmap_id("email-2");
    assert_ne!(a, c, "Different inputs must produce different server IDs");
}

#[test]
fn test_jmap_id_from_non_email_server_id() {
    // Calendar HMAC IDs don't have the em- prefix
    assert_eq!(jmap_id_from_email_server_id("abc123xyz"), None);
    assert!(!is_email_server_id("abc123xyz"));
    assert!(!is_email_server_id(""));
}

#[test]
fn test_email_server_id_from_send_result_jmap() {
    // JMAP IDs pass through without angle brackets
    let server_id = email_server_id_from_send_result("e50");
    assert_eq!(server_id, "em-e50");
    assert!(is_email_server_id(&server_id));
}

#[test]
fn test_email_server_id_from_send_result_smtp() {
    // RFC 5322 Message-IDs have angle brackets stripped
    let server_id = email_server_id_from_send_result("<1717012345.abc@host>");
    assert_eq!(server_id, "em-1717012345.abc@host");
    assert!(is_email_server_id(&server_id));
    // Must not contain raw angle brackets (breaks XML)
    assert!(!server_id.contains('<'));
    assert!(!server_id.contains('>'));
}

#[test]
fn test_eas_email_folders_xml_contains_inbox() {
    let xml = eas_email_folders_xml();
    assert!(xml.contains("Inbox"), "Must include Inbox folder");
    assert!(xml.contains("Sent Items"), "Must include Sent Items folder");
    assert!(xml.contains("Drafts"), "Must include Drafts folder");
    assert!(xml.contains("Junk Email"), "Must include Junk Email folder");
    assert!(
        xml.contains("<ServerId>12</ServerId>"),
        "Junk Email must use CollectionId 12"
    );
    assert!(
        !xml.contains("<ServerId>7</ServerId>"),
        "CollectionId 7 is Tasks, not Junk Email"
    );
}

#[test]
fn test_eas_folder_type_values_per_ms_ascmd() {
    // Per MS-ASCMD §2.2.3.186.3
    assert_eq!(eas_folder_type::INBOX, 2, "Inbox = Default Inbox folder");
    assert_eq!(eas_folder_type::DRAFTS, 3, "Drafts = Default Drafts folder");
    assert_eq!(
        eas_folder_type::DELETED_ITEMS,
        4,
        "Deleted Items = Default Deleted Items folder"
    );
    assert_eq!(
        eas_folder_type::SENT_ITEMS,
        5,
        "Sent Items = Default Sent Items folder"
    );
    assert_eq!(eas_folder_type::OUTBOX, 6, "Outbox = Default Outbox folder");
    assert_eq!(
        eas_folder_type::JUNK_EMAIL,
        12,
        "Junk Email = User-created Mail folder"
    );
    assert_eq!(
        eas_folder_type::CALENDAR,
        8,
        "Calendar = Default Calendar folder"
    );
    assert_eq!(
        eas_folder_type::CONTACTS,
        9,
        "Contacts = Default Contacts folder"
    );
    assert_eq!(eas_folder_type::TASKS, 7, "Tasks = Default Tasks folder");
}

#[test]
fn test_eas_email_folders_xml_type_values() {
    let xml = eas_email_folders_xml();
    // Verify correct Type values are emitted in the XML
    assert!(xml.contains("<Type>2</Type>"), "Inbox must have Type=2");
    assert!(xml.contains("<Type>3</Type>"), "Drafts must have Type=3");
    assert!(
        xml.contains("<Type>4</Type>"),
        "Deleted Items must have Type=4"
    );
    assert!(
        xml.contains("<Type>5</Type>"),
        "Sent Items must have Type=5"
    );
    assert!(xml.contains("<Type>6</Type>"), "Outbox must have Type=6");
    assert!(
        xml.contains("<Type>12</Type>"),
        "Junk Email must have Type=12"
    );
    // Ensure old incorrect values are NOT present
    assert!(
        !xml.contains("<Type>7</Type>"),
        "Type=7 is Tasks, not Junk Email"
    );
}

#[test]
fn test_extract_jmap_body_prefers_text_over_html() {
    use crate::jmap::{JmapBodyPart, JmapBodyValue, JmapEmail};
    use std::collections::HashMap;

    let email = JmapEmail {
        id: Some("test".to_string()),
        text_body: Some(vec![JmapBodyPart {
            part_id: "text-part".to_string(),
            blob_id: None,
            size: None,
            content_type: Some("text/plain".to_string()),
            charset: None,
        }]),
        html_body: Some(vec![JmapBodyPart {
            part_id: "html-part".to_string(),
            blob_id: None,
            size: None,
            content_type: Some("text/html".to_string()),
            charset: None,
        }]),
        body_values: Some(HashMap::from([
            (
                "text-part".to_string(),
                JmapBodyValue {
                    value: "Plain text body".to_string(),
                    is_encoding_problem: None,
                    is_truncated: None,
                },
            ),
            (
                "html-part".to_string(),
                JmapBodyValue {
                    value: "<p>HTML body</p>".to_string(),
                    is_encoding_problem: None,
                    is_truncated: None,
                },
            ),
        ])),
        ..Default::default()
    };

    let (body, is_html) = extract_jmap_body(&email);
    assert_eq!(body, "Plain text body");
    assert!(!is_html, "Should prefer plain text over HTML");
}

#[test]
fn test_extract_jmap_body_falls_back_to_html() {
    use crate::jmap::{JmapBodyPart, JmapBodyValue, JmapEmail};
    use std::collections::HashMap;

    let email = JmapEmail {
        id: Some("test".to_string()),
        text_body: None,
        html_body: Some(vec![JmapBodyPart {
            part_id: "html-part".to_string(),
            blob_id: None,
            size: None,
            content_type: Some("text/html".to_string()),
            charset: None,
        }]),
        body_values: Some(HashMap::from([(
            "html-part".to_string(),
            JmapBodyValue {
                value: "<p>HTML only</p>".to_string(),
                is_encoding_problem: None,
                is_truncated: None,
            },
        )])),
        ..Default::default()
    };

    let (body, is_html) = extract_jmap_body(&email);
    assert_eq!(body, "<p>HTML only</p>");
    assert!(is_html, "Should report HTML when falling back to htmlBody");
}

#[test]
fn test_extract_jmap_body_empty_when_no_bodies() {
    use crate::jmap::JmapEmail;

    let email = JmapEmail {
        id: Some("test".to_string()),
        body_values: None,
        ..Default::default()
    };

    let (body, is_html) = extract_jmap_body(&email);
    assert_eq!(body, "");
    assert!(!is_html);
}

#[test]
fn test_unescape_xml_text_basic_entities() {
    // &amp; → &, &lt; → <, &gt; → >, &quot; → ", &apos; → '
    assert_eq!(unescape_xml_text("&amp;"), "&");
    assert_eq!(unescape_xml_text("&lt;"), "<");
    assert_eq!(unescape_xml_text("&gt;"), ">");
    assert_eq!(unescape_xml_text("&quot;"), "\"");
    assert_eq!(unescape_xml_text("&apos;"), "'");
}

#[test]
fn test_unescape_xml_text_multiple_entities() {
    assert_eq!(unescape_xml_text("Tom &amp; Jerry"), "Tom & Jerry");
    assert_eq!(unescape_xml_text("&lt;b&gt;bold&lt;/b&gt;"), "<b>bold</b>");
}

#[test]
fn test_unescape_xml_text_no_entities() {
    assert_eq!(unescape_xml_text("Hello World"), "Hello World");
    assert_eq!(unescape_xml_text(""), "");
}

#[test]
fn test_parse_ews_message_unescapes_xml_entities() {
    let xml = r#"
<t:Message>
 <t:Subject>Q&amp;A: &lt;Important&gt;</t:Subject>
 <t:Body BodyType="Text">A &amp; B &lt; C &gt; D</t:Body>
 <t:ToRecipients>
  <t:Mailbox><t:EmailAddress>user&amp;tag@example.com</t:EmailAddress></t:Mailbox>
 </t:ToRecipients>
</t:Message>"#;
    let msg = parse_ews_message(xml).expect("Should parse message");
    assert_eq!(msg.subject, "Q&A: <Important>");
    assert_eq!(msg.body, "A & B < C > D");
    assert_eq!(msg.to_recipients, vec!["user&tag@example.com"]);
}

#[test]
fn test_eas_collection_id_to_mailbox_role_mapping() {
    assert_eq!(eas_collection_id_to_mailbox_role("2"), Some("inbox"));
    assert_eq!(eas_collection_id_to_mailbox_role("3"), Some("drafts"));
    assert_eq!(eas_collection_id_to_mailbox_role("4"), Some("trash"));
    assert_eq!(eas_collection_id_to_mailbox_role("5"), Some("sent"));
    assert_eq!(eas_collection_id_to_mailbox_role("6"), None); // Outbox
    assert_eq!(eas_collection_id_to_mailbox_role("12"), Some("junk"));
    assert_eq!(eas_collection_id_to_mailbox_role("7"), None); // Tasks, not Junk Email
}

#[test]
fn test_eas_collection_id_to_mailbox_role_unknown_returns_none() {
    assert_eq!(eas_collection_id_to_mailbox_role("99"), None);
}

#[test]
fn test_parse_mime_for_send_simple_plain_text() {
    let mime = "From: \"Alice Doe\" <alice@example.com>\r\n\
                    To: bob@example.com, carol@example.com\r\n\
                    Cc: dave@example.com\r\n\
                    Bcc: eve@example.com\r\n\
                    Subject: =?utf-8?Q?Hello_=E2=9C=93?=\r\n\
                    Message-ID: <msg-1@example.com>\r\n\
                    In-Reply-To: <orig-9@example.com>\r\n\
                    References: <orig-1@example.com> <orig-9@example.com>\r\n\
                    MIME-Version: 1.0\r\n\
                    Content-Type: text/plain; charset=utf-8\r\n\
                    \r\n\
                    Hello world!\r\n";
    let p = parse_mime_for_send(mime.as_bytes()).expect("must parse");
    assert_eq!(p.from, "alice@example.com");
    assert_eq!(p.to, vec!["bob@example.com", "carol@example.com"]);
    assert_eq!(p.cc, vec!["dave@example.com"]);
    assert_eq!(p.bcc, vec!["eve@example.com"]);
    assert_eq!(p.subject, "Hello ✓");
    assert_eq!(p.text_body.trim(), "Hello world!");
    assert!(p.html_body.is_none());
    assert_eq!(p.message_id.as_deref(), Some("msg-1@example.com"));
    assert_eq!(p.in_reply_to, vec!["orig-9@example.com"]);
    assert_eq!(
        p.references,
        vec!["orig-1@example.com", "orig-9@example.com"]
    );
    assert!(p.is_simple, "text-only MIME must be simple");
}

#[test]
fn test_parse_mime_for_send_alternative_text_and_html_is_simple() {
    let mime = "From: alice@example.com\r\n\
                    To: bob@example.com\r\n\
                    Subject: Hi\r\n\
                    MIME-Version: 1.0\r\n\
                    Content-Type: multipart/alternative; boundary=\"b1\"\r\n\
                    \r\n\
                    --b1\r\n\
                    Content-Type: text/plain; charset=utf-8\r\n\
                    \r\n\
                    Plain text body\r\n\
                    --b1\r\n\
                    Content-Type: text/html; charset=utf-8\r\n\
                    \r\n\
                    <p>HTML body</p>\r\n\
                    --b1--\r\n";
    let p = parse_mime_for_send(mime.as_bytes()).expect("must parse");
    assert_eq!(p.text_body.trim(), "Plain text body");
    assert_eq!(
        p.html_body.as_deref().map(str::trim),
        Some("<p>HTML body</p>")
    );
    assert!(
        p.is_simple,
        "multipart/alternative text+html must be simple"
    );
}

#[test]
fn test_parse_mime_for_send_with_attachment_is_not_simple() {
    let mime = "From: alice@example.com\r\n\
                    To: bob@example.com\r\n\
                    Subject: Report\r\n\
                    MIME-Version: 1.0\r\n\
                    Content-Type: multipart/mixed; boundary=\"mb\"\r\n\
                    \r\n\
                    --mb\r\n\
                    Content-Type: text/plain; charset=utf-8\r\n\
                    \r\n\
                    See attached.\r\n\
                    --mb\r\n\
                    Content-Type: application/pdf; name=\"rep.pdf\"\r\n\
                    Content-Disposition: attachment; filename=\"rep.pdf\"\r\n\
                    Content-Transfer-Encoding: base64\r\n\
                    \r\n\
                    AAAABBBB\r\n\
                    --mb--\r\n";
    let p = parse_mime_for_send(mime.as_bytes()).expect("must parse");
    assert!(!p.is_simple, "message with attachment must not be simple");
    assert_eq!(p.to, vec!["bob@example.com"]);
    assert_eq!(p.text_body.trim(), "See attached.");
}

#[test]
fn test_parse_mime_for_send_smime_signed_is_not_simple() {
    let mime = "From: alice@example.com\r\n\
                    To: bob@example.com\r\n\
                    Subject: signed\r\n\
                    MIME-Version: 1.0\r\n\
                    Content-Type: multipart/signed; protocol=\"application/pkcs7-signature\"; boundary=\"sb\"\r\n\
                    \r\n\
                    --sb\r\n\
                    Content-Type: text/plain; charset=utf-8\r\n\
                    \r\n\
                    Signed body\r\n\
                    --sb\r\n\
                    Content-Type: application/pkcs7-signature; name=\"smime.p7s\"\r\n\
                    Content-Transfer-Encoding: base64\r\n\
                    \r\n\
                    AAAABBBBCCCC\r\n\
                    --sb--\r\n";
    let p = parse_mime_for_send(mime.as_bytes()).expect("must parse");
    assert!(!p.is_simple, "S/MIME signed message must not be simple");
}

#[test]
fn test_parse_mime_for_send_garbage_yields_no_envelope() {
    // mail-parser tolerates headerless input, so the structural parse
    // succeeds; what protects delivery is the empty envelope, which
    // send_eas_mime_message rejects before any network send.
    let p = parse_mime_for_send(b"\r\n\r\n").expect("headerless blob still parses");
    assert!(p.to.is_empty() && p.cc.is_empty() && p.bcc.is_empty());
    assert!(p.from.is_empty());
}

#[test]
fn test_parse_eas_sendmail_extracts_smartforward_references() {
    let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<SmartForward xmlns="ComposeMail:">
  <ClientId>abc123</ClientId>
  <SaveInSentItems/>
  <Source>
    <FolderId>5</FolderId>
    <ItemId>em-XYZ</ItemId>
    <LongId>xyz</LongId>
  </Source>
  <MIMEData>From: a@b.c</MIMEData>
</SmartForward>"#;
    let req = parse_eas_sendmail(xml).expect("must parse");
    assert_eq!(req.client_id.as_deref(), Some("abc123"));
    assert_eq!(req.mime_data.as_deref(), Some("From: a@b.c"));
    assert!(req.save_in_sent);
    assert_eq!(req.collection_id.as_deref(), Some("5"));
    assert_eq!(req.item_id.as_deref(), Some("em-XYZ"));
}

#[test]
fn test_parse_eas_sendmail_accepts_prefixed_mime_and_mimedata() {
    // Raw XML SendMail bodies are not WBXML-decoded, so the client may
    // namespace-qualify the element. `Mime` is the current name and
    // `MIMEData` the legacy one; both must resolve by local name.
    let prefixed = r#"<?xml version="1.0" encoding="utf-8"?>
<ComposeMail:SendMail xmlns:ComposeMail="ComposeMail:">
  <ComposeMail:ClientId>c-1</ComposeMail:ClientId>
  <ComposeMail:Mime>From: a@b.c</ComposeMail:Mime>
</ComposeMail:SendMail>"#;
    let req = parse_eas_sendmail(prefixed).expect("must parse");
    assert_eq!(req.client_id.as_deref(), Some("c-1"));
    assert_eq!(req.mime_data.as_deref(), Some("From: a@b.c"));

    let legacy = r#"<SendMail xmlns="ComposeMail:"><MIMEData>From: x@y.z</MIMEData></SendMail>"#;
    let req = parse_eas_sendmail(legacy).expect("must parse");
    assert_eq!(req.mime_data.as_deref(), Some("From: x@y.z"));
}

/// C5 hot path: the common SendMail has a large `Mime` and NO
/// `Source`/`CollectionId`/`ItemId`. Every field must still resolve — the
/// single-pass index is what keeps the absent ones from re-tokenising the
/// whole MIME blob, and this pins the values it returns.
#[test]
fn test_parse_eas_sendmail_large_mime_without_source_references() {
    let payload = "QUJD".repeat(256 * 1024); // 1 MiB of base64
    let xml = format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<SendMail xmlns="ComposeMail:"><ClientId>c-large</ClientId><SaveInSentItems/><Mime>{payload}</Mime></SendMail>"#
    );
    let req = parse_eas_sendmail(&xml).expect("must parse");
    assert_eq!(req.client_id.as_deref(), Some("c-large"));
    assert_eq!(req.mime_data.as_deref(), Some(payload.as_str()));
    assert!(req.save_in_sent);
    assert_eq!(req.collection_id, None);
    assert_eq!(req.item_id, None);

    // Same document, prefixed elements: local-name matching still applies.
    let prefixed = format!(
        r#"<ComposeMail:SendMail xmlns:ComposeMail="ComposeMail:"><ComposeMail:ClientId>p</ComposeMail:ClientId><ComposeMail:Mime>{payload}</ComposeMail:Mime></ComposeMail:SendMail>"#
    );
    let req = parse_eas_sendmail(&prefixed).expect("must parse");
    assert_eq!(req.client_id.as_deref(), Some("p"));
    assert_eq!(req.mime_data.as_deref(), Some(payload.as_str()));
}

/// A prefixed `Mime` carrying XML character references must decode to the
/// exact text the client base64-encoded: `QUJ&#68;` is `QUJD`, and dropping
/// the reference (the old behaviour) truncated the base64 payload.
#[test]
fn test_parse_eas_sendmail_decodes_references_in_prefixed_mime() {
    let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<ComposeMail:SendMail xmlns:ComposeMail="ComposeMail:">
  <ComposeMail:ClientId>c&#50;</ComposeMail:ClientId>
  <ComposeMail:Mime>QUJ&#68;</ComposeMail:Mime>
</ComposeMail:SendMail>"#;
    let req = parse_eas_sendmail(xml).expect("must parse");
    assert_eq!(req.client_id.as_deref(), Some("c2"));
    assert_eq!(req.mime_data.as_deref(), Some("QUJD"));

    // Named references resolve too, and CDATA stays literal.
    let named = r#"<SendMail xmlns="ComposeMail:"><Mime>a&amp;b&#x3C;c</Mime></SendMail>"#;
    let req = parse_eas_sendmail(named).expect("must parse");
    assert_eq!(req.mime_data.as_deref(), Some("a&b<c"));
    let cdata = r#"<SendMail xmlns="ComposeMail:"><Mime><![CDATA[a&amp;b]]></Mime></SendMail>"#;
    let req = parse_eas_sendmail(cdata).expect("must parse");
    assert_eq!(req.mime_data.as_deref(), Some("a&amp;b"));
}

#[test]
fn test_mime_header_id_list_strips_brackets() {
    // In mail-parser 1.0 `HeaderValue::TextList` wraps message IDs; the
    // test verifies `mime_header_id_list` splits on whitespace and
    // strips brackets from each ID.
    let raw = b"From: alice@example.com\r\nIn-Reply-To: <a@x> <b@y>\r\n\r\nbody\r\n";
    let msg = mail_parser::MessageParser::new().parse(raw).expect("parse");
    assert_eq!(mime_header_id_list(msg.in_reply_to()), vec!["a@x", "b@y"]);
}

#[test]
fn test_parse_mime_for_send_headerless_defaults_to_simple_text_plain() {
    // RFC 2046 §5.1: no Content-Type header means text/plain. The
    // message must NOT be forced down the raw-relay path.
    let mime =
        "From: alice@example.com\r\nTo: bob@example.com\r\nSubject: hi\r\n\r\nPlain body\r\n";
    let p = parse_mime_for_send(mime.as_bytes()).expect("must parse");
    assert!(p.is_simple, "headerless body must be treated as text/plain");
    assert_eq!(p.text_body.trim(), "Plain body");
    assert_eq!(p.to, vec!["bob@example.com"]);
}

#[test]
fn test_rewrite_mime_headers_strips_bcc_and_folded_continuations() {
    let raw = concat!(
        "From: a@example.com\r\n",
        "Bcc: hidden1@example.com,\r\n",
        "     hidden2@example.com\r\n",
        "To: b@example.com\r\n",
        "Subject: hi\r\n",
        "\r\n",
        "Body bytes: a@example.com hidden1@example.com\r\n"
    )
    .as_bytes();
    let out = rewrite_mime_headers(raw, &[("Bcc", None)]);
    let out_str = String::from_utf8(out.clone()).unwrap();
    let header_block = out_str.split("\r\n\r\n").next().unwrap();
    assert!(!header_block.to_ascii_lowercase().contains("bcc"));
    assert!(!header_block.contains("hidden1"));
    assert!(!header_block.contains("hidden2"));
    // Body is preserved byte-for-byte.
    assert!(out.ends_with(b"Body bytes: a@example.com hidden1@example.com\r\n"));
}

#[test]
fn test_rewrite_mime_headers_replaces_threading_headers() {
    let raw = b"From: a@example.com\r\n\
In-Reply-To: <old@example.com>\r\n\
To: b@example.com\r\n\
\r\n\
Body\r\n";
    let out = rewrite_mime_headers(
        raw,
        &[("In-Reply-To", Some("<orig-9@example.com>".to_string()))],
    );
    let s = String::from_utf8(out).unwrap();
    assert!(s.contains("In-Reply-To: <orig-9@example.com>"));
    assert!(!s.contains("<old@example.com>"));
    assert!(s.starts_with("From: a@example.com\r\n"));
    assert!(s.contains("\r\n\r\nBody\r\n"));
}

#[test]
fn test_rewrite_mime_headers_adds_missing_headers_lf_endings() {
    let raw = b"From: a@example.com\nTo: b@example.com\n\nBody\n";
    let out = rewrite_mime_headers(raw, &[("References", Some("<r1@example.com>".to_string()))]);
    let s = String::from_utf8(out).unwrap();
    assert!(s.contains("References: <r1@example.com>\n"));
    assert!(s.ends_with("Body\n"));
}

#[test]
fn test_rewrite_mime_headers_no_replacements_is_identity() {
    let raw = b"From: a@example.com\r\n\r\nBody\r\n";
    assert_eq!(rewrite_mime_headers(raw, &[]), raw.to_vec());
}

#[test]
fn test_is_eas_email_collection_id() {
    // Email folders: 2=Inbox, 3=Drafts, 4=Deleted, 5=Sent, 6=Outbox, 12=Junk
    assert!(is_eas_email_collection_id("2"));
    assert!(is_eas_email_collection_id("3"));
    assert!(is_eas_email_collection_id("4"));
    assert!(is_eas_email_collection_id("5"));
    assert!(is_eas_email_collection_id("6"));
    assert!(is_eas_email_collection_id("12"));
    // Calendar: 1
    assert!(!is_eas_email_collection_id("1"));
    // Unknown
    assert!(!is_eas_email_collection_id("0"));
    assert!(!is_eas_email_collection_id("7"));
    assert!(!is_eas_email_collection_id("99"));
}

/// [MS-ASWBXML] code page 2 has no `HasAttachments` token (AttMethod
/// 0x0A is followed by Body 0x0C), and the Email class does not define
/// the element ([MS-ASEMAIL] §2.2; its only EAS definition is Find's
/// §2.2.3.87). The ApplicationData output must therefore never contain
/// `Email:HasAttachments` — a WBXML Sync response carrying it fails
/// tag lookup and the request degrades to HTTP 500. The stronger guard
/// is end-to-end: the rendered ApplicationData (wrapped in the Sync
/// namespaces) must WBXML-encode without any unknown-tag error.
#[test]
fn test_eas_application_data_has_no_unencodable_email_tags() {
    use crate::jmap::{JmapBodyPart, JmapBodyValue};
    let email = JmapEmail {
        id: Some("test".to_string()),
        subject: Some("Round trip".to_string()),
        text_body: Some(vec![JmapBodyPart {
            part_id: "text-part".to_string(),
            blob_id: None,
            size: None,
            content_type: Some("text/plain".to_string()),
            charset: None,
        }]),
        body_values: Some(HashMap::from([(
            "text-part".to_string(),
            JmapBodyValue {
                value: "Plain body".to_string(),
                is_encoding_problem: None,
                is_truncated: None,
            },
        )])),
        ..Default::default()
    };
    let xml = render_jmap_email_as_eas_application_data(&email, "2:abc", "2");
    assert!(
        !xml.contains("HasAttachments"),
        "Email:HasAttachments is not encodable in code page 2:\n{xml}"
    );
    // End-to-end: every element the renderer emits must have a token in
    // its code page, including the AirSyncBase:Body/Attachments blocks.
    let wrapped = format!(
        r#"<Sync xmlns="AirSync:" xmlns:AirSyncBase="AirSyncBase:" xmlns:Email="Email:" xmlns:Email2="Email2:">{xml}</Sync>"#
    );
    crate::wbxml::Wbxml::new()
        .encode(&wrapped)
        .expect("ApplicationData must be WBXML-encodable without unknown tags");
}

#[test]
fn parse_email_mutations_reads_change_and_delete() {
    let xml = r#"<Sync xmlns="AirSync:" xmlns:Email="Email:"><Collections><Collection>
<SyncKey>1</SyncKey><CollectionId>2</CollectionId><DeletesAsMoves/>
<Commands>
  <Change><ServerId>2:100</ServerId><ApplicationData><Email:Read>1</Email:Read></ApplicationData></Change>
  <Delete><ServerId>2:200</ServerId></Delete>
</Commands>
</Collection></Collections></Sync>"#;
    let muts = parse_eas_email_mutations(xml, true);
    assert_eq!(muts.len(), 2);
    match &muts[0] {
        EasEmailMutation::Change {
            server_id,
            app_data,
        } => {
            assert_eq!(server_id, "2:100");
            assert!(app_data.contains("Read>1<"));
        }
        other => panic!("expected Change, got {other:?}"),
    }
    match &muts[1] {
        EasEmailMutation::Delete {
            server_id,
            deletes_as_moves,
        } => {
            assert_eq!(server_id, "2:200");
            assert!(*deletes_as_moves);
        }
        other => panic!("expected Delete, got {other:?}"),
    }
}

#[test]
fn parse_email_mutations_honors_hard_delete_flag() {
    let xml = r#"<Commands><Delete><ServerId>2:9</ServerId></Delete></Commands>"#;
    let muts = parse_eas_email_mutations(xml, false);
    match &muts[0] {
        EasEmailMutation::Delete {
            deletes_as_moves, ..
        } => assert!(!*deletes_as_moves),
        other => panic!("expected Delete, got {other:?}"),
    }
}

#[test]
fn parse_email_mutations_ignores_non_command_change_tags() {
    // A Change nested inside ApplicationData must not be read as a
    // top-level command (the block walker is bounded by <Commands>).
    let xml = r#"<Sync><Collections><Collection><Commands>
          <Change><ServerId>2:1</ServerId><ApplicationData><Email:Read>1</Email:Read></ApplicationData></Change>
        </Commands></Collection></Collections></Sync>"#;
    let muts = parse_eas_email_mutations(xml, true);
    assert_eq!(muts.len(), 1);
}

#[test]
fn parse_email_flag_patch_read_flag_and_complete() {
    let app = r#"<ApplicationData><Email:Read>0</Email:Read>
<Email:Flag><Email:Status>2</Email:Status><Email:FlagType>Follow up</Email:FlagType></Email:Flag></ApplicationData>"#;
    let patch = parse_eas_email_flag_patch(app);
    assert_eq!(patch.read, Some(false));
    assert_eq!(patch.flagged, Some(true));
    assert_eq!(patch.flag_status, Some(2));
    assert_eq!(patch.flag_type.as_deref(), Some("Follow up"));
    assert!(!patch.is_empty());
}

#[test]
fn parse_email_flag_patch_status_one_is_complete() {
    let app = r#"<ApplicationData><Email:Flag><Email:Status>1</Email:Status><Email:CompleteTime>2026-01-01T00:00:00Z</Email:CompleteTime></Email:Flag></ApplicationData>"#;
    let patch = parse_eas_email_flag_patch(app);
    assert_eq!(patch.flagged, Some(true));
    assert_eq!(patch.flag_status, Some(1));
    assert_eq!(patch.complete_time.as_deref(), Some("2026-01-01T00:00:00Z"));
}

#[test]
fn parse_email_flag_patch_empty_flag_clears() {
    let patch = parse_eas_email_flag_patch(r#"<ApplicationData><Email:Flag/></ApplicationData>"#);
    assert_eq!(patch.flagged, Some(false));
    assert!(patch.read.is_none());
}

#[test]
fn parse_email_flag_patch_ignores_calendar_status_outside_flag() {
    // A bare <Status> that is not inside <Flag> must not be read as a
    // flag status (Calendar reuses the element name).
    let app =
        r#"<ApplicationData><Email:Subject>x</Email:Subject><Status>1</Status></ApplicationData>"#;
    let patch = parse_eas_email_flag_patch(app);
    assert_eq!(patch.flag_status, None);
    assert!(patch.is_empty());
}

#[test]
fn parse_email_flag_patch_categories() {
    let app = r#"<ApplicationData><Email:Categories><Email:Category>Work</Email:Category><Email:Category>Urgent</Email:Category></Email:Categories></ApplicationData>"#;
    let patch = parse_eas_email_flag_patch(app);
    assert_eq!(
        patch.categories,
        Some(vec!["Work".to_string(), "Urgent".to_string()])
    );
}

#[test]
fn render_email_mutation_responses_shape() {
    let results = vec![
        EasEmailMutationResult::Change {
            server_id: "2:1".to_string(),
            status: "1",
        },
        EasEmailMutationResult::Delete {
            server_id: "2:2".to_string(),
            status: "8",
        },
    ];
    let xml = render_eas_email_mutation_responses(&results);
    assert!(xml.starts_with("<Responses>"));
    assert!(xml.ends_with("</Responses>"));
    assert!(xml.contains(
        "<Change><Class>Email</Class><ServerId>2:1</ServerId><Status>1</Status></Change>"
    ));
    assert!(xml.contains("<Delete><ServerId>2:2</ServerId><Status>8</Status></Delete>"));
    // WBXML-encodable: every element lives on a declared code page.
    let wrapped = format!(
        r#"<Sync xmlns="AirSync:" xmlns:AirSyncBase="AirSyncBase:" xmlns:Email="Email:"><Collections><Collection><Class>Email</Class><SyncKey>1</SyncKey><CollectionId>2</CollectionId><Status>1</Status>{xml}<Commands></Commands></Collection></Collections></Sync>"#
    );
    crate::wbxml::Wbxml::new()
        .encode(&wrapped)
        .expect("mutation responses must be WBXML-encodable");
}

#[test]
fn inject_collection_responses_places_block_after_status() {
    let response = r#"<Collection><Class>Email</Class><SyncKey>1</SyncKey><CollectionId>2</CollectionId><Status>1</Status><Commands></Commands></Collection>"#;
    let out = inject_collection_responses(response.to_string(), "<Responses><X/></Responses>");
    let status_end = out.find("</Status>").unwrap() + "</Status>".len();
    assert!(out[status_end..].starts_with("<Responses>"));
    assert!(out.contains("<Commands></Commands>"));
    // Empty responses leave the document untouched.
    assert_eq!(
        inject_collection_responses(response.to_string(), ""),
        response
    );
}

/// Stub JMAP server exercising the mutation apply path end-to-end: it
/// answers `GET /session`, records every `Email/set` request body, and
/// replies per the armed `mode`.
async fn spawn_email_mutation_stub(
    mode: &'static str,
) -> (
    String,
    std::sync::Arc<tokio::sync::Mutex<Vec<serde_json::Value>>>,
) {
    use axum::response::Response;
    use axum::routing::{get, post};

    let seen: std::sync::Arc<tokio::sync::Mutex<Vec<serde_json::Value>>> =
        std::sync::Arc::new(tokio::sync::Mutex::new(Vec::new()));

    #[derive(Clone)]
    struct Ctl {
        base: String,
        mode: &'static str,
        seen: std::sync::Arc<tokio::sync::Mutex<Vec<serde_json::Value>>>,
    }

    async fn session(axum::Extension(ctl): axum::Extension<Ctl>) -> axum::Json<serde_json::Value> {
        axum::Json(serde_json::json!({
            "apiUrl": format!("{}/api", ctl.base),
            "downloadUrl": format!("{}/d/{{accountId}}/{{blobId}}", ctl.base),
            "uploadUrl": format!("{}/u/{{accountId}}", ctl.base),
            "eventSourceUrl": format!("{}/e", ctl.base),
            "state": "s",
            "username": "u",
            "accounts": {"a": {"name": "u", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}},
            "primaryAccounts": {"urn:ietf:params:jmap:mail": "a"},
            "capabilities": {}
        }))
    }

    async fn api(axum::Extension(ctl): axum::Extension<Ctl>, body: String) -> Response {
        let req: serde_json::Value = serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
        let method = req
            .get("methodCalls")
            .and_then(|m| m.as_array())
            .and_then(|a| a.first())
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        let name = method.get(0).and_then(|v| v.as_str()).unwrap_or("");
        ctl.seen.lock().await.push(method.clone());
        let call_id = method
            .get(2)
            .and_then(|v| v.as_str())
            .unwrap_or("c0")
            .to_string();
        let (mname, args) = if name == "Mailbox/query" {
            (
                "Mailbox/query",
                serde_json::json!({"accountId": "a", "ids": ["trash1"]}),
            )
        } else if name == "Email/get" {
            let ids: Vec<String> = method
                .get(1)
                .and_then(|a| a.get("ids"))
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let list: Vec<serde_json::Value> = ids
                .iter()
                .map(|i| serde_json::json!({"id": i, "mailboxIds": {"inbox1": true}}))
                .collect();
            (
                "Email/get",
                serde_json::json!({"accountId": "a", "list": list, "notFound": []}),
            )
        } else if name == "Email/set" {
            let ids: Vec<String> = method
                .get(1)
                .and_then(|a| a.get("update"))
                .and_then(|u| u.as_object())
                .map(|m| m.keys().cloned().collect())
                .unwrap_or_default();
            let has_destroy = method.get(1).and_then(|a| a.get("destroy")).is_some();
            match ctl.mode {
                "ok" if has_destroy => {
                    let destroyed: Vec<String> = method
                        .get(1)
                        .and_then(|a| a.get("destroy"))
                        .and_then(|v| v.as_array())
                        .map(|a| {
                            a.iter()
                                .filter_map(|v| v.as_str().map(str::to_string))
                                .collect()
                        })
                        .unwrap_or_default();
                    (
                        "Email/set",
                        serde_json::json!({"accountId": "a", "destroyed": destroyed}),
                    )
                }
                "ok" => {
                    let updated: serde_json::Map<String, serde_json::Value> = ids
                        .iter()
                        .map(|i| (i.clone(), serde_json::json!(null)))
                        .collect();
                    (
                        "Email/set",
                        serde_json::json!({
                            "accountId": "a",
                            "updated": serde_json::Value::Object(updated)
                        }),
                    )
                }
                "method_error" => (
                    "Email/set",
                    serde_json::json!({
                        "accountId": "a",
                        "type": "serverFail",
                        "description": "boom"
                    }),
                ),
                "not_updated" => {
                    let nu: serde_json::Map<String, serde_json::Value> = ids
                        .iter()
                        .map(|i| (i.clone(), serde_json::json!({"type": "notFound"})))
                        .collect();
                    (
                        "Email/set",
                        serde_json::json!({"accountId": "a", "notUpdated": nu}),
                    )
                }
                _ => ("Email/set", serde_json::json!({"accountId": "a"})),
            }
        } else {
            (name, serde_json::json!({"accountId": "a"}))
        };
        let resp = serde_json::json!({
            "methodResponses": [[mname, args, call_id]],
            "sessionState": "s"
        });
        Response::builder()
            .status(200)
            .header("content-type", "application/json")
            .body(axum::body::Body::from(serde_json::to_vec(&resp).unwrap()))
            .unwrap()
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
    let ctl = Ctl {
        base: base.clone(),
        mode,
        seen: seen.clone(),
    };
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api))
        .layer(axum::Extension(ctl));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (base, seen)
}

#[tokio::test]
async fn apply_email_mutations_sets_seen_and_flag_keywords() {
    let (base, seen) = spawn_email_mutation_stub("ok").await;
    let client = std::sync::Arc::new(crate::jmap::JmapClient::new(&base).unwrap());
    let pw = secrecy::SecretString::from("pw");
    let xml = r#"<Commands>
          <Change><ServerId>em-abc</ServerId><ApplicationData><Email:Read>1</Email:Read><Email:Flag><Email:Status>2</Email:Status></Email:Flag></ApplicationData></Change>
        </Commands>"#;
    let results = apply_eas_email_mutations(&client, "a", "u", &pw, Some("1"), xml, true)
        .await
        .expect("apply mutations");
    assert_eq!(results.len(), 1);
    assert!(matches!(
        &results[0],
        EasEmailMutationResult::Change { status: "1", .. }
    ));
    let calls = seen.lock().await;
    let set = calls
        .iter()
        .find(|c| c.get(0).and_then(|v| v.as_str()) == Some("Email/set"))
        .expect("Email/set must be issued");
    let update = &set[1]["update"]["abc"];
    assert_eq!(update["keywords/$seen"], serde_json::json!(true));
    assert_eq!(update["keywords/$flagged"], serde_json::json!(true));
}

#[tokio::test]
async fn apply_email_mutations_clears_seen_when_read_zero() {
    let (base, seen) = spawn_email_mutation_stub("ok").await;
    let client = std::sync::Arc::new(crate::jmap::JmapClient::new(&base).unwrap());
    let pw = secrecy::SecretString::from("pw");
    let xml = r#"<Commands><Change><ServerId>em-1</ServerId><ApplicationData><Email:Read>0</Email:Read></ApplicationData></Change></Commands>"#;
    let results = apply_eas_email_mutations(&client, "a", "u", &pw, Some("1"), xml, true)
        .await
        .expect("apply mutations");
    assert!(matches!(
        &results[0],
        EasEmailMutationResult::Change { status: "1", .. }
    ));
    let calls = seen.lock().await;
    let set = calls
        .iter()
        .find(|c| c.get(0).and_then(|v| v.as_str()) == Some("Email/set"))
        .unwrap();
    // A presence check, not indexing: JSON indexing also yields `Null` for
    // a key that is absent, which would pass if the patch never cleared it.
    assert_eq!(
        set[1]["update"]["1"].get("keywords/$seen"),
        Some(&serde_json::json!(null))
    );
}

#[tokio::test]
async fn apply_email_mutations_reports_not_found_for_unknown_server_id() {
    let (base, _seen) = spawn_email_mutation_stub("ok").await;
    let client = std::sync::Arc::new(crate::jmap::JmapClient::new(&base).unwrap());
    let pw = secrecy::SecretString::from("pw");
    let xml = r#"<Commands><Change><ServerId>2:999</ServerId><ApplicationData><Email:Read>1</Email:Read></ApplicationData></Change></Commands>"#;
    let results = apply_eas_email_mutations(&client, "a", "u", &pw, Some("1"), xml, true)
        .await
        .expect("apply mutations");
    assert!(matches!(
        &results[0],
        EasEmailMutationResult::Change { status: "8", .. }
    ));
}

#[tokio::test]
async fn apply_email_mutations_maps_method_error_to_conversion_error() {
    let (base, _seen) = spawn_email_mutation_stub("method_error").await;
    let client = std::sync::Arc::new(crate::jmap::JmapClient::new(&base).unwrap());
    let pw = secrecy::SecretString::from("pw");
    let xml = r#"<Commands><Change><ServerId>em-1</ServerId><ApplicationData><Email:Read>1</Email:Read></ApplicationData></Change></Commands>"#;
    let results = apply_eas_email_mutations(&client, "a", "u", &pw, Some("1"), xml, true)
        .await
        .expect("apply mutations");
    assert!(matches!(
        &results[0],
        EasEmailMutationResult::Change { status: "6", .. }
    ));
}

#[tokio::test]
async fn apply_email_mutations_delete_moves_to_trash_by_default() {
    let (base, seen) = spawn_email_mutation_stub("ok").await;
    let client = std::sync::Arc::new(crate::jmap::JmapClient::new(&base).unwrap());
    let pw = secrecy::SecretString::from("pw");
    let xml = r#"<Commands><Delete><ServerId>em-7</ServerId></Delete></Commands>"#;
    let results = apply_eas_email_mutations(&client, "a", "u", &pw, Some("inbox1"), xml, true)
        .await
        .expect("apply mutations");
    assert!(matches!(
        &results[0],
        EasEmailMutationResult::Delete { status: "1", .. }
    ));
    let calls = seen.lock().await;
    // DeletesAsMoves => Email/set with mailboxIds pointing at trash, not a
    // destroy.
    let set = calls
        .iter()
        .find(|c| {
            c.get(0).and_then(|v| v.as_str()) == Some("Email/set") && c[1]["update"].is_object()
        })
        .expect("move must issue Email/set update");
    assert_eq!(
        set[1]["update"]["7"]["mailboxIds/trash1"],
        serde_json::json!(true)
    );
    // Presence check: indexing would also yield `Null` for an absent key,
    // so this would pass even if the source mailbox were never removed.
    assert_eq!(
        set[1]["update"]["7"].get("mailboxIds/inbox1"),
        Some(&serde_json::json!(null))
    );
    // ...and NOTHING else: a Delete-as-move must not rewrite the message's
    // other memberships (a shared/project folder would silently lose it).
    let patch = set[1]["update"]["7"]
        .as_object()
        .expect("the move patch must be an object");
    assert_eq!(
        patch.len(),
        2,
        "only the source and Trash may be touched: {patch:?}"
    );
}

#[tokio::test]
async fn apply_email_mutations_hard_delete_destroys() {
    let (base, seen) = spawn_email_mutation_stub("ok").await;
    let client = std::sync::Arc::new(crate::jmap::JmapClient::new(&base).unwrap());
    let pw = secrecy::SecretString::from("pw");
    let xml = r#"<Commands><Delete><ServerId>em-7</ServerId></Delete></Commands>"#;
    let results = apply_eas_email_mutations(&client, "a", "u", &pw, Some("inbox1"), xml, false)
        .await
        .expect("apply mutations");
    assert!(matches!(
        &results[0],
        EasEmailMutationResult::Delete { status: "1", .. }
    ));
    let calls = seen.lock().await;
    let set = calls
        .iter()
        .find(|c| c.get(0).and_then(|v| v.as_str()) == Some("Email/set"))
        .expect("destroy must issue Email/set");
    assert!(set[1]["destroy"].is_array());
}

#[tokio::test]
async fn apply_email_mutations_unresolved_collection_skips_delete_but_applies_change() {
    let (base, seen) = spawn_email_mutation_stub("ok").await;
    let client = std::sync::Arc::new(crate::jmap::JmapClient::new(&base).unwrap());
    let pw = secrecy::SecretString::from("pw");
    let xml = r#"<Commands>
          <Change><ServerId>em-1</ServerId><ApplicationData><Email:Read>1</Email:Read></ApplicationData></Change>
          <Delete><ServerId>em-7</ServerId></Delete>
        </Commands>"#;
    let results = apply_eas_email_mutations(&client, "a", "u", &pw, None, xml, true)
        .await
        .expect("apply mutations");
    assert_eq!(results.len(), 2);
    assert!(matches!(
        &results[0],
        EasEmailMutationResult::Change { status: "1", .. }
    ));
    // The raw EAS CollectionId must never be compared with backend
    // mailbox ids, so the Delete applies nothing and stays retryable.
    assert!(matches!(
        &results[1],
        EasEmailMutationResult::Delete { status: "6", .. }
    ));
    // `deletes_as_moves = true` would express an unintended Delete as an
    // `Email/set` UPDATE (a mailboxIds move), not a `destroy` array — so the
    // assertion pins the EXACT set of Email/set calls: one keyword update
    // for the Change's em-1 and nothing else.
    let calls = seen.lock().await;
    let sets: Vec<&serde_json::Value> = calls
        .iter()
        .filter(|c| c.get(0).and_then(|v| v.as_str()) == Some("Email/set"))
        .map(|c| &c[1])
        .collect();
    assert_eq!(
        sets.len(),
        1,
        "the unresolved Delete must issue no Email/set at all: {sets:?}"
    );
    let update = sets[0]
        .get("update")
        .and_then(|v| v.as_object())
        .expect("the sole Email/set must be the keyword update");
    let changed_id = crate::email::jmap_id_from_email_server_id("em-1")
        .expect("em-1 is a gateway email ServerId");
    assert_eq!(
        update.keys().collect::<Vec<_>>(),
        vec![&changed_id],
        "only the Change's message may be patched: {update:?}"
    );
    assert!(
        sets[0].get("destroy").is_none(),
        "an unresolved source must never destroy the message"
    );
}

#[tokio::test]
async fn apply_email_mutations_empty_when_no_commands() {
    let (base, seen) = spawn_email_mutation_stub("ok").await;
    let client = std::sync::Arc::new(crate::jmap::JmapClient::new(&base).unwrap());
    let pw = secrecy::SecretString::from("pw");
    let xml =
        r#"<Sync><Collections><Collection><SyncKey>1</SyncKey></Collection></Collections></Sync>"#;
    let results = apply_eas_email_mutations(&client, "a", "u", &pw, Some("1"), xml, true)
        .await
        .expect("apply mutations");
    assert!(results.is_empty());
    assert!(
        seen.lock().await.is_empty(),
        "no JMAP call for an empty Sync"
    );
}

/// Bcc recipients stored outside the message (a MAPI-composed draft keeps them
/// in `mapi_draft_bcc`) must join the envelope without duplicating an address
/// the message already carries.
#[test]
fn merge_envelope_bcc_dedupes_case_insensitively() {
    let base = vec!["hidden@example.com".to_string()];
    let extra = vec![
        "HIDDEN@example.com".to_string(),
        " second@example.com ".to_string(),
        String::new(),
    ];
    assert_eq!(
        crate::email::merge_envelope_bcc(&base, &extra),
        vec![
            "hidden@example.com".to_string(),
            "second@example.com".to_string()
        ]
    );
    assert_eq!(
        crate::email::merge_envelope_bcc(&[], &[]),
        Vec::<String>::new()
    );
}

#[test]
fn ews_message_xml_upper_bound_counts_item_identifiers() {
    // The renderer writes `server_id` (ItemId Id) and `change_key` (ItemId
    // ChangeKey + ConversationId ChangeKey when a thread exists), which are NOT
    // part of `JmapEmail`. A long backend id/etag must be counted or the
    // pre-render guard under-counts the buffer it is meant to bound.
    let email = JmapEmail {
        thread_id: Some("t".to_string()),
        ..Default::default()
    };
    let mime = vec![b'a'; 16];
    let long = "x".repeat(5000);
    let bound = ews_message_xml_upper_bound(&email, &long, &long, mime.len());
    let rendered = render_jmap_email_as_ews_message_with_mime(&email, &long, &long, Some(&mime));
    assert!(
        bound >= rendered.len(),
        "the bound ({bound}) must cover the render ({}) including the item identifiers",
        rendered.len()
    );
}

#[test]
fn xml_escaped_len_matches_xml_escape_output() {
    // Pin `xml_escaped_len` to the ACTUAL `xml_escape` expansion so the ExportItems
    // pre-render bound stays exact if quick-xml's escape set ever changes.
    for s in [
        "a&b<c>d\"e'f",
        "plain text",
        "ünïcode",
        "",
        "&&&&",
        "a\rb",
        "\r\r\r",
    ] {
        assert_eq!(
            crate::email::xml_escaped_len(s),
            super::xml_escape(s).len(),
            "xml_escaped_len must equal xml_escape output length for {s:?}"
        );
    }
}

#[test]
fn ews_message_xml_upper_bound_does_not_apply_a_six_x_factor_to_plain_text() {
    // A large ASCII body has almost no XML metacharacters. The bound must be the
    // EXACT escaped length (not 6x the source), so a legitimate ~2 MiB item is
    // not falsely rejected as oversized by the ExportItems pre-render guard.
    let big = "a".repeat(2 * 1024 * 1024);
    let email = JmapEmail {
        subject: Some(big.clone()),
        ..Default::default()
    };
    let bound = ews_message_xml_upper_bound(&email, "em-1", "ck-1", 0);
    let actual = render_jmap_email_as_ews_message_with_mime(&email, "em-1", "ck-1", None).len();
    assert!(
        bound >= actual,
        "upper bound {bound} must be >= the actual render {actual}"
    );
    assert!(
        bound < big.len() * 3,
        "the bound must not apply a 6x factor to plain ASCII: bound {bound}, source {}",
        big.len()
    );
}
