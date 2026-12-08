use super::{TokenVerifier, VerifyError};

#[test]
fn verify_error_kinds_distinguishable() {
    let e = VerifyError::InvalidClaims("issuer".into());
    let malformed = VerifyError::Malformed;
    let kid = VerifyError::UnknownKid;
    assert!(matches!(e, VerifyError::InvalidClaims(_)));
    assert_eq!(malformed.to_string(), "malformed token");
    assert_eq!(kid.to_string(), "unknown kid");
}

#[tokio::test]
async fn rejects_empty_token() {
    let v =
        TokenVerifier::new("https://login.test/v2.0".into(), "aud".into()).expect("token verifier");
    let err = v.verify("").await.unwrap_err();
    assert!(matches!(err, VerifyError::Malformed));
}

#[tokio::test]
async fn rejects_nongarbage_token() {
    let v =
        TokenVerifier::new("https://login.test/v2.0".into(), "aud".into()).expect("token verifier");
    // Single dot only — decode_header will reject this.
    let err = v.verify("not-a-jwt").await.unwrap_err();
    assert!(matches!(err, VerifyError::Malformed));
}

#[test]
fn jwks_uri_well_formed() {
    let v = TokenVerifier::new(
        "https://login.microsoftonline.com/abc/v2.0/".into(),
        "aud".into(),
    )
    .expect("token verifier");
    assert_eq!(
        v.jwks_uri(),
        "https://login.microsoftonline.com/abc/v2.0/discovery/v2.0/keys"
    );
}
