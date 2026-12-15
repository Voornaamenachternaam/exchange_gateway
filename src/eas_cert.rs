//! EAS `ValidateCert` ([MS-ASCMD] §2.2.1.22) — real X.509 chain validation.
//!
//! A client that received an S/MIME certificate (in a signed message, or from
//! `ResolveRecipients` certificate retrieval) asks the server to decide whether
//! the certificate is trustworthy. The previous handler answered `Status 1` for
//! every request without ever looking at the certificate — a false success that
//! let a client trust an expired, self-signed, untrusted or revoked certificate.
//!
//! This module parses the request's `<Certificates>`/`<CertificateChain>` and
//! validates each end-entity certificate against the supplied chain and the
//! configured trust anchors using `rustls-webpki` (signature, validity period,
//! basic constraints, path building and trust-anchor membership). The result is
//! mapped onto the per-certificate status codes of [MS-ASCMD] §2.2.3.177.18.
//!
//! Revocation: the gateway has no CRL/OCSP fetcher (fetching a certificate's
//! attacker-supplied CRL distribution point would be an SSRF surface), so an
//! unverifiable revocation status is treated exactly as the spec directs:
//! `CheckCRL=0` (the default) tells the server it *should* ignore an unverifiable
//! status, so a chain that is otherwise valid is reported `Status 1` — this
//! means revocation was NOT checked, and `Status 1` does not establish that the
//! certificate is unrevoked; `CheckCRL=1` tells the server it *must not* ignore
//! it, so the certificate is reported `Status 14` (revocation status cannot be
//! determined) rather than a fabricated success.

use rustls_pki_types::{CertificateDer, TrustAnchor, UnixTime};
use webpki::{EndEntityCert, KeyUsage, anchor_from_trusted_cert};

/// `emailProtection` extended key usage (RFC 5280 §4.2.1.12; OID
/// 1.3.6.1.5.5.7.3.4) in DER content-octets form (without the OID tag/length,
/// which is what `webpki::KeyUsage::required_if_present` expects).
const EKU_EMAIL_PROTECTION: &[u8] = &[0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x04];

/// Upper bound on the number of certificates a single request may carry
/// (`<Certificates>` + `<CertificateChain>` combined). A legitimate S/MIME
/// chain is well under a dozen; the cap bounds both the base64 decode and the
/// path-building work per request.
pub const MAX_VALIDATE_CERTIFICATES: usize = 64;

/// Upper bound on a single decoded certificate. X.509 certificates are ~1-2 KiB;
/// 64 KiB is generous headroom while bounding one hostile base64 field.
pub const MAX_CERT_BYTES: usize = 64 * 1024;

/// Upper bound on the RAW base64 text of one `<Certificate>` before decoding.
/// 64 KiB of DER encodes to ~87.4 KiB of base64; the extra headroom allows
/// whitespace/line wrapping. Checking this BEFORE decoding means a hostile
/// multi-megabyte field is rejected without allocating a decoded buffer for it.
const MAX_CERT_TEXT_BYTES: usize = 128 * 1024;

/// Upper bound on the operator-configured PEM CA bundle read from disk. A
/// normal bundle (the OS store or a corporate root set) is well under a
/// megabyte; the cap keeps a misconfigured path from exhausting memory.
const MAX_CA_BUNDLE_BYTES: usize = 16 * 1024 * 1024;

// Per-certificate status codes ([MS-ASCMD] §2.2.3.177.18).
const STATUS_SUCCESS: u8 = 1;
const STATUS_PROTOCOL_ERROR: u8 = 2;
const STATUS_BAD_SIGNATURE: u8 = 3;
const STATUS_UNTRUSTED_SOURCE: u8 = 4;
const STATUS_BAD_CHAIN: u8 = 5;
const STATUS_NOT_FOR_SIGNING: u8 = 6;
const STATUS_EXPIRED: u8 = 7;
const STATUS_INCONSISTENT_VALIDITY: u8 = 8;
/// A certificate in the chain is used for something it is not valid for
/// ([MS-ASCMD] §2.2.3.177.18): a CA whose KeyUsage forbids `keyCertSign`.
const STATUS_CERT_INVALID_PURPOSE: u8 = 9;
const STATUS_BAD_CERT_FORMAT: u8 = 10;
const STATUS_CERT_MISUSED: u8 = 11;
const STATUS_REVOKED: u8 = 13;
const STATUS_REVOCATION_UNKNOWN: u8 = 14;
const STATUS_UNKNOWN_SERVER_ERROR: u8 = 17;

