use super::{
    DistinguishedFolder, folder_id_for, render_folder_hierarchy_creates, render_folder_xml,
    render_root_and_children, resolve_folder_id,
};

#[test]
fn test_resolve_folder_id_roundtrip() {
    let owner = "contact@example.com";
    for &folder in DistinguishedFolder::root_children() {
        let id = folder_id_for(owner, folder);
        let resolved = resolve_folder_id(&id, owner);
        assert_eq!(
            resolved,
            Some(folder),
            "resolve_folder_id({}) should return {:?}",
            id,
            folder
        );
    }
    // MsgFolderRoot
    let root_id = folder_id_for(owner, DistinguishedFolder::MsgFolderRoot);
    assert_eq!(
        resolve_folder_id(&root_id, owner),
        Some(DistinguishedFolder::MsgFolderRoot)
    );
}

#[test]
fn test_resolve_folder_id_unknown_returns_none() {
    assert_eq!(resolve_folder_id("unknown-id", "test@example.com"), None);
}

#[test]
fn test_render_folder_hierarchy_creates_includes_root() {
    let owner = "contact@example.com";
    let xml = render_folder_hierarchy_creates(owner, 0);
    // Must include MsgFolderRoot
    assert!(
        xml.contains("Top of Information Store"),
        "Folder hierarchy must include MsgFolderRoot"
    );
    // Must include Calendar
    assert!(
        xml.contains("<t:CalendarFolder>"),
        "Folder hierarchy must include Calendar"
    );
    // Must include Inbox
    assert!(
        xml.contains(">Inbox<"),
        "Folder hierarchy must include Inbox"
    );
    // Must include Sent Items
    assert!(
        xml.contains(">Sent Items<"),
        "Folder hierarchy must include Sent Items"
    );
    // All must be wrapped in <t:Create>
    assert!(
        xml.contains("<t:Create>"),
        "Folders must be wrapped in <t:Create>"
    );
}

#[test]
fn test_render_root_and_children_count() {
    let owner = "contact@example.com";
    let (total, xml) = render_root_and_children(owner, 5);
    // Expect only the direct children of MsgFolderRoot, not MsgFolderRoot itself.
    assert_eq!(total, DistinguishedFolder::root_children().len());
    assert!(
        !xml.contains("Top of Information Store"),
        "Must not include MsgFolderRoot as its own child"
    );
    assert!(xml.contains(">Calendar<"), "Must include Calendar");
}

#[test]
fn test_parent_folder_id_structure() {
    let owner = "contact@example.com";
    let xml = render_folder_xml(owner, DistinguishedFolder::Inbox, 0);
    // Ensure ParentFolderId element exists and has both Id and ChangeKey attributes directly on it.
    assert!(
        xml.contains("<t:ParentFolderId"),
        "Missing ParentFolderId element"
    );
    // Find the ParentFolderId element and verify its attributes.
    if let Some(start) = xml.find("<t:ParentFolderId") {
        let rest = &xml[start..];
        // Find the closing of the element (/> or >)
        let end_idx = rest
            .find("/>")
            .map(|i| i + 2)
            .or_else(|| rest.find('>').map(|i| i + 1))
            .unwrap_or(rest.len());
        let parent_el = &rest[..end_idx];
        assert!(
            parent_el.contains("Id=\"") && parent_el.contains("ChangeKey=\""),
            "ParentFolderId must have both Id and ChangeKey attributes"
        );
        assert!(
            !parent_el.contains("<t:FolderId"),
            "ParentFolderId must NOT contain nested FolderId element (non-standard)"
        );
    } else {
        panic!("ParentFolderId element not found");
    }
    // Check that ParentFolderId appears after FolderId and before DisplayName
    let folder_id_pos = xml.find("<t:FolderId Id=").unwrap();
    let parent_id_pos = xml.find("<t:ParentFolderId").unwrap();
    let display_name_pos = xml.find("<t:DisplayName>").unwrap();
    assert!(
        folder_id_pos < parent_id_pos,
        "FolderId must come before ParentFolderId"
    );
    assert!(
        parent_id_pos < display_name_pos,
        "ParentFolderId must come before DisplayName"
    );
}
