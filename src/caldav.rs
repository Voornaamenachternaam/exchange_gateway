// src/caldav.rs
use crate::auth::CredentialCheck;
use crate::config::Config;
use crate::util::xml_escape_text;
use anyhow::{Result, anyhow};
use const_hex;
use reqwest::header::{CONTENT_TYPE, ETAG, IF_MATCH, IF_NONE_MATCH};
use sha2::{Digest, Sha256};
use std::time::Duration;
use tracing::warn;
use uuid::Uuid;

pub struct CaldavClient {
    base: String,
    client: reqwest::Client,
}

/// Whether `body`'s document element is `DAV:multistatus`.
///
/// Both the LOCAL name and the RESOLVED namespace are checked: a foreign
/// namespace that happens to use the local name `multistatus` is not a WebDAV
/// report, and accepting it would let a non-CalDAV document drive the
/// collection inventory. The prefix is irrelevant (`D:`, `d:`, or a default
/// declaration all resolve to `DAV:`).
fn body_has_multistatus_root(body: &str) -> bool {
    use quick_xml::name::{Namespace, ResolveResult};
    const DAV: ResolveResult<'_> = ResolveResult::Bound(Namespace("DAV:"));
    let mut reader = quick_xml::NsReader::from_str(body);
    let mut buf = Vec::new();
    let mut depth = 0usize;
    let mut root_seen = false;
    // The root has been opened AND closed. Only whitespace may follow it: a
    // body whose document element closed before EOF is TRUNCATED (or carries a
    // second document), so treating it as a complete snapshot would let a
    // cut-off inventory drive a caller's deletion sweep.
    let mut root_closed = false;
    loop {
        match reader.read_resolved_event_into(&mut buf) {
            Ok((ns, quick_xml::events::Event::Start(ref e))) => {
                if root_closed {
                    return false;
                }
                if !root_seen {
                    if e.local_name().as_ref() != "multistatus" || ns != DAV {
                        return false;
                    }
                    root_seen = true;
                }
                depth += 1;
            }
            // `<multistatus/>` is a CLOSED, empty root.
            Ok((ns, quick_xml::events::Event::Empty(ref e))) => {
                if root_closed {
                    return false;
                }
                if !root_seen {
                    if e.local_name().as_ref() != "multistatus" || ns != DAV {
                        return false;
                    }
                    root_seen = true;
                    root_closed = true;
                }
            }
            Ok((_, quick_xml::events::Event::End(_))) => {
                if root_closed {
                    return false;
                }
                if root_seen {
                    depth = depth.saturating_sub(1);
                    // Only a CLOSED root is a complete snapshot: a truncated
                    // body would otherwise parse as a partial one and the
                    // caller's deletion sweep would tombstone the cut-off
                    // events. Reading continues to EOF to prove completeness.
                    if depth == 0 {
                        root_closed = true;
                    }
                }
            }
            Ok((_, quick_xml::events::Event::Text(ref t))) => {
                if root_closed && !t.as_ref().trim().is_empty() {
                    return false;
                }
            }
            // Character data (or an entity reference) outside the document
            // element is not a well-formed XML document.
            Ok((_, quick_xml::events::Event::CData(_)))
            | Ok((_, quick_xml::events::Event::GeneralRef(_))) => {
                if root_closed || !root_seen {
                    return false;
                }
            }
            Ok((_, quick_xml::events::Event::Eof)) => return root_closed,
            Ok(_) => {}
            Err(_) => return false,
        }
        buf.clear();
    }
}

/// The properties of a single CalDAV collection read with a `Depth: 0`
/// PROPFIND — see [`CaldavClient::get_calendar_collection`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CalendarCollectionProps {
    /// Whether `DAV:resourcetype` identifies a `calendar` collection.
    pub is_calendar: bool,
    /// `DAV:displayname` as stored on the server, when it returned one.
    pub display_name: Option<String>,
    /// Whether `DAV:displayname` was returned by a SUCCESSFUL propstat. RFC 4918
    /// §9.1 reports property failures separately from the response status, so a
    /// missing name may mean "the server could not read it" (inconclusive)
    /// rather than "the collection has no name" (a real difference).
    pub display_name_verified: bool,
}

/// Largest CalDAV response body the gateway will decode. A REPORT/
/// addressbook-query answer is untrusted input; reading it with
/// `Response::text()` would buffer an unbounded body before any parse.
pub const MAX_CALDAV_BODY_BYTES: usize = 32 * 1024 * 1024;

/// Largest error-page preview retained for a log/error message.
const CALDAV_ERROR_PREVIEW_BYTES: usize = 4 * 1024;

/// A response body exceeded [`MAX_CALDAV_BODY_BYTES`]. Typed so a caller can
/// distinguish "this one response is too big" from other failures — e.g. a
/// `calendar-query` REPORT whose AGGREGATE `calendar-data` overflows the
/// ceiling can fall back to an etag-only inventory + per-resource GETs instead
/// of failing the whole collection.
#[derive(Debug)]
pub struct CalDavBodyTooLarge {
    /// The ceiling that was exceeded.
    pub limit: usize,
}

impl std::fmt::Display for CalDavBodyTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "CalDAV response body exceeds the {}-byte ceiling",
            self.limit
        )
    }
}
impl std::error::Error for CalDavBodyTooLarge {}

/// A CalDAV GET that authoritatively reported the resource as gone (404/410).
/// Distinct from a transport/backend failure so a caller can answer "the item
/// is gone" instead of a retryable error.
#[derive(Debug)]
pub struct CalDavResourceMissing {
    pub href: String,
}

impl std::fmt::Display for CalDavResourceMissing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "CalDAV resource not found: {}", self.href)
    }
}

impl std::error::Error for CalDavResourceMissing {}

/// Read a response body with a hard byte ceiling, failing closed before the
/// buffer can grow past `limit`.
async fn read_body_bounded(mut resp: reqwest::Response, limit: usize) -> anyhow::Result<String> {
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        if buf.len().saturating_add(chunk.len()) > limit {
            return Err(anyhow::Error::new(CalDavBodyTooLarge { limit }));
        }
        buf.extend_from_slice(&chunk);
    }
    String::from_utf8(buf)
        .map_err(|e| anyhow::anyhow!("CalDAV response body is not valid UTF-8: {e}"))
}

/// Read up to `limit` bytes of a response body for an error/log preview,
/// stopping as soon as the prefix is complete. Unlike [`read_body_bounded`], a
/// body LARGER than `limit` is not an error: the first `limit` bytes are kept
/// and the rest discarded, so an oversized error page still yields its
/// explanation instead of an empty string. This is only for diagnostics — a
/// successful response body still goes through the hard `read_body_bounded`
/// ceiling.
async fn read_body_prefix(mut resp: reqwest::Response, limit: usize) -> String {
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let remaining = limit.saturating_sub(buf.len());
        if remaining == 0 {
            break;
        }
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                if chunk.len() >= remaining {
                    buf.extend_from_slice(&chunk[..remaining]);
                    break;
                }
                buf.extend_from_slice(&chunk);
            }
            Ok(None) | Err(_) => break,
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

