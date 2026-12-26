// src/util.rs

use axum::http::HeaderMap;
use chrono::Utc;
use std::borrow::Cow;
use unicode_normalization::UnicodeNormalization;

/// AUDIT4 item 3: `x-forwarded-proto` enforcement is consistent across
/// all front doors. cloudflared sets `x-forwarded-proto: https` and
/// Cloudflare sets `cf-visitor: {"scheme":"https"}`; both are accepted.
/// A missing header (direct HTTP access for the tunnel / local health
/// probes) is permitted; an explicit `http` value is rejected. An
/// empty or unparseable `cf-visitor` value with no usable `x-forwarded-proto`
/// is rejected — a malformed visitor scheme is treated as an explicit
/// cleartext indication, not as HTTPS.
/// AUDIT.md §15 — configurable form of the scheme gate.
///
/// `enforce = false` accepts every scheme (for deployments without a
/// TLS-terminating proxy). A custom `header_name` other than the default
/// `X-Forwarded-Proto` is consulted alone; when it is absent the request is
/// accepted, exactly like the default header's absent case.
pub(crate) fn forwarded_https_enforced_with(
    headers: &HeaderMap,
    enforce: bool,
    header_name: &str,
) -> bool {
    if !enforce {
        return true;
    }
    if !header_name.eq_ignore_ascii_case("x-forwarded-proto") {
        return match headers
            .get(header_name)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.trim().to_ascii_lowercase())
        {
            Some(proto) => proto == "https",
            None => true,
        };
    }
    if let Some(proto) = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim().to_ascii_lowercase())
    {
        return proto == "https";
    }
    if let Some(cf_visitor) = headers.get("cf-visitor").and_then(|v| v.to_str().ok()) {
        let scheme = cf_visitor
            .split_once("\"scheme\"")
            .and_then(|(_, rest)| rest.split('"').nth(1))
            .map(|s| s.trim())
            .unwrap_or("");
        if scheme.is_empty() {
            return false;
        }
        return scheme.eq_ignore_ascii_case("https");
    }
    true
}

pub fn xml_escape(s: &str) -> Cow<'_, str> {
    quick_xml::escape::escape(s)
}

pub fn xml_escape_text(s: &str) -> Cow<'_, str> {
    quick_xml::escape::partial_escape(s)
}

/// Alias for xml_escape for compatibility with existing code
pub fn escape_xml_text(s: &str) -> Cow<'_, str> {
    xml_escape(s)
}

/// Resolve an XML entity/character reference to its literal text.
///
/// `reference` is the raw text between `&` and `;` (e.g. `amp`, `#x26`, `#38`).
/// Numeric character references and the five predefined XML entities are
/// resolved to their characters, while unrecognized named references yield
/// `None` (the caller decides how to handle them).
pub fn resolve_xml_reference_strict(reference: &str) -> Option<String> {
    if let Some(rest) = reference.strip_prefix('#') {
        let (digits, radix) =
            if let Some(hex) = rest.strip_prefix('x').or_else(|| rest.strip_prefix('X')) {
                (hex, 16)
            } else {
                (rest, 10)
            };
        if let Ok(cp) = u32::from_str_radix(digits, radix)
            && let Some(c) = char::from_u32(cp)
        {
            return Some(c.to_string());
        }
        return None;
    }
    match reference {
        "amp" => Some("&".to_string()),
        "lt" => Some("<".to_string()),
        "gt" => Some(">".to_string()),
        "quot" => Some("\"".to_string()),
        "apos" => Some("'".to_string()),
        _ => None,
    }
}

/// Resolve an XML entity/character reference to its literal text, preserving
/// unrecognized named references verbatim (`&name;`) so that no content is
/// silently dropped.
pub fn resolve_xml_reference(reference: &str) -> String {
    resolve_xml_reference_strict(reference).unwrap_or_else(|| format!("&{};", reference))
}

pub fn sanitize_path_segment(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

pub fn truncate_string(s: &str, max_len: usize) -> String {
    if s.len() <= max_len {
        s.to_string()
    } else {
        let target_len = max_len.saturating_sub(3);
        let end = s
            .char_indices()
            .take_while(|(idx, _)| *idx < target_len)
            .last()
            .map(|(idx, c)| idx + c.len_utf8())
            .unwrap_or(0);
        format!("{}...", &s[..end])
    }
}

pub fn nfc(input: &str) -> String {
    input.nfc().collect()
}

pub fn normalize_email(email: &str) -> Cow<'_, str> {
    let trimmed = email.trim();
    let stripped = match trimmed.get(.."mailto:".len()) {
        Some(prefix) if prefix.eq_ignore_ascii_case("mailto:") => &trimmed["mailto:".len()..],
        _ => trimmed,
    };
    let normalized = if stripped.is_ascii() {
        if stripped.bytes().any(|b| b.is_ascii_uppercase()) {
            Cow::Owned(stripped.to_ascii_lowercase())
        } else {
            Cow::Borrowed(stripped)
        }
    } else {
        Cow::Owned(stripped.nfc().collect::<String>().to_lowercase())
    };
    if !email_address::EmailAddress::is_valid(&normalized) {
        tracing::debug!(
            "Normalized email does not pass RFC validation: {}",
            normalized
        );
    }
    normalized
}

