// src/email.rs
//
// Email protocol operations for Exchange Gateway.
//
// Implements EWS and EAS email operations that translate between
// Microsoft Exchange protocols and Stalwart Mailserver via:
// - SMTP (port 465) for sending email
// - JMAP for reading/syncing email
// - CalDAV for calendar (unchanged)
//
// EWS Operations:
// - SendItem (MS-OXWSCORE §3.1.4.8)
// - CreateItem with MessageDisposition for email (MS-OXWSCORE §3.1.4.2)
// - GetItem for MessageType (MS-OXWSCORE §3.1.4.4)
// - FindItem for email folders
// - SyncFolderItems for email folders
//
// EAS Operations:
// - SendMail (MS-ASCMD §2.2.1.17)
// - SmartReply (MS-ASCMD §2.2.1.20)
// - SmartForward (MS-ASCMD §2.2.1.19)
// - Email Sync class (MS-ASEMAIL)

use crate::eas_sync_options::{
    EasBodyPartPreference, EasSyncCollectionOptions, NativeBodyType, html_to_plain_text,
    negotiate_body, preview_text, truncate_utf8_bytes,
};
use crate::jmap::JmapEmail;
use crate::models::AppState;
use crate::util::xml_escape;
use anyhow::anyhow;
use base64::Engine;
use quick_xml::Reader;
use quick_xml::events::Event;
use secrecy::SecretString;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::Arc;
use tracing::info;

/// Compute the email's display date for EWS/EAS clients.
///
/// Prefer `received_at` to reflect the actual arrival time. If missing, fall back to `sent_at`.
/// This fallback avoids epoch "01/01/1970" dates that occur when `receivedAt` is unset.
///
/// Note: Using `sent_at` as a fallback misrepresents the true receive time in some cases
/// (e.g., delayed delivery). However, it provides a reasonable approximation and prevents
/// clients from showing nonsensical epoch dates. This behavior is expected by clients.
fn compute_email_date_received(email: &JmapEmail) -> Option<&str> {
    email.received_at.as_deref().or(email.sent_at.as_deref())
}

/// Deterministically extract the email body content and its type from a JMAP email.
///
/// Per RFC 8621 §4.1.4, `bodyValues` is keyed by `partId` from `textBody`/`htmlBody`.
/// Using `HashMap::values().next()` is non-deterministic (Rust randomizes HashMap
/// iteration order) — it could return HTML instead of plain text, an empty part,
/// or even an attachment body value.
///
/// This function resolves the body deterministically:
/// 1. Look up `textBody[0].partId` in `bodyValues` → plain text body
/// 2. If no text body, look up `htmlBody[0].partId` in `bodyValues` → HTML body
/// 3. Fall back to empty string with Text type
///
/// Returns `(body_content: &str, is_html: bool)`.
fn extract_jmap_body(email: &JmapEmail) -> (&str, bool) {
    // Try bodyValues if present (preferred source)
    if let Some(bv) = email.body_values.as_ref() {
        // Try plain text body first — per RFC 8621, textBody[].partId maps into bodyValues
        if let Some(text_parts) = email.text_body.as_ref()
            && let Some(first_part) = text_parts.first()
            && let Some(bv_entry) = bv.get(&first_part.part_id)
        {
            return (bv_entry.value.as_str(), false);
        }
        // Fall back to HTML body
        if let Some(html_parts) = email.html_body.as_ref()
            && let Some(first_part) = html_parts.first()
            && let Some(bv_entry) = bv.get(&first_part.part_id)
        {
            return (bv_entry.value.as_str(), true);
        }
    }
    // Last resort: use preview (plain text snippet) to avoid empty body
    if let Some(preview) = email.preview.as_ref() {
        return (preview.as_str(), false);
    }
    ("", false)
}

/// EWS Message Disposition types per MS-OXWSCORE §3.1.4.2
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MessageDisposition {
    SaveOnly,
    SendOnly,
    SendAndSaveCopy,
}

impl MessageDisposition {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "SaveOnly" => Some(Self::SaveOnly),
            "SendOnly" => Some(Self::SendOnly),
            "SendAndSaveCopy" => Some(Self::SendAndSaveCopy),
            _ => None,
        }
    }
}

/// Parsed EWS MessageType from CreateItem/SendItem request.
///
/// Per MS-OXWSCORE §2.2.4.25, MessageType extends ItemType with
/// email-specific fields like ToRecipients, From, etc.
#[derive(Clone, Debug, Default)]
pub struct EwsMessage {
    pub subject: String,
    pub body: String,
    pub body_type: String, // "Text" or "HTML"
    pub from: String,
    pub to_recipients: Vec<String>,
    pub cc_recipients: Vec<String>,
    pub bcc_recipients: Vec<String>,
    pub reply_to: Vec<String>,
    pub importance: String,
    pub item_id: Option<String>,
    pub change_key: Option<String>,
    /// For SmartReply/SmartForward — the original message reference
    pub references: Option<String>,
    pub in_reply_to: Option<String>,
    /// Optional HTML alternative carried in addition to [`Self::body`].
    /// Populated when a client-supplied MIME (`multipart/alternative`) offers
    /// both text/plain and text/html; `body` then holds the plain-text part
    /// and `body_type` stays "Text".
    pub html_body: Option<String>,
    /// Client-supplied RFC 5322 Message-ID (angle brackets stripped, if any).
    ///
    /// Preserved on the wire when the message is relayed via SMTP
    /// (SMTP preserves Message-ID headers). JMAP cannot honour it: RFC 8621
    /// §5.3 mandates that the server assigns the Message-ID on Email/set, so
    /// a JMAP-submitted copy carries a server-generated ID.
    pub message_id: Option<String>,
}

/// Parse a MessageType from EWS SOAP XML body.
///
/// Extracts key email fields from the `<t:Message>` element within
/// a CreateItem or SendItem request.
pub fn parse_ews_message(body: &str) -> Option<EwsMessage> {
    // Subject is optional — emails without a subject are valid per RFC 5322 §3.6.5.
    // If missing, default to empty string. Previously, a missing <t:Subject> caused
    // this function to return None, making CreateItem fall through to calendar item
    // handling (silent misdispatch) and SendItem return ErrorItemNotFound (false
    // error for a valid no-subject email).
    let subject = extract_ews_tag_text(body, b"Subject").unwrap_or_default();

    // Extract body — EWS Body element has attributes: <t:Body BodyType="Text">...</t:Body>
    let mut body_content = String::new();
    let mut body_type = "Text".to_string();
    if let Some(body_start) = body.find("<t:Body") {
        let gt_pos = body[body_start..].find('>').unwrap_or(0);
        let content_start = body_start + gt_pos + 1;
        if let Some(end) = body[content_start..].find("</t:Body>") {
            body_content = unescape_xml_text(&body[content_start..content_start + end]);
            let opening_tag = &body[body_start..body_start + gt_pos + 1];
            if let Some(bt_start) = opening_tag.find("BodyType=\"") {
                let bt_val_start = bt_start + "BodyType=\"".len();
                if let Some(bt_end) = opening_tag[bt_val_start..].find('"') {
                    body_type = opening_tag[bt_val_start..bt_val_start + bt_end].to_string();
                }
            }
        }
    }

    let from = extract_ews_email_address(body, b"From").unwrap_or_default();
    let to_recipients = extract_ews_email_addresses(body, b"ToRecipients");
    let cc_recipients = extract_ews_email_addresses(body, b"CcRecipients");
    let bcc_recipients = extract_ews_email_addresses(body, b"BccRecipients");
    let importance =
        extract_ews_tag_text(body, b"Importance").unwrap_or_else(|| "Normal".to_string());

    Some(EwsMessage {
        subject,
        body: body_content,
        body_type,
        from,
        to_recipients,
        cc_recipients,
        bcc_recipients,
        importance,
        ..Default::default()
    })
}

/// Extract text content from an EWS XML tag, unescaping XML entities.
///
/// Per the XML specification, predefined entities `&amp;`, `&lt;`, `&gt;`,
/// `&quot;`, and `&apos;` must be resolved. Without unescaping, sent emails
/// contain raw entities like `&amp;` instead of `&`.
fn extract_ews_tag_text(xml: &str, tag: &[u8]) -> Option<String> {
    let open = format!("<t:{}>", std::str::from_utf8(tag).ok()?);
    let close = format!("</t:{}>", std::str::from_utf8(tag).ok()?);

    if let Some(start) = xml.find(&open) {
        let content_start = start + open.len();
        if let Some(end) = xml[content_start..].find(&close) {
            let raw = &xml[content_start..content_start + end];
            return Some(unescape_xml_text(raw));
        }
    }
    None
}

/// Unescape XML predefined entities in text content.
///
/// Uses `quick_xml::escape::unescape()` to resolve `&amp;`, `&lt;`, `&gt;`,
/// `&quot;`, `&apos;`, and numeric character references. On unescape failure
/// (malformed entity), returns the original text unchanged — this is safer
/// than dropping the email entirely.
fn unescape_xml_text(raw: &str) -> String {
    match quick_xml::escape::unescape(raw) {
        Ok(cow) => cow.into_owned(),
        Err(e) => {
            tracing::warn!(error = %e, text = raw, "XML entity unescape failed; using raw text");
            raw.to_string()
        }
    }
}

/// Extract a single email address from an EWS Mailbox element.
fn extract_ews_email_address(xml: &str, container: &[u8]) -> Option<String> {
    let container_str = std::str::from_utf8(container).ok()?;
    let open = format!("<t:{}>", container_str);
    if let Some(start) = xml.find(&open) {
        let rest = &xml[start..];
        // Find EmailAddress within this container
        if let Some(email_start) = rest.find("<t:EmailAddress>") {
            let email_content_start = email_start + "<t:EmailAddress>".len();
            if let Some(email_end) = rest[email_content_start..].find("</t:EmailAddress>") {
                let raw = &rest[email_content_start..email_content_start + email_end];
                return Some(unescape_xml_text(raw));
            }
        }
    }
    None
}

/// Extract multiple email addresses from an EWS container element.
fn extract_ews_email_addresses(xml: &str, container: &[u8]) -> Vec<String> {
    let mut emails = Vec::new();
    let container_str = std::str::from_utf8(container).ok().unwrap_or("");
    let open = format!("<t:{}>", container_str);
    let close = format!("</t:{}>", container_str);

    if let Some(start) = xml.find(&open) {
        let end_pos = xml[start..]
            .find(&close)
            .map(|p| start + p)
            .unwrap_or(xml.len());
        let inner = &xml[start..end_pos];

        // Find all <t:EmailAddress>...</t:EmailAddress> within
        let mut search_from = 0;
        while let Some(email_start) = inner[search_from..].find("<t:EmailAddress>") {
            let abs_start = search_from + email_start + "<t:EmailAddress>".len();
            if let Some(email_end) = inner[abs_start..].find("</t:EmailAddress>") {
                let raw = &inner[abs_start..abs_start + email_end];
                emails.push(unescape_xml_text(raw));
                search_from = abs_start + email_end + "</t:EmailAddress>".len();
            } else {
                break;
            }
        }
    }
    emails
}

/// Render an EWS MessageType XML response for a created/sent email.
///
/// Per MS-OXWSCORE, the response includes ItemId and ChangeKey.
pub fn render_ews_message_item_xml(server_id: &str, change_key: &str, msg: &EwsMessage) -> String {
    format!(
        r#"<t:Message><t:ItemId Id="{}" ChangeKey="{}" /><t:Subject>{}</t:Subject><t:Importance>{}</t:Importance></t:Message>"#,
        xml_escape(server_id),
        xml_escape(change_key),
        xml_escape(&msg.subject),
        xml_escape(&msg.importance),
    )
}

/// Render a JMAP email as an EWS MessageType XML element.
///
/// Converts JMAP email fields to EWS Message XML for GetItem/FindItem responses.
/// Renders only attachment *metadata* (`<t:HasAttachments>` plus the
/// `<t:Attachments>` roster of names/content-types/sizes) — the base64
/// content is fetched separately for GetItem via
/// [`render_jmap_email_as_ews_message_with_attachments`]. Surfacing the
/// metadata in list/sync responses lets Outlook show the paperclip and
/// attachment names without paying the per-blob download cost on every sync.
pub fn render_jmap_email_as_ews_message(
    email: &JmapEmail,
    server_id: &str,
    change_key: &str,
) -> String {
    render_jmap_email_as_ews_message_inner(email, server_id, change_key, None, None)
}

/// Render the EWS Message with the raw RFC 5322 message inline as
/// `<t:MimeContent>` ([MS-OXWSMSG] §2.2.4.1, `IncludeMimeContent`). Used by
/// GetItem when the client asks for the pristine MIME source.
pub fn render_jmap_email_as_ews_message_with_mime(
    email: &JmapEmail,
    server_id: &str,
    change_key: &str,
    mime_content: Option<&[u8]>,
) -> String {
    render_jmap_email_as_ews_message_inner(email, server_id, change_key, mime_content, None)
}

/// Render the same EWS Message but inline the supplied attachment *content*
/// as base64 `<t:FileAttachment><t:Content>` blocks. Use this from GetItem so
/// Outlook can open attachments directly. `attachment_blobs` is keyed by
/// attachment `blobId` (or `id` when `blobId` is absent).
pub fn render_jmap_email_as_ews_message_with_attachments(
    email: &JmapEmail,
    server_id: &str,
    change_key: &str,
    attachment_blobs: &HashMap<String, Vec<u8>>,
) -> String {
    render_jmap_email_as_ews_message_inner(
        email,
        server_id,
        change_key,
        None,
        Some(attachment_blobs),
    )
}

fn render_jmap_email_as_ews_message_inner(
    email: &JmapEmail,
    server_id: &str,
    change_key: &str,
    mime_content: Option<&[u8]>,
    attachment_blobs: Option<&HashMap<String, Vec<u8>>>,
) -> String {
    let subject = sanitize_for_xml(email.subject.as_deref().unwrap_or("(No Subject)"));
    let sender = email.from.as_ref().and_then(|v| v.first());
    let sender_name = sanitize_for_xml(
        sender
            .as_ref()
            .and_then(|s| s.name.as_deref())
            .unwrap_or(""),
    );
    let sender_email = sanitize_for_xml(
        sender
            .as_ref()
            .and_then(|s| s.email.as_deref())
            .unwrap_or(""),
    );

    let to_xml = email.to.as_ref().map(|recipients| {
        recipients.iter().map(|r| {
            let name_san = sanitize_for_xml(r.name.as_deref().unwrap_or(""));
            let addr_san = sanitize_for_xml(r.email.as_deref().unwrap_or(""));
            let name = xml_escape(&name_san);
            let addr = xml_escape(&addr_san);
            format!("<t:Mailbox><t:Name>{name}</t:Name><t:EmailAddress>{addr}</t:EmailAddress></t:Mailbox>")
        }).collect::<String>()
    }).unwrap_or_default();

    let cc_xml = email.cc.as_ref().map(|recipients| {
        recipients.iter().map(|r| {
            let name_san = sanitize_for_xml(r.name.as_deref().unwrap_or(""));
            let addr_san = sanitize_for_xml(r.email.as_deref().unwrap_or(""));
            let name = xml_escape(&name_san);
            let addr = xml_escape(&addr_san);
            format!("<t:Mailbox><t:Name>{name}</t:Name><t:EmailAddress>{addr}</t:EmailAddress></t:Mailbox>")
        }).collect::<String>()
    }).unwrap_or_default();

    // C2: BccRecipients (InternetHeaders-only field; clients display on drafts/sent)
    let bcc_xml = email.bcc.as_ref().map(|recipients| {
        recipients.iter().map(|r| {
            let name_san = sanitize_for_xml(r.name.as_deref().unwrap_or(""));
            let addr_san = sanitize_for_xml(r.email.as_deref().unwrap_or(""));
            let name = xml_escape(&name_san);
            let addr = xml_escape(&addr_san);
            format!("<t:Mailbox><t:Name>{name}</t:Name><t:EmailAddress>{addr}</t:EmailAddress></t:Mailbox>")
        }).collect::<String>()
    }).unwrap_or_default();

    let body_preview = sanitize_for_xml(email.preview.as_deref().unwrap_or(""));
    let (body_text_raw, is_html) = extract_jmap_body(email);
    let body_text_sanitized = sanitize_for_xml(body_text_raw);
    let body_type = if is_html { "HTML" } else { "Text" };

    let received_at_raw = compute_email_date_received(email).unwrap_or("");
    let received_at = sanitize_for_xml(received_at_raw);
    let sent_at = sanitize_for_xml(email.sent_at.as_deref().unwrap_or(""));
    let has_attachment = email.has_attachment.unwrap_or(false);
    let is_read = email
        .keywords
        .as_ref()
        .is_some_and(|k| k.contains_key("$seen"));
    let is_draft = email.is_draft();
    let importance = if email
        .keywords
        .as_ref()
        .is_some_and(|k| k.contains_key("$important"))
    {
        "High"
    } else {
        "Normal"
    };

    // Body of the message — must be wrapped after the BccRecipients to satisfy
    // the MS-OXWSMSG MessageType element ordering.
    let attachments_xml = render_ews_attachments_xml(email, attachment_blobs);
    let mime_content_xml = mime_content
        .map(|bytes| {
            use base64::Engine;
            format!(
                r#"<t:MimeContent CharacterSet="UTF-8">{}</t:MimeContent>"#,
                base64::engine::general_purpose::STANDARD.encode(bytes)
            )
        })
        .unwrap_or_default();
    let internet_headers_xml = render_ews_internet_headers_xml(email);

    let size_xml = email
        .size
        .map(|s| format!("<t:Size>{}</t:Size>", s))
        .unwrap_or_default();
    let message_id_xml = email
        .message_id
        .as_deref()
        .map(|m| {
            format!(
                "<t:InternetMessageId>{}</t:InternetMessageId>",
                xml_escape(&sanitize_for_xml(m))
            )
        })
        .unwrap_or_default();
    let in_reply_to_xml = email
        .in_reply_to
        .as_ref()
        .and_then(|v| v.first())
        .map(|m| {
            format!(
                "<t:InReplyTo>{}</t:InReplyTo>",
                xml_escape(&sanitize_for_xml(m))
            )
        })
        .unwrap_or_default();
    let references_xml = email
        .references
        .as_ref()
        .and_then(|v| v.first())
        .map(|m| {
            format!(
                "<t:References>{}</t:References>",
                xml_escape(&sanitize_for_xml(m))
            )
        })
        .unwrap_or_default();
    let convo_id_xml = email
        .thread_id
        .as_deref()
        .map(|t| {
            format!(
                "<t:ConversationId Id=\"{}\" ChangeKey=\"{}\" />",
                xml_escape(&sanitize_for_xml(t)),
                xml_escape(change_key)
            )
        })
        .unwrap_or_default();

    format!(
        r#"<t:Message>{mime_content_xml}<t:ItemId Id="{server_id}" ChangeKey="{change_key}" />{convo_id_xml}<t:Subject>{subject}</t:Subject><t:Sender><t:Mailbox><t:Name>{sender_name}</t:Name><t:EmailAddress>{sender_email}</t:EmailAddress></t:Mailbox></t:Sender><t:ToRecipients>{to_xml}</t:ToRecipients><t:CcRecipients>{cc_xml}</t:CcRecipients><t:BccRecipients>{bcc_xml}</t:BccRecipients>{size_xml}<t:DateTimeReceived>{received_at}</t:DateTimeReceived><t:DateTimeSent>{sent_at}</t:DateTimeSent><t:Importance>{importance}</t:Importance><t:IsRead>{is_read}</t:IsRead><t:IsDraft>{is_draft}</t:IsDraft><t:HasAttachments>{has_attachment}</t:HasAttachments><t:Preview>{body_preview}</t:Preview>{message_id_xml}{in_reply_to_xml}{references_xml}<t:Body BodyType="{body_type}">{body_text}</t:Body>{attachments_xml}{internet_headers_xml}</t:Message>"#,
        mime_content_xml = mime_content_xml,
        convo_id_xml = convo_id_xml,
        size_xml = size_xml,
        server_id = xml_escape(server_id),
        change_key = xml_escape(change_key),
        subject = xml_escape(&subject),
        sender_name = xml_escape(&sender_name),
        sender_email = xml_escape(&sender_email),
        to_xml = to_xml,
        cc_xml = cc_xml,
        bcc_xml = bcc_xml,
        received_at = xml_escape(&received_at),
        sent_at = xml_escape(&sent_at),
        importance = importance,
        is_read = is_read,
        is_draft = is_draft,
        has_attachment = has_attachment,
        body_preview = xml_escape(&body_preview),
        message_id_xml = message_id_xml,
        in_reply_to_xml = in_reply_to_xml,
        references_xml = references_xml,
        body_type = body_type,
        body_text = xml_escape(&body_text_sanitized),
        attachments_xml = attachments_xml,
        internet_headers_xml = internet_headers_xml,
    )
}

/// Render the `<t:Attachments>` block per [MS-OXWSATT]. Includes base64
/// `<t:Content>` only when `attachment_blobs` provides bytes for the
/// attachment's blobId (GetItem); otherwise metadata-only (FindItem/Sync).
fn render_ews_attachments_xml(
    email: &JmapEmail,
    attachment_blobs: Option<&HashMap<String, Vec<u8>>>,
) -> String {
    let Some(atts) = email.attachments.as_ref() else {
        return String::new();
    };
    if atts.is_empty() {
        return String::new();
    }
    let mut out = String::from("<t:Attachments>");
    for a in atts {
        let key = a
            .blob_id
            .clone()
            .unwrap_or_else(|| a.id.clone().unwrap_or_default());
        let name = sanitize_for_xml(a.name.as_deref().unwrap_or("attachment"));
        let content_type = sanitize_for_xml(
            a.content_type
                .as_deref()
                .unwrap_or("application/octet-stream"),
        );
        let size = a.size.unwrap_or(0);
        let content_xml = match attachment_blobs.and_then(|m| m.get(&key)) {
            Some(bytes) => {
                use base64::Engine;
                let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
                format!("<t:Content>{}</t:Content>", b64)
            }
            None => String::new(),
        };
        let _ = write!(
            out,
            r#"<t:FileAttachment><t:AttachmentId Id="{}"/><t:Name>{}</t:Name><t:ContentType>{}</t:ContentType><t:Size>{}</t:Size>{}</t:FileAttachment>"#,
            xml_escape(&key),
            xml_escape(&name),
            xml_escape(&content_type),
            size,
            content_xml,
        );
    }
    out.push_str("</t:Attachments>");
    out
}

