//! MAPI draft composition state and RFC 5322 serialisation.
//!
//! Classic Outlook composes a message through a ROP chain:
//!
//! ```text
//! RopCreateMessage
//!   RopSetProperties            (subject, importance)
//!   RopOpenStream(PR_BODY|PR_BODY_HTML) + RopWriteStream …
//!   RopCreateAttachment
//!     RopSetProperties          (name, MIME tag, content id, disposition)
//!     RopOpenStream(PR_ATTACH_DATA_BIN) + RopWriteStream …
//!     RopSaveChangesAttachment
//!   RopDeleteAttachment         (when the user removes one)
//! RopSaveChangesMessage
//! ```
//!
//! JMAP cannot patch the content of a stored Email (RFC 8621 §4.6: `textBody`,
//! `htmlBody` and `attachments` are immutable after creation), so the only
//! compliant way to persist a composed message is to serialise the whole
//! message to RFC 5322 and `Email/import` it. This module owns the staged
//! state for one open message handle and builds that MIME document.
//!
//! The staged state is deliberately bounded: a hostile or buggy client must
//! not be able to make the gateway allocate without limit. Each attachment is
//! capped at the configured `max_attachment_bytes` by the stream layer, and
//! the SUM of all staged attachment bytes is capped here so one compose
//! session cannot pin an unbounded amount of memory.

use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use lettre::message::header::{self, ContentTransferEncoding};
use lettre::message::{Mailbox, Message, MultiPart, SinglePart};

use crate::jmap::{JmapAttachment, JmapBodyPart, JmapBodyValue, JmapEmail, JmapEmailAddress};

/// Hard ceiling on the number of attachments staged for one message. Real
/// messages carry a handful; the cap keeps the per-save serialisation and the
/// attachment table bounded.
pub const MAX_COMPOSE_ATTACHMENTS: usize = 256;

/// Hard ceiling on the number of recipients staged for one message.
pub const MAX_COMPOSE_RECIPIENTS: usize = 512;

/// Envelope-only destination used to satisfy lettre when a draft has no
/// recipient yet. It never reaches the serialised headers (`Bcc` is omitted)
/// and `.invalid` is a reserved, non-deliverable TLD (RFC 2606 §2).
const NO_RECIPIENT_PLACEHOLDER: &str = "undisclosed-recipients@invalid";

/// Recipient classes carried in `PidTagRecipientType` ([MS-OXOMSG] §2.2.3.1.2).
pub const RECIPIENT_TO: u8 = 1;
pub const RECIPIENT_CC: u8 = 2;
pub const RECIPIENT_BCC: u8 = 3;

/// One recipient staged on a message being composed, as written by
/// `RopModifyRecipients` ([MS-OXCROPS] §2.2.6.5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComposeRecipient {
    /// The client-assigned `RowId`; a later row with the same id replaces it.
    pub row_id: u32,
    /// `RECIPIENT_TO` / `RECIPIENT_CC` / `RECIPIENT_BCC`.
    pub recipient_type: u8,
    /// `PidTagDisplayName`, when the row carried one.
    pub name: String,
    /// `PidTagEmailAddress` (the SMTP address for the SMTP address type).
    pub email: String,
}

impl ComposeRecipient {
    /// RFC 5322 form of the recipient: `Name <addr>` when a display name is
    /// present and does not simply repeat the address, else the bare address.
    pub fn mailbox(&self) -> String {
        let name = self.name.trim();
        if name.is_empty() || name.eq_ignore_ascii_case(self.email.trim()) {
            self.email.clone()
        } else {
            format!("{} <{}>", quote_display_name(name), self.email)
        }
    }
}

