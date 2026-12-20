use super::{
    CarddavContact, CarddavPhoto, ContactsMutation, ContactsMutationResult, ContactsOpKind,
    EAS_CONTACT_PICTURE_MAX_BASE64, EasContactFields, HashSet, K_NAME, K_NOTE,
    classify_carddav_photo, contact_address_records, decode_photo_data_capped, jscard_has_email,
    merge_vcards, parse_contacts_mutations, photo_blob_id, picture_exceeds_eas_limit,
    picture_media_type, render_contacts_mutation_responses, render_eas_contact,
    validate_image_structure, vcard, vcard_from_eas, verify_contact_photo_round_trip,
    verify_contact_round_trip,
};
use base64::Engine;

/// AUDIT.MD §29: the round-trip guard must tolerate the structural
/// reshaping Stalwart performs (map re-keying, array reordering, phone
/// formatting) but fail when a sent field is silently dropped.
#[test]
fn contact_round_trip_guard_detects_dropped_fields_only() {
    let sent = serde_json::json!({
        "@type": "Card",
        "name": { "@type": "Name", "full": "Jane Doe", "components": [
            { "@type": "NameComponent", "kind": "given", "value": "Jane" },
            { "@type": "NameComponent", "kind": "surname", "value": "Doe" }
        ], "isOrdered": true },
        "emails": { "e0": { "@type": "EmailAddress", "address": "Jane@Example.com" } },
        "phones": { "p0": { "@type": "Phone", "number": "+1 (555) 010-2000" } },
        "note": "met at conference",
        "organizations": { "o0": { "@type": "Organization", "name": "Acme", "units": ["R&D"] } },
        "addresses": { "a0": { "@type": "Address", "locality": "Springfield" } },
    });
    // The server re-keys the maps, reorders the name components and
    // reformats the phone number, but keeps every value.
    let stored = serde_json::json!({
        "@type": "Card",
        "name": { "@type": "Name", "full": "Jane Doe", "components": [
            { "@type": "NameComponent", "kind": "surname", "value": "Doe" },
            { "@type": "NameComponent", "kind": "given", "value": "Jane" }
        ] },
        "emails": { "0": { "@type": "EmailAddress", "address": "jane@example.com" } },
        "phones": { "0": { "@type": "Phone", "number": "+15550102000" } },
        "note": "met at conference",
        "organizations": { "0": { "@type": "Organization", "name": "Acme", "units": ["R&D"] } },
        "addresses": { "0": { "@type": "Address", "locality": "Springfield" } },
    });
    verify_contact_round_trip(&sent, &stored).expect("reshaped-but-complete card must pass");

    // A dropped email address fails the operation.
    let mut dropped = stored.clone();
    dropped["emails"] = serde_json::json!({});
    let err = verify_contact_round_trip(&sent, &dropped).unwrap_err();
    assert!(err.to_string().contains("emails"), "{err}");

    // A dropped scalar fails too.
    let mut dropped_note = stored.clone();
    dropped_note["note"] = serde_json::Value::Null;
    let err = verify_contact_round_trip(&sent, &dropped_note).unwrap_err();
    assert!(err.to_string().contains("note"), "{err}");

    // A dropped organization unit fails.
    let mut dropped_unit = stored.clone();
    dropped_unit["organizations"]["0"]["units"] = serde_json::json!([]);
    let err = verify_contact_round_trip(&sent, &dropped_unit).unwrap_err();
    assert!(err.to_string().contains("organizations"), "{err}");

    // A name whose COMPONENT KINDS are swapped keeps every value but
    // changes each one's role, so a value-only check would pass it.
    let mut swapped = stored.clone();
    swapped["name"]["components"] = serde_json::json!([
        { "@type": "NameComponent", "kind": "given", "value": "Doe" },
        { "@type": "NameComponent", "kind": "surname", "value": "Jane" }
    ]);
    let err = verify_contact_round_trip(&sent, &swapped).unwrap_err();
    assert!(err.to_string().contains("name component"), "{err}");
}

/// A phone's ROLE decides its EAS slot, so a backend that ADDS a
/// role-determining feature or the `home` context changes how the number
/// renders (a work voice number would appear as BusinessFaxNumber) and must
/// fail the guard; an extra feature that no slot depends on is tolerated.
#[test]
fn contact_round_trip_guard_rejects_a_backend_added_phone_role() {
    let sent = serde_json::json!({
        "@type": "Card",
        "phones": { "p0": { "@type": "Phone", "number": "+15550100",
                             "features": { "voice": true, "work": true } } },
    });
    verify_contact_round_trip(&sent, &sent).expect("an unchanged phone verifies");

    for role in ["fax", "cell", "pager"] {
        let mut stored = sent.clone();
        stored["phones"]["p0"]["features"][role] = serde_json::json!(true);
        let err = verify_contact_round_trip(&sent, &stored)
            .expect_err("a backend-added phone role must fail the guard");
        assert!(err.to_string().contains("phone"), "{err}");
    }

    let mut homed = sent.clone();
    homed["phones"]["p0"]["contexts"] = serde_json::json!({ "home": true });
    let err = verify_contact_round_trip(&sent, &homed)
        .expect_err("an added home context moves the number to a Home slot");
    assert!(err.to_string().contains("phone"), "{err}");

    // A feature no slot depends on is harmless and stays tolerated.
    let mut extra = sent.clone();
    extra["phones"]["p0"]["features"]["main"] = serde_json::json!(true);
    verify_contact_round_trip(&sent, &extra).expect("a non-role feature is tolerated");
}

