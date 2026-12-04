// src/oof.rs
// Out of Office (OOF) management using Stalwart's Sieve filtering.
// Maps EWS OOF settings to Sieve vacation scripts.

use chrono::Utc;
use secrecy::SecretString;

use crate::jmap::JmapClient;

use serde::{Deserialize, Serialize};
use std::fmt::Write as _;
use std::sync::Arc;
use thiserror::Error;

/// OOF state as reported by GetUserOofSettings.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OofSettings {
    /// Whether OOF is enabled
    pub enabled: bool,
    /// External audience setting
    pub external_audience: ExternalAudience,
    /// Internal reply message (if any)
    pub internal_reply: Option<String>,
    /// External reply message (if any)
    pub external_reply: Option<String>,
    /// Body representation of `internal_reply`: 1 = plain text, 2 = HTML
    /// ([MS-ASCMD] §2.2.3.123 `BodyType`).
    #[serde(default = "default_body_type")]
    pub internal_body_type: u8,
    /// Body representation of `external_reply` (1 = text, 2 = HTML).
    #[serde(default = "default_body_type")]
    pub external_body_type: u8,
    /// Start time (UTC) for OOF, if scheduled
    pub start_time: Option<chrono::DateTime<Utc>>,
    /// End time (UTC) for OOF, if scheduled
    pub end_time: Option<chrono::DateTime<Utc>>,
}

fn default_body_type() -> u8 {
    1
}

/// Who receives external OOF replies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "PascalCase")]
pub enum ExternalAudience {
    /// No external OOF replies at all ([MS-OXWOOF] §2.2.5.1 `None`, EAS
    /// `OofMessage` with every external audience disabled).
    None,
    /// Only external senders
    External,
    /// Known external senders (contacts)
    KnownExternal,
    /// All external senders
    #[default]
    All,
}

/// Errors that can occur during OOF operations.
#[derive(Error, Debug)]
pub enum OofError {
    #[error("Configuration error: {0}")]
    ConfigError(String),
    #[error("Network error: {0}")]
    NetworkError(String),
    #[error("Authentication failed")]
    AuthError,
    #[error("Invalid OOF state: {0}")]
    InvalidState(String),
    #[error("Sieve error: {0}")]
    SieveError(String),
    #[error("HTTP error: {0}")]
    HttpError(String),
    #[error("Timeout")]
    Timeout,
    #[error("Internal error: {0}")]
    Internal(String),
}

/// Trait for OOF management service.
///
/// Every method takes the AUTHENTICATED USER's password: OOF is read and
/// written on the user's own mailbox (the JMAP `VacationResponse` singleton),
/// so no administrator account is required and no cross-account access is
/// attempted (AUDIT.md §3).
#[async_trait::async_trait]
pub trait OofManager: Send + Sync {
    /// Get current OOF settings for a user.
    async fn get_oof_settings(
        &self,
        username: &str,
        password: &SecretString,
    ) -> Result<OofSettings, OofError>;

    /// Set OOF settings for a user.
    async fn set_oof_settings(
        &self,
        username: &str,
        password: &SecretString,
        settings: OofSettings,
    ) -> Result<OofSettings, OofError>;

    /// Check if OOF is currently active.
    async fn is_oof_active(
        &self,
        username: &str,
        password: &SecretString,
    ) -> Result<bool, OofError> {
        let settings = self.get_oof_settings(username, password).await?;
        if !settings.enabled {
            return Ok(false);
        }
        let now = Utc::now();
        let active = settings.start_time.is_none_or(|s| now >= s)
            && settings.end_time.is_none_or(|e| now <= e);
        Ok(active)
    }
}