/// Render `<t:InternetMessageHeaders>` from the raw header blob (RFC 5322
/// folded-headers, CRLF-delimited). De-duplicates the headers already surfaced
/// as first-class MessageType children (Message-ID, In-Reply-To, References,
/// Subject, From, To, Cc, Bcc, Date) so clients don't display duplicates.
fn render_ews_internet_headers_xml(email: &JmapEmail) -> String {
    let Some(raw) = email.header_raw.as_ref() else {
        return String::new();
    };
    // Parse folded RFC 5322 headers into (name, value) pairs without a full MIME
    // parser dependency: split on CRLF, join continuation lines (those that start
    // with whitespace), then split name/value on the first ':'.
    let mut headers: Vec<(String, String)> = Vec::new();
    let mut folded = String::new();
    // Use \r\n when present (canonical RFC 5322), else fall back to bare \n.
    let use_crlf = raw.contains("\r\n");
    let lines_iter: Box<dyn Iterator<Item = &str>> = if use_crlf {
        Box::new(raw.split("\r\n"))
    } else {
        Box::new(raw.split('\n'))
    };
    for line in lines_iter {
        if line.is_empty() {
            continue;
        }
        let is_continuation = line.starts_with(' ') || line.starts_with('\t');
        if is_continuation {
            if !folded.is_empty() {
                folded.push(' ');
                folded.push_str(line.trim_start());
            }
            continue;
        }
        // Non-continuation line: flush the previous folded header, then start a new one.
        if let Some((n, v)) = folded.split_once(':') {
            headers.push((n.trim().to_string(), v.trim().to_string()));
        }
        folded = line.to_string();
    }
    if let Some((n, v)) = folded.split_once(':') {
        headers.push((n.trim().to_string(), v.trim().to_string()));
    }

    // Suppress headers we already surface as first-class MessageType children
    // to avoid duplicate display per [MS-OXWSMSG] §2.2.1.56.
    const SUPPRESSED: &[&str] = &[
        "message-id",
        "in-reply-to",
        "references",
        "subject",
        "from",
        "to",
        "cc",
        "bcc",
        "date",
        "mime-version",
        "content-type",
        "content-transfer-encoding",
    ];
    let mut out = String::from("<t:InternetMessageHeaders>");
    for (name, value) in headers {
        if SUPPRESSED.iter().any(|s| s.eq_ignore_ascii_case(&name)) {
            continue;
        }
        let _ = write!(
            out,
            r#"<t:InternetMessageHeader HeaderName="{}">{}</t:InternetMessageHeader>"#,
            xml_escape(&sanitize_for_xml(&name)),
            xml_escape(&sanitize_for_xml(&value)),
        );
    }
    if out == "<t:InternetMessageHeaders>" {
        return String::new();
    }
    out.push_str("</t:InternetMessageHeaders>");
    out
}

/// Strip characters XML 1.0 forbids in character data ([MS-ASDTYPE] §2.3:
/// control characters other than tab/newline/CR are illegal even as
/// character references; surrogates and U+FFFE/U+FFFF are excluded by the
/// same rule).
pub(crate) fn sanitize_for_xml(s: &str) -> String {
    s.chars()
        .filter(|&c| {
            matches!(
                c,
                '\t' | '\n'
                    | '\r'
                    | (' '..='\u{D7FF}')
                    | ('\u{E000}'..='\u{FFFD}')
                    | ('\u{10000}'..='\u{10FFFF}')
            )
        })
        .collect()
}

/// Render the `<AirSyncBase:Body>` element for one email, honoring the
/// client's negotiated BodyPreference chain
/// ([MS-ASAIRS] §2.2.2.12, §2.2.2.3.2, §2.2.2.40.2).
///
/// Child order per [MS-ASAIRS] §2.2.2.9.2: Type, EstimatedDataSize,
/// Truncated, Data, Preview.
pub(crate) fn render_negotiated_eas_body(
    email: &JmapEmail,
    options: &EasSyncCollectionOptions,
    include_data: bool,
) -> String {
    let sources = email_body_sources(email);
    let (native, native_content): (NativeBodyType, String) = if let Some(html) = sources.html {
        (NativeBodyType::Html, html.to_string())
    } else if let Some(plain) = sources.plain {
        (NativeBodyType::PlainText, plain.to_string())
    } else {
        (NativeBodyType::PlainText, String::new())
    };
    let negotiated = negotiate_body(options, native, native_content.len());

    // Produce the content in the negotiated format ([MS-ASAIRS] §2.2.2.3.2:
    // plain text and HTML are interconvertible server-side).
    let full_content: String = match negotiated.body_type {
        1 => match sources.plain {
            Some(plain) => plain.to_string(),
            None => sources.html.map(html_to_plain_text).unwrap_or_default(),
        },
        2 => match sources.html {
            Some(html) => html.to_string(),
            None => sources.plain.map(plain_to_minimal_html).unwrap_or_default(),
        },
        // RTF is only negotiated when the native format is RTF; the JMAP
        // backend stores no RTF, so fall back to the native rendition.
        3 => native_content.clone(),
        // A Type 4 (MIME) body is never negotiated for conversion from a
        // non-MIME native format (see `is_convertible`): the JMAP backend
        // exposes structured bodyValues, not a raw RFC 5322 message, and
        // labeling that content as MIME would misreport the body format. If
        // a Type 4 preference slipped through, serve the native rendition
        // truthfully instead.
        _ => native_content.clone(),
    };
    // Conversion can grow the content (e.g. plain text wrapped into the
    // minimal HTML document for a Type 2 body). AllOrNone compares against
    // the bytes actually returned, so re-negotiate with the converted size
    // whenever the rendered format differs from the native one.
    let negotiated = if negotiated.body_type != native.wire_value() {
        negotiate_body(options, native, full_content.len())
    } else {
        negotiated
    };

    // EstimatedDataSize is the size of the full content in the returned
    // format ([MS-ASAIRS] §2.2.2.23.2). Prefer the JMAP part's declared size
    // — the authoritative full size even when a TruncationSize cut the Data.
    let true_size: u64 = match negotiated.body_type {
        1 => sources.plain_true_size.unwrap_or(full_content.len() as u64),
        2 => sources.html_true_size.unwrap_or(full_content.len() as u64),
        _ => full_content.len() as u64,
    };
    // Truncated reports both an EAS TruncationSize cut and a JMAP-side
    // isTruncated cut ([MS-ASAIRS] §2.2.2.38, RFC 8621 §4.1.4).
    let jmap_truncated = match negotiated.body_type {
        1 => sources.plain_truncated,
        2 => sources.html_truncated,
        _ => false,
    };
    let (data, truncated) = if negotiated.data_withheld {
        // The client's whole chain was AllOrNone-skipped: it forbade a
        // truncated response, so no Data is returned — only the size
        // announcement that lets it ItemOperations-Fetch the full item.
        (String::new(), false)
    } else {
        match negotiated.truncation_size {
            Some(limit) => {
                let (slice, cut) = truncate_utf8_bytes(&full_content, limit);
                (slice.to_owned(), cut || jmap_truncated)
            }
            None => (full_content.clone(), jmap_truncated),
        }
    };

    // Preview source: the plain-text rendition of the body
    // ([MS-ASAIRS] §2.2.2.35.1).
    let plain_for_preview: String = match sources.plain {
        Some(plain) => plain.to_string(),
        None => sources.html.map(html_to_plain_text).unwrap_or_default(),
    };

    let mut xml = String::with_capacity(512);
    let _ = write!(
        xml,
        "<AirSyncBase:Body><AirSyncBase:Type>{}</AirSyncBase:Type>",
        negotiated.body_type
    );
    let _ = write!(
        xml,
        "<AirSyncBase:EstimatedDataSize>{}</AirSyncBase:EstimatedDataSize>",
        true_size
    );
    if truncated {
        xml.push_str("<AirSyncBase:Truncated>1</AirSyncBase:Truncated>");
    }
    if include_data && !data.is_empty() {
        // Data is XML character data ([MS-ASDTYPE] §2.3): strip the
        // characters XML 1.0 forbids even in escaped form before escaping
        // the remainder.
        let _ = write!(
            xml,
            "<AirSyncBase:Data>{}</AirSyncBase:Data>",
            xml_escape(&sanitize_for_xml(&data))
        );
    }
    // [MS-ASAIRS] §2.2.2.35.1: the Preview element is not returned with a
    // Type 1 (plain text) body that carries valid Data — the body itself is
    // the preview source. It IS returned for HTML bodies and for bodies whose
    // Data was omitted (conversation-mode expanded items or an AllOrNone
    // response that withheld the body).
    if let Some(chars) = negotiated.preview
        && !(negotiated.body_type == 1 && include_data && !data.is_empty())
    {
        let _ = write!(
            xml,
            "<AirSyncBase:Preview>{}</AirSyncBase:Preview>",
            xml_escape(&preview_text(&sanitize_for_xml(&plain_for_preview), chars))
        );
    }
    xml.push_str("</AirSyncBase:Body>");
    xml
}

/// Render the `<AirSyncBase:BodyPart>` element carrying the *message part* —
/// the portion of the email that is original to it, without quoted history —
/// per [MS-ASCON] §2.2.2.2/§3.2.5.7 (conversation mode, 16.1).
///
/// Child order per [MS-ASAIRS] §2.2.2.10.2: Status, Type, EstimatedDataSize,
/// Truncated, Data, Preview.
pub(crate) fn render_eas_body_part(email: &JmapEmail, pref: &EasBodyPartPreference) -> String {
    let sources = email_body_sources(email);
    // The message part MUST be HTML ([MS-ASCON] §3.2.5.7).
    let part_html: String = match sources.html {
        Some(html) => html.to_string(),
        None => sources.plain.map(plain_to_minimal_html).unwrap_or_default(),
    };
    let message_part = extract_html_message_part(&part_html);
    let estimated = message_part.len();
    let withheld = pref.all_or_none == Some(true)
        && pref
            .truncation_size
            .is_some_and(|limit| estimated > limit as usize);
    let (data, truncated) = match (withheld, pref.truncation_size) {
        // [MS-ASAIRS] §2.2.2.3.1 (AllOrNone) via §2.2.2.37 Status 176: the
        // part is too large for the client's all-or-none limit, so the part
        // is not returned truncated — Status 176 announces the failure and
        // Data/Truncated are omitted.
        (true, _) => (message_part, false),
        (false, Some(limit)) => truncate_utf8_bytes(message_part, limit),
        (false, None) => (message_part, false),
    };

    let mut xml = String::with_capacity(512);
    let _ = write!(
        xml,
        "<AirSyncBase:BodyPart><AirSyncBase:Status>{}</AirSyncBase:Status>",
        if withheld { 176 } else { 1 }
    );
    xml.push_str("<AirSyncBase:Type>2</AirSyncBase:Type>");
    let _ = write!(
        xml,
        "<AirSyncBase:EstimatedDataSize>{}</AirSyncBase:EstimatedDataSize>",
        estimated
    );
    if truncated {
        xml.push_str("<AirSyncBase:Truncated>1</AirSyncBase:Truncated>");
    }
    if !withheld {
        let _ = write!(
            xml,
            "<AirSyncBase:Data>{}</AirSyncBase:Data>",
            xml_escape(&sanitize_for_xml(data))
        );
    }
    if let Some(chars) = pref.preview {
        let plain = html_to_plain_text(message_part);
        let _ = write!(
            xml,
            "<AirSyncBase:Preview>{}</AirSyncBase:Preview>",
            xml_escape(&preview_text(&sanitize_for_xml(&plain), chars))
        );
    }
    xml.push_str("</AirSyncBase:BodyPart>");
    xml
}

/// The HTML and plain-text renditions available for one email, resolved from
/// JMAP `bodyValues` (RFC 8621 §4.1.4) keyed by the first `htmlBody` /
/// `textBody` part's `partId`, with each part's true size and the RFC 8621
/// `isTruncated` flag so the EAS `Body` can report accurate
/// `EstimatedDataSize`/`Truncated` values ([MS-ASAIRS] §2.2.2.23.2/§2.2.2.38).
#[derive(Default)]
struct BodySources<'a> {
    html: Option<&'a str>,
    plain: Option<&'a str>,
    html_true_size: Option<u64>,
    plain_true_size: Option<u64>,
    html_truncated: bool,
    plain_truncated: bool,
}

fn email_body_sources(email: &JmapEmail) -> BodySources<'_> {
    let mut out = BodySources::default();
    let resolve =
        |parts: Option<&Vec<crate::jmap::JmapBodyPart>>| -> Option<(&str, Option<u64>, bool)> {
            let first = parts?.first()?;
            let entry = if first.part_id.is_empty() {
                values_from(email).values().next()
            } else {
                values_from(email).get(&first.part_id)
            }?;
            Some((
                entry.value.as_str(),
                first.size,
                entry.is_truncated.unwrap_or(false),
            ))
        };
    if let Some((html, size, truncated)) = resolve(email.html_body.as_ref()) {
        out.html = Some(html);
        out.html_true_size = size;
        out.html_truncated = truncated;
    }
    if let Some((plain, size, truncated)) = resolve(email.text_body.as_ref()) {
        out.plain = Some(plain);
        out.plain_true_size = size;
        out.plain_truncated = truncated;
    }
    if out.html.is_none() && out.plain.is_none() {
        // RFC 8621 §4.1.4: the server-side preview is the only body-derived
        // text guaranteed to exist even when bodyValues was not returned
        // (e.g. a conforming server that omits values without the
        // fetchTextBodyValues/fetchHTMLBodyValues arguments). Serving it as
        // the plain-text body keeps the EAS response carrying real content
        // instead of an empty Data element.
        if let Some(preview) = email.preview.as_deref().filter(|p| !p.is_empty()) {
            out.plain = Some(preview);
        }
    }
    out
}

fn values_from(
    email: &JmapEmail,
) -> &std::collections::HashMap<String, crate::jmap::JmapBodyValue> {
    static EMPTY: std::sync::LazyLock<
        std::collections::HashMap<String, crate::jmap::JmapBodyValue>,
    > = std::sync::LazyLock::new(std::collections::HashMap::new);
    email.body_values.as_ref().unwrap_or(&EMPTY)
}

/// Wrap plain text in the minimal HTML document Exchange produces when a
/// plain-native message must be served as a Type 2 body.
pub(crate) fn plain_to_minimal_html(plain: &str) -> String {
    let sanitized = sanitize_for_xml(plain);
    let escaped = xml_escape(&sanitized);
    let with_breaks = escaped.replace("\r\n", "\n").replace('\n', "<br>");
    format!("<html><body><div>{}</div></body></html>", with_breaks)
}

/// Extract the *message part* (original portion) from an HTML body by
/// cutting at the first quoted-history marker ([MS-ASCON] §2.2.2.1: "the
/// message part of the e-mail message is defined as the portion of the
/// e-mail message that was composed by the sender of the message, and does
/// not include the quoted text of previous messages").
pub(crate) fn extract_html_message_part(html: &str) -> &str {
    let lower = html.to_ascii_lowercase();
    for marker in [
        "<blockquote",
        "-----original message-----",
        "\"gmail_quote\"",
        "name=\"quote\"",
        "id=\"appendonsend\"",
        "id=\"divrplyfwdmsg\"",
    ] {
        if let Some(pos) = lower.find(marker) {
            let cut = &html[..pos];
            let trimmed = cut.trim_end();
            // An empty message part means the sender only quoted history;
            // return the whole body rather than an empty part.
            if !trimmed.is_empty() {
                return trimmed;
            }
        }
    }
    html
}

/// The stable 16-byte conversation GUID for one email's thread
/// ([MS-OXOMSG] §2.2.1.3 Conversation Index Header "GUID (16 bytes): A
/// PtypGuid type ... generated for each new conversation thread").
///
/// The JMAP backend has no Exchange conversation GUID, so a GUID is derived
/// deterministically from the thread's identity: the same thread always
/// yields the same GUID, and different threads yield different GUIDs. The
/// derivation ladder mirrors [MS-OXOMSG] §2.2.1.2's intent of keying the
/// conversation on the message lineage:
/// 1. the JMAP `threadId` (the backend's authoritative grouping),
/// 2. the RFC 5322 lineage root — the first entry of `References`, else
///    `In-ReplyTo`, else the message's own `Message-ID`,
/// 3. the message's own JMAP `id`, for messages that carry no lineage
///    evidence at all. Keying this rung on the subject would MERGE
///    unrelated standalone messages that happen to share a subject (or that
///    both lack one); with no thread, no references, and no Message-ID there
///    is no evidence two messages are related, so each becomes its own
///    single-message conversation. ConversationId/ConversationIndex stay
///    present either way — they are required elements in server responses
///    ([MS-ASEMAIL] §2.2.2.21, §2.2.2.22).
fn conversation_thread_guid(email: &JmapEmail) -> [u8; 16] {
    let mut key: Option<String> = None;
    if let Some(t) = email.thread_id.as_deref()
        && !t.is_empty()
    {
        key = Some(format!("thread:{t}"));
    }
    if key.is_none() {
        let lineage = email
            .references
            .as_ref()
            .and_then(|r| r.first().cloned())
            .or_else(|| email.in_reply_to.as_ref().and_then(|r| r.first().cloned()))
            .or_else(|| email.message_id.clone());
        if let Some(id) = lineage
            && !id.is_empty()
        {
            key = Some(format!("lineage:{}", id.trim()));
        }
    }
    let key = key.unwrap_or_else(|| format!("id:{}", email.id.as_deref().unwrap_or("")));

    let digest = Sha256::digest(key.as_bytes());
    let mut guid = [0u8; 16];
    guid.copy_from_slice(&digest[..16]);
    guid
}

/// Windows FILETIME (100-nanosecond intervals since 1601-01-01 UTC,
/// [MS-DTYP] §2.3.1) for the email's effective date.
fn email_filetime(email: &JmapEmail) -> u64 {
    let date = compute_email_date_received(email).unwrap_or_default();
    let parsed: Option<chrono::DateTime<chrono::Utc>> = chrono::DateTime::parse_from_rfc3339(date)
        .ok()
        .map(|dt| dt.with_timezone(&chrono::Utc))
        .or_else(|| {
            chrono::NaiveDateTime::parse_from_str(date, "%Y-%m-%dT%H:%M:%SZ")
                .ok()
                .map(|naive| naive.and_utc())
        });
    match parsed {
        Some(dt) => {
            let unix_nanos = dt.timestamp_nanos_opt().unwrap_or(0).max(0) as u64;
            unix_nanos / 100 + 116_444_736_000_000_000
        }
        None => 0,
    }
}

/// The `email2:ConversationIndex` value ([MS-ASCON] §2.2.2.4,
/// [MS-OXOMSG] §2.2.1.2/§2.2.1.3): a 22-byte base — 0x01, then the 40 most
/// significant bits of the FILETIME in big-endian order, then the 16-byte
/// thread GUID. Reply-level entries would extend it by 5 bytes per ancestor
/// ([MS-OXOMSG] §2.2.1.3), but the gateway cannot produce them truthfully
/// from JMAP — see the comment inside.
pub(crate) fn conversation_index_bytes(email: &JmapEmail) -> Vec<u8> {
    let guid = conversation_thread_guid(email);
    let filetime = email_filetime(email);

    let mut out = Vec::with_capacity(22);
    out.push(0x01);
    // The 40 most significant FILETIME bits, most significant first.
    let msb40 = filetime >> 24;
    out.extend_from_slice(&msb40.to_be_bytes()[3..8]);
    out.extend_from_slice(&guid);
    // Reply-level entries are deliberately omitted: JMAP exposes neither
    // per-ancestor reply timestamps nor a server-computed hierarchy, so the
    // 5-byte per-level deltas cannot be produced truthfully. Fabricated
    // levels (zero time deltas, synthetic "random" bytes) would misrepresent
    // the message's position in the thread to clients that read the level
    // count as ancestry depth; the base-only index is the well-defined
    // representation of a root message ([MS-OXOMSG] §2.2.1.2).
    out
}

/// The `email2:ConversationId` value ([MS-ASEMAIL] §2.2.2.21,
/// [MS-OXOMSG] §2.2.1.2): when the ConversationIndex is at least 22 bytes
/// long and its first byte is 0x01, the value MUST be the GUID portion of
/// the ConversationIndex. The synthesized index always satisfies both
/// conditions, so this branch is the one that applies.
pub(crate) fn conversation_id_bytes(email: &JmapEmail) -> [u8; 16] {
    conversation_thread_guid(email)
}

pub fn render_jmap_email_as_eas_application_data(
    email: &JmapEmail,
    server_id: &str,
    _collection_id: &str,
) -> String {
    render_jmap_email_as_eas_application_data_with_options(
        email,
        server_id,
        _collection_id,
        &EasSyncCollectionOptions::default(),
        false,
        true,
    )
}

/// Render one email's `<ApplicationData>` with the full negotiated options
/// surface: BodyPreference chain, truncation, Preview, 16.1 conversation
/// elements (`email2:ConversationId`/`email2:ConversationIndex` are required
/// in server responses per [MS-ASEMAIL] §2.2.2.21/§2.2.2.22), BodyPart for
/// conversation mode, and the body-data omission for conversation-expanded
/// out-of-window items ([MS-ASCON] §3.2.5.7).
///
/// `Email:HasAttachments` is deliberately absent: it is not an element of
/// the Email class ([MS-ASEMAIL] §2.2) and has no token in WBXML code page 2
/// ([MS-ASWBXML]: AttMethod 0x0A is followed by Body 0x0C). Its only EAS
/// definition is in the Find namespace (§2.2.3.87). Attachment presence is
/// conveyed by the `<AirSyncBase:Attachments>` roster below.
pub fn render_jmap_email_as_eas_application_data_with_options(
    email: &JmapEmail,
    server_id: &str,
    _collection_id: &str,
    options: &EasSyncCollectionOptions,
    conversation_mode: bool,
    include_body_data: bool,
) -> String {
    let subject = sanitize_for_xml(email.subject.as_deref().unwrap_or(""));
    let sender = email.from.as_ref().and_then(|v| v.first());
    let sender_name_raw = sender
        .as_ref()
        .and_then(|s| s.name.as_deref())
        .unwrap_or("");
    let sender_name = sanitize_for_xml(sender_name_raw);
    let sender_email_raw = sender
        .as_ref()
        .and_then(|s| s.email.as_deref())
        .unwrap_or("");
    let sender_email = sanitize_for_xml(sender_email_raw);

    // Build a single Email:To element with recipients formatted as "Name <email>" separated by semicolons.
    // Filter out recipients without an email address. Sanitize and escape each part.
    let to_xml = if let Some(recipients) = email.to.as_ref()
        && !recipients.is_empty()
    {
        let mut to_parts: Vec<String> = Vec::new();
        for r in recipients {
            let addr = r.email.as_deref().unwrap_or("");
            if addr.is_empty() {
                continue; // Skip recipients without an email address
            }
            let name = r.name.as_deref().unwrap_or("");
            let sanitized_name = sanitize_for_xml(name);
            let escaped_name = xml_escape(&sanitized_name);
            let sanitized_addr = sanitize_for_xml(addr);
            let escaped_addr = xml_escape(&sanitized_addr);
            if !escaped_name.is_empty() {
                to_parts.push(format!("{} &lt;{}&gt;", escaped_name, escaped_addr));
            } else {
                to_parts.push(escaped_addr.to_string());
            }
        }
        if to_parts.is_empty() {
            String::new()
        } else {
            format!("<Email:To>{}</Email:To>", to_parts.join("; "))
        }
    } else {
        String::new()
    };

    let received_at_raw = compute_email_date_received(email).unwrap_or("");
    let received_at = sanitize_for_xml(received_at_raw);
    let is_read = email
        .keywords
        .as_ref()
        .is_some_and(|k| k.contains_key("$seen"));
    let importance = email.keywords.as_ref().map_or("1", |k| {
        if k.contains_key("$important") {
            "2"
        } else {
            "1"
        }
    });

    // C1/C2: EAS attachments roster (metadata-only; full content fetched on
    // demand via ItemOperations:Fetch). Per [MS-ASAIRS] §2.2.2.15,
    // AirSyncBase:Attachments contains one AirSyncBase:Attachment per
    // attachment with DisplayName, FileReference, Method, Content-type and
    // EstimatedDataSize. FileReference carries the JMAP blobId so the
    // ItemOperations:Fetch handler can request bytes via download_blob.
    let attachments_xml = render_eas_attachments_xml(email);
    let message_id_xml = email
        .message_id
        .as_deref()
        .map(|m| {
            format!(
                "<Email:MessageID>{}</Email:MessageID>",
                xml_escape(&sanitize_for_xml(m))
            )
        })
        .unwrap_or_default();
    let in_reply_to_xml = email
        .in_reply_to
        .as_ref()
        .and_then(|v| v.first())
        .map(|m| {
            format!(
                "<Email:InReplyTo>{}</Email:InReplyTo>",
                xml_escape(&sanitize_for_xml(m))
            )
        })
        .unwrap_or_default();
    let references_xml = email
        .references
        .as_ref()
        .and_then(|v| v.first())
        .map(|m| {
            format!(
                "<Email:References>{}</Email:References>",
                xml_escape(&sanitize_for_xml(m))
            )
        })
        .unwrap_or_default();

    // Body per the negotiated BodyPreference chain: truncation, AllOrNone
    // fallback, Preview, and the Type the client asked for.
    let body_xml = render_negotiated_eas_body(email, options, include_body_data);

    // 16.1 conversation mode: the message part rides in BodyPart when the
    // client negotiated a BodyPartPreference ([MS-ASCON] §3.2.5.7).
    let body_part_xml = match (&options.body_part_preference, conversation_mode) {
        (Some(pref), true) => render_eas_body_part(email, pref),
        _ => String::new(),
    };

    // email2:ConversationId and email2:ConversationIndex are required
    // elements in server responses ([MS-ASEMAIL] §2.2.2.21, §2.2.2.22).
    // The byte-array values transfer base64-encoded in the XML form and as
    // WBXML OPAQUE data ([MS-ASDTYPE] §2.7.1).
    let b64 = base64::engine::general_purpose::STANDARD;
    let conversation_id_xml = format!(
        "<Email2:ConversationId>{}</Email2:ConversationId>",
        b64.encode(conversation_id_bytes(email))
    );
    let conversation_index_xml = format!(
        "<Email2:ConversationIndex>{}</Email2:ConversationIndex>",
        b64.encode(conversation_index_bytes(email))
    );

    format!(
        r#"<ApplicationData><ServerId>{server_id}</ServerId><Email:Subject>{subject}</Email:Subject><Email:From>{sender_name} &lt;{sender_email}&gt;</Email:From>{to_xml}<Email:DateReceived>{received_at}</Email:DateReceived><Email:Importance>{importance}</Email:Importance><Email:Read>{is_read_int}</Email:Read>{message_id_xml}{in_reply_to_xml}{references_xml}{conversation_id_xml}{conversation_index_xml}{body_xml}{body_part_xml}{attachments_xml}</ApplicationData>"#,
        server_id = xml_escape(server_id),
        subject = xml_escape(&subject),
        sender_name = xml_escape(&sender_name),
        sender_email = xml_escape(&sender_email),
        received_at = xml_escape(&received_at),
        importance = importance,
        is_read_int = if is_read { "1" } else { "0" },
        message_id_xml = message_id_xml,
        in_reply_to_xml = in_reply_to_xml,
        references_xml = references_xml,
        conversation_id_xml = conversation_id_xml,
        conversation_index_xml = conversation_index_xml,
        body_xml = body_xml,
        body_part_xml = body_part_xml,
        attachments_xml = attachments_xml,
    )
}