impl CaldavClient {
    pub fn new(cfg: &Config) -> Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()?;
        let base = Self::sanitize_base_url(&cfg.caldav_base);
        Ok(Self { base, client })
    }

    pub fn new_from_base(caldav_base: &str) -> Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()?;
        let base = Self::sanitize_base_url(caldav_base);
        Ok(Self { base, client })
    }

    /// Sanitize base URL by removing any embedded credentials.
    /// Credentials in the URL are deprecated and interfere with proper Basic Auth.
    /// Returns sanitized URL without userinfo, or original if parsing fails.
    ///
    /// There is intentionally no separate CalDAV/service-account identity:
    /// every CalDAV request authenticates with the logged-in user's own
    /// per-request Basic credentials, so embedded userinfo in the base URL is
    /// simply ignored (never read back as a fallback identity).
    fn sanitize_base_url(caldav_base: &str) -> String {
        match reqwest::Url::parse(caldav_base) {
            Ok(mut url) => {
                let had_creds = !url.username().is_empty() || url.password().is_some();
                if had_creds {
                    warn!(
                        "CalDAV base URL contains embedded credentials. These will be ignored; CalDAV requests authenticate with the logged-in user's own credentials. Sanitizing URL by removing userinfo."
                    );
                    url.set_username("").ok();
                    url.set_password(None).ok();
                    url.to_string()
                } else {
                    caldav_base.to_string()
                }
            }
            Err(_) => {
                // If URL is invalid, pass through unchanged; error will be caught elsewhere
                caldav_base.to_string()
            }
        }
    }

    pub async fn verify_credentials(&self, username: &str, password: &str) -> bool {
        self.check_credentials(username, password).await == CredentialCheck::Valid
    }

    /// Verify credentials via a `PROPFIND` on the user's calendar home,
    /// preserving the authoritative-401 vs backend-error distinction
    /// (AUDIT.md §17).
    ///
    /// Only HTTP 401 is treated as an authoritative credential rejection. A
    /// 403 is deliberately *not*: it means the request was authenticated but
    /// forbidden (e.g. the account may not PROPFIND its calendar home), so
    /// classifying it as a bad password would wrongly return and cache a 401
    /// for a valid credential. It is a non-auth failure — retryable and never
    /// cached — just like a 5xx.
    pub async fn check_credentials(&self, username: &str, password: &str) -> CredentialCheck {
        let home_url = format!("{}/cal/{}/", self.base.trim_end_matches('/'), username);
        let propfind_body = r#"<?xml version="1.0" encoding="utf-8"?>
<D:propfind xmlns:D="DAV:">
<D:prop><D:resourcetype/></D:prop>
</D:propfind>"#;
        match self
            .client
            .request(
                reqwest::Method::from_bytes(b"PROPFIND").unwrap_or(reqwest::Method::GET),
                &home_url,
            )
            .basic_auth(username, Some(password))
            .header("Depth", "0")
            .header("Content-Type", "application/xml; charset=utf-8")
            .body(propfind_body)
            .send()
            .await
        {
            Ok(r) => {
                let status = r.status();
                if status.is_success() || status.as_u16() == 207 {
                    CredentialCheck::Valid
                } else if status == reqwest::StatusCode::UNAUTHORIZED {
                    CredentialCheck::Invalid
                } else {
                    CredentialCheck::BackendError(format!("CalDAV PROPFIND returned {}", status))
                }
            }
            Err(e) => CredentialCheck::BackendError(format!("CalDAV request failed: {}", e)),
        }
    }

    pub fn base_url(&self) -> &str {
        &self.base
    }

    pub fn client(&self) -> &reqwest::Client {
        &self.client
    }

    pub async fn get_freebusy(
        &self,
        collection_href: &str,
        start: &str,
        end: &str,
        username: &str,
        password: &str,
    ) -> Result<String> {
        let report = format!(
            r#"<?xml version="1.0" encoding="utf-8" ?>
<C:free-busy-query xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
<C:time-range start="{start}" end="{end}" />
</C:free-busy-query>"#,
            start = start,
            end = end
        );
        let resp = self
            .client
            .request(reqwest::Method::from_bytes(b"REPORT")?, collection_href)
            .basic_auth(username, Some(password))
            .header("Content-Type", "application/xml; charset=utf-8")
            .header("Depth", "1")
            .body(report)
            .send()
            .await?;
        if !resp.status().is_success() && resp.status().as_u16() != 207 {
            return Err(anyhow::anyhow!(
                "failed to query freebusy: {}",
                resp.status()
            ));
        }
        read_body_bounded(resp, MAX_CALDAV_BODY_BYTES).await
    }

    pub async fn find_user_calendars(&self, username: &str, password: &str) -> Result<Vec<String>> {
        let (confirmed, _) = self
            .find_user_calendars_with_ambiguity(username, password)
            .await?;
        Ok(confirmed)
    }

    /// Like `find_user_calendars`, but also returns every href seen in the
    /// multistatus regardless of whether its resourcetype was confirmed.
    ///
    /// Callers that need to establish *absence* (e.g. deferred folder pruning)
    /// must treat an href present in `all_seen` but absent from `confirmed` as
    /// confirmed absent, and an href absent from *both* as ambiguous — retain
    /// the intent rather than pruning.
    pub async fn find_user_calendars_with_ambiguity(
        &self,
        username: &str,
        password: &str,
    ) -> Result<(Vec<String>, Vec<String>)> {
        let home_url = format!("{}/cal/{}/", self.base.trim_end_matches('/'), username);

        let propfind_body = r#"<?xml version="1.0" encoding="utf-8"?>
<D:propfind xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:prop>
    <D:resourcetype/>
    <D:displayname/>
  </D:prop>
</D:propfind>"#;

        let resp = match self
            .client
            .request(reqwest::Method::from_bytes(b"PROPFIND")?, &home_url)
            .basic_auth(username, Some(password))
            .header("Depth", "1")
            .header("Content-Type", "application/xml; charset=utf-8")
            .body(propfind_body)
            .send()
            .await
        {
            Ok(r) => Ok(r),
            Err(e) => {
                tracing::error!("caldav: PROPFIND request to {} failed: {}", home_url, e);
                Err(anyhow::anyhow!("CalDAV connection failed: {}", e))
            }
        }?;

        let status = resp.status();
        if !status.is_success() && status != reqwest::StatusCode::MULTI_STATUS {
            let body_preview = read_body_prefix(resp, CALDAV_ERROR_PREVIEW_BYTES).await;
            tracing::error!(
                "caldav: PROPFIND on {} returned status {}: {}",
                home_url,
                status,
                body_preview
            );
            return Err(anyhow::anyhow!(
                "CalDAV server returned {}: {}",
                status,
                if body_preview.len() > 200 {
                    "response truncated"
                } else {
                    &body_preview
                }
            ));
        }

        let body = match read_body_bounded(resp, MAX_CALDAV_BODY_BYTES).await {
            Ok(b) => b,
            Err(e) => {
                tracing::error!(
                    "caldav: failed to read PROPFIND response body from {}: {}",
                    home_url,
                    e
                );
                return Err(anyhow::anyhow!("Failed to read CalDAV response: {}", e));
            }
        };

        let (confirmed, all_seen) = parse_calendar_collection_hrefs(&body, &home_url);

        if confirmed.is_empty() {
            tracing::error!(
                "caldav: PROPFIND on {} returned no calendar collections. Check Stalwart configuration and user permissions.",
                home_url
            );
            return Err(anyhow::anyhow!("No calendar collections found for user"));
        }

        tracing::debug!(
            "caldav: discovered {} confirmed calendar collection(s) for {}",
            confirmed.len(),
            username
        );
        Ok((confirmed, all_seen))
    }

    /// Create (or confirm the existence of) a calendar collection below the
    /// user's calendar home via extended MKCOL/MKCALENDAR (RFC 4791 §5.3.1,
    /// RFC 6352-style `supported-calendar-component-set`).
    ///
    /// `collection_name` is the path segment under `/{cal}/{user}/`.
    /// `components` are the iCalendar component names the collection is
    /// declared to hold (e.g. `["VTODO"]`, `["VJOURNAL"]`). The request body
    /// carries the component-set so task/note objects are legal members.
    ///
    /// Returns `Ok(())` when the collection exists afterwards: created now,
    /// already present (405 per RFC 4791 §6.3 when the resource exists), or an
    /// opaque MKCALENDAR refusal that a verifying Depth:0 PROPFIND confirms was
    /// against a live calendar collection. A creation error is returned when the
    /// collection is verifiably absent (or cannot be verified).
    pub async fn ensure_calendar_collection(
        &self,
        username: &str,
        password: &str,
        collection_name: &str,
        components: &[&str],
        displayname: &str,
    ) -> Result<()> {
        // 405 (already exists) is tolerated: Tasks/Notes reuse a fixed
        // collection name and a re-run must be idempotent.
        match self
            .create_calendar_collection(
                username,
                password,
                collection_name,
                components,
                displayname,
            )
            .await
        {
            Ok(_) => Ok(()),
            Err(creation_err) => {
                // MKCALENDAR failed. For a FIXED-NAME collection (Tasks/Notes)
                // that can still be perfectly usable (some servers answer a
                // re-create with 207, 403, or another refusal while the
                // collection exists), failing the whole Tasks/Notes sync would
                // strand every object. Verify the collection is present and IS a
                // calendar with a Depth:0 PROPFIND; only then is the error
                // tolerated. A verified absence — or a verification failure —
                // keeps the creation error, which is what callers that need to
                // know the collection was NOT created rely on.
                let url = format!(
                    "{}/cal/{}/{}/",
                    self.base.trim_end_matches('/'),
                    username,
                    collection_name.trim_end_matches('/')
                );
                match self.get_calendar_collection(&url, username, password).await {
                    Ok(Some(props)) if props.is_calendar => Ok(()),
                    Ok(_) => Err(creation_err),
                    Err(verify_err) => Err(creation_err.context(format!(
                        "and verifying the existing collection failed: {verify_err}"
                    ))),
                }
            }
        }
    }

    /// Create a calendar collection, reporting whether it was newly created.
    /// Returns `Ok(true)` on 200/201 (created) and `Ok(false)` on 405 (the
    /// collection already existed). A 207 is an ERROR: RFC 4791 §5.3.1.1
    /// defines MKCALENDAR 207 as "the calendar collection resource was NOT
    /// created since one or more DAV:set instructions ... could not be
    /// processed successfully" — reporting it as success would persist a
    /// `folder_map` row for a collection that does not exist. The EAS
    /// `FolderCreate` path uses the `Ok(true)`/`Ok(false)` distinction to reject
    /// a name that would adopt a pre-existing collection, whereas the
    /// fixed-name Tasks/Notes path treats both as success.
    pub async fn create_calendar_collection(
        &self,
        username: &str,
        password: &str,
        collection_name: &str,
        components: &[&str],
        displayname: &str,
    ) -> Result<bool> {
        let home = format!("{}/cal/{}/", self.base.trim_end_matches('/'), username);
        // Trailing slash so MKCALENDAR targets the same collection URI that
        // tasks/notes_collection_href and the follow-up REPORTs/mutations use;
        // without it the collection was created at `/Tasks` but every later
        // request hit `/Tasks/`.
        let url = format!("{}{}/", home, collection_name.trim_end_matches('/'));
        let comp_set = components
            .iter()
            .map(|c| format!("<C:comp name=\"{}\"/>", c))
            .collect::<String>();
        let body = format!(
            r#"<?xml version="1.0" encoding="utf-8" ?>
<C:mkcalendar xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:set>
    <D:prop>
      <D:resourcetype><D:collection/><C:calendar/></D:resourcetype>
      <D:displayname>{}</D:displayname>
      <C:supported-calendar-component-set>{}</C:supported-calendar-component-set>
    </D:prop>
  </D:set>
</C:mkcalendar>"#,
            xml_escape_text(displayname).as_ref(),
            comp_set
        );
        let resp = self
            .client
            .request(reqwest::Method::from_bytes(b"MKCALENDAR")?, &url)
            .basic_auth(username, Some(password))
            .header("Content-Type", "application/xml; charset=utf-8")
            .body(body)
            .send()
            .await?;
        let status = resp.status().as_u16();
        match status {
            // 201 Created, or a 200 from a server answering MKCALENDAR with a
            // plain success, mean the collection was created.
            200 | 201 => Ok(true),
            // 405: the collection already exists (or is not a collection — the
            // follow-up calendar-query decides which).
            405 => Ok(false),
            // 207 Multi-Status is a FAILED creation (RFC 4791 §5.3.1.1): one or
            // more DAV:set instructions could not be applied, so the collection
            // was NOT created. Reporting success would map a nonexistent
            // collection into `folder_map`.
            207 => {
                let body_preview = read_body_prefix(resp, CALDAV_ERROR_PREVIEW_BYTES).await;
                Err(anyhow!(
                    "MKCALENDAR {} returned 207 Multi-Status (creation rejected): {}",
                    url,
                    if body_preview.len() > 300 {
                        "response truncated"
                    } else {
                        &body_preview
                    }
                ))
            }
            // 301/302 redirects: resolve like a browser would be wrong; treat
            // as an error unless the later query succeeds.
            _ => {
                let body_preview = read_body_prefix(resp, CALDAV_ERROR_PREVIEW_BYTES).await;
                Err(anyhow!(
                    "MKCALENDAR {} returned {}: {}",
                    url,
                    status,
                    if body_preview.len() > 300 {
                        "response truncated"
                    } else {
                        &body_preview
                    }
                ))
            }
        }
    }

    /// List every calendar object resource of one iCalendar component type in
    /// a collection, via a `calendar-query` REPORT (RFC 4791 §7.8) with a
    /// component filter and NO time-range — every VTODO/VJOURNAL/VEVENT of the
    /// collection matches regardless of its dates.
    ///
    /// Returns the raw 207 multistatus body; `parse_calendar_query_items`
    /// extracts the per-resource href, etag, and iCalendar payload.
    pub async fn query_calendar_components(
        &self,
        collection_href: &str,
        component: &str,
        username: &str,
        password: &str,
    ) -> Result<String> {
        let report = format!(
            r#"<?xml version="1.0" encoding="utf-8" ?>
<C:calendar-query xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:prop><D:getetag/><C:calendar-data/></D:prop>
  <C:filter>
    <C:comp-filter name="VCALENDAR">
      <C:comp-filter name="{component}"/>
    </C:comp-filter>
  </C:filter>
</C:calendar-query>"#
        );
        match self
            .report_calendar_query(collection_href, &report, username, password)
            .await
        {
            Ok(body) => Ok(body),
            Err(e) if e.downcast_ref::<CalDavBodyTooLarge>().is_some() => {
                // A collection whose AGGREGATE calendar-data overflows the body
                // ceiling cannot be read in one REPORT. Fall back to the small
                // etag-only inventory; the caller then GETs each resource under
                // the same ceiling, so a large collection still reconciles
                // instead of failing on every retry.
                tracing::warn!(
                    collection = %collection_href,
                    "calendar-query calendar-data exceeds the body ceiling; \
                     falling back to etag-only inventory + per-resource GETs"
                );
                let etag_report = format!(
                    r#"<?xml version="1.0" encoding="utf-8" ?>
<C:calendar-query xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:prop><D:getetag/></D:prop>
  <C:filter>
    <C:comp-filter name="VCALENDAR">
      <C:comp-filter name="{component}"/>
    </C:comp-filter>
  </C:filter>
</C:calendar-query>"#
                );
                self.report_calendar_query(collection_href, &etag_report, username, password)
                    .await
            }
            Err(e) => Err(e),
        }
    }

    /// The etag-only twin of [`Self::query_calendar_components`]: the REPORT
    /// asks for `getetag` alone (no `calendar-data`), so a change-detection
    /// poll costs one small response per collection instead of the full
    /// iCalendar payloads. The returned items carry href + etag and no body;
    /// `parse_calendar_query_items` tolerates the absent `calendar-data`.
    pub async fn query_calendar_etags(
        &self,
        collection_href: &str,
        component: &str,
        username: &str,
        password: &str,
    ) -> Result<Vec<CalendarQueryItem>> {
        let report = format!(
            r#"<?xml version="1.0" encoding="utf-8" ?>
<C:calendar-query xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:prop><D:getetag/></D:prop>
  <C:filter>
    <C:comp-filter name="VCALENDAR">
      <C:comp-filter name="{component}"/>
    </C:comp-filter>
  </C:filter>
</C:calendar-query>"#
        );
        let body = self
            .report_calendar_query(collection_href, &report, username, password)
            .await?;
        parse_calendar_query_items(&body, collection_href)
            .map_err(|e| anyhow!("calendar-query parse failed: {}", e))
    }

    /// Issue one calendar-query REPORT and translate the failure modes both
    /// query helpers share (404 = the collection itself is gone).
    async fn report_calendar_query(
        &self,
        collection_href: &str,
        report: &str,
        username: &str,
        password: &str,
    ) -> Result<String> {
        // Defence in depth: never attach the user's Basic credentials to a
        // collection outside the configured CalDAV origin, even if a stored
        // href slipped past discovery validation.
        let url = self.absolute_url(collection_href)?;
        let resp = self
            .client
            .request(reqwest::Method::from_bytes(b"REPORT")?, &url)
            .basic_auth(username, Some(password))
            .header("Content-Type", "application/xml; charset=utf-8")
            .header("Depth", "1")
            .body(report.to_string())
            .send()
            .await?;
        let status = resp.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Err(anyhow!(
                "calendar collection {} does not exist",
                collection_href
            ));
        }
        // RFC 4791 §7.8: a calendar-query REPORT MUST answer 207 Multi-Status.
        // Accepting any other 2xx (e.g. a 200 with an empty body) would parse
        // as an empty inventory, which reconcile misread as "every mirror row
        // was deleted remotely" and tombstone the whole collection.
        if status != reqwest::StatusCode::MULTI_STATUS {
            let body_preview = read_body_prefix(resp, CALDAV_ERROR_PREVIEW_BYTES).await;
            return Err(anyhow!(
                "calendar-query REPORT on {} returned {} (expected 207 Multi-Status): {}",
                collection_href,
                status,
                if body_preview.len() > 300 {
                    "response truncated"
                } else {
                    &body_preview
                }
            ));
        }
        let body = read_body_bounded(resp, MAX_CALDAV_BODY_BYTES).await?;
        // The body must BE a DAV multistatus (RFC 4918 §13). A 207 with an
        // empty or non-DAV body is NOT an authoritative empty inventory: the
        // reconcile sweeps read an empty result as "every mirror row was
        // deleted remotely" and tombstone the collection. A genuinely empty
        // `<multistatus/>` still passes (it HAS the root).
        if !body_has_multistatus_root(&body) {
            return Err(anyhow!(
                "calendar-query REPORT on {} returned a body that is not a DAV multistatus",
                collection_href
            ));
        }
        Ok(body)
    }

    /// The user's Tasks collection href (`/{cal}/{user}/Tasks/`).
    pub fn tasks_collection_href(&self, username: &str) -> String {
        format!(
            "{}/cal/{}/Tasks/",
            self.base.trim_end_matches('/'),
            username
        )
    }

    /// The user's Notes collection href (`/{cal}/{user}/Notes/`).
    pub fn notes_collection_href(&self, username: &str) -> String {
        format!(
            "{}/cal/{}/Notes/",
            self.base.trim_end_matches('/'),
            username
        )
    }

    /// Delete a calendar collection (RFC 4791 §5.3.3). Used by the EAS
    /// `FolderDelete` path for a user-created calendar-family folder.
    pub async fn delete_collection(
        &self,
        collection_href: &str,
        username: &str,
        password: &str,
    ) -> Result<()> {
        // A collection is a calendar resource; reuse the tolerant DELETE
        // (404 = already gone) so the logic lives in one place.
        self.delete_calendar_resource_if_absent(collection_href, username, password)
            .await
            .map(|_| ())
    }

    /// Set a calendar collection's `<D:displayname>` via PROPPATCH
    /// (RFC 4918 §9.2). Used by the EAS `FolderUpdate` rename path.
    pub async fn set_collection_displayname(
        &self,
        collection_href: &str,
        displayname: &str,
        username: &str,
        password: &str,
    ) -> Result<()> {
        let url = self.absolute_url(collection_href)?;
        let body = format!(
            r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propertyupdate xmlns:D="DAV:">
  <D:set>
    <D:prop><D:displayname>{}</D:displayname></D:prop>
  </D:set>
</D:propertyupdate>"#,
            xml_escape_text(displayname).as_ref()
        );
        let resp = self
            .client
            .request(reqwest::Method::from_bytes(b"PROPPATCH")?, &url)
            .basic_auth(username, Some(password))
            .header("Content-Type", "application/xml; charset=utf-8")
            .body(body)
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            return Err(anyhow!("PROPPATCH displayname returned {}", status));
        }
        // RFC 4918 §9.2: a PROPPATCH reports 207 Multi-Status even when it
        // rejected the property, so the per-property outcome must be read from
        // the body's `<D:propstat>`. A rejected displayname is a failure, not a
        // silent success.
        if status.as_u16() == 207 {
            let body = read_body_bounded(resp, MAX_CALDAV_BODY_BYTES)
                .await
                .map_err(|e| {
                    anyhow!("PROPPATCH displayname response body could not be read: {e}")
                })?;
            if !multistatus_displayname_ok(&body) {
                return Err(anyhow!(
                    "PROPPATCH displayname rejected: {}",
                    if body.len() > 300 {
                        "response truncated"
                    } else {
                        &body
                    }
                ));
            }
        }
        Ok(())
    }

    /// GET a calendar object resource, distinguishing "not found" (Ok(None))
    /// from transport/server failures (Err) so callers can treat a vanished
    /// VTODO/VJOURNAL as a delete rather than an outage.
    pub async fn get_calendar_resource(
        &self,
        resource_href: &str,
        username: &str,
        password: &str,
    ) -> Result<Option<(String, Option<String>)>> {
        let url = self.absolute_url(resource_href)?;
        let resp = self
            .client
            .get(&url)
            .basic_auth(username, Some(password))
            .send()
            .await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !resp.status().is_success() {
            let status = resp.status();
            let body_preview = read_body_prefix(resp, CALDAV_ERROR_PREVIEW_BYTES).await;
            return Err(anyhow!(
                "GET {} returned {}: {}",
                url,
                status,
                if body_preview.len() > 300 {
                    "response truncated"
                } else {
                    &body_preview
                }
            ));
        }
        let etag = resp
            .headers()
            .get(ETAG)
            .and_then(|v| v.to_str().ok())
            .map(normalize_etag_to_internal);
        Ok(Some((
            read_body_bounded(resp, MAX_CALDAV_BODY_BYTES).await?,
            etag,
        )))
    }

    /// Verify a calendar COLLECTION at `collection_href` with a `Depth: 0`
    /// PROPFIND (RFC 4918 §9.1) requesting `DAV:resourcetype` and
    /// `DAV:displayname`.
    ///
    /// A `GET` on a collection is NOT a substitute: it returns whatever body the
    /// server chooses for a collection (often an empty 200), which says nothing
    /// about whether the resource is a calendar or what display name it carries
    /// — so it can neither confirm nor refute the collection identity a
    /// lost-response replay needs. `Ok(None)` means 404 (the collection is
    /// absent); a non-404 error status or an unparseable/empty multistatus is an
    /// `Err`, so a caller never mistakes a transient read failure for absence.
    pub async fn get_calendar_collection(
        &self,
        collection_href: &str,
        username: &str,
        password: &str,
    ) -> Result<Option<CalendarCollectionProps>> {
        let url = self.absolute_url(collection_href)?;
        let propfind_body = r#"<?xml version="1.0" encoding="utf-8"?>
<D:propfind xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:prop>
    <D:resourcetype/>
    <D:displayname/>
  </D:prop>
</D:propfind>"#;
        let resp = self
            .client
            .request(reqwest::Method::from_bytes(b"PROPFIND")?, &url)
            .basic_auth(username, Some(password))
            .header("Depth", "0")
            .header("Content-Type", "application/xml; charset=utf-8")
            .body(propfind_body)
            .send()
            .await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let status = resp.status();
        if !status.is_success() && status != reqwest::StatusCode::MULTI_STATUS {
            let body_preview = read_body_prefix(resp, CALDAV_ERROR_PREVIEW_BYTES).await;
            return Err(anyhow!(
                "PROPFIND {} returned {}: {}",
                url,
                status,
                if body_preview.len() > 300 {
                    "response truncated"
                } else {
                    &body_preview
                }
            ));
        }
        let body = read_body_bounded(resp, MAX_CALDAV_BODY_BYTES).await?;
        let multistatus: Multistatus = quick_xml::de::from_str(&body).map_err(|e| {
            anyhow!(
                "PROPFIND {} returned an unparseable multistatus: {}",
                url,
                e
            )
        })?;
        let Some(response) = multistatus.responses.first() else {
            return Err(anyhow!(
                "PROPFIND {} returned a multistatus with no response element",
                url
            ));
        };
        Ok(Some(CalendarCollectionProps {
            is_calendar: response.propstats.iter().any(|ps| {
                ps.prop.resourcetype.calendar.is_some() && ps.prop.resourcetype.collection.is_some()
            }),
            display_name: response
                .propstats
                .iter()
                .find_map(|ps| ps.prop.displayname.clone()),
            display_name_verified: response
                .propstats
                .iter()
                .any(|ps| ps.is_success() && ps.prop.displayname.is_some()),
        }))
    }

    /// DELETE a calendar object resource, tolerating "not found" (Ok(false)):
    /// an already-absent resource is as deleted as the caller wants it to be
    /// (RFC 4918 §9.6.1 allows 404 on DELETE of a vanished resource). Any
    /// other failure is Err.
    pub async fn delete_calendar_resource_if_absent(
        &self,
        resource_href: &str,
        username: &str,
        password: &str,
    ) -> Result<bool> {
        let url = self.absolute_url(resource_href)?;
        let req = self
            .client
            .delete(&url)
            .basic_auth(username, Some(password));
        let resp = req.send().await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(false);
        }
        if !resp.status().is_success() {
            let status = resp.status();
            let body_preview = read_body_prefix(resp, CALDAV_ERROR_PREVIEW_BYTES).await;
            return Err(anyhow!(
                "DELETE {} returned {}: {}",
                url,
                status,
                if body_preview.len() > 300 {
                    "response truncated"
                } else {
                    &body_preview
                }
            ));
        }
        // RFC 4918 §9.6.1: a collection DELETE MAY answer 207 Multi-Status when
        // one or more descendants could not be removed (e.g. a locked child).
        // That is NOT completion — the collection remains — so require the body
        // to confirm every sub-response succeeded (2xx) or was already gone
        // (404). An unreadable/malformed body, no status line, or any other
        // status fails closed so the caller does not drop the mapping or journal
        // a delete for a collection that is still present.
        if resp.status().as_u16() == 207 {
            let body = read_body_bounded(resp, MAX_CALDAV_BODY_BYTES)
                .await
                .map_err(|e| anyhow!("DELETE {} 207 body could not be read: {}", url, e))?;
            if !multistatus_delete_confirmed(&body) {
                return Err(anyhow!(
                    "DELETE {} returned 207 without confirming deletion: {}",
                    url,
                    if body.len() > 300 {
                        "response truncated"
                    } else {
                        &body
                    }
                ));
            }
        }
        Ok(true)
    }

    pub async fn query_events(
        &self,
        collection_href: &str,
        start: &str,
        end: &str,
        username: &str,
        password: &str,
    ) -> Result<String> {
        let report = format!(
            r#"<?xml version="1.0" encoding="utf-8" ?>
<C:calendar-query xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:prop><D:getetag/><C:calendar-data/></D:prop>
  <C:filter>
    <C:comp-filter name="VCALENDAR">
      <C:comp-filter name="VEVENT">
        <C:time-range start="{start}" end="{end}" />
      </C:comp-filter>
    </C:comp-filter>
  </C:filter>
</C:calendar-query>"#,
            start = start,
            end = end
        );

        // Resolve against the configured base and refuse a collection outside
        // that origin BEFORE attaching the user's Basic credentials.
        let url = self.absolute_url(collection_href)?;
        let resp = match self
            .client
            .request(reqwest::Method::from_bytes(b"REPORT")?, &url)
            .basic_auth(username, Some(password))
            .header("Content-Type", "application/xml; charset=utf-8")
            .header("Depth", "1")
            .body(report)
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                tracing::error!(
                    "caldav: REPORT request to {} failed: {}",
                    collection_href,
                    e
                );
                return Err(anyhow::anyhow!("CalDAV connection failed: {}", e));
            }
        };

        let status = resp.status();
        // RFC 4791 §7.8: a successful `calendar-query` REPORT answers
        // 207 Multi-Status. A 200 (a proxy's error page, a captive portal) is
        // NOT a snapshot: returning its body would parse as "no events" and the
        // caller's deletion sweep would tombstone every event it holds.
        if status != reqwest::StatusCode::MULTI_STATUS {
            let body_preview = read_body_prefix(resp, CALDAV_ERROR_PREVIEW_BYTES).await;
            tracing::error!(
                "caldav: REPORT on {} returned status {}: {}",
                collection_href,
                status,
                if body_preview.len() > 500 {
                    "response truncated"
                } else {
                    &body_preview
                }
            );
            return Err(anyhow::anyhow!(
                "CalDAV REPORT returned {} (expected 207 Multi-Status): {}",
                status,
                if body_preview.len() > 200 {
                    "response truncated"
                } else {
                    &body_preview
                }
            ));
        }

        let body = match read_body_bounded(resp, MAX_CALDAV_BODY_BYTES).await {
            Ok(b) => b,
            Err(e) => {
                tracing::error!(
                    "caldav: failed to read REPORT response body from {}: {}",
                    collection_href,
                    e
                );
                return Err(anyhow::anyhow!("Failed to read CalDAV response: {}", e));
            }
        };

        // The body must BE a DAV multistatus (RFC 4918 §13). An empty or
        // non-DAV 207 is not an authoritative empty snapshot.
        if !body_has_multistatus_root(&body) {
            tracing::error!(
                "caldav: REPORT on {} returned a body that is not a DAV multistatus",
                collection_href
            );
            return Err(anyhow::anyhow!(
                "CalDAV REPORT on {collection_href} did not return a DAV multistatus"
            ));
        }

        Ok(body)
    }

    pub async fn get_event(
        &self,
        resource_href: &str,
        username: &str,
        password: &str,
    ) -> Result<(String, Option<String>)> {
        let url = self.absolute_url(resource_href)?;
        let resp = self
            .client
            .get(url)
            .basic_auth(username, Some(password))
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            if status == reqwest::StatusCode::NOT_FOUND || status == reqwest::StatusCode::GONE {
                return Err(anyhow::Error::new(CalDavResourceMissing {
                    href: resource_href.to_string(),
                }));
            }
            return Err(anyhow::anyhow!("failed to fetch event: {}", status));
        }
        let etag = resp
            .headers()
            .get(ETAG)
            .and_then(|v| v.to_str().ok())
            .map(normalize_etag_to_internal);
        Ok((read_body_bounded(resp, MAX_CALDAV_BODY_BYTES).await?, etag))
    }

    /// Fetch the current server-side ETag for a CalDAV resource via PROPFIND.
    /// This is needed because Stalwart v1.1.0 may not return an ETag header on GET,
    /// but always includes it in PROPFIND/REPORT multistatus responses.
    pub async fn get_etag(
        &self,
        resource_href: &str,
        username: &str,
        password: &str,
    ) -> Result<Option<String>> {
        let url = self.absolute_url(resource_href)?;
        let propfind_body = r#"<?xml version="1.0" encoding="utf-8"?>
<D:propfind xmlns:D="DAV:">
  <D:prop><D:getetag/></D:prop>
</D:propfind>"#;
        let resp = self
            .client
            .request(reqwest::Method::from_bytes(b"PROPFIND")?, &url)
            .basic_auth(username, Some(password))
            .header("Depth", "0")
            .header("Content-Type", "application/xml; charset=utf-8")
            .body(propfind_body)
            .send()
            .await?;
        if !resp.status().is_success() && resp.status().as_u16() != 207 {
            return Ok(None);
        }
        let body = read_body_bounded(resp, MAX_CALDAV_BODY_BYTES).await?;
        Ok(parse_etag_from_multistatus(&body))
    }

    /// Move a calendar event from one collection to another using CalDAV MOVE.
    /// `src_href` is the source resource path (e.g., "event123.ics").
    /// `src_collection_href` is the source collection (calendar) path.
    /// `dst_collection_href` is the destination collection path.
    /// Returns new etag for the moved resource.
    pub async fn move_event(
        &self,
        src_href: &str,
        src_collection_href: &str,
        dst_collection_href: &str,
        username: &str,
        password: &str,
    ) -> Result<String> {
        // Construct full source URL
        let src_url = self.resolve_resource_url(src_collection_href, Some(src_href))?;
        // Destination URL: must be absolute per RFC 4918 Section 10.3
        let dst_url = self.resolve_resource_url(dst_collection_href, Some(src_href))?;

        // Build Destination header
        let req = self
            .client
            .request(reqwest::Method::from_bytes(b"MOVE")?, &src_url)
            .basic_auth(username, Some(password))
            .header("Destination", &dst_url);

        // We can optionally include Overwrite: T (default) or F, but not needed.
        let resp = req.send().await?;
        let status = resp.status();

        if !status.is_success() {
            let body_preview = read_body_prefix(resp, CALDAV_ERROR_PREVIEW_BYTES).await;
            return Err(anyhow!("CalDAV MOVE failed: {} - {}", status, body_preview));
        }

        // After move, the resource is at the new destination. We need its new ETag.
        // The response may include ETag header directly; otherwise we can fetch via PROPFIND on destination.
        if let Some(etag_val) = resp.headers().get("ETag").and_then(|v| v.to_str().ok()) {
            Ok(normalize_etag_to_internal(etag_val))
        } else {
            // Fallback: fetch the ETag from the new location
            let etag_opt = self.get_etag(&dst_url, username, password).await?;
            etag_opt.ok_or_else(|| {
                anyhow!("Moved resource not found at destination for ETag retrieval")
            })
        }
    }

    /// Get the primary calendar collection href for a user.
    /// For Stalwart, this is typically "/cal/{username}/".
    pub fn calendar_collection_href(&self, username: &str) -> String {
        format!("/cal/{}/", username)
    }

    pub async fn put_event(
        &self,
        collection_href: &str,
        resource_href: Option<&str>,
        ics: &str,
        username: &str,
        password: &str,
        if_match: Option<&str>,
    ) -> Result<(String, String)> {
        let target = self.resolve_resource_url(collection_href, resource_href)?;

        // Only use If-Match with a server-recognized etag (not a synthetic one).
        // Synthetic etags are prefixed with "sgw-" by this gateway, or "W/" (weak).
        // Sending a synthetic etag would cause Stalwart v1.1.0 to return
        // 412 Precondition Failed.
        let valid_if_match = if_match.filter(|e| !Self::is_synthetic_etag(e));
        let mut req = self
            .client
            .put(&target)
            .basic_auth(username, Some(password))
            .header(CONTENT_TYPE, "text/calendar; charset=utf-8")
            .body(ics.to_string());

        if let Some(etag) = valid_if_match {
            req = req.header(IF_MATCH, Self::format_etag_for_if_match(etag));
        } else if resource_href.is_none() {
            req = req.header(IF_NONE_MATCH, "*");
        }

        let resp = req.send().await?;
        let status = resp.status();

        if status == reqwest::StatusCode::PRECONDITION_FAILED {
            // 412: If-Match etag was stale. Refresh the etag via PROPFIND and retry
            // without If-Match (unconditional overwrite) to avoid client-facing errors.
            // This handles the case where the stored etag is outdated because another
            // client or device updated the event between our last sync and this update.
            warn!(
                target = %target,
                "CalDAV PUT returned 412 Precondition Failed; refreshing etag and retrying unconditionally"
            );
            if let Some(refreshed_etag) = self
                .get_etag(&target, username, password)
                .await
                .ok()
                .flatten()
            {
                // Per RFC 7232 §3.1, If-Match uses the strong comparison function.
                // Weak etags (W/...) cannot match in a strong comparison, so sending
                // them in If-Match would cause another 412 or 400 on strict servers.
                // Synthetic etags (sgw-...) are gateway-generated and not recognized
                // by the CalDAV server, so they would also cause 412.
                // In both cases, skip the conditional retry and fall through to the
                // unconditional PUT fallback to avoid a wasteful round-trip.
                if Self::is_synthetic_etag(&refreshed_etag) {
                    warn!(
                        target = %target,
                        refreshed_etag = %refreshed_etag,
                        "Refreshed etag is weak/synthetic; skipping conditional retry, falling back to unconditional PUT"
                    );
                } else {
                    tracing::info!(target = %target, refreshed_etag = %refreshed_etag, "Refreshed etag from PROPFIND; retrying PUT with If-Match");
                    let retry = self
                        .client
                        .put(&target)
                        .basic_auth(username, Some(password))
                        .header(CONTENT_TYPE, "text/calendar; charset=utf-8")
                        .header(IF_MATCH, Self::format_etag_for_if_match(&refreshed_etag))
                        .body(ics.to_string())
                        .send()
                        .await?;
                    if retry.status().is_success() {
                        let etag = retry
                            .headers()
                            .get(ETAG)
                            .and_then(|v| v.to_str().ok())
                            .map(normalize_etag_to_internal)
                            .unwrap_or_else(|| self.synthetic_etag(ics));
                        return Ok((self.relative_href(&target), etag));
                    }
                    // If retry with refreshed etag also fails, fall through to unconditional
                    warn!(target = %target, retry_status = %retry.status(), "Retry with refreshed etag failed; falling back to unconditional PUT");
                }
            }
            // Final fallback: unconditional PUT without If-Match
            let fallback = self
                .client
                .put(&target)
                .basic_auth(username, Some(password))
                .header(CONTENT_TYPE, "text/calendar; charset=utf-8")
                .body(ics.to_string())
                .send()
                .await?;
            if !fallback.status().is_success() {
                return Err(anyhow::anyhow!(
                    "failed to write event after 412 retry: {}",
                    fallback.status()
                ));
            }
            let etag = fallback
                .headers()
                .get(ETAG)
                .and_then(|v| v.to_str().ok())
                .map(normalize_etag_to_internal)
                .unwrap_or_else(|| self.synthetic_etag(ics));
            return Ok((self.relative_href(&target), etag));
        }

        if !status.is_success() {
            return Err(anyhow::anyhow!("failed to write event: {}", status));
        }
        let etag = resp
            .headers()
            .get(ETAG)
            .and_then(|v| v.to_str().ok())
            .map(normalize_etag_to_internal)
            .unwrap_or_else(|| self.synthetic_etag(ics));
        Ok((self.relative_href(&target), etag))
    }

    pub async fn delete_event(
        &self,
        resource_href: &str,
        username: &str,
        password: &str,
        if_match: Option<&str>,
    ) -> Result<()> {
        let url = self.absolute_url(resource_href)?;
        // Only use If-Match with a server-recognized etag (not a synthetic one).
        let valid_if_match = if_match.filter(|e| !Self::is_synthetic_etag(e));
        let mut req = self.client.delete(url).basic_auth(username, Some(password));
        if let Some(etag) = valid_if_match {
            req = req.header(IF_MATCH, Self::format_etag_for_if_match(etag));
        }
        let resp = req.send().await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            // RFC 9110 §9.3.5: DELETE is idempotent. A resource that is already
            // gone is the desired end state, so a retried delete (e.g. after the
            // backend succeeded but the local commit failed) succeeds instead of
            // looping forever on 404.
            return Ok(());
        }
        if resp.status() == reqwest::StatusCode::PRECONDITION_FAILED {
            // 412 on delete: etag is stale. Retry without If-Match.
            warn!(
                resource_href = %resource_href,
                "CalDAV DELETE returned 412; retrying unconditionally"
            );
            let url2 = self.absolute_url(resource_href)?;
            let retry = self
                .client
                .delete(url2)
                .basic_auth(username, Some(password))
                .send()
                .await?;
            if !retry.status().is_success() {
                return Err(anyhow::anyhow!(
                    "failed to delete event after 412 retry: {}",
                    retry.status()
                ));
            }
            return Ok(());
        }
        if !resp.status().is_success() {
            return Err(anyhow::anyhow!("failed to delete event: {}", resp.status()));
        }
        Ok(())
    }

    pub(crate) fn absolute_url(&self, href: &str) -> Result<String> {
        let base = reqwest::Url::parse(&self.base)?;
        let target = if href.starts_with("http://") || href.starts_with("https://") {
            reqwest::Url::parse(href)?
        } else {
            base.join(href)?
        };
        // Every CalDAV request attaches the user's Basic credentials, and
        // discovery may hand back an ABSOLUTE href. Never adopt a collection or
        // resource outside the configured base origin (scheme/host/port).
        if !same_caldav_origin(&base, &target) {
            return Err(anyhow!(
                "CalDAV href {} is outside the configured origin {}",
                target,
                base
            ));
        }
        Ok(target.to_string())
    }

    fn resolve_resource_url(
        &self,
        collection_href: &str,
        resource_href: Option<&str>,
    ) -> Result<String> {
        if let Some(resource_href) = resource_href {
            // A leading '/' means a path on the SAME host (RFC 3986 §4.2),
            // which is how CalDAV reports every href — `get_calendar_resource`
            // and `get_etag` already treat it as absolute via `absolute_url`.
            // Only a bare/collection-relative filename may be joined under the
            // collection, so joining a stored `/dav/cal/u/Tasks/x.ics` does not
            // double the path into the collection.
            if resource_href.starts_with('/') || resource_href.contains("://") {
                return self.absolute_url(resource_href);
            }
            let collection = self.absolute_url(collection_href)?;
            let base = reqwest::Url::parse(&collection)?;
            return Ok(base.join(resource_href)?.to_string());
        }
        // No resource specified: generate a new .ics file in the collection
        let collection = self.absolute_url(collection_href)?;
        let base = reqwest::Url::parse(&collection)?;
        Ok(base.join(&format!("{}.ics", Uuid::new_v4()))?.to_string())
    }

    fn relative_href(&self, href: &str) -> String {
        reqwest::Url::parse(href)
            .ok()
            .map(|u| {
                let mut out = u.path().to_string();
                if let Some(q) = u.query() {
                    out.push('?');
                    out.push_str(q);
                }
                out
            })
            .unwrap_or_else(|| href.to_string())
    }

    /// Prefix used to mark synthetic ETags generated by this gateway.
    /// Server-issued ETags will never start with this prefix, so we can
    /// reliably filter them out before sending If-Match headers.
    pub const SYNTHETIC_ETAG_PREFIX: &str = "sgw-";

    fn synthetic_etag(&self, ics: &str) -> String {
        format!(
            "{}{}",
            Self::SYNTHETIC_ETAG_PREFIX,
            const_hex::encode(Sha256::digest(ics.as_bytes()))
        )
    }

    /// Returns true if the etag was generated by this gateway (synthetic)
    /// and would not be recognized by the CalDAV server.
    fn is_synthetic_etag(etag: &str) -> bool {
        etag.starts_with(Self::SYNTHETIC_ETAG_PREFIX) || etag.starts_with("W/")
    }

    /// Format an etag value for use in an If-Match HTTP header per RFC 7232 §2.3.
    ///
    /// Entity-tags in conditional headers MUST be enclosed in DQUOTE:
    /// `If-Match: "etag_value"` (strong)
    /// `If-Match: W/"etag_value"` (weak)
    ///
    /// Internally, etags are stored without surrounding quotes (stripped by
    /// `normalize_etag_to_internal`). This function re-adds the required
    /// quotes. It is fully idempotent: any valid input format produces the
    /// same correct output, including already-quoted or weak-prefixed values.
    fn format_etag_for_if_match(etag: &str) -> String {
        // Strip any existing W/ prefix, then strip any surrounding quotes,
        // then re-format per RFC 7232 §2.3:  [W/]"<opaque-tag>"
        let (is_weak, rest) = if let Some(s) = etag.strip_prefix("W/") {
            (true, s)
        } else {
            (false, etag)
        };
        let opaque = rest.trim_matches('"');
        if is_weak {
            format!("W/\"{}\"", opaque)
        } else {
            format!("\"{}\"", opaque)
        }
    }
}

