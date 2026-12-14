//! Tests for EAS `ValidateCert` chain validation ([MS-ASCMD] §2.2.1.22).
//!
//! The X.509 fixtures below were generated with OpenSSL and embedded so the
//! tests exercise real DER parsing, signature verification and trust-anchor
//! matching (not a mock):
//! - `ROOT`      self-signed CA (the trust anchor)
//! - `INT`       intermediate CA signed by ROOT
//! - `LEAF`      emailProtection leaf signed by INT, valid 2026-12-13..2027-12-13
//! - `EXPIRED`   emailProtection leaf signed by INT, valid 2020-01-01..2021-01-01
//! - `UNTRUSTED` self-signed CA that is NOT in the trust store

use super::*;
use base64::Engine;
use rustls_pki_types::CertificateDer;

const ROOT_B64: &str = "MIIDTTCCAjWgAwIBAgIUb2EEmqKT7EUxNLkiy17yTxPBOKIwDQYJKoZIhvcNAQELBQAwLjEdMBsGA1UEAwwUR2F0ZXdheSBUZXN0IFJvb3QgQ0ExDTALBgNVBAoMBFRlc3QwHhcNMjYxMjEzMjE1MTIwWhcNMzYxMjEwMjE1MTIwWjAuMR0wGwYDVQQDDBRHYXRld2F5IFRlc3QgUm9vdCBDQTENMAsGA1UECgwEVGVzdDCCASIwDQYJKoZIhvcNAQEBBQADggEPADCCAQoCggEBAK6WxxZW6z8VP0Binv8vppMsd4UgM2XnsR3zayrMLeuj7PQ2TpeoLbLZbbMfFdrM4UzN/ZfHjLDgTojspSMvtdO7jQOBE8K+qofyKu/3DGaGsB0378PFybw8zDjP7qP7FgFofqijxJsGHUgChO7TSlprW/tMF5qdsUUrfmbGHS0tO2H45TXLdr0wp/ssBH+W8ThSx9KYQVuShv+afOh6DC14MdKZuqAS0epe8Z6qalvt5x6c18eV/tzNoKziQimFXZKnMdZgG3/zpoq73Gf+NjgI9EPMMWwqzAl5GJ2hQCbxL/a8UOn/Qd8JRwfDSJWoA+qs4Bzqygi6orRNlgjbA9MCAwEAAaNjMGEwHQYDVR0OBBYEFNx0XqqT3oWswwqYGaBOZIjAlrDSMB8GA1UdIwQYMBaAFNx0XqqT3oWswwqYGaBOZIjAlrDSMA8GA1UdEwEB/wQFMAMBAf8wDgYDVR0PAQH/BAQDAgEGMA0GCSqGSIb3DQEBCwUAA4IBAQClZmYhLMmpnDoVR2diJQO0QiGP7Hu0XffYVCMw5zyg7BoYymTzrCm5ZnZMrNkuobcb4ld8LOK52HR/Z3L4nJQdnrojQdIN/QiVfuEIvem4JWxVlrWg19VlNr9Q8Wjp0Ix1mpY7ttzwj7pEPdHu2D9K710/m1JOtNYZQYPKnwmFPqdEIroRzce6q526DA8/WiZQXA/IRVo5GVtqqRNS8qzMCuN8Uc7fQpLxOslviV17zpnusXQVxbALX/md48rVM27WwAqxIzTUBLhK8i9I/6IkdFluX8SckaLDmxPtqkBd+bp0NVZSCqnai9MfiSEMtURLXykCOK/1B/+MdN6xT2+F";