/// Decode a body stream's bytes using the property type the client opened it
/// with. `PT_UNICODE` is UTF-16LE (a trailing NUL terminator, if the client
/// wrote one, is dropped); every other type is treated as UTF-8, which is what
/// Outlook uses for `PidTagHtml` and for `PidTagBody` when it is `PT_STRING8`
/// with `PidTagInternetCodepage` = 65001. Undecodable bytes become U+FFFD
/// rather than failing the save, so one bad byte never loses the message.
fn decode_body_bytes(bytes: &[u8], property_type: crate::mapi::data::PropertyType) -> String {
    use crate::mapi::data::PropertyType;
    if property_type != PropertyType::PTYP_STRING {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    let mut units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .collect();
    while units.last() == Some(&0) {
        units.pop();
    }
    let text = String::from_utf16_lossy(&units);
    text.strip_prefix('\u{feff}')
        .map(str::to_string)
        .unwrap_or(text)
}

/// Quote a display name for the `Name <addr>` form when it contains
/// characters that are specials under RFC 5322 §3.2.4.
fn quote_display_name(name: &str) -> String {
    const SPECIALS: &[char] = &[
        '(', ')', '<', '>', '[', ']', ':', ';', '@', '\\', ',', '.', '"',
    ];
    let needs_quote = name
        .chars()
        .any(|c| SPECIALS.contains(&c) || c.is_control());
    if needs_quote {
        format!("\"{}\"", name.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        name.to_string()
    }
}

/// One attachment staged on a message being composed.
///
/// `data` is `Some` once the bytes are known in memory (a MAPI-created
/// attachment, or a JMAP-native attachment whose blob was downloaded for a
/// content rebuild). `blob_id` is set for a JMAP-native attachment so the
/// bytes can be fetched lazily with `JmapClient::download_blob_range`.
#[derive(Clone)]
pub struct ComposeAttachment {
    /// `PR_ATTACH_NUM` of this attachment.
    pub attach_num: u32,
    pub name: String,
    pub content_type: String,
    /// `PR_ATTACH_CONTENT_ID` (without angle brackets), for inline parts.
    pub content_id: Option<String>,
    /// `PR_ATTACH_DISPOSITION` (`inline` / `attachment`).
    pub disposition: Option<String>,
    /// JMAP blob id of an already-stored attachment.
    pub blob_id: Option<String>,
    /// Declared size from the backend (JMAP-native attachments).
    pub size: Option<u64>,
    /// In-memory bytes, when known.
    pub data: Option<Arc<Vec<u8>>>,
}

impl std::fmt::Debug for ComposeAttachment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ComposeAttachment")
            .field("attach_num", &self.attach_num)
            .field("name", &self.name)
            .field("content_type", &self.content_type)
            .field("content_id", &self.content_id)
            .field("disposition", &self.disposition)
            .field("blob_id", &self.blob_id)
            .field("size", &self.size)
            .field("data_len", &self.data.as_ref().map(|d| d.len()))
            .finish()
    }
}

impl ComposeAttachment {
    /// Whether the part is meant to be referenced from the HTML body
    /// (`Content-Disposition: inline`), i.e. a `multipart/related` part
    /// rather than a `multipart/mixed` attachment.
    pub fn is_inline(&self) -> bool {
        self.disposition
            .as_deref()
            .is_some_and(|d| d.eq_ignore_ascii_case("inline"))
    }

    /// View of an attachment the backend already stores. `data` stays `None`
    /// so the bytes are fetched lazily from `blob_id` at the next rebuild.
    pub fn from_jmap(attach_num: u32, att: &JmapAttachment) -> Self {
        Self {
            attach_num,
            name: att.name.clone().unwrap_or_default(),
            content_type: att.content_type.clone().unwrap_or_default(),
            content_id: att.cid.clone(),
            disposition: att.disposition.clone(),
            blob_id: att.blob_id.clone(),
            size: att.size,
            data: None,
        }
    }

    pub fn new(attach_num: u32, name: String, content_type: String) -> Self {
        Self {
            attach_num,
            name,
            content_type,
            content_id: None,
            disposition: None,
            blob_id: None,
            size: None,
            data: None,
        }
    }

    /// Effective byte length: the in-memory buffer when present, else the
    /// backend-declared size.
    pub fn len(&self) -> u64 {
        match (&self.data, self.size) {
            (Some(d), _) => d.len() as u64,
            (None, Some(s)) => s,
            (None, None) => 0,
        }
    }

