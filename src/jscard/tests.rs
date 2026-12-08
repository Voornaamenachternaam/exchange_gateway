use super::{
    Adr, Parameter, Value, Vcard, jscard_to_vcard, json, preserve_foreign_keywords, vcard,
    vcard_to_jscard,
};

fn sample_vcard() -> Vcard {
    let text = "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:contact-1\r\nN:Smith;John;Quincy;Dr.;Jr.\r\nFN:Dr. John Quincy Smith Jr.\r\nORG:Acme;Engineering\r\nTITLE:Researcher\r\nEMAIL;TYPE=WORK;PREF=1:john@work.example\r\nEMAIL;TYPE=HOME:john@home.example\r\nTEL;TYPE=CELL:+1 555 0100\r\nTEL;TYPE=WORK;TYPE=VOICE:+1 555 0200\r\nTEL;TYPE=HOME;TYPE=FAX:+1 555 0300\r\nADR;TYPE=HOME:;;1 Main St;Springfield;IL;62701;USA\r\nADR;TYPE=WORK:;;2 Corp Ave;Metropolis;NY;10001;USA\r\nNOTE:Hello\\nWorld\r\nBDAY:19700131\r\nNICKNAME:Johnny\r\nURL:https://john.example\r\nX-FILEAS:Smith, John\r\nX-AS-SPOUSE:Jane\r\nX-AS-CHILD:Little\r\nEND:VCARD\r\n";
    vcard::parse_vcard_from_data(text).unwrap()
}

#[test]
fn vcard_to_jscard_full_and_back() {
    let v = sample_vcard();
    let card = vcard_to_jscard(&v, "contact-1", None);
    assert_eq!(card["@type"].as_str(), Some("Card"));

    // Name components
    let comps = card["name"]["components"].as_array().unwrap();
    assert!(
        comps
            .iter()
            .any(|c| c["kind"] == "given" && c["value"] == "John")
    );
    assert!(
        comps
            .iter()
            .any(|c| c["kind"] == "surname" && c["value"] == "Smith")
    );
    assert!(
        comps
            .iter()
            .any(|c| c["kind"] == "given2" && c["value"] == "Quincy")
    );

    // Emails
    let emails = card["emails"].as_object().unwrap();
    assert_eq!(emails.len(), 2);

    // Phones incl. features
    let phones = card["phones"].as_object().unwrap();
    assert_eq!(phones.len(), 3);
    assert!(
        phones
            .values()
            .any(|p| p.get("features").and_then(|f| f.get("cell")) == Some(&json!(true)))
    );

    // Addresses
    let addrs = card["addresses"].as_object().unwrap();
    assert_eq!(addrs.len(), 2);

    // Round-trip back keeps the key fields intact.
    let back = jscard_to_vcard(&card, "contact-1");
    assert_eq!(back.full_name(), Some("Dr. John Quincy Smith Jr."));
    assert_eq!(back.structured_name().unwrap().given, "John");
    assert_eq!(back.structured_name().unwrap().family, "Smith");
    assert_eq!(back.structured_name().unwrap().additional, "Quincy");
    assert_eq!(back.emails().len(), 2);
    assert!(back.typed_phones().iter().any(|t| t.has_type("cell")));
    assert!(back.typed_phones().iter().any(|t| t.has_type("fax")));
    assert_eq!(back.addresses().len(), 2);
    assert_eq!(back.org().unwrap()[..2], ["Acme", "Engineering"]);
    assert_eq!(back.title(), Some("Researcher"));
    assert_eq!(back.note(), Some("Hello\nWorld"));
    assert_eq!(back.bday(), Some("19700131"));
    assert_eq!(back.nicknames(), ["Johnny"]);
    assert_eq!(back.url(), Some("https://john.example"));
    assert_eq!(back.spouse(), Some("Jane"));
    assert_eq!(back.children(), ["Little"]);

    // UIDs of both forms must round-trip.
    assert!(
        back.properties
            .iter()
            .any(|p| matches!(p, vcard::Property::Uid(u) if u.value == "contact-1"))
    );
}

