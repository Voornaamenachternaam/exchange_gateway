// src/mapi/transport.rs
//
// MS-OXCMAPIHTTP §2.2 — the HTTP transport layer for MAPI over HTTP.
//
// This module models the wire: the X-RequestType / X-RequestId /
// X-ResponseCode / X-ClientInfo / X-ClientApplication headers, the
// application/mapi-http Content-Type, the response-body framing
// ("META-TAGS\r\n<ADDITIONAL HEADERS>\r\n<RESPONSE BODY>"), and the
// response-code table (§2.2.3.3.3).
//
// Every header value parsed from an untrusted request is length-bounded and
// validated against a strict allowlist; rejected requests map to a typed
// `ResponseCode` rather than an open-ended string echo, so a malformed
// request can never drive the server into an unbounded or unexpected code
// path. Integer conversions on header-supplied values use `try_from`
// (no `as` casts on untrusted data).

#![deny(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation
)]

use std::collections::HashMap;

use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};

/// Maximum number of bytes we accept in a single MAPI/HTTP request body.
///
/// MAPI/HTTP `Execute` requests can carry large FXICS streams, but they are
/// paginated by the client. Cloudflare rejects request bodies above 100 MB,
/// so the gateway's ceiling stays below that at 90 MiB (AUDIT.md §18);
/// exceeding it is treated as code 9 (Too Large) per MS-OXCMAPIHTTP
/// §2.2.3.3.3. Deployments override the effective value with
/// `GATEWAY_MAPI_MAX_BODY_BYTES`.
pub const MAX_MAPI_BODY_BYTES: usize = 90 * 1024 * 1024;

/// The MIME media type identifying a MAPI/HTTP request/response body.
pub const MAPI_HTTP_CONTENT_TYPE: &str = "application/mapi-http";

/// CRLF line terminator used in the MAPI/HTTP response framing.
const CRLF: &str = "\r\n";

/// The transport-level response codes per MS-OXCMAPIHTTP §2.2.3.3.3.
///
/// `Success` (0) requires the client to parse the body; any non-zero code
/// means the body contains diagnostic text only and must not be parsed as
/// a protocol payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ResponseCode {
    Success = 0,
    UnknownFailure = 1,
    InvalidVerb = 2,
    InvalidPath = 3,
    InvalidHeader = 4,
    InvalidRequestType = 5,
    InvalidContextCookie = 6,
    MissingHeader = 7,
    AnonymousNotAllowed = 8,
    TooLarge = 9,
    ContextNotFound = 10,
    NoPrivilege = 11,
    InvalidRequestBody = 12,
    MissingCookie = 13,
    Reserved = 14,
    InvalidSequence = 15,
    EndpointDisabled = 16,
    InvalidResponse = 17,
    EndpointShuttingDown = 18,
}

impl ResponseCode {
    /// Whether a non-zero code's body should be delivered as diagnostic text
    /// rather than a parsed payload.
    pub const fn is_success(self) -> bool {
        matches!(self, Self::Success)
    }

    /// Canonical diagnostic string for a non-success response.
    /// Kept generic to avoid leaking internal failure detail to the client.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::UnknownFailure => "unknown failure",
            Self::InvalidVerb => "invalid verb",
            Self::InvalidPath => "invalid path",
            Self::InvalidHeader => "invalid header",
            Self::InvalidRequestType => "invalid request type",
            Self::InvalidContextCookie => "invalid context cookie",
            Self::MissingHeader => "missing header",
            Self::AnonymousNotAllowed => "anonymous not allowed",
            Self::TooLarge => "too large",
            Self::ContextNotFound => "context not found",
            Self::NoPrivilege => "no privilege",
            Self::InvalidRequestBody => "invalid request body",
            Self::MissingCookie => "missing cookie",
            Self::Reserved => "reserved",
            Self::InvalidSequence => "invalid sequence",
            Self::EndpointDisabled => "endpoint disabled",
            Self::InvalidResponse => "invalid response",
            Self::EndpointShuttingDown => "endpoint shutting down",
        }
    }

    pub const fn as_u8(self) -> u8 {
        self as u8
    }
}