    /// Whether nothing has been staged for this attachment yet.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Effective content type, falling back to a name-derived guess.
    pub fn effective_content_type(&self) -> String {
        let declared = self.content_type.trim();
        if !declared.is_empty() {
            return declared.to_string();
        }
        if self.name.is_empty() {
            "application/octet-stream".to_string()
        } else {
            crate::attachment::mime_type_for_filename(&self.name).to_string()
        }
    }

    /// JMAP view of this attachment (for `store::attachment_to_cells` and the
    /// attachment table).
    pub fn as_jmap(&self) -> JmapAttachment {
        JmapAttachment {
            id: None,
            blob_id: self.blob_id.clone(),
            size: Some(self.len()),
            content_type: Some(self.effective_content_type()),
            name: if self.name.is_empty() {
                None
            } else {
                Some(self.name.clone())
            },
            cid: self.content_id.clone(),
            disposition: self.disposition.clone(),
        }
    }
}

/// Staged state of one message being composed (or edited).
#[derive(Clone, Debug)]
pub struct ComposeMessage {
    pub subject: String,
    /// `$important` keyword to set on the imported draft.
    pub important: bool,
    /// Staged recipients in `RowId` order (`RopModifyRecipients` /
    /// `RopRemoveAllRecipients`).
    pub recipients: Vec<ComposeRecipient>,
    pub body_text: Option<String>,
    pub body_html: Option<String>,
    pub attachments: Vec<ComposeAttachment>,
    /// Next `PR_ATTACH_NUM` to hand out.
    pub next_attach_num: u32,
    /// True once the state mirrors the backend message (or is a brand-new
    /// message), so a save knows whether it must load the current content.
    pub initialized: bool,
    /// True when a staged change (attachment, subject, body) needs a content
    /// write at the next `RopSaveChangesMessage`.
    pub dirty: bool,
    /// Unique token for the current save attempt; the derived `Message-ID`
    /// lets a retry after a lost response find the message it may already
    /// have imported.
    pub generation: String,
    /// True when an `Email/import` for `generation` was sent but its outcome
    /// was not confirmed.
    pub import_attempted: bool,
    /// Total staged attachment bytes, maintained by [`Self::recount`].
    pub total_attachment_bytes: usize,
}

impl ComposeMessage {
    /// Fresh empty state for a message created by `RopCreateMessage`.
    pub fn new() -> Self {
        Self {
            subject: String::new(),
            important: false,
            recipients: Vec::new(),
            body_text: None,
            body_html: None,
            attachments: Vec::new(),
            next_attach_num: 0,
            initialized: true,
            dirty: false,
            generation: new_generation(),
            import_attempted: false,
            total_attachment_bytes: 0,
        }
    }

    /// Load the current content of a stored draft so a save can rebuild it
    /// without losing the parts the client did not touch.
    ///
    /// Fails closed when a body value the server returned is truncated: a
    /// rebuild from a truncated value would silently drop the tail of the
    /// user's message.
    pub fn from_email(email: &JmapEmail) -> Result<Self> {
        if let Some(values) = &email.body_values
            && values.values().any(|v| v.is_truncated == Some(true))
        {
            return Err(anyhow!(
                "backend returned a truncated body value; refusing to rebuild the draft from it"
            ));
        }
        let mut attachments = Vec::with_capacity(
            email
                .attachments
                .as_ref()
                .map(|a| a.len().min(MAX_COMPOSE_ATTACHMENTS))
                .unwrap_or(0),
        );
        for (idx, att) in email
            .attachments
            .as_deref()
            .unwrap_or_default()
            .iter()
            .take(MAX_COMPOSE_ATTACHMENTS)
            .enumerate()
        {
            attachments.push(ComposeAttachment::from_jmap(
                u32::try_from(idx).unwrap_or(u32::MAX),
                att,
            ));
        }
        let next_attach_num = u32::try_from(attachments.len()).unwrap_or(u32::MAX);
        let mut out = Self {
            subject: email.subject.clone().unwrap_or_default(),
            important: email
                .keywords
                .as_ref()
                .is_some_and(|k| k.contains_key("$important")),
            recipients: recipients_from_email(email),
            body_text: crate::mapi::store::email_body_text(email),
            // Keep the stored markup for persistence. The client-facing
            // property/stream projections sanitise it in `body_html_for_client`.
            body_html: crate::mapi::store::email_body_html(email),
            attachments,
            next_attach_num,
            initialized: true,
            dirty: false,
            generation: new_generation(),
            import_attempted: false,
            total_attachment_bytes: 0,
        };
        out.recount();
        Ok(out)
    }