/// The round-trip guard must cover the `onlineServices` and `personalInfo`
/// properties too (a dropped URL or spouse name is silent data loss), and
/// it must reject a backend that IGNORES an explicit null-out.
#[test]
fn contact_round_trip_guard_covers_urls_personal_info_and_null_outs() {
    let sent = serde_json::json!({
        "@type": "Card",
        "onlineServices": { "o0": { "@type": "OnlineService", "uri": "https://example.com/jane" } },
        "personalInfo": { "p0": { "@type": "PersonalInfo", "kind": "spouse", "value": "John Doe" } },
    });
    let stored = sent.clone();
    verify_contact_round_trip(&sent, &stored).expect("complete card must pass");

    let mut dropped_uri = stored.clone();
    dropped_uri["onlineServices"] = serde_json::json!({});
    let err = verify_contact_round_trip(&sent, &dropped_uri).unwrap_err();
    assert!(err.to_string().contains("onlineServices"), "{err}");

    let mut dropped_spouse = stored.clone();
    dropped_spouse["personalInfo"] = serde_json::json!({});
    let err = verify_contact_round_trip(&sent, &dropped_spouse).unwrap_err();
    assert!(err.to_string().contains("personalInfo"), "{err}");

    // A null-out that the backend ignored leaves the stale value behind.
    let removal = serde_json::json!({ "onlineServices": null, "personalInfo": null });
    let err = verify_contact_round_trip(&removal, &stored)
        .expect_err("an ignored null-out must fail the round-trip check");
    assert!(err.to_string().contains("null-out"), "{err}");

    // A null-out the backend honoured (key absent or empty) passes.
    let cleared = serde_json::json!({ "onlineServices": {}, "personalInfo": null });
    verify_contact_round_trip(&removal, &cleared).expect("honoured null-out must pass");
}

fn sample_carddav(vcard_body: &str) -> CarddavContact {
    CarddavContact {
        href: "u.vcf".into(),
        etag: Some("etag-1".into()),
        vcard: vcard_body.into(),
    }
}

#[test]
fn test_render_eas_contact_structured_name() {
    let v = vcard::parse_vcard_from_data(
            "BEGIN:VCARD\r\nVERSION:3.0\r\nN:Doe;Jane;Ann;Dr.;III\r\nFN:Dr. Jane Ann Doe III\r\nUID:x\r\nEND:VCARD\r\n",
        ).unwrap();
    let xml = render_eas_contact("1", &sample_carddav(&v.to_string()));
    assert!(xml.contains("<Contacts:FirstName>Jane</Contacts:FirstName>"));
    assert!(xml.contains("<Contacts:MiddleName>Ann</Contacts:MiddleName>"));
    assert!(xml.contains("<Contacts:LastName>Doe</Contacts:LastName>"));
    assert!(xml.contains("<Contacts:Suffix>III</Contacts:Suffix>"));
    assert!(xml.contains("<Contacts:Title>Dr.</Contacts:Title>"));
}

/// [MS-ASCNTC] §2.2.2.58: the `Picture` value MUST be limited to 48 KB of
/// base64 content — an oversized photo is omitted from the response and
/// rejected with status 6 on the way in.
#[test]
fn eas_contact_picture_is_capped_at_the_spec_limit() {
    let small = "A".repeat(EAS_CONTACT_PICTURE_MAX_BASE64);
    let big = "A".repeat(EAS_CONTACT_PICTURE_MAX_BASE64 + 4);
    let card = |payload: &str| {
        sample_carddav(&format!(
            "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:X\r\nN:;X;;;;\r\nPHOTO;ENCODING=b;TYPE=JPEG:{payload}\r\nEND:VCARD\r\n"
        ))
    };
    assert!(
        render_eas_contact("1", &card(&small)).contains("<Contacts:Picture>"),
        "a value at the ceiling is still sent"
    );
    assert!(
        !render_eas_contact("1", &card(&big)).contains("<Contacts:Picture>"),
        "a value over the ceiling must not be sent"
    );
    assert!(!picture_exceeds_eas_limit(&card(&small).vcard));
    assert!(picture_exceeds_eas_limit(&card(&big).vcard));
    // A data: URI carries the same payload, so the same rule applies.
    let data_uri = format!(
        "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:X\r\nPHOTO;ENCODING=b;TYPE=JPEG:data:image/jpeg;base64,{big}\r\nEND:VCARD\r\n"
    );
    assert!(picture_exceeds_eas_limit(&data_uri));
}

/// `Picture` carries no content type, so the stored photo must be labelled
/// from its magic bytes: a PNG sent as a raw base64 `Picture` used to be
/// stored as `data:image/jpeg;base64,…`, which a CardDAV client that trusts
/// the data URI then fails to render.
#[test]
fn eas_contact_picture_media_type_is_sniffed() {
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
    let gif = "R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7";
    let jpeg = "/9j/4AAQSkZJRgABAQEAYABgAAD/2wBDAAgGBgcGBQgHBwcJCQgKDBQNDAsLDBkSEw8UHRofHh0aHBwgJC4nICIsIxwcKDcpLDAxNDQ0Hyc5PTgyPC4zNDL/wAALCAABAAEBAREA/8QAFAABAAAAAAAAAAAAAAAAAAAACf/EABQQAQAAAAAAAAAAAAAAAAAAAAD/2gAIAQEAAD8AKp//2Q==";
    assert_eq!(picture_media_type(png), "image/png");
    assert_eq!(picture_media_type(gif), "image/gif");
    assert_eq!(picture_media_type(jpeg), "image/jpeg");
    // Unrecognised or undecodable payloads keep the historical default.
    assert_eq!(picture_media_type("not base64 at all!"), "image/jpeg");
    assert_eq!(picture_media_type(""), "image/jpeg");
    let mut f = EasContactFields::default();
    f.fields.push(("Picture".to_string(), png.to_string()));
    f.fields.push(("FirstName".to_string(), "Jane".to_string()));
    let v = vcard_from_eas(&f, "uid-1");
    assert!(
        v.photo()
            .is_some_and(|p| p.starts_with("data:image/png;base64,")),
        "the photo keeps its real media type: {:?}",
        v.photo()
    );
}

#[test]
fn test_render_eas_contact_addresses_phones_emails() {
    let v = vcard::parse_vcard_from_data(
            "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:X\r\nN:;X;;;;\r\nADR;TYPE=HOME:;;1 Home St;HomeTown;HS;12345;HCountry\r\nADR;TYPE=WORK:;;9 Work Rd;JobTown;JS;99999;WCountry\r\nTEL;TYPE=CELL:+100\r\nTEL;TYPE=WORK;TYPE=VOICE:+200\r\nTEL;TYPE=HOME;TYPE=VOICE:+300\r\nTEL;TYPE=FAX,WORK:+400\r\nEMAIL;TYPE=WORK:a@w\r\nEMAIL;TYPE=HOME:b@h\r\nEND:VCARD\r\n",
        ).unwrap();
    let xml = render_eas_contact("1", &sample_carddav(&v.to_string()));
    assert!(xml.contains("<Contacts:HomeAddressStreet>1 Home St</Contacts:HomeAddressStreet>"));
    assert!(xml.contains("<Contacts:BusinessAddressCity>JobTown</Contacts:BusinessAddressCity>"));
    assert!(xml.contains("<Contacts:MobilePhoneNumber>+100</Contacts:MobilePhoneNumber>"));
    assert!(xml.contains("<Contacts:BusinessPhoneNumber>+200</Contacts:BusinessPhoneNumber>"));
    assert!(xml.contains("<Contacts:HomePhoneNumber>+300</Contacts:HomePhoneNumber>"));
    assert!(xml.contains("<Contacts:BusinessFaxNumber>+400</Contacts:BusinessFaxNumber>"));
    assert!(xml.contains("<Contacts:Email1Address>a@w</Contacts:Email1Address>"));
    assert!(xml.contains("<Contacts:Email2Address>b@h</Contacts:Email2Address>"));
}