/// The X-RequestType values for the mailbox server endpoint
/// (MS-OXCMAPIHTTP §2.2.3.3.1). The address-book endpoint RPCs (Bind/Unbind/
/// QueryRows/ResolveNames/…) are out of Phase 0 scope and rejected with
/// `ResponseCode::InvalidRequestType` so the client sees a deterministic
/// transport error rather than a missing-handler 404.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MapiRequestType {
    Connect,
    Execute,
    Disconnect,
    NotificationWait,
    Ping,
}

impl MapiRequestType {
    /// Parse a raw X-RequestType header value, case-sensitively as the spec
    /// requires (the table enumerates exact identifiers).
    pub fn parse(raw: &str) -> Option<Self> {
        Some(match raw.trim() {
            "Connect" => Self::Connect,
            "Execute" => Self::Execute,
            "Disconnect" => Self::Disconnect,
            "NotificationWait" => Self::NotificationWait,
            "PING" => Self::Ping,
            _ => return None,
        })
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Connect => "Connect",
            Self::Execute => "Execute",
            Self::Disconnect => "Disconnect",
            Self::NotificationWait => "NotificationWait",
            Self::Ping => "PING",
        }
    }
}

/// High-level classification of the RPC, used by the handler to dispatch.
/// `Connect`/`Disconnect` control session lifecycle; `Execute` carries ROPs;
/// `NotificationWait` is a long-poll (Phase 1); `Ping` is a heartbeat probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RpcKind {
    Mailbox(MapiRequestType),
    /// An address-book endpoint RPC (`Bind`, `QueryRows`, `ResolveNames`, …)
    /// targeting `/mapi/nspi` per MS-OXCMAPIHTTP §2.2.5. The discriminant
    /// carries the recognised RPC so the NSPI dispatcher (`mapi::nspi`) can
    /// route to the matching server-side handler (MS-OXNSPI §3.1.4.1.*).
    AddressBook(AddressBookRpc),
}

/// The address-book RPC set served by the `/mapi/nspi` endpoint
/// (MS-OXNSPI §3.1.4.1.* — each method has a distinct `[MS-OXNSPI]` opnum,
/// but over MAPI/HTTP the dispatcher routes by the textual `X-RequestType`
/// value, NOT by opnum, so the numeric opnums are intentionally omitted to
/// avoid encoding a stale dispatch mapping). Recognised by
/// `AddressBookRpc::parse` against the exact `X-RequestType` header value; a
/// verb that is neither a mailbox nor a recognised address-book RPC yields the
/// `InvalidHeader` transport code (§2.2.3.3.1), while a recognised address-book
/// verb arriving on the wrong endpoint is rejected downstream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddressBookRpc {
    /// Establish a Session Context (MS-OXNSPI §3.1.4.1.1).
    Bind,
    /// Conclude a Session Context (MS-OXNSPI §3.1.4.1.2).
    Unbind,
    /// Update the logical position in a table (MS-OXNSPI §3.1.4.1.3).
    UpdateStat,
    /// Return a set of rows from a table (MS-OXNSPI §3.1.4.1.8).
    QueryRows,
    /// Restrict a table and return an Explicit Table (MS-OXNSPI §3.1.4.1.4).
    GetMatches,
    /// Seek forward in a table (MS-OXNSPI §3.1.4.1.13).
    SeekEntries,
    /// Return the columns a table exposes (MS-OXNSPI §3.1.4.1.12).
    QueryColumns,
    /// Return the special tables (hierarchy / GAL) (MS-OXNSPI §3.1.4.1.10).
    GetSpecialTable,
    /// Return the list of property tags for a template (MS-OXNSPI §3.1.4.1.6).
    GetTemplateInfo,
    /// Modify link attributes (admin-only; unused by Outlook).
    ModLinkAtt,
    /// Modify properties on an Address Book object (admin-only).
    ModProps,
    /// Convert DNs to Minimal Entry IDs (MS-OXNSPI §3.1.4.1.7).
    DnToMinId,
    /// Return the property tags an object exposes (MS-OXNSPI §3.1.4.1.9).
    GetPropList,
    /// Return the properties for a set of Minimal Entry IDs
    /// (MS-OXNSPI §3.1.4.1.5).
    GetProps,
    /// Compare two Minimal Entry IDs (MS-OXNSPI §3.1.4.1.14).
    CompareMIds,
    /// Ambiguous-name resolution of a set of names (MS-OXNSPI §3.1.4.1.15).
    ResolveNames,
    /// Resolve the physical mailbox URL for an Address Book object — carried
    /// over RPC-over-HTTP only; over MAPI/HTTP the client uses Autodiscover.
    /// Recognised for graceful transport acceptance.
    GetMailboxUrl,
    /// Resolve the physical address-book URL — same caveat as GetMailboxUrl.
    GetAddressBookUrl,
    /// Re-sort the Explicit Table (MS-OXNSPI §3.1.4.1.16). Recognised for
    /// transport acceptance; the gateway serves a single in-memory table so
    /// this is a deterministic no-op success.
    ResortRestriction,
}