    /// Sanitised HTML projection for the client. `body_html` itself stays as
    /// the stored value so an unrelated save does not persist the lossy filter.
    pub fn body_html_for_client(&self) -> Option<String> {
        self.body_html
            .as_ref()
            .map(|html| crate::html::sanitize_html(html))
    }

    /// Recompute [`Self::total_attachment_bytes`].
    pub fn recount(&mut self) {
        self.total_attachment_bytes = self
            .attachments
            .iter()
            .fold(0usize, |acc, a| acc.saturating_add(a.len() as usize));
    }

    /// Stage a new attachment, returning its `PR_ATTACH_NUM`.
    ///
    /// Returns `None` when the attachment ceiling is reached; the caller
    /// answers `NotEnoughMemory` rather than growing without bound.
    pub fn add_attachment(&mut self) -> Option<u32> {
        if self.attachments.len() >= MAX_COMPOSE_ATTACHMENTS {
            return None;
        }
        let num = self.next_attach_num;
        self.next_attach_num = self.next_attach_num.saturating_add(1);
        self.attachments
            .push(ComposeAttachment::new(num, String::new(), String::new()));
        self.dirty = true;
        Some(num)
    }

    pub fn attachment(&self, attach_num: u32) -> Option<&ComposeAttachment> {
        self.attachments.iter().find(|a| a.attach_num == attach_num)
    }

    pub fn attachment_mut(&mut self, attach_num: u32) -> Option<&mut ComposeAttachment> {
        self.attachments
            .iter_mut()
            .find(|a| a.attach_num == attach_num)
    }

    pub fn remove_attachment(&mut self, attach_num: u32) -> bool {
        let before = self.attachments.len();
        self.attachments.retain(|a| a.attach_num != attach_num);
        let removed = self.attachments.len() != before;
        if removed {
            self.recount();
            self.dirty = true;
        }
        removed
    }

    /// Stage (or replace) a recipient row. Returns `false` when the ceiling
    /// is reached, in which case the caller answers `NotEnoughMemory`.
    pub fn upsert_recipient(
        &mut self,
        row_id: u32,
        recipient_type: u8,
        name: String,
        email: String,
    ) -> bool {
        if let Some(existing) = self.recipients.iter_mut().find(|r| r.row_id == row_id) {
            existing.recipient_type = recipient_type;
            existing.name = name;
            existing.email = email;
            self.dirty = true;
            return true;
        }
        if self.recipients.len() >= MAX_COMPOSE_RECIPIENTS {
            return false;
        }
        self.recipients.push(ComposeRecipient {
            row_id,
            recipient_type,
            name,
            email,
        });
        self.recipients.sort_by_key(|r| r.row_id);
        self.dirty = true;
        true
    }

    /// Remove one recipient row. Returns whether a row was removed.
    pub fn remove_recipient(&mut self, row_id: u32) -> bool {
        let before = self.recipients.len();
        self.recipients.retain(|r| r.row_id != row_id);
        let removed = self.recipients.len() != before;
        if removed {
            self.dirty = true;
        }
        removed
    }

    /// Drop every staged recipient (`RopRemoveAllRecipients`).
    pub fn clear_recipients(&mut self) {
        if !self.recipients.is_empty() {
            self.recipients.clear();
            self.dirty = true;
        }
    }

    /// Addresses of one recipient class, in row order.
    pub fn addrs_of(&self, recipient_type: u8) -> Vec<String> {
        self.recipients
            .iter()
            .filter(|r| r.recipient_type == recipient_type)
            .map(ComposeRecipient::mailbox)
            .collect()
    }