#[test]
fn test_render_eas_contact_misc_fields() {
    let v = vcard::parse_vcard_from_data(
            "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:X\r\nN:;X;;;;\r\nNOTE:Line1\\nLine2\r\nBDAY:19700131\r\nANNIVERSARY:19950604\r\nPHOTO;ENCODING=b;TYPE=JPEG:QUJD\r\nURL:https://x\r\nNICKNAME:Bobby\r\nX-AS-SPOUSE:Spousey\r\nX-AS-CHILD:KidOne\r\nEND:VCARD\r\n",
        ).unwrap();
    let xml = render_eas_contact("1", &sample_carddav(&v.to_string()));
    assert!(xml.contains("<AirSyncBase:Body>"));
    assert!(xml.contains("Line1\nLine2"));
    assert!(xml.contains("<Contacts:Birthday>1970-01-31T00:00:00.000Z</Contacts:Birthday>"));
    assert!(xml.contains("<Contacts:Picture>QUJD</Contacts:Picture>"));
    assert!(xml.contains("<Contacts:WebPage>https://x</Contacts:WebPage>"));
    assert!(xml.contains("<Contacts2:NickName>Bobby</Contacts2:NickName>"));
    assert!(xml.contains("<Contacts:Spouse>Spousey</Contacts:Spouse>"));
    assert!(xml.contains("<Contacts:Child>KidOne</Contacts:Child>"));
}

#[test]
fn test_parse_eas_add_to_vcard() {
    let xml = "<Add><ServerId></ServerId><ClientId>42</ClientId><ApplicationData>\
            <Contacts:FirstName>Jane</Contacts:FirstName><Contacts:LastName>Doe</Contacts:LastName>\
            <Contacts:Email1Address>jane@ex</Contacts:Email1Address>\
            <Contacts:MobilePhoneNumber>+1</Contacts:MobilePhoneNumber>\
            <Contacts:BusinessAddressCity>Metropolis</Contacts:BusinessAddressCity>\
            <Contacts:Birthday>1970-01-31T00:00:00.000Z</Contacts:Birthday>\
            <Contacts:CompanyName>Acme</Contacts:CompanyName><Contacts:Department>RD</Contacts:Department>\
            <Contacts:Spouse>John</Contacts:Spouse>\
            <Contacts:Children><Contacts:Child>A</Contacts:Child></Contacts:Children>\
            </ApplicationData></Add>";
    let muts = parse_contacts_mutations(xml).unwrap();
    assert_eq!(muts.len(), 1);
    let ContactsMutation::Add { vcard: vtxt, .. } = &muts[0] else {
        panic!("expected Add");
    };
    let v = vcard::parse_vcard_from_data(vtxt).unwrap();
    assert_eq!(v.structured_name().unwrap().given, "Jane");
    assert_eq!(v.emails(), vec!["jane@ex"]);
    assert!(v.typed_phones().iter().any(|t| t.has_type("cell")));
    assert_eq!(v.addresses()[0].locality, "Metropolis");
    assert_eq!(v.bday().unwrap(), "19700131");
    assert_eq!(v.spouse(), Some("John"));
    assert_eq!(v.children(), ["A"]);
    assert_eq!(v.org().unwrap()[0], "Acme");
    assert_eq!(v.department().unwrap(), "RD");
}

#[test]
fn test_merge_partial_change() {
    let old = vcard::parse_vcard_from_data(
        "BEGIN:VCARD\r\nVERSION:3.0\r\nN:Old;Name;;;\r\nEMAIL:old@e\r\nTEL:+111\r\nEND:VCARD\r\n",
    )
    .unwrap();
    let new =
        vcard::parse_vcard_from_data("BEGIN:VCARD\r\nVERSION:3.0\r\nN:;New;;;;\r\nEND:VCARD\r\n")
            .unwrap();
    let present: HashSet<String> = [K_NAME.to_string()].into_iter().collect();
    let merged = merge_vcards(&old, &new, &present);
    assert_eq!(merged.structured_name().unwrap().given, "New");
    assert!(merged.structured_name().unwrap().family.is_empty());
    assert_eq!(merged.emails(), vec!["old@e"]);
    assert_eq!(merged.phones(), vec!["+111"]);
}

/// `kind` selects the EAS field for `personalInfo` (Spouse vs Child), so a
/// backend that exchanges two kinds must fail the guard even though every
/// *value* survived.
#[test]
fn contact_round_trip_guard_checks_personal_info_kinds() {
    let sent = serde_json::json!({
        "@type": "Card",
        "personalInfo": {
            "spouse": { "@type": "PersonalInfo", "kind": "spouse", "value": "Alex" },
            "child": { "@type": "PersonalInfo", "kind": "child", "value": "Sam" }
        },
    });
    let kept = serde_json::json!({
        "@type": "Card",
        "personalInfo": {
            "0": { "@type": "PersonalInfo", "kind": "child", "value": "Sam" },
            "1": { "@type": "PersonalInfo", "kind": "spouse", "value": "Alex" }
        },
    });
    verify_contact_round_trip(&sent, &kept).expect("re-keyed / reordered kinds verify");

    let swapped = serde_json::json!({
        "@type": "Card",
        "personalInfo": {
            "0": { "@type": "PersonalInfo", "kind": "child", "value": "Alex" },
            "1": { "@type": "PersonalInfo", "kind": "spouse", "value": "Sam" }
        },
    });
    let err = verify_contact_round_trip(&sent, &swapped)
        .expect_err("exchanged kinds must fail the guard");
    assert!(format!("{err}").contains("personalInfo"), "{err}");

    let dropped = serde_json::json!({ "@type": "Card" });
    assert!(verify_contact_round_trip(&sent, &dropped).is_err());
}

