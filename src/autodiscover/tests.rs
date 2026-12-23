use super::{
    AuthAdvert, AutodiscoverXmlRequest, OAB_SERVER_GUID, ResponseSchema, StatusCode,
    derive_display_name, detect_response_schema, ecp_url, handle_autodiscover_json,
    handle_autodiscover_soap, handle_autodiscover_xml, handle_mobilesync_xml, handle_outlook_xml,
    host_authority, is_mobilesync_schema, oab_url, parse_culture_from_accept_language,
    resolve_user_display_name,
};

#[test]
fn test_detect_response_schema_outlook() {
    let body = r#"<?xml version="1.0" encoding="utf-8"?>
<Autodiscover xmlns="http://schemas.microsoft.com/exchange/autodiscover/outlook/requestschema/2006">
<Request>
<EMailAddress>user@example.com</EMailAddress>
<AcceptableResponseSchema>http://schemas.microsoft.com/exchange/autodiscover/outlook/responseschema/2006a</AcceptableResponseSchema>
</Request>
</Autodiscover>"#;
    assert_eq!(detect_response_schema(body), ResponseSchema::Outlook);
}

#[test]
fn test_detect_response_schema_mobilesync() {
    let body = r#"<?xml version="1.0" encoding="utf-8"?>
<Autodiscover xmlns="http://schemas.microsoft.com/exchange/autodiscover/mobilesync/requestschema/2006">
<Request>
<EMailAddress>user@example.com</EMailAddress>
<AcceptableResponseSchema>http://schemas.microsoft.com/exchange/autodiscover/mobilesync/responseschema/2006</AcceptableResponseSchema>
</Request>
</Autodiscover>"#;
    assert_eq!(detect_response_schema(body), ResponseSchema::MobileSync);
}

#[test]
fn test_detect_response_schema_default() {
    let body = "<Autodiscover><Request><EMailAddress>user@example.com</EMailAddress></Request></Autodiscover>";
    assert_eq!(detect_response_schema(body), ResponseSchema::Outlook);
}

#[test]
fn test_detect_response_schema_empty() {
    assert_eq!(detect_response_schema(""), ResponseSchema::Outlook);
}

#[test]
fn test_mobilesync_response_format() {
    let (status, _hdrs, body) =
        handle_mobilesync_xml("mail.example.com", "user@example.com", None, "User");
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("mobilesync/responseschema/2006"));
    assert!(body.contains("https://mail.example.com/Microsoft-Server-ActiveSync"));
    assert!(body.contains("<Type>MobileSync</Type>"));
    assert!(!body.contains("<Type>EXCH</Type>"));
    assert!(!body.contains("<Type>EXPR</Type>"));
    assert!(body.contains("<Culture>en:us</Culture>"));
    assert!(body.contains("<Action>"));
    assert!(body.contains("<Settings>"));
}

#[test]
fn mobilesync_response_points_at_gateway_host_for_any_mailbox_domain() {
    // The Android "Exchange" wizard and Microsoft AutoDetect probe
    // https://autodiscover.<mail-domain>/autodiscover/autodiscover.xml
    // (and the root-domain fallback https://<mail-domain>/...), both of
    // which are served through the same /autodiscover/autodiscover.xml
    // route on the gateway (see cloudflared/config.yml and
    // CLOUDFLARED_SETUP.md Step 2-3). Whatever mailbox domain the user
    // types, the returned MobileSync <Url> AND <Name> MUST be derived
    // from the configured gateway host (GATEWAY_HOST) — never from the
    // request's email domain or the hostname the client probed — so
    // every mailbox domain offered ends up with the single EAS service
    // URL. (Discovery reachability for a given domain additionally
    // requires that domain's own DNS/tunnel/TLS setup per
    // CLOUDFLARED_SETUP.md Step 2 — this test pins only the gateway's
    // mailbox-domain-independent response URL.)
    let gateway_host = "calendar.example.com";
    let expected_url = format!("https://{gateway_host}/Microsoft-Server-ActiveSync");
    let mailboxes = [
        "user@example.com",
        "user@example.org",
        "user@sub.example.com",
        "user@mail.other-domain.tld",
    ];
    for email in mailboxes {
        let (status, _hdrs, body) = handle_mobilesync_xml(gateway_host, email, None, "User");
        assert_eq!(status, StatusCode::OK, "status for {email}");
        assert!(
            body.contains(&format!("<Url>{expected_url}</Url>")),
            "<Url> must be the gateway EAS URL for {email}; got: {body}"
        );
        assert!(
            body.contains(&format!("<Name>{expected_url}</Name>")),
            "<Name> must be the gateway EAS URL for {email}; got: {body}"
        );
        assert!(
            body.contains(&format!("<EMailAddress>{email}</EMailAddress>")),
            "echoed email must be preserved for {email}; got: {body}"
        );
    }
}

