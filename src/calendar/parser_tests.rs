use super::{EasSyncMutation, parse_eas_sync_mutations};

/// [MS-ASAIRS] §2.2.2.2 / §2.2.2.21: an attachment `Add` / `Delete` inside
/// `Attachments` is a child of the mutation, not a mutation of its own. A
/// parser that keyed on the bare tag name turned one Add into two and dropped
/// the attachment (or misread a delete as the event delete).
#[test]
fn attachment_add_inside_attachments_is_not_a_mutation() {
    let xml = "<Sync><Collections><Collection>\
<Class>Calendar</Class><CollectionId>calendar</CollectionId>\
<Add><ClientId>item-1</ClientId><ApplicationData>\
<Calendar:Subject>New</Calendar:Subject>\
<Calendar:StartTime>2026-01-05T09:00:00Z</Calendar:StartTime>\
<Calendar:EndTime>2026-01-05T10:00:00Z</Calendar:EndTime>\
<AirSyncBase:Attachments><AirSyncBase:Add>\
<AirSyncBase:ClientId>att-1</AirSyncBase:ClientId>\
<AirSyncBase:DisplayName>f.txt</AirSyncBase:DisplayName>\
<AirSyncBase:ContentType>text/plain</AirSyncBase:ContentType>\
<AirSyncBase:Method>1</AirSyncBase:Method>\
<AirSyncBase:Content>aGVsbG8=</AirSyncBase:Content>\
</AirSyncBase:Add></AirSyncBase:Attachments>\
</ApplicationData></Add></Collection></Collections></Sync>";

    let mutations = parse_eas_sync_mutations(xml).expect("parsed");
    assert_eq!(mutations.len(), 1, "one mutation, not two: {mutations:?}");
    match &mutations[0] {
        EasSyncMutation::Add {
            client_id,
            attachment_adds,
            ..
        } => {
            assert_eq!(client_id.as_deref(), Some("item-1"));
            assert_eq!(attachment_adds.len(), 1);
            let att = &attachment_adds[0];
            assert_eq!(att.display_name, "f.txt");
            assert_eq!(att.content_type, "text/plain");
            assert_eq!(att.client_id.as_deref(), Some("att-1"));
            assert_eq!(att.content_base64, "aGVsbG8=");
        }
        other => panic!("expected an Add, got {other:?}"),
    }
}

#[test]
fn attachment_delete_inside_attachments_is_not_the_event_delete() {
    let xml = "<Sync><Collections><Collection>\
<Class>Calendar</Class><CollectionId>calendar</CollectionId>\
<Change><ServerId>srv-1</ServerId><ApplicationData>\
<Calendar:Subject>Updated</Calendar:Subject>\
<AirSyncBase:Attachments>\
<AirSyncBase:Add><AirSyncBase:ClientId>att-1</AirSyncBase:ClientId>\
<AirSyncBase:DisplayName>f.txt</AirSyncBase:DisplayName>\
<AirSyncBase:Content>aGVsbG8=</AirSyncBase:Content></AirSyncBase:Add>\
<AirSyncBase:Delete><AirSyncBase:FileReference>fileref-1</AirSyncBase:FileReference></AirSyncBase:Delete>\
</AirSyncBase:Attachments>\
</ApplicationData></Change></Collection></Collections></Sync>";

    let mutations = parse_eas_sync_mutations(xml).expect("parsed");
    assert_eq!(
        mutations.len(),
        1,
        "one Change, not a Delete: {mutations:?}"
    );
    match &mutations[0] {
        EasSyncMutation::Change {
            server_id,
            attachment_adds,
            attachment_deletes,
            ..
        } => {
            assert_eq!(server_id, "srv-1");
            assert_eq!(attachment_adds.len(), 1);
            assert_eq!(attachment_adds[0].client_id.as_deref(), Some("att-1"));
            assert_eq!(attachment_deletes, &["fileref-1".to_string()]);
        }
        other => panic!("expected a Change, got {other:?}"),
    }
}

/// The response-side `Attachments/Attachment` shape must also populate the
/// attachment list (a client that sends it is treated the same way).
#[test]
fn attachment_response_shape_is_parsed_as_an_attachment() {
    let xml = "<Sync><Collections><Collection>\
<Class>Calendar</Class><CollectionId>calendar</CollectionId>\
<Add><ClientId>item-2</ClientId><ApplicationData>\
<Calendar:Subject>New</Calendar:Subject>\
<Calendar:StartTime>2026-01-05T09:00:00Z</Calendar:StartTime>\
<Calendar:EndTime>2026-01-05T10:00:00Z</Calendar:EndTime>\
<AirSyncBase:Attachments><AirSyncBase:Attachment>\
<AirSyncBase:ClientId>att-2</AirSyncBase:ClientId>\
<AirSyncBase:DisplayName>g.txt</AirSyncBase:DisplayName>\
<AirSyncBase:Content>d29ybGQ=</AirSyncBase:Content>\
</AirSyncBase:Attachment></AirSyncBase:Attachments>\
</ApplicationData></Add></Collection></Collections></Sync>";

    let mutations = parse_eas_sync_mutations(xml).expect("parsed");
    assert_eq!(mutations.len(), 1);
    match &mutations[0] {
        EasSyncMutation::Add {
            attachment_adds, ..
        } => {
            assert_eq!(attachment_adds.len(), 1);
            assert_eq!(attachment_adds[0].client_id.as_deref(), Some("att-2"));
            assert_eq!(attachment_adds[0].content_base64, "d29ybGQ=");
        }
        other => panic!("expected an Add, got {other:?}"),
    }
}

/// A `<Attachments>` block that precedes the event properties must not
/// finalize the mutation early: an attachment `<Delete>` used to trigger the
/// mutation-finalize path, dropping every ApplicationData property parsed
/// AFTER the attachments block.
#[test]
fn attachment_block_before_event_fields_does_not_finalize_early() {
    let xml = "<Sync><Collections><Collection>\
<Class>Calendar</Class><CollectionId>calendar</CollectionId>\
<Change><ServerId>srv-1</ServerId><ApplicationData>\
<AirSyncBase:Attachments>\
<AirSyncBase:Delete><AirSyncBase:FileReference>fileref-1</AirSyncBase:FileReference></AirSyncBase:Delete>\
</AirSyncBase:Attachments>\
<Calendar:Subject>After Attachments</Calendar:Subject>\
<Calendar:StartTime>2026-01-05T09:00:00Z</Calendar:StartTime>\
<Calendar:EndTime>2026-01-05T10:00:00Z</Calendar:EndTime>\
</ApplicationData></Change></Collection></Collections></Sync>";

    let mutations = parse_eas_sync_mutations(xml).expect("parsed");
    assert_eq!(mutations.len(), 1, "exactly one Change: {mutations:?}");
    match &mutations[0] {
        EasSyncMutation::Change {
            server_id,
            patch,
            attachment_deletes,
            ..
        } => {
            assert_eq!(server_id, "srv-1");
            assert_eq!(attachment_deletes, &["fileref-1".to_string()]);
            assert_eq!(
                patch.subject.as_deref(),
                Some("After Attachments"),
                "the property after the attachments block must survive"
            );
        }
        other => panic!("expected a Change, got {other:?}"),
    }
}
