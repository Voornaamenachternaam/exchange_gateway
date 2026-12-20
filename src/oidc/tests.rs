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

/// A JWKS document is backend-authored: one past the 1 MiB ceiling is a fetch
/// failure (fail closed, no keys), never an unbounded buffer.
///
/// The body is VALID JSON (`{"keys":[]}` padded with whitespace), so the only
/// thing that can produce `JwksFetch` here is the size guard: without it the
/// document parses and verification reaches `UnknownKid`. Mutation caught:
/// removing the ceiling. (An invalid-JSON fixture would fail the same way
/// without the guard, so it could never see the guard go away.)
#[tokio::test]
async fn oversized_jwks_body_is_a_fetch_failure() {
    let mut body = String::from(r#"{"keys":[]}"#);
    body.push_str(&" ".repeat(super::MAX_JWKS_BYTES + 1 - body.len()));
    assert_eq!(body.len(), super::MAX_JWKS_BYTES + 1);
    let (verifier, _guard) = jwks_stub(body).await;
    let err = verifier.verify(&unsigned_token("k1")).await.unwrap_err();
    assert!(
        matches!(err, VerifyError::JwksFetch),
        "an oversized JWKS must fail closed, got {err:?}"
    );
}

/// A body of EXACTLY the ceiling is fetched: the bound is `>`, not `>=`.
/// Mutation caught: `>=`, which would refuse a legitimate maximum-size
/// document. (The body is not valid JSON, so the FETCH succeeds and a later
/// stage fails — what matters here is that the ceiling did not refuse it.)
#[tokio::test]
async fn jwks_body_at_the_ceiling_is_fetched() {
    // A VALID key set padded with (JSON-legal) whitespace to exactly the
    // ceiling: `JwksFetch` covers both the read and the parse, so only a
    // parseable document proves the READER accepted it.
    let mut body = String::from(r#"{"keys":[]}"#);
    body.push_str(&" ".repeat(super::MAX_JWKS_BYTES - body.len()));
    let (verifier, _guard) = jwks_stub(body).await;
    let err = verifier.verify(&unsigned_token("k1")).await.unwrap_err();
    assert!(
        matches!(err, VerifyError::UnknownKid),
        "a body at the ceiling must be fetched AND parsed, got {err:?}"
    );
}

/// Control: a small JWKS is fetched and PARSED, so the ceiling is a bound and
/// not a blanket refusal — the verification then fails on the unknown kid.
#[tokio::test]
async fn small_jwks_body_is_parsed_and_the_cap_is_not_a_blanket_refusal() {
    let (verifier, _guard) = jwks_stub(r#"{"keys":[]}"#.to_string()).await;
    let err = verifier.verify(&unsigned_token("k1")).await.unwrap_err();
    assert!(
        matches!(err, VerifyError::UnknownKid),
        "the JWKS fetch must succeed and the kid lookup fail, got {err:?}"
    );
}

/// The streaming guard (no `Content-Length`) is the ONLY bound for a chunked
/// JWKS: a body of EXACTLY the ceiling is read and parsed, one byte past it is
/// refused. Mutation caught: removing the in-loop running-total check, which
/// the declared-length tests above cannot see.
#[tokio::test]
async fn chunked_jwks_body_is_bounded_at_the_ceiling() {
    use axum::body::Body;
    use futures_util::stream;

    async fn verify_chunked(total: usize) -> Result<(), VerifyError> {
        let mut body = String::from(r#"{"keys":[]}"#);
        body.push_str(&" ".repeat(total - body.len()));
        let bytes = body.into_bytes();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stub");
        let port = listener.local_addr().expect("addr").port();
        let app = axum::Router::new().fallback(axum::routing::get(move || {
            let bytes = bytes.clone();
            async move {
                // A streamed body has no Content-Length, so only the reader
                // bounds it. Build the chunks per call (an `io::Error` is not
                // `Clone`, so the closure cannot capture a pre-built vector).
                let chunks: Vec<Result<axum::body::Bytes, std::io::Error>> = bytes
                    .chunks(16 * 1024)
                    .map(|c| Ok(axum::body::Bytes::copy_from_slice(c)))
                    .collect();
                axum::response::Response::builder()
                    .status(axum::http::StatusCode::OK)
                    .body(Body::from_stream(stream::iter(chunks)))
                    .expect("chunked response")
            }
        }));
        let guard = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve stub");
        });
        let verifier = TokenVerifier::new(format!("http://127.0.0.1:{port}"), "aud".into())
            .expect("token verifier");
        let out = verifier.verify(&unsigned_token("k1")).await.map(|_| ());
        guard.abort();
        out
    }

    assert!(
        matches!(
            verify_chunked(super::MAX_JWKS_BYTES).await,
            Err(VerifyError::UnknownKid)
        ),
        "a chunked body at the ceiling must be read and parsed"
    );
    assert!(
        matches!(
            verify_chunked(super::MAX_JWKS_BYTES + 1).await,
            Err(VerifyError::JwksFetch)
        ),
        "a chunked body one byte past the ceiling must be refused by the reader \
         (JwksFetch), not merely fail verification"
    );
}

/// Serve `body` at `/discovery/v2.0/keys` and build a verifier for that issuer.
async fn jwks_stub(body: String) -> (TokenVerifier, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind stub");
    let port = listener.local_addr().expect("addr").port();
    let app = axum::Router::new().fallback(axum::routing::get(move || {
        let body = body.clone();
        async move { body }
    }));
    let guard = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve stub");
    });
    let verifier = TokenVerifier::new(format!("http://127.0.0.1:{port}"), "aud".into())
        .expect("token verifier");
    (verifier, guard)
}

/// A JWT with a well-formed header (so the verifier reaches the JWKS fetch) and
/// a deliberately invalid signature.
fn unsigned_token(kid: &str) -> String {
    use base64::Engine;
    let enc = |v: &serde_json::Value| {
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v.to_string())
    };
    let header = serde_json::json!({"alg": "RS256", "typ": "JWT", "kid": kid});
    let payload = serde_json::json!({"exp": 9_999_999_999u64, "iss": "x", "aud": "aud"});
    let sig = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b"not-a-signature");
    format!("{}.{}.{}", enc(&header), enc(&payload), sig)
}