const INT_B64: &str = "MIIDWDCCAkCgAwIBAgIUamAv7vvXCpx0o4hTsREs5Zuz74wwDQYJKoZIhvcNAQELBQAwLjEdMBsGA1UEAwwUR2F0ZXdheSBUZXN0IFJvb3QgQ0ExDTALBgNVBAoMBFRlc3QwHhcNMjYxMjEzMjE1MTIwWhcNMzUwMzAxMjE1MTIwWjA2MSUwIwYDVQQDDBxHYXRld2F5IFRlc3QgSW50ZXJtZWRpYXRlIENBMQ0wCwYDVQQKDARUZXN0MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAt5gr3ugDA7dqi4hkQSot67h7TsFmrEhSPdKAhOomRraxVH/2v+cWoxjdFu8WpODIyiqtYHGcsqcVKx0rZgErcgEg6Jy+oP+5zPUHfzIqxYWG+mQ+GW1SlKzjz15Iw8xO6sdEfId/vhcUFrB21ji0TTwwk7960FZkPPYP4bQgdExW8+QKFKvUCMytwAfaSX/LqmtsU0BBLd1ApSl7ym8C2T7b6v79Mcztf4ByOFaf/2082Y/3+ElINoycz2plC+Nq2jv1Qzg3jF8wa5Oej0DVGM382osR96BRiKVCdBq3w13gOXGebMxs9O73H+60jzq7a9fWX0VpAfKPqmYx2gX3YQIDAQABo2YwZDASBgNVHRMBAf8ECDAGAQH/AgEAMA4GA1UdDwEB/wQEAwIBBjAdBgNVHQ4EFgQUnDZ2oyczVpvVFqRCvTBypq9ghA4wHwYDVR0jBBgwFoAU3HReqpPehazDCpgZoE5kiMCWsNIwDQYJKoZIhvcNAQELBQADggEBAADYmp5fINQu3v1NKSfoEAHNcUuppyoi6+2VAO3dfgCkRZyYUWSYTXGn5Hlix0evfrinWW9kYjou9WX18CZ+trUc+7NrQLGWycMG10uypw+O6lmtaRbJr4cyCI1Ma23RfQSF6Nzze3Iic2EarZWwQlgX/x6NWPpd7Ky1m56nxytMIVKuPAi1XeDZassURTDuRoRNVYe5Rpzkaa4o75V/aoiAshhipqbNPTDrYYLJ5SavgpT5Hxlx9ZSxYl3AhRnUfdNvh0yLlaLR9x2dhYr4emyHAr1JbFRmWxM+R9RhjUKj79PmN3ciI6ogBHlgRAqDic+alQftw1CpLVuA7GwhVsg=";

const LEAF_B64: &str = "MIIDmjCCAoKgAwIBAgIUTNSJSyz7If4JCzLQu+n1/A27UtcwDQYJKoZIhvcNAQELBQAwNjElMCMGA1UEAwwcR2F0ZXdheSBUZXN0IEludGVybWVkaWF0ZSBDQTENMAsGA1UECgwEVGVzdDAeFw0yNjEyMTMyMTUxMjBaFw0yNzEyMTMyMTUxMjBaMEExDjAMBgNVBAMMBUFsaWNlMQ0wCwYDVQQKDARUZXN0MSAwHgYJKoZIhvcNAQkBFhFhbGljZUBleGFtcGxlLmNvbTCCASIwDQYJKoZIhvcNAQEBBQADggEPADCCAQoCggEBAKospfWv0QOYIuFH4ygwQbCllI6714kt1ILobkjNjKhZl2NIlMFtrYLgUfMtbwSr5mDa2f7jTVnka8j2ZeASsQff/pb15/lJmwGTxZ5FBDcqmGCjJLNqYAqWigY/5TxvCNefrF8Qi8z7iel/bWF7KRsAKD6g+zmqqiz+DhtCdxSxWZT4PIDaRubuzMnqcf6KugBJ91touJaGGJd8zV9HLgA7tad7bPuT2KvAKExVp1CU2P5uA9iPkNVCztO9Wjygd4Mle22aBhG6/OzoDEr+xhll/WTAjr8VDAUrKoh4LS0MSTtKhfm7/u4etkIJyFEKNdIqpLWKiObeEbpQ0IFMYtsCAwEAAaOBlDCBkTAMBgNVHRMBAf8EAjAAMA4GA1UdDwEB/wQEAwIFoDATBgNVHSUEDDAKBggrBgEFBQcDBDAcBgNVHREEFTATgRFhbGljZUBleGFtcGxlLmNvbTAdBgNVHQ4EFgQU5JQmxCtLkUKdkZRlrXaQYz+riAQwHwYDVR0jBBgwFoAUnDZ2oyczVpvVFqRCvTBypq9ghA4wDQYJKoZIhvcNAQELBQADggEBAAj3USkLGSUQU3lLhaANL6y8mFVsdjaIVvjLOo1dZoBGBfFBnMG2oJT7zpH578wR8nhLb0TPrQW+DHEn8eruBTNqnLUx2iSTHrKBqD4+1L43HvtbC+zFHlLY3lC90tXIAw0qrtSBSEEOVd3ZR1YPVCFuQxfOBBeq4efUEo5iwAUswBCrkfswtqoUS11qt8EEKfTJ9d2lYnkX6knh+X65mZNocEnkjV4mx5cYn37OHMzLoN4gvN5D0HdEt0rfHH6siKt8UOnlMsdiO1eucoW9Xhi9tRJH2qSYfNGm7PjhN7Y+UFiUOHMAFjlvIHsCamFSr21ymX0xV50nxx9nAFawWtc=";