/// Build the Sieve `vacation` script for the given OOF settings.
///
/// Pure helper shared by the JMAP OOF manager (and its unit tests): it maps
/// an `OofSettings`-derived audience/reply/date tuple onto a valid Sieve
/// script. Returns an empty string when both reply bodies are absent, which
/// disables the vacation action.
pub fn build_sieve_script(
    mail_domain: &str,
    internal_reply: Option<&str>,
    external_reply: Option<&str>,
    external_audience: ExternalAudience,
    start_time: Option<chrono::DateTime<Utc>>,
    end_time: Option<chrono::DateTime<Utc>>,
) -> Result<String, OofError> {
    // If neither reply is set, disable OOF.
    if internal_reply.is_none() && external_reply.is_none() {
        return Ok(String::new());
    }

    // Escape string for Sieve literal.
    let escape_sieve = |s: &str| -> String {
        let mut out = String::new();
        for c in s.chars() {
            match c {
                '\\' => out.push_str("\\\\"),
                '"' => out.push_str("\\\""),
                '\n' => out.push(' '),
                '\r' => out.push(' '),
                _ => out.push(c),
            }
        }
        out
    };

    let internal_escaped = escape_sieve(internal_reply.unwrap_or(""));
    let external_escaped = escape_sieve(external_reply.unwrap_or(""));
    let domain_escaped = escape_sieve(mail_domain);

    // Build the list of required Sieve extensions.
    let mut requires = vec!["vacation", "envelope"];
    let date_required = start_time.is_some() && end_time.is_some();
    if date_required {
        // `currentdate :value` (RFC 5260) needs both the `date` extension (for
        // the `currentdate` test) and the `relational` extension (for the
        // `:value` match type).
        requires.push("date");
        requires.push("relational");
    }
    let require_str = requires
        .iter()
        .map(|s| format!("\"{}\"", s))
        .collect::<Vec<_>>()
        .join(", ");
    let mut script = format!("require [{}];\n", require_str);

    // Helper to create a condition block for a given audience.
    let audience_cond = |is_internal: bool| -> String {
        if is_internal {
            format!("envelope :domain \"from\" \"{}\"", domain_escaped)
        } else {
            format!("not envelope :domain \"from\" \"{}\"", domain_escaped)
        }
    };

    // Helper to create a vacation command with subject.
    let vacation_cmd = |body_escaped: &str| -> String {
        format!(
            "vacation :days 1 :subject \"Out of Office\" \"{}\";",
            body_escaped
        )
    };

    // Construct the rule blocks based on external_audience.
    let mut rule_blocks = String::new();
    match external_audience {
        ExternalAudience::All => {
            if !internal_escaped.is_empty() {
                let _ = write!(
                    rule_blocks,
                    "if allof ({}) {{\n  {}\n}}\n",
                    audience_cond(true),
                    vacation_cmd(&internal_escaped)
                );
            }
            if !external_escaped.is_empty() {
                let _ = write!(
                    rule_blocks,
                    "if allof ({}) {{\n  {}\n}}\n",
                    audience_cond(false),
                    vacation_cmd(&external_escaped)
                );
            }
        }
        // No external audience: only the internal rule (if any) applies.
        ExternalAudience::None => {
            if !internal_escaped.is_empty() {
                let _ = write!(
                    rule_blocks,
                    "if allof ({}) {{\n  {}\n}}\n",
                    audience_cond(true),
                    vacation_cmd(&internal_escaped)
                );
            }
        }
        ExternalAudience::External => {
            if !external_escaped.is_empty() {
                let _ = write!(
                    rule_blocks,
                    "if allof ({}) {{\n  {}\n}}\n",
                    audience_cond(false),
                    vacation_cmd(&external_escaped)
                );
            }
        }
        ExternalAudience::KnownExternal => {
            // Sieve cannot consult the owner's contacts, so "known senders"
            // cannot be distinguished from arbitrary external senders; replies
            // therefore go to every external sender (the same as `All`). The
            // alternative — refusing the setting — would make the client's
            // "known contacts only" choice fail outright, and suppressing
            // external replies entirely would silently ignore a configured
            // absence message.
            if !external_escaped.is_empty() {
                let _ = write!(
                    rule_blocks,
                    "if allof ({}) {{\n  {}\n}}\n",
                    audience_cond(false),
                    vacation_cmd(&external_escaped)
                );
            }
        }
    }

    // If no vacation action was produced (e.g. the audience never matched a
    // configured reply), return an empty script to disable OOF rather than
    // storing a `require`-only script that would report OOF as enabled without
    // ever sending a reply.
    if rule_blocks.trim().is_empty() {
        return Ok(String::new());
    }

    // If date range is provided, wrap the rule blocks in an outer `currentdate`
    // condition (RFC 5260): the test applies to the current date/time and needs
    // the `date` + `relational` capabilities and the `iso8601` date-part. The
    // bounds are UTC with a trailing `Z` (RFC 3339 §5.6 null offset), which every
    // `iso8601` parser reads as UTC; a bare `+0000` offset is only unambiguous in
    // ISO 8601, and without `:zone` a parser that ignores it would compare the
    // server's LOCAL wall time against these bounds.
    if date_required {
        if let (Some(start), Some(end)) = (start_time, end_time) {
            let start_str = start
                .with_timezone(&Utc)
                .format("%Y-%m-%dT%H:%M:%SZ")
                .to_string();
            let end_str = end
                .with_timezone(&Utc)
                .format("%Y-%m-%dT%H:%M:%SZ")
                .to_string();
            let wrapped = format!(
                "if allof (currentdate :value \"ge\" \"iso8601\" \"{}\", currentdate :value \"le\" \"iso8601\" \"{}\") {{\n{}\n}}\n",
                start_str, end_str, rule_blocks
            );
            script.push_str(&wrapped);
        } else {
            script.push_str(&rule_blocks);
        }
    } else {
        script.push_str(&rule_blocks);
    }

    Ok(script)
}