/// Derive the primary SMTP address for a user given their auth username and the
/// configured mail domain. The local part of the username is kept (the domain
/// is canonicalised to `GATEWAY_MAIL_DOMAIN`), matching Stalwart's per-account
/// primary address (`{local}@{mail_domain}`).
///
/// Returns `None` when the resulting address is empty.
pub fn user_primary_email(username: &str, mail_domain: &str) -> Option<String> {
    let local = match username.rsplit_once('@') {
        Some((local, domain)) if !domain.is_empty() => local,
        Some((local, _)) => local,
        None => username,
    };
    let local = local.trim();
    if local.is_empty() || mail_domain.trim().is_empty() {
        return None;
    }
    Some(format!("{}@{}", local, mail_domain.trim()))
}

pub fn escape_ical_text(s: &str) -> String {
    let mut result = String::with_capacity(s.len() + s.len() / 10);
    for c in s.chars() {
        match c {
            '\\' => result.push_str("\\\\"),
            ';' => result.push_str("\\;"),
            ',' => result.push_str("\\,"),
            '\n' => result.push_str("\\n"),
            '\r' => {}
            _ => result.push(c),
        }
    }
    result
}

/// Strip domain prefix from username: "DOMAIN\user" → "user"
/// If backslash is at the end (e.g., "user\"), strip it instead of returning empty string.
pub fn normalize_username(username: &str) -> &str {
    if let Some(backslash) = username.rfind('\\') {
        if backslash + 1 < username.len() {
            &username[backslash + 1..]
        } else {
            // Backslash at the end: strip it
            &username[..backslash]
        }
    } else {
        username
    }
}

/// Canonicalize a username's email domain to the configured mail domain.
///
/// Regardless of what domain the client supplies (e.g. `contact@exchange.com`),
/// the gateway normalises it to `GATEWAY_MAIL_DOMAIN` (e.g. `contact@example.com`).
/// This ensures:
/// - Consistent DB owner keys across devices and sessions
/// - CalDAV URL construction (`/cal/{canonical}/`) matches the Stalwart home set
/// - `active_user_emails()` reports the correct primary SMTP address
///
/// # Examples
/// ```
/// use exchange_gateway::util::canonicalize_username;
/// assert_eq!(canonicalize_username("contact@exchange.com", "example.com"), "contact@example.com");
/// assert_eq!(canonicalize_username("contact", "example.com"), "contact@example.com");
/// assert_eq!(canonicalize_username("contact@", "example.com"), "contact@example.com");
/// assert_eq!(canonicalize_username("contact@example.com", "example.com"), "contact@example.com");
/// ```
pub fn canonicalize_username(username: &str, mail_domain: &str) -> String {
    let local = match username.rsplit_once('@') {
        Some((local, domain)) if !domain.is_empty() => local,
        Some((local, _)) => local, // trailing @ or empty domain
        None => username,          // no @ at all
    };
    format!("{}@{}", local, mail_domain)
}

/// Format datetime for EWS responses with proper UTC 'Z' suffix
/// Converts from RFC3339 offset format (+00:00) to .NET expected format (Z)
pub fn format_ews_datetime(dt: &chrono::DateTime<Utc>) -> String {
    dt.format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// Redact an email address (or bare username) for safe inclusion in logs and
/// tracing spans, so PII never reaches the structured-log sink. Shared by the
/// binary's request logging and the ECP settings page handler.
///
/// Behaviour:
///   * empty -> ""
///   * has '@' -> "{local-part}@***" (local-part kept, domain masked)
///   * no '@' and len >= 2 -> "{first-char}***" (bare username)
///   * no '@' and len < 2 -> "***"
///
/// Uses `chars().next()` for the first char so multi-byte (UTF-8) usernames
/// do not panic.
pub fn redact_email(email: &str) -> String {
    if email.is_empty() {
        return String::default();
    }
    match email.find('@') {
        Some(pos) => format!("{}@***", &email[..pos]),
        None => {
            let first = email.chars().next().unwrap_or('?');
            if email.len() >= 2 {
                format!("{first}***")
            } else {
                "***".to_string()
            }
        }
    }
}

#[cfg(test)]
mod tests;

/// Remove C0/C1 control characters from a text value, keeping tab, CR and LF
/// (a message/description body legitimately contains them and they are escaped
/// by the iCalendar/vCard writers).
///
/// Stalwart v1.2.2+ refuses mailbox names with control characters and v1.3.2's
/// calendar/contact parser is stricter about them, so client-supplied text must
/// be cleaned before it is written.
pub fn strip_control_chars(s: &str) -> Cow<'_, str> {
    let is_bad = |c: char| c.is_control() && !matches!(c, '\t' | '\n' | '\r');
    if !s.chars().any(is_bad) {
        return Cow::Borrowed(s);
    }
    Cow::Owned(s.chars().filter(|c| !is_bad(*c)).collect())
}

/// Apply [`strip_control_chars`] to every string in a JSON document.
pub fn strip_control_chars_json(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(s) => {
            if let Cow::Owned(clean) = strip_control_chars(s) {
                *s = clean;
            }
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(strip_control_chars_json),
        serde_json::Value::Object(map) => map.values_mut().for_each(strip_control_chars_json),
        _ => {}
    }
}
