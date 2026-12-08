use super::{
    validate_attachment_size, validate_collection_id, validate_item_id, validate_sync_key,
};

#[test]
fn test_validate_sync_key() {
    assert!(validate_sync_key("valid_sync_key_123"));
    assert!(validate_sync_key(&"a".repeat(512)));
    assert!(!validate_sync_key(&"a".repeat(513)));
    assert!(!validate_sync_key(""));
}

#[test]
fn test_validate_collection_id() {
    assert!(validate_collection_id("2"));
    assert!(validate_collection_id("inbox_123"));
    assert!(validate_collection_id("Sent Items"));
    assert!(!validate_collection_id("invalid/col"));
    assert!(!validate_collection_id(&"a".repeat(65)));
}

#[test]
fn test_validate_item_id() {
    assert!(validate_item_id("em-12345"));
    assert!(validate_item_id("item-uuid-here"));
    assert!(!validate_item_id("bad/path"));
    assert!(!validate_item_id("contains\x00null"));
}

#[test]
fn test_validate_attachment_size() {
    assert!(validate_attachment_size(1024, 1024 * 1024));
    assert!(!validate_attachment_size(
        1024 * 1024 * 50,
        1024 * 1024 * 10
    ));
}