impl AddressBookRpc {
    /// Parse a raw `X-RequestType` value into the matching address-book RPC.
    /// The match is case-sensitive and exact, mirroring the spec table; an
    /// unknown verb returns `None` (the transport then maps it to
    /// `InvalidHeader`). Legacy spellings (`DNToMId`, `CompareMIDs`) collapse
    /// to the canonical RPC so pre-2013 client transports still dispatch.
    pub fn parse(raw: &str) -> Option<Self> {
        Some(match raw.trim() {
            "Bind" => Self::Bind,
            "Unbind" => Self::Unbind,
            "CompareMIds" | "CompareMIDs" => Self::CompareMIds,
            // Per MS-OXCMAPIHTTP §2.2.3.3.1 the request type is spelled
            // "DNToMId" (capital N). Older "DnToMId" is recognised for
            // compatibility with pre-2013 clients.
            "DNToMId" | "DnToMId" => Self::DnToMinId,
            "GetMatches" => Self::GetMatches,
            "GetPropList" => Self::GetPropList,
            "GetProps" => Self::GetProps,
            "GetSpecialTable" => Self::GetSpecialTable,
            "GetTemplateInfo" => Self::GetTemplateInfo,
            "ModLinkAtt" => Self::ModLinkAtt,
            "ModProps" => Self::ModProps,
            "QueryColumns" => Self::QueryColumns,
            "QueryRows" => Self::QueryRows,
            "ResolveNames" => Self::ResolveNames,
            "ResortRestriction" => Self::ResortRestriction,
            "SeekEntries" => Self::SeekEntries,
            "UpdateStat" => Self::UpdateStat,
            "GetMailboxUrl" => Self::GetMailboxUrl,
            "GetAddressBookUrl" => Self::GetAddressBookUrl,
            _ => return None,
        })
    }

    /// The canonical (spec) request-type spelling this RPC maps to — the string
    /// the server echoes back in the success response's request-type field. This
    /// is the CANONICAL spelling, NOT necessarily the literal the client sent:
    /// legacy spellings (`DnToMId`, `CompareMIDs`) are normalised to the
    /// canonical verb (`DNToMId`, `CompareMIds`) here. Callers that must echo
    /// the client's verbatim spelling should carry the original `X-RequestType`
    /// string alongside the parsed enum.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bind => "Bind",
            Self::Unbind => "Unbind",
            Self::CompareMIds => "CompareMIds",
            Self::DnToMinId => "DNToMId",
            Self::GetMatches => "GetMatches",
            Self::GetPropList => "GetPropList",
            Self::GetProps => "GetProps",
            Self::GetSpecialTable => "GetSpecialTable",
            Self::GetTemplateInfo => "GetTemplateInfo",
            Self::ModLinkAtt => "ModLinkAtt",
            Self::ModProps => "ModProps",
            Self::QueryColumns => "QueryColumns",
            Self::QueryRows => "QueryRows",
            Self::ResolveNames => "ResolveNames",
            Self::ResortRestriction => "ResortRestriction",
            Self::SeekEntries => "SeekEntries",
            Self::UpdateStat => "UpdateStat",
            Self::GetMailboxUrl => "GetMailboxUrl",
            Self::GetAddressBookUrl => "GetAddressBookUrl",
        }
    }
}