/// One parsed `ValidateCert` request. A `certificates` entry is `None` when the
/// client's base64/DER for that `<Certificate>` could not be decoded, so the
/// per-certificate status can still be reported (`Status 10` — the certificate
/// format is incorrect).
#[derive(Debug, Default)]
pub struct ParsedValidateCert {
    /// End-entity certificates from `<Certificates>` (in request order).
    pub certificates: Vec<Option<Vec<u8>>>,
    /// Intermediate/CA certificates from `<CertificateChain>`.
    pub chain: Vec<Vec<u8>>,
    /// `<CheckCRL>` (defaults to `false`, [MS-ASCMD] §2.2.3.26).
    pub check_crl: bool,
    /// Whether the required `<Certificates>` element was present.
    pub had_certificates: bool,
}

/// The result to render back to the client.
#[derive(Debug, PartialEq, Eq)]
pub struct ValidateCertOutcome {
    /// Global `<Status>`: `1` success, `2` protocol error, `17` failure.
    pub global_status: u8,
    /// One `<Certificate><Status>` per entry in `ParsedValidateCert::certificates`.
    pub cert_statuses: Vec<u8>,
}

impl ValidateCertOutcome {
    fn protocol_error() -> Self {
        Self {
            global_status: STATUS_PROTOCOL_ERROR,
            cert_statuses: Vec::new(),
        }
    }

    /// Global `Status 17` (failure) with no per-certificate verdicts, used when
    /// the server cannot run validation at all (for example a configured trust
    /// bundle could not be loaded). [MS-ASCMD] §2.2.3.177.18 defines only `1`
    /// (success) and `17` (failure) as global status values.
    pub fn server_error() -> Self {
        Self {
            global_status: STATUS_UNKNOWN_SERVER_ERROR,
            cert_statuses: Vec::new(),
        }
    }
}