use serde::Deserialize;

#[derive(Deserialize, Debug, Default)]
struct ResourceType {
    #[serde(rename = "calendar", default)]
    calendar: Option<()>,
    /// A calendar must ALSO be a `DAV:collection` (RFC 4791 §4.2): the
    /// `calendar` element alone is a malformed resourcetype and must not be
    /// accepted as a calendar collection identity.
    #[serde(rename = "collection", default)]
    collection: Option<()>,
}

#[derive(Deserialize, Debug)]
struct Prop {
    #[serde(rename = "resourcetype", default)]
    resourcetype: ResourceType,
    #[serde(rename = "displayname", default)]
    displayname: Option<String>,
}

#[derive(Deserialize, Debug)]
struct Multistatus {
    #[serde(rename = "response", default)]
    responses: Vec<DavResponse>,
}

#[derive(Deserialize, Debug)]
struct DavResponse {
    href: String,
    #[serde(rename = "propstat", default)]
    propstats: Vec<Propstat>,
}

#[derive(Deserialize, Debug)]
struct Propstat {
    prop: Prop,
    /// RFC 4918 §14.22: the status of the enclosed properties. Absent on a
    /// server that omits it; a present non-2xx status marks a property failure.
    #[serde(default)]
    status: Option<String>,
}

impl Propstat {
    /// Whether this propstat's properties were returned successfully. A missing
    /// status line is treated as success (lenient: RFC 4918 requires it, but the
    /// caller only needs to detect an EXPLICIT per-property failure).
    fn is_success(&self) -> bool {
        match self.status.as_deref().map(str::trim) {
            None | Some("") => true,
            // Accepts both `HTTP/1.1 200 OK` and a bare `200`; anything that is
            // not a parseable 2xx — including a malformed status line — is NOT
            // authoritative evidence, so the href cannot become `confirmed`.
            Some(line) => dav_status_code(line).is_some_and(|code| (200..300).contains(&code)),
        }
    }
}