/// The fully-parsed MAPI/HTTP request after header validation.
#[derive(Debug, Clone)]
pub struct MapiRequest {
    /// Kind + subtype derived from `X-RequestType`.
    pub kind: RpcKind,
    /// Echoed verbatim: `{GUID}:counter` (§2.2.3.3.2).
    pub request_id: String,
    /// Optional client-provided application/version string (§2.2.3.3.6).
    pub client_application: Option<String>,
    /// Optional client-supplied GUID:counter (§2.2.3.3.4).
    pub client_info: Option<String>,
    /// Cookies parsed from the `Cookie:` header (§2.2.3.2.4), name=value.
    /// MS-OXCMAPIHTTP §4.1 shows the session-context cookie is named
    /// `MapiContext=<opaque>`. Execute/Disconnect carry this; Connect does
    /// not.
    pub cookies: Vec<(String, String)>,
    /// Basic-auth password, if the request carried an `Authorization: Basic`
    /// header; plumbed to `logon.rs`. Set by the router before dispatch.
    pub password: Option<String>,
    /// Basic-auth username, if the request carried an `Authorization: Basic`
    /// header; plumbed to the NSPI address-book handler so it can authenticate
    /// the GAL/ResolveNames access and synthesise the caller's own mailbox
    /// entry in a directory-less stub. Set by the router before dispatch.
    pub username: Option<String>,
    /// Raw request body bytes (already length-bounded by the router). Held as
    /// `bytes::Bytes` — the type axum hands the handler — so the transport
    /// layer borrows the buffer instead of copying it (AUDIT.MD §31).
    pub body: bytes::Bytes,
}

/// Header-parse failure reasons, mapped 1:1 to a transport `ResponseCode`.
#[derive(Debug, thiserror::Error)]
pub enum HeaderError {
    #[error("missing required header: {0}")]
    Missing(&'static str),
    #[error("malformed header: {0}")]
    Malformed(&'static str),
    #[error("endpoint disabled")]
    Disabled,
    #[error("request too large")]
    TooLarge,
}

impl HeaderError {
    pub const fn to_response_code(&self) -> ResponseCode {
        match self {
            Self::Missing(_) => ResponseCode::MissingHeader,
            Self::Malformed(_) => ResponseCode::InvalidHeader,
            Self::Disabled => ResponseCode::EndpointDisabled,
            Self::TooLarge => ResponseCode::TooLarge,
        }
    }
}

fn header_value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

/// Parse the transport headers from a raw HTTP request into a typed
/// `MapiRequest`. All string fields are length-bounded to a sane upper bound
/// to prevent pathological header values from driving unbounded allocations.
///
/// `endpoint_disabled` short-circuits to `HeaderError::Disabled` so a
/// deployment that has not opted into MAPI/HTTP (`GATEWAY_MAPI_ENABLED=false`)
/// returns code 16 deterministically.
pub fn parse_request(
    headers: &HeaderMap,
    body: impl Into<bytes::Bytes>,
    endpoint_enabled: bool,
) -> Result<MapiRequest, HeaderError> {
    parse_request_with_limit(headers, body, endpoint_enabled, MAX_MAPI_BODY_BYTES)
}

/// [`parse_request`] with the deployment's effective body ceiling
/// (`GATEWAY_MAPI_MAX_BODY_BYTES`, validated ≤ 90 MiB at startup).
pub fn parse_request_with_limit(
    headers: &HeaderMap,
    body: impl Into<bytes::Bytes>,
    endpoint_enabled: bool,
    max_body_bytes: usize,
) -> Result<MapiRequest, HeaderError> {
    let body = body.into();
    if !endpoint_enabled {
        return Err(HeaderError::Disabled);
    }
    if body.len() > max_body_bytes {
        return Err(HeaderError::TooLarge);
    }

    // Content-Type MUST be exactly application/mapi-http (§2.2.3.2.2).
    let ct = header_value(headers, "content-type")
        .ok_or(HeaderError::Missing("Content-Type"))?
        .split(';')
        .next()
        .ok_or(HeaderError::Malformed("Content-Type"))?
        .trim();
    if !ct.eq_ignore_ascii_case(MAPI_HTTP_CONTENT_TYPE) {
        return Err(HeaderError::Malformed("Content-Type"));
    }

    let rt_raw =
        header_value(headers, "x-requesttype").ok_or(HeaderError::Missing("X-RequestType"))?;
    if rt_raw.len() > 64 {
        return Err(HeaderError::Malformed("X-RequestType"));
    }
    let kind = match MapiRequestType::parse(rt_raw) {
        Some(t) => RpcKind::Mailbox(t),
        None => {
            // Address-book endpoint RPCs (§2.2.5.*) are a closed set: try to
            // parse the verb as one, producing `RpcKind::AddressBook` so the
            // NSPI dispatcher (`mapi::nspi`) serves the GAL over the
            // operator-configured directory. A verb that is neither a
            // mailbox nor a recognised address-book RPC falls back to the
            // `InvalidHeader` transport code (code 4) per §2.2.3.3.1.
            match AddressBookRpc::parse(rt_raw) {
                Some(rpc) => RpcKind::AddressBook(rpc),
                None => return Err(HeaderError::Malformed("X-RequestType")),
            }
        }
    };

    let request_id = header_value(headers, "x-requestid")
        .ok_or(HeaderError::Missing("X-RequestId"))?
        .to_string();
    // §2.2.3.3.2: "{GUID}:counter". Bound the length to resist abuse.
    if request_id.len() > 128 || !valid_request_id(&request_id) {
        return Err(HeaderError::Malformed("X-RequestId"));
    }

    let client_application = header_value(headers, "x-clientapplication")
        .filter(|v| !v.is_empty() && v.len() <= 512)
        .map(str::to_string);
    let client_info = header_value(headers, "x-clientinfo")
        .filter(|v| !v.is_empty() && v.len() <= 128)
        .map(str::to_string);
    let cookies = parse_cookie_header(header_value(headers, "cookie"));

    Ok(MapiRequest {
        kind,
        request_id,
        client_application,
        client_info,
        cookies,
        password: None,
        username: None,
        body,
    })
}

/// Parse an HTTP `Cookie:` header value (§2.2.3.2.4) into name/value pairs.
/// Each pair is delimited by `;`, the name and value by `=`. Whitespace and
/// sk are trimmed. Names/values are bounded to resist abuse.
fn parse_cookie_header(raw: Option<&str>) -> Vec<(String, String)> {
    let Some(raw) = raw else { return Vec::new() };
    if raw.len() > 8192 {
        return Vec::new();
    }
    raw.split(';')
        .filter_map(|p| {
            let p = p.trim();
            if p.is_empty() {
                return None;
            }
            let (k, v) = p.split_once('=')?;
            let k = k.trim();
            let v = v.trim();
            if k.is_empty() || k.len() > 256 || v.len() > 1024 {
                return None;
            }
            Some((k.to_string(), v.to_string()))
        })
        .collect()
}

/// Look up the named cookie in a parsed cookie list.
pub fn cookie_value<'a>(cookies: &'a [(String, String)], name: &str) -> Option<&'a str> {
    cookies
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
}