/// Extract the human-readable OOF reply bodies from a Sieve script (RFC 5230).
///
/// The gateway's `build_sieve_script` emits one `vacation` command per audience,
/// keyed by the enclosing `if` condition — `envelope :domain "from" "<domain>"`
/// for internal senders and `not envelope :domain "from" "<domain>"` for
/// external senders. Both commands have the shape
/// `vacation :days 1 :subject "Out of Office" "<body>";`, where `<body>` is the
/// *last* double-quoted literal before the terminating `;`.
///
/// This helper locates each *real* `vacation` command (a bare identifier, not
/// the `"vacation"` capability string inside `require [ ... ]`), recovers its
/// body with Sieve escapes (`\\`, `\"`, `\n`) reversed, and returns
/// `(internal_reply, external_reply)`. A `None` on either side means that
/// audience has no reply configured (OOF disabled for it).
#[cfg(test)]
fn parse_vacation_replies(script: &str) -> (Option<String>, Option<String>) {
    let mut internal = None;
    let mut external = None;
    for cmd in vacation_commands(script) {
        let (is_internal, body) = cmd;
        if body.is_none() {
            continue;
        }
        if is_internal {
            if internal.is_none() {
                internal = body;
            }
        } else if external.is_none() {
            external = body;
        }
    }
    (internal, external)
}

