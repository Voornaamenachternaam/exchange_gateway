use super::{
    Config, canonical_folder_ids, cfg_org_prefix, compose_email, dn_organisation,
    recipient_local_name,
};

#[test]
fn cfg_org_prefix_disabled_by_default() {
    // The default Config has no `GATEWAY_MAPI_ORG` set, so the
    // cross-tenant DN gate MUST be disabled. This is the regression
    // for the previous `mail_domain`-derived implementation, which
    // produced a DNS label (e.g. `example`) that never matched a real
    // legacyExchangeDN org name and rejected every legitimate logon.
    let cfg = Config::test_with_mail_domain("example.com");
    assert_eq!(cfg_org_prefix(&cfg), None);
}

#[test]
fn cfg_org_prefix_uses_explicit_knob() {
    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_org = "First Organization".into();
    assert_eq!(cfg_org_prefix(&cfg).as_deref(), Some("First Organization"));
}

#[test]
fn cfg_org_prefix_trims_whitespace() {
    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_org = "  ExampleOrg  ".into();
    assert_eq!(cfg_org_prefix(&cfg).as_deref(), Some("ExampleOrg"));
}

#[test]
fn cfg_org_prefix_ignores_mail_domain() {
    // mail_domain alone must NOT enable the gate.
    let cfg = Config::test_with_mail_domain("contoso.com");
    assert_eq!(cfg_org_prefix(&cfg), None);
}

#[test]
fn extracts_recipient_local_name() {
    let dn = "/o=ExampleOrg/ou=First Administrative Group/cn=Recipients/cn=user";
    assert_eq!(recipient_local_name(dn).as_deref(), Some("user"));
}

#[test]
fn rejects_dn_without_recipients_container() {
    assert_eq!(
        recipient_local_name("/o=Org/ou=ou/cn=Something/cn=user"),
        None
    );
}

#[test]
fn rejects_empty_recipient_name() {
    assert_eq!(recipient_local_name("/o=Org/ou=ou/cn=Recipients/cn="), None);
}

#[test]
fn rejects_escaped_recipient_name() {
    // Escaped hex sequences in the RDN are not supported in Phase 0.
    assert_eq!(
        recipient_local_name("/o=Org/ou=ou/cn=Recipients/cn=a%20b"),
        None
    );
}

#[test]
fn dn_organisation_extracted() {
    assert_eq!(
        dn_organisation("/o=ExampleOrg/ou=a/cn=R"),
        Some("ExampleOrg")
    );
    assert_eq!(dn_organisation("/x=ExampleOrg/ou=a"), None);
    assert_eq!(dn_organisation("/o=Org"), None); // no trailing slash
}

#[test]
fn compose_email_basic() {
    let cfg = Config::test_with_mail_domain("example.com");
    assert_eq!(
        compose_email("user", &cfg).as_deref(),
        Some("user@example.com")
    );
    assert_eq!(compose_email("", &cfg), None);
}

#[test]
fn compose_email_rejects_special_chars() {
    let cfg = Config::test_with_mail_domain("example.com");
    assert_eq!(compose_email("u ser", &cfg), None);
    assert_eq!(compose_email("u;ser", &cfg), None);
}

#[test]
fn canonical_folder_ids_shape() {
    let ids = canonical_folder_ids("u@example.com");
    assert_eq!(ids.len(), 9);
    for id in &ids {
        assert_eq!(id.len(), 52);
    }
}

proptest::proptest! {
    #[test]
    fn recipient_local_name_roundtrip(name in "[a-z0-9._+-]{1,40}") {
        let dn = format!("/o=ExampleOrg/ou=First Administrative Group/cn=Recipients/cn={name}");
        let got = recipient_local_name(&dn);
        proptest::prop_assert_eq!(got.as_deref(), Some(name.as_str()));
    }
}