#[test]
fn test_mobilesync_renders_resolved_display_name() {
    // The mobilesync <User>/<DisplayName> MUST carry the resolved user
    // display name (MS-ASCMD §2.2.3.49.1), not a product brand.
    let (status, _hdrs, body) =
        handle_mobilesync_xml("mail.example.com", "user@example.com", None, "Chris Gray");
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("<DisplayName>Chris Gray</DisplayName>"));
    assert!(body.contains("<EMailAddress>user@example.com</EMailAddress>"));
    assert!(!body.contains("Stalwart Mail"));
}

#[test]
fn test_mobilesync_omits_display_name_when_empty() {
    // Spec marks <DisplayName> as optional (0…1); an unresolvable name
    // omits the element rather than emitting a fabricated placeholder.
    let (status, _hdrs, body) =
        handle_mobilesync_xml("mail.example.com", "user@example.com", None, "");
    assert_eq!(status, StatusCode::OK);
    assert!(!body.contains("<DisplayName>"));
    assert!(body.contains("<EMailAddress>user@example.com</EMailAddress>"));
    assert!(!body.contains("Stalwart Mail"));
}

#[test]
fn test_mobilesync_escapes_display_name() {
    let (status, _hdrs, body) = handle_mobilesync_xml(
        "mail.example.com",
        "user@example.com",
        None,
        r#"Chris <"x"> & Friends"#,
    );
    assert_eq!(status, StatusCode::OK);
    // quick-xml's full escaper maps & < > " to these entity references.
    let expected: &str = "<DisplayName>Chris &lt;&quot;x&quot;&gt; &amp; Friends</DisplayName>";
    assert!(
        body.contains(expected),
        "expected escaped DisplayName not found; got: {body}"
    );
    // Raw metacharacters must never leak into the XML output, and the
    // response must never show the gateway product brand as the user name.
    assert!(!body.contains(r#"Chris <"x"> & Friends"#));
    assert!(!body.contains("Stalwart Mail"));
}

#[test]
fn test_derive_display_name_from_email() {
    assert_eq!(derive_display_name("john.doe@example.com"), "John Doe");
    assert_eq!(derive_display_name("john_doe@example.com"), "John Doe");
    assert_eq!(derive_display_name("john-doe@example.com"), "John Doe");
    assert_eq!(derive_display_name("john@example.com"), "John");
    assert_eq!(derive_display_name("MARY@example.com"), "Mary");
    assert_eq!(derive_display_name("a.b.c@example.com"), "A B C");
    assert_eq!(derive_display_name("user+tag@example.com"), "User Tag");
    // Leading run: stop at the first disallowed character so a mail-system
    // special never fuses two tokens — "john!doe" → "John", not "Johndoe".
    assert_eq!(derive_display_name("john!doe@example.com"), "John");
    // Leading separator is trimmed away: "+user" → "User".
    assert_eq!(derive_display_name("+user@example.com"), "User");
    // No usable local-part token → empty (element omitted by caller).
    assert_eq!(derive_display_name("@example.com"), "");
    assert_eq!(derive_display_name(""), "");
    assert_eq!(derive_display_name("---@@@"), "");
    assert_eq!(derive_display_name("!nope@example.com"), "");
}

#[test]
fn test_derive_display_name_output_cap_holds_after_case_expansion() {
    // The 512-char cap is on the RENDERED output. Lowercasing a long run of
    // ASCII is 1:1 (no expansion), so a 600-char local part is truncated to
    // 512 in the output, not silently allowed to exceed it.
    let local: String = "a".repeat(600);
    let name = derive_display_name(&format!("{local}@example.com"));
    assert_eq!(name.chars().count(), 512);
}

#[test]
fn test_is_mobilesync_schema_matches_dispatcher() {
    let ms = r#"<Autodiscover><Request>
<EMailAddress>user@example.com</EMailAddress>
<AcceptableResponseSchema>http://schemas.microsoft.com/exchange/autodiscover/mobilesync/responseschema/2006</AcceptableResponseSchema>
</Request></Autodiscover>"#;
    let outlook = r#"<Autodiscover><Request>
<EMailAddress>user@example.com</EMailAddress>
<AcceptableResponseSchema>http://schemas.microsoft.com/exchange/autodiscover/outlook/responseschema/2006a</AcceptableResponseSchema>
</Request></Autodiscover>"#;
    assert!(is_mobilesync_schema(ms));
    assert!(!is_mobilesync_schema(outlook));
    // No schema hint → defaults to Outlook (matches detect_response_schema).
    assert!(!is_mobilesync_schema(""));
}

#[test]
fn test_resolve_user_display_name_falls_back_when_no_directory() {
    // No directory configured → derives from the request email.
    let none: Option<&std::sync::Arc<dyn crate::directory::DirectoryLookup>> = None;
    assert_eq!(
        resolve_user_display_name(none, "john.doe@example.com"),
        "John Doe"
    );
    assert_eq!(resolve_user_display_name(none, "mary@example.com"), "Mary");
}

#[test]
fn test_outlook_response_format() {
    let (status, _hdrs, body) = handle_outlook_xml(
        "mail.example.com",
        "user@example.com",
        "mail.example.com",
        true,
        &AuthAdvert::Basic,
        false,
    );
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("outlook/responseschema/2006a"));
    assert!(body.contains("https://mail.example.com/EWS/Exchange.asmx"));
    assert!(body.contains("https://mail.example.com/Microsoft-Server-ActiveSync"));
    assert!(body.contains("<Type>EXCH</Type>"));
    assert!(body.contains("<Type>EXPR</Type>"));
    assert!(body.contains("<ServerExclusiveConnect>on</ServerExclusiveConnect>"));
    // By default (Basic) the EXCH/EXPR blocks advertise Basic auth only.
    assert_eq!(body.matches("<AuthPackage>Basic</AuthPackage>").count(), 2);
    assert!(!body.contains("OAuth2"));
}

#[test]
fn test_outlook_response_advertises_server_version_in_both_blocks() {
    // MS-OXDSCLI puts `<ServerVersion>` in BOTH the EXCH and EXPR Protocol
    // blocks so an external (EXPR) client receives the same version stamp as
    // an internal (EXCH) one; omitting it from EXPR left external Outlook
    // with inconsistent/incomplete version metadata.
    let (status, _hdrs, body) = handle_outlook_xml(
        "mail.example.com",
        "user@example.com",
        "mail.example.com",
        true,
        &AuthAdvert::Basic,
        false,
    );
    assert_eq!(status, StatusCode::OK);
    let sv = format!(
        "<ServerVersion>{}</ServerVersion>",
        crate::version::current().render_server_version_element()
    );
    assert_eq!(
        body.matches(&sv).count(),
        2,
        "<ServerVersion> must appear in both EXCH and EXPR Protocol blocks"
    );
}

#[test]
fn test_outlook_response_includes_mapi_http_block() {
    let (status, _hdrs, body) = handle_outlook_xml(
        "mail.example.com",
        "user@example.com",
        "mail.example.com",
        false,
        &AuthAdvert::Basic,
        true,
    );
    assert_eq!(status, StatusCode::OK);
    // The mapiHttp Protocol element carries the `Type` and `Version` XML
    // *attributes* (not a `<Type>` child element) per MS-OXDSCLI
    // §2.2.4.1.1.2.6 — Classic Outlook for Windows matches on this exact form
    // and treats a `<Type>mapiHttp</Type>` child element as an unavailable
    // MAPI/HTTP endpoint. The canonical MS-OXDSCLI §4.4 example is
    // `<Protocol Type="mapiHttp" Version="1">`.
    assert!(body.contains("<Protocol Type=\"mapiHttp\" Version=\"1\">"));
    assert!(!body.contains("<Type>mapiHttp</Type>"));
    // MailStore ExternalUrl points to the MAPI/HTTP mailbox endpoint and
    // carries the MailboxId query parameter per MS-OXDSCLI §2.2.4.1.1.2.6.29.
    assert!(body.contains("https://mail.example.com/mapi/emsmdb?MailboxId=user@example.com"));
    // AddressBook ExternalUrl points to the NSPI endpoint separately.
    assert!(body.contains("https://mail.example.com/mapi/nspi?MailboxId=user@example.com"));
}

#[test]
fn test_outlook_response_omits_mapi_http_block_when_mapi_disabled() {
    // AUDIT3 #17: the mapiHttp block is omitted only when MAPI itself is
    // disabled (`include_mapi_http: false`), so clients fall back to
    // EWS/EAS; the shipped MAPI-on/HMA-off posture advertises it because
    // the endpoint accepts Basic without HMA.
    let (status, _hdrs, body) = handle_outlook_xml(
        "mail.example.com",
        "user@example.com",
        "mail.example.com",
        false,
        &AuthAdvert::Basic,
        false,
    );
    assert_eq!(status, StatusCode::OK);
    assert!(!body.contains("mapiHttp"));
    assert!(!body.contains("/mapi/emsmdb"));
    assert!(body.contains("<Type>EXCH</Type>"));
    assert!(body.contains("https://mail.example.com/EWS/Exchange.asmx"));
}

#[test]
fn test_oab_url_helper_format() {
    // The OABUrl is a virtual-directory URL: it MUST end with a trailing
    // slash because clients append `oab.xml` and the OAB data files to it
    // directly (MS-OXDSCLI §2.2.4.1.1.2.4 `<OABUrl>`).
    let url = oab_url("mail.example.com");
    assert!(url.starts_with("https://mail.example.com/OAB/"));
    assert!(url.ends_with('/'));
    assert_eq!(
        url,
        format!("https://mail.example.com/OAB/{}/", OAB_SERVER_GUID)
    );
}

#[test]
fn test_outlook_response_includes_oab_url() {
    // Both EXCH and EXPR Protocol blocks MUST advertise `<OABUrl>` per
    // MS-OXDSCLI §2.2.4.1.1.2.4 so Outlook can download the offline address
    // book; without it Classic Outlook shows an empty GAL and broken recipient
    // resolution.
    let (status, _hdrs, body) = handle_outlook_xml(
        "mail.example.com",
        "user@example.com",
        "mail.example.com",
        false,
        &AuthAdvert::Basic,
        false,
    );
    assert_eq!(status, StatusCode::OK);
    let expected = oab_url("mail.example.com");
    // Two occurrences: one in EXCH, one in EXPR.
    let occurrences = body.matches(&expected).count();
    assert_eq!(
        occurrences, 2,
        "OABUrl must be advertised in both EXCH and EXPR Protocol blocks"
    );
}

#[test]
fn test_ecp_url_helper_format() {
    // The EcpUrl is a virtual-directory base URL: it MUST end with a
    // trailing slash because Outlook / Classic Outlook append relative path
    // segments and query strings (e.g. `?rfr=ool&exsc=1`, `Options/`) to
    // it directly. It MUST NOT point at the EWS SOAP endpoint.
    let url = ecp_url("mail.example.com");
    assert!(url.starts_with("https://mail.example.com/ecp/"));
    assert!(url.ends_with('/'));
    assert_eq!(url, "https://mail.example.com/ecp/");
    assert!(!url.contains("/EWS/Exchange.asmx"));
}

#[test]
fn test_outlook_response_advertises_real_ecp_url() {
    // Both EXCH and EXPR Protocol blocks MUST advertise a real ECP
    // settings surface under `<EcpUrl>` (audit §1.3). The old value
    // pointed at `/EWS/Exchange.asmx` — the EWS SOAP endpoint — so the
    // OOF / OptIn / Regional settings deep-links Outlook builds by
    // appending to `<EcpUrl>` resolved to a SOAP XML fault and rendered
    // as broken panes. The correct value is the gateway's `/ecp/`
    // virtual directory (served by `src/ecp.rs`).
    let (status, _hdrs, body) = handle_outlook_xml(
        "mail.example.com",
        "user@example.com",
        "mail.example.com",
        false,
        &AuthAdvert::Basic,
        false,
    );
    assert_eq!(status, StatusCode::OK);
    let expected = ecp_url("mail.example.com");
    // Two occurrences: one in EXCH, one in EXPR.
    let occurrences = body.matches(&expected).count();
    assert_eq!(
        occurrences, 2,
        "EcpUrl must be advertised in both EXCH and EXPR Protocol blocks"
    );
    // The EWS SOAP endpoint MUST NOT be advertised as the EcpUrl.
    let ews_as_ecp = body
        .matches("<EcpUrl>https://mail.example.com/EWS/Exchange.asmx</EcpUrl>")
        .count();
    assert_eq!(
        ews_as_ecp, 0,
        "EcpUrl must not point at the EWS SOAP endpoint"
    );
}

#[test]
fn test_outlook_response_advertises_modern_auth_when_configured() {
    // When HMA is configured the EXCH/EXPR blocks MUST advertise
    // `<AuthPackage>OAuth2/CertificateBased</AuthPackage>` together with
    // `<OauthUrl>` and `<CompactDomain>` so Classic Outlook for Windows
    // provisions the account via Modern Auth instead of forcing the
    // legacy Basic prompt (audit §1.2). Without this advertisement Classic
    // Outlook refuses native account provisioning in HMA-only tenants.
    let advert = AuthAdvert::Modern {
        oauth_url: "https://login.example.com/".to_string(),
    };
    let (status, _hdrs, body) = handle_outlook_xml(
        "mail.example.com",
        "user@example.com",
        "mail.example.com",
        false,
        &advert,
        true,
    );
    assert_eq!(status, StatusCode::OK);
    // Both EXCH and EXPR blocks advertise the Modern Auth package.
    assert_eq!(
        body.matches("<AuthPackage>OAuth2/CertificateBased</AuthPackage>")
            .count(),
        2,
        "EXCH and EXPR blocks must advertise OAuth2/CertificateBased"
    );
    // No Basic advertisement leaks once HMA is configured.
    assert!(!body.contains("<AuthPackage>Basic</AuthPackage>"));
    // OauthUrl is advertised in both blocks with the configured issuer URL.
    assert_eq!(
        body.matches("<OauthUrl>https://login.example.com/</OauthUrl>")
            .count(),
        2
    );
    // CompactDomain is the issuer host authority, advertised in both blocks.
    assert_eq!(
        body.matches("<CompactDomain>login.example.com</CompactDomain>")
            .count(),
        2
    );
}

#[test]
fn test_outlook_response_basic_auth_is_default() {
    // By default (no HMA configured) the EXCH/EXPR blocks advertise Basic
    // auth only — backwards-compatible with the existing posture.
    let (status, _hdrs, body) = handle_outlook_xml(
        "mail.example.com",
        "user@example.com",
        "mail.example.com",
        false,
        &AuthAdvert::Basic,
        false,
    );
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.matches("<AuthPackage>Basic</AuthPackage>").count(), 2);
    assert!(!body.contains("<OauthUrl>"));
    assert!(!body.contains("<CompactDomain>"));
}