/// Render the `<AirSyncBase:Attachments>` block per [MS-ASAIRS] §2.2.2.15.
/// Metadata-only: `<AirSyncBase:Content>` is fetched on demand via
/// ItemOperations:Fetch (EAS) rather than inline-embedding the base64 to keep
/// the Sync XML compact. `FileReference` carries the JMAP blobId so the
/// ItemOperations:Fetch handler can request the bytes via JMAP download_blob.
fn render_eas_attachments_xml(email: &JmapEmail) -> String {
    let Some(atts) = email.attachments.as_ref() else {
        return String::new();
    };
    let mut out = String::new();
    for a in atts {
        let ref_id = a
            .blob_id
            .clone()
            .unwrap_or_else(|| a.id.clone().unwrap_or_default());
        if ref_id.is_empty() {
            continue;
        }
        let name = sanitize_for_xml(a.name.as_deref().unwrap_or("attachment"));
        let content_type = sanitize_for_xml(
            a.content_type
                .as_deref()
                .unwrap_or("application/octet-stream"),
        );
        let size = a.size.unwrap_or(0);
        let _ = write!(
            out,
            "<AirSyncBase:Attachment><AirSyncBase:DisplayName>{}</AirSyncBase:DisplayName><AirSyncBase:FileReference>{}</AirSyncBase:FileReference><AirSyncBase:Method>1</AirSyncBase:Method><AirSyncBase:Content-type>{}</AirSyncBase:Content-type><AirSyncBase:EstimatedDataSize>{}</AirSyncBase:EstimatedDataSize></AirSyncBase:Attachment>",
            xml_escape(&name),
            xml_escape(&ref_id),
            xml_escape(&content_type),
            size,
        );
    }
    if out.is_empty() {
        String::new()
    } else {
        format!("<AirSyncBase:Attachments>{}</AirSyncBase:Attachments>", out)
    }
}

/// Send an email on behalf of a user.
///
/// Prefers JMAP EmailSubmission/set (RFC 8621 §2.7) when available,
/// falling back to SMTP when JMAP submission is not configured.
/// Used by both EWS SendItem/CreateItem and EAS SendMail.
pub async fn send_email(
    state: &Arc<AppState>,
    msg: &EwsMessage,
    username: &str,
    password: &SecretString,
) -> anyhow::Result<String> {
    // When the client supplied a Message-ID (e.g. EAS SendMail carrying
    // pre-composed MIME), prefer the SMTP path: RFC 8621 §2.7/§5.3 do not
    // allow EmailSubmission/set to carry a client-chosen Message-ID, so the
    // JMAP pipeline would silently replace it and break references that
    // already point at the client-supplied ID. SMTP passes the header
    // through unchanged.
    let must_preserve_message_id = msg.message_id.is_some();
    if must_preserve_message_id && state.smtp_client.is_some() {
        match send_email_smtp(state, msg, username, password).await {
            Ok(id) => return Ok(id),
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "SMTP send failed for message with client-supplied Message-ID; falling back to JMAP (Message-ID will be regenerated per RFC 8621 §5.3)"
                );
            }
        }
    }

    // Prefer JMAP EmailSubmission when available
    if let Some(jmap) = &state.jmap_client {
        match send_email_jmap(state, jmap, msg, username, password).await {
            Ok(id) => return Ok(id),
            Err(e)
                if e.downcast_ref::<crate::jmap::SubmissionUnconfirmed>()
                    .is_some() =>
            {
                // The submission outcome is UNKNOWN: the message may already be
                // on its way, so an SMTP retry could deliver it twice. Report the
                // failure and let the client retry the send instead.
                tracing::error!(
                    error = %e,
                    "JMAP submission is unconfirmed; not retrying over SMTP"
                );
                return Err(e);
            }
            Err(e)
                if e.downcast_ref::<crate::jmap::FromAddressNotPermitted>()
                    .is_some()
                    || e.downcast_ref::<crate::jmap::MessageTooLarge>().is_some() =>
            {
                // A `From` that is not the account's identity is rejected by
                // the submission SERVER and by SMTP alike; a message over the
                // backend's size cap is likewise permanent for this transport.
                // Falling back would only burn a connection and change the
                // error, so report the typed failure (AUDIT.md §1/§8).
                tracing::error!(error = %e, "JMAP submission rejected permanently; not retrying over SMTP");
                return Err(e);
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "JMAP EmailSubmission failed, falling back to SMTP"
                );
            }
        }
    }

    // Fallback to SMTP
    send_email_smtp(state, msg, username, password).await
}

/// Map a send failure to an EWS `ResponseCode` ([MS-OXWSCDATA] §2.2.3.28).
///
/// The size and `From` failures are PERMANENT for the message, so they must
/// not be reported as a generic server error the client will retry unchanged
/// (AUDIT.md §8).
pub fn ews_send_error(e: &anyhow::Error) -> (&'static str, &'static str) {
    if e.downcast_ref::<crate::jmap::MessageTooLarge>().is_some() {
        (
            "ErrorMessageSizeExceeded",
            "The message exceeds the maximum permitted size",
        )
    } else if e
        .downcast_ref::<crate::jmap::FromAddressNotPermitted>()
        .is_some()
    {
        (
            "ErrorSendAsDenied",
            "The From address is not permitted for this account",
        )
    } else if e
        .downcast_ref::<crate::jmap::SubmissionUnconfirmed>()
        .is_some()
    {
        (
            "ErrorServerBusy",
            "The message may already have been sent; retry later",
        )
    } else {
        ("ErrorInternalServerError", "Failed to send email message")
    }
}

/// Send an email via JMAP EmailSubmission/set (RFC 8621 §2.7).
async fn send_email_jmap(
    state: &Arc<AppState>,
    jmap: &Arc<crate::jmap::JmapClient>,
    msg: &EwsMessage,
    username: &str,
    password: &SecretString,
) -> anyhow::Result<String> {
    let account_id = jmap.get_account_id(username, password).await?;

    let from = if msg.from.is_empty() {
        format!(
            "{}@{}",
            username.split('@').next().unwrap_or(username),
            state.cfg.mail_domain
        )
    } else {
        msg.from.clone()
    };

    let html_body = if msg.body_type.eq_ignore_ascii_case("HTML") {
        Some(msg.body.as_str())
    } else {
        msg.html_body.as_deref()
    };

    let in_reply_to: Vec<String> = msg
        .in_reply_to
        .as_deref()
        .map(|s| {
            s.split_whitespace()
                .map(|id| id.trim_matches(|c| c == '<' || c == '>').to_string())
                .filter(|id| !id.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let references: Vec<String> = msg
        .references
        .as_deref()
        .map(|s| {
            s.split_whitespace()
                .map(|id| id.trim_matches(|c| c == '<' || c == '>').to_string())
                .filter(|id| !id.is_empty())
                .collect()
        })
        .unwrap_or_default();

    let email_id = jmap
        .submit_email(crate::jmap::SubmitEmailParams {
            account_id: &account_id,
            from: &from,
            to: &msg.to_recipients,
            cc: &msg.cc_recipients,
            bcc: &msg.bcc_recipients,
            subject: &msg.subject,
            text_body: &msg.body,
            html_body,
            in_reply_to: if in_reply_to.is_empty() {
                None
            } else {
                Some(in_reply_to.as_slice())
            },
            references: if references.is_empty() {
                None
            } else {
                Some(references.as_slice())
            },
            username,
            password,
        })
        .await?;

    info!(
        target: "email",
        from = %from,
        to_count = msg.to_recipients.len(),
        subject_len = msg.subject.len(),
        email_id = %email_id,
        "Email sent via JMAP EmailSubmission"
    );

    Ok(email_id)
}

/// Save an email draft via JMAP Email/set.
///
/// Creates the message in the Drafts mailbox and stores the server_id mapping
/// in the local database. This is used for CreateItem with MessageDisposition
/// "SaveOnly" or "SendAndSaveCopy" (draft portion).
///
/// Returns the created server_id and change_key on success.
pub async fn save_draft_via_jmap(
    state: &Arc<AppState>,
    jmap: &Arc<crate::jmap::JmapClient>,
    msg: &EwsMessage,
    account_id: &str,
    username: &str,
    password: &SecretString,
) -> anyhow::Result<(String, String)> {
    // Ensure the draft is placed in the Drafts mailbox.
    let draft_mailbox_ids = jmap
        .get_mailbox_ids_for_role(account_id, "drafts", username, password)
        .await
        .unwrap_or_else(|_| vec!["drafts".to_string()]);

    if draft_mailbox_ids.is_empty() {
        return Err(anyhow!("No Drafts mailbox found"));
    }

    // Build the email object for the draft.
    // Note: For drafts, we store the full MIME content to preserve formatting.
    // The JMAP server will parse and store the email normally.
    let mut email_obj = json!({
        "mailboxIds": {},
    });

    // Set mailboxIds to Drafts
    for mb_id in &draft_mailbox_ids {
        email_obj["mailboxIds"][mb_id] = json!(true);
    }

    // Set From header
    let from = if msg.from.is_empty() {
        format!(
            "{}@{}",
            username.split('@').next().unwrap_or(username),
            state.cfg.mail_domain
        )
    } else {
        msg.from.clone()
    };
    email_obj["from"] = json!([{ "email": from }]);

    // Recipients
    if !msg.to_recipients.is_empty() {
        email_obj["to"] = json!(
            msg.to_recipients
                .iter()
                .map(|addr| json!({ "email": addr }))
                .collect::<Vec<_>>()
        );
    }
    if !msg.cc_recipients.is_empty() {
        email_obj["cc"] = json!(
            msg.cc_recipients
                .iter()
                .map(|addr| json!({ "email": addr }))
                .collect::<Vec<_>>()
        );
    }
    if !msg.bcc_recipients.is_empty() {
        email_obj["bcc"] = json!(
            msg.bcc_recipients
                .iter()
                .map(|addr| json!({ "email": addr }))
                .collect::<Vec<_>>()
        );
    }

    // Subject
    if !msg.subject.is_empty() {
        email_obj["subject"] = json!(msg.subject);
    }

    // Body: Construct bodyValues and textBody/htmlBody per RFC 8621 §4.1.4
    let is_html = msg.body_type.eq_ignore_ascii_case("HTML");
    let mut body_values = json!({
        "text": {
            "value": msg.body,
            "type": "text/plain",
            "charset": "utf-8",
            "isEncodingProblem": false,
            "isTruncated": false,
        }
    });
    if is_html {
        body_values["html"] = json!({
            "value": msg.body,
            "type": "text/html",
            "charset": "utf-8",
            "isEncodingProblem": false,
            "isTruncated": false,
        });
    }
    email_obj["bodyValues"] = body_values;
    email_obj["textBody"] = json!([{ "partId": "text", "type": "text/plain" }]);
    if is_html {
        email_obj["htmlBody"] = json!([{ "partId": "html", "type": "text/html" }]);
    }

    // Add keywords if present (like Draft)
    // We could set "draft" keyword, but JMAP may auto-set based on mailbox.
    // Let's not force it; the server may set it automatically for Drafts mailbox.

    let mut method_calls = vec![(
        "Email/set",
        json!({
            "accountId": account_id,
            "create": {
                "draft0": email_obj,
            },
        }),
        "cs0",
    )];

    // Also optionally fetch the created ID
    method_calls.push((
        "Email/get",
        json!({
            "accountId": account_id,
            "ids": ["#draft0"],
        }),
        "cg0",
    ));

    let session = jmap.get_session(username, password).await?;
    let api_url = session.api_url.as_str();

    let response = jmap
        .api_call(
            api_url,
            &["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
            method_calls,
            username,
            password,
        )
        .await?;

    let mut created_id: Option<String> = None;
    for (method, data, _) in response.method_responses {
        if method == "Email/set" {
            if let Some(created) = data.get("created").and_then(|v| v.as_object())
                && let Some(id) = created
                    .get("draft0")
                    .and_then(|v| v.get("id"))
                    .and_then(|v| v.as_str())
            {
                created_id = Some(id.to_string());
            }
        } else if method == "Email/get" {
            // We could extract more data if needed
        }
    }

    let jmap_id = created_id.ok_or_else(|| anyhow!("Failed to create draft via JMAP"))?;

    // Store mapping in local database
    let server_id = format!("em-{}", jmap_id);
    let owner = crate::util::normalize_email(username);

    // Insert into item_map if not exists; updates are idempotent.
    // Use the resource_href as jmap_id, and store uid if available (none for drafts).
    sqlx::query(
        r#"
        INSERT OR REPLACE INTO item_map (owner, server_id, resource_href, uid, caldav_href, etag, updated_at)
        VALUES (?, ?, ?, ?, ?, ?, datetime('now'))
        "#,
    )
    .bind(owner.as_ref())
    .bind(&server_id)
    .bind(&jmap_id)
    .bind::<Option<&str>>(None) // uid not available for drafts
    .bind::<Option<&str>>(None) // caldav_href not used for email
    .bind::<Option<&str>>(None) // etag not used for email (JMAP state-based)
    .execute(state.storage.pool())
    .await?;

    info!(
        target: "email",
        %server_id,
        %jmap_id,
        %owner,
        "Draft saved via JMAP"
    );

    // Return server_id and change_key (change_key == server_id for email)
    Ok((server_id.clone(), server_id))
}

/// Move an email to a different folder via JMAP Email/set.
///
/// This implements MoveItem by updating the email's mailboxIds.
/// `server_id` is the gateway's server ID (em-<jmap_id>).
/// `target_folder` is the distinguished folder name (e.g., "inbox", "sent", "drafts", "trash").
/// `source_mailbox_id` is the mailbox the item is being moved OUT of, when the
/// caller knows it (see [`move_email_to_mailbox_via_jmap`]).
#[allow(clippy::too_many_arguments)]
pub async fn move_email_via_jmap(
    state: &Arc<AppState>,
    jmap: &Arc<crate::jmap::JmapClient>,
    account_id: &str,
    server_id: &str,
    target_folder: &str,
    source_mailbox_id: Option<&str>,
    username: &str,
    password: &SecretString,
) -> anyhow::Result<String> {
    // Resolve the destination ROLE to its concrete JMAP mailbox id, then reuse
    // the mailbox-scoped move so that logic lives in one place.
    let target_mailbox_ids = jmap
        .get_mailbox_ids_for_role(account_id, target_folder, username, password)
        .await?;
    let Some(target_mb_id) = target_mailbox_ids.into_iter().next() else {
        return Err(anyhow!("Target folder '{}' not found", target_folder));
    };
    move_email_to_mailbox_via_jmap(
        state,
        jmap,
        account_id,
        server_id,
        &target_mb_id,
        source_mailbox_id,
        username,
        password,
    )
    .await
}

/// Move an email to a concrete JMAP mailbox id via `Email/set`.
///
/// Used for user-created folders whose EAS ServerId *is* the JMAP mailbox id
/// (they have no JMAP role, so role resolution cannot find them).
/// `server_id` is the gateway's server ID (em-<jmap_id>).
///
/// A MOVE, not a re-file: `mailboxIds` is REPLACED wholesale by the JMAP
/// `Email/set` update (RFC 8621 §4.6 — a full property value replaces the set;
/// Stalwart implements it as `set_mailboxes`), so the patch is the current
/// memberships MINUS `source_mailbox_id` PLUS the destination. Omitting the
/// removal would leave the message in the folder the client moved it out of.
/// `source_mailbox_id == None` means the caller does not know the source (EWS
/// `MoveItem` carries only the destination), so the move replaces the whole set
/// — Exchange folders are single-membership. With a KNOWN source the move fails
/// closed when the read omits `mailboxIds` or no longer shows that membership:
/// the replacement would otherwise drop memberships it could not see.
///
/// Returns the (unchanged) server ID of the moved message.
#[allow(clippy::too_many_arguments)]
pub async fn move_email_to_mailbox_via_jmap(
    _state: &Arc<AppState>,
    jmap: &Arc<crate::jmap::JmapClient>,
    account_id: &str,
    server_id: &str,
    target_mb_id: &str,
    source_mailbox_id: Option<&str>,
    username: &str,
    password: &SecretString,
) -> anyhow::Result<String> {
    // Extract the JMAP ID from the server_id
    let jmap_id = match crate::email::jmap_id_from_email_server_id(server_id) {
        Some(id) => id.to_string(),
        None => return Err(anyhow!("Invalid server ID format: {}", server_id)),
    };

    // Read the email's current mailboxIds so we can drop the source membership
    // and preserve every unrelated one.
    let Some(email) = jmap
        .get_email(account_id, &jmap_id, username, password, false)
        .await?
    else {
        return Err(anyhow!("Email not found for JMAP id {jmap_id}"));
    };
    let current_mailboxes: Option<&HashMap<String, bool>> = email.mailbox_ids.as_ref();

    // A known-source move is expressed as a FULL replacement of `mailboxIds`
    // (RFC 8621 §4.6), built by dropping the source and keeping every other
    // membership. Without the current set that patch would contain only the
    // destination, silently removing the message from every unrelated folder
    // (e.g. a project mailbox). Fail closed: the caller answers a retryable
    // error and the message keeps its memberships.
    if source_mailbox_id.is_some() && current_mailboxes.is_none() {
        return Err(anyhow!(
            "Email/get returned no mailboxIds for JMAP id {jmap_id}; refusing a move that would replace unknown memberships"
        ));
    }

    // The source membership must be visible in THIS read — the same read the
    // replacement is built from. If the message already left the source (a
    // concurrent move), the request is stale: reporting success would move it
    // out of a folder it no longer belongs to.
    if let (Some(ids), Some(src)) = (current_mailboxes, source_mailbox_id)
        && !ids.get(src).copied().unwrap_or(false)
    {
        return Err(anyhow!(
            "Email {jmap_id} is no longer a member of the source mailbox {src}; stale move"
        ));
    }

    // Already at the destination and no longer in the source: nothing to write.
    if let Some(ids) = current_mailboxes {
        let in_target = ids.get(target_mb_id).copied().unwrap_or(false);
        let in_source = source_mailbox_id
            .and_then(|src| ids.get(src).copied())
            .unwrap_or(false);
        let only_target = ids.len() == 1 && in_target;
        if in_target && !in_source && (source_mailbox_id.is_some() || only_target) {
            return Ok(server_id.to_string());
        }
    }

    // A KNOWN-source move is written as an RFC 8621 §4.5 per-key patch
    // (`mailboxIds/<src>: null`, `mailboxIds/<dst>: true`). Unlike a full
    // `mailboxIds` REPLACEMENT built from the read above, the patch cannot
    // clobber a concurrent edit to an UNRELATED membership: it names exactly
    // the two keys it changes, so no read-modify-write window (and no
    // `ifInState` + retry loop) is needed.
    // Two DIFFERENT request shapes (RFC 8621 §4.6):
    //  * a known source is a per-key PATCH (`mailboxIds/<src>: null`,
    //    `mailboxIds/<dst>: true`) that names exactly the two memberships it
    //    changes;
    //  * no source is a full `mailboxIds` REPLACEMENT (a whole-value object)
    //    that drops every unrelated membership, per Exchange single-folder
    //    semantics. The replacement MUST be nested under `mailboxIds` — top
    //    level keys would be written as unrelated Email properties.
    let patch = match source_mailbox_id {
        Some(src) => {
            let mut mailbox_ids_patch = serde_json::Map::new();
            mailbox_ids_patch.insert(format!("mailboxIds/{src}"), serde_json::Value::Null);
            mailbox_ids_patch.insert(
                format!("mailboxIds/{target_mb_id}"),
                serde_json::Value::Bool(true),
            );
            serde_json::Value::Object(mailbox_ids_patch)
        }
        None => serde_json::json!({
            "mailboxIds": { (target_mb_id): true },
        }),
    };

    // Clone jmap_id: the `json!` macro below moves it into the `Value`,
    // but we still need it afterward to verify the `updated` collection.
    let jmap_id_check = jmap_id.clone();

    let outcome = jmap
        .update_email_checked(
            account_id,
            &json!({
                (jmap_id): patch,
            }),
            username,
            password,
        )
        .await?;

    // A confirmed move requires the Email/set response's `updated` collection
    // to contain the extracted JMAP email id. A `notUpdated` rejection (e.g.
    // a move to a forbidden destination) leaves the message in its original
    // mailbox and must surface as an error, not a silent success.
    if !outcome.updated.iter().any(|id| id == &jmap_id_check) {
        return Err(anyhow!(
            "Email/set did not confirm move for JMAP email id {jmap_id_check}"
        ));
    }

    // Return a new change key; could be same as server_id for simplicity
    Ok(server_id.to_string())
}

/// The `Message-ID` header value of a raw MIME message (angle brackets kept),
/// or `None` when the message carries no usable one. A client retry re-sends
/// the SAME MIME bytes, so this value identifies the earlier attempt.
pub fn mime_message_id(mime: &[u8]) -> Option<String> {
    let parsed = mail_parser::MessageParser::default().parse(mime)?;
    parsed
        .message_id()
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty())
}

/// Whether an earlier SendMail attempt with this `Message-ID` actually reached
/// the backend: the Sent copy the gateway imports on success is the evidence.
/// `Ok(false)` means no copy was found (a resend is safe); an `Err` means the
/// check could not be made and the caller must NOT resend yet.
pub async fn reconcile_sent_copy(
    state: &Arc<AppState>,
    username: &str,
    password: &SecretString,
    message_id: &str,
) -> anyhow::Result<bool> {
    let Some(jmap) = state.jmap_client.as_ref() else {
        return Err(anyhow!("no JMAP client to reconcile a SendMail retry"));
    };
    let account_id = jmap.get_account_id(username, password).await?;
    let sent = jmap
        .get_mailbox_ids_for_role(&account_id, "sent", username, password)
        .await?;
    let Some(sent_id) = sent.first() else {
        return Err(anyhow!("no Sent mailbox to reconcile a SendMail retry"));
    };
    let found = jmap
        .sent_copy_by_message_id(&account_id, sent_id, message_id, username, password)
        .await?;
    match found {
        // No evidence of an earlier delivery: a resend is safe.
        crate::jmap::SentCopyMatch::None => Ok(false),
        // `Unconfirmed` = a candidate matched but exposed no Message-ID;
        // treating it as delivered is the documented conservative choice (a
        // duplicate Sent copy is worse than a missing duplicate).
        crate::jmap::SentCopyMatch::Exact(_) | crate::jmap::SentCopyMatch::Unconfirmed => Ok(true),
        // Cap exhaustion is NOT evidence of delivery: every readable candidate
        // carried a different Message-ID. Return an error so the ClientId stays
        // pending instead of telling the client the message was already sent.
        crate::jmap::SentCopyMatch::Capped => Err(anyhow!(
            "Sent-copy Message-ID scan hit its page cap without an exact match; \
             the earlier attempt is unconfirmed"
        )),
    }
}

/// Copy an email to another folder by re-importing its raw blob through JMAP
/// `Email/import` (RFC 8621 §4.8) — see [`JmapClient::copy_email`], which reads
/// the source `blobId` with `Email/get` and creates a new message from it.
///
/// `Email/set` with `copyFrom` is deliberately NOT used: it cannot express a
/// same-account copy under the capability the gateway negotiates, and a
/// `mailboxIds` patch would MOVE the original instead of copying it.
///
/// A copy is a NEW message in the destination; the source keeps its own
/// mailbox membership. Returns the gateway ServerId of the COPY.
/// `server_id` is the gateway's server ID (em-<jmap_id>) of the source.
/// `dest_folder` is the distinguished folder name (e.g., "inbox", "sent", "drafts", "trash").
pub async fn copy_email_via_jmap(
    _state: &Arc<AppState>,
    jmap: &Arc<crate::jmap::JmapClient>,
    account_id: &str,
    server_id: &str,
    dest_folder: &str,
    username: &str,
    password: &SecretString,
) -> anyhow::Result<String> {
    // Extract the JMAP ID from the server_id
    let jmap_id = match crate::email::jmap_id_from_email_server_id(server_id) {
        Some(id) => id.to_string(),
        None => return Err(anyhow!("Invalid server ID format: {}", server_id)),
    };

    // Get the mailbox ID for the destination folder role
    let dest_mailbox_ids = jmap
        .get_mailbox_ids_for_role(account_id, dest_folder, username, password)
        .await?;

    if dest_mailbox_ids.is_empty() {
        return Err(anyhow!("Destination folder '{}' not found", dest_folder));
    }

    // Use first mailbox ID for simplicity
    let dest_mb_ids = vec![dest_mailbox_ids[0].clone()];

    // EWS CopyItem must create a NEW item in the destination and leave the
    // source untouched. Adding the destination mailbox to the source's
    // `mailboxIds` (the previous behavior) moved/re-filed the original message
    // and returned its own id as if it were the copy.
    let new_id = jmap
        .copy_email(account_id, &jmap_id, &dest_mb_ids, username, password)
        .await?;
    Ok(email_server_id_from_jmap_id(&new_id))
}

/// Send an email via SMTP on behalf of a user.
///
/// Used as fallback when JMAP submission is unavailable.
pub async fn send_email_smtp(
    state: &Arc<AppState>,
    msg: &EwsMessage,
    username: &str,
    password: &SecretString,
) -> anyhow::Result<String> {
    let smtp = state.smtp_client.as_ref().ok_or_else(|| {
        anyhow::anyhow!(
            "Neither JMAP submission nor SMTP is configured; email sending is unavailable"
        )
    })?;

    let from = if msg.from.is_empty() {
        format!(
            "{}@{}",
            username.split('@').next().unwrap_or(username),
            state.cfg.mail_domain
        )
    } else {
        msg.from.clone()
    };

    let html_body = if msg.body_type.eq_ignore_ascii_case("HTML") {
        Some(msg.body.as_str())
    } else {
        msg.html_body.as_deref()
    };

    let params = crate::smtp::SendEmailParams {
        from: &from,
        to: msg.to_recipients.clone(),
        cc: msg.cc_recipients.clone(),
        bcc: msg.bcc_recipients.clone(),
        subject: &msg.subject,
        text_body: &msg.body,
        html_body,
        in_reply_to: msg.in_reply_to.as_deref(),
        references: msg.references.as_deref(),
        message_id: msg.message_id.as_deref(),
        username,
        password,
    };

    let result = smtp.send_email(params).await?;

    info!(
        target: "email",
        from = %from,
        to_count = msg.to_recipients.len(),
        subject_len = msg.subject.len(),
        message_id = %result.message_id,
        "Email sent via SMTP"
    );

    Ok(result.message_id)
}

/// Parameters for fetching a page of emails from JMAP for a mailbox role.
///
/// Bundles the page window, credentials, and an optional pre-translated search
/// filter so the function signature stays small while still supporting EWS
/// `QueryString`/`Restriction` search.
pub struct FetchEmailsParams<'a> {
    pub account_id: &'a str,
    pub mailbox_role: &'a str,
    pub position: u64,
    pub limit: u64,
    pub username: &'a str,
    pub password: &'a SecretString,
    /// Optional JMAP Email/query filter (already translated from an EWS
    /// `QueryString`/`Restriction` by `crate::ews_search`). When `Some`, it is
    /// combined with the mandatory `inMailbox` condition under a top-level
    /// `AND` operator, so a mailbox-scoped search never leaks results from
    /// other mailboxes.
    pub search_filter: Option<serde_json::Value>,
    /// Optional concrete JMAP mailbox id that overrides role resolution.
    ///
    /// User-created mail folders have no JMAP role, so their EAS ServerId *is*
    /// the JMAP mailbox id and role lookup cannot find them. When set, this id
    /// scopes the `Email/query` directly and `mailbox_role` is only a label.
    pub mailbox_id: Option<&'a str>,
    /// RFC 8620 §5.5 query `anchor`: the id the window starts from. Used by
    /// the EAS initial-sync continuation so a message deleted during paging
    /// cannot shift the tail below a stale numeric `position` and be skipped.
    /// `None` uses numeric `position` paging.
    pub anchor: Option<&'a str>,
    /// RFC 8620 §5.5 `anchorOffset` (only meaningful with `anchor`). `0`
    /// includes the anchor; `1` starts the window immediately after it.
    pub anchor_offset: i32,
}

/// Fetch emails from JMAP for a specific folder.
///
/// Used by EWS FindItem/GetItem and EAS Sync for email folders.
/// Returns the full [`EmailListResult`] including the Email data type `state`
/// token for subsequent `Email/changes` calls.
pub async fn fetch_emails_jmap(
    state: &Arc<AppState>,
    params: &FetchEmailsParams<'_>,
) -> anyhow::Result<crate::jmap::EmailListResult> {
    let account_id = params.account_id;
    let mailbox_role = params.mailbox_role;
    let username = params.username;
    let password = params.password;
    let explicit_mailbox = params.mailbox_id;
    let jmap = state
        .jmap_client
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("JMAP is not configured; email reading is unavailable"))?;

    // A concrete mailbox id (a user-created folder whose EAS ServerId is the
    // JMAP mailbox id) bypasses role resolution entirely: such folders have no
    // JMAP role, and role lookup would return the wrong (or no) mailbox.
    if let Some(mb) = explicit_mailbox {
        return fetch_emails_in_mailbox(jmap, params, mb).await;
    }

    // Map mailbox role to JMAP filter.
    // "outbox" returns empty result — JMAP has no outbox role; outbound email
    // is handled via EmailSubmission/set. Return early with empty result.
    let mailbox_role_lower = mailbox_role.to_lowercase();
    if mailbox_role_lower == "outbox" {
        return Ok(crate::jmap::EmailListResult::empty());
    }

    // Normalize role to JMAP standard role name
    let normalized_role = match mailbox_role_lower.as_str() {
        "inbox" => "inbox",
        "sentitems" | "sent" => "sent",
        "drafts" | "draft" => "drafts",
        "junkemail" | "junk" => "junk",
        "deleteditems" | "trash" => "trash",
        "outbox" => {
            return Ok(crate::jmap::EmailListResult::empty());
        }
        _ => {
            tracing::warn!(role = %mailbox_role, "Unrecognised mailbox role; returning empty email list");
            return Ok(crate::jmap::EmailListResult::empty());
        }
    };

    // Fetch the mailbox ID(s) for the requested role using Mailbox/query.
    // Use the standard 'inMailbox' filter (not 'inMailboxRole') for maximum
    // compatibility across JMAP servers.
    match jmap
        .get_mailbox_ids_for_role(account_id, normalized_role, username, password)
        .await
    {
        Ok(mailbox_ids) if !mailbox_ids.is_empty() => {
            // RFC 8621 §4.3.1: "inMailbox" filter must be a single mailbox ID (String).
            // get_mailbox_ids_for_role returns a Vec for flexibility, but in practice
            // each role maps to exactly one mailbox. Use the first ID.
            if mailbox_ids.len() > 1 {
                tracing::warn!(
                    role = %normalized_role,
                    count = mailbox_ids.len(),
                    "Multiple mailbox IDs found for role; using first"
                );
            }
            // Resolve the role to its concrete mailbox id, then reuse the
            // mailbox-scoped query (inMailbox + search combination) so that
            // logic lives in one place.
            fetch_emails_in_mailbox(jmap, params, &mailbox_ids[0]).await
        }
        Ok(_) => {
            // No mailbox for that role — return empty result.
            tracing::info!(role = %normalized_role, "No mailbox found for role; returning empty email list");
            Ok(crate::jmap::EmailListResult::empty())
        }
        Err(e) => {
            // A transient `Mailbox/query` failure must NOT be flattened to an
            // empty result: it is indistinguishable from a genuinely empty
            // mailbox, so the EAS/EWS initial sync would complete with no emails
            // and no query state and the folder would be skipped until a manual
            // re-prime. Propagate so the caller answers a retryable Status 5
            // with the sync token untouched.
            tracing::warn!(error = %e, role = %normalized_role, "Failed to fetch mailbox IDs for role; failing closed");
            Err(e)
        }
    }
}

/// Query a concrete JMAP mailbox id (used for user-created folders, whose EAS
/// ServerId *is* the mailbox id and which have no JMAP role).
async fn fetch_emails_in_mailbox(
    jmap: &Arc<crate::jmap::JmapClient>,
    params: &FetchEmailsParams<'_>,
    mailbox_id: &str,
) -> anyhow::Result<crate::jmap::EmailListResult> {
    let in_mailbox = serde_json::json!({ "inMailbox": mailbox_id });
    let filter = match params.search_filter.as_ref() {
        Some(search) => {
            crate::ews_search::combine_with_in_mailbox(mailbox_id, Some(search.clone()))
                .unwrap_or(in_mailbox)
        }
        None => in_mailbox,
    };
    jmap.query_emails(crate::jmap::QueryEmailsParams {
        account_id: params.account_id,
        filter: Some(filter),
        sort: None,
        position: params.position,
        limit: params.limit,
        anchor: params.anchor,
        anchor_offset: params.anchor_offset,
        username: params.username,
        password: params.password,
    })
    .await
}

/// EAS folder type constants per MS-ASCMD §2.2.3.186.3.
/// These map to the Type element in FolderSync responses.
pub mod eas_folder_type {
    pub const CALENDAR: u8 = 8;
    pub const CONTACTS: u8 = 9;
    pub const EMAIL: u8 = 2; // Alias for INBOX
    pub const TASKS: u8 = 7;
    pub const NOTES: u8 = 10;
    pub const JOURNAL: u8 = 11;
    // Specific email folder types per MS-ASCMD §2.2.3.186.3
    pub const INBOX: u8 = 2; // Default Inbox folder
    pub const DRAFTS: u8 = 3; // Default Drafts folder
    pub const DELETED_ITEMS: u8 = 4; // Default Deleted Items folder
    pub const SENT_ITEMS: u8 = 5; // Default Sent Items folder
    pub const OUTBOX: u8 = 6; // Default Outbox folder
    // No dedicated Junk Email type in the spec — use 12 (User-created Mail folder)
    pub const JUNK_EMAIL: u8 = 12; // User-created Mail folder
}

/// Map an EAS CollectionId to the JMAP mailbox role used for filtering.
///
/// Returns `None` for the Outbox (CollectionId "6") and any unrecognised
/// CollectionId because JMAP has no outbox role and unknown IDs have no
/// JMAP mailbox mapping. Returning `None` signals the caller to return an
/// empty result rather than querying all mailboxes.
pub fn eas_collection_id_to_mailbox_role(collection_id: &str) -> Option<&'static str> {
    match collection_id {
        "2" => Some("inbox"),
        "3" => Some("drafts"),
        "4" => Some("trash"),
        "5" => Some("sent"),
        "6" => None, // Outbox — no JMAP equivalent; handled via EmailSubmission
        "12" => Some("junk"),
        _ => {
            tracing::warn!(
                collection_id,
                "Unrecognised EAS CollectionId; returning empty"
            );
            None
        }
    }
}