/// Whether `href` shares `base`'s origin (scheme, host, effective port).
///
/// Discovery may return an ABSOLUTE href (`https://elsewhere/…`), and
/// `Url::join` would adopt it verbatim. Every CalDAV request attaches the
/// user's Basic credentials, so a collection href outside the configured base
/// origin must never be adopted or requested. Relative references and absolute
/// references that resolve within the base origin are accepted.
fn same_caldav_origin(base: &reqwest::Url, href: &reqwest::Url) -> bool {
    base.scheme() == href.scheme()
        && base.host_str() == href.host_str()
        && base.port_or_known_default() == href.port_or_known_default()
}

/// Returns `(confirmed_calendars, all_seen_hrefs)`.
///
/// `confirmed_calendars` are hrefs with authoritative evidence they are
/// calendar collections (a propstat with `resourcetype/calendar` and a
/// successful status). `all_seen_hrefs` includes every href returned by the
/// multistatus, even those whose resourcetype could not be determined due to
/// per-property failures. Callers that need to establish absence (e.g.
/// deferred folder pruning) must treat an href present in `all_seen_hrefs` but
/// absent from `confirmed_calendars` as *confirmed absent*, and an href absent
/// from *both* as *ambiguous* (retain the intent).
fn parse_calendar_collection_hrefs(xml_body: &str, home_url: &str) -> (Vec<String>, Vec<String>) {
    let multistatus: Multistatus = match quick_xml::de::from_str(xml_body) {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!("caldav: XML parse error: {}", e);
            return (Vec::new(), Vec::new());
        }
    };

    let home_url_parsed = match reqwest::Url::parse(home_url) {
        Ok(url) => Some(url),
        Err(e) => {
            tracing::error!("Failed to parse home URL {}: {}", home_url, e);
            None
        }
    };
    let home_path = home_url_parsed
        .as_ref()
        .map(|u| u.path().trim_end_matches('/').to_string())
        .unwrap_or_else(|| home_url.trim_end_matches('/').to_string());

    let mut confirmed: Vec<String> = Vec::new();
    let mut confirmed_paths: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut all_seen: Vec<String> = Vec::new();

    for r in multistatus.responses {
        // Resolve the reference against the home URL and REJECT anything that
        // escapes the configured origin: an absolute `https://elsewhere/…`
        // href from a compromised discovery response must not be adopted (a
        // later request would attach the user's credentials to it).
        let resolved = match home_url_parsed.as_ref() {
            Some(base) => match base.join(&r.href) {
                Ok(u) if same_caldav_origin(base, &u) => Some(u),
                Ok(_) => {
                    tracing::warn!(
                        href = %r.href,
                        "caldav: discovery href outside the configured origin ignored"
                    );
                    // A foreign-origin href is NEVER adopted or requested (we
                    // must not attach the user's credentials to it), but its
                    // normalized path must still count as SEEN so destructive
                    // reconciliation treats a matching stored folder as
                    // *ambiguous* (retain), never as confirmed-absent (prune).
                    // Dropping it here would let a foreign href that shares a
                    // stored folder's path delete that folder.
                    all_seen.push(r.href.clone());
                    continue;
                }
                Err(_) => None,
            },
            None => None,
        };
        let href = resolved.map(|u| u.to_string()).unwrap_or(r.href);

        let path = reqwest::Url::parse(&href)
            .ok()
            .map(|u| u.path().trim_end_matches('/').to_string())
            .unwrap_or_else(|| href.trim_end_matches('/').to_string());
        if path == home_path {
            continue;
        }

        all_seen.push(href.clone());

        // RFC 4791 §4.2: a calendar collection's `resourcetype` carries BOTH
        // `collection` and `calendar`, and only a SUCCESSFUL propstat is
        // authoritative evidence (a per-property failure in a 207 is not).
        let is_calendar = r.propstats.iter().any(|ps| {
            ps.is_success()
                && ps.prop.resourcetype.calendar.is_some()
                && ps.prop.resourcetype.collection.is_some()
        });
        // A discovery response may list the SAME normalized collection twice;
        // pushing it twice makes the caller charge the row budget twice (the
        // second parse sees a zero-row allowance and reports "too large").
        if is_calendar && confirmed_paths.insert(path) {
            confirmed.push(href);
        }
    }

    (confirmed, all_seen)
}

