use super::{Digest, certs_from_cms_blob, certs_from_pem_or_der, harvest_mime};
use base64::Engine;

// Test fixtures generated with OpenSSL: a self-signed X.509 certificate
// for alice@example.com (SAN rfc822Name + pkcs-9 emailAddress in subject)
// and a detached CMS SignedData (smime.p7s) carrying that certificate.
const CERT_DER: &[u8] = include_bytes!("../../tests/fixtures/smime_alice.der");
const CERT_PEM: &[u8] = include_bytes!("../../tests/fixtures/smime_alice.pem");
const SIG_DER: &[u8] = include_bytes!("../../tests/fixtures/smime_sig.der");

#[test]
fn parses_certificate_der_and_extracts_email_identities() {
    let certs = certs_from_pem_or_der(CERT_DER, None);
    assert_eq!(certs.len(), 1);
    assert_eq!(certs[0].email, "alice@example.com");
    assert_eq!(certs[0].cert_der, CERT_DER);
    assert_eq!(
        certs[0].sha256,
        const_hex::encode(sha2::Sha256::digest(CERT_DER))
    );
    assert!(certs[0].not_before_unix > 0);
    assert!(certs[0].not_after_unix > certs[0].not_before_unix);
}

#[test]
fn parses_certificate_pem_and_ignores_file_stem_fallback() {
    let certs = certs_from_pem_or_der(CERT_PEM, Some("bob@example.com"));
    assert!(certs.iter().any(|c| c.email == "alice@example.com"));
    let certs = certs_from_pem_or_der(CERT_PEM, Some("not-an-email"));
    assert!(certs.iter().all(|c| c.email == "alice@example.com"));
}

#[test]
fn parses_detached_cms_signeddata_and_extracts_certificates() {
    let certs = certs_from_cms_blob(SIG_DER);
    assert!(!certs.is_empty(), "expected at least one certificate");
    assert_eq!(certs[0].1, CERT_DER);
}

#[test]
fn harvests_certificates_from_multipart_signed_mime() {
    let sig_b64 = base64::engine::general_purpose::STANDARD.encode(SIG_DER);
    let mime = format!(
        "From: Alice <alice@example.com>\r\n\
             To: Bob <bob@example.com>\r\n\
             Subject: signed\r\n\
             MIME-Version: 1.0\r\n\
             Content-Type: multipart/signed; protocol=\"application/pkcs7-signature\"; boundary=\"b\"\r\n\
             \r\n\
             --b\r\n\
             Content-Type: text/plain\r\n\r\n\
             hello\r\n\
             --b\r\n\
             Content-Type: application/pkcs7-signature; name=\"smime.p7s\"\r\n\
             Content-Transfer-Encoding: base64\r\n\
             Content-Disposition: attachment; filename=\"smime.p7s\"\r\n\
             \r\n\
             {sig_b64}\r\n\
             --b--\r\n"
    );
    let records = harvest_mime(mime.as_bytes());
    assert!(
        records.iter().any(|c| c.email == "alice@example.com"),
        "expected alice@example.com cert, got {records:?}"
    );
    assert!(records.iter().all(|c| !c.cert_der.is_empty()));
    // Unsigned mail yields nothing and must not panic.
    assert!(harvest_mime(b"From: a@b.c\r\n\r\nno signature").is_empty());
    assert!(harvest_mime(b"not mime at all").is_empty());
}

#[tokio::test]
async fn put_get_smime_cert_roundtrip() {
    let dir = std::env::temp_dir().join(format!("gateway-smime-store-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("test.db");
    let storage = crate::storage::Storage::new(&format!("sqlite://{}?mode=rwc", db.display()))
        .await
        .unwrap();
    storage.init_schema().await.unwrap();

    let recs = certs_from_pem_or_der(CERT_DER, None);
    let rec = recs.first().unwrap().clone();
    storage.put_smime_cert(&rec).await.unwrap();
    storage.put_smime_cert(&rec).await.unwrap(); // upsert refresh

    let now = chrono::Utc::now().timestamp();
    let got = storage
        .get_smime_certs("alice@example.com", now)
        .await
        .unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].cert_der, CERT_DER);
    // Unknown identity and outside validity window both miss.
    assert!(
        storage
            .get_smime_certs("nobody@example.com", now)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        storage
            .get_smime_certs("alice@example.com", rec.not_after_unix + 60)
            .await
            .unwrap()
            .is_empty()
    );

    let _ = std::fs::remove_dir_all(&dir);
}