/// Decode a base64 `<Certificate>` body into DER bytes. Whitespace (line
/// wrapping) is ignored per the XML `xs:base64Binary` lexical space.
fn decode_cert_base64(text: &str) -> Option<Vec<u8>> {
    use base64::Engine;
    // Bound the RAW text before building `compact`/decoding, so a hostile field
    // cannot force an allocation proportional to the request body.
    if text.len() > MAX_CERT_TEXT_BYTES {
        return None;
    }
    let compact: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.is_empty() {
        return None;
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(compact.as_bytes())
        .ok()?;
    if decoded.is_empty() || decoded.len() > MAX_CERT_BYTES {
        return None;
    }
    Some(decoded)
}

/// Parse a `ValidateCert` request body (already WBXML-decoded to XML).
///
/// Element matching is by LOCAL name so both the unqualified form the WBXML
/// decoder produces and a prefixed XML form (`ValidateCert:Certificate`) work.
/// A missing `<Certificates>` element, an empty certificate list, or a
/// `<CheckCRL>` that is not `0`/`1` yields `None` (a protocol error, global
/// `Status 2`). A per-certificate base64/DER failure does NOT fail the request:
/// it becomes a `None` entry so that certificate is reported `Status 10` (the
/// certificate format is incorrect).
pub fn parse_request(xml: &str) -> Option<ParsedValidateCert> {
    use quick_xml::Reader;
    use quick_xml::events::Event;

    let mut reader = Reader::from_str(xml);
    // Do NOT trim per text event: XML text content is the concatenation of all
    // text/CDATA/entity children, so `<CheckCRL>0 <!--c-->1</CheckCRL>` has the
    // value `0 1` (invalid), not `01`. The assembled value is trimmed ONCE below
    // before the integer parse, and certificate base64 strips whitespace itself.
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();

    let mut out = ParsedValidateCert::default();
    // Which container we are inside: Some(true) = Certificates, Some(false) =
    // CertificateChain, None = neither.
    let mut in_certificates = false;
    let mut in_chain = false;
    // The local name of the element whose text we are accumulating.
    let mut capture: Option<u8> = None; // 1 = certificate text, 2 = checkcrl
    let mut text_buf = String::new();
    // Set when the accumulated text of the current element is unusable: it
    // exceeds `MAX_CERT_TEXT_BYTES` (the buffer then stops growing, bounding
    // accumulation independently of the already-bounded request body and WBXML
    // expansion factor) or contains a character reference that does not resolve
    // to a character. Either way the value is treated as undecodable/invalid.
    let mut text_invalid = false;
    let mut check_crl_text: Option<String> = None;
    // A second `<CheckCRL>` (either spelling) is a protocol error: MS-ASCMD
    // §2.2.3.26 permits at most one, and letting a later flag replace an earlier
    // one could downgrade `CheckCRL=1` to `0` (skipping revocation).
    let mut check_crl_seen = false;
    // MS-ASCMD §6.47 / the §2.2.1.22 schema permit exactly one `<Certificates>`
    // and at most one `<CertificateChain>`. A repeated container is a protocol
    // error, never a silent accumulation (a second `<Certificates>` after the
    // first closed would otherwise append to the same list).
    let mut certificates_seen = false;
    let mut chain_seen = false;
    let mut total_certs = 0usize;
    // Element depth (the ValidateCert root is depth 1) and the depth of the
    // currently open certificate container, used to require that <Certificate>
    // and <CheckCRL> sit at their schema-declared positions.
    let mut depth: usize = 0;
    let mut container_depth: Option<usize> = None;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                depth = depth.saturating_add(1);
                match e.local_name().as_ref() {
                    "Certificates" => {
                        // A certificate container MUST be a direct child of the
                        // ValidateCert root ([MS-ASCMD] §2.2.1.22 schema), and
                        // only ONE is allowed.
                        if depth != 2 || certificates_seen {
                            return None;
                        }
                        certificates_seen = true;
                        in_certificates = true;
                        container_depth = Some(depth);
                    }
                    "CertificateChain" => {
                        if depth != 2 || chain_seen {
                            return None;
                        }
                        chain_seen = true;
                        in_chain = true;
                        container_depth = Some(depth);
                    }
                    "Certificate" => {
                        // A <Certificate> MUST be a DIRECT child of
                        // <Certificates> or <CertificateChain>.
                        if container_depth != Some(depth.saturating_sub(1)) {
                            return None;
                        }
                        capture = Some(1);
                        text_buf.clear();
                        text_invalid = false;
                    }
                    // The XSD spells this `CheckCrl`; the WBXML tag table spells
                    // it `CheckCRL`. Accept both. `CheckCRL` is a direct child of
                    // the ValidateCert root.
                    "CheckCRL" | "CheckCrl" => {
                        if depth != 2 || check_crl_seen {
                            return None;
                        }
                        check_crl_seen = true;
                        capture = Some(2);
                        text_buf.clear();
                        text_invalid = false;
                    }
                    _ => {}
                }
            }
            // A self-closing `<Certificate/>` is an empty (invalid) certificate,
            // not an absent one: count it so the client still gets a per-cert
            // status instead of a silent omission.
            Ok(Event::Empty(e)) => match e.local_name().as_ref() {
                // A self-closing container still COUNTS as the one permitted
                // occurrence, so a second container (open or empty) is rejected.
                // An `Empty` event does not change `depth`, so a root child is at
                // depth 1 here (the root `Start` took depth to 1).
                "Certificates" => {
                    if depth != 1 || certificates_seen {
                        return None;
                    }
                    certificates_seen = true;
                }
                "CertificateChain" => {
                    if depth != 1 || chain_seen {
                        return None;
                    }
                    chain_seen = true;
                }
                "Certificate" => {
                    if container_depth != Some(depth) {
                        return None;
                    }
                    total_certs += 1;
                    if total_certs > MAX_VALIDATE_CERTIFICATES {
                        return None;
                    }
                    if in_certificates {
                        out.had_certificates = true;
                        out.certificates.push(None);
                    }
                }
                "CheckCRL" | "CheckCrl" => {
                    if depth != 2 || check_crl_seen {
                        return None;
                    }
                    check_crl_seen = true;
                    // Present but empty: not a valid xs:integer.
                    check_crl_text = Some(String::new());
                }
                _ => {}
            },
            Ok(Event::Text(t)) => {
                if capture.is_some() && !text_invalid {
                    let s = match quick_xml::escape::unescape(t.as_ref()) {
                        Ok(s) => s,
                        Err(_) => std::borrow::Cow::Borrowed(t.as_ref()),
                    };
                    if text_buf.len().saturating_add(s.len()) > MAX_CERT_TEXT_BYTES {
                        text_invalid = true;
                    } else {
                        text_buf.push_str(&s);
                    }
                }
            }
            Ok(Event::CData(t)) => {
                if capture.is_some() && !text_invalid {
                    if text_buf.len().saturating_add(t.len()) > MAX_CERT_TEXT_BYTES {
                        text_invalid = true;
                    } else {
                        text_buf.push_str(t.as_ref());
                    }
                }
            }
            // A character reference (`&#49;`) is a valid lexical form of the
            // same text (e.g. `<CheckCRL>&#49;</CheckCRL>` means `1`). Resolve
            // it into the buffer under the same bound. A reference that does
            // not resolve to a character (a named entity such as `&amp;`, which
            // is not valid base64/boolean text here) makes the value invalid
            // instead of silently dropping it and reading the flag as absent.
            Ok(Event::GeneralRef(r)) => {
                if capture.is_some() && !text_invalid {
                    match r.resolve_char_ref() {
                        Ok(Some(c)) => {
                            let mut utf8 = [0u8; 4];
                            let s = c.encode_utf8(&mut utf8);
                            if text_buf.len().saturating_add(s.len()) > MAX_CERT_TEXT_BYTES {
                                text_invalid = true;
                            } else {
                                text_buf.push_str(s);
                            }
                        }
                        Ok(None) | Err(_) => text_invalid = true,
                    }
                }
            }
            Ok(Event::End(e)) => {
                match e.local_name().as_ref() {
                    "Certificate" => {
                        if capture == Some(1) {
                            capture = None;
                            total_certs += 1;
                            if total_certs > MAX_VALIDATE_CERTIFICATES {
                                // Too many certificates: refuse the request rather
                                // than validate an unbounded set.
                                return None;
                            }
                            let der = if text_invalid {
                                None
                            } else {
                                decode_cert_base64(&text_buf)
                            };
                            if in_certificates {
                                out.had_certificates = true;
                                out.certificates.push(der);
                            } else if in_chain && let Some(der) = der {
                                out.chain.push(der);
                            }
                        }
                    }
                    "CheckCRL" | "CheckCrl" => {
                        if capture == Some(2) {
                            capture = None;
                            if text_invalid {
                                // An over-long CheckCRL is not a valid boolean.
                                return None;
                            }
                            check_crl_text = Some(std::mem::take(&mut text_buf));
                        }
                    }
                    "Certificates" => {
                        in_certificates = false;
                        if container_depth == Some(depth) {
                            container_depth = None;
                        }
                    }
                    "CertificateChain" => {
                        in_chain = false;
                        if container_depth == Some(depth) {
                            container_depth = None;
                        }
                    }
                    _ => {}
                }
                depth = depth.saturating_sub(1);
            }
            Ok(Event::Eof) => {
                // quick-xml does not reject an UNCLOSED element at EOF: a
                // truncated `<CheckCRL>1` (or any open element) reaches EOF with
                // its capture pending. Accept EOF only when every element is
                // closed (depth back to 0) and no capture is in flight, so a
                // truncated request is a protocol error, not a silent "flag
                // absent" that would validate with `CheckCRL=0`.
                if depth != 0 || capture.is_some() {
                    return None;
                }
                break;
            }
            Err(_) => return None,
            _ => {}
        }
        buf.clear();
    }

    if let Some(raw) = check_crl_text {
        // `CheckCRL` is an XML-Schema `integer` ([MS-ASDTYPE] §2.6,
        // [XMLSCHEMA2/2] §3.3.13): optional sign, leading zeros allowed, and no
        // empty lexical form. Only 0 and 1 are meaningful; anything else is a
        // protocol error.
        out.check_crl = parse_check_crl_flag(&raw)?;
    }

    if !out.had_certificates || out.certificates.is_empty() {
        return None;
    }
    Some(out)
}