/// Validate the `{GUID}:counter` shape of X-RequestId. We do not require the
/// GUID to be a real v4 UUID — Outlook's own format uses a brace-delimited
/// GUID — but we do require the colon-separated counter to be a non-empty
/// ASCII digit run, matching the spec example.
fn valid_request_id(s: &str) -> bool {
    let Some((guid, counter)) = s.rsplit_once(':') else {
        return false;
    };
    if guid.is_empty() || counter.is_empty() {
        return false;
    }
    counter.bytes().all(|b| b.is_ascii_digit())
}

/// The constructed MAPI/HTTP response.
#[derive(Debug)]
pub struct MapiResponse {
    /// The HTTP status (always 200 for a parsed request; only transport
    /// failures before parsing produce non-200).
    pub status: StatusCode,
    /// The transport X-ResponseCode.
    pub code: ResponseCode,
    /// The X-RequestId echoed back.
    pub request_id: String,
    /// Optional server application name (X-ServerApplication header).
    pub server_application: Option<String>,
    /// The response body bytes. On success this is the framed payload; on
    /// failure this is a short diagnostic string.
    pub body: Vec<u8>,
    /// The X-RequestType echoed back, when known.
    pub request_type: Option<&'static str>,
    /// Optional session-context cookie to emit as `Set-Cookie: MapiContext=…`
    /// on the Connect response (MS-OXCMAPIHTTP §3.2.5.1, §4.1). Successive
    /// Execute/Disconnect requests MUST echo it back as a `Cookie:` header.
    pub session_cookie: Option<String>,
}

impl MapiResponse {
    /// Build a successful response carrying `body` as the framed payload.
    pub fn success(
        request_id: String,
        request_type: &'static str,
        server_application: Option<String>,
        body: Vec<u8>,
    ) -> Self {
        Self {
            status: StatusCode::OK,
            code: ResponseCode::Success,
            request_id,
            server_application,
            body,
            request_type: Some(request_type),
            session_cookie: None,
        }
    }

