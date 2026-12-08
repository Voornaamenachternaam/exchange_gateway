use super::{
    autodiscover_response, eas_folder_sync_response, eas_provision_response, eas_sync_response,
    ews_soap_envelope_header, ews_soap_response,
};

#[test]
fn test_ews_soap_response_wraps_inner() {
    let inner = "<m:GetFolderResponse><m:ResponseMessages /></m:GetFolderResponse>";
    let resp = ews_soap_response(inner);
    assert!(resp.contains("Envelope"));
    assert!(resp.contains("ServerVersionInfo"));
    assert!(resp.contains(inner));
}

#[test]
fn test_ews_soap_response_advertises_exchange_server_se_version() {
    // The EWS SOAP header MUST advertise the Exchange Server SE *build*
    // (`15.2.2562.45`) from the single source of truth in `version::current()`,
    // with the `Exchange2016` schema token (the highest universally-valid
    // `RequestServerVersion` enum value — `Exchange2019` is not a published
    // member) — not a leftover hard-coded `15.20.0.0` stamp.
    let resp = ews_soap_response("<x/>");
    assert!(
            resp.contains(r#"MajorVersion="15" MinorVersion="2" MajorBuildNumber="2562" MinorBuildNumber="45" Version="Exchange2016""#),
            "EWS SOAP header should advertise Exchange Server SE 15.2.2562.45 / Exchange2016, got: {}",
            resp
        );
    // The old hard-coded legacy stamp must never appear.
    assert!(!resp.contains("MinorVersion=\"20\""));
}

#[test]
fn test_ews_soap_envelope_header_advertises_se_version() {
    let header = ews_soap_envelope_header();
    assert!(header.contains(r#"Version="Exchange2016""#), "{}", header);
    assert!(header.contains(r#"MajorBuildNumber="2562""#), "{}", header);
}

#[test]
fn test_eas_sync_response_contains_key() {
    let resp = eas_sync_response("new-key", "1", "1");
    assert!(resp.contains("<SyncKey>new-key</SyncKey>"));
    assert!(resp.contains("<Status>1</Status>"));
}

#[test]
fn test_eas_folder_sync_response_structure() {
    let resp = eas_folder_sync_response("sync-key", "1");
    assert!(resp.contains("FolderSync"));
    assert!(resp.contains("<ServerId>1</ServerId>"));
    assert!(resp.contains("<DisplayName>Calendar</DisplayName>"));
}

#[test]
fn test_eas_provision_response_has_policy_key() {
    let resp = eas_provision_response("1234567890", "1");
    assert!(resp.contains("<PolicyKey>1234567890</PolicyKey>"));
    assert!(resp.contains("MS-EAS-Provisioning-WBXML"));
}

#[test]
fn test_autodiscover_response_contains_urls() {
    let resp = autodiscover_response("mail.example.com", "user@example.com");
    assert!(resp.contains("EwsUrl"));
    assert!(resp.contains("ASUrl"));
    assert!(resp.contains("mail.example.com"));
    assert!(resp.contains("user@example.com"));
}

#[test]
fn test_autodiscover_response_without_at_sign_does_not_panic() {
    // An address with no '@' still yields the whole string from
    // `rsplit('@').next()`, so the mail host must not panic.
    let resp = autodiscover_response("mail.example.com", "user");
    assert!(resp.contains("mail.user"));
}
