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

/// Without a backend the 13 well-known slots are all 0 except Root and the
/// IPM subtree, which alias the synthetic root ([MS-OXCSTOR] §2.2.1.1.3).
#[tokio::test]
async fn canonical_folder_ids_without_backend_aliases_root() {
    let ids = canonical_folder_ids(None, "u@example.com", None)
        .await
        .expect("no backend is not an error");
    assert_eq!(ids.len(), 13);
    let root = crate::mapi::store::folder_id_from_backend("ROOT");
    assert_eq!(ids[0], root, "slot 0 is the mailbox root");
    assert_eq!(ids[3], root, "slot 3 is the IPM subtree");
    for (slot, id) in ids.iter().enumerate() {
        if slot != 0 && slot != 3 {
            assert_eq!(*id, 0, "slot {slot} has no folder without a backend");
        }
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

/// The success envelope is the exact §2.2.3.1.2 layout. Every offset is
/// asserted against the spec table so a missing/extra field (the class of bug
/// that desynchronises the client's ROP chain) fails this test.
#[test]
fn logon_success_envelope_matches_the_spec_layout() {
    use crate::mapi::rops::{LogonFlags, OpenFlags, RopId, RopLogonRequest};

    let req = RopLogonRequest {
        logon_id: 2,
        output_handle_index: 1,
        logon_flags: LogonFlags(0x01),
        open_flags: OpenFlags(0),
        store_state: 0,
        essdn: "/o=Org/cn=Recipients/cn=user".into(),
    };
    let mut ids = [0u64; 13];
    ids[0] = 0x0102_0304_0506_0708;
    ids[4] = 0x1112_1314_1516_1718;
    let env = super::build_success_envelope(&req, &ids, "user@example.com");
    let mut buf = Vec::new();
    env.encode(&mut buf);

    assert_eq!(buf.len(), 166);
    assert_eq!(buf[0], RopId::ROP_LOGON.to_u8());
    assert_eq!(buf[1], 1, "OutputHandleIndex");
    assert_eq!(&buf[2..6], &0u32.to_le_bytes(), "ReturnValue Success");
    assert_eq!(buf[6], 0x01, "LogonFlags echoes the request");
    for (slot, id) in ids.iter().enumerate() {
        let at = 7 + slot * 8;
        assert_eq!(
            u64::from_le_bytes(buf[at..at + 8].try_into().expect("fid")),
            *id,
            "FolderId slot {slot}"
        );
    }
    assert_eq!(buf[111], 0x07, "ResponseFlags: Reserved|Owner|SendAs");
    assert_eq!(&buf[112..128], &env.mailbox_guid, "MailboxGuid");
    assert_eq!(
        u16::from_le_bytes(buf[128..130].try_into().expect("repl id")),
        env.repl_id
    );
    assert_eq!(&buf[130..146], &env.repl_guid, "ReplGuid");
    assert_eq!(&buf[146..154], &env.logon_time, "LogonTime");
    assert_eq!(
        u64::from_le_bytes(buf[154..162].try_into().expect("gwart")),
        env.gwart_time
    );
    assert_eq!(
        u32::from_le_bytes(buf[162..166].try_into().expect("store state")),
        0,
        "StoreState MUST be 0"
    );

    // The identity is stable per mailbox and distinct across mailboxes.
    let again = super::build_success_envelope(&req, &ids, "USER@example.com");
    assert_eq!(again.mailbox_guid, env.mailbox_guid);
    assert_eq!(again.repl_guid, env.repl_guid);
    assert_eq!(again.repl_id, env.repl_id);
    let other = super::build_success_envelope(&req, &ids, "other@example.com");
    assert_ne!(other.mailbox_guid, env.mailbox_guid);
    assert_ne!(other.repl_guid, env.repl_guid);
}

/// [MS-OXCDATA] §2.2.1.1: the ObjectId's high 16 bits are the REPLID. The
/// logon envelope MUST advertise the SAME id the store stamps into every
/// Folder/Message id, or a client-minted id from `RopGetLocalReplicaIds`
/// would name a replica the store never uses.
#[test]
fn advertised_repl_id_matches_the_store_object_ids() {
    let (_, repl_id, _) = super::mailbox_identity("u@example.com");
    assert_eq!(repl_id, crate::mapi::store::REPLID);
    assert_ne!(repl_id, 0, "a REPLID MUST NOT be zero (§3.2.5.8)");
    let fid = crate::mapi::store::folder_id_from_backend("ROOT");
    assert_eq!(crate::mapi::store::replid_from_object_id(fid), repl_id);
    let mid = crate::mapi::store::message_id_from_jmap("m1");
    assert_eq!(crate::mapi::store::replid_from_object_id(mid), repl_id);
}

/// [MS-OXCSTOR] §2.2.1.1.1 / §2.2.3.1.3: a logon with `LogonFlags.Private`
/// unset is a public-folder logon, which the gateway does not implement. The
/// private success envelope (§2.2.3.1.2) must not be written under non-private
/// flags, so the logon is refused and no session is created.
#[tokio::test]
async fn non_private_logon_is_refused_before_a_session_is_created() {
    use crate::mapi::rops::{LogonFlags, OpenFlags, RopErrorCode, RopLogonRequest};
    use crate::mapi::session::SessionManager;

    let cfg = Config::test_with_mail_domain("example.com");
    let auth = crate::auth::AuthVerifier::new(&cfg);
    let sessions = SessionManager::new();
    let req = RopLogonRequest {
        logon_id: 1,
        output_handle_index: 0,
        logon_flags: LogonFlags(0), // Private bit unset => public-folder logon
        open_flags: OpenFlags(0),
        store_state: 0,
        essdn: "/o=Org/cn=Recipients/cn=user".into(),
    };
    let outcome = super::logon_basic(&req, None, &cfg, &auth, &sessions, None).await;
    match outcome {
        crate::mapi::logon::LogonOutcome::Failure { error, .. } => {
            assert_eq!(error, RopErrorCode::AccessDenied);
        }
        crate::mapi::logon::LogonOutcome::Success { .. } => {
            panic!("a public-folder logon must be refused");
        }
    }
    assert_eq!(sessions.len(), 0, "no session created for a refused logon");
}