    pub fn to_addrs(&self) -> Vec<String> {
        self.addrs_of(RECIPIENT_TO)
    }

    pub fn cc_addrs(&self) -> Vec<String> {
        self.addrs_of(RECIPIENT_CC)
    }

    pub fn bcc_addrs(&self) -> Vec<String> {
        self.addrs_of(RECIPIENT_BCC)
    }

    /// Replace a body part from a dirty stream's bytes.
    ///
    /// `property_type` is the type the client opened the stream with: Outlook
    /// writes `PidTagBody` as `PT_UNICODE` (UTF-16LE) and `PidTagHtml` as
    /// `PT_BINARY`/`PT_STRING8` carrying UTF-8 (`PR_INTERNET_CPID` = 65001),
    /// so the encoding has to follow the tag instead of assuming UTF-8.
    pub fn set_body(
        &mut self,
        is_html: bool,
        bytes: Vec<u8>,
        property_type: crate::mapi::data::PropertyType,
    ) {
        let text = decode_body_bytes(&bytes, property_type);
        if is_html {
            self.body_html = Some(text);
        } else {
            self.body_text = Some(text);
        }
        self.dirty = true;
    }

    /// Replace the body from a client-written `PR_RTF_COMPRESSED` stream.
    ///
    /// The bytes are a genuine MS-OXRTFCP `RTFCOMPRESSED` stream; they are
    /// decompressed and rendered to BOTH a plain-text and an HTML part so the
    /// JMAP import persists readable content and a later read re-synthesises
    /// an equivalent RTF (round-trip of the rich content). A malformed stream
    /// is a typed error, never a panic.
    pub fn set_rtf_body(&mut self, compressed: &[u8]) -> Result<()> {
        let raw = crate::mapi::rtf::decompress(compressed)
            .map_err(|e| anyhow!("invalid compressed RTF body: {e}"))?;
        self.body_html = Some(crate::mapi::rtf::rtf_to_html(&raw));
        self.body_text = Some(crate::mapi::rtf::rtf_to_plain(&raw));
        self.dirty = true;
        Ok(())
    }

    /// True when every staged attachment already carries its bytes, so a save
    /// can serialise without further backend reads.
    pub fn attachments_loaded(&self) -> bool {
        self.attachments.iter().all(|a| a.data.is_some())
    }

    /// JMAP view of the staged message, used by the MAPI property readers so
    /// a client reading back what it just wrote sees its own values.
    pub fn as_jmap_email(&self, username: &str, mailbox_id: &str) -> JmapEmail {
        let mut body_values = std::collections::HashMap::new();
        let mut text_body = None;
        let mut html_body = None;
        if let Some(text) = &self.body_text {
            body_values.insert(
                "text".to_string(),
                JmapBodyValue {
                    value: text.clone(),
                    is_encoding_problem: None,
                    is_truncated: None,
                },
            );
            text_body = Some(vec![JmapBodyPart {
                part_id: "text".to_string(),
                blob_id: None,
                size: None,
                content_type: Some("text/plain".to_string()),
                charset: Some("utf-8".to_string()),
            }]);
        }
        if let Some(html) = &self.body_html {
            body_values.insert(
                "html".to_string(),
                JmapBodyValue {
                    value: html.clone(),
                    is_encoding_problem: None,
                    is_truncated: None,
                },
            );
            html_body = Some(vec![JmapBodyPart {
                part_id: "html".to_string(),
                blob_id: None,
                size: None,
                content_type: Some("text/html".to_string()),
                charset: Some("utf-8".to_string()),
            }]);
        }
        let mut keywords = std::collections::HashMap::new();
        keywords.insert("$draft".to_string(), true);
        if self.important {
            keywords.insert("$important".to_string(), true);
        }
        let mut mailbox_ids = std::collections::HashMap::new();
        if !mailbox_id.is_empty() {
            mailbox_ids.insert(mailbox_id.to_string(), true);
        }
        JmapEmail {
            id: None,
            blob_id: None,
            thread_id: None,
            mailbox_ids: Some(mailbox_ids),
            keywords: Some(keywords),
            size: None,
            received_at: None,
            sent_at: None,
            has_attachment: Some(!self.attachments.is_empty()),
            from: Some(vec![JmapEmailAddress {
                name: None,
                email: Some(username.to_string()),
            }]),
            to: Some(address_objects(&self.recipients, RECIPIENT_TO)),
            cc: Some(address_objects(&self.recipients, RECIPIENT_CC)),
            bcc: Some(address_objects(&self.recipients, RECIPIENT_BCC)),
            reply_to: None,
            subject: Some(self.subject.clone()),
            preview: None,
            body_values: Some(body_values),
            text_body,
            html_body,
            attachments: Some(self.attachments.iter().map(|a| a.as_jmap()).collect()),
            body_structure: None,
            header_raw: None,
            sender: None,
            message_id: None,
            in_reply_to: None,
            references: None,
        }
    }