/// Parse a `CheckCRL` value as the XML-Schema `integer` type ([MS-ASDTYPE]
/// §2.6, [XMLSCHEMA2/2] §3.3.13): an optional sign and one or more digits,
/// with leading zeros permitted (`01` = 1). Only `0` and `1` are meaningful;
/// an empty value (no integer lexical form) and any other magnitude are
/// rejected. Implemented without an integer parse so an arbitrarily long digit
/// string cannot overflow.
fn parse_check_crl_flag(raw: &str) -> Option<bool> {
    let s = raw.trim();
    let negative = s.starts_with('-');
    let digits = s
        .strip_prefix('-')
        .or_else(|| s.strip_prefix('+'))
        .unwrap_or(s);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let significant = digits.trim_start_matches('0');
    if significant.is_empty() {
        // 0, -0, +0, 000 ...
        return Some(false);
    }
    if !negative && significant == "1" {
        return Some(true);
    }
    None
}

/// Map a `rustls-webpki` verification error onto a per-certificate status.
fn map_webpki_error(err: &webpki::Error) -> u8 {
    use webpki::Error as E;
    match err {
        E::CertExpired { .. } | E::CertNotValidYet { .. } => STATUS_EXPIRED,
        E::InvalidCertValidity => STATUS_INCONSISTENT_VALIDITY,
        E::BadDer
        | E::BadDerTime
        | E::TrailingData(_)
        | E::MalformedExtensions
        | E::UnsupportedCertVersion
        | E::ExtensionValueInvalid => STATUS_BAD_CHAIN,
        E::UnknownIssuer => STATUS_UNTRUSTED_SOURCE,
        E::InvalidSignatureForPublicKey | E::SignatureAlgorithmMismatch => STATUS_BAD_SIGNATURE,
        E::CaUsedAsEndEntity | E::EndEntityUsedAsCa | E::PathLenConstraintViolated => {
            STATUS_CERT_MISUSED
        }
        E::RequiredEkuNotFoundContext(_) | E::EmptyEkuExtension => STATUS_NOT_FOR_SIGNING,
        E::CertRevoked => STATUS_REVOKED,
        E::UnknownRevocationStatus => STATUS_REVOCATION_UNKNOWN,
        E::UnsupportedCriticalExtension => STATUS_BAD_CERT_FORMAT,
        // Name-constraint and other policy failures mean the issuer is not an
        // acceptable authority for this certificate.
        E::NameConstraintViolation
        | E::MalformedNameConstraint
        | E::MaximumNameConstraintComparisonsExceeded => STATUS_UNTRUSTED_SOURCE,
        _ => STATUS_UNKNOWN_SERVER_ERROR,
    }
}