    /// Build an error response carrying only a diagnostic label.
    pub fn error(code: ResponseCode, request_id: String) -> Self {
        Self {
            status: StatusCode::OK,
            code,
            request_id,
            server_application: None,
            body: Vec::new(),
            request_type: None,
            session_cookie: None,
        }
    }

    /// Attach the session-context cookie to this response so `render`
    /// emits a `Set-Cookie: MapiContext=<opaque>` header (§3.2.5.1).
    pub fn with_session_cookie(mut self, cookie: String) -> Self {
        self.session_cookie = Some(cookie);
        self
    }

    /// Render the response into the four HTTP components (status code, header
    /// map, content-type value, body bytes) the axum handler needs.
    ///
    /// The body framing for a non-chunked response (§2.2.2.2) is:
    ///   <META-TAGS>\r\n
    ///   <ADDITIONAL HEADERS>\r\n
    ///   <RESPONSE BODY>
    /// Phase 0 emits no meta-tags and no additional headers (the protocols
    /// permit both lists to be empty); on a non-success code the body is the
    /// diagnostic label and the body bytes field is ignored.
    pub fn render(self) -> (StatusCode, HeaderMap, &'static str, Vec<u8>) {
        let Self {
            status,
            code,
            request_id,
            server_application,
            body,
            request_type,
            session_cookie,
        } = self;

        let mut headers = HeaderMap::new();
        headers.insert(
            HeaderName::from_static("x-responsecode"),
            HeaderValue::from_str(code.as_u8().to_string().as_str())
                .unwrap_or_else(|_| HeaderValue::from_static("1")),
        );
        headers.insert(
            HeaderName::from_static("x-requestid"),
            HeaderValue::from_str(&request_id).unwrap_or_else(|_| HeaderValue::from_static("")),
        );
        if let Some(rt) = request_type
            && let Ok(v) = HeaderValue::from_str(rt)
        {
            headers.insert(HeaderName::from_static("x-requesttype"), v);
        }
        if let Some(app) = server_application
            && let Ok(v) = HeaderValue::from_str(&app)
        {
            headers.insert(HeaderName::from_static("x-serverapplication"), v);
        }
        if let Some(cookie) = session_cookie
            && let Ok(v) = HeaderValue::from_str(&cookie)
        {
            headers.insert(header::SET_COOKIE, v);
        }

        let framed_body = if code.is_success() {
            // <META-TAGS>\r\n<ADDITIONAL HEADERS>\r\n<RESPONSE BODY>
            // Both lists empty in Phase 0; emit the two empty lines then the payload.
            let mut out = Vec::with_capacity(body.len().saturating_add(4));
            out.extend_from_slice(CRLF.as_bytes());
            out.extend_from_slice(CRLF.as_bytes());
            out.extend_from_slice(&body);
            out
        } else {
            // Diagnostic only: a single labelled line; no parsed payload.
            let label = code.label();
            let mut out = Vec::with_capacity(label.len().saturating_add(2));
            out.extend_from_slice(CRLF.as_bytes());
            out.extend_from_slice(CRLF.as_bytes());
            out.extend_from_slice(label.as_bytes());
            out
        };

        (status, headers, MAPI_HTTP_CONTENT_TYPE, framed_body)
    }
}

/// Convenience: a map of response-code → canonical label, for tests.
pub fn response_code_table() -> HashMap<u8, &'static str> {
    let mut m = HashMap::new();
    for code in [
        ResponseCode::Success,
        ResponseCode::UnknownFailure,
        ResponseCode::InvalidVerb,
        ResponseCode::InvalidPath,
        ResponseCode::InvalidHeader,
        ResponseCode::InvalidRequestType,
        ResponseCode::InvalidContextCookie,
        ResponseCode::MissingHeader,
        ResponseCode::AnonymousNotAllowed,
        ResponseCode::TooLarge,
        ResponseCode::ContextNotFound,
        ResponseCode::NoPrivilege,
        ResponseCode::InvalidRequestBody,
        ResponseCode::MissingCookie,
        ResponseCode::Reserved,
        ResponseCode::InvalidSequence,
        ResponseCode::EndpointDisabled,
        ResponseCode::InvalidResponse,
        ResponseCode::EndpointShuttingDown,
    ] {
        m.insert(code.as_u8(), code.label());
    }
    m
}

#[cfg(test)]
#[allow(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation
)]
mod tests;