#[test]
fn jscard_emails_follow_lexicographic_key_order() {
    // The emitted vCard property order is part of the vCard bytes and thus
    // the EWS contact ChangeKey; the JSCalendar map key order must be
    // preserved verbatim (`"1"`, `"10"`, `"2"`, …).
    let mut emails = serde_json::Map::new();
    emails.insert("2".into(), json!({"address": "two@example.com"}));
    emails.insert("10".into(), json!({"address": "ten@example.com"}));
    emails.insert("1".into(), json!({"address": "one@example.com"}));
    let card = json!({
        "@type": "Card",
        "uid": "x",
        "emails": Value::Object(emails),
    });
    let v = jscard_to_vcard(&card, "x");
    let order: Vec<&str> = v
        .properties
        .iter()
        .filter_map(|p| match p {
            vcard::Property::Email(e) => Some(e.email.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        order,
        ["one@example.com", "ten@example.com", "two@example.com"]
    );
}

#[test]
fn jscard_handles_missing_optional_fields() {
    let card = json!({
        "@type": "Card",
        "version": "1.0",
        "uid": "x",
        "fullName": "Only Name",
    });
    let v = jscard_to_vcard(&card, "x");
    assert_eq!(v.full_name(), Some("Only Name"));
    assert!(v.addresses().is_empty());
    assert!(v.structured_name().is_none());
}

#[test]
fn po_box_and_extension_roundtrip_via_street_component_kinds() {
    let mut v = Vcard::default();
    v.properties.push(vcard::Property::Fn(vcard::Fn {
        value: "Boxed".into(),
    }));
    v.properties.push(vcard::Property::Adr(Adr {
        po_box: "PO Box 9".into(),
        extension: "Suite 4".into(),
        street: "1 Main St".into(),
        locality: "Town".into(),
        region: String::new(),
        postal_code: "10001".into(),
        country: String::new(),
        params: vec![Parameter::Type("home".into())],
    }));
    let card = vcard_to_jscard(&v, "contact-x", None);
    // Street components must use dedicated kinds; nothing in extraStreet.
    let addr = &card["addresses"]["a0"];
    assert!(addr.get("extraStreet").is_none() || addr["extraStreet"].is_null());
    let street = addr["street"].as_object().unwrap();
    let has_kind = |k: &str, val: &str| {
        street.values().any(|c| {
            c.get("kind").and_then(|x| x.as_str()) == Some(k)
                && c.get("value").and_then(|x| x.as_str()) == Some(val)
        })
    };
    assert!(has_kind("name", "1 Main St"));
    assert!(has_kind("extension", "Suite 4"));
    assert!(has_kind("postOfficeBox", "PO Box 9"));

    let back = jscard_to_vcard(&card, "contact-x");
    let adr = &back.addresses()[0];
    assert_eq!(adr.po_box, "PO Box 9");
    assert_eq!(adr.extension, "Suite 4");
    assert_eq!(adr.street, "1 Main St");
    assert_eq!(adr.locality, "Town");
}

#[test]
fn wedding_anniversary_uses_kind_wedding_and_reads_kind() {
    let mut v = Vcard::default();
    v.properties
        .push(vcard::Property::Anniversary("19950604".into()));
    let card = vcard_to_jscard(&v, "contact-a", None);
    let anni = card["anniversaries"].as_object().unwrap();
    assert!(
        anni.values()
            .any(|a| a.get("kind").and_then(|k| k.as_str()) == Some("wedding"))
    );

    let back = jscard_to_vcard(&card, "contact-a");
    assert_eq!(back.anniversary(), Some("19950604"));
}

#[test]
fn bday_reads_from_kind_birth() {
    let card = json!({
        "@type": "Card", "version": "1.0", "uid": "u",
        "anniversaries": {
            "k1": {"@type": "Anniversary", "kind": "birth",
                   "date": {"year": 1970, "month": 1, "day": 31}}
        }
    });
    let v = jscard_to_vcard(&card, "u");
    assert_eq!(v.bday(), Some("19700131"));
}

#[test]
fn file_as_uses_a_native_keyword_not_an_extension_name() {
    let mut v = Vcard::default();
    v.properties
        .push(vcard::Property::FileAs("Smith, John".into()));
    let card = vcard_to_jscard(&v, "contact-f", None);
    assert_eq!(card["keywords"]["file-as:Smith, John"], true);
    assert!(
        card.get("io.exchange-gateway/fileAs").is_none(),
        "an extension property is rejected by Stalwart v1.1.0"
    );
    assert!(card.get("keyboardText").is_none());

    let back = jscard_to_vcard(&card, "contact-f");
    assert_eq!(back.file_as(), Some("Smith, John"));

    // The pre-keyword extension is still accepted on read.
    let legacy = json!({
        "@type": "Card", "version": "1.0", "uid": "u",
        "io.exchange-gateway/fileAs": "Doe, Jane"
    });
    assert_eq!(jscard_to_vcard(&legacy, "u").file_as(), Some("Doe, Jane"));
}

#[test]
fn foreign_keywords_survive_a_replacement_that_only_rewrites_file_as() {
    let existing = json!({
        "keywords": {"file-as:Old, Name": true, "work": true, "friend": true}
    });

    // No FileAs in the new card: the stale marker goes, the client's own
    // categories stay (the property must NOT be nulled).
    let mut card = json!({"@type": "Card", "version": "1.0", "uid": "u"});
    preserve_foreign_keywords(&mut card, &existing);
    assert_eq!(card["keywords"], json!({"work": true, "friend": true}));

    // FileAs rewritten: the new marker wins, the categories still stay.
    let mut card = json!({"keywords": {"file-as:New, Name": true}});
    preserve_foreign_keywords(&mut card, &existing);
    assert_eq!(
        card["keywords"],
        json!({"file-as:New, Name": true, "work": true, "friend": true})
    );

    // A card with no foreign keywords is left untouched.
    let only_marker = json!({"keywords": {"file-as:Old, Name": true}});
    let mut card = json!({"@type": "Card"});
    preserve_foreign_keywords(&mut card, &only_marker);
    assert!(card.get("keywords").is_none());
}

#[test]
fn full_name_is_stored_at_name_full() {
    let mut v = Vcard::default();
    v.properties.push(vcard::Property::Fn(vcard::Fn {
        value: "Only Name".into(),
    }));
    let card = vcard_to_jscard(&v, "contact-n", None);
    assert_eq!(card["name"]["full"], "Only Name");
    assert!(
        card.get("fullName").is_none(),
        "`fullName` is not a JSContact property; Stalwart rejects the whole write"
    );
    assert_eq!(
        jscard_to_vcard(&card, "contact-n").full_name(),
        Some("Only Name")
    );

    // Legacy top-level key still reads.
    let legacy = json!({
        "@type": "Card", "version": "1.0", "uid": "u", "fullName": "Jane Doe"
    });
    assert_eq!(jscard_to_vcard(&legacy, "u").full_name(), Some("Jane Doe"));
}

#[test]
fn department_only_becomes_org_units() {
    let mut v = Vcard::default();
    v.properties.push(vcard::Property::Department("R&D".into()));
    let card = vcard_to_jscard(&v, "contact-d", None);
    let org = &card["organizations"]["o0"];
    assert_eq!(org["units"][0]["name"], "R&D");
    assert!(org.get("name").is_none() || org["name"].is_null());

    let back = jscard_to_vcard(&card, "contact-d");
    let org = back.org().unwrap();
    assert_eq!(org[1], "R&D");
    assert!(org[0].is_empty());
}