/// Parse the D:getetag value from a WebDAV PROPFIND multistatus response.
/// Returns None if parsing fails or no etag is found.
///
/// The returned etag is stored internally as the bare opaque-tag with an
/// optional `W/` prefix for weak etags, but **without** surrounding DQUOTE
/// characters. For example:
///   `"1419368738"` → `1419368738`
///   `W/"123abc"`   → `W/123abc`
fn parse_etag_from_multistatus(xml_body: &str) -> Option<String> {
    let mut reader = quick_xml::Reader::from_str(xml_body);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    let mut in_getetag = false;
    let mut value = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(quick_xml::events::Event::Start(ref e)) => {
                let local = e.name().local_name();
                if local.as_ref() == "getetag" {
                    in_getetag = true;
                    value.clear();
                }
            }
            Ok(quick_xml::events::Event::End(ref e)) => {
                let local = e.name().local_name();
                if local.as_ref() == "getetag" {
                    in_getetag = false;
                    let etag = normalize_etag_to_internal(&value);
                    if !etag.is_empty() {
                        return Some(etag);
                    }
                    value.clear();
                }
            }
            Ok(quick_xml::events::Event::Text(ref t)) if in_getetag => {
                value.push_str(t.as_ref());
            }
            Ok(quick_xml::events::Event::GeneralRef(ref r)) if in_getetag => {
                value.push_str(&crate::util::resolve_xml_reference(r.as_ref()));
            }
            Ok(quick_xml::events::Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    None
}

/// Parse the numeric HTTP status code from a DAV `<D:status>` line. RFC 4918
/// §14.24 / RFC 7230 §3.1.2: the element carries a full status LINE such as
/// `HTTP/1.1 200 OK`, not a bare code — so the code must be read from the
/// second whitespace-delimited token, never by a `starts_with('2')` test on
/// the whole string (which would reject every real line beginning `HTTP/…`).
/// A leading `HTTP/x.y` token is skipped when present; a bare `200` is still
/// accepted for servers that omit the prefix.
fn dav_status_code(status_line: &str) -> Option<u16> {
    let mut tokens = status_line.split_whitespace();
    let first = tokens.next()?;
    // A boundary-safe prefix test: `first[..5]` panics when byte 5 falls inside
    // a multi-byte UTF-8 character (e.g. `abcdé`), so use `get(..5)` which
    // returns `None` off-boundary and then treats the whole token as the code.
    let code_token = match first.get(..5) {
        Some(prefix) if prefix.eq_ignore_ascii_case("HTTP/") => tokens.next()?,
        _ => first,
    };
    // The token must be exactly three digits (a status code, not `HTTP/1.1`).
    if code_token.len() == 3 && code_token.bytes().all(|b| b.is_ascii_digit()) {
        code_token.parse::<u16>().ok()
    } else {
        None
    }
}

/// Whether a collection DELETE 207 Multi-Status confirms the deletion.
/// RFC 4918 §9.6.1: a 207 here means one or more descendants could not be
/// removed, so the collection is NOT gone unless every `<D:response>` reports a
/// 2xx (removed) or 404 (already absent) `<D:status>`. A body with no status
/// line, or any other status, is treated as NOT confirmed (fail closed).
fn multistatus_delete_confirmed(xml_body: &str) -> bool {
    let mut reader = quick_xml::Reader::from_str(xml_body);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    let mut in_status = false;
    let mut status_text = String::new();
    let mut saw_status = false;
    let mut all_ok = true;
    let mut saw_multistatus_end = false;
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(quick_xml::events::Event::Start(ref e)) => {
                if e.name().local_name().as_ref() == "status" {
                    in_status = true;
                    status_text.clear();
                }
            }
            Ok(quick_xml::events::Event::Text(ref t)) if in_status => {
                status_text.push_str(t.as_ref());
            }
            Ok(quick_xml::events::Event::End(ref e)) => match e.name().local_name().as_ref() {
                "status" => {
                    in_status = false;
                    saw_status = true;
                    let ok = dav_status_code(&status_text)
                        .is_some_and(|c| (200..300).contains(&c) || c == 404);
                    all_ok &= ok;
                }
                "multistatus" => saw_multistatus_end = true,
                _ => {}
            },
            // The document ended before the multistatus element closed — treat as
            // incomplete, not success, so a truncated body can never be mistaken
            // for an authoritative response.
            Ok(quick_xml::events::Event::Eof) => break,
            Err(_) => return false,
            _ => {}
        }
        buf.clear();
    }
    if !saw_multistatus_end {
        return false;
    }
    saw_status && all_ok
}

