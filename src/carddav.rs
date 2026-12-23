// src/carddav.rs
use crate::config::Config;
use anyhow::{Result, anyhow};
use reqwest::{Client, StatusCode};
use std::time::Duration;
use tracing::warn;

/// CardDAV client for contacts sync.
///
/// Stalwart Mailserver serves CardDAV under `/dav/card/{user}/` (the
/// addressbook home set), so `base` is the CardDAV root
/// (`http://host:port/dav/card`) and [`Self::addressbook_home`] appends the
/// per-user segment.
pub struct CarddavClient {
    pub base: String,
    pub client: Client,
    /// Ceiling on ONE vCard RESOURCE body.
    ///
    /// A vCard carries its photo base64-inflated (4/3) and folded (RFC 6350
    /// §3.2), so a single resource is legitimately larger than one line of a
    /// LISTING; it is bounded by [`crate::contacts::contact_vcard_body_cap`]
    /// (derived from the contact-photo cap) rather than by the listing
    /// ceiling, which would refuse a legitimate maximum-size photo.
    pub vcard_body_cap: usize,
    /// Ceiling on a LISTING body (an `addressbook-query` REPORT or the
    /// fallback PROPFIND multistatus). Defaults to
    /// [`MAX_CARDDAV_BODY_BYTES`]; injectable so a test can drive the
    /// oversized-listing fallback without materialising a 32 MiB body.
    pub listing_body_cap: usize,
}

/// Represents a contact entry from CardDAV.
#[derive(Debug, Clone)]
pub struct Contact {
    pub href: String,
    pub etag: Option<String>,
    pub vcard: String,
}

/// The numeric status of a DAV `<status>` line (`HTTP/1.1 200 OK` → 200).
fn dav_status_code(text: &str) -> Option<u16> {
    text.split_whitespace().find_map(|t| t.parse::<u16>().ok())
}

/// What one `<response>` in a DAV multistatus says about its resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DavMember {
    /// The server answered for the resource (or for the collection itself).
    Present,
    /// The server authoritatively reports the resource as gone (404/410).
    Gone,
    /// The server could NOT answer for this resource (any other non-2xx), so
    /// the listing cannot be trusted to be complete.
    Failed,
}

/// Classify one `<response>` of a CardDAV multistatus (RFC 4918 §13.1.2).
///
/// RFC 4918 §13.1.2 distinguishes the RESOURCE status (a direct `<status>`
/// child of `<response>`) from a PROPSTAT status (nested inside
/// `<propstat>`). Only a response-level 404/410 means the contact is absent; a
/// propstat 404 just says the requested property is missing while the contact
/// is live. Any OTHER non-2xx — including the collection-level 507 a truncated
/// multistatus carries (RFC 6352 §8.6.2) — means the server could not answer,
/// so a listing built from this multistatus would silently omit a live member
/// and the EAS diff would then report it as deleted.
fn classify_dav_response(resp_elem: &roxmltree::Node<'_, '_>) -> DavMember {
    let mut gone = false;
    for st in resp_elem.children().filter(|n| n.has_tag_name("status")) {
        let Some(code) = st.text().and_then(dav_status_code) else {
            continue;
        };
        if (200..300).contains(&code) {
            continue;
        }
        if code == 404 || code == 410 {
            gone = true;
        } else {
            return DavMember::Failed;
        }
        break;
    }
    for ps in resp_elem.children().filter(|n| n.has_tag_name("propstat")) {
        for st in ps.children().filter(|n| n.has_tag_name("status")) {
            let Some(code) = st.text().and_then(dav_status_code) else {
                continue;
            };
            // A 404 PROPSTAT means the property is missing, not the resource.
            if (200..300).contains(&code) || code == 404 {
                continue;
            }
            return DavMember::Failed;
        }
    }
    if gone {
        DavMember::Gone
    } else {
        DavMember::Present
    }
}