const EXPIRED_B64: &str = "MIIDljCCAn6gAwIBAgIUTNSJSyz7If4JCzLQu+n1/A27UtgwDQYJKoZIhvcNAQELBQAwNjElMCMGA1UEAwwcR2F0ZXdheSBUZXN0IEludGVybWVkaWF0ZSBDQTENMAsGA1UECgwEVGVzdDAeFw0yMDAxMDEwMDAwMDBaFw0yMTAxMDEwMDAwMDBaMD0xDDAKBgNVBAMMA0JvYjENMAsGA1UECgwEVGVzdDEeMBwGCSqGSIb3DQEJARYPYm9iQGV4YW1wbGUuY29tMIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEA0AepTpd9EV4f/hEHnAgpxjbfqmz2ZjwtTuzPj0pWt0NA8XfLOS/TNbkUNAiWcWyMEPy2CR+mmu0U35zzZovA9p5/e/69ABH3XQJRmqRPn3Yt4LPDCQT63LOOlbQPXy4l41xo/Q79d2kVVGZwXEZTAw6Zh3Wjurw+pTj/Lsm7p32fCNDHTSwbokAk0DGGeYAT7MqWtGtOXoNtL8noixr7of5c1JV9Fu+T+sx4sNIUTSjmvo5fBCMQCwfGhRw0OQrQRyn0emnMR8Ad8zeGWkVk4aZWUqs3dgsgoaKJegBeJCWSw6NM50EHKecuwmDlelPpesHC/Iels6dELXLv+hN56wIDAQABo4GUMIGRMAwGA1UdEwEB/wQCMAAwDgYDVR0PAQH/BAQDAgWgMBMGA1UdJQQMMAoGCCsGAQUFBwMEMBwGA1UdEQQVMBOBEWFsaWNlQGV4YW1wbGUuY29tMB0GA1UdDgQWBBT4hn9KBpEmS6kVR4lbV6vbuYy1ZDAfBgNVHSMEGDAWgBScNnajJzNWm9UWpEK9MHKmr2CEDjANBgkqhkiG9w0BAQsFAAOCAQEALKeAlCO0wJF+2NQy5CM5hTPkRNKIuepp8U0/hLIieLhOrFAWtToEZUIp7R9nt0jZprgScCMoYNupAR+d5N2vZreKxNvwwMKQHl4N5wKtDvcf+5nVeuPDhnQ2+UzluphFKTMvPfAHIDHFWV/teGvfzICNtutcx0JfR/1uT0TyWwXDRgWAhGCRVVGWiZFIFjqtOD7aaWgr8r2w5PJuhcCSMZxFgxy+JxmyCSdY3MsMsf4spyGCqLmzcSi+zeGsqvjTr6gOvMNEDMRDDqxwQr+z8ESUg9rJgrJSH5ahOfTVBjf4Attsbn/Qv60uc0KymMm66lRWrQOEmR/0WaAcubw+oQ==";