/// Whether a PROPPATCH 207 Multi-Status reports the `displayname` property as
/// applied. RFC 4918 §9.2 mandates a `propstat` multistatus for PROPPATCH, so
/// success requires an explicit `<D:propstat>` naming `displayname` with a 2xx
/// `<D:status>`. Anything else — a body with no `propstat`, a `propstat` that
/// does not name `displayname`, or malformed XML — is fail-closed (rejected):
/// acknowledging a rename the server did not apply would desynchronize the
/// stored DisplayName from the backend collection name.
fn multistatus_displayname_ok(xml_body: &str) -> bool {
    let mut reader = quick_xml::Reader::from_str(xml_body);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    // Per-propstat state: does the current propstat mention displayname, and
    // what status did it carry?
    let mut in_propstat = false;
    let mut propstat_has_displayname = false;
    let mut propstat_status = String::new();
    let mut in_status = false;
    let mut any_ok = false;
    let mut saw_multistatus_end = false;

    macro_rules! flush {
        () => {
            if propstat_has_displayname
                && dav_status_code(&propstat_status).is_some_and(|c| (200..300).contains(&c))
            {
                any_ok = true;
            }
            propstat_has_displayname = false;
            propstat_status.clear();
        };
    }

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(quick_xml::events::Event::Start(ref e)) => match e.name().local_name().as_ref() {
                "propstat" => {
                    in_propstat = true;
                    propstat_has_displayname = false;
                    propstat_status.clear();
                }
                "displayname" if in_propstat => propstat_has_displayname = true,
                "status" if in_propstat => in_status = true,
                _ => {}
            },
            Ok(quick_xml::events::Event::Empty(ref e)) => {
                if e.name().local_name().as_ref() == "displayname" && in_propstat {
                    propstat_has_displayname = true;
                }
            }
            Ok(quick_xml::events::Event::Text(ref t)) if in_status => {
                propstat_status.push_str(t.as_ref());
            }
            Ok(quick_xml::events::Event::End(ref e)) => match e.name().local_name().as_ref() {
                "status" => in_status = false,
                "propstat" => {
                    flush!();
                    in_propstat = false;
                }
                "multistatus" => saw_multistatus_end = true,
                _ => {}
            },
            // The document ended before the multistatus element closed — treat as
            // incomplete, not success.
            Ok(quick_xml::events::Event::Eof) => break,
            // A malformed body leaves the outcome unknown: fail closed.
            Err(_) => return false,
            _ => {}
        }
        buf.clear();
    }
    if !saw_multistatus_end {
        return false;
    }
    // Success ONLY when an explicit 2xx displayname propstat was seen.
    any_ok
}