/// The verdict of the KeyUsage signer check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyUsageVerdict {
    /// No KeyUsage extension, or it permits `digitalSignature`/`nonRepudiation`.
    Allowed,
    /// A KeyUsage extension is present and permits neither signing bit.
    Forbidden,
    /// A KeyUsage extension is present but its value cannot be decoded
    /// (malformed BIT STRING). Fail closed: an extension we cannot interpret
    /// must not be treated like an absent one, so the certificate is rejected.
    Malformed,
}

/// Classify the leaf certificate's X.509 KeyUsage extension (RFC 5280 §4.2.1.3)
/// for S/MIME signing.
///
/// `rustls-webpki` deliberately ignores the KeyUsage BIT STRING (see
/// `rustls-webpki` `verify_cert.rs`: "For cert validation, we ignore the
/// KeyUsage extension. For CA certificates, BasicConstraints.cA makes KeyUsage
/// redundant."). `webpki::KeyUsage::required_if_present` checks the Extended
/// KeyUsage OIDs, not these bits, so a leaf with `emailProtection` EKU but a
/// KeyUsage of only `keyEncipherment`/`keyAgreement` would otherwise be reported
/// valid for S/MIME signing. A certificate with NO KeyUsage extension is
/// unconstrained (RFC 5280 §4.2.1.3) and is [`KeyUsageVerdict::Allowed`]. A
/// certificate `x509-cert` cannot parse at all is [`KeyUsageVerdict::Malformed`]
/// (fail closed: its KeyUsage cannot be read, so it must not pass as a signer).
/// A KeyUsage extension whose DER value cannot be decoded is likewise
/// [`KeyUsageVerdict::Malformed`] — chain validation never decodes a leaf's
/// KeyUsage, so this is the only place a malformed BIT STRING is seen, and
/// treating it as absent would pass a tampered leaf as a signer.
fn key_usage_verdict(der: &[u8]) -> KeyUsageVerdict {
    use der::Decode;

    // id-ce-keyUsage (RFC 5280 §4.2.1.3).
    const OID_KEY_USAGE: der::oid::ObjectIdentifier =
        der::oid::ObjectIdentifier::new_unwrap("2.5.29.15");

    // A leaf `x509-cert` cannot parse (for example a serial longer than 20
    // octets, which RFC 5280 §4.1.2.2 forbids but `webpki` tolerates) has a
    // KeyUsage we CANNOT read. webpki never decodes a leaf's KeyUsage, so a
    // leaf with a signing-forbidding extension would otherwise pass as a signer
    // (`Status 1`). Fail closed: an unreadable leaf is a malformed certificate
    // (`Status 10`), never a silent "allowed".
    let Ok(cert) = x509_cert::Certificate::from_der(der) else {
        return KeyUsageVerdict::Malformed;
    };
    let Some(extensions) = cert.tbs_certificate().extensions() else {
        return KeyUsageVerdict::Allowed;
    };
    for ext in extensions.iter() {
        if ext.extn_id != OID_KEY_USAGE {
            continue;
        }
        return classify_key_usage(ext.extn_value.as_bytes());
    }
    KeyUsageVerdict::Allowed
}

/// Classify a KeyUsage extension's DER VALUE (a BIT STRING). A value that does
/// not decode is [`KeyUsageVerdict::Malformed`] (fail closed), distinct from a
/// decodable extension that simply lacks the signing bits.
fn classify_key_usage(value: &[u8]) -> KeyUsageVerdict {
    use der::Decode;
    use x509_cert::ext::pkix::KeyUsage as X509KeyUsage;
    match X509KeyUsage::from_der(value) {
        Ok(ku) if !ku.digital_signature() && !ku.non_repudiation() => KeyUsageVerdict::Forbidden,
        Ok(_) => KeyUsageVerdict::Allowed,
        Err(_) => KeyUsageVerdict::Malformed,
    }
}

