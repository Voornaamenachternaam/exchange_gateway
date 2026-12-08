use super::{
    PropertyTag, PropertyType, PropertyValue, RIGHTS_CREATE, RIGHTS_FOLDER_OWNER,
    RIGHTS_FOLDER_VISIBLE, RIGHTS_READ_ANY, RuleAction, ST_ENABLED, ST_ERROR, ST_EXIT_LEVEL,
    StoredRule, decode_rule_actions, jmap_rights_to_mapi, mapi_rights_to_jmap, parse_rules,
    render_script, rules_to_block, strip_rules_block,
};

fn sample_rule() -> StoredRule {
    StoredRule {
        id: 0x1122_3344_5566_7788,
        name: "move alice".to_string(),
        sequence: 1,
        state: ST_ENABLED | ST_EXIT_LEVEL,
        level: 0,
        user_flags: 7,
        provider: "MSFT: Exchange Rules".to_string(),
        provider_data: vec![1, 2, 3],
        // resContent: subject contains "foo"
        condition: {
            let rst = crate::mapi::restrict::SRestriction::Content {
                fuzzy_level: crate::mapi::restrict::FuzzyLevel::from_u16(
                    crate::mapi::restrict::FuzzyLevel::FL_SUBSTRING,
                ),
                content_tag: PropertyTag::new(PropertyType::PTYP_STRING, 0x0037),
                property_tag: PropertyTag::new(PropertyType::PTYP_STRING, 0x0037),
                value: PropertyValue::String("foo".into()),
            };
            let mut c = Vec::new();
            rst.encode(&mut c);
            c
        },
        // 1 action: OP_MOVE to folder id 0x0102030405060708, in this store.
        actions: {
            let mut a = Vec::new();
            a.extend_from_slice(&1u16.to_le_bytes());
            let mut block = Vec::new();
            block.push(0x01); // OP_MOVE
            block.extend_from_slice(&0u32.to_le_bytes()); // flavor
            block.extend_from_slice(&0u32.to_le_bytes()); // flags
            block.push(1); // in this store
            block.extend_from_slice(&0u16.to_le_bytes()); // store eid len
            block.extend_from_slice(&8u16.to_le_bytes()); // folder eid len
            block.extend_from_slice(&0x0102_0304_0506_0708u64.to_le_bytes());
            let len = u16::try_from(block.len()).unwrap();
            a.extend_from_slice(&len.to_le_bytes());
            a.extend_from_slice(&block);
            a
        },
    }
}

#[test]
fn block_round_trip() {
    let rules = vec![sample_rule()];
    let block = rules_to_block(&rules).join("\n");
    let script = format!("vacation \"hi\";\n{block}\n# MAPI-RULES-END");
    let parsed = parse_rules(&script);
    assert_eq!(parsed, rules);
}

#[test]
fn strip_preserves_other_content() {
    let script = "require [\"vacation\"];\nvacation \"away\";\n# MAPI-RULES-BEGIN v1\n# ff\n# MAPI-RULES-END\n";
    let stripped = strip_rules_block(script);
    assert!(stripped.contains("vacation \"away\";"));
    assert!(!stripped.contains("MAPI-RULES"));
}

#[test]
fn render_generates_fileinto_and_stop() {
    let (script, rules) = render_script("vacation \"away\";\n", &[sample_rule()], &|id| {
        (id == 0x0102_0304_0506_0708).then(|| "mbox-42".to_string())
    });
    assert!(script.contains("vacation \"away\";"));
    assert!(script.contains("header :contains \"Subject\" \"foo\""));
    assert!(script.contains("fileinto \"mbox-42\";"));
    assert!(script.contains("stop;"));
    assert_eq!(rules[0].state & ST_ERROR, 0);
    // The rendered script re-parses to the same rules.
    let reparsed = parse_rules(&script);
    assert_eq!(reparsed.len(), 1);
    assert_eq!(reparsed[0].name, "move alice");
}

#[test]
fn unresolvable_destination_marks_st_error() {
    let (script, rules) = render_script("", &[sample_rule()], &|_| None);
    assert!(rules[0].state & ST_ERROR != 0);
    assert!(script.contains("not server-executable"));
    assert!(!script.contains("fileinto"));
}

#[test]
fn actions_decode_move() {
    let rule = sample_rule();
    let actions = decode_rule_actions(&rule.actions).expect("decode");
    assert_eq!(
        actions,
        vec![RuleAction::Move {
            dest_folder_id: 0x0102_0304_0506_0708
        }]
    );
}

#[test]
fn rights_mapping_roundtrip_subset() {
    let jmap = mapi_rights_to_jmap(RIGHTS_READ_ANY | RIGHTS_CREATE | RIGHTS_FOLDER_OWNER);
    assert_eq!(jmap["mayReadItems"], serde_json::json!(true));
    assert_eq!(jmap["mayDelete"], serde_json::json!(true));
    let back = jmap_rights_to_mapi(&jmap);
    assert!(back & RIGHTS_READ_ANY != 0);
    assert!(back & RIGHTS_CREATE != 0);
    assert!(back & RIGHTS_FOLDER_OWNER != 0);
    assert!(back & RIGHTS_FOLDER_VISIBLE != 0);
}