    /// Serialise the staged message to an RFC 5322 document.
    ///
    /// `message_id` must include the angle brackets (RFC 5322 §3.6.4). The
    /// caller derives it from [`Self::generation`] so a retry after a lost
    /// `Email/import` response can find the message it may already have
    /// created.
    pub fn build_mime(&self, username: &str, message_id: &str) -> Result<Vec<u8>> {
        let from: Mailbox = username
            .parse()
            .with_context(|| format!("invalid From address {username:?}"))?;
        let mut builder = Message::builder()
            .from(from)
            .date_now()
            .message_id(Some(message_id.to_string()))
            .subject(self.subject.clone());
        let mut destinations = 0usize;
        for addr in self.to_addrs() {
            builder = builder.to(parse_mailbox(&addr)?);
            destinations += 1;
        }
        for addr in self.cc_addrs() {
            builder = builder.cc(parse_mailbox(&addr)?);
            destinations += 1;
        }
        for addr in self.bcc_addrs() {
            builder = builder.bcc(parse_mailbox(&addr)?);
            destinations += 1;
        }
        if destinations == 0 {
            // A draft may legitimately have no recipient yet, but lettre
            // refuses to build an envelope without a destination. `Bcc` is
            // never written to the output headers, so a reserved-TLD
            // placeholder keeps the saved draft byte-clean and unsendable by
            // accident.
            builder = builder.bcc(parse_mailbox(NO_RECIPIENT_PLACEHOLDER)?);
        }

        // Body: text and/or HTML. When both are present the client is
        // composing rich text, so emit multipart/alternative.
        let text_part = self.body_text.as_ref().map(|t| {
            SinglePart::builder()
                .content_type(header::ContentType::TEXT_PLAIN)
                .body(t.clone())
        });
        let html_part = self.body_html.as_ref().map(|h| {
            SinglePart::builder()
                .content_type(header::ContentType::TEXT_HTML)
                .body(h.clone())
        });
        let body = match (text_part, html_part) {
            (Some(t), Some(h)) => {
                Body::Alternative(MultiPart::alternative().singlepart(t).singlepart(h))
            }
            (Some(t), None) => Body::Single(t),
            (None, Some(h)) => Body::Single(h),
            (None, None) => Body::Single(
                SinglePart::builder()
                    .content_type(header::ContentType::TEXT_PLAIN)
                    .body(String::new()),
            ),
        };

        // An inline part is only addressable (and only belongs in a
        // multipart/related, RFC 2387 §1) when it carries a Content-ID the
        // HTML body can reference as `cid:`. Everything else is a regular
        // attachment.
        let (inline, regular): (Vec<&ComposeAttachment>, Vec<&ComposeAttachment>) =
            self.attachments.iter().partition(|att| {
                att.is_inline()
                    && att.content_id.as_deref().is_some_and(|cid| {
                        !cid.trim().trim_matches(|c| c == '<' || c == '>').is_empty()
                    })
            });
        let content = if inline.is_empty() {
            body
        } else {
            let mut related = match body {
                Body::Single(part) => MultiPart::related().singlepart(part),
                Body::Alternative(multi) => MultiPart::related().multipart(multi),
            };
            for att in &inline {
                related = related.singlepart(attachment_part(att)?);
            }
            Body::Alternative(related)
        };
        let message = if regular.is_empty() {
            match content {
                Body::Single(part) => builder
                    .singlepart(part)
                    .context("building the composed message")?,
                Body::Alternative(multi) => builder
                    .multipart(multi)
                    .context("building the composed message")?,
            }
        } else {
            let mut mixed = match content {
                Body::Single(part) => MultiPart::mixed().singlepart(part),
                Body::Alternative(multi) => MultiPart::mixed().multipart(multi),
            };
            for att in &regular {
                mixed = mixed.singlepart(attachment_part(att)?);
            }
            builder
                .multipart(mixed)
                .context("building the composed message")?
        };
        Ok(message.formatted())
    }
}