/// Whether an intermediate certificate MAY act as a CA: a KeyUsage extension,
/// when present, must permit `keyCertSign` (RFC 5280 §4.2.1.3 / §6.1.4(n)).
///
/// `rustls-webpki` deliberately ignores the KeyUsage BIT STRING (it relies on
/// `BasicConstraints.cA` alone), so a `cA=true` intermediate whose KeyUsage
/// omits `keyCertSign` would otherwise be accepted as a certificate signer and
/// let a signing-capable leaf reach `Status 1`. A certificate `x509-cert` cannot
/// parse at all returns `true`: we cannot PROVE it lacks `keyCertSign`, and
/// dropping it could break a chain webpki validated (a non-conforming long
/// serial is the usual reason `x509-cert` rejects but webpki accepts). A
/// certificate that decodes with a KeyUsage extension lacking `keyCertSign` (or
/// whose KeyUsage value cannot be decoded) returns `false`.
fn intermediate_ku_allows_ca(der: &[u8]) -> bool {
    use der::Decode;
    use x509_cert::ext::pkix::KeyUsage as X509KeyUsage;

    // id-ce-keyUsage (RFC 5280 §4.2.1.3).
    const OID_KEY_USAGE: der::oid::ObjectIdentifier =
        der::oid::ObjectIdentifier::new_unwrap("2.5.29.15");

    let Ok(cert) = x509_cert::Certificate::from_der(der) else {
        return true;
    };
    let Some(extensions) = cert.tbs_certificate().extensions() else {
        return true;
    };
    for ext in extensions.iter() {
        if ext.extn_id != OID_KEY_USAGE {
            continue;
        }
        return match X509KeyUsage::from_der(ext.extn_value.as_bytes()) {
            Ok(ku) => ku.key_cert_sign(),
            // A KeyUsage value we cannot decode cannot be shown to permit
            // keyCertSign: treat it as forbidding (fail closed).
            Err(_) => false,
        };
    }
    true
}