/// EAS `FileAs` rides in a native `file-as:` keyword (JSContact has no
/// FileAs field): a backend that drops it must fail the guard instead of
/// mirroring a value no later read can reproduce.
#[test]
fn contact_round_trip_guard_checks_file_as() {
    let sent = serde_json::json!({
        "@type": "Card",
        "keywords": { "file-as:Smith, John": true },
    });
    let kept = serde_json::json!({
        "@type": "Card",
        "keywords": { "file-as:Smith, John": true },
    });
    verify_contact_round_trip(&sent, &kept).expect("an intact fileAs verifies");

    // A backend that stores the pre-keyword extension still round-trips
    // the VALUE, so the guard must accept it.
    let as_extension = serde_json::json!({
        "@type": "Card",
        "io.exchange-gateway/fileAs": "Smith, John",
    });
    verify_contact_round_trip(&sent, &as_extension)
        .expect("the legacy extension form carries the same value");

    let dropped = serde_json::json!({ "@type": "Card" });
    let err = verify_contact_round_trip(&sent, &dropped)
        .expect_err("a dropped fileAs must fail the guard");
    assert!(format!("{err}").contains("fileAs"), "{err}");
}

/// A non-ASCII local part must match the stored address: the request target
/// is normalised with `normalize_email`, so the stored side must use the
/// SAME normalisation instead of ASCII-only lower-casing.
#[test]
fn jscard_email_match_is_unicode_aware() {
    let card = serde_json::json!({
        "@type": "Card",
        "emails": { "e1": { "@type": "EmailAddress", "address": "Éva@Example.com" } },
    });
    let target = crate::util::normalize_email("éva@example.com");
    assert!(
        jscard_has_email(&card, target.as_ref()),
        "an accented local part must match its normalised form"
    );
    let other = crate::util::normalize_email("adam@example.com");
    assert!(!jscard_has_email(&card, other.as_ref()));
}

/// The round-trip guard must actually verify ANNIVERSARIES: a JSCalendar
/// `PartialDate` keeps its value in numeric fields, so a string-only leaf
/// walk saw nothing and a backend that dropped the anniversary still
/// verified.
#[test]
fn contact_round_trip_guard_checks_partial_date_anniversaries() {
    let sent = serde_json::json!({
        "@type": "Card",
        "anniversaries": {
            "a1": {
                "@type": "Anniversary",
                "kind": "wedding",
                "date": { "@type": "PartialDate", "year": 2001, "month": 6, "day": 15 }
            }
        },
    });
    let kept = serde_json::json!({
        "@type": "Card",
        "anniversaries": {
            "0": {
                "@type": "Anniversary",
                "kind": "wedding",
                "date": { "@type": "PartialDate", "year": 2001, "month": 6, "day": 15 }
            }
        },
    });
    verify_contact_round_trip(&sent, &kept).expect("an intact anniversary verifies");

    let dropped = serde_json::json!({ "@type": "Card" });
    let err = verify_contact_round_trip(&sent, &dropped)
        .expect_err("a dropped anniversary must fail the guard");
    assert!(format!("{err}").contains("anniversaries"), "{err}");

    let different = serde_json::json!({
        "@type": "Card",
        "anniversaries": {
            "0": {
                "@type": "Anniversary",
                "date": { "@type": "PartialDate", "year": 2001, "month": 6, "day": 16 }
            }
        },
    });
    assert!(
        verify_contact_round_trip(&sent, &different).is_err(),
        "a different date must not verify"
    );

    // Exchanging the two ROLES keeps the date set identical; only a
    // kind-aware comparison catches it.
    let sent_pair = serde_json::json!({
        "@type": "Card",
        "anniversaries": {
            "birth": {
                "@type": "Anniversary",
                "kind": "birth",
                "date": { "@type": "PartialDate", "year": 1980, "month": 1, "day": 2 }
            },
            "wedding": {
                "@type": "Anniversary",
                "kind": "wedding",
                "date": { "@type": "PartialDate", "year": 2001, "month": 6, "day": 15 }
            }
        },
    });
    let swapped = serde_json::json!({
        "@type": "Card",
        "anniversaries": {
            "birth": {
                "@type": "Anniversary",
                "kind": "birth",
                "date": { "@type": "PartialDate", "year": 2001, "month": 6, "day": 15 }
            },
            "wedding": {
                "@type": "Anniversary",
                "kind": "wedding",
                "date": { "@type": "PartialDate", "year": 1980, "month": 1, "day": 2 }
            }
        },
    });
    verify_contact_round_trip(&sent_pair, &sent_pair.clone())
        .expect("an intact anniversary pair verifies");
    assert!(
        verify_contact_round_trip(&sent_pair, &swapped).is_err(),
        "swapping the birth and wedding dates must fail the guard"
    );
}

/// Phone comparison must keep a SIGNIFICANT leading `+`: dropping it
/// would accept a backend that removed the international prefix.
#[test]
fn contact_round_trip_guard_keeps_a_leading_plus_in_phone_numbers() {
    let sent = serde_json::json!({
        "@type": "Card",
        "phones": { "p1": { "@type": "Phone", "number": "+1 (555) 010-2000" } },
    });
    let same = serde_json::json!({
        "@type": "Card",
        "phones": { "p1": { "@type": "Phone", "number": "+15550102000" } },
    });
    verify_contact_round_trip(&sent, &same).expect("formatting differences alone must verify");

    let stripped = serde_json::json!({
        "@type": "Card",
        "phones": { "p1": { "@type": "Phone", "number": "15550102000" } },
    });
    assert!(
        verify_contact_round_trip(&sent, &stripped).is_err(),
        "a dropped international prefix must fail the guard"
    );
}