#[test]
fn test_host_authority_parses_issuer_urls() {
    assert_eq!(
        host_authority("https://login.microsoftonline.com/tenant/v2.0").as_deref(),
        Some("login.microsoftonline.com")
    );
    assert_eq!(
        host_authority("https://login.example.com:443/").as_deref(),
        Some("login.example.com")
    );
    assert_eq!(
        host_authority("login.example.com").as_deref(),
        Some("login.example.com")
    );
    assert_eq!(host_authority(""), None);
}

#[test]
fn test_soap_response_includes_oab_url() {
    // The SOAP autodiscover (GetUserSettings) MUST also surface an OABUrl
    // user setting for clients that resolve settings via the SOAP endpoint.
    let body = "<Autodiscover xmlns=\"http://schemas.microsoft.com/exchange/autodiscover/outlook/requestschema/2006\"><Request><EMailAddress>user@example.com</EMailAddress></Request></Autodiscover>";
    let (status, _hdrs, out) = handle_autodiscover_soap("mail.example.com", body);
    assert_eq!(status, StatusCode::OK);
    assert!(out.contains("<a:Name>OABUrl</a:Name>"));
    assert!(out.contains("<a:Name>ExternalOABUrl</a:Name>"));
    assert!(out.contains("<a:Name>InternalOABUrl</a:Name>"));
    assert!(out.contains(&oab_url("mail.example.com")));
}

