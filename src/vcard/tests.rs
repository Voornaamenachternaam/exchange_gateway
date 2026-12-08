use super::{Property, Vcard, parse_vcard_from_data};

#[test]
fn test_long_lines_fold_and_unfold_utf8_safely() {
    let mut v = Vcard::default();
    // >75 bytes worth of multi-byte characters.
    let note = "é".repeat(60);
    v.properties.push(Property::Note(note.clone()));
    let out = v.to_string();
    // Every physical line must be <= 75 octets (continuation lines have
    // one leading space + <=74 content bytes).
    for line in out.split("\r\n") {
        assert!(line.len() <= 75, "line too long: {} bytes", line.len());
    }
    assert!(out.contains("\r\n "), "expected a folded continuation");
    let back = parse_vcard_from_data(&out).unwrap();
    assert_eq!(back.note(), Some(note.as_str()));
}

#[test]
fn test_long_photo_folds() {
    let mut v = Vcard::default();
    let b64 = "AQID".repeat(40); // 160 bytes
    v.properties.push(Property::Photo(b64.clone()));
    let out = v.to_string();
    for line in out.split("\r\n") {
        assert!(line.len() <= 75);
    }
    let back = parse_vcard_from_data(&out).unwrap();
    // The parser normalizes inline photos to data URIs; the payload must
    // survive the fold/unfold intact.
    let photo = back.photo().unwrap();
    assert!(photo.strip_prefix("data:image/jpeg;base64,") == Some(b64.as_str()));
}

#[test]
fn test_structured_name_full_round_trip() {
    let v = "BEGIN:VCARD\r\nVERSION:3.0\r\nN:Smith;John;Quincy;Dr.;Jr.\r\nFN:Dr. John Quincy Smith Jr.\r\nEND:VCARD\r\n";
    let parsed = parse_vcard_from_data(v).unwrap();
    let name = parsed.structured_name().unwrap();
    assert_eq!(name.family, "Smith");
    assert_eq!(name.given, "John");
    assert_eq!(name.additional, "Quincy");
    assert_eq!(name.prefix, "Dr.");
    assert_eq!(name.suffix, "Jr.");
    // No mangling: FirstName must not collapse multi-part names.
    let out = parsed.to_string();
    let parsed2 = parse_vcard_from_data(&out).unwrap();
    let name2 = parsed2.structured_name().unwrap();
    assert_eq!(name2.prefix, "Dr.");
    assert_eq!(name2.suffix, "Jr.");
}

#[test]
fn test_typed_addresses_phones_emails_round_trip() {
    let v = "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:X\r\nADR;TYPE=HOME:;;1 Main St;Springfield;IL;62701;USA\r\nADR;TYPE=WORK;PREF=1:;;2 Corp Ave;Metropolis;NY;10001;USA\r\nTEL;TYPE=cell:+1 555-1234\r\nTEL;TYPE=fax,work:+1 555-9999\r\nTEL;TYPE=pager:+1 555-7777\r\nEMAIL;TYPE=work;PREF=1:a@example.com\r\nEMAIL;TYPE=home:b@example.com\r\nEND:VCARD\r\n";
    let parsed = parse_vcard_from_data(v).unwrap();
    let adrs = parsed.addresses();
    assert_eq!(adrs.len(), 2);
    assert_eq!(adrs[0].street, "1 Main St");
    assert_eq!(adrs[0].context(), "home");
    assert_eq!(adrs[1].locality, "Metropolis");
    assert_eq!(adrs[1].context(), "work");
    let tels = parsed.typed_phones();
    assert!(tels[0].has_type("cell"));
    assert!(tels[1].has_type("fax") && tels[1].has_type("work"));
    assert!(tels[2].has_type("pager"));
    assert_eq!(parsed.typed_emails().len(), 2);
    let out = parsed.to_string();
    let round = parse_vcard_from_data(&out).unwrap();
    assert_eq!(round.addresses().len(), 2);
    assert_eq!(round.typed_phones().len(), 3);
    assert!(round.typed_phones()[0].has_type("CELL"));
    assert_eq!(round.typed_emails()[1].email, "b@example.com");
}

#[test]
fn test_notes_bday_photo_url_misc_round_trip() {
    let v = "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:X\r\nNOTE:Line1\\nLine2\r\nBDAY:19700131\r\nANNIVERSARY:19950604\r\nPHOTO;ENCODING=b;TYPE=JPEG:QUJD\r\nURL:https://x.example\r\nNICKNAME:Bob,Bobby\r\nX-FILEAS:Doe\\, Jane\r\nX-DEPARTMENT:R&D\r\nX-AS-SPOUSE:Alice\r\nX-AS-CHILD:Chris\r\nX-AS-CHILD:Pat\r\nEND:VCARD\r\n";
    let parsed = parse_vcard_from_data(v).unwrap();
    assert_eq!(parsed.note(), Some("Line1\nLine2"));
    assert_eq!(parsed.bday(), Some("19700131"));
    assert_eq!(parsed.anniversary(), Some("19950604"));
    assert!(
        parsed
            .photo()
            .unwrap()
            .starts_with("data:image/jpeg;base64,QUJD")
    );
    assert_eq!(parsed.url(), Some("https://x.example"));
    assert_eq!(parsed.nicknames(), vec!["Bob", "Bobby"]);
    assert_eq!(parsed.file_as(), Some("Doe, Jane"));
    assert_eq!(parsed.department().as_deref(), Some("R&D"));
    assert_eq!(parsed.spouse(), Some("Alice"));
    assert_eq!(parsed.children(), vec!["Chris", "Pat"]);
    let out = parsed.to_string();
    let round = parse_vcard_from_data(&out).unwrap();
    assert_eq!(round.note(), Some("Line1\nLine2"));
    assert_eq!(round.children(), vec!["Chris", "Pat"]);
    assert_eq!(round.spouse(), Some("Alice"));
}

#[test]
fn test_unknown_property_preserved() {
    let v = "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:X\r\nX-CUSTOM-THING:something\r\nX-ABLABEL:WorkMail\r\nEND:VCARD\r\n";
    let parsed = parse_vcard_from_data(v).unwrap();
    let out = parsed.to_string();
    assert!(out.contains("X-CUSTOM-THING:something"));
    assert!(out.contains("X-ABLABEL:WorkMail"));
}

#[test]
fn test_folded_line_unfolding() {
    let v = "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Some Very Long Name That Is Folded A\r\n  Cross Lines Here\r\nEND:VCARD\r\n";
    let parsed = parse_vcard_from_data(v).unwrap();
    assert_eq!(
        parsed.full_name(),
        Some("Some Very Long Name That Is Folded A Cross Lines Here")
    );
}
