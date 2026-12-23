use axum::{
    body::Body,
    extract::State,
    http::{Request, StatusCode},
    middleware::Next,
    response::Response,
};
use percent_encoding::percent_decode_str;
use std::sync::Arc;
use tracing::warn;

use crate::models::AppState;

const MAX_SYNC_KEY_LEN: usize = 512;
const MAX_COLLECTION_ID_LEN: usize = 64;
const MAX_ITEM_ID_LEN: usize = 256;

/// Middleware that validates incoming requests for basic security constraints.
pub async fn validate_request(
    State(state): State<Arc<AppState>>,
    req: Request<Body>,
    next: Next,
) -> Result<Response, StatusCode> {
    let path = req.uri().path();
    let method = req.method();
    let cfg = &state.cfg;

    if let Some(len) = req.headers().get("content-length")
        && let Ok(size_str) = len.to_str()
        && let Ok(size) = size_str.parse::<usize>()
        && size > cfg.max_body_bytes
    {
        warn!(
            target: "validation",
            method = %method,
            path = %path,
            size = size,
            limit = cfg.max_body_bytes,
            "Request body exceeds maximum allowed size"
        );
        return Err(StatusCode::PAYLOAD_TOO_LARGE);
    }

    // Path traversal check: decode percent-encoded sequences and check for
    // `/../` or a leading `../`. A path with no `%` cannot decode to anything
    // else, so it skips the decode entirely (the overwhelmingly common case).
    if path.contains('%')
        && let Ok(decoded_bytes) = percent_decode_str(path).decode_utf8()
    {
        let decoded = decoded_bytes.as_ref();
        if decoded.contains("/../") || decoded.starts_with("../") {
            warn!(
                target: "validation",
                path = %path,
                "Path contains traversal sequence"
            );
            return Err(StatusCode::BAD_REQUEST);
        }
    }

    Ok(next.run(req).await)
}

/// Middleware that refuses a response body past the configured ceiling.
///
/// ROADMAP item 18: the gateway renders responses from backend data (a MIME
/// source, an OAB, an EWS item set), and one oversized render must not be
/// streamed out to the client. This is a CEILING, not a truncation: a truncated
/// WBXML/SOAP/ROP body would be a corrupt protocol message, so an over-limit
/// response becomes a plain 500 the client retries.
///
/// Scope, stated explicitly:
/// - It runs INSIDE `CompressionLayer`, so it sees the uncompressed body and
///   its original `Content-Length` (the compressed length is not the payload
///   the client decodes).
/// - It only bounds a response whose length is KNOWN. The length comes from a
///   declared `Content-Length` header OR from the body's exact size hint: hyper
///   adds `Content-Length` while writing the response, so a plain `String` body
///   carries NO such header at middleware level and inspecting the header alone
///   would let every in-memory body through. A streaming response with no
///   declared length and no exact size passes through untouched — bounding that
///   needs a counting body wrapper at the render site, which the individual
///   renderers already do (ExportItems, OAB, blob downloads).
/// - It cannot un-allocate a body the handler already built; the per-surface
///   pre-render guards do that. This is the last net.
pub async fn guard_response_size(
    State(state): State<Arc<AppState>>,
    req: Request<Body>,
    next: Next,
) -> Result<Response, StatusCode> {
    let path = req.uri().path().to_string();
    let limit = state.cfg.max_response_bytes();
    let response = next.run(req).await;

    let declared = response
        .headers()
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<usize>().ok())
        .or_else(|| {
            axum::body::HttpBody::size_hint(response.body())
                .exact()
                .and_then(|n| usize::try_from(n).ok())
        });
    match declared {
        Some(len) if len > limit => {
            warn!(
                target: "validation",
                path = %path,
                size = len,
                limit = limit,
                "Response body exceeds the configured ceiling; refusing to stream it"
            );
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
        _ => Ok(response),
    }
}

pub fn validate_sync_key(sync_key: &str) -> bool {
    !sync_key.is_empty() && sync_key.len() <= MAX_SYNC_KEY_LEN
}

pub fn validate_collection_id(collection_id: &str) -> bool {
    !collection_id.is_empty()
        && collection_id.len() <= MAX_COLLECTION_ID_LEN
        && collection_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == ' ')
}

pub fn validate_item_id(item_id: &str) -> bool {
    !item_id.is_empty()
        && item_id.len() <= MAX_ITEM_ID_LEN
        && !item_id.contains('/')
        && !item_id.contains('\\')
        && !item_id.contains('\0')
        && item_id
            .chars()
            .all(|c| c.is_ascii_graphic() && !c.is_ascii_control())
}

pub fn validate_attachment_size(size: usize, max_size: usize) -> bool {
    size <= max_size
}

pub fn validate_attachment_id(att_id: &str) -> bool {
    validate_item_id(att_id)
}

#[cfg(test)]
mod tests;