/// [MS-OXWSADISC] `InternalPhotosUrl` / `ExternalPhotosUrl` name the REST
/// `GetUserPhoto` resource ([MS-OXWSPHOTO] §3.1.5.1.1). A client that gets
/// no value never asks for a photo, so the setting must be present and
/// point at the served route.
#[test]
fn test_soap_response_advertises_user_photo_urls() {
    let body = "<Autodiscover xmlns=\"http://schemas.microsoft.com/exchange/autodiscover/outlook/requestschema/2006\"><Request><EMailAddress>user@example.com</EMailAddress></Request></Autodiscover>";
    let (status, _hdrs, out) = handle_autodiscover_soap("mail.example.com", body);
    assert_eq!(status, StatusCode::OK);
    for name in ["InternalPhotosUrl", "ExternalPhotosUrl"] {
        assert!(
            out.contains(&format!("<a:Name>{name}</a:Name>")),
            "{name} is missing: {out}"
        );
    }
    assert_eq!(
        out.matches("https://mail.example.com/EWS/Exchange.asmx/s/GetUserPhoto")
            .count(),
        2,
        "both photo settings carry the served REST resource: {out}"
    );
}

#[test]
fn test_soap_response_advertises_real_ecp_url() {
    // The SOAP autodiscover GetUserSettings MUST advertise a real ECP
    // surface under `ExternalEcpUrl` / `InternalEcpUrl` (audit §1.3) — NOT
    // the EWS SOAP endpoint. Clients consuming the SOAP user-settings
    // payload build the same OOF / OptIn / Regional deep-links Outlook's
    // Outlook-XML path does, so the wrong value breaks the same panels.
    let body = "<Autodiscover xmlns=\"http://schemas.microsoft.com/exchange/autodiscover/outlook/requestschema/2006\"><Request><EMailAddress>user@example.com</EMailAddress></Request></Autodiscover>";
    let (status, _hdrs, out) = handle_autodiscover_soap("mail.example.com", body);
    assert_eq!(status, StatusCode::OK);
    let expected = ecp_url("mail.example.com");
    assert!(out.contains("<a:Name>ExternalEcpUrl</a:Name>"));
    assert!(out.contains("<a:Name>InternalEcpUrl</a:Name>"));
    // Both External + Internal EcpUrl settings carry the real /ecp/ URL.
    assert_eq!(out.matches(&expected).count(), 2);
    // The EWS SOAP endpoint must never appear as an EcpUrl value. Both
    // EcpUrl settings carry the /ecp/ URL, so the EWS value must NOT sit
    // adjacent to an EcpUrl Name element in the output.
    assert!(
            !out.contains("a:Name>ExternalEcpUrl</a:Name><a:Value>https://mail.example.com/EWS/Exchange.asmx</a:Value>")
        );
    assert!(
            !out.contains("a:Name>InternalEcpUrl</a:Name><a:Value>https://mail.example.com/EWS/Exchange.asmx</a:Value>")
        );
}

