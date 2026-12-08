use super::{DelegateInfo, FromStr, PermissionLevel, PermissionRights};

#[test]
fn test_permission_rights_flags() {
    let rights = PermissionRights::owner();
    assert!(rights.can_read_any());
    assert!(rights.can_create());
    assert!(rights.can_edit_any());
    assert!(rights.can_delete_any());
    assert!(rights.is_folder_owner());
}

#[test]
fn test_permission_level_conversion() {
    let level = PermissionLevel::Editor;
    let rights = level.to_rights();
    assert!(rights.can_edit_any());
    assert!(rights.can_delete_any());

    let converted = PermissionLevel::from_rights(&rights);
    assert_eq!(level, converted);
}

#[test]
fn test_permission_rights_contains() {
    let editor = PermissionRights::editor();
    let author = PermissionRights::author();
    assert!(editor.contains(author));
    assert!(!author.contains(editor));
}

#[test]
fn test_delegate_info() {
    let delegate = DelegateInfo::new(
        "owner@example.com".to_string(),
        "delegate@example.com".to_string(),
        Some("Delegate Name".to_string()),
    );
    assert_eq!(
        delegate.calendar_permission_level(),
        PermissionLevel::Reviewer
    );
}

#[test]
fn test_permission_level_fromstr_roundtrip() {
    let level = PermissionLevel::FreeBusy;
    let parsed = PermissionLevel::from_str(level.as_str()).unwrap();
    assert_eq!(level, parsed);
}