/// Recover the scheduled-OOF window from the `currentdate` wrapper that
/// [`build_sieve_script`] emits (RFC 5260):
///
/// ```text
/// if allof (currentdate :value "ge" "iso8601" "2026-01-01T00:00:00Z",
///           currentdate :value "le" "iso8601" "2026-01-05T00:00:00Z") { ... }
///
/// Scripts stored before the `Z` form carry an explicit `+0000` offset; both
/// are read, because Stalwart keeps the script that was stored.
/// ```
///
/// Returns `(None, None)` when the script carries no window.
pub fn parse_vacation_window(
    script: &str,
) -> (Option<chrono::DateTime<Utc>>, Option<chrono::DateTime<Utc>>) {
    // Search ONLY the OOF section, which ends at the gateway-managed MAPI rules
    // block. Rule names are rendered there as `# rule <id>: <name>` comments and
    // a name may itself contain a `currentdate :value "ge" "iso8601" "<ts>"`
    // clause; scanning the whole script would then report a forged scheduled
    // window through `get_oof_settings` (delivery is unaffected — the text is a
    // Sieve comment — but the reported OofState/times would be wrong). The
    // gateway always appends the rules block AFTER the vacation script, so a
    // genuine window still parses.
    let oof_section: String = match script
        .lines()
        .position(|l| l.trim_end() == crate::mapi::rules::BLOCK_BEGIN)
    {
        Some(idx) => script.lines().take(idx).collect::<Vec<_>>().join("\n"),
        None => script.to_string(),
    };
    let script = oof_section.as_str();
    let date_after = |op: &str| -> Option<chrono::DateTime<Utc>> {
        let marker = format!("currentdate :value \"{op}\" \"iso8601\" \"");
        let rest = &script[script.find(&marker)? + marker.len()..];
        let value = &rest[..rest.find('"')?];
        // Current builds emit `...Z`; scripts stored before that carry an
        // explicit `+0000` offset, so both forms are read.
        chrono::DateTime::parse_from_rfc3339(value)
            .or_else(|_| chrono::DateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S%z"))
            .ok()
            .map(|d| d.with_timezone(&Utc))
    };
    (date_after("ge"), date_after("le"))
}

/// Locate every real `vacation` command in a Sieve script, in document order,
/// each tagged `(is_internal, body)`. Skips the `"vacation"` capability string
/// inside `require [ ... ]` (where the keyword is a quoted literal, not a
/// command), and skips any `vacation` that appears inside a running string.
#[cfg(test)]
fn vacation_commands(script: &str) -> Vec<(bool, Option<String>)> {
    let bytes = script.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    let mut in_string = false;

    while i < bytes.len() {
        let c = bytes[i];
        if c == b'\\' {
            // Skip the escaped char so a `\"` inside a string is not seen as
            // the string terminator, and `\n` etc. stay opaque here.
            i += 2;
            continue;
        }
        if c == b'"' {
            in_string = !in_string;
            i += 1;
            continue;
        }
        if !in_string && bytes[i..].starts_with(b"vacation") {
            // A real command: the keyword is followed by whitespace or `:` (its
            // first `:days`/`:subject` tagged argument), not by a string quote.
            let next = bytes.get(i + b"vacation".len()).copied();
            if matches!(next, Some(b' ') | Some(b':') | Some(b'\t') | Some(b'\n')) {
                let (is_internal, body) = parse_vacation_command(script, i);
                out.push((is_internal, body));
            }
        }
        i += 1;
    }
    out
}

/// Parse the `vacation` command starting at byte offset `start` (which points at
/// the `v` of the `vacation` keyword). Returns `(is_internal, body)` where
/// `is_internal` comes from the enclosing `if` condition and `body` is the last
/// string literal before the command's terminating `;`.
#[cfg(test)]
fn parse_vacation_command(script: &str, start: usize) -> (bool, Option<String>) {
    let is_internal = is_internal_audience(script, start);
    let body = last_string_literal_before_terminator(script, start);
    (is_internal, body)
}

/// Return `true` when the `vacation` command at byte offset `start` sits inside
/// an internal-audience block (`envelope :domain "from"`, no `not`), and `false`
/// when it is external (`not envelope :domain "from"`). The gateway's own
/// scripts place the command directly inside its `if allof (...)` block, so the
/// nearest `envelope` before the command is the governing test; the token
/// immediately preceding that `envelope` is `not` exactly for the external block.
#[cfg(test)]
fn is_internal_audience(script: &str, start: usize) -> bool {
    let before = &script[..start];
    let Some(env) = before.rfind("envelope") else {
        return true;
    };
    // Inspect the token boundary just before `envelope`: the external condition
    // is `not envelope ...`, so a trailing `not` (preceded by a boundary) marks
    // the external audience.
    let prefix = before[..env].trim_end();
    !prefix.ends_with("not")
}

/// Extract the body of the `vacation` command at `start`: the last non-empty
/// string literal before the command's top-level `;`, with Sieve escapes
/// reversed. Returns `None` if the command carries no body string.
#[cfg(test)]
fn last_string_literal_before_terminator(script: &str, start: usize) -> Option<String> {
    let chars: Vec<char> = script[start..].chars().collect();
    let mut i = 0usize;
    let mut in_string = false;
    let mut string_literals: Vec<String> = Vec::new();
    let mut current = String::new();
    while i < chars.len() {
        let c = chars[i];
        if in_string {
            if c == '\\' && i + 1 < chars.len() {
                match chars[i + 1] {
                    'n' => current.push('\n'),
                    '"' => current.push('"'),
                    '\\' => current.push('\\'),
                    other => current.push(other),
                }
                i += 2;
                continue;
            }
            if c == '"' {
                in_string = false;
                string_literals.push(std::mem::take(&mut current));
                i += 1;
                continue;
            }
            current.push(c);
            i += 1;
            continue;
        }
        match c {
            '"' => in_string = true,
            ';' => break,
            _ => {}
        }
        i += 1;
    }
    string_literals
        .into_iter()
        .rev()
        .find(|s| !s.trim().is_empty())
}

/// JMAP-based OOF manager backed by the JMAP `VacationResponse` singleton
/// (RFC 8621 §8).
///
/// Stalwart keeps the OOF autoresponder as its own managed Sieve script,
/// SEPARATE from the user's inbox-rules script, so enabling OOF can no longer
/// overwrite rules and editing rules can no longer disable OOF (AUDIT.md
/// §3/§4). The manager is built from the JMAP endpoint alone and authenticates
/// per call as the mailbox owner, so no administrator account is required.
pub struct JmapOofManager {
    /// Built once in [`JmapOofManager::create`] and reused for every call:
    /// `JmapClient` clones share their HTTP pool and caches.
    jmap_client: JmapClient,
    /// Kept for the EAS/EWS default-sender computation; not needed to write
    /// the vacation object itself.
    mail_domain: String,
}

impl JmapOofManager {
    /// Create a new JMAP OOF manager. No credentials are stored.
    pub fn create(jmap_base: &str, mail_domain: &str) -> Result<Arc<dyn OofManager>, OofError> {
        let client =
            JmapClient::new(jmap_base).map_err(|e| OofError::NetworkError(e.to_string()))?;
        Ok(Arc::new(Self {
            jmap_client: client,
            mail_domain: mail_domain.to_string(),
        }) as Arc<dyn OofManager>)
    }

    async fn account_id(
        &self,
        username: &str,
        password: &SecretString,
    ) -> Result<String, OofError> {
        self.jmap_client
            .get_account_id(username, password)
            .await
            .map_err(|e| OofError::NetworkError(e.to_string()))
    }
}

/// Map a `VacationResponse` onto the gateway's `OofSettings`.
fn oof_settings_from_vacation(vr: crate::jmap::VacationResponse) -> OofSettings {
    // Prefer the rich representation when the backend holds one: EAS carries a
    // single body per audience, and a text-only render of an HTML reply loses
    // the formatting the user wrote.
    let (reply, body_type) = match (
        vr.html_body.as_ref().filter(|s| !s.trim().is_empty()),
        vr.text_body.as_ref().filter(|s| !s.trim().is_empty()),
    ) {
        (Some(html), _) => (Some(html.clone()), 2),
        (None, Some(text)) => (Some(text.clone()), 1),
        (None, None) => (None, 1),
    };
    OofSettings {
        enabled: vr.is_enabled,
        // Stalwart's vacation response has a single body, so both audiences
        // report it; the audience distinction has no backend representation.
        external_audience: ExternalAudience::All,
        internal_reply: reply.clone(),
        external_body_type: body_type,
        internal_body_type: body_type,
        external_reply: reply,
        start_time: vr
            .from_date
            .as_deref()
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|d| d.with_timezone(&Utc)),
        end_time: vr
            .to_date
            .as_deref()
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|d| d.with_timezone(&Utc)),
    }
}

