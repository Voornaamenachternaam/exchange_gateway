use super::{
    KNOWN_NAMED_PROPS, NamedPropertyName, PS_PUBLIC_STRINGS, PSETID_ADDRESS, PSETID_APPOINTMENT,
    PSETID_COMMON, PSETID_LOG, PSETID_MEETING, PSETID_NOTE, PSETID_REPORT, PSETID_TASK,
    all_named_property_ids, name_for_property_id, property_id_for_name,
};

#[test]
fn categories_lid_round_trips() {
    let lid = NamedPropertyName::Lid(0x00009000);
    let id = property_id_for_name(&PS_PUBLIC_STRINGS, &lid).unwrap();
    assert_eq!(id, 0x9000);
    let back = name_for_property_id(id).unwrap();
    assert_eq!(back.property_id, 0x9000);
    assert_eq!(back.guid, PS_PUBLIC_STRINGS);
}

#[test]
fn meeting_type_lid_below_named_range_maps_to_0x8000_or_lid() {
    let lid = NamedPropertyName::Lid(0x00000026);
    let id = property_id_for_name(&PSETID_MEETING, &lid).unwrap();
    assert_eq!(id, 0x8026);
    let back = name_for_property_id(id).unwrap();
    assert_eq!(back.guid, PSETID_MEETING);
    assert_eq!(back.lid, 0x00000026);
}

#[test]
fn common_guid_is_little_endian_wire_bytes() {
    // PSETID_Common {00062008-0000-0000-C000-000000000046}: Data1=0x00062008
    // little-endian => 08 20 06 00.
    assert_eq!(
        &PSETID_COMMON[..4],
        &[0x08, 0x20, 0x06, 0x00],
        "PSETID_COMMON Data1 must be little-endian"
    );
    // Independent wire-byte check for a {000620xx} set: PSETID_Task
    // {00062003-...} => Data1=0x00062003 => 03 20 06 00.
    assert_eq!(&PSETID_TASK[..4], &[0x03, 0x20, 0x06, 0x00]);
}

#[test]
fn unknown_string_name_is_not_found() {
    let name = NamedPropertyName::String("com.example.nothere".to_string());
    assert!(property_id_for_name(&PS_PUBLIC_STRINGS, &name).is_none());
}

#[test]
fn unknown_lid_is_not_found() {
    let lid = NamedPropertyName::Lid(0x9999);
    assert!(property_id_for_name(&PSETID_COMMON, &lid).is_none());
}

#[test]
fn all_ids_are_in_named_range() {
    for id in all_named_property_ids() {
        assert!(id & 0x8000 != 0, "{id:#x} must be in the named range");
    }
}

/// The property-set name [MS-OXPROPS] uses for a GUID, so the table can be
/// checked against the spec rather than against itself.
fn spec_set_name(guid: &[u8; 16]) -> &'static str {
    for (bytes, name) in [
        (&PS_PUBLIC_STRINGS, "PS_PUBLIC_STRINGS"),
        (&PSETID_COMMON, "PSETID_Common"),
        (&PSETID_ADDRESS, "PSETID_Address"),
        (&PSETID_APPOINTMENT, "PSETID_Appointment"),
        (&PSETID_TASK, "PSETID_Task"),
        (&PSETID_LOG, "PSETID_Log"),
        (&PSETID_NOTE, "PSETID_Note"),
        (&PSETID_MEETING, "PSETID_Meeting"),
        (&PSETID_REPORT, "PSETID_Report"),
    ] {
        if bytes == guid {
            return name;
        }
    }
    panic!("no [MS-OXPROPS] set name for GUID {guid:02X?}");
}

/// Every entry is a real `[MS-OXPROPS]` `PidLid` in the set its GUID
/// names, at exactly that LID, and its wire id is the LID itself (or
/// `0x8000 | LID` for a LID below the named range). A wrong LID or a GUID
/// pointing at the wrong set reads as a NULL property on the client, which
/// is how the contact `PidLidEmail1DisplayName` / `...OriginalDisplayName`
/// mix-up stayed invisible.
#[test]
fn every_named_property_matches_ms_oxprops() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/exchange_protocols/[MS-OXPROPS].txt"
    );
    let spec = std::fs::read_to_string(path).expect("in-repo [MS-OXPROPS] spec");

    // (property set, LID) -> canonical PidLid name. An entry chunk runs
    // from one "Canonical name:" line to the next, so the page breaks
    // inside long entries cannot truncate it.
    let mut by_set_and_lid: std::collections::HashMap<(String, u32), String> =
        std::collections::HashMap::new();
    let marks: Vec<usize> = spec
        .match_indices("Canonical name: ")
        .map(|(i, _)| i)
        .collect();
    for (i, start) in marks.iter().enumerate() {
        let end = marks.get(i + 1).copied().unwrap_or(spec.len());
        let chunk = &spec[*start..end];
        let name = chunk["Canonical name: ".len()..]
            .lines()
            .next()
            .unwrap_or("")
            .trim()
            .to_string();
        let set = chunk
            .split_once("Property set: ")
            .and_then(|(_, rest)| rest.split_whitespace().next())
            .map(str::to_string);
        let lid = chunk
            .split_once("Property long ID (LID): 0x")
            .and_then(|(_, rest)| rest.get(..8))
            .and_then(|hex| u32::from_str_radix(hex, 16).ok());
        if let (Some(set), Some(lid)) = (set, lid) {
            by_set_and_lid.entry((set, lid)).or_insert(name);
        }
    }
    assert!(
        by_set_and_lid.len() > 300,
        "spec parse found {} PidLid entries",
        by_set_and_lid.len()
    );

    let mut seen: std::collections::HashMap<u16, &str> = std::collections::HashMap::new();
    for entry in KNOWN_NAMED_PROPS {
        let set = spec_set_name(&entry.guid);
        let spec_name = by_set_and_lid
            .get(&(set.to_string(), entry.lid))
            .unwrap_or_else(|| {
                panic!(
                    "{set} LID 0x{:04X} (wire id 0x{:04X}) is not a [MS-OXPROPS] property",
                    entry.lid, entry.property_id
                )
            });
        assert!(
            spec_name.starts_with("PidLid"),
            "{} is {spec_name}, not a PidLid",
            entry.property_id
        );
        let want = if entry.lid < 0x8000 {
            entry.lid as u16 | 0x8000
        } else {
            entry.lid as u16
        };
        assert_eq!(
            entry.property_id, want,
            "{spec_name} (LID 0x{:04X}) must be 0x{want:04X}",
            entry.lid
        );
        if let Some(previous) = seen.insert(entry.property_id, spec_name) {
            // `0x8000 | LID` collides when two sets use small LIDs:
            // PSETID_Meeting 0x0006 (PidLidRequiredAttendees) and
            // PSETID_Address 0x8006 (PidLidFileUnderId) both land on
            // 0x8006. The two are never live on the same item (a contact
            // carries the file-as id, an appointment the attendee list),
            // so the shared wire id is unambiguous.
            assert_eq!(
                entry.property_id, 0x8006,
                "{} is claimed by both {previous} and {spec_name}",
                entry.property_id
            );
        }
    }
}