const UNTRUSTED_B64: &str = "MIIDNzCCAh+gAwIBAgIUTmqYF9+FZHPZn0xHjdpjLpznZX0wDQYJKoZIhvcNAQELBQAwIzERMA8GA1UEAwwIUm9ndWUgQ0ExDjAMBgNVBAoMBVJvZ3VlMB4XDTI2MTIxMzIxNTEyMFoXDTM2MTIxMDIxNTEyMFowIzERMA8GA1UEAwwIUm9ndWUgQ0ExDjAMBgNVBAoMBVJvZ3VlMIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEA0aVZQV+1suIOTXTNpNOYcLNyvioh43ZQZzPbv4ZHh1cxfCvNV6q6toet0T9NUlkWodr/xpOoho2ug7HGVtQcVqqhKsFHUzAbv/H0RKSEtxLHAAZkkpgrKsZboVecSaK21Rd7Frpbu7jP6Hjgom6NKdKJYva2n/ge6W/87B4Emc5N+kHPgFaDglKr1mrFu9QhgnDzj2E5QpgDWSnGTQWNNNCO/e7mcP0iOJ1nY1mbGmtV4fWUWZbH43XwCYnvZY52Md+eCD1TQMb3q8gXk1SnhGyz4OGN5fLl+CVSc1V0urlYsjFsR85QST0JHskEQvoqotzewfzyBKKf17pSllutBQIDAQABo2MwYTAdBgNVHQ4EFgQUiTv9akoxIvvSJ2zU7xcayjM9e20wHwYDVR0jBBgwFoAUiTv9akoxIvvSJ2zU7xcayjM9e20wDwYDVR0TAQH/BAUwAwEB/zAOBgNVHQ8BAf8EBAMCAQYwDQYJKoZIhvcNAQELBQADggEBAGWLyYqxZKdP6EIJ1w0tc4eJUpEH9kAt519OGXjU0Lin1vmCfLxozXkQF8H/e4fZGuWaUnId4ksNAEHvs3pynWHL6tG+1S6OK9LQ2jzCG0EJT8y4sfpkr5mMRPw/s14HPnd0/4svts+1/FrNyHmLbCtm4NDocXdG83DBBVnE7ZAskNaToqbxihfaTBT5wgp/h4Ta/8yYWRC9FVie5GauJmWU1aZ6ScRui7PPKx+eoDf9KOmkOHrmoG020JG1EBKWuAfscXr6ZivAQs5jaRUzueiMo87QbZw7ZKLF1AKTN9Gcf4xIYZm7ttna7DOyLanB5RvVvq4d5rSGmvE9C9q84Mg=";

fn der(b64: &str) -> Vec<u8> {
    base64::engine::general_purpose::STANDARD
        .decode(b64)
        .expect("fixture base64")
}

fn anchor(b64: &str) -> CertificateDer<'static> {
    CertificateDer::from(der(b64))
}

/// Build a `ValidateCert` request body from DER base64 strings.
fn request_xml(certificates: &[&str], chain: &[&str], check_crl: Option<&str>) -> String {
    let mut xml = String::from(
        r#"<?xml version="1.0" encoding="utf-8"?><ValidateCert xmlns="ValidateCert:">"#,
    );
    if !chain.is_empty() {
        xml.push_str("<CertificateChain>");
        for c in chain {
            let _ = std::fmt::Write::write_fmt(
                &mut xml,
                format_args!("<Certificate>{c}</Certificate>"),
            );
        }
        xml.push_str("</CertificateChain>");
    }
    xml.push_str("<Certificates>");
    for c in certificates {
        let _ =
            std::fmt::Write::write_fmt(&mut xml, format_args!("<Certificate>{c}</Certificate>"));
    }
    xml.push_str("</Certificates>");
    if let Some(v) = check_crl {
        let _ = std::fmt::Write::write_fmt(&mut xml, format_args!("<CheckCRL>{v}</CheckCRL>"));
    }
    xml.push_str("</ValidateCert>");
    xml
}

fn now() -> UnixTime {
    UnixTime::now()
}

#[test]
fn valid_chain_to_trusted_root_is_success() {
    let xml = request_xml(&[LEAF_B64], &[INT_B64], None);
    let parsed = parse_request(&xml).expect("request parses");
    let out = validate(&parsed, &[anchor(ROOT_B64)], now());
    assert_eq!(out.global_status, 1, "valid chain must succeed");
    assert_eq!(out.cert_statuses, vec![1]);
}

#[test]
fn expired_certificate_is_status_7() {
    let xml = request_xml(&[EXPIRED_B64], &[INT_B64], None);
    let parsed = parse_request(&xml).expect("request parses");
    let out = validate(&parsed, &[anchor(ROOT_B64)], now());
    assert_eq!(out.global_status, 17);
    assert_eq!(out.cert_statuses, vec![7], "expired cert must be status 7");
}

#[test]
fn untrusted_root_is_status_4() {
    // The chain supplies the intermediate + an untrusted CA, but no path to the
    // configured trust anchor (ROOT).
    let xml = request_xml(&[LEAF_B64], &[INT_B64, UNTRUSTED_B64], None);
    let parsed = parse_request(&xml).expect("request parses");
    let out = validate(&parsed, &[anchor(UNTRUSTED_B64)], now());
    assert_eq!(out.global_status, 17);
    assert_eq!(out.cert_statuses, vec![4]);
}