/// Returns true if the EAS CollectionId refers to an email folder.
///
/// Checks the known email CollectionIds directly so valid non-email folders (for
/// example, Calendar CollectionId "1") do not pass through the mailbox-role
/// mapper and emit unknown-ID warning logs. Used to route Sync requests when
/// `<Class>` is absent from the request.
pub fn is_eas_email_collection_id(collection_id: &str) -> bool {
    matches!(collection_id, "2" | "3" | "4" | "5" | "6" | "12")
}

/// EAS FolderSync folder entries for email folders.
///
/// Per MS-ASCON §2.2.3.41.1, the Type element indicates the content class.
/// These folders are returned alongside the Calendar folder in FolderSync.
pub fn eas_email_folders_xml() -> String {
    [
        ("2", "0", "Inbox", eas_folder_type::INBOX),
        ("3", "0", "Drafts", eas_folder_type::DRAFTS),
        ("4", "0", "Deleted Items", eas_folder_type::DELETED_ITEMS),
        ("5", "0", "Sent Items", eas_folder_type::SENT_ITEMS),
        ("6", "0", "Outbox", eas_folder_type::OUTBOX),
        ("12", "0", "Junk Email", eas_folder_type::JUNK_EMAIL),
    ]
    .iter()
    .map(|(id, parent_id, display_name, folder_type)| {
        format!(
            r#"<Add><ServerId>{}</ServerId><ParentId>{}</ParentId><DisplayName>{}</DisplayName><Type>{}</Type></Add>"#,
            id, parent_id, display_name, folder_type
        )
    })
    .collect()
}

/// Parse EAS SendMail request to extract MIME message and recipients.
///
/// Per MS-ASCMD §2.2.1.17, SendMail contains a ClientId and either
/// a MIME message or individual email elements.
pub fn parse_eas_sendmail(xml: &str) -> Option<EasSendMailRequest> {
    // Raw-XML SendMail bodies are never WBXML-decoded, so a client may send the
    // whole document namespace-qualified: every lookup below matches by LOCAL
    // name first, with the literal helper as a fallback for malformed markup.
    //
    // ONE index for all five fields: this is the largest body the gateway
    // accepts (a `Mime` element can be tens of MiB), and the per-tag helpers
    // restarted at the top of the document for each field — so a SendMail
    // without CollectionId/ItemId tokenised the whole MIME blob twice more,
    // once per absent field. The index also never materialises the MIME text
    // unless `Mime`/`MIMEData` is actually read.
    let fields = crate::xml_fields::RequestFields::parse(xml);
    let client_id = fields
        .first_outer("ClientId")
        .or_else(|| fields.first(b"ClientId"));
    // `Mime` is the [MS-ASCMD] §2.2.3.109 element; `MIMEData` is the legacy
    // name older clients still send. Match either by LOCAL name so a
    // namespace-qualified raw-XML body is parsed too, and keep the literal
    // helpers as a fallback for malformed markup.
    let mime_data = fields
        .first_outer("MIMEData")
        .or_else(|| fields.first_outer("Mime"))
        .or_else(|| fields.first(b"MIMEData"))
        .or_else(|| fields.first(b"Mime"));
    let save_in_sent = xml.contains("<SaveInSentItems") || xml.contains(":SaveInSentItems");
    // Per MS-ASCMD §2.2.1.19/20, SmartReply and SmartForward reference the
    // original message via CollectionId + ItemId so the gateway can wire
    // In-Reply-To/References threading headers.
    // MS-ASCMD §2.2.1.19/20: EAS 14.x clients name the source folder tag
    // `airsync:CollectionId`; older clients use `FolderId`. Accept both.
    let collection_id = fields
        .first_outer("CollectionId")
        .or_else(|| fields.first_outer("FolderId"))
        .or_else(|| fields.first(b"CollectionId"))
        .or_else(|| fields.first(b"FolderId"));
    let item_id = fields
        .first_outer("ItemId")
        .or_else(|| fields.first(b"ItemId"));

    Some(EasSendMailRequest {
        client_id,
        mime_data,
        save_in_sent,
        collection_id,
        item_id,
    })
}

/// A client-originated Email-class Sync command ([MS-ASCMD] §2.2.3.11.2,
/// [MS-ASEMAIL] §3.2.5.4).
///
/// Only the flag/read/delete families that both target clients actually send
/// from a Sync request are modelled; an Email `<Add>` (draft upload) is
/// handled by the ComposeMail command path, not Sync.
#[derive(Clone, Debug)]
pub enum EasEmailMutation {
    /// `<Change><ServerId>..</ServerId><ApplicationData>..</ApplicationData>`.
    /// Carries the raw ApplicationData XML; only the flag-relevant leaves are
    /// interpreted (Read, Flag/Status/FlagType/CompleteTime, Categories).
    Change { server_id: String, app_data: String },
    /// `<Delete><ServerId>..</ServerId></Delete>`. `deletes_as_moves` selects
    /// move-to-Deleted-Items (the spec default) vs. permanent destruction.
    Delete {
        server_id: String,
        deletes_as_moves: bool,
    },
}

/// The flag subset of an Email `<ApplicationData>` block ([MS-ASEMAIL]
/// §3.2.5.4.2, §2.2.2.34).
///
/// Each field is `None` when the corresponding element was absent, which per
/// the spec means "leave unchanged" (the flag block is merged, not replaced).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EasEmailFlagPatch {
    /// `<Email:Read>` 1 = read, 0 = unread.
    pub read: Option<bool>,
    /// `<Email:Flag>` container: `Some(true)` = flagged, `Some(false)` = clear.
    pub flagged: Option<bool>,
    /// `<Email:Status>` inside the Flag block: 1 = complete, 2 = flagged.
    pub flag_status: Option<u8>,
    /// `<Email:FlagType>` (e.g. "Flag for follow up").
    pub flag_type: Option<String>,
    /// `<Email:CompleteTime>` (ISO 8601); when present the flag is complete.
    pub complete_time: Option<String>,
    /// `<Email:Categories><Email:Category>` — the full replacement list.
    pub categories: Option<Vec<String>>,
}

impl EasEmailFlagPatch {
    /// True when no flag-relevant element was present, so the Change carries
    /// nothing the gateway can act on and must be answered with status 6
    /// ([MS-ASCMD] §2.2.3.177.17 "error in client/server conversion").
    pub fn is_empty(&self) -> bool {
        self.read.is_none()
            && self.flagged.is_none()
            && self.flag_status.is_none()
            && self.complete_time.is_none()
            && self.categories.is_none()
    }
}

/// Parse the `<Commands>` block of an Email-class Sync request into the
/// mutations the gateway can apply ([MS-ASCMD] §2.2.3.11.2).
///
/// `deletes_as_moves` is the collection-level `<DeletesAsMoves>` flag
/// ([MS-ASCMD] §2.2.1.21.3); absent means "true" (move to Deleted Items).
pub fn parse_eas_email_mutations(xml: &str, deletes_as_moves: bool) -> Vec<EasEmailMutation> {
    let mut out = Vec::new();
    // In a decoded Sync document the root code page is AirSync, so
    // <Commands>/<Change>/<Delete>/<ServerId>/<ApplicationData> expand
    // UNQUALIFIED while SWITCH_PAGE-reached Email leaves keep their prefix
    // (see the WBXML decode namespace rule). Match the literal AirSync form.
    let commands = match tag_block(xml, b"Commands") {
        Some(c) => c,
        None => return out,
    };
    for block in tag_blocks(&commands, b"Change") {
        let server_id = tag_block(&block, b"ServerId").unwrap_or_default();
        let app_data = tag_block(&block, b"ApplicationData").unwrap_or_default();
        out.push(EasEmailMutation::Change {
            server_id: server_id.trim().to_string(),
            app_data,
        });
    }
    for block in tag_blocks(&commands, b"Delete") {
        let server_id = tag_block(&block, b"ServerId").unwrap_or_default();
        out.push(EasEmailMutation::Delete {
            server_id: server_id.trim().to_string(),
            deletes_as_moves,
        });
    }
    out
}

/// Return the inner content of the first literal `<tag>…</tag>` occurrence.
fn tag_block(xml: &str, tag: &[u8]) -> Option<String> {
    let open = format!("<{}>", String::from_utf8_lossy(tag));
    let close = format!("</{}>", String::from_utf8_lossy(tag));
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)?;
    Some(xml[start..start + end].to_string())
}

/// Return the inner content of every literal `<tag>…</tag>` occurrence.
fn tag_blocks(xml: &str, tag: &[u8]) -> Vec<String> {
    let open = format!("<{}>", String::from_utf8_lossy(tag));
    let close = format!("</{}>", String::from_utf8_lossy(tag));
    let mut blocks = Vec::new();
    let mut pos = 0;
    while let Some(rel) = xml[pos..].find(&open) {
        let start = pos + rel + open.len();
        let Some(rel_end) = xml[start..].find(&close) else {
            break;
        };
        blocks.push(xml[start..start + rel_end].to_string());
        pos = start + rel_end + close.len();
    }
    blocks
}