/// Normalize an etag string to its internal (unquoted) representation.
///
/// Strips the optional `W/` weak prefix, removes surrounding DQUOTE
/// characters from the opaque-tag, then re-attaches the `W/` prefix if
/// the original was weak. This handles all edge cases:
///
/// | Input          | Internal  |
/// |----------------|-----------|
/// | `"123"`        | `123`     |
/// | `123`          | `123`     |
/// | `W/"123"`      | `W/123`   |
/// | `W/123`        | `W/123`   |
/// | `W/""123""`    | `W/123`   |
fn normalize_etag_to_internal(raw: &str) -> String {
    let (is_weak, rest) = if let Some(s) = raw.strip_prefix("W/") {
        (true, s)
    } else {
        (false, raw)
    };
    let opaque = rest.trim_matches('"');
    if is_weak {
        format!("W/{}", opaque)
    } else {
        opaque.to_string()
    }
}

/// One calendar object resource as returned by a `calendar-query` REPORT.
#[derive(Debug, Clone)]
pub struct CalendarQueryItem {
    /// Resource path as the server reported it (e.g. `/dav/cal/user/Tasks/a.ics`).
    pub href: String,
    /// Normalized (unquoted, weak-prefix kept) ETag, when reported.
    pub etag: Option<String>,
    /// The full iCalendar body of the resource, when requested in the query.
    pub ics: Option<String>,
}