#[test]
fn test_autodiscover_xml_dispatches_mobilesync() {
    let body = r#"<Autodiscover><Request>
<EMailAddress>user@example.com</EMailAddress>
<AcceptableResponseSchema>http://schemas.microsoft.com/exchange/autodiscover/mobilesync/responseschema/2006</AcceptableResponseSchema>
</Request></Autodiscover>"#;
    let req = AutodiscoverXmlRequest {
        host: "mail.example.com",
        body,
        email: "user@example.com",
        accept_language: None,
        mail_host: "mail.example.com",
        include_imap_smtp: true,
        include_mapi_http: false,
        auth_advert: &AuthAdvert::Basic,
        mobilesync_display_name: "Chris Gray",
    };
    let (status, _, body_out) = handle_autodiscover_xml(&req);
    assert_eq!(status, StatusCode::OK);
    assert!(body_out.contains("mobilesync/responseschema/2006"));
    assert!(!body_out.contains("outlook/responseschema/2006a"));
    assert!(body_out.contains("<DisplayName>Chris Gray</DisplayName>"));
}

#[test]
fn test_autodiscover_xml_dispatches_outlook() {
    let body = r#"<Autodiscover><Request>
<EMailAddress>user@example.com</EMailAddress>
<AcceptableResponseSchema>http://schemas.microsoft.com/exchange/autodiscover/outlook/responseschema/2006a</AcceptableResponseSchema>
</Request></Autodiscover>"#;
    let req = AutodiscoverXmlRequest {
        host: "mail.example.com",
        body,
        email: "user@example.com",
        accept_language: None,
        mail_host: "mail.example.com",
        include_imap_smtp: true,
        include_mapi_http: false,
        auth_advert: &AuthAdvert::Basic,
        mobilesync_display_name: "Chris Gray",
    };
    let (status, _, body_out) = handle_autodiscover_xml(&req);
    assert_eq!(status, StatusCode::OK);
    assert!(body_out.contains("outlook/responseschema/2006a"));
    assert!(!body_out.contains("mobilesync/responseschema/2006"));
}