/// Extract the flag-relevant leaves from a single Change's ApplicationData
/// block ([MS-ASEMAIL] §3.2.5.4.2).
///
/// Depth-aware: `Status` and `FlagType` are only read when they are inside an
/// `<Email:Flag>` container (the Calendar class reuses `Status`/`TimeZone`
/// with different meanings, and an unrelated `Status` must not be mistaken
/// for the flag status).
pub fn parse_eas_email_flag_patch(app_data: &str) -> EasEmailFlagPatch {
    let mut reader = Reader::from_str(app_data);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    let mut patch = EasEmailFlagPatch::default();
    let mut leaf = String::new();
    let mut in_flag = false;
    let mut in_categories = false;
    let mut categories: Vec<String> = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = e.local_name();
                let name = name.as_ref();
                if name == "Flag" {
                    in_flag = true;
                } else if name == "Categories" {
                    in_categories = true;
                }
                leaf.clear();
            }
            Ok(Event::Empty(e)) => {
                let name = e.local_name();
                // `<Flag/>` with no children clears the flag; an empty
                // `<Categories/>` clears the category list.
                match name.as_ref() {
                    "Flag" => patch.flagged = Some(false),
                    "Categories" => patch.categories = Some(Vec::new()),
                    _ => {}
                }
            }
            Ok(Event::Text(t)) => leaf.push_str(t.as_ref()),
            Ok(Event::CData(t)) => leaf.push_str(t.as_ref()),
            Ok(Event::GeneralRef(r)) => {
                leaf.push_str(&crate::util::resolve_xml_reference(r.as_ref()))
            }
            Ok(Event::End(e)) => {
                let name = e.local_name();
                let name = name.as_ref();
                let value = std::mem::take(&mut leaf);
                match name {
                    "Read" => patch.read = Some(value.trim() == "1" || value.trim() == "true"),
                    "Status" if in_flag => {
                        patch.flag_status = value.trim().parse::<u8>().ok();
                        // [MS-ASEMAIL] 3.2.5.4.2: Status 0 (or an empty Flag
                        // node) clears the flag; 1/2 set it.
                        match patch.flag_status {
                            Some(0) => patch.flagged = Some(false),
                            Some(1) | Some(2) => patch.flagged = Some(true),
                            _ => {}
                        }
                    }
                    "FlagType" if in_flag => {
                        let t = value.trim().to_string();
                        if !t.is_empty() {
                            patch.flag_type = Some(t);
                        }
                    }
                    "CompleteTime" if in_flag => {
                        let t = value.trim().to_string();
                        if !t.is_empty() {
                            patch.complete_time = Some(t);
                        }
                    }
                    "Category" if in_categories => {
                        let c = value.trim().to_string();
                        if !c.is_empty() {
                            categories.push(c);
                        }
                    }
                    _ => {}
                }
                if name == "Flag" {
                    in_flag = false;
                } else if name == "Categories" {
                    in_categories = false;
                    patch.categories = Some(std::mem::take(&mut categories));
                }
                leaf.clear();
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    patch
}

/// Outcome of one applied Email-class Sync mutation.
#[derive(Clone, Debug)]
pub enum EasEmailMutationResult {
    Change {
        server_id: String,
        status: &'static str,
    },
    Delete {
        server_id: String,
        status: &'static str,
    },
}

/// Apply the Email-class Sync mutations a client uploaded ([MS-ASEMAIL]
/// §3.2.5.4.2 flag updates, §2.2.3.42.2 Delete).
///
/// Flag changes map to RFC 8621 §4.5 `Email/set` keyword patches
/// (`$seen` / `$flagged` / `$important` / categories); Deletes either move the
/// message to the Deleted Items mailbox (`<DeletesAsMoves/>`, the spec
/// default) or destroy it permanently. Statuses are the per-item Sync codes
/// ([MS-ASCMD] §2.2.3.177.17): 1 success, 6 conversion error, 8 not found.
pub async fn apply_eas_email_mutations(
    jmap: &Arc<crate::jmap::JmapClient>,
    account_id: &str,
    username: &str,
    password: &SecretString,
    source_mailbox_id: Option<&str>,
    xml: &str,
    deletes_as_moves: bool,
) -> anyhow::Result<Vec<EasEmailMutationResult>> {
    let mutations = parse_eas_email_mutations(xml, deletes_as_moves);
    if mutations.is_empty() {
        return Ok(Vec::new());
    }
    // A whole-method `serverFail` is TRANSIENT: it must reach the collection-
    // level retry path, not be answered as a permanent per-item failure (8).
    let mut server_fail = false;

    // Resolve the Deleted Items mailbox lazily (only when a move-style Delete
    // is actually present) so a flag-only Sync never pays for the lookup.
    let mut trash_ids: Option<Vec<String>> = None;
    let mut results = Vec::new();

    for mutation in mutations {
        match mutation {
            EasEmailMutation::Change {
                server_id,
                app_data,
            } => {
                let status = match crate::email::jmap_id_from_email_server_id(&server_id) {
                    Some(jmap_id) if !jmap_id.is_empty() => {
                        apply_email_flag_change(
                            jmap, account_id, jmap_id, &app_data, username, password,
                        )
                        .await
                    }
                    // The ServerId is not one of ours: the client changed an
                    // item the gateway does not back with a JMAP email.
                    _ => "8",
                };
                results.push(EasEmailMutationResult::Change { server_id, status });
            }
            EasEmailMutation::Delete {
                server_id,
                deletes_as_moves,
            } => {
                // An unresolved source collection must NOT be compared with the
                // backend mailbox ids: the raw EAS id ("2" for Inbox) lives in a
                // different identifier space, so the membership check would fail
                // and answer a permanent Status 8 for a live message. Apply no
                // mutation and report a retryable Status 6 instead.
                let Some(collection_id) = source_mailbox_id else {
                    tracing::warn!(
                        target: "eas",
                        server_id = %server_id,
                        "Delete in an unresolved source collection; reporting retryable Status 6"
                    );
                    results.push(EasEmailMutationResult::Delete {
                        server_id,
                        status: "6",
                    });
                    continue;
                };
                let status = match crate::email::jmap_id_from_email_server_id(&server_id) {
                    Some(jmap_id) if !jmap_id.is_empty() => {
                        // [MS-ASEMAIL] §3.2.5.4.2: a Delete addressed to a
                        // collection must target an item that belongs to that
                        // collection's mailbox. Without this check, a stale
                        // <Delete> from collection A for a message that moved
                        // to collection B would remove/destroy it from B.
                        //
                        // The read is the STRICT membership probe: a message
                        // whose `mailboxIds` cannot be decoded is NOT evidence
                        // that it is absent, and answering Status 8 ("Object not
                        // found") for it would make the client drop a live
                        // message from its view. Only a confirmed `notFound` (or
                        // a confirmed non-membership) is Status 8; everything
                        // uncertain is the retryable Status 6.
                        let in_source_mailbox = match jmap
                            .email_mailbox_membership(
                                account_id,
                                jmap_id,
                                collection_id,
                                username,
                                password,
                            )
                            .await
                        {
                            Ok(crate::jmap::EmailMailboxMembership::Member) => true,
                            Ok(crate::jmap::EmailMailboxMembership::NotMember)
                            | Ok(crate::jmap::EmailMailboxMembership::Absent) => false,
                            // A transient backend lookup failure — or a response
                            // that cannot be interpreted — must NOT be reported
                            // as "Object not found" (Status 8): the message may
                            // still exist in the source folder. Report Status 6
                            // and continue the command loop.
                            Err(_) => {
                                tracing::warn!(
                                    target: "eas",
                                    server_id = %server_id,
                                    "Email membership lookup failed; reporting retryable Status 6"
                                );
                                results.push(EasEmailMutationResult::Delete {
                                    server_id,
                                    status: "6",
                                });
                                continue;
                            }
                        };
                        if !in_source_mailbox {
                            "8"
                        } else if deletes_as_moves {
                            if trash_ids.is_none() {
                                trash_ids = jmap
                                    .get_mailbox_ids_for_role(
                                        account_id, "trash", username, password,
                                    )
                                    .await
                                    .ok();
                            }
                            match trash_ids.as_ref().and_then(|v| v.first()) {
                                Some(trash) => {
                                    // RFC 8621 §4.5 per-key patch: a
                                    // Delete-as-move drops ONLY the confirmed
                                    // source membership and adds Trash. The
                                    // every-membership rewrite `move_emails`
                                    // performs would also remove the message
                                    // from unrelated folders it is filed in.
                                    let mut patch = serde_json::Map::new();
                                    patch.insert(
                                        format!("mailboxIds/{collection_id}"),
                                        serde_json::Value::Null,
                                    );
                                    patch.insert(
                                        format!("mailboxIds/{trash}"),
                                        serde_json::Value::Bool(true),
                                    );
                                    let update = serde_json::json!({ (jmap_id): patch });
                                    match jmap
                                        .update_email_checked(
                                            account_id, &update, username, password,
                                        )
                                        .await
                                    {
                                        Ok(outcome)
                                            if outcome.updated.iter().any(|id| id == jmap_id) =>
                                        {
                                            "1"
                                        }
                                        Ok(outcome)
                                            if outcome.method_error_type.as_deref()
                                                == Some("serverFail") =>
                                        {
                                            server_fail = true;
                                            "6"
                                        }
                                        Ok(_) => "8",
                                        Err(e) => {
                                            tracing::warn!(
                                                target: "eas",
                                                error = %e,
                                                "Email Delete move-to-trash failed"
                                            );
                                            "6"
                                        }
                                    }
                                }
                                None => "6",
                            }
                        } else {
                            match jmap
                                .destroy_emails(
                                    account_id,
                                    &[jmap_id.to_string()],
                                    username,
                                    password,
                                )
                                .await
                            {
                                Ok(n) if n >= 1 => "1",
                                Ok(_) => "8",
                                Err(e) => {
                                    tracing::warn!(
                                        target: "eas",
                                        error = %e,
                                        "Email Delete destroy failed"
                                    );
                                    "6"
                                }
                            }
                        }
                    }
                    _ => "8",
                };
                results.push(EasEmailMutationResult::Delete { server_id, status });
            }
        }
    }
    if server_fail {
        // The per-item responses are dropped: the client re-sends the batch and
        // every mutation here is idempotent (flag patches, moves, destroys of
        // the same ids), so a collection-level retry is safe.
        return Err(anyhow::anyhow!(
            "Email/set reported serverFail for a Delete-as-move; retrying the collection"
        ));
    }
    Ok(results)
}

/// Apply one flag `<Change>` to a JMAP email; returns the per-item Sync status.
async fn apply_email_flag_change(
    jmap: &Arc<crate::jmap::JmapClient>,
    account_id: &str,
    jmap_id: &str,
    app_data: &str,
    username: &str,
    password: &SecretString,
) -> &'static str {
    let patch = parse_eas_email_flag_patch(app_data);
    if patch.is_empty() {
        // [MS-ASEMAIL] §3.2.5.4.2: a Change carrying none of the required
        // flag elements is a conversion error (status 6).
        return "6";
    }
    // RFC 8621 §5.3: Email/set `update` is a map of id -> patch object.
    let mut fields = serde_json::Map::new();
    if let Some(read) = patch.read {
        fields.insert(
            "keywords/$seen".to_string(),
            if read { json!(true) } else { json!(null) },
        );
    }
    if let Some(flagged) = patch.flagged {
        fields.insert(
            "keywords/$flagged".to_string(),
            if flagged { json!(true) } else { json!(null) },
        );
    }
    if let Some(categories) = patch.categories {
        // The gateway does not surface EAS categories on the read path, and
        // JMAP defines no interoperable category property, so there is nothing
        // to write for this family — accept it as a no-op rather than invent a
        // non-standard keyword the backend would not read back.
        let _ = categories;
    }
    if fields.is_empty() {
        // Only a family the gateway cannot persist (categories) was present:
        // the request was understood, there is simply nothing to write.
        return "1";
    }
    let mut update = serde_json::Map::new();
    update.insert(jmap_id.to_string(), serde_json::Value::Object(fields));
    let update = serde_json::Value::Object(update);
    match jmap
        .update_email_checked(account_id, &update, username, password)
        .await
    {
        Ok(outcome) if outcome.method_error.is_some() => "6",
        Ok(outcome) if outcome.updated.iter().any(|id| id == jmap_id) => "1",
        Ok(outcome) if outcome.not_updated.iter().any(|(id, _)| id == jmap_id) => "6",
        Ok(_) => "6",
        Err(e) => {
            tracing::warn!(target: "eas", error = %e, "Email flag change failed");
            "6"
        }
    }
}

/// Insert the `<Responses>` block for applied client mutations into a rendered
/// single-collection Sync response ([MS-ASCMD] §6.46: `<Responses>` follows
/// `<Status>` and precedes `<Commands>`).
///
/// The email Sync renderer has several exit paths; rather than thread the
/// responses through every one, splice the block into the finished
/// `<Collection>` document.
///
/// The anchor is the Collection-level `<Status>` — the *first* one in the
/// document, which the renderers always emit before `<Commands>`. Anchoring on
/// the first occurrence (rather than a later, command-scoped `<Status>`) keeps
/// the block at the Collection level; the document is gateway-generated, so the
/// ordering is deterministic.
pub fn inject_collection_responses(xml: String, responses: &str) -> String {
    if responses.is_empty() {
        return xml;
    }
    let Some(pos) = xml.find("</Status>") else {
        return xml;
    };
    let insert_at = pos + "</Status>".len();
    let mut out = String::with_capacity(xml.len() + responses.len());
    out.push_str(&xml[..insert_at]);
    out.push_str(responses);
    out.push_str(&xml[insert_at..]);
    out
}

/// Render the `<Responses>` block for applied Email-class Sync mutations
/// ([MS-ASCMD] §6.46): `<Change>` carries Class/ServerId/Status and `<Delete>`
/// carries ServerId/Status. The client only needs responses for failed changes
/// and deletions, but acknowledging successes too is spec-legal and keeps the
/// client's flag state consistent.
pub fn render_eas_email_mutation_responses(results: &[EasEmailMutationResult]) -> String {
    if results.is_empty() {
        return String::new();
    }
    let mut xml = String::with_capacity(128);
    xml.push_str("<Responses>");
    for result in results {
        match result {
            EasEmailMutationResult::Change { server_id, status } => {
                let _ = write!(
                    xml,
                    "<Change><Class>Email</Class><ServerId>{}</ServerId><Status>{}</Status></Change>",
                    xml_escape(server_id),
                    status
                );
            }
            EasEmailMutationResult::Delete { server_id, status } => {
                let _ = write!(
                    xml,
                    "<Delete><ServerId>{}</ServerId><Status>{}</Status></Delete>",
                    xml_escape(server_id),
                    status
                );
            }
        }
    }
    xml.push_str("</Responses>");
    xml
}

/// EAS SendMail request structure.
#[derive(Clone, Debug, Default)]
pub struct EasSendMailRequest {
    pub client_id: Option<String>,
    pub mime_data: Option<String>,
    pub save_in_sent: bool,
    /// Source collection of the original message (SmartReply/SmartForward).
    pub collection_id: Option<String>,
    /// Server item ID of the original message (SmartReply/SmartForward).
    pub item_id: Option<String>,
}

/// Structured result of parsing the client-supplied MIME blob from an EAS
/// SendMail / SmartReply / SmartForward request (MS-ASCMD §2.2.1.17‑20).
#[derive(Clone, Debug, Default)]
pub struct ParsedMimeSendMessage {
    pub from: String,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub subject: String,
    pub text_body: String,
    pub html_body: Option<String>,
    /// Message IDs (without angle brackets) of the In-Reply-To header.
    pub in_reply_to: Vec<String>,
    /// Message IDs (without angle brackets) of the References header.
    pub references: Vec<String>,
    /// The MIME Message-ID header (with angle brackets preserved), if present.
    pub message_id: Option<String>,
    /// True when every MIME leaf part is a plain text/plain or text/html body
    /// part, i.e. the message can be re-created losslessly through the
    /// structured JMAP EmailSubmission path. Anything else (attachments,
    /// S/MIME, nested message/rfc822, ms-tnef) must use raw SMTP relay.
    pub is_simple: bool,
}

/// Extract bare email addresses from a parsed `From`/`To`/`Cc`/`Bcc` header.
fn mime_address_list(addr: Option<mail_parser::AddressList<'_>>) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(addr) = addr {
        for mailbox in addr.mailboxes() {
            if let Some(email) = mailbox.address() {
                out.push(email.to_string());
            }
        }
    }
    out
}

/// Convert a parsed In-Reply-To / References header into individual message
/// IDs (angle brackets stripped, whitespace-separated tokens split).
fn mime_header_id_list(hv: Option<mail_parser::TextList<'_>>) -> Vec<String> {
    let texts: Vec<String> = match hv {
        Some(list) => list.iter().map(|s| s.to_string()).collect(),
        None => Vec::new(),
    };
    texts
        .into_iter()
        .flat_map(|t| {
            t.split_whitespace()
                .map(|id| id.trim_matches(|c| c == '<' || c == '>').to_string())
                .filter(|id| !id.is_empty())
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Parse a client-supplied MIME message into structured send fields.
///
/// Uses the `mail-parser` crate (already a gateway dependency) for a complete
/// RFC 5322/2045‑2049 parse, so no headers, encoded words, or nesting levels
/// are missed. Returns `Err` only when the blob is not valid MIME at all.
pub fn parse_mime_for_send(raw: &[u8]) -> anyhow::Result<ParsedMimeSendMessage> {
    let msg = mail_parser::MessageParser::new()
        .parse(raw)
        .ok_or_else(|| anyhow::anyhow!("MIME data is not a parseable RFC 5322 message"))?;

    let from = mime_address_list(msg.from())
        .into_iter()
        .next()
        .unwrap_or_default();

    let body_text_of =
        |parts: Vec<mail_parser::MessagePart<'_>>, subtype: &str| -> Option<String> {
            parts
                .into_iter()
                .find(|p| match p.content_type() {
                    None => subtype == "plain",
                    Some(_) => p.is_content_type("text", subtype),
                })
                .and_then(|p| p.text().map(|t| t.to_string()))
        };
    let text_body = body_text_of(msg.text_body().collect(), "plain").unwrap_or_default();
    let html_body = body_text_of(msg.html_body().collect(), "html");

    let is_simple = msg.parts().all(|part| match part.content_type() {
        None => true,
        Some(ct) => {
            ct.ctype().eq_ignore_ascii_case("multipart")
                || (ct.ctype().eq_ignore_ascii_case("text")
                    && (ct.subtype().is_none()
                        || ct
                            .subtype()
                            .is_some_and(|st| st.eq_ignore_ascii_case("plain"))
                        || ct
                            .subtype()
                            .is_some_and(|st| st.eq_ignore_ascii_case("html"))))
        }
    }) && msg.attachments().next().is_none();

    Ok(ParsedMimeSendMessage {
        from,
        to: mime_address_list(msg.to()),
        cc: mime_address_list(msg.cc()),
        bcc: mime_address_list(msg.bcc()),
        subject: msg.subject().unwrap_or_default().to_string(),
        text_body,
        html_body,
        in_reply_to: mime_header_id_list(msg.in_reply_to()),
        references: mime_header_id_list(msg.references()),
        message_id: msg.message_id().map(|id| id.to_string()),
        is_simple,
    })
}

/// Which EAS command is sending the MIME payload.
///
/// In `SendMail` and `SmartForward` the client MIME headers are already the
/// full truth and are sent through unchanged. Only `SmartReply` (a reply to a
/// server-side message) additionally merges the referenced item's
/// `Message-ID`/`References` into the outbound threading headers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EasSmartKind {
    SendMail,
    SmartReply,
    SmartForward,
}

/// Resolve threading headers (In-Reply-To / References) for an EAS
/// SmartReply by fetching the referenced original message from JMAP. Returns
/// computed `(in_reply_to, references)` that already include any IDs the
/// client itself placed into the MIME headers.
async fn resolve_eas_threading(
    state: &Arc<AppState>,
    username: &str,
    password: &SecretString,
    item_id: Option<&str>,
    mime_in_reply_to: &[String],
    mime_references: &[String],
) -> (Vec<String>, Vec<String>) {
    let mut in_reply_to = mime_in_reply_to.to_vec();
    let mut references = mime_references.to_vec();

    // Without the referenced item we cannot add anything beyond the client's
    // own headers.
    let Some(sid) = item_id else {
        return (in_reply_to, references);
    };
    let Some(jmap_id) = jmap_id_from_email_server_id(sid) else {
        return (in_reply_to, references);
    };
    let Some(jmap) = state.jmap_client.as_ref() else {
        return (in_reply_to, references);
    };

    let orig = async {
        let account_id = jmap.get_account_id(username, password).await?;
        // Threading needs only `references`/`messageId` (message headers,
        // already in the property list) — no body values.
        jmap.get_email(&account_id, jmap_id, username, password, false)
            .await
    }
    .await;

    match orig {
        Ok(Some(email)) => {
            // RFC 5322 §3.6.4: reply References = parent's References + parent's
            // Message-ID; In-Reply-To = parent's Message-ID.
            let mut refs: Vec<String> = email.references.clone().unwrap_or_default();
            if let Some(mid) = email.message_id.clone() {
                if !refs.iter().any(|r| r == &mid) {
                    refs.push(mid.clone());
                }
                if !in_reply_to.iter().any(|r| r == &mid) {
                    in_reply_to.push(mid);
                }
            }
            for r in refs {
                if !references.iter().any(|x| x == &r) {
                    references.push(r);
                }
            }
        }
        Ok(None) => {
            tracing::warn!(item_id = %sid, "EAS SmartReply/Forward: original message not found for threading");
        }
        Err(e) => {
            tracing::warn!(item_id = %sid, error = %e, "EAS SmartReply/Forward: failed to fetch original message for threading");
        }
    }
    (in_reply_to, references)
}

/// Rewrite RFC 5322 header fields in a raw MIME message.
///
/// Each entry in `replacements` names a header (ASCII case-insensitive) and
/// its new value. Existing header fields with that name — including folded
/// continuation lines — are removed, and the new fields are written at the
/// end of the header block in the given order. A `None` value removes the
/// header without replacement. The message body, MIME boundaries, content
/// transfer encodings, and all unrelated header bytes are preserved
/// verbatim, including the original line endings.
pub fn rewrite_mime_headers(raw: &[u8], replacements: &[(&str, Option<String>)]) -> Vec<u8> {
    // Locate the end of the header block: the first empty line.
    let (header_end, sep_len, eol) = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| (i, 4usize, "\r\n"))
        .or_else(|| {
            raw.windows(2)
                .position(|w| w == b"\n\n")
                .map(|i| (i, 2usize, "\n"))
        })
        // No body separator at all: treat the whole input as headers.
        .unwrap_or((raw.len(), 0, "\n"));

    // `header_bytes` excludes the terminating line's EOL and the blank line;
    // the body slice resumes right after the first EOL of the separator, so
    // the retained blank line keeps acting as the header/body boundary.
    let header_bytes = &raw[..header_end];
    let eol_bytes = eol.as_bytes();

    let names: Vec<String> = replacements
        .iter()
        .map(|(n, _)| n.to_ascii_lowercase())
        .collect();

    let mut out: Vec<u8> = Vec::with_capacity(raw.len() + 128);
    let mut drop_continuation = false;

    for line in header_bytes.split_inclusive(|b| *b == b'\n') {
        if line[0] == b' ' || line[0] == b'\t' {
            // RFC 5322 §2.2.3 folded continuation of the previous header.
            if !drop_continuation {
                out.extend_from_slice(line);
            }
            continue;
        }
        let name = line
            .iter()
            .position(|b| *b == b':')
            .map(|i| {
                std::str::from_utf8(&line[..i])
                    .map(|h| h.trim().to_ascii_lowercase())
                    .unwrap_or_default()
            })
            .unwrap_or_default();
        if names.contains(&name) {
            drop_continuation = true;
            continue;
        }
        drop_continuation = false;
        out.extend_from_slice(line);
    }

    let terminated = |b: &[u8]| b.ends_with(b"\r\n") || b.ends_with(b"\n");
    for (name, value) in replacements {
        if let Some(v) = value {
            if !out.is_empty() && !terminated(&out) {
                out.extend_from_slice(eol_bytes);
            }
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(b": ");
            out.extend_from_slice(v.as_bytes());
            out.extend_from_slice(eol_bytes);
        }
    }

    if sep_len > 0 {
        // Terminate the last retained header line, then re-attach the body
        // beginning with the remainder of the blank-line separator. A
        // header that was just appended already ends with an EOL, so this
        // is a no-op in that case.
        if !out.is_empty() && !terminated(&out) {
            out.extend_from_slice(eol_bytes);
        }
        out.extend_from_slice(&raw[header_end + eol.len()..]);
    }

    out
}