#[test]
fn self_signed_ca_offered_as_end_entity_is_status_11() {
    // UNTRUSTED is a self-signed CA. Offered as an end-entity certificate it is
    // rejected as CA misuse before any trust decision (it is also untrusted).
    let xml = request_xml(&[UNTRUSTED_B64], &[], None);
    let parsed = parse_request(&xml).expect("request parses");
    let out = validate(&parsed, &[anchor(ROOT_B64)], now());
    assert_eq!(out.cert_statuses, vec![11]);
}

#[test]
fn trust_anchor_used_as_end_entity_is_status_11() {
    let xml = request_xml(&[ROOT_B64], &[], None);
    let parsed = parse_request(&xml).expect("request parses");
    let out = validate(&parsed, &[anchor(ROOT_B64)], now());
    assert_eq!(
        out.cert_statuses,
        vec![11],
        "a CA certificate offered as an end entity is misused"
    );
}

#[test]
fn check_crl_1_reports_revocation_unknown() {
    let xml = request_xml(&[LEAF_B64], &[INT_B64], Some("1"));
    let parsed = parse_request(&xml).expect("request parses");
    assert!(parsed.check_crl);
    let out = validate(&parsed, &[anchor(ROOT_B64)], now());
    assert_eq!(out.global_status, 17);
    assert_eq!(
        out.cert_statuses,
        vec![14],
        "CheckCRL=1 must not report success when revocation cannot be checked"
    );
}

#[test]
fn check_crl_0_ignores_unverifiable_revocation() {
    let xml = request_xml(&[LEAF_B64], &[INT_B64], Some("0"));
    let parsed = parse_request(&xml).expect("request parses");
    assert!(!parsed.check_crl);
    let out = validate(&parsed, &[anchor(ROOT_B64)], now());
    assert_eq!(out.cert_statuses, vec![1]);
}

#[test]
fn missing_certificates_is_protocol_error() {
    let xml = r#"<ValidateCert xmlns="ValidateCert:"><CheckCRL>0</CheckCRL></ValidateCert>"#;
    assert!(parse_request(xml).is_none());
}

#[test]
fn empty_certificates_is_protocol_error() {
    let xml = r#"<ValidateCert xmlns="ValidateCert:"><Certificates></Certificates></ValidateCert>"#;
    assert!(parse_request(xml).is_none());
}

#[test]
fn malformed_base64_certificate_is_status_10() {
    let xml = request_xml(&["not-valid-base64!!"], &[INT_B64], None);
    let parsed = parse_request(&xml).expect("request parses");
    assert_eq!(parsed.certificates.len(), 1);
    assert!(parsed.certificates[0].is_none());
    let out = validate(&parsed, &[anchor(ROOT_B64)], now());
    assert_eq!(out.global_status, 17);
    assert_eq!(
        out.cert_statuses,
        vec![10],
        "a malformed certificate is a format error (status 10), not a chain error"
    );
}

#[test]
fn self_closing_certificate_is_status_10() {
    let xml = r#"<ValidateCert xmlns="ValidateCert:"><Certificates><Certificate/></Certificates></ValidateCert>"#;
    let parsed = parse_request(xml).expect("request parses");
    assert_eq!(parsed.certificates.len(), 1);
    assert!(parsed.certificates[0].is_none());
    let out = validate(&parsed, &[anchor(ROOT_B64)], now());
    assert_eq!(out.cert_statuses, vec![10]);
}

#[test]
fn oversized_certificate_text_is_rejected_before_decode() {
    // More than MAX_CERT_TEXT_BYTES of base64 is rejected as an undecodable
    // certificate rather than being decoded into a large buffer.
    let huge = "A".repeat(MAX_CERT_TEXT_BYTES + 4);
    let xml = request_xml(&[&huge], &[], None);
    let parsed = parse_request(&xml).expect("request parses");
    assert_eq!(parsed.certificates.len(), 1);
    assert!(parsed.certificates[0].is_none());
}

#[test]
fn check_crl_xsd_spelling_is_accepted() {
    let xml = format!(
        r#"<ValidateCert xmlns="ValidateCert:"><Certificates><Certificate>{LEAF_B64}</Certificate></Certificates><CheckCrl>1</CheckCrl></ValidateCert>"#
    );
    let parsed = parse_request(&xml).expect("request parses");
    assert!(
        parsed.check_crl,
        "the XSD spelling CheckCrl must be honored"
    );
}