#[test]
fn test_autodiscover_xml_default_is_outlook() {
    let body = "<Autodiscover><Request><EMailAddress>user@example.com</EMailAddress></Request></Autodiscover>";
    let req = AutodiscoverXmlRequest {
        host: "mail.example.com",
        body,
        email: "user@example.com",
        accept_language: None,
        mail_host: "mail.example.com",
        include_imap_smtp: true,
        include_mapi_http: false,
        auth_advert: &AuthAdvert::Basic,
        mobilesync_display_name: "Chris Gray",
    };
    let (status, _, body_out) = handle_autodiscover_xml(&req);
    assert_eq!(status, StatusCode::OK);
    assert!(body_out.contains("outlook/responseschema/2006a"));
}

#[test]
fn test_detect_response_schema_namespaced_tag() {
    let body = r#"<Autodiscover xmlns:a="http://schemas.microsoft.com/exchange/autodiscover/mobilesync/requestschema/2006">
<a:Request>
<a:EMailAddress>user@example.com</a:EMailAddress>
<a:AcceptableResponseSchema>http://schemas.microsoft.com/exchange/autodiscover/mobilesync/responseschema/2006</a:AcceptableResponseSchema>
</a:Request>
</Autodiscover>"#;
    assert_eq!(detect_response_schema(body), ResponseSchema::MobileSync);
}