/// The body container of a composed message.
enum Body {
    Single(SinglePart),
    Alternative(MultiPart),
}

impl Default for ComposeMessage {
    fn default() -> Self {
        Self::new()
    }
}

fn attachment_part(att: &ComposeAttachment) -> Result<SinglePart> {
    let data = att
        .data
        .as_ref()
        .ok_or_else(|| anyhow!("attachment {} has no bytes staged", att.attach_num))?;
    let content_type = header::ContentType::parse(&att.effective_content_type())
        .unwrap_or(header::ContentType::parse("application/octet-stream")?);
    let disposition = if att
        .disposition
        .as_deref()
        .is_some_and(|d| d.eq_ignore_ascii_case("inline"))
    {
        if att.name.is_empty() {
            header::ContentDisposition::inline()
        } else {
            header::ContentDisposition::inline_with_name(&att.name)
        }
    } else if att.name.is_empty() {
        header::ContentDisposition::attachment("attachment")
    } else {
        header::ContentDisposition::attachment(&att.name)
    };
    let mut part = SinglePart::builder()
        .header(content_type)
        .header(disposition)
        .header(ContentTransferEncoding::Base64);
    if let Some(cid) = &att.content_id {
        let cid = cid.trim().trim_matches(|c| c == '<' || c == '>');
        if !cid.is_empty() {
            part = part.header(header::ContentId::from(format!("<{cid}>")));
        }
    }
    Ok(part.body(data.as_ref().clone()))
}

fn parse_mailbox(addr: &str) -> Result<Mailbox> {
    addr.trim()
        .parse()
        .with_context(|| format!("invalid recipient address {addr:?}"))
}

/// Seed the recipient list from a stored Email, keeping each address's
/// display name. Row ids are assigned in `To`, `Cc`, `Bcc` order.
fn recipients_from_email(email: &JmapEmail) -> Vec<ComposeRecipient> {
    let mut out = Vec::new();
    let mut next_row_id = 0u32;
    for (list, recipient_type) in [
        (&email.to, RECIPIENT_TO),
        (&email.cc, RECIPIENT_CC),
        (&email.bcc, RECIPIENT_BCC),
    ] {
        for addr in list.as_deref().unwrap_or_default() {
            let Some(address) = addr.email.as_deref().map(str::trim) else {
                continue;
            };
            if address.is_empty() {
                continue;
            }
            if out.len() >= MAX_COMPOSE_RECIPIENTS {
                return out;
            }
            out.push(ComposeRecipient {
                row_id: next_row_id,
                recipient_type,
                name: addr.name.clone().unwrap_or_default(),
                email: address.to_string(),
            });
            next_row_id = next_row_id.saturating_add(1);
        }
    }
    out
}

fn address_objects(recipients: &[ComposeRecipient], recipient_type: u8) -> Vec<JmapEmailAddress> {
    recipients
        .iter()
        .filter(|r| r.recipient_type == recipient_type)
        .map(|r| JmapEmailAddress {
            name: if r.name.trim().is_empty() {
                None
            } else {
                Some(r.name.clone())
            },
            email: Some(r.email.clone()),
        })
        .collect()
}

fn new_generation() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}