/// Whether a path still validates when the intermediates whose KeyUsage forbids
/// `keyCertSign` are EXCLUDED. `true` means either every supplied intermediate
/// may act as a CA, or a valid path exists that does not rely on a forbidden
/// one; `false` means the only path webpki found needed a CA that is not valid
/// for signing certificates (Status 9, [MS-ASCMD] §2.2.3.177.18).
fn verified_without_forbidden_intermediates(
    end_entity: &EndEntityCert<'_>,
    trust_anchors: &[TrustAnchor<'_>],
    intermediates: &[CertificateDer<'_>],
    now: UnixTime,
) -> bool {
    let filtered: Vec<CertificateDer<'_>> = intermediates
        .iter()
        .filter(|c| intermediate_ku_allows_ca(c.as_ref()))
        .cloned()
        .collect();
    if filtered.len() == intermediates.len() {
        // Nothing was excluded; the original verify already succeeded.
        return true;
    }
    end_entity
        .verify_for_usage(
            webpki::ALL_VERIFICATION_ALGS,
            trust_anchors,
            &filtered,
            now,
            KeyUsage::required_if_present(EKU_EMAIL_PROTECTION),
            None,
            None,
        )
        .is_ok()
}

/// Validate every end-entity certificate in `parsed` against `anchors` at `now`.
///
/// `anchors` are DER-encoded trusted CA certificates (the operator-configured
/// bundle or the OS trust store). An empty anchor set means no chain can be
/// trusted, so every certificate is reported `Status 4` (untrusted source)
/// rather than a fabricated success.
pub fn validate(
    parsed: &ParsedValidateCert,
    anchors: &[CertificateDer<'static>],
    now: UnixTime,
) -> ValidateCertOutcome {
    if !parsed.had_certificates || parsed.certificates.is_empty() {
        return ValidateCertOutcome::protocol_error();
    }

    // Build the trust anchors once. A malformed anchor is skipped (logged) so
    // one bad entry in the system bundle cannot break every request.
    let trust_anchors: Vec<TrustAnchor<'_>> = anchors
        .iter()
        .filter_map(|a| match anchor_from_trusted_cert(a) {
            Ok(ta) => Some(ta),
            Err(e) => {
                tracing::warn!(error = ?e, "ValidateCert: skipping an unparseable trust anchor");
                None
            }
        })
        .collect();

    let mut cert_statuses = Vec::with_capacity(parsed.certificates.len());
    for cert in &parsed.certificates {
        let Some(der) = cert.as_deref() else {
            // The client's base64/DER for this `<Certificate>` could not be
            // decoded: "certificate format is incorrect" (§2.2.3.177.18 status 10).
            cert_statuses.push(STATUS_BAD_CERT_FORMAT);
            continue;
        };
        let leaf = CertificateDer::from(der);
        let Ok(end_entity) = EndEntityCert::try_from(&leaf) else {
            cert_statuses.push(STATUS_BAD_CERT_FORMAT);
            continue;
        };
        // Intermediates: the whole supplied chain, minus any copy of the leaf.
        let intermediates: Vec<CertificateDer<'_>> = parsed
            .chain
            .iter()
            .filter(|c| c.as_slice() != der)
            .map(|c| CertificateDer::from(c.as_slice()))
            .collect();

        let result = end_entity.verify_for_usage(
            webpki::ALL_VERIFICATION_ALGS,
            &trust_anchors,
            &intermediates,
            now,
            KeyUsage::required_if_present(EKU_EMAIL_PROTECTION),
            // No CRL/OCSP source (see the module docs): revocation is checked
            // only to the extent the caller asked for it below.
            None,
            None,
        );
        let status = match result {
            Ok(_) => {
                // RFC 5280 §6.1.4(n): every CA on the path with a KeyUsage
                // extension must permit keyCertSign. webpki ignores KeyUsage, so
                // re-check that a valid path exists that does not rely on an
                // intermediate whose KeyUsage forbids it. A valid alternate path
                // keeps the success; otherwise the only path needed a CA that is
                // not valid for signing certificates (Status 9).
                if !verified_without_forbidden_intermediates(
                    &end_entity,
                    &trust_anchors,
                    &intermediates,
                    now,
                ) {
                    STATUS_CERT_INVALID_PURPOSE
                } else {
                    match key_usage_verdict(der) {
                        KeyUsageVerdict::Forbidden => STATUS_NOT_FOR_SIGNING,
                        KeyUsageVerdict::Malformed => STATUS_BAD_CERT_FORMAT,
                        KeyUsageVerdict::Allowed => {
                            if parsed.check_crl {
                                // CheckCRL=1: MUST NOT ignore an unverifiable
                                // revocation status, and we have no revocation
                                // source.
                                STATUS_REVOCATION_UNKNOWN
                            } else {
                                STATUS_SUCCESS
                            }
                        }
                    }
                }
            }
            Err(e) => map_webpki_error(&e),
        };
        cert_statuses.push(status);
    }

    let global_status = if cert_statuses.iter().all(|s| *s == STATUS_SUCCESS) {
        STATUS_SUCCESS
    } else {
        STATUS_UNKNOWN_SERVER_ERROR
    };
    ValidateCertOutcome {
        global_status,
        cert_statuses,
    }
}

/// Render the `ValidateCert` response ([MS-ASCMD] §6.48) as XML.
pub fn render_response(outcome: &ValidateCertOutcome) -> String {
    let mut certs = String::new();
    for status in &outcome.cert_statuses {
        let _ = std::fmt::Write::write_fmt(
            &mut certs,
            format_args!("<Certificate><Status>{status}</Status></Certificate>"),
        );
    }
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?><ValidateCert xmlns="ValidateCert:"><Status>{}</Status>{}</ValidateCert>"#,
        outcome.global_status, certs
    )
}

/// Render the protocol-error response (global `Status 2`) for a request that is
/// structurally invalid ([MS-ASCMD] §2.2.3.177.18).
pub fn render_protocol_error() -> String {
    render_response(&ValidateCertOutcome::protocol_error())
}

/// Read at most `max` bytes from `path`, refusing a larger file instead of
/// allocating for its whole (possibly attacker-influenced) size.
fn read_bounded(path: &str, max: usize) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let file = std::fs::File::open(path)?;
    let mut buf = Vec::new();
    file.take(max as u64 + 1).read_to_end(&mut buf)?;
    if buf.len() > max {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "file exceeds the configured size limit",
        ));
    }
    Ok(buf)
}

/// Trust anchors loaded for ValidateCert, plus whether the load was PARTIAL.
///
/// `partial` is true when the OS store returned some roots but at least one file
/// failed to load. The set is usable now, but the cache reloads it after a
/// bounded deadline so a recovered store can supply the missing root without a
/// process restart (and a permanently unparsable file does not make every load
/// fail).
pub struct LoadedAnchors {
    pub anchors: Vec<CertificateDer<'static>>,
    pub partial: bool,
}

