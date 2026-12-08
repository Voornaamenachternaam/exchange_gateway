use super::{
    EasBodyPartPreference, EasBodyPreference, EasSyncCollectionOptions, NativeBodyType,
    html_to_plain_text, negotiate_body, parse_collection_options, preview_text,
    truncate_utf8_bytes,
};

fn pref(body_type: u8) -> EasBodyPreference {
    EasBodyPreference {
        body_type,
        ..Default::default()
    }
}

#[test]
fn no_preferences_returns_native_untruncated() {
    let opts = EasSyncCollectionOptions::default();
    let body = negotiate_body(&opts, NativeBodyType::Html, 10_000);
    assert_eq!(body.body_type, 2);
    assert_eq!(body.truncation_size, None);
}

#[test]
fn native_type_match_wins_in_order() {
    let opts = EasSyncCollectionOptions {
        body_preferences: vec![
            EasBodyPreference {
                body_type: 2,
                truncation_size: Some(20_480),
                ..Default::default()
            },
            EasBodyPreference {
                body_type: 1,
                truncation_size: Some(512),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    // Plain-native item: first pref (HTML) is convertible, second matches.
    let body = negotiate_body(&opts, NativeBodyType::PlainText, 100);
    // Pass 1 finds the Type 1 preference (native match) even though the
    // Type 2 preference comes first in request order.
    assert_eq!(body.body_type, 1);
    assert_eq!(body.truncation_size, Some(512));
}

#[test]
fn all_or_none_skips_oversized_preference() {
    // The [MS-ASAIRS] §2.2.2.3.2 example: an HTML-native item >50 bytes
    // must fall through the AllOrNone HTML pref to the plain-text pref.
    let opts = EasSyncCollectionOptions {
        body_preferences: vec![
            EasBodyPreference {
                body_type: 2,
                truncation_size: Some(50),
                all_or_none: Some(true),
                ..Default::default()
            },
            EasBodyPreference {
                body_type: 1,
                truncation_size: Some(50),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let body = negotiate_body(&opts, NativeBodyType::Html, 200);
    assert_eq!(body.body_type, 1);
    assert_eq!(body.truncation_size, Some(50));
}

#[test]
fn all_or_none_without_truncation_size_is_ignored() {
    let opts = EasSyncCollectionOptions {
        body_preferences: vec![EasBodyPreference {
            body_type: 2,
            truncation_size: Some(50),
            all_or_none: Some(true),
            ..Default::default()
        }],
        ..Default::default()
    };
    let body = negotiate_body(&opts, NativeBodyType::Html, 200);
    assert_eq!(body.body_type, 2);
}

#[test]
fn html_native_converts_to_plain_when_only_plain_requested() {
    let opts = EasSyncCollectionOptions {
        body_preferences: vec![pref(1)],
        ..Default::default()
    };
    let body = negotiate_body(&opts, NativeBodyType::Html, 5_000);
    assert_eq!(body.body_type, 1);
}

#[test]
fn rtf_is_never_synthesized() {
    let opts = EasSyncCollectionOptions {
        body_preferences: vec![pref(3), pref(2)],
        ..Default::default()
    };
    let body = negotiate_body(&opts, NativeBodyType::Html, 100);
    assert_eq!(body.body_type, 2);
}

#[test]
fn mime_preference_is_never_negotiated_for_conversion() {
    // The renderer cannot synthesize a truthful MIME rendition from JMAP
    // bodyValues (and has no S/MIME detection), so a Type 4 preference
    // is never selected by conversion: the chain falls through to the
    // client's next preference regardless of MIMESupport
    // ([MS-ASCMD] §2.2.3.110.3).
    for mime_support in [0u8, 1, 2] {
        let opts = EasSyncCollectionOptions {
            body_preferences: vec![pref(4), pref(1)],
            mime_support: Some(mime_support),
            ..Default::default()
        };
        let body = negotiate_body(&opts, NativeBodyType::Html, 100);
        assert_eq!(body.body_type, 1, "MIMESupport={mime_support}");
    }
    // A native-MIME item still serves Type 4 truthfully (exact match).
    let opts = EasSyncCollectionOptions {
        body_preferences: vec![pref(4)],
        ..Default::default()
    };
    let body = negotiate_body(&opts, NativeBodyType::Mime, 100);
    assert_eq!(body.body_type, 4);
}

#[test]
fn all_or_none_exhaustion_withholds_data() {
    // A single AllOrNone preference whose limit the body exceeds: the
    // client forbade a truncated response of that type, so no Data may
    // be returned ([MS-ASAIRS] §2.2.2.3.2 all-or-NONE semantics).
    let opts = EasSyncCollectionOptions {
        body_preferences: vec![EasBodyPreference {
            body_type: 2,
            truncation_size: Some(50),
            all_or_none: Some(true),
            ..Default::default()
        }],
        ..Default::default()
    };
    let body = negotiate_body(&opts, NativeBodyType::Html, 200);
    assert_eq!(body.body_type, 2);
    assert!(body.data_withheld);
    assert_eq!(body.truncation_size, None);
    // No truncation without AllOrNone on the first preference: an
    // unsatisfiable chain (RTF-only) still truncates the native body
    // to the first requested limit so the item keeps syncing.
    let opts = EasSyncCollectionOptions {
        body_preferences: vec![EasBodyPreference {
            body_type: 3,
            truncation_size: Some(20),
            ..Default::default()
        }],
        ..Default::default()
    };
    let body = negotiate_body(&opts, NativeBodyType::Html, 200);
    assert_eq!(body.body_type, 2);
    assert!(!body.data_withheld);
    assert_eq!(body.truncation_size, Some(20));
}

#[test]
fn truncate_utf8_bytes_never_splits_code_points() {
    let content = "héllo wörld"; // 11 chars, 13 bytes
    let (cut, truncated) = truncate_utf8_bytes(content, 2);
    assert_eq!(cut, "h");
    assert!(truncated);
    let (cut, truncated) = truncate_utf8_bytes(content, 2_000);
    assert_eq!(cut, content);
    assert!(!truncated);
}

#[test]
fn preview_limits_characters() {
    assert_eq!(preview_text("abcdefghij", 4), "abcd");
    assert_eq!(preview_text("日本語テキスト", 3), "日本語");
    assert_eq!(preview_text("short", 255), "short");
}

#[test]
fn html_to_plain_text_decodes_entities_and_breaks_blocks() {
    let html = "<div>Hello & welcome</div><p>Line2</p><br/>Tail";
    let plain = html_to_plain_text(html);
    assert!(plain.contains("Hello & welcome"));
    assert!(plain.contains("Line2"));
    assert!(plain.contains("Tail"));
    assert!(plain.contains('\n'));
}

#[test]
fn sticky_options_resolution() {
    let old = EasSyncCollectionOptions {
        filter_type: Some(3),
        ..Default::default()
    };
    // No Options in the new request -> previous block preserved.
    assert_eq!(
        EasSyncCollectionOptions::resolve_sticky(Some(old.clone()), None),
        Some(old.clone())
    );
    // A parsed block from a request without <Options> also preserves
    // the previous block (explicitly_set is false).
    assert_eq!(
        EasSyncCollectionOptions::resolve_sticky(Some(old.clone()), Some(Default::default())),
        Some(old.clone())
    );
    // New Options block -> replace wholesale.
    let next = EasSyncCollectionOptions {
        body_preferences: vec![pref(2)],
        explicitly_set: true,
        ..Default::default()
    };
    assert_eq!(
        EasSyncCollectionOptions::resolve_sticky(Some(old), Some(next.clone())),
        Some(next)
    );
}

#[test]
fn parse_outlook_android_option_matrix() {
    // The exact Options matrix recorded from Outlook for Android 5.2634.2 for
    // the Inbox on a 16.1 prime: date filter, HTML body preference with a
    // 20 KiB truncation, plain-text fallback, and a 255-char preview.
    let xml = r#"<Collection><Class>Email</Class><SyncKey>0</SyncKey><CollectionId>2</CollectionId>
            <Options>
              <FilterType>1</FilterType>
              <BodyPreference>
                <Type>2</Type>
                <TruncationSize>20480</TruncationSize>
                <AllOrNone>0</AllOrNone>
                <Preview>255</Preview>
              </BodyPreference>
              <BodyPreference>
                <Type>1</Type>
                <TruncationSize>512</TruncationSize>
                <AllOrNone>0</AllOrNone>
                <Preview>255</Preview>
              </BodyPreference>
              <MIMESupport>2</MIMESupport>
              <MIMETruncation>8</MIMETruncation>
              <MaxItems>50</MaxItems>
              <ConversationMode>1</ConversationMode>
            </Options>
          </Collection>"#;
    let parsed = parse_collection_options(xml);
    assert!(parsed.options.explicitly_set);
    assert_eq!(parsed.options.filter_type, Some(1));
    assert_eq!(parsed.options.mime_support, Some(2));
    assert_eq!(parsed.options.mime_truncation, Some(8));
    assert_eq!(parsed.options.max_items, Some(50));
    assert_eq!(parsed.options.body_preferences.len(), 2);
    assert_eq!(
        parsed.options.body_preferences[0],
        EasBodyPreference {
            body_type: 2,
            truncation_size: Some(20480),
            all_or_none: Some(false),
            preview: Some(255),
        }
    );
    assert_eq!(
        parsed.options.body_preferences[1],
        EasBodyPreference {
            body_type: 1,
            truncation_size: Some(512),
            all_or_none: Some(false),
            preview: Some(255),
        }
    );
    // ConversationMode in this sample sits inside Options (some client
    // builds nest it there); the collection-level position is exercised
    // in parse_collection_level_conversation_and_body_part_options.
}

#[test]
fn parse_collection_level_conversation_and_body_part_options() {
    // [MS-ASCMD] §2.2.3.36.2 ConversationMode is collection-scoped,
    // outside Options. Exercise that placement together with Partial,
    // BodyPartPreference, and RightsManagementSupport. Classic Outlook
    // uses MAPI/HTTP, so this is protocol coverage, not a Windows EAS
    // client trace.
    let xml = r#"<Collection><Class>Email</Class><SyncKey>0</SyncKey><CollectionId>2</CollectionId>
            <ConversationMode>1</ConversationMode>
            <WindowSize>100</WindowSize>
            <Options>
              <FilterType>4</FilterType>
              <BodyPreference>
                <Type>2</Type>
                <TruncationSize>51200</TruncationSize>
              </BodyPreference>
              <BodyPartPreference>
                <Type>2</Type>
                <TruncationSize>4096</TruncationSize>
                <Preview>255</Preview>
              </BodyPartPreference>
              <RightsManagementSupport>1</RightsManagementSupport>
            </Options>
          </Collection>"#;
    let parsed = parse_collection_options(xml);
    assert!(parsed.options.explicitly_set);
    assert_eq!(parsed.options.filter_type, Some(4));
    assert_eq!(parsed.controls.conversation_mode, Some(true));
    assert_eq!(
        parsed.options.body_part_preference,
        Some(EasBodyPartPreference {
            body_type: 2,
            truncation_size: Some(4096),
            all_or_none: None,
            preview: Some(255),
        })
    );
    assert!(parsed.options.rights_management_support);
    assert_eq!(parsed.options.body_preferences.len(), 1);
}

#[test]
fn parse_wbxml_qualified_names() {
    // After WBXML decode, cross-code-page elements carry their prefix
    // ([MS-ASWBXML] §2.1.2.1.18: AirSyncBase:BodyPreference 0x05).
    let xml = r#"<Collection><SyncKey>0</SyncKey><CollectionId>2</CollectionId><Options><AirSyncBase:BodyPreference><AirSyncBase:Type>1</AirSyncBase:Type><AirSyncBase:TruncationSize>1024</AirSyncBase:TruncationSize></AirSyncBase:BodyPreference></Options></Collection>"#;
    let parsed = parse_collection_options(xml);
    assert_eq!(
        parsed.options.body_preferences,
        vec![EasBodyPreference {
            body_type: 1,
            truncation_size: Some(1024),
            all_or_none: None,
            preview: None,
        }]
    );
}

#[test]
fn parse_empty_boolean_tags_default_true() {
    // WBXML-decoded valueless tags appear as <Tag></Tag>; Quick-XML Empty
    // events appear as <Tag/>. Both mean TRUE for the boolean flags.
    let xml = r#"<Collection><ConversationMode></ConversationMode><DeletesAsMoves/><Options><BodyPreference><Type>2</Type><AllOrNone></AllOrNone></BodyPreference></Options></Collection>"#;
    let parsed = parse_collection_options(xml);
    assert_eq!(parsed.controls.conversation_mode, Some(true));
    assert_eq!(parsed.controls.deletes_as_moves, Some(true));
    assert_eq!(parsed.options.body_preferences[0].all_or_none, Some(true));
}

#[test]
fn parse_absent_options_marks_not_explicit() {
    let xml = r#"<Collection><Class>Email</Class><SyncKey>abc</SyncKey><CollectionId>2</CollectionId></Collection>"#;
    let parsed = parse_collection_options(xml);
    assert!(!parsed.options.explicitly_set);
    assert!(!parsed.options.is_meaningful());
}

#[test]
fn parse_ignores_mutation_payloads() {
    // Client mutation ApplicationData (e.g. an outgoing email body)
    // must never be mistaken for negotiation options.
    let xml = r#"<Collection><SyncKey>k</SyncKey><CollectionId>2</CollectionId><Commands><Add><ClientId>1</ClientId><ApplicationData><AirSyncBase:Body><AirSyncBase:Type>1</AirSyncBase:Type><AirSyncBase:Data>ConversationMode text</AirSyncBase:Data></AirSyncBase:Body></ApplicationData></Add></Commands></Collection>"#;
    let parsed = parse_collection_options(xml);
    assert!(!parsed.options.explicitly_set);
    assert_eq!(parsed.controls.conversation_mode, None);
    assert!(parsed.options.body_preferences.is_empty());
}

#[test]
fn parse_itemoperations_fetch_options_without_wrapper() {
    // extract_all_tag_blocks hands parse_collection_options the INNER
    // content of a <Fetch> element — no container root. The parser must
    // still recognize the <Options> block and everything in it
    // ([MS-ASCMD] §2.2.3.125.3 per-Fetch Options).
    let xml = r#"<Store>Mailbox</Store><CollectionId>5</CollectionId><ServerId>mail:abc</ServerId><Options><AirSyncBase:BodyPreference><AirSyncBase:Type>2</AirSyncBase:Type><AirSyncBase:TruncationSize>2048</AirSyncBase:TruncationSize></AirSyncBase:BodyPreference><AirSyncBase:BodyPartPreference><AirSyncBase:Type>2</AirSyncBase:Type><AirSyncBase:TruncationSize>4096</AirSyncBase:TruncationSize></AirSyncBase:BodyPartPreference></Options>"#;
    let parsed = parse_collection_options(xml);
    assert!(parsed.options.explicitly_set);
    assert_eq!(
        parsed.options.body_preferences,
        vec![EasBodyPreference {
            body_type: 2,
            truncation_size: Some(2048),
            all_or_none: None,
            preview: None,
        }]
    );
    assert_eq!(
        parsed
            .options
            .body_part_preference
            .map(|p| p.truncation_size),
        Some(Some(4096))
    );
}

#[test]
fn parse_legacy_full_document_options() {
    // The single-collection Sync fallback parses the WHOLE request
    // document: <Options> sits under the <Sync> root and the
    // collection-level controls are direct root children.
    let xml = r#"<Sync xmlns="AirSync:"><SyncKey>0</SyncKey><ConversationMode>1</ConversationMode><Options><FilterType>2</FilterType><MIMESupport>2</MIMESupport><MIMETruncation>8</MIMETruncation><BodyPreference><Type>1</Type><TruncationSize>512</TruncationSize></BodyPreference></Options></Sync>"#;
    let parsed = parse_collection_options(xml);
    assert!(parsed.options.explicitly_set);
    assert_eq!(parsed.options.filter_type, Some(2));
    assert_eq!(parsed.options.mime_support, Some(2));
    assert_eq!(parsed.options.mime_truncation, Some(8));
    assert_eq!(parsed.controls.conversation_mode, Some(true));
    assert_eq!(
        parsed.options.body_preferences,
        vec![EasBodyPreference {
            body_type: 1,
            truncation_size: Some(512),
            all_or_none: None,
            preview: None,
        }]
    );
}

#[test]
fn parse_empty_options_element_replaces_sticky_block() {
    // [MS-ASCMD] §2.2.3.125.6: inclusion of the Options element — even
    // empty — means the stored block is replaced, so explicitly_set must
    // be true for both the WBXML-decoded <Tag></Tag> form and the
    // self-closing <Tag/> form.
    for xml in [
        r#"<Collection><SyncKey>0</SyncKey><CollectionId>2</CollectionId><Options></Options></Collection>"#,
        r#"<Collection><SyncKey>0</SyncKey><CollectionId>2</CollectionId><Options/></Collection>"#,
    ] {
        let parsed = parse_collection_options(xml);
        assert!(parsed.options.explicitly_set, "xml={xml}");
        assert!(!parsed.options.is_meaningful(), "xml={xml}");
        // The empty block REPLACES the stored one — the client's way of
        // clearing sticky options — rather than being masked by it.
        let stored = EasSyncCollectionOptions {
            body_preferences: vec![pref(2)],
            ..Default::default()
        };
        let resolved =
            EasSyncCollectionOptions::resolve_sticky(Some(stored), Some(parsed.options.clone()));
        assert_eq!(resolved, Some(parsed.options), "xml={xml}");
        assert!(
            resolved.unwrap().body_preferences.is_empty(),
            "stale sticky preferences must not survive an empty Options block"
        );
    }
}

#[test]
fn effective_mime_support_defaults_to_zero() {
    assert_eq!(
        EasSyncCollectionOptions::default().effective_mime_support(),
        0
    );
    let opts = EasSyncCollectionOptions {
        mime_support: Some(2),
        ..Default::default()
    };
    assert_eq!(opts.effective_mime_support(), 2);
}