#[test]
fn test_detect_response_schema_tag_with_attributes() {
    let body = r#"<Autodiscover>
<Request>
<EMailAddress>user@example.com</EMailAddress>
<AcceptableResponseSchema xmlns="http://schemas.microsoft.com/exchange/autodiscover/outlook/responseschema/2006a">http://schemas.microsoft.com/exchange/autodiscover/outlook/responseschema/2006a</AcceptableResponseSchema>
</Request>
</Autodiscover>"#;
    assert_eq!(detect_response_schema(body), ResponseSchema::Outlook);
}

#[test]
fn test_detect_response_schema_namespaced_outlook() {
    let body = r#"<a:Autodiscover xmlns:a="http://schemas.microsoft.com/exchange/autodiscover/outlook/requestschema/2006">
<a:Request>
<a:EMailAddress>user@example.com</a:EMailAddress>
<a:AcceptableResponseSchema>http://schemas.microsoft.com/exchange/autodiscover/outlook/responseschema/2006a</a:AcceptableResponseSchema>
</a:Request>
</a:Autodiscover>"#;
    assert_eq!(detect_response_schema(body), ResponseSchema::Outlook);
}

#[test]
fn test_parse_culture_default() {
    assert_eq!(parse_culture_from_accept_language(None), "en:us");
    assert_eq!(parse_culture_from_accept_language(Some("")), "en:us");
}

#[test]
fn test_parse_culture_from_header() {
    assert_eq!(
        parse_culture_from_accept_language(Some("de-DE, en-US;q=0.5")),
        "de:de"
    );
    assert_eq!(parse_culture_from_accept_language(Some("en-US")), "en:us");
    assert_eq!(parse_culture_from_accept_language(Some("fr")), "fr:fr");
    assert_eq!(parse_culture_from_accept_language(Some("ja")), "ja:ja");
    assert_eq!(parse_culture_from_accept_language(Some("zh-CN")), "zh:cn");
    assert_eq!(
        parse_culture_from_accept_language(Some("zh-Hans-CN")),
        "zh:cn"
    );
    assert_eq!(
        parse_culture_from_accept_language(Some("en-US;q=0.9, de-DE;q=0.8")),
        "en:us"
    );
}

#[test]
fn test_parse_culture_rejects_non_rfc5646_tokens() {
    // The Accept-Language header is attacker-controlled; a token that is not a
    // plausible language subtag must fall back to the default rather than being
    // injected into the mobilesync `<Culture>` element.
    for hostile in [
        "<script>alert(1)</script>",
        "</Culture><script>",
        "a\"b",
        "&amp;",
        "a:b",
        "en US",
        "e",
        "abcdefghi",
        "-US",
        "é",
    ] {
        assert_eq!(
            parse_culture_from_accept_language(Some(hostile)),
            "en:us",
            "hostile Accept-Language {hostile:?} was not rejected"
        );
    }
    // A valid tag still parses.
    assert_eq!(parse_culture_from_accept_language(Some("pt-BR")), "pt:br");
    // The 8-character boundary is ACCEPTED (only 9 is rejected above), and the
    // worst-case output is 2x + ':' = 17 bytes.
    let eight = parse_culture_from_accept_language(Some("abcdefgh"));
    assert_eq!(eight, "abcdefgh:abcdefgh");
    assert_eq!(eight.len(), 17);
}