/// The identity of a listing href: the absolute URL it resolves to against the
/// addressbook home.
///
/// Used for membership comparison (listing dedup, the multiget-served set) AND
/// by `contacts::plan_contact_diff`, so a contact keeps its ServerId when a
/// later listing spells the SAME resource differently. RFC 4918 §9.1 lets a
/// multistatus answer a bare leaf name (`a.vcf`) or a path
/// (`/dav/card/u/a.vcf`) for the same resource, so comparing raw strings would
/// treat one contact as two — and `contacts::contact_server_id` hashes the
/// href, so the client would be handed two ServerIds for it. An href that
/// cannot be resolved compares against itself.
pub(crate) fn href_identity(home: &str, href: &str) -> String {
    reqwest::Url::parse(home)
        .and_then(|base| base.join(href))
        .map(|url| url.to_string())
        .unwrap_or_else(|_| href.to_string())
}

/// Ceiling on a CardDAV LISTING body.
///
/// An `addressbook-query` multistatus carries every vCard of the address book
/// (inline photos included) and is entirely backend-authored, so it is bounded
/// BEFORE decode. The value IS CalDAV's `MAX_CALDAV_BODY_BYTES` — one ceiling
/// for every DAV body — and a larger listing is refused with the typed
/// [`crate::caldav::CalDavBodyTooLarge`] instead of buffered whole. An
/// oversized `addressbook-query` REPORT then degrades to the per-resource
/// fallback (each card has its own, larger single-resource ceiling); an
/// oversized PROPFIND is a hard refusal.
pub(crate) const MAX_CARDDAV_BODY_BYTES: usize = crate::caldav::MAX_CALDAV_BODY_BYTES;