/// Map the gateway's `OofSettings` onto a `VacationResponse`.
fn vacation_from_oof(settings: &OofSettings) -> crate::jmap::VacationResponse {
    let internal = settings
        .internal_reply
        .clone()
        .filter(|s| !s.trim().is_empty());
    let body = internal
        .clone()
        .or_else(|| settings.external_reply.clone())
        .filter(|s| !s.trim().is_empty());
    // Stalwart's vacation response holds ONE text/HTML pair, so an HTML reply
    // is stored in `htmlBody`, with a tag-stripped `textBody` for clients that
    // cannot render HTML. A plain-text reply is stored as `textBody` only.
    let is_html = body.is_some()
        && if internal.is_some() {
            settings.internal_body_type == 2
        } else {
            settings.external_body_type == 2
        };
    let (text_body, html_body) = match body {
        Some(body) if is_html => (Some(strip_html_for_text(&body)), Some(body)),
        other => (other, None),
    };
    crate::jmap::VacationResponse {
        is_enabled: settings.enabled,
        from_date: settings
            .start_time
            .map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
        to_date: settings
            .end_time
            .map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
        subject: None,
        text_body,
        html_body,
    }
}

/// Reduce an HTML auto-reply to a readable plain-text fallback (RFC 8621 §8
/// wants both representations and Outlook renders whichever it prefers).
fn strip_html_for_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut in_tag = false;
    for ch in html.chars() {
        match ch {
            '<' => {
                in_tag = true;
                if !out.ends_with(' ') {
                    out.push(' ');
                }
            }
            '>' => in_tag = false,
            c if !in_tag => out.push(c),
            _ => {}
        }
    }
    let decoded = out
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"");
    decoded.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[async_trait::async_trait]
impl OofManager for JmapOofManager {
    async fn get_oof_settings(
        &self,
        username: &str,
        password: &SecretString,
    ) -> Result<OofSettings, OofError> {
        let account_id = self.account_id(username, password).await?;
        let vr = self
            .jmap_client
            .get_vacation_response(&account_id, username, password)
            .await
            .map_err(|e| OofError::NetworkError(e.to_string()))?;
        let settings = oof_settings_from_vacation(vr);
        tracing::debug!(
            target: "oof",
            %username,
            domain = %self.mail_domain,
            enabled = settings.enabled,
            "read OOF settings from VacationResponse"
        );
        Ok(settings)
    }

    async fn set_oof_settings(
        &self,
        username: &str,
        password: &SecretString,
        settings: OofSettings,
    ) -> Result<OofSettings, OofError> {
        let account_id = self.account_id(username, password).await?;
        let vr = vacation_from_oof(&settings);
        self.jmap_client
            // OOF settings carry no subject, so the writer omits it and a
            // custom subject set in another client survives the edit.
            .set_vacation_response(&account_id, &vr, username, password)
            .await
            .map_err(|e| OofError::NetworkError(e.to_string()))?;
        Ok(settings)
    }
}

/// Null OOF manager that always reports disabled.
#[derive(Debug, Clone)]
pub struct NullOofManager;