#[test]
fn empty_anchor_set_reports_untrusted() {
    let xml = request_xml(&[LEAF_B64], &[INT_B64], None);
    let parsed = parse_request(&xml).expect("request parses");
    let out = validate(&parsed, &[], now());
    assert_eq!(out.cert_statuses, vec![4]);
}

#[test]
fn too_many_certificates_is_rejected() {
    let certs: Vec<&str> = std::iter::repeat_n(LEAF_B64, MAX_VALIDATE_CERTIFICATES + 1).collect();
    let xml = request_xml(&certs, &[], None);
    assert!(parse_request(&xml).is_none());
}

#[test]
fn certificate_chain_absent_still_parses() {
    let xml = request_xml(&[LEAF_B64], &[], None);
    let parsed = parse_request(&xml).expect("request parses");
    assert!(parsed.chain.is_empty());
    assert_eq!(parsed.certificates.len(), 1);
}

#[test]
fn render_response_shape_and_wbxml_roundtrip() {
    let outcome = ValidateCertOutcome {
        global_status: 17,
        cert_statuses: vec![1, 7],
    };
    let xml = render_response(&outcome);
    assert!(xml.contains("<Status>17</Status>"));
    assert_eq!(xml.matches("<Certificate><Status>").count(), 2);

    // The response must encode as a WBXML ValidateCert document and decode
    // back with the same statuses (the client only understands WBXML here).
    let wbxml = crate::wbxml::Wbxml::new();
    let encoded = wbxml.encode(&xml).expect("WBXML encode");
    let decoded = wbxml.decode(&encoded).expect("WBXML decode");
    assert!(decoded.contains("<Status>17</Status>"));
    assert!(decoded.contains("<Status>7</Status>"));
}

#[test]
fn pem_bundle_parses_every_certificate() {
    let pem = format!(
        "-----BEGIN CERTIFICATE-----\n{ROOT_B64}\n-----END CERTIFICATE-----\n-----BEGIN CERTIFICATE-----\n{INT_B64}\n-----END CERTIFICATE-----\n"
    );
    let anchors = parse_pem_certificates(pem.as_bytes());
    assert_eq!(anchors.len(), 2);
}

#[test]
fn empty_pem_bundle_yields_no_anchors() {
    assert!(parse_pem_certificates(b"no certificates here").is_empty());
}

#[test]
fn check_crl_invalid_value_is_protocol_error() {
    let xml = request_xml(&[LEAF_B64], &[INT_B64], Some("2"));
    assert!(parse_request(&xml).is_none());
}

#[tokio::test]
async fn eas_command_dispatches_validate_cert_with_configured_anchors() {
    // A configured bundle makes the trust store deterministic for the test.
    let dir = std::env::temp_dir();
    let path = dir.join(format!("gw-validatecert-{}.pem", std::process::id()));
    let pem = format!("-----BEGIN CERTIFICATE-----\n{ROOT_B64}\n-----END CERTIFICATE-----\n");
    std::fs::write(&path, pem).expect("write PEM");

    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .expect("in-memory storage");
    storage.init_schema().await.expect("schema init");
    let cfg = crate::config::Config {
        smime_ca_bundle: path.to_string_lossy().into_owned(),
        hmac_secret: secrecy::SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = std::sync::Arc::new(crate::models::AppState::new(
        cfg,
        std::sync::Arc::new(storage),
    ));
    let wbxml = crate::wbxml::Wbxml::new();

    let valid = request_xml(&[LEAF_B64], &[INT_B64], None);
    let resp = crate::eas::handle_validate_cert(&state, &valid, &wbxml, false, "req-valid").await;
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("body");
    let text = String::from_utf8(body.to_vec()).expect("utf8");
    assert!(
        text.contains("<Status>1</Status>"),
        "a trusted chain must be acknowledged, got: {text}"
    );

    let expired = request_xml(&[EXPIRED_B64], &[INT_B64], None);
    let resp = crate::eas::handle_validate_cert(&state, &expired, &wbxml, false, "req-exp").await;
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("body");
    let text = String::from_utf8(body.to_vec()).expect("utf8");
    assert!(
        text.contains("<Status>17</Status>") && text.contains("<Certificate><Status>7</Status>"),
        "an expired certificate must fail closed with status 7, got: {text}"
    );

    let _ = std::fs::remove_file(&path);
}