/// Load trusted CA certificates from `bundle_path` when set, otherwise from the
/// operating system's trust store.
///
/// A non-empty `bundle_path` is an EXPLICIT trust policy: when it cannot be read
/// (missing, unreadable, oversized) the load FAILS (`Err`) instead of silently
/// falling back to the OS store, whose roots the operator did not authorize.
/// The caller answers a server error (ValidateCert global `Status 17`) rather
/// than validating against an unintended trust set. A bundle that reads but
/// contains no certificate yields `Ok(empty)` (fail-closed: every chain is
/// reported untrusted), matching a deliberate "trust nothing" configuration.
pub fn load_trust_anchors(bundle_path: &str) -> std::io::Result<LoadedAnchors> {
    // Only a GENUINELY empty value selects the OS store. A whitespace-only
    // path is a (mis)configured bundle that must be attempted (and fail to open
    // → typed Err → Status 17) rather than silently evaluated against OS roots
    // the operator did not select.
    if !bundle_path.is_empty() {
        let bytes = read_bounded(bundle_path, MAX_CA_BUNDLE_BYTES)?;
        let anchors = parse_pem_certificates(&bytes)?;
        if anchors.is_empty() {
            tracing::warn!(
                path = %bundle_path,
                "GATEWAY_SMIME_CA_BUNDLE contained no X.509 certificates; \
                 ValidateCert will report every chain as untrusted"
            );
        }
        // A bundle is one file: it is either fully parsed or a load error, never
        // "partial".
        return Ok(LoadedAnchors {
            anchors,
            partial: false,
        });
    }
    let result = rustls_native_certs::load_native_certs();
    let errors = result.errors.len();
    let anchors = resolve_native_anchors(result.certs, errors)?;
    let partial = !anchors.is_empty() && errors > 0;
    Ok(LoadedAnchors { anchors, partial })
}

/// Classify the outcome of `rustls_native_certs::load_native_certs`.
///
/// A non-empty result (even with some per-file errors) is used as-is. An empty
/// result with NO errors is a genuine "trust nothing" store (`Ok(empty)`). An
/// empty result WITH errors is a transient load failure and is a typed `Err`, so
/// the cache retries after its backoff instead of permanently caching an empty
/// anchor set.
fn resolve_native_anchors(
    certs: Vec<CertificateDer<'static>>,
    errors: usize,
) -> std::io::Result<Vec<CertificateDer<'static>>> {
    if certs.is_empty() {
        if errors > 0 {
            return Err(std::io::Error::other(format!(
                "failed to load the OS trust store ({errors} error(s), 0 certificates)"
            )));
        }
        tracing::warn!(
            "No system trust anchors could be loaded; ValidateCert will report \
             every chain as untrusted"
        );
    }
    Ok(certs)
}

/// Extract every `-----BEGIN CERTIFICATE-----` block from a PEM bundle.
///
/// A configured bundle is an EXPLICIT trust policy, so a malformed block is a
/// typed load error, never a silently-dropped entry: dropping one bad block
/// would publish the remaining roots as a COMPLETE set (`partial=false`) and
/// permanently hide the missing anchor. A file with NO certificate block at all
/// is an intentional "trust nothing" bundle (`Ok(empty)`); an empty PEM block,
/// unterminated block, invalid base64, oversized or empty DER, or non-UTF-8
/// content is `Err`.
fn parse_pem_certificates(bytes: &[u8]) -> std::io::Result<Vec<CertificateDer<'static>>> {
    use base64::Engine;
    let text = std::str::from_utf8(bytes).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "the CA bundle is not valid UTF-8 (PEM expected)",
        )
    })?;
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(begin) = rest.find("-----BEGIN CERTIFICATE-----") {
        let after = &rest[begin + "-----BEGIN CERTIFICATE-----".len()..];
        let end = after.find("-----END CERTIFICATE-----").ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "the CA bundle has an unterminated PEM certificate block",
            )
        })?;
        let body: String = after[..end]
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        if body.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "the CA bundle has an empty PEM certificate block",
            ));
        }
        let der = base64::engine::general_purpose::STANDARD
            .decode(body.as_bytes())
            .map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "the CA bundle has a PEM block with invalid base64",
                )
            })?;
        if der.is_empty() || der.len() > MAX_CERT_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "the CA bundle has a PEM block whose DER is empty or oversized",
            ));
        }
        out.push(CertificateDer::from(der));
        rest = &after[end + "-----END CERTIFICATE-----".len()..];
    }
    Ok(out)
}

/// Build a [`UnixTime`] for "now" without a panic path.
///
/// `UnixTime::now()` unwraps the system-clock-to-epoch conversion; a clock
/// before 1970 (or a platform anomaly) would abort the request. Treat an
/// unrepresentable clock as the epoch instead, so validation still runs and
/// fails on the certificate's own validity rather than crashing the server.
pub fn now_unix_time() -> UnixTime {
    let since_epoch = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    UnixTime::since_unix_epoch(since_epoch)
}

#[cfg(test)]
mod tests;