/// The CardDAV photo classifier separates a decodable photo, an
/// intentionally unsupported value and MALFORMED inline data (a backend
/// error the caller must not cache as "no photo").
#[test]
fn classify_carddav_photo_matrix() {
    // A COMPLETE 1x1 PNG: a signature alone is not a servable image.
    let png = base64::engine::general_purpose::STANDARD
            .decode(
                "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==",
            )
            .unwrap();
    let png_b64 = base64::engine::general_purpose::STANDARD.encode(&png);
    let data_uri = format!("data:image/png;base64,{png_b64}");
    match classify_carddav_photo(&data_uri, 1024) {
        CarddavPhoto::Found(bytes, mime) => {
            assert_eq!(mime, "image/png");
            assert_eq!(bytes, png);
        }
        _ => panic!("a valid data: URI must decode"),
    }
    // Non-image bytes that still DECODE must be malformed, never a servable
    // photo: a signature-only PNG or arbitrary text must not seed the
    // shared photo store (a later repaired photo would then be ignored).
    let sig_only = base64::engine::general_purpose::STANDARD
        .encode([0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
    assert!(
        matches!(
            classify_carddav_photo(&format!("data:image/png;base64,{sig_only}"), 1024),
            CarddavPhoto::Malformed
        ),
        "a signature-only PNG is malformed"
    );
    let text = base64::engine::general_purpose::STANDARD.encode(b"not an image");
    assert!(
        matches!(
            classify_carddav_photo(&format!("data:image/jpeg;base64,{text}"), 1024),
            CarddavPhoto::Malformed
        ),
        "decodable non-image bytes are malformed"
    );
    assert!(
        matches!(
            classify_carddav_photo("http://example.com/p.png", 1024),
            CarddavPhoto::Skip(_)
        ),
        "a remote reference is intentionally unsupported, not malformed"
    );
    assert!(
        matches!(classify_carddav_photo(&data_uri, 4), CarddavPhoto::Skip(_)),
        "an oversized photo is absent, not malformed"
    );
    assert!(
        matches!(
            classify_carddav_photo("data:image/png;base64,%%%", 1024),
            CarddavPhoto::Malformed
        ),
        "undecodable inline data is a backend error"
    );
    // A zero-byte inline image is malformed, not an empty photo: caching it
    // would suppress a later repaired photo.
    assert!(
        matches!(
            classify_carddav_photo("data:image/png;base64,", 1024),
            CarddavPhoto::Malformed
        ),
        "an empty inline image must not be cached as a photo"
    );
    // Exactly at the cap is accepted; one byte over is skipped.
    let len = png.len();
    assert!(
        matches!(
            classify_carddav_photo(&data_uri, len),
            CarddavPhoto::Found(bytes, _) if bytes.len() == len
        ),
        "a photo exactly at the cap must be accepted"
    );
    assert!(
        matches!(
            classify_carddav_photo(&data_uri, len - 1),
            CarddavPhoto::Skip(_)
        ),
        "a photo one byte over the cap is absent"
    );
}

/// The bounded decoder refuses to allocate more than the cap and never
/// accepts a payload that decodes past it.
#[test]
fn decode_photo_data_capped_bounds_the_output() {
    let big = base64::engine::general_purpose::STANDARD.encode(vec![7u8; 4096]);
    let uri = format!("data:image/png;base64,{big}");
    assert!(
        decode_photo_data_capped(&uri, 4096).is_some_and(|(bytes, _)| bytes.len() == 4096),
        "a payload at the cap decodes"
    );
    assert!(
        decode_photo_data_capped(&uri, 4095).is_none(),
        "a payload over the cap is refused"
    );
    // Whitespace that a strict decoder rejects must not reach the decoder
    // as a huge allocation; it is simply malformed.
    let padded = format!("data:image/png;base64,{}", " ".repeat(1_000_000));
    assert!(decode_photo_data_capped(&padded, 16).is_none());
}

#[test]
fn test_legacy_vcard_passthrough() {
    let xml = "<Add><ServerId>x</ServerId><vCard>BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Y\r\nEND:VCARD\r\n</vCard></Add>";
    let muts = parse_contacts_mutations(xml).unwrap();
    assert_eq!(muts.len(), 1);
    assert!(matches!(&muts[0], ContactsMutation::Add { .. }));
}

#[test]
fn test_note_body_is_preserved_on_add_and_change() {
    let add = "<Add><ServerId>x</ServerId><ApplicationData>\
            <Contacts:FirstName>N</Contacts:FirstName>\
            <AirSyncBase:Body><AirSyncBase:Type>1</AirSyncBase:Type>\
            <AirSyncBase:Data>This is the note</AirSyncBase:Data>\
            </AirSyncBase:Body></ApplicationData></Add>";
    let muts = parse_contacts_mutations(add).unwrap();
    let ContactsMutation::Add { vcard, .. } = &muts[0] else {
        panic!("expected Add");
    };
    let v = vcard::parse_vcard_from_data(vcard).unwrap();
    assert_eq!(v.note(), Some("This is the note"));

    let change = "<Change><ServerId>s1</ServerId><ApplicationData>\
            <AirSyncBase:Body><AirSyncBase:Type>1</AirSyncBase:Type>\
            <AirSyncBase:Data>updated</AirSyncBase:Data>\
            </AirSyncBase:Body></ApplicationData></Change>";
    let muts = parse_contacts_mutations(change).unwrap();
    let ContactsMutation::Change { vcard, present, .. } = &muts[0] else {
        panic!("expected Change");
    };
    let v = vcard::parse_vcard_from_data(vcard).unwrap();
    assert_eq!(v.note(), Some("updated"));
    assert!(present.contains(K_NOTE));
}

#[test]
fn photo_blob_id_skips_a_uri_only_photo_for_the_downloadable_one() {
    let card = serde_json::json!({
        "media": {
            "m0": {"kind": "photo", "uri": "https://example.com/a.jpg"},
            "m1": {"kind": "photo", "blobId": "b1"}
        }
    });
    assert_eq!(photo_blob_id(&card), Some("b1".to_string()));
    let none = serde_json::json!({"media": {"m0": {"kind": "photo", "uri": "x"}}});
    assert_eq!(photo_blob_id(&none), None);
}

/// The photo must be verified by KIND, not by the `blobId` the client
/// sent: Stalwart re-derives a contact-scoped id on read, so an id
/// comparison rejected EVERY write that carried a photo.
#[test]
fn round_trip_check_verifies_the_photo_by_kind_not_blob_id() {
    let sent = serde_json::json!({
        "media": {"m0": {"kind": "photo", "blobId": "upload-1"}},
        "name": {"components": [{"kind": "given", "value": "Jane"}]}
    });
    let rederived = serde_json::json!({
        "media": {"m0": {"kind": "photo", "blobId": "b-contact-scoped"}},
        "name": {"components": [{"kind": "given", "value": "Jane"}]}
    });
    verify_contact_round_trip(&sent, &rederived).expect("a re-derived blob id is the same photo");

    let dropped = serde_json::json!({
        "name": {"components": [{"kind": "given", "value": "Jane"}]}
    });
    assert!(
        verify_contact_round_trip(&sent, &dropped).is_err(),
        "a dropped photo must fail the check"
    );

    let mut cleared = sent.clone();
    cleared["media"] = serde_json::Value::Null;
    assert!(
        verify_contact_round_trip(&cleared, &rederived).is_err(),
        "a null-out that kept the photo must fail the check"
    );
    verify_contact_round_trip(&cleared, &dropped).expect("a cleared photo is absent");
}

#[tokio::test]
async fn photo_round_trip_downloads_a_re_derived_blob_and_compares_the_bytes() {
    use super::contact_test_support::{session_json, state_for};
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path},
    };
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/session"))
        .respond_with(ResponseTemplate::new(200).set_body_json(session_json(&server.uri())))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/download/acct/b-new"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"photo-bytes".to_vec()))
        .mount(&server)
        .await;

    let state = state_for(&server.uri()).await;
    let jmap = state.jmap_client.as_ref().unwrap();
    let secret = secrecy::SecretString::from("pw".to_string());
    let stored = serde_json::json!({"media": {"m0": {"kind": "photo", "blobId": "b-new"}}});

    verify_contact_photo_round_trip(jmap, "u", &secret, "upload-1", b"photo-bytes", &stored)
        .await
        .expect("the stored bytes match what was sent");

    assert!(
        verify_contact_photo_round_trip(jmap, "u", &secret, "upload-1", b"other", &stored)
            .await
            .is_err(),
        "different stored bytes must fail"
    );
    assert!(
        verify_contact_photo_round_trip(
            jmap,
            "u",
            &secret,
            "upload-1",
            b"photo-bytes",
            &serde_json::json!({})
        )
        .await
        .is_err(),
        "a missing photo must fail"
    );

    // The uploaded id comes back verbatim: no download is needed, so even
    // a server that cannot serve the blob verifies.
    let same = serde_json::json!({"media": {"m0": {"kind": "photo", "blobId": "upload-1"}}});
    verify_contact_photo_round_trip(jmap, "u", &secret, "upload-1", b"photo-bytes", &same)
        .await
        .expect("an echoed upload id needs no download");
}