/// Send an EAS SendMail / SmartReply / SmartForward message.
///
/// The client transfers a complete MIME document in `MIMEData`
/// (MS-ASCMD §2.2.1.7). Delivery proceeds as follows:
///
/// 1. The MIME is parsed with `mail-parser` to obtain the envelope (from,
///    to/cc/bcc), subject, bodies, and threading headers.
/// 2. For SmartReply, threading headers are completed from the referenced
///    original message (CollectionId/ItemId). SendMail and SmartForward use
///    the client's own headers unchanged.
/// 3. If the MIME is a plain text/html-only message it is re-created
///    losslessly through [`send_email`] (JMAP EmailSubmission preferred,
///    SMTP fallback) so it lands in Sent Items automatically.
/// 4. For anything that cannot be re-expressed losslessly (attachments,
///    S/MIME, TNEF, nested messages) the bytes are relayed via SMTP with
///    only a minimal header rewrite (Bcc stripped; SmartReply threading
///    headers injected) and — when `save_in_sent` is set — the client copy
///    is imported into the Sent mailbox via JMAP `Email/import`.
pub async fn send_eas_mime_message(
    state: &Arc<AppState>,
    username: &str,
    password: &SecretString,
    raw_mime: &[u8],
    smart_kind: EasSmartKind,
    reference_item_id: Option<&str>,
    save_in_sent: bool,
) -> anyhow::Result<String> {
    let parsed = parse_mime_for_send(raw_mime)?;

    if parsed.to.is_empty() && parsed.cc.is_empty() && parsed.bcc.is_empty() {
        return Err(anyhow::anyhow!(
            "EAS MIME message has no To/Cc/Bcc recipients"
        ));
    }

    // Only SmartReply enriches threading headers from the referenced
    // message; SendMail and SmartForward trust the client's own headers.
    let (in_reply_to, references) = if smart_kind == EasSmartKind::SmartReply {
        resolve_eas_threading(
            state,
            username,
            password,
            reference_item_id,
            &parsed.in_reply_to,
            &parsed.references,
        )
        .await
    } else {
        (parsed.in_reply_to.clone(), parsed.references.clone())
    };

    if parsed.is_simple {
        let msg = EwsMessage {
            subject: parsed.subject.clone(),
            body: if parsed.text_body.is_empty() {
                parsed.html_body.clone().unwrap_or_default()
            } else {
                parsed.text_body.clone()
            },
            body_type: if parsed.text_body.is_empty() && parsed.html_body.is_some() {
                "HTML".to_string()
            } else {
                "Text".to_string()
            },
            from: if parsed.from.is_empty() {
                username.to_string()
            } else {
                parsed.from.clone()
            },
            to_recipients: parsed.to.clone(),
            cc_recipients: parsed.cc.clone(),
            bcc_recipients: parsed.bcc.clone(),
            in_reply_to: if in_reply_to.is_empty() {
                None
            } else {
                Some(in_reply_to.join(" "))
            },
            references: if references.is_empty() {
                None
            } else {
                Some(references.join(" "))
            },
            // multipart/alternative: carry the HTML branch alongside the text.
            html_body: if parsed.text_body.is_empty() {
                None
            } else {
                parsed.html_body.clone()
            },
            // Keep the client's Message-ID so references that already point
            // at it (e.g. a SmartReply composed offline) keep working. The
            // send dispatcher prefers SMTP for such messages because RFC 8621
            // §5.3 forbids client-chosen Message-IDs in EmailSubmission/set.
            message_id: parsed.message_id.clone().filter(|id| !id.trim().is_empty()),
            ..Default::default()
        };
        return send_email(state, &msg, username, password).await;
    }

    // Complex MIME (attachments, S/MIME, TNEF, nested messages). The header
    // block is minimally rewritten first (body, boundaries, encodings and all
    // unrelated bytes stay verbatim):
    //  - Bcc fields are stripped so hidden recipients are never exposed to
    //    the receiving sides of the conversation; they still receive the
    //    message via the envelope (`rcptTo` / SMTP RCPT).
    //  - For SmartReply, the resolved In-Reply-To/References fields replace
    //    (or add) the client's own threading fields, so replies with
    //    attachments thread even when the client omitted those headers.
    let from = if parsed.from.is_empty() {
        username.to_string()
    } else {
        parsed.from.clone()
    };
    let mut all_recipients = parsed.to.clone();
    all_recipients.extend(parsed.cc.iter().cloned());
    all_recipients.extend(parsed.bcc.iter().cloned());

    let bracketed_ids = |ids: &[String]| -> Option<String> {
        let v = ids
            .iter()
            .map(|id| {
                let id = id.trim_matches(|c| c == '<' || c == '>');
                format!("<{id}>")
            })
            .collect::<Vec<_>>()
            .join(" ");
        if v.is_empty() { None } else { Some(v) }
    };
    let mut relay_header_ops: Vec<(&str, Option<String>)> = vec![("Bcc", None)];
    if smart_kind == EasSmartKind::SmartReply {
        // Replace the client's threading fields with the resolved set. The
        // resolved sets already include any IDs the client supplied, so a
        // None value here (nothing known at all) only removes headers whose
        // values could never reference the original conversation anyway.
        relay_header_ops.push(("In-Reply-To", bracketed_ids(&in_reply_to)));
        relay_header_ops.push(("References", bracketed_ids(&references)));
    }
    let mut relay_bytes = rewrite_mime_headers(raw_mime, &relay_header_ops);

    // AUDIT.md §8: JMAP-first raw-MIME submission. Stalwart accepts a COMPLETE
    // RFC 5322 blob via Blob/upload → Email/import → EmailSubmission/set, so
    // the attachment/S-MIME path no longer depends on an SMTP relay, and the
    // send stays within the normal submission pipeline (identity, Sent copy).
    // SMTP remains the fallback for a backend without the submission path.
    // The path applies whether or not the client asked for a Sent copy: the
    // submission patch always leaves the message in a real mailbox (RFC 8621
    // forbids zero `mailboxIds`), and a send-only message is destroyed after
    // the server confirms the submission (`submit_raw_mime`'s
    // `save_in_sent=false` branch).
    if let Some(jmap) = state.jmap_client.as_ref() {
        match jmap.get_account_id(username, password).await {
            Ok(account_id) => {
                match jmap
                    .submit_raw_mime(
                        &account_id,
                        &relay_bytes,
                        &from,
                        &parsed.to,
                        &parsed.cc,
                        &parsed.bcc,
                        save_in_sent,
                        username,
                        password,
                    )
                    .await
                {
                    Ok(email_id) => {
                        info!(
                            target: "email",
                            email_id = %email_id,
                            "raw MIME submitted via JMAP (Blob/upload + Email/import + EmailSubmission)"
                        );
                        return Ok(email_id);
                    }
                    Err(e)
                        if e.downcast_ref::<crate::jmap::SubmissionUnconfirmed>()
                            .is_some()
                            || e.downcast_ref::<crate::jmap::MessageTooLarge>().is_some()
                            || e.downcast_ref::<crate::jmap::FromAddressNotPermitted>()
                                .is_some() =>
                    {
                        // Never retry a message that may already be on its way,
                        // a permanently oversized message, or a rejected From.
                        tracing::error!(error = %e, "JMAP raw-MIME submission is terminal; not retrying over SMTP");
                        return Err(e);
                    }
                    Err(e) => {
                        tracing::warn!(
                            error = %e,
                            "JMAP raw-MIME submission failed; falling back to SMTP relay"
                        );
                    }
                }
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "JMAP account lookup failed for raw-MIME submission; falling back to SMTP relay"
                );
            }
        }
    }

    let smtp = state.smtp_client.as_ref().ok_or_else(|| {
        anyhow::anyhow!(
            "Complex MIME message (attachments/S-MIME) requires JMAP submission or SMTP, and neither is configured"
        )
    })?;

    let result = smtp
        .send_raw_message(&from, &all_recipients, &relay_bytes, username, password)
        .await?;

    relay_bytes.clear();

    // Harvest S/MIME certificates embedded in the outbound MIME into the GAL
    // certificate store (audit item 9) — only after the relay accepted the
    // message, and only for identities owned by the authenticated sender:
    // MIME-level harvesting performs no CMS signature/chain validation, so
    // GAL entries are written only for the authenticated user's own
    // addresses (envelope From was accepted by the MTA). Harvest failures
    // are logged by `harvest_and_store` and never abort a send.
    let owned = {
        let mut o = vec![username.to_lowercase(), from.to_lowercase()];
        o.dedup();
        o
    };
    // Gate the (relatively expensive) full MIME + CMS parse on a cheap
    // superset scan: if no S/MIME token appears at all, there is nothing to
    // harvest. `pkcs7` covers application/pkcs7-mime, application/x-pkcs7-mime
    // and application/pkcs7-signature; `multipart/signed` covers detached
    // signatures. Missing a token would silently lose a GAL certificate, so
    // the scan must never under-match (Performance audit C13).
    if contains_ci_unfolded(raw_mime, b"pkcs7")
        || contains_ci_unfolded(raw_mime, b"multipart/signed")
    {
        let stored = crate::smime::harvest_and_store(&state.storage, raw_mime, &owned).await;
        if stored > 0 {
            tracing::info!(
                certs = stored,
                "harvested S/MIME certificate(s) from outbound EAS mail"
            );
        }
    }

    if save_in_sent && let Some(jmap) = state.jmap_client.as_ref() {
        // The message is already delivered; failing the command here would
        // make the client retry and send duplicates, so import errors are
        // logged and not propagated.
        //
        // AUDIT.MD §35: deduplicate by `Message-ID` before importing. A retry
        // whose earlier attempt DID deliver and import (but whose response was
        // lost) must not append a second Sent copy; the existing copy is the
        // evidence that the earlier attempt completed.
        let import_result = async {
            let account_id = jmap.get_account_id(username, password).await?;
            let sent_ids = jmap
                .get_mailbox_ids_for_role(&account_id, "sent", username, password)
                .await?;
            if let (Some(sent_id), Some(message_id)) = (sent_ids.first(), mime_message_id(raw_mime))
            {
                match jmap
                    .sent_copy_by_message_id(&account_id, sent_id, &message_id, username, password)
                    .await
                {
                    // `Exact` is the same message; `Unconfirmed` matched the
                    // server's substring filter but the server exposed no
                    // Message-ID to confirm it, and skipping is the safe answer
                    // for a Sent copy (a duplicate is worse than a missing
                    // duplicate).
                    Ok(crate::jmap::SentCopyMatch::Exact(_))
                    | Ok(crate::jmap::SentCopyMatch::Unconfirmed) => {
                        info!(
                            target: "email",
                            message_id = %message_id,
                            "Sent copy already present for this Message-ID; skipping import"
                        );
                        return Ok(None);
                    }
                    // `None` = no copy; `Capped` = the scan cap was hit with no
                    // exact match, which is also "no copy found" — import so a
                    // delivered message never loses its Sent copy.
                    Ok(crate::jmap::SentCopyMatch::None)
                    | Ok(crate::jmap::SentCopyMatch::Capped) => {}
                    // A failed dedup probe must not lose the Sent copy; import
                    // anyway and let the next retry's probe dedupe.
                    Err(e) => tracing::warn!(
                        target: "email",
                        error = %e,
                        "Sent-copy Message-ID dedup probe failed; importing the copy"
                    ),
                }
            }
            let blob_id = jmap
                .upload_blob(&account_id, raw_mime, None, username, password)
                .await?;
            jmap.import_email(&account_id, &blob_id, &sent_ids, username, password)
                .await
                .map(Some)
        }
        .await;

        match import_result {
            Ok(Some(email_id)) => {
                info!(
                    target: "email",
                    email_id = %email_id,
                    "Sent copy imported into Sent mailbox via JMAP Email/import"
                );
            }
            Ok(None) => {}
            Err(e) => {
                tracing::error!(
                    error = %e,
                    "Sent copy import failed after successful raw relay; message was delivered but SaveInSentItems could not be honoured"
                );
            }
        }
    }

    Ok(result.message_id)
}

/// Prefix for email item IDs to distinguish them from calendar HMAC-based IDs.
///
/// Calendar items use HMAC-SHA256 server IDs (base64, no prefix). Email items
/// use the `"em-"` prefix followed by the raw JMAP email ID, making the mapping
/// reversible without a database lookup. This is essential because EWS GetItem,
/// UpdateItem, and DeleteItem receive the gateway's server ID from the client
/// and must translate it back to a JMAP ID to query the JMAP server.
pub const EMAIL_ID_PREFIX: &str = "em-";

/// Create a reversible email server ID from a JMAP email ID.
///
/// Format: `"em-{jmap_id}"` (e.g. `"em-Mbe4a2b"`).
///
/// The `"em-"` prefix distinguishes email IDs from calendar HMAC IDs and
/// allows reversing the mapping via [`jmap_id_from_email_server_id`].
pub fn email_server_id_from_jmap_id(jmap_id: &str) -> String {
    format!("{}{}", EMAIL_ID_PREFIX, jmap_id)
}

/// Create a reversible email server ID from a send result.
///
/// `send_email()` returns either a JMAP email ID (e.g. `"e50"`) or an RFC 5322
/// Message-ID (e.g. `"<1717012345.abc@host>"`). This function normalises both
/// into a valid gateway server ID:
///
/// - **JMAP ID**: passed through to [`email_server_id_from_jmap_id`] → `"em-e50"`.
/// - **RFC 5322 Message-ID**: angle brackets are stripped, yielding
///   `"em-1717012345.abc@host"`. The bare Message-ID (without `<>`) is a valid
///   opaque identifier per RFC 5322 §3.6.4 and is safe for embedding in XML.
pub fn email_server_id_from_send_result(id: &str) -> String {
    // Strip RFC 5322 angle-bracket delimiters if present.
    // A JMAP email ID never contains '<' or '>', so this is a no-op for JMAP.
    let stripped = id.trim_start_matches('<').trim_end_matches('>');
    format!("{}{}", EMAIL_ID_PREFIX, stripped)
}

/// Extract the JMAP email ID from a gateway email server ID.
///
/// Returns `None` if the ID doesn't have the `"em-"` prefix (e.g. it's a
/// calendar HMAC ID or malformed).
pub fn jmap_id_from_email_server_id(server_id: &str) -> Option<&str> {
    server_id.strip_prefix(EMAIL_ID_PREFIX)
}

/// Check whether a server ID belongs to an email item (has `"em-"` prefix).
pub fn is_email_server_id(id: &str) -> bool {
    id.starts_with(EMAIL_ID_PREFIX)
}

/// Extract an iCalendar `METHOD:REQUEST` body from a JMAP email's raw MIME.
///
/// Per RFC 6047, meeting invitations arrive as a `text/calendar; METHOD=REQUEST`
/// MIME part — either in the message body or as an attachment. JMAP gives us the
/// email's `blobId`; downloading it yields the full RFC 5322 MIME, which
/// [`mail_parser::MessageParser`] parses. We walk every MIME part (body and
/// attachments), returning the first `text/calendar` payload containing
/// `METHOD:REQUEST`. Returns `None` when the email carries no calendar invite.
pub fn extract_meeting_request_ics(raw_mime: &[u8]) -> Option<String> {
    let parsed = mail_parser::MessageParser::new().parse(raw_mime)?;
    for part in parsed.parts() {
        let Some(ics) = calendar_part_ics(&part) else {
            continue;
        };
        if ics.starts_with("BEGIN:") && ics.contains("METHOD:REQUEST") {
            return Some(ics);
        }
    }
    None
}

/// Inspect a single MIME part; if it is `text/calendar`, return its text body.
fn calendar_part_ics(part: &mail_parser::MessagePart<'_>) -> Option<String> {
    let ct = part.content_type()?;
    let is_calendar = ct.ctype().eq_ignore_ascii_case("text")
        && ct
            .subtype()
            .map(|s| s.eq_ignore_ascii_case("calendar"))
            .unwrap_or(false);
    let text = part.text()?;
    is_calendar.then(|| text.to_string())
}