/// Read a CardDAV response body, refusing one past `limit` with the typed
/// [`crate::caldav::CalDavBodyTooLarge`].
///
/// `Content-Length` short-circuits the read; without it the body is streamed
/// with a running total so the ceiling is enforced BEFORE the bytes are
/// retained. Typed (not a plain `anyhow!`) so a caller can tell a bound from a
/// transport failure, exactly as the CalDAV reader does.
pub(crate) async fn read_body_capped_to(
    mut resp: reqwest::Response,
    limit: usize,
) -> Result<String> {
    if let Some(len) = resp.content_length()
        && len as usize > limit
    {
        return Err(anyhow::Error::new(crate::caldav::CalDavBodyTooLarge {
            limit,
        }));
    }
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| anyhow!("CardDAV body read failed: {}", e))?
    {
        if buf.len().saturating_add(chunk.len()) > limit {
            return Err(anyhow::Error::new(crate::caldav::CalDavBodyTooLarge {
                limit,
            }));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

impl CarddavClient {
    /// Construct a new CardDAV client from configuration.
    pub fn new(cfg: &Config) -> Result<Self> {
        let client = Client::builder().timeout(Duration::from_secs(30)).build()?;
        let base = Self::sanitize_base_url(&cfg.carddav_base);
        Ok(Self {
            base,
            client,
            vcard_body_cap: crate::contacts::contact_vcard_body_cap(cfg),
            listing_body_cap: MAX_CARDDAV_BODY_BYTES,
        })
    }

    /// Derive CardDAV base from CalDAV base if not explicitly configured.
    /// Stalwart serves CardDAV under `/dav/card` next to CalDAV's `/dav/cal`,
    /// so a CalDAV base of `http://host:port/dav` (or `.../dav/`) maps to
    /// `http://host:port/dav/card`. Any other shape keeps its path and gains
    /// a `/card` segment.
    pub fn from_caldav_base(caldav_base: &str, vcard_body_cap: usize) -> Result<Self> {
        let base = Self::derive_base_from_caldav(caldav_base);
        let client = Client::builder().timeout(Duration::from_secs(30)).build()?;
        Ok(Self {
            base,
            client,
            vcard_body_cap,
            listing_body_cap: MAX_CARDDAV_BODY_BYTES,
        })
    }

    /// Pure derivation of the CardDAV base from a CalDAV base, used by both
    /// the config loader and [`Self::from_caldav_base`].
    ///
    /// Stalwart serves CalDAV at `{root}/dav/cal/{user}/` and CardDAV at
    /// `{root}/dav/card/{user}/`, so the CardDAV base is the CalDAV base with
    /// any calendar sub-path dropped and `/card` appended
    /// (`http://host/dav` → `http://host/dav/card`,
    /// `http://host/dav/cal` → `http://host/dav/card`).
    ///
    /// The match runs against the URL *path* only, so a host or port that
    /// contains `dav` (e.g. `https://dav.example.com/…`) is never mistaken for
    /// the DAV root.
    pub fn derive_base_from_caldav(caldav_base: &str) -> String {
        let trimmed = caldav_base.trim_end_matches('/');
        if trimmed.is_empty() {
            return String::new();
        }
        let (origin, path) = Self::split_origin_and_path(trimmed);
        let path = path.trim_end_matches('/');
        // A `/dav` segment is the DAV root; anything after it (e.g. `/cal`) is a
        // collection sub-path that must be dropped.
        let new_path = match path.rfind("/dav") {
            Some(idx)
                if path[idx + "/dav".len()..].is_empty()
                    || path[idx + "/dav".len()..].starts_with('/') =>
            {
                format!("{}/card", &path[..idx + "/dav".len()])
            }
            _ => format!("{path}/card"),
        };
        format!("{origin}{new_path}")
    }

    /// Split a URL-ish string into its origin (`scheme://host[:port]`) and its
    /// path. Falls back to a scheme-relative split when the value is not a
    /// parseable absolute URL.
    fn split_origin_and_path(value: &str) -> (String, String) {
        if let Ok(url) = reqwest::Url::parse(value) {
            let origin = match url.port() {
                Some(port) => format!(
                    "{}://{}:{}",
                    url.scheme(),
                    url.host_str().unwrap_or(""),
                    port
                ),
                None => format!("{}://{}", url.scheme(), url.host_str().unwrap_or("")),
            };
            return (origin, url.path().to_string());
        }
        let scheme_end = value.find("://").map(|i| i + 3).unwrap_or(0);
        match value[scheme_end..].find('/') {
            Some(rel) => {
                let split = scheme_end + rel;
                (value[..split].to_string(), value[split..].to_string())
            }
            None => (value.to_string(), String::new()),
        }
    }

    /// Sanitize base URL by removing embedded credentials.
    fn sanitize_base_url(carddav_base: &str) -> String {
        match reqwest::Url::parse(carddav_base) {
            Ok(mut url) => {
                let had_creds = !url.username().is_empty() || url.password().is_some();
                if had_creds {
                    warn!(
                        "CardDAV base URL contains embedded credentials; these will be ignored. Sanitizing URL."
                    );
                    url.set_username("").ok();
                    url.set_password(None).ok();
                    url.to_string()
                } else {
                    carddav_base.to_string()
                }
            }
            Err(_) => carddav_base.to_string(),
        }
    }

    /// Build the addressbook home set URL for a given user:
    /// `{base}/{username}/` where `base` is the CardDAV root
    /// (`…/dav/card`), matching Stalwart's `/dav/card/{user}/` home.
    pub fn addressbook_home(&self, username: &str) -> String {
        format!("{}/{}/", self.base.trim_end_matches('/'), username)
    }

    /// Verify credentials by performing a PROPFIND on the addressbook home.
    pub async fn verify_credentials(&self, username: &str, password: &str) -> bool {
        let home_url = self.addressbook_home(username);
        let body = r#"<?xml version="1.0" encoding="utf-8"?>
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
            .body(body)
            .send()
            .await
        {
            Ok(r) => r.status().is_success() || r.status().as_u16() == 207,
            Err(_) => false,
        }
    }

    /// Fetch a single contact vCard by its href.
    ///
    /// RFC 4918 §9.1 lets a REPORT answer a bare leaf name OR an absolute
    /// path; `Url::join` resolves either form against the addressbook home,
    /// where plain concatenation would double an absolute path
    /// (`<home>/dav/card/u/x.vcf`).
    pub async fn get_contact(
        &self,
        username: &str,
        password: &str,
        href: &str,
    ) -> Result<(String, Option<String>)> {
        self.get_contact_optional(username, password, href)
            .await?
            .ok_or_else(|| anyhow!("CardDAV GET failed: 404 Not Found"))
    }

    /// [`Self::get_contact`], but a 404/410 is `Ok(None)`: the member the
    /// server listed has vanished (a deletion race, RFC 9110 §15.5.5), which a
    /// caller may skip. Any other failure is still an error — a listing that
    /// silently dropped an unreadable member would read as "this contact has
    /// no photo".
    ///
    /// The body is bounded by [`Self::vcard_body_cap`], NOT by the listing
    /// ceiling: one vCard's photo is base64-inflated, so a legitimate
    /// maximum-size photo is larger than a listing line.
    pub async fn get_contact_optional(
        &self,
        username: &str,
        password: &str,
        href: &str,
    ) -> Result<Option<(String, Option<String>)>> {
        let home = self.addressbook_home(username);
        let base_url = reqwest::Url::parse(&home)
            .map_err(|e| anyhow!("invalid CardDAV base URL {}: {}", home, e))?;
        let url = base_url
            .join(href)
            .map_err(|e| anyhow!("invalid CardDAV href {}: {}", href, e))?;
        // The href comes from the backend's multistatus and is joined into an
        // absolute URL that then carries the user's Basic credentials. A
        // relative path or a same-origin absolute reference is fine; anything
        // else (another host/scheme/port, or embedded userinfo) must be
        // rejected so the credentials are never sent off-origin.
        if url.origin() != base_url.origin()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(anyhow!(
                "refusing off-origin CardDAV href {} (configured origin {})",
                url,
                base_url.origin().ascii_serialization()
            ));
        }
        let resp = self
            .client
            .get(url)
            .basic_auth(username, Some(password))
            .send()
            .await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND
            || resp.status() == reqwest::StatusCode::GONE
        {
            return Ok(None);
        }
        if !resp.status().is_success() {
            return Err(anyhow!("CardDAV GET failed: {}", resp.status()));
        }
        let etag = resp
            .headers()
            .get("ETag")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let body = read_body_capped_to(resp, self.vcard_body_cap).await?;
        // A 2xx with a blank body is NOT a contact: a vCard is delimited by
        // BEGIN:VCARD/END:VCARD (RFC 6350 §3.3), so an empty resource is a
        // backend fault. Reporting it as "absent" would drop a listed member
        // from a SUCCESSFUL listing, which the EAS diff then reports as a
        // deletion — fail closed instead.
        if body.trim().is_empty() {
            return Err(anyhow!("CardDAV GET returned an empty vCard for {}", href));
        }
        Ok(Some((body, etag)))
    }

    /// Create or update a contact.
    /// `href` is the filename (e.g., "contact123.vcf"); if None, server will assign a new one.
    /// Returns the final href and etag.
    pub async fn put_contact(
        &self,
        username: &str,
        password: &str,
        href: Option<&str>,
        vcard: &str,
    ) -> Result<(String, String)> {
        let home = self.addressbook_home(username);
        let url = match href {
            Some(h) => format!("{}{}", home, h),
            None => home.trim_end_matches('/').to_string(),
        };
        let resp = self
            .client
            .put(&url)
            .basic_auth(username, Some(password))
            .header("Content-Type", "text/vcard; charset=utf-8")
            .body(vcard.to_string())
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() && status != reqwest::StatusCode::CREATED {
            return Err(anyhow!("CardDAV PUT failed: {}", status));
        }
        // Extract Location header for new resource if created
        let final_href = if let Some(loc) = resp.headers().get("Location") {
            // Extract path portion
            let loc_url = loc
                .to_str()
                .map_err(|_| anyhow!("Invalid Location header"))?;
            // Get the part after the home URL
            loc_url.strip_prefix(&home).unwrap_or(loc_url).to_string()
        } else {
            // If no Location, use provided href or empty string
            href.unwrap_or("").to_string()
        };
        let etag = resp
            .headers()
            .get("ETag")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string())
            .unwrap_or_else(|| "".to_string());
        Ok((final_href, etag))
    }

    /// Delete a contact by its href.
    pub async fn delete_contact(&self, username: &str, password: &str, href: &str) -> Result<()> {
        let home = self.addressbook_home(username);
        let url = format!("{}{}", home, href);
        let resp = self
            .client
            .delete(&url)
            .basic_auth(username, Some(password))
            .send()
            .await?;
        if !resp.status().is_success() {
            return Err(anyhow!("CardDAV DELETE failed: {}", resp.status()));
        }
        Ok(())
    }

    /// Create a new contact by POSTing a vCard to the addressbook home.
    /// Returns (href, etag). href is relative to addressbook home.
    pub async fn create_contact(
        &self,
        username: &str,
        password: &str,
        vcard: &str,
    ) -> Result<(String, String)> {
        let home = self.addressbook_home(username);
        let resp = self
            .client
            .post(&home)
            .basic_auth(username, Some(password))
            .header("Content-Type", "text/vcard; charset=utf-8")
            .body(vcard.to_string())
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() && status != StatusCode::CREATED {
            return Err(anyhow!("CardDAV POST failed: {}", status));
        }
        // Location header gives absolute URL; extract path relative to home
        let location = resp
            .headers()
            .get("Location")
            .ok_or_else(|| anyhow!("Missing Location header in create response"))?;
        let loc_str = location
            .to_str()
            .map_err(|_| anyhow!("Invalid Location header"))?;
        let href = loc_str
            .strip_prefix(&home)
            .unwrap_or(loc_str)
            .trim_end_matches('/')
            .to_string();
        // ETag header (may include quotes)
        let etag = resp
            .headers()
            .get("ETag")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        Ok((href, etag))
    }

    /// Hrefs of every contact in the addressbook, WITHOUT `<address-data>`.
    ///
    /// The MAPI contact-photo path needs exactly ONE contact per request; a
    /// full [`Self::list_contacts`] re-transfers every vCard (inline photos
    /// included) for each read, so a folder view that materialises N avatars
    /// costs O(N²) transfers. This listing carries only the hrefs, whose hash
    /// IS the MAPI row id.
    ///
    /// `Ok(None)` means the server did not answer the REPORT with a
    /// multistatus (a server without CardDAV REPORT support): the caller falls
    /// back to the full listing instead of treating the address book as empty.
    pub async fn list_contact_hrefs(
        &self,
        username: &str,
        password: &str,
    ) -> Result<Option<Vec<String>>> {
        let home = self.addressbook_home(username);
        // RFC 6352 §8.6: `CARDDAV:filter` is REQUIRED in an addressbook-query
        // (an empty filter matches every contact). A server that validates the
        // REPORT body rejects a filter-less query, which would make the caller
        // give up the targeted lookup.
        let query_body = r#"<?xml version="1.0"?>
<C:addressbook-query xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:carddav">
  <D:prop><D:getetag/></D:prop>
  <C:filter/>
</C:addressbook-query>"#;
        let resp = self
            .client
            .request(reqwest::Method::from_bytes(b"REPORT")?, &home)
            .basic_auth(username, Some(password))
            .header("Depth", "1")
            .header("Content-Type", "text/xml")
            .body(query_body)
            .send()
            .await?;
        if resp.status() != reqwest::StatusCode::MULTI_STATUS {
            return Ok(None);
        }
        let xml = read_body_capped_to(resp, self.listing_body_cap).await?;
        let doc =
            roxmltree::Document::parse(&xml).map_err(|e| anyhow!("XML parse error: {}", e))?;
        let mut hrefs = Vec::new();
        let mut member_failed = false;
        for resp_elem in doc.descendants().filter(|n| n.has_tag_name("response")) {
            let Some(href_node) = resp_elem.descendants().find(|n| n.has_tag_name("href")) else {
                continue;
            };
            let href = href_node.text().unwrap_or("").trim();
            // EVERY response status must be 2xx (except a member the server
            // reports GONE): a 4xx/5xx means the server could not answer for
            // that href, so the listing cannot be trusted to be complete.
            // Dropping the href would turn a backend failure into a clean
            // "no photo". This is checked BEFORE excluding the empty/collection
            // href: RFC 6352 §8.6.2 permits a truncated multistatus with a
            // collection-level 507, and that href ends in '/'.
            match classify_dav_response(&resp_elem) {
                DavMember::Failed => {
                    member_failed = true;
                    break;
                }
                DavMember::Gone => continue,
                DavMember::Present => {}
            }
            // The collection itself is not a member (trailing slash).
            if href.is_empty() || href.ends_with('/') {
                continue;
            }
            hrefs.push(href.to_string());
        }
        if member_failed {
            tracing::warn!(
                target: "carddav",
                "addressbook-query answered a per-member error; reporting the listing as unusable"
            );
            return Ok(None);
        }
        Ok(Some(hrefs))
    }

    /// List contacts from the addressbook.
    /// Returns (contacts vec, sync_token). sync_token can be used for later sync queries.
    /// Fetch all contacts from the addressbook using a single addressbook-query REPORT.
    /// This is much more efficient than PROPFIND + individual GETs per contact.
    pub async fn list_contacts(
        &self,
        username: &str,
        password: &str,
        _sync_token: Option<&str>,
    ) -> Result<(Vec<Contact>, Option<String>)> {
        let home = self.addressbook_home(username);

        // Use CardDAV addressbook-query REPORT to fetch all vCards in a single request.
        // This returns <address-data> containing full vCard for each contact.
        let query_body = r#"<?xml version="1.0"?>
<C:addressbook-query xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:carddav">
  <D:prop>
    <D:getetag/>
    <C:address-data/>
  </D:prop>
</C:addressbook-query>"#;

        let resp = self
            .client
            .request(reqwest::Method::from_bytes(b"REPORT")?, &home)
            .basic_auth(username, Some(password))
            .header("Depth", "1")
            .header("Content-Type", "text/xml")
            .body(query_body)
            .send()
            .await?;

        if !resp.status().is_success() {
            // If REPORT is not supported, fall back to PROPFIND+multiget
            return self.list_contacts_fallback(username, password).await;
        }

        let xml = match read_body_capped_to(resp, self.listing_body_cap).await {
            Ok(xml) => xml,
            // A SUCCESSFUL REPORT whose aggregate body exceeds the listing
            // ceiling is not an unusable address book: every individual card
            // may still fit its own (base64-inflated) ceiling. Degrade to
            // PROPFIND + per-resource GETs — the same fallback the Tasks/Notes
            // `calendar-query` path uses for an oversized aggregate — instead
            // of failing the collection forever while the backend keeps
            // sending the same listing.
            Err(e)
                if e.downcast_ref::<crate::caldav::CalDavBodyTooLarge>()
                    .is_some() =>
            {
                tracing::warn!(
                    target: "carddav",
                    "addressbook-query REPORT exceeds the listing ceiling; falling back to per-resource GETs"
                );
                return self.list_contacts_fallback(username, password).await;
            }
            Err(e) => return Err(e),
        };
        let doc =
            roxmltree::Document::parse(&xml).map_err(|e| anyhow!("XML parse error: {}", e))?;

        let mut contacts = Vec::new();
        let mut new_sync_token = None;

        // Process each <D:response> element containing a contact
        for resp_elem in doc.descendants().filter(|n| n.has_tag_name("response")) {
            // RFC 6352 §8.6.2 permits a TRUNCATED multistatus, and a member the
            // server could not answer for must not be dropped: an omitted live
            // contact is indistinguishable from a deleted one, and the EAS diff
            // would report it as such.
            match classify_dav_response(&resp_elem) {
                DavMember::Failed => {
                    return Err(anyhow!(
                        "CardDAV addressbook-query answered a per-member error; the listing is incomplete"
                    ));
                }
                DavMember::Gone => continue,
                DavMember::Present => {}
            }
            let href_elem = resp_elem.descendants().find(|n| n.has_tag_name("href"));
            let etag_elem = resp_elem.descendants().find(|n| n.has_tag_name("getetag"));
            let addr_elem = resp_elem
                .descendants()
                .find(|n| n.has_tag_name("address-data"));

            if let (Some(href_node), Some(etag_node)) = (href_elem, etag_elem) {
                let href = href_node.text().unwrap_or("").trim().to_string();
                let etag = etag_node.text().unwrap_or("").trim().to_string();

                // Extract vCard from <address-data> if present, otherwise will fetch via GET later
                let vcard = if let Some(addr_node) = addr_elem {
                    // address-data may contain CDATA or direct text; concatenate all text nodes
                    addr_node
                        .text()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                } else {
                    None
                };

                // Only include contacts (skip collection itself)
                if !href.is_empty() && etag != "\"\"" && !href.ends_with('/') {
                    // If vCard missing from REPORT, fetch it separately (shouldn't happen with Stalwart)
                    let vcard = if let Some(vc) = vcard {
                        vc
                    } else {
                        // Fallback: GET the vCard (rare). A member that
                        // vanished between the REPORT and the GET is skipped;
                        // any other failure aborts the listing, because a
                        // silently dropped member is indistinguishable from
                        // "this contact does not exist".
                        match self.get_contact_optional(username, password, &href).await {
                            Ok(Some((vc, _))) => vc,
                            Ok(None) => continue,
                            Err(e) => {
                                return Err(
                                    e.context(format!("CardDAV member GET for {href} failed"))
                                );
                            }
                        }
                    };

                    contacts.push(Contact {
                        href,
                        etag: Some(etag),
                        vcard,
                    });
                }
            }

            // Capture sync token if available (only first occurrence)
            if new_sync_token.is_none()
                && let Some(etag_elem) = resp_elem
                    .descendants()
                    .find(|n| n.has_tag_name("sync-token"))
                && let Some(tok) = etag_elem.text()
            {
                new_sync_token = Some(tok.trim().to_string());
            }
        }

        Ok((contacts, new_sync_token))
    }

    /// Fallback implementation using PROPFIND + individual GETs.
    /// Retained for compatibility with CardDAV servers that don't support addressbook-query.
    async fn list_contacts_fallback(
        &self,
        username: &str,
        password: &str,
    ) -> Result<(Vec<Contact>, Option<String>)> {
        let home = self.addressbook_home(username);
        // PROPFIND body to request etags only
        let body = r#"<?xml version="1.0"?>
<D:propfind xmlns:D="DAV:">
  <D:prop>
    <D:getetag/>
  </D:prop>
</D:propfind>"#;

        let resp = self
            .client
            .request(reqwest::Method::from_bytes(b"PROPFIND")?, &home)
            .basic_auth(username, Some(password))
            .header("Depth", "1")
            .header("Content-Type", "text/xml")
            .body(body)
            .send()
            .await?;

        if !resp.status().is_success() {
            return Err(anyhow!("CardDAV PROPFIND failed: {}", resp.status()));
        }

        let xml = read_body_capped_to(resp, self.listing_body_cap).await?;
        let doc =
            roxmltree::Document::parse(&xml).map_err(|e| anyhow!("XML parse error: {}", e))?;

        let mut contacts = Vec::new();
        let new_sync_token = None;

        // Collect hrefs/etags first. A member the server could not answer for
        // makes the whole inventory unusable: the individual GETs below are
        // driven by this list, so a silently omitted member would vanish from a
        // SUCCESSFUL listing and the EAS diff would report it as deleted.
        let mut items = Vec::new();
        let mut listed: std::collections::HashSet<String> = std::collections::HashSet::new();
        for resp_elem in doc.descendants().filter(|n| n.has_tag_name("response")) {
            let href_elem = resp_elem.descendants().find(|n| n.has_tag_name("href"));
            let etag_elem = resp_elem.descendants().find(|n| n.has_tag_name("getetag"));

            // RFC 6352 §8.6.2 permits a TRUNCATED multistatus: the collection
            // itself (and any member the server could not answer for) carries
            // a 4xx/5xx status. Only a resource-level 404/410 means the member
            // is gone (RFC 4918 §13.1.2); anything else must fail the listing
            // rather than shrink it.
            match classify_dav_response(&resp_elem) {
                DavMember::Failed => {
                    return Err(anyhow!(
                        "CardDAV PROPFIND answered a per-member error; the address book inventory is incomplete"
                    ));
                }
                DavMember::Gone => continue,
                DavMember::Present => {}
            }

            if let (Some(href_node), Some(etag_node)) = (href_elem, etag_elem) {
                let href = href_node.text().unwrap_or("").trim().to_string();
                let etag = etag_node.text().unwrap_or("").trim().to_string();
                if !href.is_empty() && etag != "\"\"" && !href.ends_with('/') {
                    // Two spellings of one resource must yield ONE contact.
                    if listed.insert(href_identity(&home, &href)) {
                        items.push((href, etag));
                    }
                }
            }
        }

        // The hrefs the multiget REPORT actually served, keyed by RESOLVED
        // identity (see `href_identity`): the REPORT may spell a member
        // `/dav/card/u/a.vcf` where PROPFIND answered `a.vcf`, and a raw-string
        // comparison would then fetch and return the same contact twice under
        // two ServerIds. Every PROPFIND item NOT in this set is fetched
        // individually below, so a REPORT that omits a member's `<address-data>`
        // (or answers a partial multistatus) cannot make a live contact vanish
        // from a successful listing.
        let mut served: std::collections::HashSet<String> = std::collections::HashSet::new();

        // Batch fetch vCards in a single multiget REPORT for remaining items
        // (More efficient than individual GETs).
        if !items.is_empty() {
            // Build a multi-get REPORT using <address-data> requests
            let report_body = r#"<?xml version="1.0"?>
<C:addressbook-query xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:carddav">
  <D:prop>
    <D:getetag/>
    <C:address-data/>
  </D:prop>
  <C:filter/>
</C:addressbook-query>"#
                .to_string();

            let resp = self
                .client
                .request(reqwest::Method::from_bytes(b"REPORT")?, &home)
                .basic_auth(username, Some(password))
                .header("Depth", "1")
                .header("Content-Type", "text/xml")
                .body(report_body)
                .send()
                .await?;

            if resp.status().is_success()
                && let Ok(xml) = read_body_capped_to(resp, self.listing_body_cap).await
                && let Ok(doc) = roxmltree::Document::parse(&xml)
            {
                for resp_elem in doc.descendants().filter(|n| n.has_tag_name("response")) {
                    let href_elem = resp_elem.descendants().find(|n| n.has_tag_name("href"));
                    let etag_elem = resp_elem.descendants().find(|n| n.has_tag_name("getetag"));
                    let addr_elem = resp_elem
                        .descendants()
                        .find(|n| n.has_tag_name("address-data"));

                    if let (Some(href_node), Some(etag_node)) = (href_elem, etag_elem) {
                        let href = href_node.text().unwrap_or("").trim().to_string();
                        let etag = etag_node.text().unwrap_or("").trim().to_string();
                        let vcard = addr_elem
                            .and_then(|n| n.text())
                            .unwrap_or("")
                            .trim()
                            .to_string();
                        if !vcard.is_empty() && !href.is_empty() && etag != "\"\"" {
                            served.insert(href_identity(&home, &href));
                            contacts.push(Contact {
                                href,
                                etag: Some(etag),
                                vcard,
                            });
                        }
                    }
                }
            }
        }

        // Fetch every item the multiget did NOT serve (the REPORT was
        // unsupported, oversized, unparseable, or simply omitted the member)
        // through an individual GET. Each GET is bounded to the vCard ceiling,
        // and a body that cannot be read is an ERROR: a successful listing that
        // silently OMITS a synced contact makes the EAS diff report it as
        // deleted, so a bound or transport failure must never be read as "this
        // contact does not exist".
        for (href, etag) in items {
            if served.contains(&href_identity(&home, &href)) {
                continue;
            }
            // Route through `get_contact_optional`: it resolves the href with
            // `Url::join` (RFC 4918 §9.1 lets a REPORT answer a bare leaf name
            // OR an absolute path, and plain concatenation would double a
            // root-relative path into `<home>/dav/card/u/x.vcf` → 404 → a live
            // contact reported as deleted), enforces the configured origin
            // before attaching the user's credentials, and applies the
            // single-resource vCard ceiling.
            let (vcard, get_etag) = match self.get_contact_optional(username, password, &href).await
            {
                // RFC 9110 §15.5.5: the resource vanished between PROPFIND and
                // GET, so it is genuinely not part of this listing.
                Ok(None) => continue,
                Ok(Some((vcard, get_etag))) => (vcard, get_etag),
                // `.with_context` keeps the typed `CalDavBodyTooLarge` in the
                // error chain, so a caller can still downcast the refusal.
                Err(e) => return Err(e.context(format!("CardDAV GET {href} failed"))),
            };
            // Pair the body with the ETag from the SAME read. Using the earlier
            // PROPFIND ETag would store a revision that may not match the body
            // (a concurrent edit between PROPFIND and GET), and the next diff
            // could then suppress the correction. Fall back to the PROPFIND
            // ETag only when the GET omits one.
            contacts.push(Contact {
                href,
                etag: get_etag.or(Some(etag)),
                vcard,
            });
        }

        Ok((contacts, new_sync_token))
    }
}

#[cfg(test)]
mod tests;