#[test]
fn contact_address_records_detect_a_swap_but_tolerate_rekey() {
    let sent = serde_json::json!({
        "a0": {"@type":"Address","contexts":{"home":true},"locality":"Springfield",
               "street":{"s0":{"kind":"name","value":"1 Main St"}}},
        "a1": {"@type":"Address","contexts":{"work":true},"locality":"Metropolis"}
    });
    // Same fields, re-keyed (a0/a1, s0) — must still match.
    let rekeyed = serde_json::json!({
        "a5": {"@type":"Address","contexts":{"home":true},"locality":"Springfield",
               "street":{"s9":{"kind":"name","value":"1 Main St"}}},
        "a2": {"@type":"Address","contexts":{"work":true},"locality":"Metropolis"}
    });
    // Cities swapped BETWEEN the two addresses — a per-leaf set would pass
    // this (both strings survive); the record comparison must not.
    let swapped = serde_json::json!({
        "a0": {"@type":"Address","contexts":{"home":true},"locality":"Metropolis",
               "street":{"s0":{"kind":"name","value":"1 Main St"}}},
        "a1": {"@type":"Address","contexts":{"work":true},"locality":"Springfield"}
    });
    let want = contact_address_records(&sent);
    assert_eq!(
        want,
        contact_address_records(&rekeyed),
        "re-keying keeps grouping"
    );
    let got = contact_address_records(&swapped);
    assert!(
        want.iter().any(|w| !got.contains(w)),
        "a swap between addresses must produce a differing record set"
    );
}

/// Address fields are compared as SEPARATE typed values, so a delimiter a
/// value contains cannot make two distinct addresses alias: locality
/// `A region=B`/region `C` must NOT equal locality `A`/region `B region=C`
/// (a joined `"... locality=A region=B region=C"` string would).
#[test]
fn contact_address_records_do_not_alias_on_delimiter_like_values() {
    let one = serde_json::json!({
        "a0": {"@type":"Address","locality":"A region=B","region":"C"}
    });
    let two = serde_json::json!({
        "a0": {"@type":"Address","locality":"A","region":"B region=C"}
    });
    assert_ne!(
        contact_address_records(&one),
        contact_address_records(&two),
        "distinct field groupings must not compare equal"
    );
}

/// The phone verifier must read `contexts` in the MAP form the gateway
/// actually writes (`{"home":true}`): reading only the array form compared
/// empty-vs-empty and accepted a backend that dropped the `home` context,
/// which re-renders the number in the wrong EAS slot.
#[test]
fn contact_round_trip_guard_reads_phone_contexts_in_the_map_form() {
    let sent = serde_json::json!({
        "@type": "Card",
        "phones": { "p1": { "@type": "Phone", "number": "+15550102000",
                             "contexts": {"home": true} } },
    });
    let kept = serde_json::json!({
        "@type": "Card",
        "phones": { "p1": { "@type": "Phone", "number": "+15550102000",
                             "contexts": {"home": true} } },
    });
    verify_contact_round_trip(&sent, &kept).expect("an intact home context verifies");

    let dropped = serde_json::json!({
        "@type": "Card",
        "phones": { "p1": { "@type": "Phone", "number": "+15550102000",
                             "contexts": {} } },
    });
    assert!(
        verify_contact_round_trip(&sent, &dropped).is_err(),
        "a dropped home context must fail the guard"
    );
}