/// Case-insensitive substring scan that treats CR/LF/space/tab as transparent,
/// so a folded header (`multipart/\r\n signed`) still matches its unfolded
/// token. Used as a conservative superset gate before the full S/MIME harvest
/// (Performance audit C13): false positives cost one parse, false negatives
/// would lose a certificate.
fn contains_ci_unfolded(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    let mut i = 0;
    let mut matched = 0;
    let mut start = 0;
    while i < haystack.len() {
        let b = haystack[i];
        if matches!(b, b'\r' | b'\n' | b' ' | b'\t') {
            i += 1;
            continue;
        }
        if b.eq_ignore_ascii_case(&needle[matched]) {
            if matched == 0 {
                start = i;
            }
            matched += 1;
            if matched == needle.len() {
                return true;
            }
            i += 1;
        } else if matched == 0 {
            i += 1;
        } else {
            i = start + 1;
            matched = 0;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contains_ci_unfolded_matches_across_folding_and_case() {
        assert!(contains_ci_unfolded(
            b"Content-Type: application/pkcs7-mime; smime-type=signed-data",
            b"pkcs7"
        ));
        assert!(contains_ci_unfolded(
            b"Content-Type: Application/X-PKCS7-MIME",
            b"pkcs7"
        ));
        assert!(contains_ci_unfolded(
            b"Content-Type: multipart/\r\n signed;\r\n\tboundary=\"x\"",
            b"multipart/signed"
        ));
        assert!(contains_ci_unfolded(
            b"Content-Type: Multipart/ Signed",
            b"multipart/signed"
        ));
        assert!(!contains_ci_unfolded(
            b"Content-Type: text/plain\r\n\r\nhello",
            b"pkcs7"
        ));
        assert!(!contains_ci_unfolded(b"", b"pkcs7"));
    }

    #[test]
    fn test_parse_ews_message_basic() {
        let xml = r#"
        <t:Message>
            <t:Subject>Test Email</t:Subject>
            <t:Body BodyType="Text">Hello World</t:Body>
            <t:ToRecipients>
                <t:Mailbox><t:EmailAddress>user@example.com</t:EmailAddress></t:Mailbox>
            </t:ToRecipients>
            <t:Importance>Normal</t:Importance>
        </t:Message>"#;

        let msg = parse_ews_message(xml).expect("Should parse message");
        assert_eq!(msg.subject, "Test Email");
        assert_eq!(msg.body, "Hello World");
        assert_eq!(msg.body_type, "Text");
        assert_eq!(msg.to_recipients, vec!["user@example.com"]);
        assert_eq!(msg.importance, "Normal");
    }

    #[test]
    fn test_parse_ews_message_with_cc_bcc() {
        let xml = r#"
        <t:Message>
            <t:Subject>Multi-recipient</t:Subject>
            <t:ToRecipients>
                <t:Mailbox><t:EmailAddress>to1@example.com</t:EmailAddress></t:Mailbox>
                <t:Mailbox><t:EmailAddress>to2@example.com</t:EmailAddress></t:Mailbox>
            </t:ToRecipients>
            <t:CcRecipients>
                <t:Mailbox><t:EmailAddress>cc@example.com</t:EmailAddress></t:Mailbox>
            </t:CcRecipients>
            <t:BccRecipients>
                <t:Mailbox><t:EmailAddress>bcc@example.com</t:EmailAddress></t:Mailbox>
            </t:BccRecipients>
        </t:Message>"#;

        let msg = parse_ews_message(xml).expect("Should parse message");
        assert_eq!(msg.to_recipients.len(), 2);
        assert_eq!(msg.cc_recipients.len(), 1);
        assert_eq!(msg.bcc_recipients.len(), 1);
    }

    #[test]
    fn test_parse_ews_message_no_subject() {
        // Per RFC 5322 §3.6.5, Subject is optional. A missing <t:Subject>
        // must not cause parse_ews_message to return None — that would make
        // CreateItem fall through to calendar handling (silent misdispatch)
        // or SendItem return a false error.
        let xml = r#"
<t:Message>
    <t:Body BodyType="Text">No subject email</t:Body>
    <t:ToRecipients>
        <t:Mailbox><t:EmailAddress>user@example.com</t:EmailAddress></t:Mailbox>
    </t:ToRecipients>
</t:Message>"#;

        let msg = parse_ews_message(xml).expect("Should parse message without Subject");
        assert_eq!(msg.subject, "");
        assert_eq!(msg.body, "No subject email");
        assert_eq!(msg.to_recipients, vec!["user@example.com"]);
    }

    #[test]
    fn test_message_disposition_parsing() {
        assert_eq!(
            MessageDisposition::parse("SaveOnly"),
            Some(MessageDisposition::SaveOnly)
        );
        assert_eq!(
            MessageDisposition::parse("SendOnly"),
            Some(MessageDisposition::SendOnly)
        );
        assert_eq!(
            MessageDisposition::parse("SendAndSaveCopy"),
            Some(MessageDisposition::SendAndSaveCopy)
        );
        assert_eq!(MessageDisposition::parse("Invalid"), None);
    }

    #[test]
    fn test_render_ews_message_item_xml() {
        let msg = EwsMessage {
            subject: "Hello".to_string(),
            importance: "Normal".to_string(),
            ..Default::default()
        };
        let xml = render_ews_message_item_xml("id123", "ck456", &msg);
        assert!(xml.contains("id123"));
        assert!(xml.contains("ck456"));
        assert!(xml.contains("Hello"));
        assert!(xml.contains("<t:Message>"));
    }

    #[test]
    fn render_ews_message_places_base64_mime_content_before_item_id() {
        let email = JmapEmail {
            subject: Some("With MIME".to_string()),
            ..Default::default()
        };
        let raw = b"From: a@example.com\r\nSubject: With MIME\r\n\r\nBody\r\n";
        let xml = render_jmap_email_as_ews_message_with_mime(&email, "em-1", "ck-1", Some(raw));
        let mime_start = xml.find("<t:MimeContent").expect("MimeContent element");
        let item_id = xml.find("<t:ItemId").expect("ItemId element");
        assert!(
            mime_start < item_id,
            "MimeContent must precede ItemId in MessageType: {xml}"
        );
        let encoded = {
            use base64::Engine;
            base64::engine::general_purpose::STANDARD.encode(raw)
        };
        assert!(xml.contains(&encoded));

        // Without MIME content the element is absent.
        let plain = render_jmap_email_as_ews_message(&email, "em-1", "ck-1");
        assert!(!plain.contains("MimeContent"));
    }

    #[test]
    fn test_email_server_id_round_trip() {
        let jmap_id = "Mbe4a2b";
        let server_id = email_server_id_from_jmap_id(jmap_id);
        assert!(server_id.starts_with("em-"), "Must have em- prefix");
        assert_eq!(jmap_id_from_email_server_id(&server_id), Some(jmap_id));
        assert!(is_email_server_id(&server_id));
    }

    #[test]
    fn test_email_server_id_deterministic() {
        let a = email_server_id_from_jmap_id("email-1");
        let b = email_server_id_from_jmap_id("email-1");
        assert_eq!(a, b, "Same inputs must produce same server ID");

        let c = email_server_id_from_jmap_id("email-2");
        assert_ne!(a, c, "Different inputs must produce different server IDs");
    }

    #[test]
    fn test_jmap_id_from_non_email_server_id() {
        // Calendar HMAC IDs don't have the em- prefix
        assert_eq!(jmap_id_from_email_server_id("abc123xyz"), None);
        assert!(!is_email_server_id("abc123xyz"));
        assert!(!is_email_server_id(""));
    }

    #[test]
    fn test_email_server_id_from_send_result_jmap() {
        // JMAP IDs pass through without angle brackets
        let server_id = email_server_id_from_send_result("e50");
        assert_eq!(server_id, "em-e50");
        assert!(is_email_server_id(&server_id));
    }

    #[test]
    fn test_email_server_id_from_send_result_smtp() {
        // RFC 5322 Message-IDs have angle brackets stripped
        let server_id = email_server_id_from_send_result("<1717012345.abc@host>");
        assert_eq!(server_id, "em-1717012345.abc@host");
        assert!(is_email_server_id(&server_id));
        // Must not contain raw angle brackets (breaks XML)
        assert!(!server_id.contains('<'));
        assert!(!server_id.contains('>'));
    }

    #[test]
    fn test_eas_email_folders_xml_contains_inbox() {
        let xml = eas_email_folders_xml();
        assert!(xml.contains("Inbox"), "Must include Inbox folder");
        assert!(xml.contains("Sent Items"), "Must include Sent Items folder");
        assert!(xml.contains("Drafts"), "Must include Drafts folder");
        assert!(xml.contains("Junk Email"), "Must include Junk Email folder");
        assert!(
            xml.contains("<ServerId>12</ServerId>"),
            "Junk Email must use CollectionId 12"
        );
        assert!(
            !xml.contains("<ServerId>7</ServerId>"),
            "CollectionId 7 is Tasks, not Junk Email"
        );
    }

    #[test]
    fn test_eas_folder_type_values_per_ms_ascmd() {
        // Per MS-ASCMD §2.2.3.186.3
        assert_eq!(eas_folder_type::INBOX, 2, "Inbox = Default Inbox folder");
        assert_eq!(eas_folder_type::DRAFTS, 3, "Drafts = Default Drafts folder");
        assert_eq!(
            eas_folder_type::DELETED_ITEMS,
            4,
            "Deleted Items = Default Deleted Items folder"
        );
        assert_eq!(
            eas_folder_type::SENT_ITEMS,
            5,
            "Sent Items = Default Sent Items folder"
        );
        assert_eq!(eas_folder_type::OUTBOX, 6, "Outbox = Default Outbox folder");
        assert_eq!(
            eas_folder_type::JUNK_EMAIL,
            12,
            "Junk Email = User-created Mail folder"
        );
        assert_eq!(
            eas_folder_type::CALENDAR,
            8,
            "Calendar = Default Calendar folder"
        );
        assert_eq!(
            eas_folder_type::CONTACTS,
            9,
            "Contacts = Default Contacts folder"
        );
        assert_eq!(eas_folder_type::TASKS, 7, "Tasks = Default Tasks folder");
    }

    #[test]
    fn test_eas_email_folders_xml_type_values() {
        let xml = eas_email_folders_xml();
        // Verify correct Type values are emitted in the XML
        assert!(xml.contains("<Type>2</Type>"), "Inbox must have Type=2");
        assert!(xml.contains("<Type>3</Type>"), "Drafts must have Type=3");
        assert!(
            xml.contains("<Type>4</Type>"),
            "Deleted Items must have Type=4"
        );
        assert!(
            xml.contains("<Type>5</Type>"),
            "Sent Items must have Type=5"
        );
        assert!(xml.contains("<Type>6</Type>"), "Outbox must have Type=6");
        assert!(
            xml.contains("<Type>12</Type>"),
            "Junk Email must have Type=12"
        );
        // Ensure old incorrect values are NOT present
        assert!(
            !xml.contains("<Type>7</Type>"),
            "Type=7 is Tasks, not Junk Email"
        );
    }

    #[test]
    fn test_extract_jmap_body_prefers_text_over_html() {
        use crate::jmap::{JmapBodyPart, JmapBodyValue, JmapEmail};
        use std::collections::HashMap;

        let email = JmapEmail {
            id: Some("test".to_string()),
            text_body: Some(vec![JmapBodyPart {
                part_id: "text-part".to_string(),
                blob_id: None,
                size: None,
                content_type: Some("text/plain".to_string()),
                charset: None,
            }]),
            html_body: Some(vec![JmapBodyPart {
                part_id: "html-part".to_string(),
                blob_id: None,
                size: None,
                content_type: Some("text/html".to_string()),
                charset: None,
            }]),
            body_values: Some(HashMap::from([
                (
                    "text-part".to_string(),
                    JmapBodyValue {
                        value: "Plain text body".to_string(),
                        is_encoding_problem: None,
                        is_truncated: None,
                    },
                ),
                (
                    "html-part".to_string(),
                    JmapBodyValue {
                        value: "<p>HTML body</p>".to_string(),
                        is_encoding_problem: None,
                        is_truncated: None,
                    },
                ),
            ])),
            ..Default::default()
        };

        let (body, is_html) = extract_jmap_body(&email);
        assert_eq!(body, "Plain text body");
        assert!(!is_html, "Should prefer plain text over HTML");
    }

    #[test]
    fn test_extract_jmap_body_falls_back_to_html() {
        use crate::jmap::{JmapBodyPart, JmapBodyValue, JmapEmail};
        use std::collections::HashMap;

        let email = JmapEmail {
            id: Some("test".to_string()),
            text_body: None,
            html_body: Some(vec![JmapBodyPart {
                part_id: "html-part".to_string(),
                blob_id: None,
                size: None,
                content_type: Some("text/html".to_string()),
                charset: None,
            }]),
            body_values: Some(HashMap::from([(
                "html-part".to_string(),
                JmapBodyValue {
                    value: "<p>HTML only</p>".to_string(),
                    is_encoding_problem: None,
                    is_truncated: None,
                },
            )])),
            ..Default::default()
        };

        let (body, is_html) = extract_jmap_body(&email);
        assert_eq!(body, "<p>HTML only</p>");
        assert!(is_html, "Should report HTML when falling back to htmlBody");
    }

    #[test]
    fn test_extract_jmap_body_empty_when_no_bodies() {
        use crate::jmap::JmapEmail;

        let email = JmapEmail {
            id: Some("test".to_string()),
            body_values: None,
            ..Default::default()
        };

        let (body, is_html) = extract_jmap_body(&email);
        assert_eq!(body, "");
        assert!(!is_html);
    }

    #[test]
    fn test_unescape_xml_text_basic_entities() {
        // &amp; → &, &lt; → <, &gt; → >, &quot; → ", &apos; → '
        assert_eq!(unescape_xml_text("&amp;"), "&");
        assert_eq!(unescape_xml_text("&lt;"), "<");
        assert_eq!(unescape_xml_text("&gt;"), ">");
        assert_eq!(unescape_xml_text("&quot;"), "\"");
        assert_eq!(unescape_xml_text("&apos;"), "'");
    }

    #[test]
    fn test_unescape_xml_text_multiple_entities() {
        assert_eq!(unescape_xml_text("Tom &amp; Jerry"), "Tom & Jerry");
        assert_eq!(unescape_xml_text("&lt;b&gt;bold&lt;/b&gt;"), "<b>bold</b>");
    }

    #[test]
    fn test_unescape_xml_text_no_entities() {
        assert_eq!(unescape_xml_text("Hello World"), "Hello World");
        assert_eq!(unescape_xml_text(""), "");
    }

    #[test]
    fn test_parse_ews_message_unescapes_xml_entities() {
        let xml = r#"
<t:Message>
 <t:Subject>Q&amp;A: &lt;Important&gt;</t:Subject>
 <t:Body BodyType="Text">A &amp; B &lt; C &gt; D</t:Body>
 <t:ToRecipients>
  <t:Mailbox><t:EmailAddress>user&amp;tag@example.com</t:EmailAddress></t:Mailbox>
 </t:ToRecipients>
</t:Message>"#;
        let msg = parse_ews_message(xml).expect("Should parse message");
        assert_eq!(msg.subject, "Q&A: <Important>");
        assert_eq!(msg.body, "A & B < C > D");
        assert_eq!(msg.to_recipients, vec!["user&tag@example.com"]);
    }

    #[test]
    fn test_eas_collection_id_to_mailbox_role_mapping() {
        assert_eq!(eas_collection_id_to_mailbox_role("2"), Some("inbox"));
        assert_eq!(eas_collection_id_to_mailbox_role("3"), Some("drafts"));
        assert_eq!(eas_collection_id_to_mailbox_role("4"), Some("trash"));
        assert_eq!(eas_collection_id_to_mailbox_role("5"), Some("sent"));
        assert_eq!(eas_collection_id_to_mailbox_role("6"), None); // Outbox
        assert_eq!(eas_collection_id_to_mailbox_role("12"), Some("junk"));
        assert_eq!(eas_collection_id_to_mailbox_role("7"), None); // Tasks, not Junk Email
    }

    #[test]
    fn test_eas_collection_id_to_mailbox_role_unknown_returns_none() {
        assert_eq!(eas_collection_id_to_mailbox_role("99"), None);
    }

    #[test]
    fn test_parse_mime_for_send_simple_plain_text() {
        let mime = "From: \"Alice Doe\" <alice@example.com>\r\n\
                    To: bob@example.com, carol@example.com\r\n\
                    Cc: dave@example.com\r\n\
                    Bcc: eve@example.com\r\n\
                    Subject: =?utf-8?Q?Hello_=E2=9C=93?=\r\n\
                    Message-ID: <msg-1@example.com>\r\n\
                    In-Reply-To: <orig-9@example.com>\r\n\
                    References: <orig-1@example.com> <orig-9@example.com>\r\n\
                    MIME-Version: 1.0\r\n\
                    Content-Type: text/plain; charset=utf-8\r\n\
                    \r\n\
                    Hello world!\r\n";
        let p = parse_mime_for_send(mime.as_bytes()).expect("must parse");
        assert_eq!(p.from, "alice@example.com");
        assert_eq!(p.to, vec!["bob@example.com", "carol@example.com"]);
        assert_eq!(p.cc, vec!["dave@example.com"]);
        assert_eq!(p.bcc, vec!["eve@example.com"]);
        assert_eq!(p.subject, "Hello ✓");
        assert_eq!(p.text_body.trim(), "Hello world!");
        assert!(p.html_body.is_none());
        assert_eq!(p.message_id.as_deref(), Some("msg-1@example.com"));
        assert_eq!(p.in_reply_to, vec!["orig-9@example.com"]);
        assert_eq!(
            p.references,
            vec!["orig-1@example.com", "orig-9@example.com"]
        );
        assert!(p.is_simple, "text-only MIME must be simple");
    }

    #[test]
    fn test_parse_mime_for_send_alternative_text_and_html_is_simple() {
        let mime = "From: alice@example.com\r\n\
                    To: bob@example.com\r\n\
                    Subject: Hi\r\n\
                    MIME-Version: 1.0\r\n\
                    Content-Type: multipart/alternative; boundary=\"b1\"\r\n\
                    \r\n\
                    --b1\r\n\
                    Content-Type: text/plain; charset=utf-8\r\n\
                    \r\n\
                    Plain text body\r\n\
                    --b1\r\n\
                    Content-Type: text/html; charset=utf-8\r\n\
                    \r\n\
                    <p>HTML body</p>\r\n\
                    --b1--\r\n";
        let p = parse_mime_for_send(mime.as_bytes()).expect("must parse");
        assert_eq!(p.text_body.trim(), "Plain text body");
        assert_eq!(
            p.html_body.as_deref().map(str::trim),
            Some("<p>HTML body</p>")
        );
        assert!(
            p.is_simple,
            "multipart/alternative text+html must be simple"
        );
    }

    #[test]
    fn test_parse_mime_for_send_with_attachment_is_not_simple() {
        let mime = "From: alice@example.com\r\n\
                    To: bob@example.com\r\n\
                    Subject: Report\r\n\
                    MIME-Version: 1.0\r\n\
                    Content-Type: multipart/mixed; boundary=\"mb\"\r\n\
                    \r\n\
                    --mb\r\n\
                    Content-Type: text/plain; charset=utf-8\r\n\
                    \r\n\
                    See attached.\r\n\
                    --mb\r\n\
                    Content-Type: application/pdf; name=\"rep.pdf\"\r\n\
                    Content-Disposition: attachment; filename=\"rep.pdf\"\r\n\
                    Content-Transfer-Encoding: base64\r\n\
                    \r\n\
                    AAAABBBB\r\n\
                    --mb--\r\n";
        let p = parse_mime_for_send(mime.as_bytes()).expect("must parse");
        assert!(!p.is_simple, "message with attachment must not be simple");
        assert_eq!(p.to, vec!["bob@example.com"]);
        assert_eq!(p.text_body.trim(), "See attached.");
    }

    #[test]
    fn test_parse_mime_for_send_smime_signed_is_not_simple() {
        let mime = "From: alice@example.com\r\n\
                    To: bob@example.com\r\n\
                    Subject: signed\r\n\
                    MIME-Version: 1.0\r\n\
                    Content-Type: multipart/signed; protocol=\"application/pkcs7-signature\"; boundary=\"sb\"\r\n\
                    \r\n\
                    --sb\r\n\
                    Content-Type: text/plain; charset=utf-8\r\n\
                    \r\n\
                    Signed body\r\n\
                    --sb\r\n\
                    Content-Type: application/pkcs7-signature; name=\"smime.p7s\"\r\n\
                    Content-Transfer-Encoding: base64\r\n\
                    \r\n\
                    AAAABBBBCCCC\r\n\
                    --sb--\r\n";
        let p = parse_mime_for_send(mime.as_bytes()).expect("must parse");
        assert!(!p.is_simple, "S/MIME signed message must not be simple");
    }

    #[test]
    fn test_parse_mime_for_send_garbage_yields_no_envelope() {
        // mail-parser tolerates headerless input, so the structural parse
        // succeeds; what protects delivery is the empty envelope, which
        // send_eas_mime_message rejects before any network send.
        let p = parse_mime_for_send(b"\r\n\r\n").expect("headerless blob still parses");
        assert!(p.to.is_empty() && p.cc.is_empty() && p.bcc.is_empty());
        assert!(p.from.is_empty());
    }

    #[test]
    fn test_parse_eas_sendmail_extracts_smartforward_references() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<SmartForward xmlns="ComposeMail:">
  <ClientId>abc123</ClientId>
  <SaveInSentItems/>
  <Source>
    <FolderId>5</FolderId>
    <ItemId>em-XYZ</ItemId>
    <LongId>xyz</LongId>
  </Source>
  <MIMEData>From: a@b.c</MIMEData>
</SmartForward>"#;
        let req = parse_eas_sendmail(xml).expect("must parse");
        assert_eq!(req.client_id.as_deref(), Some("abc123"));
        assert_eq!(req.mime_data.as_deref(), Some("From: a@b.c"));
        assert!(req.save_in_sent);
        assert_eq!(req.collection_id.as_deref(), Some("5"));
        assert_eq!(req.item_id.as_deref(), Some("em-XYZ"));
    }

    #[test]
    fn test_parse_eas_sendmail_accepts_prefixed_mime_and_mimedata() {
        // Raw XML SendMail bodies are not WBXML-decoded, so the client may
        // namespace-qualify the element. `Mime` is the current name and
        // `MIMEData` the legacy one; both must resolve by local name.
        let prefixed = r#"<?xml version="1.0" encoding="utf-8"?>
<ComposeMail:SendMail xmlns:ComposeMail="ComposeMail:">
  <ComposeMail:ClientId>c-1</ComposeMail:ClientId>
  <ComposeMail:Mime>From: a@b.c</ComposeMail:Mime>
</ComposeMail:SendMail>"#;
        let req = parse_eas_sendmail(prefixed).expect("must parse");
        assert_eq!(req.client_id.as_deref(), Some("c-1"));
        assert_eq!(req.mime_data.as_deref(), Some("From: a@b.c"));

        let legacy =
            r#"<SendMail xmlns="ComposeMail:"><MIMEData>From: x@y.z</MIMEData></SendMail>"#;
        let req = parse_eas_sendmail(legacy).expect("must parse");
        assert_eq!(req.mime_data.as_deref(), Some("From: x@y.z"));
    }

    /// C5 hot path: the common SendMail has a large `Mime` and NO
    /// `Source`/`CollectionId`/`ItemId`. Every field must still resolve — the
    /// single-pass index is what keeps the absent ones from re-tokenising the
    /// whole MIME blob, and this pins the values it returns.
    #[test]
    fn test_parse_eas_sendmail_large_mime_without_source_references() {
        let payload = "QUJD".repeat(256 * 1024); // 1 MiB of base64
        let xml = format!(
            r#"<?xml version="1.0" encoding="utf-8"?>
<SendMail xmlns="ComposeMail:"><ClientId>c-large</ClientId><SaveInSentItems/><Mime>{payload}</Mime></SendMail>"#
        );
        let req = parse_eas_sendmail(&xml).expect("must parse");
        assert_eq!(req.client_id.as_deref(), Some("c-large"));
        assert_eq!(req.mime_data.as_deref(), Some(payload.as_str()));
        assert!(req.save_in_sent);
        assert_eq!(req.collection_id, None);
        assert_eq!(req.item_id, None);

        // Same document, prefixed elements: local-name matching still applies.
        let prefixed = format!(
            r#"<ComposeMail:SendMail xmlns:ComposeMail="ComposeMail:"><ComposeMail:ClientId>p</ComposeMail:ClientId><ComposeMail:Mime>{payload}</ComposeMail:Mime></ComposeMail:SendMail>"#
        );
        let req = parse_eas_sendmail(&prefixed).expect("must parse");
        assert_eq!(req.client_id.as_deref(), Some("p"));
        assert_eq!(req.mime_data.as_deref(), Some(payload.as_str()));
    }

    /// A prefixed `Mime` carrying XML character references must decode to the
    /// exact text the client base64-encoded: `QUJ&#68;` is `QUJD`, and dropping
    /// the reference (the old behaviour) truncated the base64 payload.
    #[test]
    fn test_parse_eas_sendmail_decodes_references_in_prefixed_mime() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<ComposeMail:SendMail xmlns:ComposeMail="ComposeMail:">
  <ComposeMail:ClientId>c&#50;</ComposeMail:ClientId>
  <ComposeMail:Mime>QUJ&#68;</ComposeMail:Mime>
</ComposeMail:SendMail>"#;
        let req = parse_eas_sendmail(xml).expect("must parse");
        assert_eq!(req.client_id.as_deref(), Some("c2"));
        assert_eq!(req.mime_data.as_deref(), Some("QUJD"));

        // Named references resolve too, and CDATA stays literal.
        let named = r#"<SendMail xmlns="ComposeMail:"><Mime>a&amp;b&#x3C;c</Mime></SendMail>"#;
        let req = parse_eas_sendmail(named).expect("must parse");
        assert_eq!(req.mime_data.as_deref(), Some("a&b<c"));
        let cdata = r#"<SendMail xmlns="ComposeMail:"><Mime><![CDATA[a&amp;b]]></Mime></SendMail>"#;
        let req = parse_eas_sendmail(cdata).expect("must parse");
        assert_eq!(req.mime_data.as_deref(), Some("a&amp;b"));
    }

    #[test]
    fn test_mime_header_id_list_strips_brackets() {
        // In mail-parser 1.0 `HeaderValue::TextList` wraps message IDs; the
        // test verifies `mime_header_id_list` splits on whitespace and
        // strips brackets from each ID.
        let raw = b"From: alice@example.com\r\nIn-Reply-To: <a@x> <b@y>\r\n\r\nbody\r\n";
        let msg = mail_parser::MessageParser::new().parse(raw).expect("parse");
        assert_eq!(mime_header_id_list(msg.in_reply_to()), vec!["a@x", "b@y"]);
    }

    #[test]
    fn test_parse_mime_for_send_headerless_defaults_to_simple_text_plain() {
        // RFC 2046 §5.1: no Content-Type header means text/plain. The
        // message must NOT be forced down the raw-relay path.
        let mime =
            "From: alice@example.com\r\nTo: bob@example.com\r\nSubject: hi\r\n\r\nPlain body\r\n";
        let p = parse_mime_for_send(mime.as_bytes()).expect("must parse");
        assert!(p.is_simple, "headerless body must be treated as text/plain");
        assert_eq!(p.text_body.trim(), "Plain body");
        assert_eq!(p.to, vec!["bob@example.com"]);
    }

    #[test]
    fn test_rewrite_mime_headers_strips_bcc_and_folded_continuations() {
        let raw = concat!(
            "From: a@example.com\r\n",
            "Bcc: hidden1@example.com,\r\n",
            "     hidden2@example.com\r\n",
            "To: b@example.com\r\n",
            "Subject: hi\r\n",
            "\r\n",
            "Body bytes: a@example.com hidden1@example.com\r\n"
        )
        .as_bytes();
        let out = rewrite_mime_headers(raw, &[("Bcc", None)]);
        let out_str = String::from_utf8(out.clone()).unwrap();
        let header_block = out_str.split("\r\n\r\n").next().unwrap();
        assert!(!header_block.to_ascii_lowercase().contains("bcc"));
        assert!(!header_block.contains("hidden1"));
        assert!(!header_block.contains("hidden2"));
        // Body is preserved byte-for-byte.
        assert!(out.ends_with(b"Body bytes: a@example.com hidden1@example.com\r\n"));
    }

    #[test]
    fn test_rewrite_mime_headers_replaces_threading_headers() {
        let raw = b"From: a@example.com\r\n\
In-Reply-To: <old@example.com>\r\n\
To: b@example.com\r\n\
\r\n\
Body\r\n";
        let out = rewrite_mime_headers(
            raw,
            &[("In-Reply-To", Some("<orig-9@example.com>".to_string()))],
        );
        let s = String::from_utf8(out).unwrap();
        assert!(s.contains("In-Reply-To: <orig-9@example.com>"));
        assert!(!s.contains("<old@example.com>"));
        assert!(s.starts_with("From: a@example.com\r\n"));
        assert!(s.contains("\r\n\r\nBody\r\n"));
    }

    #[test]
    fn test_rewrite_mime_headers_adds_missing_headers_lf_endings() {
        let raw = b"From: a@example.com\nTo: b@example.com\n\nBody\n";
        let out =
            rewrite_mime_headers(raw, &[("References", Some("<r1@example.com>".to_string()))]);
        let s = String::from_utf8(out).unwrap();
        assert!(s.contains("References: <r1@example.com>\n"));
        assert!(s.ends_with("Body\n"));
    }

    #[test]
    fn test_rewrite_mime_headers_no_replacements_is_identity() {
        let raw = b"From: a@example.com\r\n\r\nBody\r\n";
        assert_eq!(rewrite_mime_headers(raw, &[]), raw.to_vec());
    }

    #[test]
    fn test_is_eas_email_collection_id() {
        // Email folders: 2=Inbox, 3=Drafts, 4=Deleted, 5=Sent, 6=Outbox, 12=Junk
        assert!(is_eas_email_collection_id("2"));
        assert!(is_eas_email_collection_id("3"));
        assert!(is_eas_email_collection_id("4"));
        assert!(is_eas_email_collection_id("5"));
        assert!(is_eas_email_collection_id("6"));
        assert!(is_eas_email_collection_id("12"));
        // Calendar: 1
        assert!(!is_eas_email_collection_id("1"));
        // Unknown
        assert!(!is_eas_email_collection_id("0"));
        assert!(!is_eas_email_collection_id("7"));
        assert!(!is_eas_email_collection_id("99"));
    }

    /// [MS-ASWBXML] code page 2 has no `HasAttachments` token (AttMethod
    /// 0x0A is followed by Body 0x0C), and the Email class does not define
    /// the element ([MS-ASEMAIL] §2.2; its only EAS definition is Find's
    /// §2.2.3.87). The ApplicationData output must therefore never contain
    /// `Email:HasAttachments` — a WBXML Sync response carrying it fails
    /// tag lookup and the request degrades to HTTP 500. The stronger guard
    /// is end-to-end: the rendered ApplicationData (wrapped in the Sync
    /// namespaces) must WBXML-encode without any unknown-tag error.
    #[test]
    fn test_eas_application_data_has_no_unencodable_email_tags() {
        use crate::jmap::{JmapBodyPart, JmapBodyValue};
        let email = JmapEmail {
            id: Some("test".to_string()),
            subject: Some("Round trip".to_string()),
            text_body: Some(vec![JmapBodyPart {
                part_id: "text-part".to_string(),
                blob_id: None,
                size: None,
                content_type: Some("text/plain".to_string()),
                charset: None,
            }]),
            body_values: Some(HashMap::from([(
                "text-part".to_string(),
                JmapBodyValue {
                    value: "Plain body".to_string(),
                    is_encoding_problem: None,
                    is_truncated: None,
                },
            )])),
            ..Default::default()
        };
        let xml = render_jmap_email_as_eas_application_data(&email, "2:abc", "2");
        assert!(
            !xml.contains("HasAttachments"),
            "Email:HasAttachments is not encodable in code page 2:\n{xml}"
        );
        // End-to-end: every element the renderer emits must have a token in
        // its code page, including the AirSyncBase:Body/Attachments blocks.
        let wrapped = format!(
            r#"<Sync xmlns="AirSync:" xmlns:AirSyncBase="AirSyncBase:" xmlns:Email="Email:" xmlns:Email2="Email2:">{xml}</Sync>"#
        );
        crate::wbxml::Wbxml::new()
            .encode(&wrapped)
            .expect("ApplicationData must be WBXML-encodable without unknown tags");
    }

    #[test]
    fn parse_email_mutations_reads_change_and_delete() {
        let xml = r#"<Sync xmlns="AirSync:" xmlns:Email="Email:"><Collections><Collection>
<SyncKey>1</SyncKey><CollectionId>2</CollectionId><DeletesAsMoves/>
<Commands>
  <Change><ServerId>2:100</ServerId><ApplicationData><Email:Read>1</Email:Read></ApplicationData></Change>
  <Delete><ServerId>2:200</ServerId></Delete>
</Commands>
</Collection></Collections></Sync>"#;
        let muts = parse_eas_email_mutations(xml, true);
        assert_eq!(muts.len(), 2);
        match &muts[0] {
            EasEmailMutation::Change {
                server_id,
                app_data,
            } => {
                assert_eq!(server_id, "2:100");
                assert!(app_data.contains("Read>1<"));
            }
            other => panic!("expected Change, got {other:?}"),
        }
        match &muts[1] {
            EasEmailMutation::Delete {
                server_id,
                deletes_as_moves,
            } => {
                assert_eq!(server_id, "2:200");
                assert!(*deletes_as_moves);
            }
            other => panic!("expected Delete, got {other:?}"),
        }
    }

    #[test]
    fn parse_email_mutations_honors_hard_delete_flag() {
        let xml = r#"<Commands><Delete><ServerId>2:9</ServerId></Delete></Commands>"#;
        let muts = parse_eas_email_mutations(xml, false);
        match &muts[0] {
            EasEmailMutation::Delete {
                deletes_as_moves, ..
            } => assert!(!*deletes_as_moves),
            other => panic!("expected Delete, got {other:?}"),
        }
    }

    #[test]
    fn parse_email_mutations_ignores_non_command_change_tags() {
        // A Change nested inside ApplicationData must not be read as a
        // top-level command (the block walker is bounded by <Commands>).
        let xml = r#"<Sync><Collections><Collection><Commands>
          <Change><ServerId>2:1</ServerId><ApplicationData><Email:Read>1</Email:Read></ApplicationData></Change>
        </Commands></Collection></Collections></Sync>"#;
        let muts = parse_eas_email_mutations(xml, true);
        assert_eq!(muts.len(), 1);
    }

    #[test]
    fn parse_email_flag_patch_read_flag_and_complete() {
        let app = r#"<ApplicationData><Email:Read>0</Email:Read>
<Email:Flag><Email:Status>2</Email:Status><Email:FlagType>Follow up</Email:FlagType></Email:Flag></ApplicationData>"#;
        let patch = parse_eas_email_flag_patch(app);
        assert_eq!(patch.read, Some(false));
        assert_eq!(patch.flagged, Some(true));
        assert_eq!(patch.flag_status, Some(2));
        assert_eq!(patch.flag_type.as_deref(), Some("Follow up"));
        assert!(!patch.is_empty());
    }

    #[test]
    fn parse_email_flag_patch_status_one_is_complete() {
        let app = r#"<ApplicationData><Email:Flag><Email:Status>1</Email:Status><Email:CompleteTime>2026-01-01T00:00:00Z</Email:CompleteTime></Email:Flag></ApplicationData>"#;
        let patch = parse_eas_email_flag_patch(app);
        assert_eq!(patch.flagged, Some(true));
        assert_eq!(patch.flag_status, Some(1));
        assert_eq!(patch.complete_time.as_deref(), Some("2026-01-01T00:00:00Z"));
    }

    #[test]
    fn parse_email_flag_patch_empty_flag_clears() {
        let patch =
            parse_eas_email_flag_patch(r#"<ApplicationData><Email:Flag/></ApplicationData>"#);
        assert_eq!(patch.flagged, Some(false));
        assert!(patch.read.is_none());
    }

    #[test]
    fn parse_email_flag_patch_ignores_calendar_status_outside_flag() {
        // A bare <Status> that is not inside <Flag> must not be read as a
        // flag status (Calendar reuses the element name).
        let app = r#"<ApplicationData><Email:Subject>x</Email:Subject><Status>1</Status></ApplicationData>"#;
        let patch = parse_eas_email_flag_patch(app);
        assert_eq!(patch.flag_status, None);
        assert!(patch.is_empty());
    }

    #[test]
    fn parse_email_flag_patch_categories() {
        let app = r#"<ApplicationData><Email:Categories><Email:Category>Work</Email:Category><Email:Category>Urgent</Email:Category></Email:Categories></ApplicationData>"#;
        let patch = parse_eas_email_flag_patch(app);
        assert_eq!(
            patch.categories,
            Some(vec!["Work".to_string(), "Urgent".to_string()])
        );
    }

    #[test]
    fn render_email_mutation_responses_shape() {
        let results = vec![
            EasEmailMutationResult::Change {
                server_id: "2:1".to_string(),
                status: "1",
            },
            EasEmailMutationResult::Delete {
                server_id: "2:2".to_string(),
                status: "8",
            },
        ];
        let xml = render_eas_email_mutation_responses(&results);
        assert!(xml.starts_with("<Responses>"));
        assert!(xml.ends_with("</Responses>"));
        assert!(xml.contains(
            "<Change><Class>Email</Class><ServerId>2:1</ServerId><Status>1</Status></Change>"
        ));
        assert!(xml.contains("<Delete><ServerId>2:2</ServerId><Status>8</Status></Delete>"));
        // WBXML-encodable: every element lives on a declared code page.
        let wrapped = format!(
            r#"<Sync xmlns="AirSync:" xmlns:AirSyncBase="AirSyncBase:" xmlns:Email="Email:"><Collections><Collection><Class>Email</Class><SyncKey>1</SyncKey><CollectionId>2</CollectionId><Status>1</Status>{xml}<Commands></Commands></Collection></Collections></Sync>"#
        );
        crate::wbxml::Wbxml::new()
            .encode(&wrapped)
            .expect("mutation responses must be WBXML-encodable");
    }

    #[test]
    fn inject_collection_responses_places_block_after_status() {
        let response = r#"<Collection><Class>Email</Class><SyncKey>1</SyncKey><CollectionId>2</CollectionId><Status>1</Status><Commands></Commands></Collection>"#;
        let out = inject_collection_responses(response.to_string(), "<Responses><X/></Responses>");
        let status_end = out.find("</Status>").unwrap() + "</Status>".len();
        assert!(out[status_end..].starts_with("<Responses>"));
        assert!(out.contains("<Commands></Commands>"));
        // Empty responses leave the document untouched.
        assert_eq!(
            inject_collection_responses(response.to_string(), ""),
            response
        );
    }

    /// Stub JMAP server exercising the mutation apply path end-to-end: it
    /// answers `GET /session`, records every `Email/set` request body, and
    /// replies per the armed `mode`.
    async fn spawn_email_mutation_stub(
        mode: &'static str,
    ) -> (
        String,
        std::sync::Arc<tokio::sync::Mutex<Vec<serde_json::Value>>>,
    ) {
        use axum::response::Response;
        use axum::routing::{get, post};

        let seen: std::sync::Arc<tokio::sync::Mutex<Vec<serde_json::Value>>> =
            std::sync::Arc::new(tokio::sync::Mutex::new(Vec::new()));

        #[derive(Clone)]
        struct Ctl {
            base: String,
            mode: &'static str,
            seen: std::sync::Arc<tokio::sync::Mutex<Vec<serde_json::Value>>>,
        }

        async fn session(
            axum::Extension(ctl): axum::Extension<Ctl>,
        ) -> axum::Json<serde_json::Value> {
            axum::Json(serde_json::json!({
                "apiUrl": format!("{}/api", ctl.base),
                "downloadUrl": format!("{}/d/{{accountId}}/{{blobId}}", ctl.base),
                "uploadUrl": format!("{}/u/{{accountId}}", ctl.base),
                "eventSourceUrl": format!("{}/e", ctl.base),
                "state": "s",
                "username": "u",
                "accounts": {"a": {"name": "u", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}},
                "primaryAccounts": {"urn:ietf:params:jmap:mail": "a"},
                "capabilities": {}
            }))
        }

        async fn api(axum::Extension(ctl): axum::Extension<Ctl>, body: String) -> Response {
            let req: serde_json::Value =
                serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
            let method = req
                .get("methodCalls")
                .and_then(|m| m.as_array())
                .and_then(|a| a.first())
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            let name = method.get(0).and_then(|v| v.as_str()).unwrap_or("");
            ctl.seen.lock().await.push(method.clone());
            let call_id = method
                .get(2)
                .and_then(|v| v.as_str())
                .unwrap_or("c0")
                .to_string();
            let (mname, args) = if name == "Mailbox/query" {
                (
                    "Mailbox/query",
                    serde_json::json!({"accountId": "a", "ids": ["trash1"]}),
                )
            } else if name == "Email/get" {
                let ids: Vec<String> = method
                    .get(1)
                    .and_then(|a| a.get("ids"))
                    .and_then(|v| v.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                let list: Vec<serde_json::Value> = ids
                    .iter()
                    .map(|i| serde_json::json!({"id": i, "mailboxIds": {"inbox1": true}}))
                    .collect();
                (
                    "Email/get",
                    serde_json::json!({"accountId": "a", "list": list, "notFound": []}),
                )
            } else if name == "Email/set" {
                let ids: Vec<String> = method
                    .get(1)
                    .and_then(|a| a.get("update"))
                    .and_then(|u| u.as_object())
                    .map(|m| m.keys().cloned().collect())
                    .unwrap_or_default();
                let has_destroy = method.get(1).and_then(|a| a.get("destroy")).is_some();
                match ctl.mode {
                    "ok" if has_destroy => {
                        let destroyed: Vec<String> = method
                            .get(1)
                            .and_then(|a| a.get("destroy"))
                            .and_then(|v| v.as_array())
                            .map(|a| {
                                a.iter()
                                    .filter_map(|v| v.as_str().map(str::to_string))
                                    .collect()
                            })
                            .unwrap_or_default();
                        (
                            "Email/set",
                            serde_json::json!({"accountId": "a", "destroyed": destroyed}),
                        )
                    }
                    "ok" => {
                        let updated: serde_json::Map<String, serde_json::Value> = ids
                            .iter()
                            .map(|i| (i.clone(), serde_json::json!(null)))
                            .collect();
                        (
                            "Email/set",
                            serde_json::json!({
                                "accountId": "a",
                                "updated": serde_json::Value::Object(updated)
                            }),
                        )
                    }
                    "method_error" => (
                        "Email/set",
                        serde_json::json!({
                            "accountId": "a",
                            "type": "serverFail",
                            "description": "boom"
                        }),
                    ),
                    "not_updated" => {
                        let nu: serde_json::Map<String, serde_json::Value> = ids
                            .iter()
                            .map(|i| (i.clone(), serde_json::json!({"type": "notFound"})))
                            .collect();
                        (
                            "Email/set",
                            serde_json::json!({"accountId": "a", "notUpdated": nu}),
                        )
                    }
                    _ => ("Email/set", serde_json::json!({"accountId": "a"})),
                }
            } else {
                (name, serde_json::json!({"accountId": "a"}))
            };
            let resp = serde_json::json!({
                "methodResponses": [[mname, args, call_id]],
                "sessionState": "s"
            });
            Response::builder()
                .status(200)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(serde_json::to_vec(&resp).unwrap()))
                .unwrap()
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");
        let ctl = Ctl {
            base: base.clone(),
            mode,
            seen: seen.clone(),
        };
        let app = axum::Router::new()
            .route("/session", get(session))
            .route("/", post(api))
            .layer(axum::Extension(ctl));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (base, seen)
    }

    #[tokio::test]
    async fn apply_email_mutations_sets_seen_and_flag_keywords() {
        let (base, seen) = spawn_email_mutation_stub("ok").await;
        let client = std::sync::Arc::new(crate::jmap::JmapClient::new(&base).unwrap());
        let pw = secrecy::SecretString::from("pw");
        let xml = r#"<Commands>
          <Change><ServerId>em-abc</ServerId><ApplicationData><Email:Read>1</Email:Read><Email:Flag><Email:Status>2</Email:Status></Email:Flag></ApplicationData></Change>
        </Commands>"#;
        let results = apply_eas_email_mutations(&client, "a", "u", &pw, Some("1"), xml, true)
            .await
            .expect("apply mutations");
        assert_eq!(results.len(), 1);
        assert!(matches!(
            &results[0],
            EasEmailMutationResult::Change { status: "1", .. }
        ));
        let calls = seen.lock().await;
        let set = calls
            .iter()
            .find(|c| c.get(0).and_then(|v| v.as_str()) == Some("Email/set"))
            .expect("Email/set must be issued");
        let update = &set[1]["update"]["abc"];
        assert_eq!(update["keywords/$seen"], serde_json::json!(true));
        assert_eq!(update["keywords/$flagged"], serde_json::json!(true));
    }

    #[tokio::test]
    async fn apply_email_mutations_clears_seen_when_read_zero() {
        let (base, seen) = spawn_email_mutation_stub("ok").await;
        let client = std::sync::Arc::new(crate::jmap::JmapClient::new(&base).unwrap());
        let pw = secrecy::SecretString::from("pw");
        let xml = r#"<Commands><Change><ServerId>em-1</ServerId><ApplicationData><Email:Read>0</Email:Read></ApplicationData></Change></Commands>"#;
        let results = apply_eas_email_mutations(&client, "a", "u", &pw, Some("1"), xml, true)
            .await
            .expect("apply mutations");
        assert!(matches!(
            &results[0],
            EasEmailMutationResult::Change { status: "1", .. }
        ));
        let calls = seen.lock().await;
        let set = calls
            .iter()
            .find(|c| c.get(0).and_then(|v| v.as_str()) == Some("Email/set"))
            .unwrap();
        // A presence check, not indexing: JSON indexing also yields `Null` for
        // a key that is absent, which would pass if the patch never cleared it.
        assert_eq!(
            set[1]["update"]["1"].get("keywords/$seen"),
            Some(&serde_json::json!(null))
        );
    }

    #[tokio::test]
    async fn apply_email_mutations_reports_not_found_for_unknown_server_id() {
        let (base, _seen) = spawn_email_mutation_stub("ok").await;
        let client = std::sync::Arc::new(crate::jmap::JmapClient::new(&base).unwrap());
        let pw = secrecy::SecretString::from("pw");
        let xml = r#"<Commands><Change><ServerId>2:999</ServerId><ApplicationData><Email:Read>1</Email:Read></ApplicationData></Change></Commands>"#;
        let results = apply_eas_email_mutations(&client, "a", "u", &pw, Some("1"), xml, true)
            .await
            .expect("apply mutations");
        assert!(matches!(
            &results[0],
            EasEmailMutationResult::Change { status: "8", .. }
        ));
    }

    #[tokio::test]
    async fn apply_email_mutations_maps_method_error_to_conversion_error() {
        let (base, _seen) = spawn_email_mutation_stub("method_error").await;
        let client = std::sync::Arc::new(crate::jmap::JmapClient::new(&base).unwrap());
        let pw = secrecy::SecretString::from("pw");
        let xml = r#"<Commands><Change><ServerId>em-1</ServerId><ApplicationData><Email:Read>1</Email:Read></ApplicationData></Change></Commands>"#;
        let results = apply_eas_email_mutations(&client, "a", "u", &pw, Some("1"), xml, true)
            .await
            .expect("apply mutations");
        assert!(matches!(
            &results[0],
            EasEmailMutationResult::Change { status: "6", .. }
        ));
    }

    #[tokio::test]
    async fn apply_email_mutations_delete_moves_to_trash_by_default() {
        let (base, seen) = spawn_email_mutation_stub("ok").await;
        let client = std::sync::Arc::new(crate::jmap::JmapClient::new(&base).unwrap());
        let pw = secrecy::SecretString::from("pw");
        let xml = r#"<Commands><Delete><ServerId>em-7</ServerId></Delete></Commands>"#;
        let results = apply_eas_email_mutations(&client, "a", "u", &pw, Some("inbox1"), xml, true)
            .await
            .expect("apply mutations");
        assert!(matches!(
            &results[0],
            EasEmailMutationResult::Delete { status: "1", .. }
        ));
        let calls = seen.lock().await;
        // DeletesAsMoves => Email/set with mailboxIds pointing at trash, not a
        // destroy.
        let set = calls
            .iter()
            .find(|c| {
                c.get(0).and_then(|v| v.as_str()) == Some("Email/set") && c[1]["update"].is_object()
            })
            .expect("move must issue Email/set update");
        assert_eq!(
            set[1]["update"]["7"]["mailboxIds/trash1"],
            serde_json::json!(true)
        );
        // Presence check: indexing would also yield `Null` for an absent key,
        // so this would pass even if the source mailbox were never removed.
        assert_eq!(
            set[1]["update"]["7"].get("mailboxIds/inbox1"),
            Some(&serde_json::json!(null))
        );
        // ...and NOTHING else: a Delete-as-move must not rewrite the message's
        // other memberships (a shared/project folder would silently lose it).
        let patch = set[1]["update"]["7"]
            .as_object()
            .expect("the move patch must be an object");
        assert_eq!(
            patch.len(),
            2,
            "only the source and Trash may be touched: {patch:?}"
        );
    }

    #[tokio::test]
    async fn apply_email_mutations_hard_delete_destroys() {
        let (base, seen) = spawn_email_mutation_stub("ok").await;
        let client = std::sync::Arc::new(crate::jmap::JmapClient::new(&base).unwrap());
        let pw = secrecy::SecretString::from("pw");
        let xml = r#"<Commands><Delete><ServerId>em-7</ServerId></Delete></Commands>"#;
        let results = apply_eas_email_mutations(&client, "a", "u", &pw, Some("inbox1"), xml, false)
            .await
            .expect("apply mutations");
        assert!(matches!(
            &results[0],
            EasEmailMutationResult::Delete { status: "1", .. }
        ));
        let calls = seen.lock().await;
        let set = calls
            .iter()
            .find(|c| c.get(0).and_then(|v| v.as_str()) == Some("Email/set"))
            .expect("destroy must issue Email/set");
        assert!(set[1]["destroy"].is_array());
    }

    #[tokio::test]
    async fn apply_email_mutations_unresolved_collection_skips_delete_but_applies_change() {
        let (base, seen) = spawn_email_mutation_stub("ok").await;
        let client = std::sync::Arc::new(crate::jmap::JmapClient::new(&base).unwrap());
        let pw = secrecy::SecretString::from("pw");
        let xml = r#"<Commands>
          <Change><ServerId>em-1</ServerId><ApplicationData><Email:Read>1</Email:Read></ApplicationData></Change>
          <Delete><ServerId>em-7</ServerId></Delete>
        </Commands>"#;
        let results = apply_eas_email_mutations(&client, "a", "u", &pw, None, xml, true)
            .await
            .expect("apply mutations");
        assert_eq!(results.len(), 2);
        assert!(matches!(
            &results[0],
            EasEmailMutationResult::Change { status: "1", .. }
        ));
        // The raw EAS CollectionId must never be compared with backend
        // mailbox ids, so the Delete applies nothing and stays retryable.
        assert!(matches!(
            &results[1],
            EasEmailMutationResult::Delete { status: "6", .. }
        ));
        // `deletes_as_moves = true` would express an unintended Delete as an
        // `Email/set` UPDATE (a mailboxIds move), not a `destroy` array — so the
        // assertion pins the EXACT set of Email/set calls: one keyword update
        // for the Change's em-1 and nothing else.
        let calls = seen.lock().await;
        let sets: Vec<&serde_json::Value> = calls
            .iter()
            .filter(|c| c.get(0).and_then(|v| v.as_str()) == Some("Email/set"))
            .map(|c| &c[1])
            .collect();
        assert_eq!(
            sets.len(),
            1,
            "the unresolved Delete must issue no Email/set at all: {sets:?}"
        );
        let update = sets[0]
            .get("update")
            .and_then(|v| v.as_object())
            .expect("the sole Email/set must be the keyword update");
        let changed_id = crate::email::jmap_id_from_email_server_id("em-1")
            .expect("em-1 is a gateway email ServerId");
        assert_eq!(
            update.keys().collect::<Vec<_>>(),
            vec![&changed_id],
            "only the Change's message may be patched: {update:?}"
        );
        assert!(
            sets[0].get("destroy").is_none(),
            "an unresolved source must never destroy the message"
        );
    }

    #[tokio::test]
    async fn apply_email_mutations_empty_when_no_commands() {
        let (base, seen) = spawn_email_mutation_stub("ok").await;
        let client = std::sync::Arc::new(crate::jmap::JmapClient::new(&base).unwrap());
        let pw = secrecy::SecretString::from("pw");
        let xml = r#"<Sync><Collections><Collection><SyncKey>1</SyncKey></Collection></Collections></Sync>"#;
        let results = apply_eas_email_mutations(&client, "a", "u", &pw, Some("1"), xml, true)
            .await
            .expect("apply mutations");
        assert!(results.is_empty());
        assert!(
            seen.lock().await.is_empty(),
            "no JMAP call for an empty Sync"
        );
    }
}