#[async_trait::async_trait]
impl OofManager for NullOofManager {
    async fn get_oof_settings(
        &self,
        _username: &str,
        _password: &SecretString,
    ) -> Result<OofSettings, OofError> {
        Ok(OofSettings {
            enabled: false,
            external_audience: ExternalAudience::All,
            internal_reply: None,
            external_reply: None,
            internal_body_type: 1,
            external_body_type: 1,
            start_time: None,
            end_time: None,
        })
    }

    async fn set_oof_settings(
        &self,
        _username: &str,
        _password: &SecretString,
        settings: OofSettings,
    ) -> Result<OofSettings, OofError> {
        Ok(settings)
    }

    async fn is_oof_active(
        &self,
        _username: &str,
        _password: &SecretString,
    ) -> Result<bool, OofError> {
        Ok(false)
    }
}

/// Create an OOF manager based on configuration.
///
/// OOF uses the JMAP `VacationResponse` singleton (`urn:ietf:params:jmap:
/// vacationresponse`, RFC 8621 §8) on the user's OWN account, authenticated
/// with that user's password, so no administrator account is required
/// (AUDIT.md §3). Returns a `JmapOofManager` whenever `jmap_base` is set;
/// otherwise a `NullOofManager` (OOF always reported disabled).
pub fn create_oof_manager(jmap_base: Option<&str>, mail_domain: &str) -> Arc<dyn OofManager> {
    let Some(jmap_base) = jmap_base.filter(|s| !s.trim().is_empty()) else {
        return Arc::new(NullOofManager) as Arc<dyn OofManager>;
    };
    match JmapOofManager::create(jmap_base, mail_domain) {
        Ok(manager) => manager,
        Err(e) => {
            tracing::warn!(
                target: "oof",
                error = %e,
                "Failed to create JMAP OOF manager; OOF will be reported disabled"
            );
            Arc::new(NullOofManager) as Arc<dyn OofManager>
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, Timelike};

    #[tokio::test]
    async fn test_null_oof_manager() {
        let manager = NullOofManager;
        let password = SecretString::from("pw".to_string());
        let settings = manager
            .get_oof_settings("user@example.com", &password)
            .await
            .unwrap();
        assert!(!settings.enabled);
        assert!(
            !manager
                .is_oof_active("user@example.com", &password)
                .await
                .unwrap()
        );
    }

    #[test]
    fn vacation_round_trips_oof_settings() {
        let settings = OofSettings {
            enabled: true,
            external_audience: ExternalAudience::All,
            internal_reply: Some("I am away".to_string()),
            external_reply: Some("External only".to_string()),
            internal_body_type: 1,
            external_body_type: 1,
            start_time: Some(
                chrono::DateTime::parse_from_rfc3339("2026-01-02T03:04:05Z")
                    .unwrap()
                    .with_timezone(&Utc),
            ),
            end_time: Some(
                chrono::DateTime::parse_from_rfc3339("2026-01-09T03:04:05Z")
                    .unwrap()
                    .with_timezone(&Utc),
            ),
        };
        let vr = vacation_from_oof(&settings);
        assert!(vr.is_enabled);
        // The internal reply wins when both are present.
        assert_eq!(vr.text_body.as_deref(), Some("I am away"));
        assert_eq!(vr.from_date.as_deref(), Some("2026-01-02T03:04:05Z"));
        assert_eq!(vr.to_date.as_deref(), Some("2026-01-09T03:04:05Z"));
        let back = oof_settings_from_vacation(vr);
        assert!(back.enabled);
        assert_eq!(back.internal_reply.as_deref(), Some("I am away"));
        assert_eq!(back.external_reply.as_deref(), Some("I am away"));
        assert_eq!(back.start_time, settings.start_time);
        assert_eq!(back.end_time, settings.end_time);
    }

    #[test]
    fn vacation_disable_clears_schedule() {
        let settings = OofSettings {
            enabled: false,
            external_audience: ExternalAudience::All,
            internal_reply: None,
            external_reply: None,
            internal_body_type: 1,
            external_body_type: 1,
            start_time: None,
            end_time: None,
        };
        let vr = vacation_from_oof(&settings);
        assert!(!vr.is_enabled);
        assert!(vr.text_body.is_none());
        assert!(vr.from_date.is_none());
        assert!(vr.to_date.is_none());
    }

    #[test]
    fn test_build_sieve_script_enabled() {
        let internal_reply = Some("Internal");
        let external_reply = Some("External");
        let start_time = Some(Utc::now());
        let end_time = Some(Utc::now() + Duration::days(7));
        let script = build_sieve_script(
            "example.com",
            internal_reply,
            external_reply,
            ExternalAudience::All,
            start_time,
            end_time,
        )
        .unwrap();
        assert!(script.contains("vacation"));
        assert!(script.contains("example.com"));
    }

    #[test]
    fn test_build_sieve_script_disabled() {
        let internal_reply = None;
        let external_reply = None;
        let start_time = None;
        let end_time = None;
        let script = build_sieve_script(
            "example.com",
            internal_reply,
            external_reply,
            ExternalAudience::All,
            start_time,
            end_time,
        )
        .unwrap();
        assert!(!script.contains("vacation"));
        assert!(script.is_empty());
    }

    #[test]
    fn test_build_sieve_script_audience_mismatch_returns_empty() {
        // `External` audience with only an internal reply produces no vacation
        // action; the script must be empty (disable OOF), not a `require`-only
        // script that would falsely report OOF as enabled.
        let script = build_sieve_script(
            "example.com",
            Some("Internal only"),
            None,
            ExternalAudience::External,
            None,
            None,
        )
        .unwrap();
        assert!(script.is_empty());
    }

    #[test]
    fn test_build_sieve_script_date_range_uses_currentdate_and_relational() {
        let start = Utc::now();
        let end = start + Duration::days(1);
        let script = build_sieve_script(
            "example.com",
            Some("Internal"),
            Some("External"),
            ExternalAudience::All,
            Some(start),
            Some(end),
        )
        .unwrap();
        assert!(
            script.contains("\"relational\""),
            "relational capability required by :value"
        );
        assert!(
            script.contains("\"date\""),
            "date capability required by currentdate"
        );
        assert!(
            script.contains("currentdate :value \"ge\" \"iso8601\""),
            "lower bound uses currentdate"
        );
        assert!(
            script.contains("currentdate :value \"le\" \"iso8601\""),
            "upper bound uses currentdate"
        );
        // Timestamps must be ISO 8601 (`T` separator), not a space-separated form.
        assert!(script.contains('T'));
    }

    /// A rule NAME rendered inside the MAPI rules block can contain a
    /// `currentdate :value …` clause. The window parser must stop at the block
    /// boundary, so a rule name can never fabricate a scheduled absence.
    #[test]
    fn test_parse_vacation_window_ignores_rule_names_in_the_rules_block() {
        let script = format!(
            "require [\"vacation\"];\n\
             vacation :days 1 :subject \"Away\" \"body\";\n\
             {begin}\n\
             # rule 1: currentdate :value \"ge\" \"iso8601\" \"2026-01-01T00:00:00+0000\" currentdate :value \"le\" \"iso8601\" \"2026-01-05T00:00:00+0000\"\n\
             {end}\n",
            begin = crate::mapi::rules::BLOCK_BEGIN,
            end = "# MAPI-RULES-END",
        );
        assert_eq!(
            parse_vacation_window(&script),
            (None, None),
            "a rule name must never be reported as a scheduled OOF window"
        );
    }

    /// A genuine scheduled window in the OOF section still parses when the rules
    /// block is appended after it.
    #[test]
    fn test_parse_vacation_window_still_parses_before_the_rules_block() {
        // The script carries whole seconds, so a sub-second `now()` would not
        // round-trip.
        let start = Utc::now()
            .with_nanosecond(0)
            .expect("nanosecond truncation");
        let end = start + Duration::days(2);
        let mut script = build_sieve_script(
            "example.com",
            Some("Internal"),
            Some("External"),
            ExternalAudience::All,
            Some(start),
            Some(end),
        )
        .unwrap();
        script.push('\n');
        script.push_str(crate::mapi::rules::BLOCK_BEGIN);
        script.push_str(
            "\n# rule 1: currentdate :value \"ge\" \"iso8601\" \"2001-01-01T00:00:00+0000\"\n",
        );
        script.push_str("# MAPI-RULES-END\n");
        let (parsed_start, parsed_end) = parse_vacation_window(&script);
        assert_eq!(
            parsed_start.map(|d| d.timestamp()),
            Some(start.timestamp()),
            "the OOF section's lower bound must still parse"
        );
        assert_eq!(
            parsed_end.map(|d| d.timestamp()),
            Some(end.timestamp()),
            "the OOF section's upper bound must still parse"
        );
    }

    /// The emitted bounds are UTC with a trailing `Z` (unambiguous for both
    /// RFC 3339 and ISO 8601 parsers), and a script stored in the older
    /// `+0000` form still parses to the same instant.
    #[test]
    fn test_vacation_window_bounds_are_utc_and_legacy_offsets_still_parse() {
        let start = chrono::DateTime::parse_from_rfc3339("2026-03-01T08:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let end = chrono::DateTime::parse_from_rfc3339("2026-03-03T17:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let script = build_sieve_script(
            "example.com",
            Some("Internal"),
            None,
            ExternalAudience::None,
            Some(start),
            Some(end),
        )
        .unwrap();
        assert!(
            script.contains("\"2026-03-01T08:30:00Z\"")
                && script.contains("\"2026-03-03T17:00:00Z\""),
            "bounds must be Z-suffixed UTC: {script}"
        );
        assert_eq!(parse_vacation_window(&script), (Some(start), Some(end)));

        let legacy = "if allof (currentdate :value \"ge\" \"iso8601\" \"2026-03-01T08:30:00+0000\",                       currentdate :value \"le\" \"iso8601\" \"2026-03-03T17:00:00+0000\") {\n}\n";
        assert_eq!(
            parse_vacation_window(legacy),
            (Some(start), Some(end)),
            "a previously stored +0000 window still parses"
        );
    }

    #[test]
    fn test_parse_vacation_replies_maps_audiences() {
        let script = build_sieve_script(
            "example.com",
            Some("Internal body"),
            Some("External body"),
            ExternalAudience::All,
            None,
            None,
        )
        .unwrap();
        let (internal, external) = parse_vacation_replies(&script);
        assert_eq!(internal.as_deref(), Some("Internal body"));
        assert_eq!(external.as_deref(), Some("External body"));
    }

    #[test]
    fn test_parse_vacation_replies_skips_require_capability() {
        // The `"vacation"` capability string inside `require [ ... ]` must not be
        // mistaken for a command; only the real command's body is recovered.
        let script = "require [\"vacation\", \"envelope\"];\nif allof (envelope :domain \"from\" \"example.com\") {\n  vacation :days 1 :subject \"Out of Office\" \"Only body\";\n}\n";
        let (internal, external) = parse_vacation_replies(script);
        assert_eq!(internal.as_deref(), Some("Only body"));
        assert_eq!(external, None);
    }

    #[test]
    fn test_parse_vacation_replies_external_only() {
        let script = build_sieve_script(
            "example.com",
            None,
            Some("External only"),
            ExternalAudience::External,
            None,
            None,
        )
        .unwrap();
        let (internal, external) = parse_vacation_replies(&script);
        assert_eq!(internal, None);
        assert_eq!(external.as_deref(), Some("External only"));
    }

    #[test]
    fn test_parse_vacation_replies_unescapes_sieve() {
        // `escape_sieve` turns `"` into `\"` (and folds newlines to spaces); the
        // parser must reverse the `\"` escape so the body round-trips.
        let script = build_sieve_script(
            "example.com",
            Some("Say \"hi\" now"),
            None,
            ExternalAudience::All,
            None,
            None,
        )
        .unwrap();
        let (internal, _external) = parse_vacation_replies(&script);
        assert_eq!(internal.as_deref(), Some("Say \"hi\" now"));
    }

    #[test]
    fn test_parse_vacation_replies_no_vacation_returns_none() {
        assert_eq!(
            parse_vacation_replies("require [\"envelope\"];\n"),
            (None, None)
        );
        assert_eq!(parse_vacation_replies(""), (None, None));
    }

    #[test]
    fn html_reply_is_stored_in_both_vacation_representations() {
        let settings = OofSettings {
            enabled: true,
            external_audience: ExternalAudience::All,
            internal_reply: Some("<p>I am <b>away</b></p>".to_string()),
            external_reply: None,
            internal_body_type: 2,
            external_body_type: 1,
            start_time: None,
            end_time: None,
        };
        let vr = vacation_from_oof(&settings);
        assert_eq!(vr.html_body.as_deref(), Some("<p>I am <b>away</b></p>"));
        assert_eq!(vr.text_body.as_deref(), Some("I am away"));
    }

    #[test]
    fn vacation_html_reads_back_as_body_type_two_for_eas() {
        let vr = crate::jmap::VacationResponse {
            is_enabled: true,
            from_date: None,
            to_date: None,
            subject: None,
            text_body: Some("I am away".to_string()),
            html_body: Some("<p>I am <b>away</b></p>".to_string()),
        };
        let settings = oof_settings_from_vacation(vr);
        assert_eq!(settings.internal_body_type, 2);
        assert_eq!(settings.external_body_type, 2);
        assert_eq!(
            settings.internal_reply.as_deref(),
            Some("<p>I am <b>away</b></p>")
        );
    }
}