#[test]
fn validate_image_structure_rejects_signature_only_and_accepts_complete() {
    let png = base64::engine::general_purpose::STANDARD
            .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==")
            .unwrap();
    assert!(validate_image_structure(&png), "a complete PNG is accepted");
    let png_sig = [0x89u8, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    assert!(
        !validate_image_structure(&png_sig),
        "signature-only PNG is rejected"
    );

    // SOI + SOF0 + EOI is accepted; SOI alone is not.
    let jpeg = [0xFFu8, 0xD8, 0xFF, 0xC0, 0x00, 0x02, 0xFF, 0xD9];
    assert!(validate_image_structure(&jpeg));
    assert!(!validate_image_structure(&[0xFFu8, 0xD8, 0xFF]));

    // GIF needs the 0x3B trailer.
    let gif = b"GIF89a\x01\x00\x01\x00\x00\x00\x00;".to_vec();
    assert!(validate_image_structure(&gif));
    let gif_trunc = b"GIF89a\x01\x00\x01\x00\x00\x00\x00".to_vec();
    assert!(!validate_image_structure(&gif_trunc));
}

/// The contact-photo ceiling is `min(configured max_attachment_bytes,
/// DEFAULT_MAX_ATTACHMENT_BYTES)`: a LOWER operator bound wins (its memory
/// limit must hold), and a higher one is clamped to the value the MAPI
/// `has_photo` indicator classifies against, so the advertised set and the
/// served set always agree.
#[test]
fn contact_photo_cap_is_the_lower_of_the_configured_and_default_ceilings() {
    let mut cfg = crate::config::Config::default();
    let default_cap = crate::config::DEFAULT_MAX_ATTACHMENT_BYTES;

    cfg.max_attachment_bytes = default_cap / 4;
    assert_eq!(super::contact_photo_cap(&cfg), default_cap / 4);

    cfg.max_attachment_bytes = default_cap;
    assert_eq!(super::contact_photo_cap(&cfg), default_cap);

    cfg.max_attachment_bytes = default_cap * 2;
    assert_eq!(super::contact_photo_cap(&cfg), default_cap);

    // One byte past the default is still clamped TO the default.
    cfg.max_attachment_bytes = default_cap + 1;
    assert_eq!(super::contact_photo_cap(&cfg), default_cap);

    // The accessor floors a nonsensical value at 1 KiB, and the photo cap
    // must not undercut that floor.
    cfg.max_attachment_bytes = 0;
    assert_eq!(super::contact_photo_cap(&cfg), 1024);
}

/// The single-resource vCard ceiling must FIT a maximum-size photo (base64
/// inflates by 4/3 and RFC 6350 §3.2 folding adds 3 octets per 74) while still
/// being derived from — and lowered by — the configured attachment cap.
#[test]
fn contact_vcard_body_cap_fits_a_max_size_photo() {
    let cfg = crate::config::Config::default();
    let photo = super::contact_photo_cap(&cfg);
    let cap = super::contact_vcard_body_cap(&cfg);
    assert!(
        cap > photo,
        "the vCard cap ({cap}) must exceed the {photo}-byte photo ceiling"
    );

    // Measure the REAL worst case instead of re-asserting the cap's own
    // formula: a vCard carrying a maximum-size photo is base64 (ceil(photo/3)*4
    // octets) and then folded by the serializer at 75 octets per physical line
    // (RFC 6350 §3.2), which adds CRLF + space for every continuation line. A
    // cap that only counted the base64 length rejects a legitimate
    // maximum-size photo.
    let base64_len = photo.div_ceil(3) * 4;
    let card = crate::vcard::Vcard {
        properties: vec![crate::vcard::Property::Photo("A".repeat(base64_len))],
    };
    let serialized = card.to_string();
    assert!(
        serialized.len() <= cap,
        "a serialized maximum-size photo vCard ({} bytes) must fit the {cap}-byte cap \
         derived for a {photo}-byte photo",
        serialized.len()
    );

    // A LOWER configured attachment ceiling lowers both caps: the operator's
    // memory bound wins over the fixed default.
    let cfg = crate::config::Config {
        max_attachment_bytes: 3 * 1024,
        ..crate::config::Config::default()
    };
    assert_eq!(super::contact_photo_cap(&cfg), 3 * 1024);
    assert!(super::contact_vcard_body_cap(&cfg) < cap);
}

/// A receipt echoes a client-supplied ServerId, which can contain XML-special
/// characters (`&`, `<`, quotes). It MUST be escaped so the Sync reply stays
/// well-formed. Pinned so a future renderer change cannot drop the escaping.
#[test]
fn render_contacts_mutation_responses_escapes_client_server_ids() {
    let results = vec![
        ContactsMutationResult {
            server_id: "contact-a&b<c>\"d".to_string(),
            status: "1",
            op_kind: ContactsOpKind::Change,
        },
        ContactsMutationResult {
            server_id: "contact-e&f".to_string(),
            status: "6",
            op_kind: ContactsOpKind::Delete,
        },
    ];
    let xml = render_contacts_mutation_responses(&results);
    assert!(
        !xml.contains("a&b") && xml.contains("a&amp;b&lt;c&gt;"),
        "the ServerId must be XML-escaped: {xml}"
    );
    assert!(
        xml.contains("e&amp;f"),
        "the delete id must be escaped: {xml}"
    );
    assert!(xml.starts_with("<Responses>") && xml.ends_with("</Responses>"));
}

/// The receipt bound must cover the id a FAILED `Add` echoes.
///
/// A successful `Add` is acknowledged with the gateway-minted
/// `contact-<32 hex>` ServerId, but a failed one repeats the id the client
/// SUPPLIED (the parser accepts it unbounded). Sizing the bound on the minted
/// placeholder alone under-reserves the failure receipt, and the receipts-only
/// Sync fallback would then exceed the response ceiling after its writes had
/// committed. Mutation caught: bounding every `Add` receipt by the placeholder.
#[test]
fn receipt_bound_covers_the_client_server_id_a_failed_add_echoes() {
    let supplied = "s".repeat(300);
    let mutations = vec![ContactsMutation::Add {
        client_id: Some("c1".to_string()),
        server_id: supplied.clone(),
        vcard: "BEGIN:VCARD\r\nFN:A\r\nEND:VCARD\r\n".to_string(),
    }];
    let bound = super::contacts_mutation_receipt_bound(&mutations);
    // The WORST-CASE receipt for this mutation is the FAILURE echo of the
    // client's own id (an escaping-heavy id expands further still).
    let failure = super::render_contacts_mutation_responses(&[ContactsMutationResult {
        server_id: supplied.clone(),
        status: "6",
        op_kind: ContactsOpKind::Add,
    }]);
    assert!(
        failure.len() <= bound,
        "the bound ({bound}) must cover a failed Add's echoed id ({} bytes)",
        failure.len()
    );
    // An escaping-heavy id is the true worst case: the bound must cover it too.
    let escaped = "<&>".repeat(100);
    let mutations = vec![ContactsMutation::Add {
        client_id: Some("c1".to_string()),
        server_id: escaped.clone(),
        vcard: "BEGIN:VCARD\r\nFN:A\r\nEND:VCARD\r\n".to_string(),
    }];
    let bound = super::contacts_mutation_receipt_bound(&mutations);
    let failure = super::render_contacts_mutation_responses(&[ContactsMutationResult {
        server_id: escaped,
        status: "6",
        op_kind: ContactsOpKind::Add,
    }]);
    assert!(
        failure.len() <= bound,
        "the bound ({bound}) must cover an escaping-heavy failed Add id ({} bytes)",
        failure.len()
    );
}

/// Control: a successful `Add` receipt (the minted `contact-<32 hex>` form) also
/// fits the bound, so the larger of the two outcomes really is what is reserved.
#[test]
fn receipt_bound_covers_the_minted_id_of_a_successful_add() {
    let mutations = vec![ContactsMutation::Add {
        client_id: Some("c1".to_string()),
        server_id: "short".to_string(),
        vcard: "BEGIN:VCARD\r\nFN:A\r\nEND:VCARD\r\n".to_string(),
    }];
    let bound = super::contacts_mutation_receipt_bound(&mutations);
    let success = super::render_contacts_mutation_responses(&[ContactsMutationResult {
        server_id: format!("contact-{}", "0".repeat(32)),
        status: "1",
        op_kind: ContactsOpKind::Add,
    }]);
    assert!(
        success.len() <= bound,
        "the bound ({bound}) must cover a successful Add's minted id ({} bytes)",
        success.len()
    );
    assert!(
        bound <= success.len() + 8,
        "the bound must stay tight (one byte of status + wrappers): {bound}"
    );
}

/// The three-way classification of `plan_contact_diff`: an unseen href is an
/// Add, a seen href with a different ETag is a Change, an unchanged href is
/// nothing, and a mapped row whose href vanished is a Delete. Mutation caught:
/// comparing ServerIds instead of hrefs, or treating an ETag mismatch as an Add
/// (which would hand the client a second ServerId for one contact).
#[test]
fn plan_contact_diff_classifies_add_change_and_delete() {
    let row = |href: &str, server_id: &str, etag: &str| crate::storage::ContactRow {
        id: 0,
        owner: "u".to_string(),
        carddav_href: href.to_string(),
        server_id: server_id.to_string(),
        etag: Some(etag.to_string()),
        vcard: None,
        updated_at: None,
    };
    let contact = |href: &str, etag: &str| CarddavContact {
        href: href.to_string(),
        etag: Some(etag.to_string()),
        vcard: "BEGIN:VCARD\r\nFN:A\r\nEND:VCARD\r\n".to_string(),
    };
    let current = vec![
        contact("same.vcf", "\"e1\""),
        contact("edited.vcf", "\"e2-new\""),
        contact("new.vcf", "\"e3\""),
    ];
    let delivered = vec![
        row("same.vcf", "contact-same", "\"e1\""),
        row("edited.vcf", "contact-edited", "\"e2-old\""),
        row("gone.vcf", "contact-gone", "\"e0\""),
    ];

    let plan = super::plan_contact_diff(&current, &delivered, None);
    assert_eq!(plan.adds.len(), 1, "only the unseen href is an Add");
    assert_eq!(plan.adds[0].0, super::contact_server_id("new.vcf"));
    assert_eq!(plan.changes.len(), 1, "only the changed ETag is a Change");
    assert_eq!(plan.changes[0].0, "contact-edited");
    assert_eq!(
        plan.deletes,
        vec!["contact-gone".to_string()],
        "only the vanished href is a Delete"
    );
}

/// A CardDAV spelling change between two listings (`a.vcf` vs
/// `/dav/card/u/a.vcf`, RFC 4918 §9.1) must NOT churn the delivered ServerId:
/// the same resource matches by RESOLVED identity, so it is an unchanged entry
/// (or a Change when the ETag moved), never a Delete + Add pair.
///
/// Mutation caught: dropping `href_base` from the comparison (raw hrefs), which
/// emits a Delete for the stored spelling and an Add under a NEW ServerId for
/// the same contact — a full contact churn whenever an oversized REPORT falls
/// back to PROPFIND.
#[test]
fn plan_contact_diff_keeps_the_server_id_across_an_href_spelling_change() {
    let row = |href: &str, server_id: &str, etag: &str| crate::storage::ContactRow {
        id: 0,
        owner: "u".to_string(),
        carddav_href: href.to_string(),
        server_id: server_id.to_string(),
        etag: Some(etag.to_string()),
        vcard: None,
        updated_at: None,
    };
    let contact = |href: &str, etag: &str| CarddavContact {
        href: href.to_string(),
        etag: Some(etag.to_string()),
        vcard: "BEGIN:VCARD\r\nFN:A\r\nEND:VCARD\r\n".to_string(),
    };
    let base = Some("http://dav.example/dav/card/u/");
    let current = vec![
        contact("a.vcf", "\"e1\""),
        contact("/dav/card/u/b.vcf", "\"e2-new\""),
    ];
    let delivered = vec![
        row("/dav/card/u/a.vcf", "contact-a", "\"e1\""),
        row("b.vcf", "contact-b", "\"e2-old\""),
    ];

    let plan = super::plan_contact_diff(&current, &delivered, base);
    assert!(
        plan.adds.is_empty(),
        "a spelling change is not a new contact: {:?}",
        plan.adds.iter().map(|(id, _)| id).collect::<Vec<_>>()
    );
    assert_eq!(
        plan.deletes,
        Vec::<String>::new(),
        "the stored spelling must not be reported as deleted"
    );
    assert_eq!(plan.changes.len(), 1, "only the ETag change is a Change");
    assert_eq!(
        plan.changes[0].0, "contact-b",
        "the delivered ServerId is preserved across the spelling change"
    );
    assert!(
        plan.changes[0].1.href.contains("b.vcf"),
        "the CURRENT spelling is delivered"
    );

    // Control: without a base the two spellings are different resources, so the
    // same input DOES churn — this is exactly what the identity comparison
    // prevents on the CardDAV path.
    let raw = super::plan_contact_diff(&current, &delivered, None);
    assert_eq!(raw.adds.len(), 2);
    assert_eq!(raw.deletes.len(), 2);
}