#[test]
fn test_mobilesync_response_culture_from_header() {
    let (status, _hdrs, body) = handle_mobilesync_xml(
        "mail.example.com",
        "user@example.com",
        Some("de-DE, en-US;q=0.5"),
        "Chris Gray",
    );
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("<Culture>de:de</Culture>"));
}

// --- V2 JSON tests ---

#[test]
fn test_json_activesync_protocol() {
    let (status, _hdrs, body) =
        handle_autodiscover_json("mail.example.com", Some("ActiveSync"), None);
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        r#"{"Protocol":"ActiveSync","Url":"https://mail.example.com/Microsoft-Server-ActiveSync"}"#
    );
}

#[test]
fn test_json_ews_protocol() {
    let (status, _hdrs, body) = handle_autodiscover_json("mail.example.com", Some("Ews"), None);
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        r#"{"Protocol":"Ews","Url":"https://mail.example.com/EWS/Exchange.asmx"}"#
    );
}

#[test]
fn test_json_autodiscoverv1_protocol() {
    let (status, _hdrs, body) =
        handle_autodiscover_json("mail.example.com", Some("AutodiscoverV1"), None);
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        r#"{"Protocol":"AutodiscoverV1","Url":"https://mail.example.com/autodiscover/autodiscover.xml"}"#
    );
}

#[test]
fn test_json_rest_protocol_rejected() {
    // The gateway has no REST endpoint; Rest must NOT be mapped to the
    // EWS URL (that would send strict clients down a dead end). Real
    // Exchange V2 behaviour for an unsupported protocol is a 400 error.
    let (status, _hdrs, body) = handle_autodiscover_json("mail.example.com", Some("Rest"), None);
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        r#"{"error":{"code":"InvalidProtocol","message":"The protocol 'rest' is not supported."}}"#
    );
}

#[test]
fn test_json_missing_protocol_is_error() {
    // Real Exchange V2 requires Protocol; an absent Protocol is a 400,
    // never a silent ActiveSync default.
    let (status, _hdrs, body) = handle_autodiscover_json("mail.example.com", None, None);
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        r#"{"error":{"code":"MissingProtocol","message":"The Protocol query parameter is required."}}"#
    );
}

#[test]
fn test_json_unrecognized_protocol_is_error() {
    let (status, _hdrs, body) =
        handle_autodiscover_json("mail.example.com", Some("Substrate"), None);
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.contains(r#""code":"InvalidProtocol""#));
    assert!(!body.contains(r#""Protocol":"ActiveSync""#));
    assert!(!body.contains("Url"));
}

#[test]
fn test_json_error_escapes_protocol_value() {
    // JSON injection via a crafted Protocol value must be neutralized.
    let (status, _hdrs, body) =
        handle_autodiscover_json("mail.example.com", Some("x\",\"Url\":\"http://evil"), None);
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(!body.contains(r#""Url":"http://evil""#));
    let parsed: serde_json::Value =
        serde_json::from_str(&body).expect("error body must be valid JSON");
    assert_eq!(parsed["error"]["code"], "InvalidProtocol");
}

#[test]
fn test_json_protocol_case_insensitive() {
    let (status, _hdrs, body) =
        handle_autodiscover_json("mail.example.com", Some("activesync"), None);
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        r#"{"Protocol":"ActiveSync","Url":"https://mail.example.com/Microsoft-Server-ActiveSync"}"#
    );
}

#[test]
fn test_json_no_extra_fields_in_activesync() {
    let (status, _hdrs, body) =
        handle_autodiscover_json("mail.example.com", Some("ActiveSync"), None);
    assert_eq!(status, StatusCode::OK);
    // V2 JSON must NOT contain V1-XML-era fields like ActiveSyncUrl,
    // MobileSyncUrl, EwsUrl, etc. — only Protocol + Url.
    assert!(!body.contains("ActiveSyncUrl"));
    assert!(!body.contains("MobileSyncUrl"));
    assert!(!body.contains("EwsUrl"));
    assert!(!body.contains("ExternalEwsUrl"));
}

#[test]
fn test_json_no_exchange_protocol_name() {
    // "Exchange" is not a valid V2 Protocol name — it must be rejected.
    let (status, _hdrs, body) =
        handle_autodiscover_json("mail.example.com", Some("Exchange"), None);
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(!body.contains(r#""Protocol""#));
    assert!(body.contains(r#""code":"InvalidProtocol""#));
}