/// Parse a `calendar-query` REPORT 207-multistatus body into per-resource
/// (href, etag, iCalendar) triples.
///
/// The href is resolved against the collection URL so absolute server bases
/// and path-only Stalwart hrefs both work; the resource's own path (with any
/// query) is returned, matching `relative_href`'s canonicalization. Both the
/// `D:`-prefixed and unprefixed forms of `getetag`/`calendar-data` are read —
/// Stalwart always emits prefixes, but a conformant server may not.
///
/// A malformed body is a hard error: the reconcile paths treat the result as
/// the authoritative backend inventory and tombstone any mirror row whose href
/// is absent, so a silently truncated parse (e.g. an unescaped `&` in
/// `calendar-data`) must fail the whole call rather than delete valid rows.
pub fn parse_calendar_query_items(
    xml_body: &str,
    collection_href: &str,
) -> Result<Vec<CalendarQueryItem>> {
    let collection_url = reqwest::Url::parse(collection_href).ok();
    let mut reader = quick_xml::Reader::from_str(xml_body);
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();

    let mut items: Vec<CalendarQueryItem> = Vec::new();
    let mut depth = 0usize; // inside <D:response>
    let mut in_prop = false;
    let mut in_getetag = false;
    let mut in_caldata = false;
    let mut in_href = false;
    let mut href = String::new();
    let mut etag: Option<String> = None;
    let mut ics: Option<String> = None;
    let mut text = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(quick_xml::events::Event::Start(ref e)) => {
                let local = e.name().local_name();
                let name = local.as_ref();
                if name == "response" {
                    depth += 1;
                    if depth == 1 {
                        href.clear();
                        etag = None;
                        ics = None;
                    }
                } else if depth >= 1 {
                    match name {
                        "prop" => in_prop = true,
                        "getetag" if in_prop => {
                            in_getetag = true;
                            text.clear();
                        }
                        "calendar-data" if in_prop => {
                            in_caldata = true;
                            text.clear();
                        }
                        "href" if depth == 1 && !in_prop => {
                            in_href = true;
                            text.clear();
                        }
                        _ => {}
                    }
                }
            }
            Ok(quick_xml::events::Event::End(ref e)) => {
                let local = e.name().local_name();
                let name = local.as_ref();
                match name {
                    "response" => {
                        depth = depth.saturating_sub(1);
                        if depth == 0 && !href.is_empty() {
                            // Resolve the reported href against the collection.
                            let resolved = collection_url
                                .as_ref()
                                .and_then(|u| u.join(&href).ok())
                                .map(|u| {
                                    let mut out = u.path().to_string();
                                    if let Some(q) = u.query() {
                                        out.push('?');
                                        out.push_str(q);
                                    }
                                    out
                                })
                                .unwrap_or_else(|| href.clone());
                            items.push(CalendarQueryItem {
                                href: resolved,
                                etag: etag.take(),
                                ics: ics.take(),
                            });
                        }
                    }
                    "prop" => in_prop = false,
                    "getetag" if in_getetag => {
                        in_getetag = false;
                        let value = text.trim();
                        if !value.is_empty() {
                            etag = Some(normalize_etag_to_internal(value));
                        }
                        text.clear();
                    }
                    "calendar-data" if in_caldata => {
                        in_caldata = false;
                        if !text.trim().is_empty() {
                            ics = Some(std::mem::take(&mut text));
                        }
                        text.clear();
                    }
                    "href" if depth == 1 && !in_prop && in_href => {
                        in_href = false;
                        href = text.trim().to_string();
                        text.clear();
                    }
                    _ => {}
                }
            }
            Ok(quick_xml::events::Event::Text(ref t)) => {
                if in_getetag || in_caldata || in_href {
                    text.push_str(t.as_ref());
                }
            }
            Ok(quick_xml::events::Event::GeneralRef(ref r)) => {
                // Character references may appear in hrefs as well as in
                // calendar-data (e.g. `/Tasks/a&amp;b.ics`), so decode them
                // wherever we are collecting text.
                let decoded = crate::util::resolve_xml_reference(r.as_ref());
                if in_getetag || in_caldata || in_href {
                    text.push_str(&decoded);
                }
            }
            Ok(quick_xml::events::Event::CData(ref c)) => {
                if in_caldata {
                    text.push_str(c.as_ref());
                }
            }
            Ok(quick_xml::events::Event::Eof) => break,
            Err(e) => {
                return Err(anyhow::anyhow!(
                    "malformed calendar-query multistatus for {}: {}",
                    collection_href,
                    e
                ));
            }
            _ => {}
        }
        buf.clear();
    }
    Ok(items)
}

#[cfg(test)]
mod tests;
