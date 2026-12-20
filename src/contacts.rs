// src/contacts.rs
// EAS contact sync (MS-ASCNTC) with a JMAP-first backend.
//
// Backend order (mirrors the calendar implementation):
//   1. JMAP Contacts (`urn:ietf:params:jmap:contacts`, RFC 9610 with
//      JSCard per RFC 9553) — default when Stalwart advertises the
//      capability and `GATEWAY_PREFER_JMAP_CONTACTS` is enabled.
//   2. CardDAV (legacy fallback).
//
// The EAS <-> vCard mapping is lossless for the MS-ASCNTC field set:
// structured names (title/given/middle/surname/suffix), up to three typed
// e-mails, typed phone numbers (work x2, home x2, mobile, work fax, home
// fax, pager, car, radio), the three typed postal addresses
// (home/business/other, all components), company/department, job title,
// birthday, wedding anniversary, notes, picture, web page, nickname,
// spouse, children and FileAs.

use crate::carddav::Contact as CarddavContact;
use crate::jscard::{jscard_to_vcard, vcard_to_jscard};
use crate::storage::ContactRow;
use crate::util::resolve_xml_reference;
use crate::vcard::{self, Adr, Email, Name, Parameter, Property, Tel, Vcard};
use anyhow::{Context as _, anyhow};
use base64::Engine as _;
use futures_util::StreamExt as _;
use reqwest::StatusCode;
use std::collections::HashSet;
use std::fmt::Write as _;
use uuid::Uuid;

// --------------------------------------------------------------------------
// EAS field mapping constants
// --------------------------------------------------------------------------

/// Field-class names used in `ContactsMutation::Change` merge logic.
const K_NAME: &str = "name";
const K_EMAILS: &str = "emails";
const K_PHONES: &str = "phones";
const K_ADDR_HOME: &str = "addresses:home";
const K_ADDR_WORK: &str = "addresses:work";
const K_ADDR_OTHER: &str = "addresses:other";
const K_ORG: &str = "org";
const K_TITLE: &str = "title";
const K_NOTE: &str = "note";
const K_BDAY: &str = "bday";
const K_ANNIVERSARY: &str = "anniversary";
const K_NICKNAME: &str = "nickname";
const K_URL: &str = "url";
const K_PHOTO: &str = "photo";
const K_FILEAS: &str = "fileas";
const K_DEPARTMENT: &str = "department";
const K_SPOUSE: &str = "spouse";
const K_CHILDREN: &str = "children";

// --------------------------------------------------------------------------
// EAS rendering (backend vCard -> MS-ASCNTC ApplicationData)
// --------------------------------------------------------------------------

/// Render a contact for EAS Sync in MS-ASCNTC format.
/// The returned XML is the content of `<ApplicationData>` with
/// `Contacts:`-prefixed fields.
pub fn render_eas_contact(_server_id: &str, carddav_contact: &CarddavContact) -> String {
    let vcard = match vcard::parse_vcard_from_data(&carddav_contact.vcard) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(href = %carddav_contact.href, error = %e, "Failed to parse vCard, using blank");
            Vcard::default()
        }
    };

    let mut xml = String::new();

    // -- Structured name ---------------------------------------------------
    // Prefer the structured N. If absent, keep FN as FileAs and FirstName
    // (never split multi-part names into fake first/last components).
    let n = vcard.structured_name();
    let fn_val = vcard.full_name().unwrap_or_default();
    match n {
        Some(n) => {
            eas_field(&mut xml, "FirstName", &n.given);
            eas_field(&mut xml, "MiddleName", &n.additional);
            eas_field(&mut xml, "LastName", &n.family);
            eas_field(&mut xml, "Suffix", &n.suffix);
            eas_field(&mut xml, "Title", &n.prefix);
        }
        None => {
            eas_field(&mut xml, "FirstName", fn_val);
        }
    }

    // FileAs
    let file_as = vcard
        .file_as()
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            n.and_then(|n| {
                if !n.family.is_empty() && !n.given.is_empty() {
                    Some(format!("{}, {}", n.family, n.given))
                } else {
                    None
                }
            })
        })
        .unwrap_or_else(|| fn_val.to_string());
    eas_field(&mut xml, "FileAs", &file_as);

    // Company / department / job title
    if let Some(org) = vcard.org() {
        eas_field(
            &mut xml,
            "CompanyName",
            org.first().map(String::as_str).unwrap_or(""),
        );
        if let Some(u) = org.get(1) {
            eas_field(&mut xml, "Department", u);
        }
    }
    if let Some(dept) = vcard.department()
        && !dept.is_empty()
        && !xml.contains("<Contacts:Department>")
    {
        eas_field(&mut xml, "Department", &dept);
    }
    eas_field(&mut xml, "JobTitle", vcard.title().unwrap_or_default());

    // Emails: PREF first, then declaration order, up to three slots.
    let mut emails = vcard.typed_emails();
    emails.sort_by_key(|e| {
        e.params
            .iter()
            .find_map(|p| match p {
                Parameter::Pref(n) => Some(*n),
                _ => None,
            })
            .unwrap_or(50)
    });
    for (idx, email) in emails.iter().take(3).enumerate() {
        let tag = match idx {
            0 => "Email1Address",
            1 => "Email2Address",
            _ => "Email3Address",
        };
        eas_field(&mut xml, tag, &email.email);
    }

    // Phones: typed mapping to the MS-ASCNTC phone fields. Each tag may be
    // written at most once; the first phone wins per slot.
    let mut used: HashSet<&'static str> = HashSet::new();
    // 1st pass: explicitly typed phones.
    for tel in vcard.typed_phones() {
        if tel.has_type("cell") {
            eas_phone(&mut xml, &mut used, "MobilePhoneNumber", &tel.number);
        } else if tel.has_type("fax") {
            if tel.has_type("home") {
                eas_phone(&mut xml, &mut used, "HomeFaxNumber", &tel.number);
            } else {
                eas_phone(&mut xml, &mut used, "BusinessFaxNumber", &tel.number);
            }
        } else if tel.has_type("pager") {
            eas_phone(&mut xml, &mut used, "PagerNumber", &tel.number);
        } else if tel.has_type("home") {
            if used.contains("HomePhoneNumber") {
                eas_phone(&mut xml, &mut used, "Home2PhoneNumber", &tel.number);
            } else {
                eas_phone(&mut xml, &mut used, "HomePhoneNumber", &tel.number);
            }
        } else if tel.has_type("work") {
            if used.contains("BusinessPhoneNumber") {
                eas_phone(&mut xml, &mut used, "Business2PhoneNumber", &tel.number);
            } else {
                eas_phone(&mut xml, &mut used, "BusinessPhoneNumber", &tel.number);
            }
        }
    }
    // 2nd pass: untyped phones fill the first free voice slot.
    for tel in vcard.typed_phones() {
        if ["cell", "fax", "pager", "home", "work"]
            .iter()
            .any(|t| tel.has_type(t))
        {
            continue;
        }
        for slot in [
            "BusinessPhoneNumber",
            "HomePhoneNumber",
            "Business2PhoneNumber",
            "Home2PhoneNumber",
        ] {
            if !used.contains(slot) {
                eas_phone(&mut xml, &mut used, slot, &tel.number);
                break;
            }
        }
    }

    // Addresses: home / business / other groups.
    let mut wrote: HashSet<&str> = HashSet::new();
    for adr in vcard.addresses() {
        let ctx = adr.context();
        if wrote.contains(ctx) {
            // EAS carries only one address per context; extras stay in the
            // backend vCard (preserved in storage) but are not rendered.
            continue;
        }
        wrote.insert(ctx);
        let (p_street, p_city, p_state, p_zip, p_country) = match ctx {
            "home" => (
                "HomeAddressStreet",
                "HomeAddressCity",
                "HomeAddressState",
                "HomeAddressPostalCode",
                "HomeAddressCountry",
            ),
            "work" => (
                "BusinessAddressStreet",
                "BusinessAddressCity",
                "BusinessAddressState",
                "BusinessAddressPostalCode",
                "BusinessAddressCountry",
            ),
            _ => (
                "OtherAddressStreet",
                "OtherAddressCity",
                "OtherAddressState",
                "OtherAddressPostalCode",
                "OtherAddressCountry",
            ),
        };
        let street = if adr.extension.is_empty() {
            adr.street.clone()
        } else if adr.street.is_empty() {
            adr.extension.clone()
        } else {
            format!("{} {}", adr.extension, adr.street)
        };
        eas_field(&mut xml, p_street, &street);
        eas_field(&mut xml, p_city, &adr.locality);
        eas_field(&mut xml, p_state, &adr.region);
        eas_field(&mut xml, p_zip, &adr.postal_code);
        eas_field(&mut xml, p_country, &adr.country);
    }

    // Dates: EAS expects "YYYY-MM-DDT00:00:00.000Z".
    if let Some(b) = vcard.bday() {
        eas_field(&mut xml, "Birthday", &vcard_date_to_eas(b));
    }
    if let Some(a) = vcard.anniversary() {
        eas_field(&mut xml, "Anniversary", &vcard_date_to_eas(a));
    }

    // Free-form note -> AirSyncBase text body (EAS 16.1).
    if let Some(note) = vcard.note()
        && !note.is_empty()
    {
        let escaped = xml_escape_str(note);
        xml.push_str("<AirSyncBase:Body><AirSyncBase:Type>1</AirSyncBase:Type>");
        let _ = write!(xml, "<AirSyncBase:Data>{escaped}</AirSyncBase:Data>");
        let _ = write!(
            xml,
            "<AirSyncBase:EstimatedDataSize>{}</AirSyncBase:EstimatedDataSize>",
            note.len(),
        );
        xml.push_str("<AirSyncBase:Truncated>0</AirSyncBase:Truncated></AirSyncBase:Body>");
    }

    // Picture (base64 image payload). [MS-ASCNTC] §2.2.2.58 caps the value at
    // 48 KB, so an oversized photo is omitted rather than sent.
    if let Some(p) = vcard.photo().and_then(extract_photo_base64)
        && p.len() <= EAS_CONTACT_PICTURE_MAX_BASE64
    {
        let _ = write!(xml, "<Contacts:Picture>{}</Contacts:Picture>", p);
    }

    // Misc simple fields.
    eas_field(&mut xml, "WebPage", vcard.url().unwrap_or_default());
    eas_field(&mut xml, "Spouse", vcard.spouse().unwrap_or_default());
    if let Some(nick) = vcard.nicknames().first() {
        let _ = write!(
            xml,
            "<Contacts2:NickName>{}</Contacts2:NickName>",
            xml_escape_str(nick)
        );
    }
    let children = vcard.children();
    if !children.is_empty() {
        xml.push_str("<Contacts:Children>");
        for child in children {
            if !child.is_empty() {
                let _ = write!(
                    xml,
                    "<Contacts:Child>{}</Contacts:Child>",
                    xml_escape_str(child)
                );
            }
        }
        xml.push_str("</Contacts:Children>");
    }

    xml
}

fn xml_escape_str(s: &str) -> String {
    xml_escape(s)
}

/// Append a non-empty `Contacts:` field.
fn eas_field(xml: &mut String, tag: &str, val: &str) {
    if !val.is_empty() {
        let _ = write!(
            xml,
            "<Contacts:{tag}>{}</Contacts:{tag}>",
            xml_escape_str(val)
        );
    }
}

/// Append a phone field, writing each tag at most once.
fn eas_phone(xml: &mut String, used: &mut HashSet<&'static str>, tag: &'static str, num: &str) {
    if num.is_empty() || used.contains(tag) {
        return;
    }
    used.insert(tag);
    eas_field(xml, tag, num);
}

/// Render a complete <Add> element for EAS Sync.
pub fn render_eas_add(server_id: &str, carddav_contact: &CarddavContact) -> String {
    format!(
        r#"<Add><ServerId>{}</ServerId><ApplicationData>{}</ApplicationData></Add>"#,
        xml_escape(server_id),
        render_eas_contact(server_id, carddav_contact)
    )
}

/// Render a complete <Change> element for EAS Sync.
pub fn render_eas_change(server_id: &str, carddav_contact: &CarddavContact) -> String {
    format!(
        r#"<Change><ServerId>{}</ServerId><ApplicationData>{}</ApplicationData></Change>"#,
        xml_escape(server_id),
        render_eas_contact(server_id, carddav_contact)
    )
}

// --------------------------------------------------------------------------
// EAS <-> vCard date helpers
// --------------------------------------------------------------------------

/// "19700131" / "1970-01-31" -> "1970-01-31T00:00:00.000Z".
pub fn vcard_date_to_eas(v: &str) -> String {
    let digits: String = v.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.len() == 8 {
        format!(
            "{}-{}-{}T00:00:00.000Z",
            &digits[0..4],
            &digits[4..6],
            &digits[6..8]
        )
    } else {
        v.to_string()
    }
}

/// EAS datetime "1970-01-31T00:00:00.000Z" -> vCard "19700131".
fn eas_date_to_vcard(v: &str) -> String {
    let digits: String = v.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.len() >= 8 {
        digits[..8].to_string()
    } else {
        v.to_string()
    }
}

/// [MS-ASCNTC] §2.2.2.58: the `Picture` element's base64 value MUST be limited
/// to 48 KB; a larger value must be answered with status 6 (request) and is
/// not sent at all (response).
const EAS_CONTACT_PICTURE_MAX_BASE64: usize = 48 * 1024;

/// Whether a vCard's photo, as it would travel in the EAS `Picture` element,
/// exceeds the [MS-ASCNTC] §2.2.2.58 ceiling.
pub(crate) fn picture_exceeds_eas_limit(vcard_text: &str) -> bool {
    vcard::parse_vcard_from_data(vcard_text)
        .ok()
        .and_then(|v| v.photo().and_then(extract_photo_base64).map(str::len))
        .is_some_and(|len| len > EAS_CONTACT_PICTURE_MAX_BASE64)
}

/// Extract the base64 image payload from a photo value (data URI or raw b64).
fn extract_photo_base64(p: &str) -> Option<&str> {
    if p.is_empty() || p.starts_with("http://") || p.starts_with("https://") {
        return None;
    }
    if let Some(rest) = p.strip_prefix("data:") {
        let (_, b64) = rest.split_once(',')?;
        return if b64.is_empty() { None } else { Some(b64) };
    }
    Some(p)
}

/// The media type of an EAS `Picture` payload.
///
/// `Picture` carries no content type — it is a bare base64 stream
/// ([MS-ASCNTC] §2.2.2.58) — so sniff the image's magic bytes rather than
/// asserting JPEG for a PNG/GIF photo. Only the payload's first 18 bytes are
/// decoded: this runs before the 48 KB ceiling is enforced, so the full value
/// may be arbitrarily large.
fn picture_media_type(base64_payload: &str) -> &'static str {
    use base64::Engine;
    const HEAD_BYTES: usize = 18;
    // Only the leading 24 non-whitespace characters are needed (24 base64
    // characters decode to exactly 18 bytes), so the whole payload is never
    // copied: it may be far larger than the 48 KB ceiling checked later.
    let cleaned: String = base64_payload
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .take(24)
        .collect();
    let mut head = [0u8; HEAD_BYTES];
    // A short payload is decoded whole so its padding stays at the end of the
    // input; `decode_slice` fills at most HEAD_BYTES.
    let n = base64::engine::general_purpose::STANDARD
        .decode_slice(cleaned.as_bytes(), &mut head)
        .unwrap_or_else(|_| {
            base64::engine::general_purpose::STANDARD
                .decode(cleaned.as_bytes())
                .map(|all| {
                    let n = all.len().min(HEAD_BYTES);
                    head[..n].copy_from_slice(&all[..n]);
                    n
                })
                .unwrap_or(0)
        });
    detect_image_mime(&head[..n]).unwrap_or("image/jpeg")
}

// --------------------------------------------------------------------------
// EAS mutation parsing (MS-ASCNTC ApplicationData -> vCard)
// --------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub enum ContactsOpKind {
    Add,
    Change,
    Delete,
}

#[derive(Debug, Clone)]
pub enum ContactsMutation {
    Add {
        client_id: Option<String>,
        server_id: String,
        vcard: String,
    },
    Change {
        server_id: String,
        vcard: String,
        /// Field classes present in the client Change; only these are
        /// replaced server-side so untouched data is never wiped out.
        present: HashSet<String>,
    },
    Delete {
        server_id: String,
    },
}

/// Map an EAS local tag name to the merged field class (None = ignore).
fn field_class(local: &str) -> Option<&'static str> {
    Some(match local {
        "FirstName" | "MiddleName" | "LastName" | "Suffix" | "Title" => K_NAME,
        "Email1Address" | "Email2Address" | "Email3Address" => K_EMAILS,
        "BusinessPhoneNumber"
        | "Business2PhoneNumber"
        | "HomePhoneNumber"
        | "Home2PhoneNumber"
        | "MobilePhoneNumber"
        | "BusinessFaxNumber"
        | "HomeFaxNumber"
        | "PagerNumber"
        | "CarPhoneNumber"
        | "RadioPhoneNumber"
        | "AssistantPhoneNumber"
        | "CompanyMainPhone" => K_PHONES,
        "HomeAddressStreet"
        | "HomeAddressCity"
        | "HomeAddressState"
        | "HomeAddressPostalCode"
        | "HomeAddressCountry"
        | "HomeCity"
        | "HomeCountry" => K_ADDR_HOME,
        "BusinessAddressStreet"
        | "BusinessAddressCity"
        | "BusinessAddressState"
        | "BusinessAddressPostalCode"
        | "BusinessAddressCountry" => K_ADDR_WORK,
        "OtherAddressStreet"
        | "OtherAddressCity"
        | "OtherAddressState"
        | "OtherAddressPostalCode"
        | "OtherAddressCountry" => K_ADDR_OTHER,
        "CompanyName" => K_ORG,
        "Department" => K_DEPARTMENT,
        "JobTitle" => K_TITLE,
        "Birthday" => K_BDAY,
        "Anniversary" => K_ANNIVERSARY,
        "NickName" => K_NICKNAME,
        "WebPage" => K_URL,
        "Picture" => K_PHOTO,
        "Notes" => K_NOTE,
        "FileAs" => K_FILEAS,
        "Spouse" => K_SPOUSE,
        "Children" | "Child" => K_CHILDREN,
        _ => return None,
    })
}

/// Collected raw EAS fields from one ApplicationData element.
#[derive(Default)]
struct EasContactFields {
    fields: Vec<(String, String)>, // (local name, text)
    note: String,
    has_note: bool,
}

impl EasContactFields {
    fn get(&self, local: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|(name, _)| name == local)
            .map(|(_, v)| v.as_str())
            .filter(|s| !s.is_empty())
    }

    fn get_all(&self, local: &str) -> Vec<&str> {
        self.fields
            .iter()
            .filter(|(name, _)| name == local)
            .map(|(_, v)| v.as_str())
            .filter(|s| !s.is_empty())
            .collect()
    }

    fn present(&self) -> HashSet<String> {
        let mut set: HashSet<String> = self
            .fields
            .iter()
            .filter_map(|(name, _)| field_class(name).map(|c| c.to_string()))
            .collect();
        if self.has_note {
            set.insert(K_NOTE.to_string());
        }
        set
    }
}

/// Build a vCard from parsed EAS fields.
fn vcard_from_eas(f: &EasContactFields, uid: &str) -> Vcard {
    let mut v = Vcard::default();
    v.properties.push(Property::Uid(vcard::Uid {
        value: uid.to_string(),
    }));

    // Name / full name
    let first = f.get("FirstName").unwrap_or("");
    let middle = f.get("MiddleName").unwrap_or("");
    let last = f.get("LastName").unwrap_or("");
    let suffix = f.get("Suffix").unwrap_or("");
    let courtesy = f.get("Title").unwrap_or("");
    if !first.is_empty()
        || !middle.is_empty()
        || !last.is_empty()
        || !suffix.is_empty()
        || !courtesy.is_empty()
    {
        v.properties.push(Property::N(Name {
            family: last.to_string(),
            given: first.to_string(),
            additional: middle.to_string(),
            prefix: courtesy.to_string(),
            suffix: suffix.to_string(),
        }));
        // Compose FN from the structured name so clients that only display FN
        // still show the full name.
        let fn_composed = [courtesy, first, middle, last, suffix]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        v.properties
            .push(Property::Fn(vcard::Fn { value: fn_composed }));
    }
    if let Some(fa) = f.get("FileAs") {
        v.properties.push(Property::FileAs(fa.to_string()));
    }

    // Company (+ department)
    let company = f.get("CompanyName").unwrap_or("");
    let department = f.get("Department").unwrap_or("");
    if !company.is_empty() || !department.is_empty() {
        let mut comps = vec![company.to_string()];
        if !department.is_empty() {
            comps.push(department.to_string());
        } else {
            comps.push(String::new());
        }
        v.properties
            .push(Property::Org(vcard::Org { value: comps }));
    }
    if let Some(job) = f.get("JobTitle") {
        v.properties.push(Property::Title(vcard::Title {
            value: job.to_string(),
        }));
    }

    // Emails
    for local in ["Email1Address", "Email2Address", "Email3Address"] {
        if let Some(addr) = f.get(local) {
            v.properties.push(Property::Email(Email {
                email: addr.to_string(),
                params: Vec::new(),
            }));
        }
    }

    // Phones
    let mut push_tel = |local: &str, types: &[&str]| {
        if let Some(num) = f.get(local) {
            let params = types
                .iter()
                .map(|t| Parameter::Type(t.to_string()))
                .collect();
            v.properties.push(Property::Tel(Tel {
                number: num.to_string(),
                params,
            }));
        }
    };
    push_tel("BusinessPhoneNumber", &["work", "voice"]);
    push_tel("Business2PhoneNumber", &["work", "voice"]);
    push_tel("HomePhoneNumber", &["home", "voice"]);
    push_tel("Home2PhoneNumber", &["home", "voice"]);
    push_tel("MobilePhoneNumber", &["cell", "voice"]);
    push_tel("BusinessFaxNumber", &["work", "fax"]);
    push_tel("HomeFaxNumber", &["home", "fax"]);
    push_tel("PagerNumber", &["pager"]);
    push_tel("CarPhoneNumber", &["car"]);
    push_tel("RadioPhoneNumber", &["radio"]);

    // Addresses: group per EAS address block. Legacy EAS 2.5 names
    // ("HomeCity", "HomeCountry") are accepted as fallbacks.
    let mut push_addr = |prefix: &str, legacy: &str, context: &str| {
        let get2 = |new: &str, old: &str| {
            if new != old
                && let Some(v) = f.get(new)
            {
                return Some(v);
            }
            f.get(old)
        };
        let street = get2(
            &format!("{prefix}AddressStreet"),
            &format!("{legacy}Street"),
        )
        .unwrap_or("");
        let city = get2(&format!("{prefix}AddressCity"), &format!("{legacy}City")).unwrap_or("");
        let state = get2(&format!("{prefix}AddressState"), &format!("{legacy}State")).unwrap_or("");
        let zip = get2(
            &format!("{prefix}AddressPostalCode"),
            &format!("{legacy}PostalCode"),
        )
        .unwrap_or("");
        let country = get2(
            &format!("{prefix}AddressCountry"),
            &format!("{legacy}Country"),
        )
        .unwrap_or("");
        if street.is_empty()
            && city.is_empty()
            && state.is_empty()
            && zip.is_empty()
            && country.is_empty()
        {
            return;
        }
        let mut params = Vec::new();
        if context != "other" {
            params.push(Parameter::Type(context.to_string()));
        }
        v.properties.push(Property::Adr(Adr {
            po_box: String::new(),
            extension: String::new(),
            street: street.to_string(),
            locality: city.to_string(),
            region: state.to_string(),
            postal_code: zip.to_string(),
            country: country.to_string(),
            params,
        }));
    };
    push_addr("Home", "Home", "home");
    push_addr("Business", "Business", "work");
    push_addr("Other", "Other", "other");

    // Dates
    if let Some(b) = f.get("Birthday") {
        v.properties.push(Property::Bday(eas_date_to_vcard(b)));
    }
    if let Some(a) = f.get("Anniversary") {
        v.properties
            .push(Property::Anniversary(eas_date_to_vcard(a)));
    }

    // Note / picture / url / misc
    if !f.note.is_empty() {
        v.properties.push(Property::Note(f.note.clone()));
    }
    if let Some(pic) = f.get("Picture") {
        v.properties.push(Property::Photo(format!(
            "data:{};base64,{pic}",
            picture_media_type(pic)
        )));
    }
    if let Some(url) = f.get("WebPage") {
        v.properties.push(Property::Url(url.to_string()));
    }
    if let Some(nick) = f.get("NickName") {
        v.properties.push(Property::Nickname(nick.to_string()));
    }
    if let Some(spouse) = f.get("Spouse") {
        v.properties.push(Property::Spouse(spouse.to_string()));
    }
    for child in f.get_all("Child") {
        v.properties.push(Property::Child(child.to_string()));
    }

    v
}

/// Parse the fields inside one `<ApplicationData>` element.
fn parse_eas_application_data(xml: &str) -> EasContactFields {
    use quick_xml::Reader;
    use quick_xml::events::Event;

    let mut out = EasContactFields::default();
    let mut stack: Vec<String> = Vec::new();
    let mut reader = Reader::from_str(xml);
    let mut buf = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = e.name().as_ref().to_string();
                stack.push(name);
            }
            Ok(Event::End(_)) => {
                stack.pop();
            }
            Ok(Event::Text(e)) => {
                let text = e.as_ref().to_string();
                record_eas_text(&mut out, &stack, text);
            }
            Ok(Event::GeneralRef(e)) => {
                let text = resolve_xml_reference(e.as_ref()).to_string();
                record_eas_text(&mut out, &stack, text);
            }
            Ok(Event::Eof) => break,
            _ => {}
        }
        buf.clear();
    }
    out
}

fn local_name(tag: &str) -> &str {
    match tag.rsplit_once(':') {
        Some((_, local)) => local,
        None => tag,
    }
}

fn record_eas_text(out: &mut EasContactFields, stack: &[String], text: String) {
    let Some(leaf) = stack.last() else { return };
    let leaf = local_name(leaf);
    // AirSyncBase <Body><Data>...</Data></Body> carries the note text.
    if leaf == "Data" {
        let in_body = stack
            .iter()
            .rev()
            .nth(1)
            .map(|p| local_name(p) == "Body")
            .unwrap_or(false);
        if in_body {
            out.has_note = true;
            if !out.note.is_empty() {
                out.note.push('\n');
            }
            out.note.push_str(&text);
        }
    } else if leaf == "Children" {
        // Structural parent — no text.
    } else if leaf != "ApplicationData"
        && leaf != "Add"
        && leaf != "Change"
        && leaf != "Delete"
        && leaf != "ServerId"
        && leaf != "ClientId"
        && leaf != "Body"
        && leaf != "Type"
        && leaf != "EstimatedDataSize"
        && leaf != "Truncated"
    {
        out.fields.push((leaf.to_string(), text));
    }
}

/// Merge client-Change fields into the server copy without dropping data.
///
/// `present` names the field classes that appeared in the Change payload;
/// only those classes are replaced — every other property of the old vCard
/// is carried over untouched.
pub fn merge_vcards(old: &Vcard, new_fields: &Vcard, present: &HashSet<String>) -> Vcard {
    let class_of = |p: &Property| -> Option<&'static str> {
        match p {
            Property::Fn(_) | Property::N(_) => Some(K_NAME),
            Property::Email(_) => Some(K_EMAILS),
            Property::Tel(_) => Some(K_PHONES),
            Property::Adr(a) => Some(match a.context() {
                "home" => K_ADDR_HOME,
                "work" => K_ADDR_WORK,
                _ => K_ADDR_OTHER,
            }),
            Property::Org(_) => Some(K_ORG),
            Property::Title(_) => Some(K_TITLE),
            Property::Note(_) => Some(K_NOTE),
            Property::Bday(_) => Some(K_BDAY),
            Property::Anniversary(_) => Some(K_ANNIVERSARY),
            Property::Nickname(_) => Some(K_NICKNAME),
            Property::Url(_) => Some(K_URL),
            Property::Photo(_) => Some(K_PHOTO),
            Property::FileAs(_) => Some(K_FILEAS),
            Property::Department(_) => Some(K_DEPARTMENT),
            Property::Spouse(_) => Some(K_SPOUSE),
            Property::Child(_) => Some(K_CHILDREN),
            Property::Uid(_) | Property::Raw(_) => None,
        }
    };

    let mut merged = Vcard::default();
    for p in &old.properties {
        match class_of(p) {
            Some(class) if present.contains(class) => { /* replaced below */ }
            _ => merged.properties.push(p.clone()),
        }
    }
    for p in &new_fields.properties {
        match class_of(p) {
            Some(class) if present.contains(class) => merged.properties.push(p.clone()),
            _ => {
                // Not part of the changed set: keep only if old copy absent
                // (e.g. missing legacy classes).
            }
        }
    }
    merged
}

// --------------------------------------------------------------------------
// Mutation XML parsing
// --------------------------------------------------------------------------

/// Parse EAS Sync contact mutations from the `<Collection>` body.
///
/// Two payload shapes are accepted:
///  1. MS-ASCNTC `<ApplicationData>` elements (what real EAS clients send)
///     whose `Contacts:`/`Contacts2:`/`AirSyncBase:` fields are mapped into a
///     full vCard, with only present field classes tracked for Change merges.
///  2. Legacy `<vCard>` payloads used by older gateway protocol fixtures
///     (full-replace semantics for Change).
pub fn parse_contacts_mutations(xml: &str) -> anyhow::Result<Vec<ContactsMutation>> {
    use quick_xml::Reader;
    use quick_xml::events::Event;

    #[derive(Default)]
    struct Current {
        kind: Option<ContactsOpKind>,
        server_id: String,
        client_id: Option<String>,
        appdata: String,
        vcard: String,
        in_vcard: bool,
    }

    let mut reader = Reader::from_str(xml);
    let mut buf = Vec::new();
    let mut stack: Vec<String> = Vec::new();
    let mut cur = Current::default();
    let mut mutations = Vec::new();
    let mut appdata_xml = String::new();
    let mut in_appdata = false;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = e.name().as_ref().to_string();
                let local = local_name(&name).to_string();
                match local.as_str() {
                    "Add" | "Change" | "Delete" if cur.kind.is_none() => {
                        cur = Current::default();
                        cur.kind = Some(match local.as_str() {
                            "Add" => ContactsOpKind::Add,
                            "Change" => ContactsOpKind::Change,
                            _ => ContactsOpKind::Delete,
                        });
                    }
                    "vCard" => cur.in_vcard = true,
                    "ApplicationData" if cur.kind.is_some() => {
                        in_appdata = true;
                        appdata_xml.clear();
                    }
                    _ => {}
                }
                stack.push(name);
            }
            Ok(Event::End(e)) => {
                let name = e.name().as_ref().to_string();
                let local = local_name(&name);
                let is_top = stack.last().map(|s| s.as_str()) == Some(name.as_str());
                stack.pop();
                match local {
                    "ApplicationData" if in_appdata => {
                        // Ensure the closing tag itself is excluded by trimming
                        // trailing "</ApplicationData>" ... it was never added.
                        cur.appdata = appdata_xml.clone();
                        in_appdata = false;
                    }
                    "vCard" => cur.in_vcard = false,
                    "Add" | "Change" | "Delete" if is_top || cur.kind.is_some() => {
                        finish_current(&mut cur, &mut mutations)?;
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(e)) => {
                let text = e.as_ref().to_string();
                let leaf = stack.last().map(|s| local_name(s)).unwrap_or("");
                if cur.in_vcard {
                    cur.vcard.push_str(&text);
                } else if in_appdata {
                    track_appdata_text(&mut appdata_xml, &stack, &text);
                } else if leaf == "ServerId" {
                    cur.server_id.push_str(&text);
                } else if leaf == "ClientId" {
                    cur.client_id
                        .get_or_insert_with(String::new)
                        .push_str(&text);
                }
            }
            Ok(Event::GeneralRef(e)) => {
                let text = resolve_xml_reference(e.as_ref()).to_string();
                if cur.in_vcard {
                    cur.vcard.push_str(&text);
                } else if in_appdata {
                    track_appdata_text(&mut appdata_xml, &stack, &text);
                } else {
                    let leaf = stack.last().map(|s| local_name(s)).unwrap_or("");
                    if leaf == "ServerId" {
                        cur.server_id.push_str(&text);
                    } else if leaf == "ClientId" {
                        cur.client_id
                            .get_or_insert_with(String::new)
                            .push_str(&text);
                    }
                }
            }
            Ok(Event::Eof) => break,
            _ => {}
        }
        buf.clear();
    }

    fn finish_current(
        cur: &mut Current,
        mutations: &mut Vec<ContactsMutation>,
    ) -> anyhow::Result<()> {
        let kind = cur.kind.take();
        let server_id = std::mem::take(&mut cur.server_id);
        let client_id = cur.client_id.take();
        let appdata = std::mem::take(&mut cur.appdata);
        let legacy_vcard = std::mem::take(&mut cur.vcard);
        cur.in_vcard = false;
        let Some(kind) = kind else { return Ok(()) };
        match kind {
            ContactsOpKind::Delete => {
                if !server_id.is_empty() {
                    mutations.push(ContactsMutation::Delete { server_id });
                }
            }
            ContactsOpKind::Add => {
                if !appdata.is_empty() {
                    let fields = parse_eas_application_data(&appdata);
                    let uid = Uuid::new_v4().simple().to_string();
                    let v = vcard_from_eas(&fields, &format!("contact-{uid}"));
                    mutations.push(ContactsMutation::Add {
                        client_id,
                        server_id,
                        vcard: v.to_string(),
                    });
                } else if !legacy_vcard.is_empty() {
                    mutations.push(ContactsMutation::Add {
                        client_id,
                        server_id,
                        vcard: legacy_vcard,
                    });
                }
            }
            ContactsOpKind::Change => {
                if server_id.is_empty() {
                    return Ok(());
                }
                if !appdata.is_empty() {
                    let fields = parse_eas_application_data(&appdata);
                    let present = fields.present();
                    let v = vcard_from_eas(&fields, "");
                    mutations.push(ContactsMutation::Change {
                        server_id,
                        vcard: v.to_string(),
                        present,
                    });
                } else if !legacy_vcard.is_empty() {
                    // Legacy full-replace semantics.
                    let all: HashSet<String> = [
                        K_NAME,
                        K_EMAILS,
                        K_PHONES,
                        K_ADDR_HOME,
                        K_ADDR_WORK,
                        K_ADDR_OTHER,
                        K_ORG,
                        K_TITLE,
                        K_NOTE,
                        K_BDAY,
                        K_ANNIVERSARY,
                        K_NICKNAME,
                        K_URL,
                        K_PHOTO,
                        K_FILEAS,
                        K_DEPARTMENT,
                        K_SPOUSE,
                        K_CHILDREN,
                    ]
                    .iter()
                    .map(|s| s.to_string())
                    .collect();
                    mutations.push(ContactsMutation::Change {
                        server_id,
                        vcard: legacy_vcard,
                        present: all,
                    });
                }
            }
        }
        Ok(())
    }

    Ok(mutations)
}

/// Re-emit ApplicationData text preserving the full element path so the
/// inner XML can be re-parsed with nesting intact (e.g. AirSyncBase
/// `<Body><Data>…</Data></Body>` notes).
fn track_appdata_text(out: &mut String, stack: &[String], text: &str) {
    // Build the path of local names below (and excluding) ApplicationData.
    let path: Vec<&str> = stack
        .iter()
        .skip_while(|t| local_name(t) != "ApplicationData")
        .skip(1)
        .map(|t| local_name(t))
        .collect();
    let Some((&leaf, parents)) = path.split_last() else {
        return;
    };
    for p in parents {
        let _ = write!(out, "<{}>", p);
    }
    let _ = write!(
        out,
        "<{}>{}</{}>",
        leaf,
        crate::util::escape_xml_text(text),
        leaf
    );
    for p in parents.iter().rev() {
        let _ = write!(out, "</{}>", p);
    }
}

// --------------------------------------------------------------------------
// Contact identity (single source of truth)
// --------------------------------------------------------------------------

/// Deterministic EWS `ServerId` for a contact, derived from its backend href.
///
/// EVERY contact-id producer must use this (creation, re-listing, sync deltas):
/// `upsert_contact` drops a stale mapping for the same href when the ServerId
/// changes, so a create-time random id would be invalidated the first time the
/// contact is re-listed and the client's id would stop resolving.
pub fn contact_server_id(href: &str) -> String {
    format!("contact-{}", contact_hash(href))
}

/// Short stable hash (first 16 bytes, lowercase hex) used for contact identity
/// and content-derived ChangeKeys.
pub fn contact_hash(s: &str) -> String {
    use sha2::Digest as _;
    let digest = sha2::Sha256::digest(s.as_bytes());
    hex::encode(&digest[..16])
}

/// Content-derived contact ChangeKey: `{server_id}-{etag}` when the backend
/// exposes an ETag, else `{server_id}-{hash(vcard)}`. This is the ONE form the
/// gateway emits from FindItem, GetItem, CreateItem and SyncFolderItems, so an
/// unchanged contact always presents the same ChangeKey to the client.
pub fn contact_change_key(server_id: &str, etag: Option<&str>, vcard: &str) -> String {
    match etag {
        Some(e) if !e.is_empty() => format!("{}-{}", server_id, e),
        _ => format!("{}-{}", server_id, contact_hash(vcard)),
    }
}

/// The ETag value the contact read path (`list_contacts_jmap`) reports for a
/// JMAP card: the server's native `@etag` when present, else a content hash of
/// the card document. Create/update paths read the card back and persist this
/// same value so a later list yields an identical ChangeKey.
pub fn jmap_contact_etag(card: &serde_json::Value, native: Option<&str>) -> Option<String> {
    native.map(str::to_string).or_else(|| {
        use sha2::Digest as _;
        let hash = sha2::Sha256::digest(serde_json::to_vec(card).unwrap_or_default());
        Some(hex::encode(&hash[..16]))
    })
}

/// The native `@etag` carried by a JMAP card object, quotes trimmed, matching
/// how `JmapClient::list_contact_cards` extracts it.
fn native_card_etag(card: &serde_json::Value) -> Option<String> {
    card.get("@etag")
        .and_then(|v| v.as_str())
        .map(|s| s.trim_matches('"').to_string())
}

/// Which backend a contact read/write path must use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContactsBackend {
    /// JMAP Contacts (RFC 9610) is configured, preferred, and advertised.
    Jmap,
    /// No usable JMAP Contacts; use CardDAV.
    Carddav,
    /// JMAP Contacts is configured and preferred but the capability probe hit a
    /// backend error. Falling back to CardDAV here would change the
    /// client-visible contact identity, so callers must return a retryable
    /// error instead.
    BackendUnavailable,
}

/// Decide the contact backend, distinguishing a genuine capability miss (safe
/// to fall back to CardDAV) from a backend outage (must be retried).
pub async fn jmap_contacts_backend(
    state: &crate::models::AppState,
    username: &str,
    password: &str,
) -> ContactsBackend {
    if !state.cfg.prefer_jmap_contacts {
        return ContactsBackend::Carddav;
    }
    let Some(jmap) = state.jmap_client.as_ref() else {
        return ContactsBackend::Carddav;
    };
    let secret = secrecy::SecretString::from(password.to_string());
    match jmap.contacts_capability(username, &secret).await {
        Ok(true) => ContactsBackend::Jmap,
        Ok(false) => ContactsBackend::Carddav,
        Err(e) => {
            tracing::warn!(
                error = %e,
                "JMAP contacts capability probe failed; not falling back to CardDAV"
            );
            ContactsBackend::BackendUnavailable
        }
    }
}

// --------------------------------------------------------------------------
// Backend-agnostic sync diff
// --------------------------------------------------------------------------

/// Windowed contacts Sync delivery (MS-ASCMD §2.2.3.199 / §2.2.3.116):
/// the `<Add>/<Change>/<Delete>` fragment plus whether the response window
/// clipped with undelivered changes (`<MoreAvailable/>`).
#[derive(Debug)]
pub struct ContactsSyncResult {
    pub commands_xml: String,
    pub more_available: bool,
}

/// The `<MoreAvailable/>` tag a clipped Contacts Sync page must carry
/// ([MS-ASCMD] §2.2.3.116). It is NOT part of the fixed envelope: a page that
/// delivers every pending change does not emit it, so only a page that will
/// clip has to pay for it (see `diff_contacts`).
pub(crate) const CONTACTS_MORE_AVAILABLE_TAG: &str = "<MoreAvailable/>";

/// A Contacts Sync page cannot hold even its FIRST pending command.
///
/// Typed so the EAS handler can tell this apart from a backend failure: the
/// client's own mutations have already been applied and their receipts
/// rendered, so answering a bare Status 6 would discard the only proof the
/// client gets that its writes succeeded. Nothing has been committed for the
/// page (the error is raised before the first command), so acknowledging the
/// mutations and asking for another Sync is safe.
#[derive(Debug)]
pub struct ContactsPageBudgetExceeded {
    /// Bytes the first command needs (including the optional tag when more
    /// changes remain).
    pub needed: usize,
    /// Bytes the page may use (`max_response_bytes` minus the fixed envelope).
    pub budget: usize,
}

impl std::fmt::Display for ContactsPageBudgetExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "one contact needs {} bytes but the Contacts Sync response budget is {}",
            self.needed, self.budget
        )
    }
}

impl std::error::Error for ContactsPageBudgetExceeded {}

/// The receipts for the client's own Sync mutations cannot fit the response
/// ceiling, so the batch must be REFUSED before any write commits.
///
/// A receipt is the ONLY proof the client gets that a write succeeded (an
/// `Add`'s receipt carries the minted ServerId the client needs to change or
/// delete the contact later). A write whose receipt the router's response
/// ceiling then refuses has committed with no deliverable acknowledgement, and
/// a retry would rebuild the same over-ceiling receipts — an endless loop. The
/// handler therefore checks this bound BEFORE applying any mutation and answers
/// a retryable Status 6 with nothing written.
#[derive(Debug)]
pub struct ContactsReceiptBudgetExceeded {
    /// Bytes the batch's receipts need.
    pub needed: usize,
    /// Bytes the reply may spend on them (`max_response_bytes` minus the fixed
    /// envelope and the optional `<MoreAvailable/>`).
    pub budget: usize,
}

impl std::fmt::Display for ContactsReceiptBudgetExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the mutation receipts need {} bytes but the Contacts Sync response budget for them is {}",
            self.needed, self.budget
        )
    }
}

impl std::error::Error for ContactsReceiptBudgetExceeded {}

/// Exact upper bound on the bytes the receipts for `mutations` add to a Sync
/// reply (the `<Responses>…</Responses>` fragment).
///
/// An `Add` that SUCCEEDS mints a `contact-<32 hex>` ServerId (40 bytes, all
/// XML-safe), but an `Add` that FAILS echoes the ServerId the client SUPPLIED
/// (a `Responses/Add` receipt carries `ServerId`, [MS-ASCMD] §2.2.3.7.2, and
/// [`mutation_failure`] repeats the request's id), which the parser accepts
/// without a length check and which only the request body ceiling bounds. The
/// bound therefore takes, per mutation, the larger of the two rendered ids: the
/// renderer escapes each id independently, so summing the per-item maximum is an
/// exact upper bound for ANY mix of successes and failures. `Change`/`Delete`
/// echo the client's ServerId in both outcomes, and every status is one byte, so
/// those are already exact. Built with the real renderer so it cannot drift.
pub fn contacts_mutation_receipt_bound(mutations: &[ContactsMutation]) -> usize {
    if mutations.is_empty() {
        return 0;
    }
    let placeholder = format!("contact-{}", "0".repeat(32));
    let results: Vec<ContactsMutationResult> = mutations
        .iter()
        .map(|m| {
            let (success_id, failure_id, op_kind) = match m {
                ContactsMutation::Add { server_id, .. } => {
                    (placeholder.clone(), server_id.clone(), ContactsOpKind::Add)
                }
                ContactsMutation::Change { server_id, .. } => {
                    (server_id.clone(), server_id.clone(), ContactsOpKind::Change)
                }
                ContactsMutation::Delete { server_id } => {
                    (server_id.clone(), server_id.clone(), ContactsOpKind::Delete)
                }
            };
            let server_id = if xml_escape(&failure_id).len() > xml_escape(&success_id).len() {
                failure_id
            } else {
                success_id
            };
            ContactsMutationResult {
                server_id,
                status: "1",
                op_kind,
            }
        })
        .collect();
    render_contacts_mutation_responses(&results).len()
}

/// Bytes a Contacts Sync `<Commands>` fragment may occupy once everything
/// else in the reply is accounted for.
///
/// `reserved_bytes` MUST be the EXACT fixed size of the rest of the response —
/// the `Sync` wrapper, this collection's `<Collection>` skeleton (Class,
/// SyncKey, CollectionId, Status and the `<Commands>` wrapper), the mutation
/// `<Responses>` echoed into the same reply, and every collection already
/// rendered before this one (see `eas::contacts_sync_reserved_bytes`). The
/// optional `<MoreAvailable/>` tag is charged by `diff_contacts` only while a
/// pending change remains, so a page that delivers everything is not refused
/// for those 16 bytes. The fragment is plain XML and its WBXML encoding is
/// never larger (each element costs a one-byte tag token instead of
/// `2*len(tag)+2` octets, plus a short string-length prefix), so bounding the
/// XML fragment this way keeps the final body inside the router's ceiling.
///
/// A blanket percentage headroom is WRONG in both directions: at a small
/// ceiling it under-reserves (the real envelope is ~500 bytes, so a page can
/// be committed and then refused with a 500, and the committed `contact_map`
/// rows suppress the redelivery on the client's retry), and at a large one it
/// over-reserves (a command that would fit the whole reply is refused with
/// Status 6 and can never drain).
fn contacts_sync_budget(max_response_bytes: usize, reserved_bytes: usize) -> usize {
    max_response_bytes.saturating_sub(reserved_bytes)
}

/// The delivery set computed from the authoritative snapshot and the rows the
/// gateway has already delivered.
struct ContactDiffPlan {
    adds: Vec<(String, CarddavContact)>,
    changes: Vec<(String, CarddavContact)>,
    deletes: Vec<String>,
}

/// The identity of a contact href for diffing: the absolute URL it resolves to
/// against the addressbook home, else the href itself.
///
/// RFC 4918 §9.1 lets one resource be spelled `a.vcf` or `/dav/card/u/a.vcf`,
/// and an `addressbook-query` REPORT and the PROPFIND fallback may answer
/// different spellings for the SAME card — so comparing raw strings would
/// delete the delivered row and re-add the contact under a new ServerId.
/// `None` (the JMAP backend, whose hrefs are opaque `jmap://` ids) compares raw.
fn contact_href_identity(href_base: Option<&str>, href: &str) -> String {
    match href_base {
        Some(base) => crate::carddav::href_identity(base, href),
        None => href.to_string(),
    }
}

/// Diff `current` (the backend snapshot) against `delivered` (the gateway's
/// `contact_map` rows, one per DELIVERED contact).
///
/// An href the map has never seen is an Add (its ServerId is derived from the
/// href, so a re-list yields the same id), a seen href with a different ETag is
/// a Change, and a mapped row whose href is absent from the snapshot is a
/// Delete. Hrefs are compared by RESOLVED identity (`href_base` is the CardDAV
/// addressbook home), so a spelling change between two listings keeps the
/// contact's delivered ServerId instead of Delete+Add churn.
fn plan_contact_diff(
    current: &[CarddavContact],
    delivered: &[ContactRow],
    href_base: Option<&str>,
) -> ContactDiffPlan {
    let by_href: std::collections::HashMap<String, &ContactRow> = delivered
        .iter()
        .map(|row| (contact_href_identity(href_base, &row.carddav_href), row))
        .collect();
    let current_hrefs: std::collections::HashSet<String> = current
        .iter()
        .map(|c| contact_href_identity(href_base, &c.href))
        .collect();

    let mut plan = ContactDiffPlan {
        adds: Vec::new(),
        changes: Vec::new(),
        deletes: Vec::new(),
    };
    for contact in current {
        match by_href.get(&contact_href_identity(href_base, &contact.href)) {
            Some(row) if row.etag.as_deref() != contact.etag.as_deref() => {
                plan.changes.push((row.server_id.clone(), contact.clone()));
            }
            Some(_) => {}
            None => plan
                .adds
                .push((contact_server_id(&contact.href), contact.clone())),
        }
    }
    plan.deletes = delivered
        .iter()
        .filter(|row| !current_hrefs.contains(&contact_href_identity(href_base, &row.carddav_href)))
        .map(|row| row.server_id.clone())
        .collect();
    plan
}

/// Shared diff logic: `current` is the authoritative backend snapshot. The
/// gateway diff journal (SQLite, unchanged since the last sync) determines
/// Added/Changed/Deleted relative to the previous snapshot.
async fn diff_contacts(
    state: &crate::models::AppState,
    username: &str,
    device_id: &str,
    current: &[CarddavContact],
    window: Option<usize>,
    reserved_bytes: usize,
    href_base: Option<&str>,
) -> anyhow::Result<ContactsSyncResult> {
    let state_collection_id = format!("8::{}", device_id);

    let (_server_sync_key, _token) = state
        .storage
        .get_sync_key(username, &state_collection_id)
        .await?
        .unwrap_or_default();

    let delivered_rows = state.storage.get_all_contacts_for_owner(username).await?;
    let ContactDiffPlan {
        adds,
        changes,
        deletes,
    } = plan_contact_diff(current, &delivered_rows, href_base);

    // ---- Window the delivery set (MS-ASCMD §2.2.3.199 / §2.2.3.116) -----
    // The gateway's diff state (contact_map) is only mutated for DELIVERED
    // ops, so anything beyond the window re-diffs on the client's follow-up
    // Sync (spec: after <MoreAvailable/> "the client MUST synchronize again
    // to continue getting items from the server"). `None` = unlimited.
    //
    // The window is bounded by COUNT **and BYTES**. The router refuses a
    // response past `max_response_bytes` (`validation::guard_response_size`),
    // and a refused reply is never delivered — so a page that committed its
    // contact_map rows and SyncKey would be lost forever (this diff compares
    // against the map, not against the client's key). Sizing the page to the
    // ceiling keeps every acknowledged page deliverable; the remainder stays
    // undelivered and re-diffs after `<MoreAvailable/>`.
    let limit = window.unwrap_or(usize::MAX).max(1);
    let budget = contacts_sync_budget(state.cfg.max_response_bytes(), reserved_bytes);
    // Every pending change, in delivery order. `<MoreAvailable/>` is only
    // required while something remains UNDELIVERED, so the LAST change may use
    // those 16 bytes: a page that delivers everything must not be refused for a
    // tag it will never emit.
    let total_pending = adds.len() + changes.len() + deletes.len();
    let mut adds = adds.into_iter();
    let mut changes = changes.into_iter();
    let mut deletes = deletes.into_iter();

    let mut response = String::new();
    let mut delivered = 0usize;
    let mut clipped = false;

    // `Ok(true)` when `rendered` fits the page (together with `<MoreAvailable/>`
    // while more changes remain); `Ok(false)` when the page must clip BEFORE it;
    // a typed error when even the FIRST command cannot fit, because such a page
    // can never make progress (an endless `<MoreAvailable/>` loop otherwise).
    let fits = |response: &str, rendered: &str, delivered: usize| -> anyhow::Result<bool> {
        let required = if delivered + 1 >= total_pending {
            0
        } else {
            CONTACTS_MORE_AVAILABLE_TAG.len()
        };
        let needed = response
            .len()
            .saturating_add(rendered.len())
            .saturating_add(required);
        if needed <= budget {
            return Ok(true);
        }
        if delivered == 0 {
            return Err(anyhow::Error::new(ContactsPageBudgetExceeded {
                needed,
                budget,
            }));
        }
        Ok(false)
    };

    for (server_id, contact) in adds.by_ref() {
        if delivered >= limit {
            clipped = true;
            break;
        }
        let rendered = render_eas_add(&server_id, &contact);
        if !fits(&response, &rendered, delivered)? {
            clipped = true;
            break;
        }
        // Mark the add as delivered before mutating: only delivered adds
        // enter contact_map, so undelivered ones re-diff next Sync.
        state
            .storage
            .insert_contact(
                username,
                &contact.href,
                &server_id,
                contact.etag.as_deref(),
                Some(&contact.vcard),
            )
            .await?;
        response.push_str(&rendered);
        delivered += 1;
    }
    for (server_id, contact) in changes.by_ref() {
        if delivered >= limit {
            clipped = true;
            break;
        }
        let rendered = render_eas_change(&server_id, &contact);
        if !fits(&response, &rendered, delivered)? {
            clipped = true;
            break;
        }
        // Record the new etag/vcard only once delivered; an undelivered
        // change keeps its old etag and re-diffs next Sync.
        state
            .storage
            .update_contact(
                username,
                &server_id,
                contact.etag.as_deref(),
                Some(&contact.vcard),
            )
            .await?;
        response.push_str(&rendered);
        delivered += 1;
    }
    for server_id in deletes.by_ref() {
        if delivered >= limit {
            clipped = true;
            break;
        }
        let rendered = format!(
            r#"<Delete><ServerId>{}</ServerId></Delete>"#,
            xml_escape(&server_id)
        );
        if !fits(&response, &rendered, delivered)? {
            clipped = true;
            break;
        }
        // Remove the row only once the delete is delivered; an undelivered
        // delete keeps its row and re-diffs next Sync.
        state.storage.delete_contact(username, &server_id).await?;
        response.push_str(&rendered);
        delivered += 1;
    }

    let new_sync_key = Uuid::new_v4().simple().to_string();
    state
        .storage
        .set_contacts_sync_state(username, &state_collection_id, &new_sync_key)
        .await?;
    // Persist the journal watermark with every fully-delivered contacts sync:
    // the opaque sync key carries no `seq:` token, so without this a Ping can
    // never tell whether anything changed since the last sync and would have
    // to re-baseline (silently dropping inter-Ping changes) on every request.
    // On a clip the watermark is held: the undelivered remainder must keep
    // Ping reporting the collection until the client drains it.
    if !clipped {
        state
            .storage
            .record_journal_watermark(username, &state_collection_id)
            .await?;
    }

    Ok(ContactsSyncResult {
        commands_xml: response,
        more_available: clipped,
    })
}

// --------------------------------------------------------------------------
// Public sync entry point: JMAP-first, CardDAV fallback
// --------------------------------------------------------------------------

/// Sync contacts for a user. JMAP is the primary backend (RFC 9610); CardDAV
/// is the fallback. Returns the windowed `<Add>/<Change>/<Delete>` fragment
/// plus the `<MoreAvailable/>` flag for the EAS Sync response.
pub async fn sync_contacts(
    state: &crate::models::AppState,
    username: &str,
    password: &str,
    _client_sync_key: Option<&str>,
    device_id: &str,
    window: Option<usize>,
    reserved_bytes: usize,
) -> anyhow::Result<ContactsSyncResult> {
    match jmap_contacts_backend(state, username, password).await {
        ContactsBackend::Jmap => match collect_jmap_contacts(state, username, password).await {
            Ok(cards) => {
                return diff_contacts(
                    state,
                    username,
                    device_id,
                    &cards,
                    window,
                    reserved_bytes,
                    None,
                )
                .await;
            }
            // JMAP was selected: a transient read failure must surface as a
            // retryable error, not a CardDAV snapshot whose href-derived
            // ServerIds would churn the client's contact identity.
            Err(e) => anyhow::bail!("JMAP contact sync failed: {e}"),
        },
        ContactsBackend::BackendUnavailable => {
            anyhow::bail!("contacts backend temporarily unavailable")
        }
        ContactsBackend::Carddav => {}
    }
    sync_contacts_carddav(state, username, password, device_id, window, reserved_bytes).await
}

/// Collect all contacts from the JMAP backend as CarddavContact values,
/// downloading photo blobs so rendering stays self-contained.
async fn collect_jmap_contacts(
    state: &crate::models::AppState,
    username: &str,
    password: &str,
) -> anyhow::Result<Vec<CarddavContact>> {
    let jmap = state
        .jmap_client
        .as_ref()
        .ok_or_else(|| anyhow!("JMAP client not configured"))?;
    list_contacts_jmap(jmap, username, password, contact_photo_cap(&state.cfg)).await
}

/// Photo blobs downloaded concurrently while listing contacts. Each download
/// is an independent round trip through the shared pooled HTTP client, so a
/// small bound keeps a large address book's listing latency divided by ~8
/// without flooding the backend.
const CONTACT_PHOTO_DOWNLOAD_CONCURRENCY: usize = 8;

/// Per-photo ceiling shared by EVERY contact-photo path (listing, single-card
/// render, targeted read).
///
/// Capped at [`crate::config::DEFAULT_MAX_ATTACHMENT_BYTES`] because the MAPI
/// `HasAttachments` indicator is derived from the LISTING vCard with that
/// ceiling (`mapi::converters::parse_vcard_line`): a photo above it is never
/// advertised, so a larger download could never be served consistently. A
/// LOWER configured `max_attachment_bytes` is still honoured — the operator's
/// memory bound wins, and the indicator stays exact because the listing uses
/// the same value.
pub fn contact_photo_cap(cfg: &crate::config::Config) -> usize {
    cfg.max_attachment_bytes()
        .min(crate::config::DEFAULT_MAX_ATTACHMENT_BYTES)
}

/// Ceiling on ONE contact's vCard bytes.
///
/// A vCard carries its photo as base64, so the bytes on the wire are the photo
/// inflated by 4/3 (rounded UP to the next 4-byte group) and then FOLDED per
/// RFC 6350 §3.2: every continuation line carries 74 octets plus the leading
/// space and the CRLF, so a long content line grows by 3 bytes per 74 octets
/// (77/74). Derived from [`contact_photo_cap`] so a legitimate maximum-size
/// photo always fits while a hostile or malfunctioning backend still cannot
/// stream an unbounded single-resource body. The trailing 1 MiB carries the
/// other property lines and the `PHOTO;ENCODING=b;TYPE=…:` prefix.
pub fn contact_vcard_body_cap(cfg: &crate::config::Config) -> usize {
    let photo = contact_photo_cap(cfg);
    let base64_len = photo.saturating_add(2).saturating_div(3).saturating_mul(4);
    // Round the base64 length up to a whole number of continuation lines, then
    // charge each one the full 77 octets (74 content + space + CRLF).
    let folded_len = base64_len
        .saturating_add(73)
        .saturating_div(74)
        .saturating_mul(77);
    folded_len.saturating_add(1024 * 1024)
}

/// List all contacts from the JMAP Contacts backend as `CarddavContact`
/// values, downloading photo blobs so rendering stays self-contained.
///
/// This is the single JMAP contact read path shared by EAS Sync, the EWS
/// contact handlers and the MAPI contacts contents table. Callers must have
/// verified `JmapClient::supports_contacts` first (or be prepared for an
/// `Err` when the capability is absent).
pub async fn list_contacts_jmap(
    jmap: &crate::jmap::JmapClient,
    username: &str,
    password: &str,
    photo_cap: usize,
) -> anyhow::Result<Vec<CarddavContact>> {
    let secret = secrecy::SecretString::from(password.to_string());
    let account_id = jmap.get_contacts_account_id(username, &secret).await?;
    let (cards, state_token) = jmap.list_contact_cards(username, &secret).await?;

    // Photo blobs are downloaded CONCURRENTLY (bounded), because each is a
    // separate round trip and a large address book paid them serially. The
    // photo stays INSIDE the vCard — deferring it to render time would change
    // `sha256(vcard)`, which IS the contact `ChangeKey` (Stalwart exposes no
    // `@etag`), and make the next `SyncFolderItems` report the whole address
    // book as modified.
    //
    // Each download is capped at `photo_cap` DURING the transfer, so a
    // hostile/oversized photo is refused before it is buffered (and before it
    // is base64-inflated into the vCard); the cap is per photo, and the
    // concurrency bound above is what keeps the aggregate bounded.
    //
    // Order is preserved by the captured index: callers build full snapshots
    // and derive ChangeKeys positionally in the EAS diff, so the returned Vec
    // must match the input order exactly.
    let mut rendered: Vec<(usize, CarddavContact)> = futures_util::stream::iter(
        cards.into_iter().enumerate(),
    )
    .map(|(index, card)| {
        let account_id = &account_id;
        let secret = &secret;
        async move {
        let mut v = jscard_to_vcard(&card.card, &card.id);
        if let Some(blob) = photo_blob_id(&card.card) {
            match jmap
                .download_blob_capped(account_id, &blob, username, secret, photo_cap)
                .await
            {
                Ok((bytes, _)) => {
                    let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                    v.properties
                        .push(Property::Photo(format!("data:image/jpeg;base64,{b64}")));
                }
                Err(e) => {
                    tracing::warn!(error = %e, blob = %blob, "Failed to download contact photo blob");
                }
            }
        }
        let etag = jmap_contact_etag(&card.card, card.etag.as_deref());
        (
            index,
            CarddavContact {
                href: format!("jmap://contacts/{}", card.id),
                etag,
                vcard: v.to_string(),
            },
        )
        }
    })
    .buffer_unordered(CONTACT_PHOTO_DOWNLOAD_CONCURRENCY)
    .collect()
    .await;
    rendered.sort_by_key(|(index, _)| *index);
    let out: Vec<CarddavContact> = rendered.into_iter().map(|(_, c)| c).collect();
    // Touch the state token so future delta syncs can use it; keep full-diff
    // parity for now (Stalwart does not return partial ranges for contacts).
    let _ = state_token;
    Ok(out)
}

/// Fetch a single JMAP contact's vCard by its `jmap://contacts/{id}` href.
/// Returns `None` when the contact no longer exists on the server.
pub async fn get_contact_vcard_jmap(
    jmap: &crate::jmap::JmapClient,
    username: &str,
    password: &str,
    href: &str,
) -> anyhow::Result<Option<String>> {
    get_contact_vcard_jmap_opt(jmap, username, password, href, false, 0).await
}

/// Fetch a single JMAP contact's vCard, optionally embedding its photo blob.
///
/// `jscard_to_vcard` never inlines the photo (the bytes live in a separate
/// blob), so a caller that RENDERS the photo (EWS `GetItem` with an
/// `AllProperties`/`contacts:Photo`/`contacts:HasPicture` shape) must ask for
/// it here; a metadata-only caller passes `include_photo = false` to avoid the
/// extra download. `photo_cap` bounds the blob (ignored when not requested).
pub async fn get_contact_vcard_jmap_opt(
    jmap: &crate::jmap::JmapClient,
    username: &str,
    password: &str,
    href: &str,
    include_photo: bool,
    photo_cap: usize,
) -> anyhow::Result<Option<String>> {
    let id = href
        .strip_prefix("jmap://contacts/")
        .ok_or_else(|| anyhow!("not a JMAP contact href: {}", href))?;
    let secret = secrecy::SecretString::from(password.to_string());
    let Some(card) = jmap.get_contact_card(username, &secret, id).await? else {
        return Ok(None);
    };
    let mut v = jscard_to_vcard(&card, id);
    if include_photo && let Some(blob) = photo_blob_id(&card) {
        let account_id = jmap.get_contacts_account_id(username, &secret).await?;
        match jmap
            .download_blob_capped(&account_id, &blob, username, &secret, photo_cap)
            .await
        {
            // Inline only a complete image: a non-image blob must render as
            // "no photo" here rather than a `data:image/jpeg` payload a client
            // would fail to decode.
            Ok((bytes, _)) if !bytes.is_empty() => {
                if let Some(mime) = validated_image_mime(&bytes) {
                    let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                    v.properties
                        .push(vcard::Property::Photo(format!("data:{mime};base64,{b64}")));
                }
            }
            // A too-large or empty blob is treated as "no photo" for the
            // render; a transport failure leaves the card photo-less rather
            // than failing the whole GetItem (the photo is optional metadata).
            Ok(_) => {}
            Err(e) => {
                tracing::debug!(
                    target: "contacts",
                    card_id = %id,
                    error = %e,
                    "contact photo blob for a single-card read failed; rendering without it"
                );
            }
        }
    }
    Ok(Some(v.to_string()))
}

/// Whether the configured JMAP client advertises the RFC 9610 contacts
/// capability for `username`, i.e. the JMAP contact read path is usable.
/// Returns `false` when no client is configured or the probe fails.
pub async fn jmap_contacts_available(
    state: &crate::models::AppState,
    username: &str,
    password: &str,
) -> bool {
    match state.jmap_client.as_ref() {
        Some(jmap) => {
            let secret = secrecy::SecretString::from(password.to_string());
            jmap.supports_contacts(username, &secret).await
        }
        None => false,
    }
}

/// Roll back a failed `ContactCard/set` create: destroy the card, and when the
/// destroy ALSO fails (the same outage that broke the read-back usually
/// breaks the rollback) persist the id so a later contact write can retry the
/// cleanup instead of losing it and letting a client retry create a second
/// contact (AUDIT.MD §29).
///
/// `created_state` is the collection state the CREATE left behind
/// (`ContactCard/set` `newState`, RFC 8620 §5.3). The destroy pins it as
/// `ifInState`, so a card (or sibling) another client changed since the create
/// is NEVER destroyed on stale information: the backend answers `stateMismatch`
/// and the card is kept as live data.
///
/// `fingerprint` is the backend identity of the abandoned card (its ETag, or a
/// content hash when the server issues none): the deferred sweep destroys the
/// card only while that identity still matches.
async fn rollback_contact_create(
    state: &crate::models::AppState,
    jmap: &crate::jmap::JmapClient,
    username: &str,
    secret: &secrecy::SecretString,
    id: &str,
    created_state: Option<&str>,
    fingerprint: Option<&str>,
) {
    let reason = match created_state {
        // A create whose response carried no `newState` has NO verified
        // precondition for a destroy: an UNGUARDED destroy could delete a card
        // a client adopted or edited since the create. Retain the acknowledged
        // id and let the fingerprint sweep reconcile it (it re-reads the card
        // before destroying) instead of sending an unguarded destroy now.
        None => {
            "the create returned no state, so no guarded destroy is possible; queued for reconciliation"
                .to_string()
        }
        Some(state) => {
            match jmap
                .destroy_contact_card_outcome(username, secret, id, Some(state))
                .await
            {
                Ok(outcome) if outcome.is_gone() => return,
                Ok(crate::jmap::ContactCardDestroyOutcome::Changed) => {
                    // The card changed since the create, so it is live data now
                    // (a client adopted or edited it): keep it and do NOT queue
                    // a destroy. The client's failed create is reported as an
                    // error; the card surfaces through the normal listing.
                    tracing::warn!(
                        target: "contacts",
                        card_id = %id,
                        "ContactCard changed since its create; keeping it (live data) and skipping the rollback"
                    );
                    return;
                }
                Ok(_) => "the backend refused the destroy".to_string(),
                Err(e) => format!("{e:#}"),
            }
        }
    };
    tracing::warn!(
        target: "contacts",
        card_id = %id,
        reason = %reason,
        "ContactCard rollback destroy did not complete; queueing for retry"
    );
    if let Err(e) = state
        .storage
        .enqueue_contact_cleanup(username, id, fingerprint)
        .await
    {
        tracing::error!(
            target: "contacts",
            card_id = %id,
            error = %e,
            "Failed to persist a ContactCard cleanup record; the orphaned card cannot be reaped"
        );
    }
}

/// Drain the queued ContactCard cleanups for `username` (best effort).
///
/// A card the backend confirms gone — destroyed now OR already `notFound` (a
/// retry after a destroy whose response was lost, RFC 8620 §5.3) — is dropped
/// from the queue, and the walk CONTINUES: stopping on the first absent id
/// would leave every later queued id unreachable forever. Only a refusal or a
/// transport error (the backend is still unavailable) stops the walk.
pub async fn sweep_contact_cleanup(
    state: &crate::models::AppState,
    username: &str,
    secret: &secrecy::SecretString,
) {
    let Some(jmap) = state.jmap_client.as_ref() else {
        return;
    };
    const SWEEP_LIMIT: u32 = 32;
    let pending = match state
        .storage
        .pending_contact_cleanup(username, SWEEP_LIMIT)
        .await
    {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(target: "contacts", error = %e, "Contact cleanup queue read failed");
            return;
        }
    };
    // A per-card failure (Stalwart reads and converts each contact's stored
    // data independently, so ONE corrupt card can fail while the rest read
    // fine; a per-id destroy can likewise be refused or error while the rest
    // succeed) must not stop the whole sweep: rotate the failing record and
    // continue. Only TWO CONSECUTIVE backend failures are treated as a
    // backend-wide outage, so a dead backend is never hit once per record.
    let mut consecutive_backend_errors = 0u32;
    for (id, fingerprint) in pending {
        // A recorded fingerprint makes the destroy CONDITIONAL: the card is
        // destroyed only while it is still exactly the abandoned object. The
        // address book listing makes an orphaned card reachable, so a client
        // may have adopted and edited it since — that card is live data and
        // must survive (the queue row is dropped; nothing re-creates it).
        // The re-read narrows the window to one round trip; closing it fully
        // needs a conditional destroy (`ifInState`, RFC 8620 §5.3), which an
        // RFC 9610 backend is not guaranteed to honour.
        //
        // An UNKNOWN fingerprint (Stalwart v1.1.0 returns no `@etag` from the
        // create and the read-back that would derive one failed) cannot prove
        // the card is unmodified, so it is never used to delete a live card:
        // the record is retired only when the card is confirmed absent.
        if let Some(want) = fingerprint.as_deref() {
            match jmap.get_contact_card(username, secret, &id).await {
                Ok(Some(current)) => {
                    consecutive_backend_errors = 0;
                    let now = jmap_contact_etag(&current, native_card_etag(&current).as_deref());
                    if now.as_deref() != Some(want) {
                        tracing::warn!(
                            target: "contacts",
                            card_id = %id,
                            "A queued ContactCard changed since its create was rolled back; \
                             keeping it (it is live data now) and dropping the cleanup record"
                        );
                        if let Err(e) = state.storage.delete_contact_cleanup(username, &id).await {
                            tracing::warn!(
                                target: "contacts",
                                card_id = %id,
                                error = %e,
                                "Failed to drop the cleanup record of an adopted ContactCard"
                            );
                        }
                        continue;
                    }
                }
                // Already absent: the destroy below reports `notFound` and the
                // record is dropped there (one code path for "gone").
                Ok(None) => consecutive_backend_errors = 0,
                Err(e) => {
                    consecutive_backend_errors += 1;
                    tracing::debug!(
                        target: "contacts",
                        card_id = %id,
                        error = %e,
                        "Queued ContactCard re-read failed; rotating this record so later ones can proceed"
                    );
                    if consecutive_backend_errors >= 2 {
                        break;
                    }
                    if let Err(e) = state
                        .storage
                        .rotate_contact_cleanup(username, &id, fingerprint.as_deref())
                        .await
                    {
                        tracing::warn!(
                            target: "contacts",
                            card_id = %id,
                            error = %e,
                            "Failed to rotate a ContactCard cleanup record after a read failure"
                        );
                    }
                    continue;
                }
            }
        } else {
            match jmap.get_contact_card(username, secret, &id).await {
                // Confirmed absent: fall through so the destroy path retires it.
                Ok(None) => consecutive_backend_errors = 0,
                Ok(Some(_)) => {
                    consecutive_backend_errors = 0;
                    tracing::warn!(
                        target: "contacts",
                        card_id = %id,
                        "A queued ContactCard has no trusted fingerprint; leaving it in place \
                         and rotating its record so it cannot starve later cleanups"
                    );
                    if let Err(e) = state
                        .storage
                        .rotate_contact_cleanup(username, &id, None)
                        .await
                    {
                        tracing::warn!(
                            target: "contacts",
                            card_id = %id,
                            error = %e,
                            "Failed to rotate an unknown-fingerprint ContactCard cleanup record"
                        );
                    }
                    continue;
                }
                Err(e) => {
                    consecutive_backend_errors += 1;
                    tracing::debug!(
                        target: "contacts",
                        card_id = %id,
                        error = %e,
                        "Queued ContactCard re-read failed; rotating this record so later ones can proceed"
                    );
                    if consecutive_backend_errors >= 2 {
                        break;
                    }
                    if let Err(e) = state
                        .storage
                        .rotate_contact_cleanup(username, &id, None)
                        .await
                    {
                        tracing::warn!(
                            target: "contacts",
                            card_id = %id,
                            error = %e,
                            "Failed to rotate a ContactCard cleanup record after a read failure"
                        );
                    }
                    continue;
                }
            }
        }
        match jmap
            // No create state survives in the queue: the deferred guard is the
            // fingerprint re-read above, so the destroy is unconditional here.
            .destroy_contact_card_outcome(username, secret, &id, None)
            .await
        {
            Ok(outcome) if outcome.is_gone() => {
                consecutive_backend_errors = 0;
                if let Err(e) = state.storage.delete_contact_cleanup(username, &id).await {
                    tracing::warn!(
                        target: "contacts",
                        card_id = %id,
                        error = %e,
                        "Dropped a queued ContactCard but failed to drop its cleanup record"
                    );
                }
            }
            Ok(_) => {
                consecutive_backend_errors = 0;
                tracing::debug!(
                    target: "contacts",
                    card_id = %id,
                    "Queued ContactCard destroy was refused; will retry later"
                );
                // A refusal is per-id (the backend answered), so keep walking:
                // the remaining ids are independent. Rotate the refused id to
                // the back of the queue so a permanently-refused record cannot
                // monopolise the oldest-`SWEEP_LIMIT` window and starve every
                // later record.
                if let Err(e) = state
                    .storage
                    .rotate_contact_cleanup(username, &id, fingerprint.as_deref())
                    .await
                {
                    tracing::warn!(
                        target: "contacts",
                        card_id = %id,
                        error = %e,
                        "Failed to rotate a refused ContactCard cleanup record"
                    );
                }
            }
            Err(e) => {
                consecutive_backend_errors += 1;
                tracing::debug!(
                    target: "contacts",
                    card_id = %id,
                    error = %e,
                    "Queued ContactCard cleanup still failing; rotating this record so later ones can proceed"
                );
                // A method-level error is PER-ID (the backend answered), so
                // rotate this record and keep walking; only consecutive
                // failures mean the backend is unavailable, in which case a
                // single write must not pay for the whole queue.
                if consecutive_backend_errors >= 2 {
                    break;
                }
                if let Err(e) = state
                    .storage
                    .rotate_contact_cleanup(username, &id, fingerprint.as_deref())
                    .await
                {
                    tracing::warn!(
                        target: "contacts",
                        card_id = %id,
                        error = %e,
                        "Failed to rotate a failing ContactCard cleanup record"
                    );
                }
                continue;
            }
        }
    }
}

/// Create a contact through the JMAP `ContactCard/set` path, uploading any
/// inline photo blob first. Returns `(server_id, stored_vcard_without_photo)`
/// and persists the `contact_map` row (href `jmap://contacts/{id}`).
///
/// This is the shared JMAP create path for the EWS and MAPI contact surfaces
/// (EAS uses `apply_contacts_mutations`).
pub async fn create_contact_jmap(
    state: &crate::models::AppState,
    username: &str,
    password: &str,
    vcard_str: &str,
) -> anyhow::Result<(String, String)> {
    create_contact_jmap_idempotent(state, username, password, vcard_str, None).await
}

/// [`create_contact_jmap`] with EAS `Add` idempotence.
///
/// A contact `Add` mints a NEW backend card, so a retried `Add` would create a
/// second contact whenever the first attempt's outcome could not be confirmed
/// (the create committed, then the read-back AND the rollback both failed —
/// the abandoned card survives as live data because an unverified fingerprint
/// is never deleted). `client_id` ([MS-ASCMD] §2.2.3.7.1) identifies the
/// client's item across retries: the card an earlier attempt produced is
/// recorded in `contact_add_map` and ADOPTED here — the submitted vCard is
/// applied to that card instead of minting a duplicate. The adoption is
/// refused when the live card's UID is not the one we created, so a ClientId
/// the client later reuses for a different contact can never rewrite an
/// unrelated card.
pub async fn create_contact_jmap_idempotent(
    state: &crate::models::AppState,
    username: &str,
    password: &str,
    vcard_str: &str,
    client_id: Option<&str>,
) -> anyhow::Result<(String, String)> {
    let secret = secrecy::SecretString::from(password.to_string());
    let jmap = state
        .jmap_client
        .as_ref()
        .ok_or_else(|| anyhow!("JMAP client not configured"))?;
    let v =
        vcard::parse_vcard_from_data(vcard_str).context("create_contact_jmap: unparsable vCard")?;

    // Adoption runs BEFORE the cleanup sweep: the sweep destroys an abandoned
    // card whose fingerprint matches, which is exactly the card this retry is
    // about to adopt.
    if let Some(cid) = client_id
        && let Some((card_id, card_uid)) = state.storage.get_contact_add(username, cid).await?
    {
        match jmap.get_contact_card(username, &secret, &card_id).await {
            Ok(Some(card)) => {
                let live_uid = card.get("uid").and_then(|v| v.as_str());
                if card_uid.as_deref().is_none_or(|u| live_uid == Some(u)) {
                    return adopt_contact_card(state, username, password, &card_id, vcard_str, cid)
                        .await;
                }
                tracing::warn!(
                    target: "contacts",
                    client_id = %cid,
                    card_id = %card_id,
                    "The Add record's ClientId now names a different card; dropping the stale record"
                );
                state.storage.delete_contact_add(username, cid).await?;
            }
            // The earlier card is gone (rolled back, or destroyed by the
            // sweep): the retry creates a fresh one.
            Ok(None) => state.storage.delete_contact_add(username, cid).await?,
            // The backend cannot tell us whether the card survived, so neither
            // answer is safe: fail retryably instead of risking a duplicate.
            Err(e) => {
                return Err(e).with_context(|| {
                    format!("cannot verify the retained ContactCard {card_id} for ClientId {cid}")
                });
            }
        }
    }

    sweep_contact_cleanup(state, username, &secret).await;

    let mut photo_bytes: Option<Vec<u8>> = None;
    let photo_blob = if let Some(p) = v.photo().map(str::to_string) {
        match decode_photo_data(&p) {
            Some((bytes, _mime)) => {
                let account = jmap.get_contacts_account_id(username, &secret).await?;
                let blob = jmap
                    .upload_blob(&account, &bytes, Some("photo"), username, &secret)
                    .await?;
                photo_bytes = Some(bytes);
                Some(blob)
            }
            None => None,
        }
    } else {
        None
    };

    let uid = Uuid::new_v4().simple().to_string();
    let mut card = vcard_to_jscard(&v, &uid, photo_blob.as_deref());
    let book = jmap.get_default_address_book_id(username, &secret).await?;
    card["addressBookIds"] = serde_json::json!({ book: true });

    let (id, created_etag, created_state) =
        jmap.create_contact_card(username, &secret, &card).await?;
    // Record the card identity BEFORE any verification: if the read-back or
    // the rollback fails, the retry must be able to adopt this card rather
    // than create a duplicate. A failure to record it is not fatal for the
    // write itself (the round-trip check below still guards correctness).
    if let Some(cid) = client_id
        && let Err(e) = state
            .storage
            .set_contact_add(username, cid, &id, Some(&uid))
            .await
    {
        tracing::warn!(
            target: "contacts",
            client_id = %cid,
            card_id = %id,
            error = %e,
            "Failed to record the ContactCard Add identity; a retried Add may create a duplicate"
        );
    }
    let href = format!("jmap://contacts/{id}");
    // AUDIT.MD §29: read the card back and verify every field survived the
    // write; Stalwart silently drops unknown properties, so a "successful"
    // create with missing fields must be reported as a failure (and the
    // orphaned card removed) rather than mirrored locally.
    let stored_card = match jmap.get_contact_card(username, &secret, &id).await {
        Ok(Some(c)) => c,
        Ok(None) => {
            rollback_contact_create(
                state,
                jmap,
                username,
                &secret,
                &id,
                created_state.as_deref(),
                created_etag.as_deref(),
            )
            .await;
            anyhow::bail!("JMAP contact {id} not found after create");
        }
        Err(e) => {
            rollback_contact_create(
                state,
                jmap,
                username,
                &secret,
                &id,
                created_state.as_deref(),
                created_etag.as_deref(),
            )
            .await;
            return Err(e)
                .with_context(|| format!("JMAP contact {id} read-back failed after create"));
        }
    };
    let round_trip = match verify_contact_round_trip(&card, &stored_card) {
        Ok(()) => match (photo_blob.as_deref(), photo_bytes.as_deref()) {
            (Some(sent_id), Some(sent)) => verify_contact_photo_round_trip(
                jmap,
                username,
                &secret,
                sent_id,
                sent,
                &stored_card,
            )
            .await
            .with_context(|| format!("JMAP ContactCard create {id} photo round-trip failed")),
            _ => Ok(()),
        },
        Err(e) => Err(e),
    };
    if let Err(e) = round_trip {
        // The deferred fingerprint is the CREATE's identity, never the
        // read-back's: a card another client edited between the two reads must
        // not become deletable by being observed post-edit.
        rollback_contact_create(
            state,
            jmap,
            username,
            &secret,
            &id,
            created_state.as_deref(),
            created_etag.as_deref(),
        )
        .await;
        return Err(e)
            .with_context(|| format!("JMAP ContactCard create {id} round-trip check failed"));
    }
    let stored_etag = jmap_contact_etag(&stored_card, native_card_etag(&stored_card).as_deref());
    let stored = v.with_photo_cleared();
    let server_id = contact_server_id(&href);
    if let Err(e) = state
        .storage
        .insert_contact(
            username,
            &href,
            &server_id,
            stored_etag.as_deref(),
            Some(&stored),
        )
        .await
    {
        // The mapping row is what makes the card reachable from EAS/EWS/MAPI.
        // Returning success without it would strand a contact the client
        // believes it created, so roll the card back (or queue it) and fail —
        // the client retries the Add.
        tracing::warn!(error = %e, "Failed to store contact in DB after JMAP create; rolling back");
        rollback_contact_create(
            state,
            jmap,
            username,
            &secret,
            &id,
            created_state.as_deref(),
            created_etag.as_deref(),
        )
        .await;
        return Err(anyhow::Error::new(e).context(format!(
            "JMAP contact {id} created but its mapping could not be stored"
        )));
    }
    Ok((server_id, stored))
}

/// Adopt the card an earlier `Add` attempt created (see
/// [`create_contact_jmap_idempotent`]): mirror it into the contact map, apply
/// the retried Add's vCard as a full replacement, and settle both ledgers.
async fn adopt_contact_card(
    state: &crate::models::AppState,
    username: &str,
    password: &str,
    card_id: &str,
    vcard_str: &str,
    client_id: &str,
) -> anyhow::Result<(String, String)> {
    let secret = secrecy::SecretString::from(password.to_string());
    let jmap = state
        .jmap_client
        .as_ref()
        .ok_or_else(|| anyhow!("JMAP client not configured"))?;
    let href = format!("jmap://contacts/{card_id}");
    let server_id = contact_server_id(&href);
    let card = jmap
        .get_contact_card(username, &secret, card_id)
        .await?
        .ok_or_else(|| anyhow!("adopted ContactCard {card_id} vanished"))?;
    let etag = jmap_contact_etag(&card, native_card_etag(&card).as_deref());
    let stored = jscard_to_vcard(&card, card_id).with_photo_cleared();
    // The earlier attempt may already have written the mapping row (a create
    // that succeeded with a lost response), so this is an upsert.
    state
        .storage
        .upsert_contact(username, &href, &server_id, etag.as_deref(), Some(&stored))
        .await?;
    // The card is live data again: it must not be reaped by the cleanup sweep
    // (whose fingerprint may still match) while we are adopting it.
    if let Err(e) = state
        .storage
        .delete_contact_cleanup(username, card_id)
        .await
    {
        tracing::warn!(
            target: "contacts",
            card_id = %card_id,
            error = %e,
            "Failed to drop the cleanup record of an adopted ContactCard"
        );
    }
    // An EAS Add carries the full contact, so it replaces the adopted card's
    // content (the client's submitted state wins over the abandoned attempt's).
    let (_etag, stored) = update_contact_jmap(
        state,
        username,
        password,
        &server_id,
        vcard_str,
        &HashSet::new(),
    )
    .await?;
    tracing::info!(
        target: "contacts",
        client_id = %client_id,
        card_id = %card_id,
        "Adopted the ContactCard an earlier Add attempt created instead of creating a duplicate"
    );
    Ok((server_id, stored))
}

/// Update a contact through the JMAP `ContactCard/set` path (partial EAS-style
/// merge onto the live server copy, with explicit null-outs for removed
/// properties). `present` lists the EAS field classes the client sent; an
/// empty set means "full replace" (EWS UpdateItem).
///
/// Returns `(etag, stored_vcard_without_photo)`.
pub async fn update_contact_jmap(
    state: &crate::models::AppState,
    username: &str,
    password: &str,
    server_id: &str,
    new_vcard: &str,
    present: &HashSet<String>,
) -> anyhow::Result<(Option<String>, String)> {
    let secret = secrecy::SecretString::from(password.to_string());
    let jmap = state
        .jmap_client
        .as_ref()
        .ok_or_else(|| anyhow!("JMAP client not configured"))?;
    sweep_contact_cleanup(state, username, &secret).await;

    let db_contact = state
        .storage
        .get_contact(username, server_id)
        .await?
        .ok_or_else(|| anyhow!("Unknown contact {}", server_id))?;
    let id = db_contact
        .carddav_href
        .strip_prefix("jmap://contacts/")
        .ok_or_else(|| anyhow!("Change on non-JMAP contact {}", db_contact.carddav_href))?
        .to_string();

    // Pull existing state and merge (Change is partial in EAS).
    let existing_card = jmap
        .get_contact_card(username, &secret, &id)
        .await?
        .ok_or_else(|| anyhow!("JMAP contact {} not found", id))?;
    let old_v = jscard_to_vcard(&existing_card, &id);
    let new_v = vcard::parse_vcard_from_data(new_vcard).context("update: unparsable vCard")?;
    let merged = if present.is_empty() {
        new_v
    } else {
        merge_vcards(&old_v, &new_v, present)
    };

    // Photo handling: if the client supplied a photo, upload it; otherwise
    // keep the existing blob reference.
    let mut photo_bytes: Option<Vec<u8>> = None;
    let photo_blob = if present.is_empty() || present.contains(K_PHOTO) {
        match merged.photo().and_then(decode_photo_data) {
            Some((bytes, _mime)) => {
                let account = jmap.get_contacts_account_id(username, &secret).await?;
                let blob = jmap
                    .upload_blob(&account, &bytes, Some("photo"), username, &secret)
                    .await?;
                photo_bytes = Some(bytes);
                Some(blob)
            }
            None => None,
        }
    } else {
        photo_blob_id(&existing_card)
    };

    // Merge into a full replacement update with null-outs for removed keys.
    let mut card = vcard_to_jscard(&merged, &id, photo_blob.as_deref());
    let existing_obj = existing_card.as_object().cloned().unwrap_or_default();
    // Preserve server-side bookkeeping fields.
    if let Some(ab) = existing_obj.get("addressBookIds") {
        card["addressBookIds"] = ab.clone();
    }
    if let Some(uid_v) = existing_obj.get("uid").cloned() {
        card["uid"] = uid_v;
    }
    if let Some(kind) = existing_obj.get("kind").cloned() {
        card["kind"] = kind;
    }
    // `keywords` also carries a client's vCard CATEGORIES, which this write
    // does not model; keep them across the full replacement.
    crate::jscard::preserve_foreign_keywords(&mut card, &existing_card);
    // Keys a full replacement may need to clear. Every name here must be a
    // REAL JSContact property: Stalwart rejects an unknown property outright,
    // and a key containing `/` is parsed as a JSON Pointer.
    for key in [
        "name",
        "emails",
        "phones",
        "addresses",
        "organizations",
        "titles",
        "note",
        "anniversaries",
        "nicknames",
        "media",
        "onlineServices",
        "personalInfo",
        "keywords",
    ] {
        if card.get(key).is_none() && existing_obj.get(key).is_some() {
            card[key] = serde_json::Value::Null;
        }
    }

    let etag = jmap
        .update_contact_card(username, &secret, &id, &card)
        .await?;
    // AUDIT.MD §29: verify the update round-tripped before reporting success,
    // so a silently dropped property fails the operation instead of leaving
    // the client and the backend disagreeing.
    let stored_card = match jmap.get_contact_card(username, &secret, &id).await {
        Ok(Some(c)) => c,
        Ok(None) => {
            return Err(anyhow!(
                "JMAP contact {id} not found after a successful update"
            ));
        }
        Err(e) => {
            // The SET was ACKNOWLEDGED but the verification read failed, so
            // the write's outcome is UNKNOWN: an acknowledged update is not a
            // verified success, and reporting one would tell the client its
            // edit is saved when the backend may hold something else (and
            // suppress the retry that would fix it). Mirror the sent state
            // with an UNKNOWN etag so the next contact sync re-reads the
            // authoritative card and converges, then fail retryably.
            tracing::warn!(
                target: "contacts",
                card_id = %id,
                error = %e,
                "ContactCard update was acknowledged but its verification read failed; mirroring the sent state and reporting a retryable failure"
            );
            let stored = merged.with_photo_cleared();
            if let Err(e) = state
                .storage
                .update_contact(username, server_id, None, Some(&stored))
                .await
            {
                tracing::warn!(error = %e, "Failed to update contact in DB after JMAP update");
            }
            return Err(e).with_context(|| {
                format!("JMAP ContactCard update {id} was acknowledged but could not be verified")
            });
        }
    };
    verify_contact_round_trip(&card, &stored_card)
        .with_context(|| format!("JMAP ContactCard update {id} round-trip check failed"))?;
    if let (Some(sent_id), Some(sent)) = (photo_blob.as_deref(), photo_bytes.as_deref()) {
        verify_contact_photo_round_trip(jmap, username, &secret, sent_id, sent, &stored_card)
            .await
            .with_context(|| format!("JMAP ContactCard update {id} photo round-trip failed"))?;
    }
    let stored = merged.with_photo_cleared();
    if let Err(e) = state
        .storage
        .update_contact(username, server_id, etag.as_deref(), Some(&stored))
        .await
    {
        tracing::warn!(error = %e, "Failed to update contact in DB after JMAP update");
    }
    Ok((etag, stored))
}

/// Delete a contact through the JMAP `ContactCard/set` path and remove the
/// `contact_map` row.
pub async fn delete_contact_jmap(
    state: &crate::models::AppState,
    username: &str,
    password: &str,
    server_id: &str,
) -> anyhow::Result<()> {
    let secret = secrecy::SecretString::from(password.to_string());
    let jmap = state
        .jmap_client
        .as_ref()
        .ok_or_else(|| anyhow!("JMAP client not configured"))?;
    let db_contact = state
        .storage
        .get_contact(username, server_id)
        .await?
        .ok_or_else(|| anyhow!("Unknown contact {}", server_id))?;
    let id = db_contact
        .carddav_href
        .strip_prefix("jmap://contacts/")
        .ok_or_else(|| anyhow!("Delete on non-JMAP contact {}", db_contact.carddav_href))?;

    jmap.destroy_contact_card(username, &secret, id).await?;
    if let Err(e) = state.storage.delete_contact(username, server_id).await {
        tracing::warn!(error = %e, "Failed to delete contact from DB after JMAP delete");
    }
    Ok(())
}

// --------------------------------------------------------------------------
// CardDAV fallback sync
// --------------------------------------------------------------------------

async fn sync_contacts_carddav(
    state: &crate::models::AppState,
    username: &str,
    password: &str,
    device_id: &str,
    window: Option<usize>,
    reserved_bytes: usize,
) -> anyhow::Result<ContactsSyncResult> {
    let carddav = state
        .carddav_client
        .as_ref()
        .ok_or_else(|| anyhow!("CardDAV client not configured"))?;
    let (contacts, _sync_token) = carddav.list_contacts(username, password, None).await?;
    let home = carddav.addressbook_home(username);
    diff_contacts(
        state,
        username,
        device_id,
        &contacts,
        window,
        reserved_bytes,
        Some(&home),
    )
    .await
}

// --------------------------------------------------------------------------
// Client-side mutation application: JMAP-first, CardDAV fallback
// --------------------------------------------------------------------------

/// Apply client mutations from a Sync request. JMAP path is taken when the
/// server supports contacts; CardDAV used as fallback.
pub async fn apply_contacts_mutations(
    state: &crate::models::AppState,
    username: &str,
    password: &str,
    mutations_xml: &str,
    max_receipt_bytes: usize,
) -> anyhow::Result<Vec<ContactsMutationResult>> {
    let mutations = parse_contacts_mutations(mutations_xml)?;
    // Refuse the WHOLE batch before any write if its receipts cannot fit the
    // response ceiling. Committing a write whose receipt the router then
    // refuses loses the only acknowledgement the client gets (an `Add`'s
    // minted ServerId is lost) and a retry rebuilds the same over-ceiling
    // receipts, so the batch would never drain. Nothing has been written yet,
    // so a retryable Status 6 is safe and honest.
    let receipt_bound = contacts_mutation_receipt_bound(&mutations);
    if receipt_bound > max_receipt_bytes {
        return Err(anyhow::Error::new(ContactsReceiptBudgetExceeded {
            needed: receipt_bound,
            budget: max_receipt_bytes,
        }));
    }
    let mut results = Vec::new();

    // JMAP-first: use it whenever the configured client is present and the
    // server advertises the contacts capability. CardDAV is the fallback.
    //
    // The probe is only needed to choose a backend for an ADD, or for a
    // Change/Delete with no owner-scoped mapping row. A mutation on an
    // EXISTING contact is routed by its mapping FIRST: a CardDAV-created
    // contact must stay writable while the JMAP contacts probe is failing,
    // and a JMAP outage must never silently write it to CardDAV.
    let backend = jmap_contacts_backend(state, username, password).await;

    for mutation in mutations {
        // Choose the backend per EXISTING contact from its owner-scoped
        // mapping: a contact created under CardDAV keeps a CardDAV ServerId,
        // so a later Change/Delete must go to CardDAV even when JMAP is now
        // preferred (routing it to JMAP would strip a `jmap://` prefix that is
        // not there and fail). An Add (and a Change/Delete with no mapping
        // row) uses the global preference. The "no fallback after a JMAP write
        // began" rule is preserved: the backend is chosen BEFORE the write.
        let mapped = match &mutation {
            ContactsMutation::Add { .. } => None,
            ContactsMutation::Change { server_id, .. } | ContactsMutation::Delete { server_id } => {
                existing_contact_is_jmap(state, username, server_id).await
            }
        };
        // [MS-ASCNTC] §2.2.2.58: an oversized `Picture` MUST be answered with
        // status 6, before any backend is touched.
        let oversized_picture = match &mutation {
            ContactsMutation::Add { vcard, .. } | ContactsMutation::Change { vcard, .. } => {
                picture_exceeds_eas_limit(vcard)
            }
            ContactsMutation::Delete { .. } => false,
        };
        if oversized_picture {
            results.push(mutation_failure(&mutation, "6"));
            continue;
        }
        let Some(use_jmap) = select_contact_backend(mapped, backend) else {
            results.push(mutation_failure(&mutation, "6"));
            continue;
        };
        let result = if use_jmap {
            match apply_mutation_jmap(state, username, password, &mutation).await {
                Ok(r) => r,
                // The backend was chosen BEFORE the write began. Falling back
                // to CardDAV after a JMAP write/verification failure would
                // create the contact under a different identity than the
                // JMAP-backed read path reports (and could leave a second
                // card behind if the JMAP rollback also failed). Fail closed
                // so the client retries against the selected backend.
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        "JMAP contact mutation failed; not falling back to CardDAV"
                    );
                    mutation_failure(&mutation, "6")
                }
            }
        } else {
            apply_mutation_carddav(state, username, password, &mutation).await
        };
        results.push(result);
    }

    Ok(results)
}

/// Which backend a single mutation uses, or `None` when the choice cannot be
/// made safely and the mutation must be answered with a retryable status.
///
/// `mapped` is the owner-scoped mapping of an EXISTING contact (`Some(true)` =
/// JMAP href, `Some(false)` = CardDAV href, `None` = no row). A mapping always
/// wins: it is the only evidence of where the contact actually lives, so a
/// CardDAV-created contact stays writable while the JMAP contacts probe is
/// failing, and a JMAP contact is never rerouted to CardDAV by an outage.
/// Without a mapping the global preference decides, except that a failed probe
/// cannot be answered with CardDAV (a different identity than the JMAP-backed
/// read path reports).
fn select_contact_backend(mapped: Option<bool>, backend: ContactsBackend) -> Option<bool> {
    match (mapped, backend) {
        (Some(is_jmap), _) => Some(is_jmap),
        (None, ContactsBackend::Jmap) => Some(true),
        (None, ContactsBackend::Carddav) => Some(false),
        (None, ContactsBackend::BackendUnavailable) => None,
    }
}

fn mutation_failure(m: &ContactsMutation, status: &'static str) -> ContactsMutationResult {
    let (server_id, op_kind) = match m {
        ContactsMutation::Add { server_id, .. } => (server_id.clone(), ContactsOpKind::Add),
        ContactsMutation::Change { server_id, .. } => (server_id.clone(), ContactsOpKind::Change),
        ContactsMutation::Delete { server_id } => (server_id.clone(), ContactsOpKind::Delete),
    };
    ContactsMutationResult {
        server_id,
        status,
        op_kind,
    }
}

/// Whether an EXISTING contact's owner-scoped mapping row points at JMAP.
///
/// `None` means there is no mapping row (the caller falls back to the global
/// backend preference). A read error is also treated as "no row" so a flaky
/// storage read never silently routes a mutation to the wrong backend: the
/// chosen backend's write then fails closed with a retryable status.
async fn existing_contact_is_jmap(
    state: &crate::models::AppState,
    username: &str,
    server_id: &str,
) -> Option<bool> {
    match state.storage.get_contact(username, server_id).await {
        Ok(Some(c)) => Some(c.carddav_href.starts_with("jmap://contacts/")),
        _ => None,
    }
}

// --------------------------------------------------------------------------
// JMAP mutation implementation
// --------------------------------------------------------------------------

async fn apply_mutation_jmap(
    state: &crate::models::AppState,
    username: &str,
    password: &str,
    mutation: &ContactsMutation,
) -> anyhow::Result<ContactsMutationResult> {
    match mutation {
        ContactsMutation::Add {
            client_id, vcard, ..
        } => {
            // `client_id` makes a retried Add idempotent: the card an earlier
            // attempt created is adopted instead of duplicated.
            let (server_id, _stored) = create_contact_jmap_idempotent(
                state,
                username,
                password,
                vcard,
                client_id.as_deref(),
            )
            .await?;
            Ok(ContactsMutationResult {
                server_id,
                status: "1",
                op_kind: ContactsOpKind::Add,
            })
        }
        ContactsMutation::Change {
            server_id: sid,
            vcard,
            present,
        } => {
            update_contact_jmap(state, username, password, sid, vcard, present).await?;
            Ok(ContactsMutationResult {
                server_id: sid.clone(),
                status: "1",
                op_kind: ContactsOpKind::Change,
            })
        }
        ContactsMutation::Delete { server_id: sid } => {
            delete_contact_jmap(state, username, password, sid).await?;
            Ok(ContactsMutationResult {
                server_id: sid.clone(),
                status: "1",
                op_kind: ContactsOpKind::Delete,
            })
        }
    }
}

// --------------------------------------------------------------------------
// CardDAV fallback mutation path
// --------------------------------------------------------------------------

async fn apply_mutation_carddav(
    state: &crate::models::AppState,
    username: &str,
    password: &str,
    mutation: &ContactsMutation,
) -> ContactsMutationResult {
    let carddav = match state.carddav_client.as_ref() {
        Some(c) => c,
        None => return mutation_failure(mutation, "6"),
    };

    match mutation {
        ContactsMutation::Add { vcard, .. } => {
            let response = match carddav
                .client
                .post(carddav.addressbook_home(username))
                .basic_auth(username, Some(password))
                .header("Content-Type", "text/vcard; charset=utf-8")
                .body(vcard.clone())
                .send()
                .await
            {
                Ok(resp) => resp,
                Err(_) => return mutation_failure(mutation, "6"),
            };

            if !response.status().is_success() {
                return mutation_failure(mutation, "6");
            }

            let location = response
                .headers()
                .get("Location")
                .and_then(|h| h.to_str().ok())
                .unwrap_or("")
                .to_string();
            let etag = response
                .headers()
                .get("ETag")
                .and_then(|h| h.to_str().ok())
                .map(|s| s.trim_matches('"').to_string());
            let server_id = contact_server_id(&location);
            if let Err(e) = state
                .storage
                .insert_contact(
                    username,
                    &location,
                    &server_id,
                    etag.as_deref(),
                    Some(vcard.as_str()),
                )
                .await
            {
                tracing::warn!(error = %e, "Failed to store contact in DB after CardDAV Add");
            }

            ContactsMutationResult {
                server_id,
                status: "1",
                op_kind: ContactsOpKind::Add,
            }
        }
        ContactsMutation::Change {
            server_id: sid,
            vcard,
            present,
        } => {
            let db_contact = match state.storage.get_contact(username, sid).await {
                Ok(Some(c)) => c,
                _ => return mutation_failure(mutation, "6"),
            };
            // A JMAP href is not addressable over CardDAV; no fallback is
            // possible and the client gets a clean failure status.
            if db_contact.carddav_href.starts_with("jmap://") {
                return mutation_failure(mutation, "6");
            }

            // Merge partial Change onto the stored server copy.
            let final_vcard = match (
                vcard::parse_vcard_from_data(db_contact.vcard.as_deref().unwrap_or_default()),
                vcard::parse_vcard_from_data(vcard),
            ) {
                (Ok(old), Ok(new)) => merge_vcards(&old, &new, present).to_string(),
                _ => vcard.clone(),
            };

            let url = format!(
                "{}{}",
                carddav.addressbook_home(username),
                db_contact.carddav_href
            );
            let mut req = carddav
                .client
                .put(&url)
                .basic_auth(username, Some(password))
                .header("Content-Type", "text/vcard; charset=utf-8")
                .body(final_vcard.clone());
            if let Some(ref etag) = db_contact.etag {
                req = req.header("If-Match", format!("\"{}\"", etag));
            }

            let response = match req.send().await {
                Ok(resp) => resp,
                Err(_) => return mutation_failure(mutation, "6"),
            };

            if response.status().is_success() {
                let new_etag = response
                    .headers()
                    .get("ETag")
                    .and_then(|h| h.to_str().ok())
                    .map(|s| s.trim_matches('"').to_string());
                if let Err(e) = state
                    .storage
                    .update_contact(
                        username,
                        sid,
                        new_etag.as_deref(),
                        Some(final_vcard.as_str()),
                    )
                    .await
                {
                    tracing::warn!(error = %e, "Failed to update contact in DB for CardDAV Change");
                }
                ContactsMutationResult {
                    server_id: sid.clone(),
                    status: "1",
                    op_kind: ContactsOpKind::Change,
                }
            } else if response.status() == StatusCode::PRECONDITION_FAILED {
                ContactsMutationResult {
                    server_id: sid.clone(),
                    status: "5",
                    op_kind: ContactsOpKind::Change,
                }
            } else {
                mutation_failure(mutation, "6")
            }
        }
        ContactsMutation::Delete { server_id: sid } => {
            let db_contact = match state.storage.get_contact(username, sid).await {
                Ok(Some(c)) => c,
                _ => return mutation_failure(mutation, "6"),
            };
            if db_contact.carddav_href.starts_with("jmap://") {
                return mutation_failure(mutation, "6");
            }

            let url = format!(
                "{}{}",
                carddav.addressbook_home(username),
                db_contact.carddav_href
            );
            let mut req = carddav
                .client
                .delete(&url)
                .basic_auth(username, Some(password));
            if let Some(ref etag) = db_contact.etag {
                req = req.header("If-Match", format!("\"{}\"", etag));
            }

            let response = match req.send().await {
                Ok(resp) => resp,
                Err(_) => return mutation_failure(mutation, "6"),
            };

            if response.status().is_success() {
                if let Err(e) = state.storage.delete_contact(username, sid).await {
                    tracing::warn!(error = %e, "Failed to delete contact from DB after CardDAV Delete");
                }
                ContactsMutationResult {
                    server_id: sid.clone(),
                    status: "1",
                    op_kind: ContactsOpKind::Delete,
                }
            } else if response.status() == StatusCode::PRECONDITION_FAILED {
                ContactsMutationResult {
                    server_id: sid.clone(),
                    status: "5",
                    op_kind: ContactsOpKind::Delete,
                }
            } else {
                mutation_failure(mutation, "6")
            }
        }
    }
}

// --------------------------------------------------------------------------
// Result rendering / small helpers
// --------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct ContactsMutationResult {
    pub server_id: String,
    pub status: &'static str,
    pub op_kind: ContactsOpKind,
}

/// Render `<Add>/<Change>/<Delete>` mutation responses for a Sync reply.
///
/// The echoes MUST be wrapped in a `<Responses>` container (MS-ASCMD
/// §2.2.3.154: response Add/Change/Delete elements are legal only as
/// children of Responses); the container is omitted when nothing was
/// processed, per §2.2.3.154.
pub fn render_contacts_mutation_responses(results: &[ContactsMutationResult]) -> String {
    if results.is_empty() {
        return String::new();
    }
    let mut xml = String::with_capacity(256 + results.len() * 128);
    xml.push_str("<Responses>");
    for res in results {
        match res.op_kind {
            ContactsOpKind::Add => {
                let _ = write!(
                    xml,
                    r#"<Add><ServerId>{}</ServerId><Status>{}</Status></Add>"#,
                    xml_escape(&res.server_id),
                    xml_escape(res.status)
                );
            }
            ContactsOpKind::Change => {
                let _ = write!(
                    xml,
                    r#"<Change><ServerId>{}</ServerId><Status>{}</Status></Change>"#,
                    xml_escape(&res.server_id),
                    xml_escape(res.status)
                );
            }
            ContactsOpKind::Delete => {
                let _ = write!(
                    xml,
                    r#"<Delete><ServerId>{}</ServerId><Status>{}</Status></Delete>"#,
                    xml_escape(&res.server_id),
                    xml_escape(res.status)
                );
            }
        }
    }
    xml.push_str("</Responses>");
    xml
}

/// Return the first USABLE photo blob id from a JSCard object.
///
/// Scans every media entry for one whose `kind` is `photo` AND that carries a
/// `blobId`: a card can list a URI-only photo before a downloadable one, and
/// stopping at the first `photo` entry would skip the card's real photo.
pub(crate) fn photo_blob_id(card: &serde_json::Value) -> Option<String> {
    card.get("media")?.as_object()?.values().find_map(|m| {
        if m.get("kind").and_then(|k| k.as_str()) != Some("photo") {
            return None;
        }
        m.get("blobId").and_then(|b| b.as_str()).map(str::to_string)
    })
}

/// Decode a photo value ("data:image/...;base64,..." or raw base64) into
/// raw bytes plus a best-guess MIME type.
pub(crate) fn decode_photo_data(photo: &str) -> Option<(Vec<u8>, String)> {
    let (mime, b64) = split_photo_payload(photo)?;
    let bytes = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
    Some((bytes, mime))
}

/// Decode a photo value while bounding the decoder's OUTPUT allocation to
/// `cap` bytes.
///
/// `base64::Engine::decode` sizes its output buffer from the RAW input length
/// before it validates the characters, so a hostile or malformed CardDAV value
/// (whitespace, stray padding) can allocate far more than its decoded size.
/// `decode_slice` writes into a fixed buffer sized from the payload estimate
/// and capped at `cap + 1`, so the allocation can never exceed the ceiling; a
/// payload that would decode to more than `cap` fails instead of growing.
pub(crate) fn decode_photo_data_capped(photo: &str, cap: usize) -> Option<(Vec<u8>, String)> {
    let (mime, b64) = split_photo_payload(photo)?;
    let estimate = b64.len() / 4 * 3 + 3;
    let bound = estimate.min(cap.saturating_add(1));
    let mut out = vec![0u8; bound];
    let n = base64::engine::general_purpose::STANDARD
        .decode_slice(b64.as_bytes(), &mut out)
        .ok()?;
    if n > cap {
        return None;
    }
    out.truncate(n);
    Some((out, mime))
}

/// Split a photo value into its MIME type and the base64 payload, or `None`
/// for an unsupported remote reference.
fn split_photo_payload(photo: &str) -> Option<(String, &str)> {
    if let Some(rest) = photo.strip_prefix("data:") {
        let (meta, b64) = rest.split_once(',')?;
        let mime = meta
            .split(';')
            .next()
            .filter(|m| !m.is_empty())
            .unwrap_or("image/jpeg")
            .to_string();
        return Some((mime, b64));
    }
    if photo.starts_with("http://") || photo.starts_with("https://") {
        return None;
    }
    Some(("image/jpeg".to_string(), photo))
}

/// Small convenience: build a copy of the vCard with the photo removed.
trait VcardPhotoClear {
    fn with_photo_cleared(&self) -> String;
}

/// Does a JSCard advertise `target` (already normalised)?
///
/// `normalize_email` is the SAME normalisation the request target went through,
/// so a non-ASCII local part (`Éva@example.com`) matches its stored form
/// instead of failing an ASCII-only lower-casing. The comparison streams over
/// the card's addresses, so a full-listing scan allocates nothing per card.
fn jscard_has_email(card: &serde_json::Value, target: &str) -> bool {
    card.get("emails")
        .and_then(|e| e.as_object())
        .is_some_and(|m| {
            m.values().any(|e| {
                e.get("address")
                    .and_then(|a| a.as_str())
                    .is_some_and(|a| crate::util::normalize_email(a).as_ref() == target)
            })
        })
}

/// Recognise a raster image from its magic bytes.
///
/// This never guesses: a write path that replaces a stored photo, or a read
/// path that advertises one, must not treat arbitrary client bytes as a JPEG.
pub(crate) fn detect_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        Some("image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else if bytes.starts_with(b"BM") {
        Some("image/bmp")
    } else if bytes.starts_with(&[0x49, 0x49, 0x2A, 0x00])
        || bytes.starts_with(&[0x4D, 0x4D, 0x00, 0x2A])
    {
        Some("image/tiff")
    } else if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        match &bytes[8..12] {
            b"heic" | b"heix" | b"hevc" | b"hevx" | b"mif1" | b"msf1" => Some("image/heic"),
            b"avif" | b"avis" => Some("image/avif"),
            _ => None,
        }
    } else {
        None
    }
}

/// Bounded structural validation for a raster image.
///
/// `detect_image_mime` inspects only the magic bytes, so a payload that carries
/// JUST a signature (or is truncated before its body) would be stored and then
/// fail to render in every client. This walks the cheapest structural
/// invariants of each container and rejects a payload that clearly cannot be a
/// complete image. It is deliberately conservative: a format with no cheap
/// terminal marker (TIFF/HEIC/AVIF) is ACCEPTED rather than risk rejecting a
/// valid photo.
pub(crate) fn validate_image_structure(bytes: &[u8]) -> bool {
    match detect_image_mime(bytes) {
        Some("image/png") => {
            // 8-byte signature + IHDR (25 bytes, type at 12..16) + a trailing
            // IEND chunk (12 bytes: length + "IEND" + CRC).
            bytes.len() >= 45
                && &bytes[12..16] == b"IHDR"
                && bytes[16..20] != [0, 0, 0, 0]
                && bytes[20..24] != [0, 0, 0, 0]
                && &bytes[bytes.len() - 8..bytes.len() - 4] == b"IEND"
        }
        // SOI ... EOI plus a Start-Of-Frame segment carrying the dimensions;
        // a signature-only payload has no SOF.
        Some("image/jpeg") => {
            bytes.len() >= 4 && bytes[bytes.len() - 2..] == [0xFF, 0xD9] && has_jpeg_sof(bytes)
        }
        // Header + logical screen descriptor (13 bytes) + trailer 0x3B.
        Some("image/gif") => bytes.len() >= 14 && bytes[bytes.len() - 1] == 0x3B,
        // The RIFF size field counts every byte after it.
        Some("image/webp") => {
            let riff = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
            bytes.len() >= 12 && riff + 8 <= bytes.len()
        }
        // BITMAPFILEHEADER carries the total file size at offset 2 (0 when the
        // producer left it unset, which we accept).
        Some("image/bmp") => {
            bytes.len() >= 14 && {
                let declared =
                    u32::from_le_bytes([bytes[2], bytes[3], bytes[4], bytes[5]]) as usize;
                declared == 0 || declared <= bytes.len()
            }
        }
        _ => true,
    }
}

/// Validate `bytes` as a complete raster image and return its sniffed MIME.
///
/// A bare MIME guess is not enough to admit bytes to the shared photo store or
/// to advertise an attachment: require a recognised magic AND structural
/// completeness (the same rule the `SetUserPhoto` write path uses), so a
/// non-image payload can never be served as a fake JPEG.
pub(crate) fn validated_image_mime(bytes: &[u8]) -> Option<&'static str> {
    detect_image_mime(bytes).filter(|_| validate_image_structure(bytes))
}

/// Whether a JPEG header carries a Start-Of-Frame marker (SOF0..SOF15 minus
/// the non-SOF C4/C8/CC codes) before the scan data begins.
fn has_jpeg_sof(bytes: &[u8]) -> bool {
    let mut i = 2; // skip SOI
    while i + 3 < bytes.len() {
        if bytes[i] != 0xFF {
            i += 1;
            continue;
        }
        let marker = bytes[i + 1];
        // 0xFF is a fill byte; TEM / RSTn are standalone (no length field).
        if marker == 0xFF || marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            i += 1;
            continue;
        }
        if (0xC0..=0xCF).contains(&marker) && !matches!(marker, 0xC4 | 0xC8 | 0xCC) {
            return true;
        }
        // SOS (0xDA) / EOI (0xD9) before any SOF means the header is malformed.
        if marker == 0xDA || marker == 0xD9 {
            return false;
        }
        let len = u16::from_be_bytes([bytes[i + 2], bytes[i + 3]]) as usize;
        if len < 2 {
            return false;
        }
        i += 2 + len;
    }
    false
}

/// Resolve a contact photo for `email` from the configured contacts backend.
///
/// EWS `GetUserPhoto` calls this on a store miss (AUDIT.MD §28) so a photo set
/// on a contact surfaces as that address's photo in Outlook without a separate
/// upload.
///
/// The result is TRI-STATE, because the caller must never answer "this address
/// has no photo" for a backend outage (the client caches that answer):
///
/// * `Ok(Some(photo))` — a photo was resolved;
/// * `Ok(None)` — no backend is configured, or every configured backend
///   answered and none holds a photo for the address;
/// * `Err(..)` — a lookup, transport, status or decoding failure.
///
/// The JMAP blob is fetched through the CAPPED streaming download so a hostile
/// or misconfigured contact cannot make one lookup buffer an unbounded blob;
/// CardDAV photos (inline base64 in the vCard) get the same ceiling before the
/// base64 is decoded.
pub async fn resolve_contact_photo(
    state: &crate::models::AppState,
    username: &str,
    password: &str,
    email: &str,
) -> anyhow::Result<Option<(Vec<u8>, String)>> {
    let target = crate::util::normalize_email(email);
    if target.is_empty() {
        return Ok(None);
    }
    let secret = secrecy::SecretString::from(password.to_string());
    let cap = contact_photo_cap(&state.cfg);
    let mut failure: Option<anyhow::Error> = None;
    // Malformed inline data is a backend DATA error, not a cacheable "no
    // photo" (the caller must not answer HasChanged=false for it): remember
    // it, keep scanning (another matching contact may hold a valid photo) and
    // surface it when nothing valid is found.
    let mut decode_failure: Option<anyhow::Error> = None;

    if let Some(jmap) = state.jmap_client.as_ref() {
        match jmap_contact_photo(jmap, username, &secret, target.as_ref(), cap).await {
            Ok(Some(photo)) => return Ok(Some(photo)),
            Ok(None) => {}
            Err(e) => {
                tracing::warn!(target: "contacts", error = %e, "JMAP contact photo lookup failed");
                failure = Some(e);
            }
        }
    }

    if let Some(carddav) = state.carddav_client.as_ref() {
        match carddav.list_contacts(username, password, None).await {
            Ok((contacts, _)) => {
                for c in contacts {
                    let Ok(v) = crate::vcard::parse_vcard_from_data(&c.vcard) else {
                        continue;
                    };
                    if !v
                        .emails()
                        .iter()
                        .any(|e| crate::util::normalize_email(e).eq_ignore_ascii_case(&target))
                    {
                        continue;
                    }
                    if let Some(photo) = v.photo() {
                        match classify_carddav_photo(photo, cap) {
                            CarddavPhoto::Found(bytes, mime) => return Ok(Some((bytes, mime))),
                            CarddavPhoto::Skip(reason) => {
                                tracing::warn!(target: "contacts", cap, "{reason}");
                            }
                            CarddavPhoto::Malformed => {
                                decode_failure.get_or_insert_with(|| {
                                    anyhow!("CardDAV contact photo for {target} is not decodable")
                                });
                            }
                        }
                    }
                }
            }
            Err(e) => {
                tracing::warn!(target: "contacts", error = %e, "CardDAV contact list for photo lookup failed");
                failure = Some(e);
            }
        }
    }

    match failure.or(decode_failure) {
        Some(e) => Err(e),
        None => Ok(None),
    }
}

/// The JMAP half of [`resolve_contact_photo`]: `Ok(None)` means the server
/// advertises no contacts capability or no matching card holds a photo;
/// `Err` means the lookup itself failed (an outage must not read as "no
/// photo", because the client caches that answer).
async fn jmap_contact_photo(
    jmap: &crate::jmap::JmapClient,
    username: &str,
    secret: &secrecy::SecretString,
    target: &str,
    cap: usize,
) -> anyhow::Result<Option<(Vec<u8>, String)>> {
    // Gate on the advertised capability exactly as `jmap_contacts_backend`
    // does: a server without RFC 9610 has no contacts account, and asking for
    // one would fail every lookup even when CardDAV holds the photo.
    if !jmap.contacts_capability(username, secret).await? {
        return Ok(None);
    }
    let account_id = jmap.get_contacts_account_id(username, secret).await?;
    let (cards, _) = jmap.list_contact_cards(username, secret).await?;
    let mut failure: Option<anyhow::Error> = None;
    // A blob that downloads but is not a complete image is a backend DATA
    // error: remember it and keep scanning rather than answering "no photo".
    let mut decode_failure: Option<anyhow::Error> = None;
    for card in cards {
        if !jscard_has_email(&card.card, target) {
            continue;
        }
        let Some(blob) = photo_blob_id(&card.card) else {
            continue;
        };
        match jmap
            .download_blob_capped(&account_id, &blob, username, secret, cap)
            .await
        {
            Ok((bytes, _declared)) if !bytes.is_empty() => {
                // Serve only a complete image: a blob that is not one is a
                // backend DATA error (never a cacheable "no photo"), and the
                // scan must keep looking for a valid photo on a later card.
                if let Some(mime) = validated_image_mime(&bytes) {
                    return Ok(Some((bytes, mime.to_string())));
                }
                tracing::warn!(
                    target: "contacts",
                    card_id = %card.id,
                    "contact photo blob is not a decodable image; skipped"
                );
                decode_failure.get_or_insert_with(|| {
                    anyhow!("contact photo blob for {target} is not a valid image")
                });
            }
            Ok(_) => {}
            // An oversized blob is a deliberate "not served" answer, not a
            // backend failure: keep scanning and do not mark the lookup failed
            // (a failure would turn "photo too large" into a retryable 503).
            Err(e) if crate::jmap::is_blob_too_large(&e) => {
                tracing::debug!(
                    target: "contacts",
                    card_id = %card.id,
                    error = %e,
                    "contact photo exceeds the attachment ceiling; treated as absent"
                );
            }
            // Keep scanning the remaining matching cards, but remember the
            // failure so a partial outage is not reported as "no photo".
            Err(e) => {
                tracing::warn!(target: "contacts", error = %e, "contact photo blob download failed");
                failure = Some(e);
            }
        }
    }
    match failure.or(decode_failure) {
        Some(e) => Err(e),
        None => Ok(None),
    }
}

/// Outcome of classifying one CardDAV inline photo value.
pub(crate) enum CarddavPhoto {
    /// A decodable photo within the size ceiling.
    Found(Vec<u8>, String),
    /// Intentionally not served (oversized, or a remote reference): the caller
    /// treats the address as having no photo.
    Skip(&'static str),
    /// Inline data that claims to be a photo but does not decode: a backend
    /// DATA error the caller must not cache as "no photo".
    Malformed,
}

/// Classify one CardDAV photo value against the attachment ceiling.
///
/// The ceiling is checked BEFORE the base64 is decoded so a hostile value
/// cannot allocate an unbounded buffer. A remote-photo REFERENCE is
/// intentionally unsupported (RFC 6352 allows a URI) and stays a skip.
pub(crate) fn classify_carddav_photo(photo: &str, cap: usize) -> CarddavPhoto {
    if base64_payload_exceeds(photo, cap) {
        return CarddavPhoto::Skip(
            "CardDAV contact photo exceeds the attachment ceiling; treated as absent",
        );
    }
    if photo.starts_with("http://") || photo.starts_with("https://") {
        return CarddavPhoto::Skip(
            "CardDAV contact photo is a remote reference; treated as absent",
        );
    }
    match decode_photo_data_capped(photo, cap) {
        // A zero-byte inline image is not a photo: caching it would read as an
        // explicit "photo cleared" and stop a later repaired photo from ever
        // being consulted.
        Some((bytes, _)) if bytes.is_empty() => CarddavPhoto::Malformed,
        // The decoded bytes must actually be a complete image: a `PHOTO` value
        // whose base64 decodes to non-image data would otherwise be `Found`,
        // seeded into the shared photo store, and served forever — even after
        // the contact's real photo is repaired.
        Some((bytes, _)) => match validated_image_mime(&bytes) {
            Some(mime) => CarddavPhoto::Found(bytes, mime.to_string()),
            None => CarddavPhoto::Malformed,
        },
        None => CarddavPhoto::Malformed,
    }
}

/// Whether the base64 payload of `raw` — an optional `data:` URI wrapper and
/// the `=` padding excluded — decodes to MORE than `limit` bytes.
///
/// The estimate is the RFC 4648 §4 decoded length rounded down: `n` payload
/// characters (a multiple of 4 once padding is counted) decode to
/// `n / 4 * 3` bytes, so a photo whose decoded size is exactly at the ceiling
/// is never rejected by the pre-check.
pub(crate) fn base64_payload_exceeds(raw: &str, limit: usize) -> bool {
    let payload = match raw.split_once(',') {
        Some((meta, rest)) if meta.starts_with("data:") => rest,
        _ => raw,
    };
    let n = payload
        .bytes()
        .filter(|b| !b.is_ascii_whitespace() && *b != b'=')
        .count();
    n / 4 * 3 + (n % 4) * 3 / 4 > limit
}

impl VcardPhotoClear for Vcard {
    fn with_photo_cleared(&self) -> String {
        let mut v = self.clone();
        v.properties.retain(|p| !matches!(p, Property::Photo(_)));
        v.to_string()
    }
}

/// Normalisation applied to a semantic leaf before round-trip comparison.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LeafNorm {
    Exact,
    Lower,
}

/// Fail-closed round-trip check for a JMAP `ContactCard/set` write.
///
/// Stalwart (RFC 9610 is newer than its implementation) silently DROPS any
/// property it does not recognise, so a create/update can answer success while
/// the stored card is missing fields the client sent (AUDIT.MD §29). Re-read
/// the stored card and require every semantic value the gateway sent to be
/// present; structural re-keying / array reordering is tolerated, a dropped
/// value is not.
fn verify_contact_round_trip(
    sent: &serde_json::Value,
    stored: &serde_json::Value,
) -> anyhow::Result<()> {
    // Scalar properties: compare the whole value. A key that is PRESENT with an
    // explicit null (the full-replacement shape clears a field the client
    // removed) must be verified too, or a backend that keeps the old value
    // leaves the client and backend disagreeing.
    for key in ["note"] {
        let Some(sent_val) = sent.get(key) else {
            continue;
        };
        let got = stored.get(key).and_then(|v| v.as_str()).unwrap_or("");
        if sent_val.is_null() {
            if !got.trim().is_empty() {
                anyhow::bail!("JMAP ContactCard write kept `{key}` value {got:?} after a null-out");
            }
            continue;
        }
        let Some(want) = sent_val.as_str() else {
            continue;
        };
        if want.trim().is_empty() {
            continue;
        }
        if got.trim() != want.trim() {
            anyhow::bail!("JMAP ContactCard write dropped `{key}`: sent {want:?}, stored {got:?}");
        }
    }

    // The formatted name is `name/full` (RFC 9553 §2.2.1). A removed name
    // (an explicit `name` null) must leave no full name behind.
    let want_full = sent
        .get("name")
        .and_then(|n| n.get("full"))
        .and_then(|v| v.as_str())
        .or_else(|| sent.get("fullName").and_then(|v| v.as_str()))
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let got_full = stored
        .get("name")
        .and_then(|n| n.get("full"))
        .and_then(|v| v.as_str())
        .or_else(|| stored.get("fullName").and_then(|v| v.as_str()))
        .unwrap_or("");
    match want_full {
        Some(want) => {
            if got_full.trim() != want {
                anyhow::bail!(
                    "JMAP ContactCard write dropped the full name: sent {want:?}, stored {got_full:?}"
                );
            }
        }
        None => {
            if !got_full.trim().is_empty() {
                anyhow::bail!(
                    "JMAP ContactCard write kept the full name {got_full:?} after it was removed"
                );
            }
        }
    }

    // Container properties: (property, leaf key(s), normalisation).
    // `addresses` is verified as RECORDS below (a per-leaf set would pass a
    // read-back that swapped two addresses' fields).
    let checks: &[(&str, &[&str], LeafNorm)] = &[
        ("emails", &["address"], LeafNorm::Lower),
        ("organizations", &["name", "units"], LeafNorm::Exact),
        ("titles", &["name"], LeafNorm::Exact),
        ("nicknames", &["name"], LeafNorm::Exact),
        ("onlineServices", &["uri"], LeafNorm::Exact),
    ];
    for (prop, keys, mode) in checks {
        let Some(want_val) = sent.get(*prop) else {
            continue;
        };
        if want_val.is_null() {
            // An explicit null-out (a removal) must actually clear the stored
            // property: a backend that keeps the old value would leave the
            // client and the backend disagreeing after the client removed the
            // last entry.
            let got = contact_leaves(
                stored.get(*prop).unwrap_or(&serde_json::Value::Null),
                keys,
                *mode,
            );
            if !got.is_empty() {
                anyhow::bail!(
                    "JMAP ContactCard write kept `{prop}` value(s) {got:?} after a null-out"
                );
            }
            continue;
        }
        let want = contact_leaves(want_val, keys, *mode);
        if want.is_empty() {
            continue;
        }
        let got = contact_leaves(
            stored.get(*prop).unwrap_or(&serde_json::Value::Null),
            keys,
            *mode,
        );
        for w in &want {
            if !got.iter().any(|g| g == w) {
                anyhow::bail!(
                    "JMAP ContactCard write dropped `{prop}` value {w:?} (stored {got:?}); \
                     the backend silently discards unknown properties"
                );
            }
        }
    }

    // Media: the `blobId` the client sent is NOT comparable — Stalwart embeds
    // the photo in the stored vCard and re-derives a contact-scoped id on
    // read, so the upload id never comes back (the bytes are compared
    // separately by `verify_contact_photo_round_trip`). What this checks is
    // that a photo of the same KIND survived, and that a removal cleared it.
    if let Some(sent_media) = sent.get("media") {
        let got = media_kinds(stored.get("media").unwrap_or(&serde_json::Value::Null));
        if sent_media.is_null() {
            if !got.is_empty() {
                anyhow::bail!("JMAP ContactCard write kept media {got:?} after a null-out");
            }
        } else {
            for want in media_kinds(sent_media) {
                if !got.contains(&want) {
                    anyhow::bail!(
                        "JMAP ContactCard write dropped the `{want}` media entry (stored {got:?})"
                    );
                }
            }
        }
    }

    // Addresses: a per-leaf set would accept a read-back that swapped two
    // addresses' cities (both strings survive the set membership test).
    // Compare each address as a RECORD — effective contexts + street component
    // roles + the scalar fields — so a swap is caught while map re-keying
    // (a0/a1, s0/s1) still passes because the fields stay grouped.
    if let Some(sent_addrs) = sent.get("addresses") {
        let got =
            contact_address_records(stored.get("addresses").unwrap_or(&serde_json::Value::Null));
        if sent_addrs.is_null() {
            if !got.is_empty() {
                anyhow::bail!(
                    "JMAP ContactCard write kept `addresses` record(s) {got:?} after a null-out"
                );
            }
        } else {
            for want in contact_address_records(sent_addrs) {
                if !got.contains(&want) {
                    anyhow::bail!(
                        "JMAP ContactCard write dropped or re-grouped an `addresses` record \
                         {want:?} (stored {got:?}); a per-field check would accept a swap"
                    );
                }
            }
        }
    }

    // Phones: the NUMBER alone is not the entry's identity — `features` carries
    // the role (cell / fax / pager / voice) and `contexts` the home/work split.
    // Comparing digits alone would pass a card whose mobile number came back as
    // a fax or home number. Compare the number together with its effective
    // features and contexts, tolerating map re-keying, punctuation changes and
    // backend-added extra features/contexts.
    if let Some(sent_phones) = sent.get("phones") {
        let got = contact_phone_entries(stored.get("phones").unwrap_or(&serde_json::Value::Null));
        if sent_phones.is_null() {
            if !got.is_empty() {
                anyhow::bail!(
                    "JMAP ContactCard write kept `phones` value(s) {:?} after a null-out",
                    got.iter().map(|(n, _, _)| n).collect::<Vec<_>>()
                );
            }
        } else {
            // Features the EAS renderer BRANCHES on: `cell` → Mobile,
            // `fax` → (Home)Fax, `pager` → Pager, and a `home` context → the
            // Home slots. A backend that ADDS one of these moves the number to
            // a different slot, so they must match EXACTLY; any other extra
            // feature/context does not change the rendered slot and is
            // tolerated.
            const ROLE_FEATURES: [&str; 3] = ["cell", "fax", "pager"];
            let adds_role =
                |features: &[String],
                 contexts: &[String],
                 want: &(String, Vec<String>, Vec<String>)| {
                    ROLE_FEATURES
                        .iter()
                        .any(|f| features.iter().any(|s| s == f) && !want.1.iter().any(|s| s == f))
                        || (contexts.iter().any(|s| s == "home")
                            && !want.2.iter().any(|s| s == "home"))
                };
            for want in contact_phone_entries(sent_phones) {
                let preserved = got.iter().any(|(number, features, contexts)| {
                    *number == want.0
                        && want.1.iter().all(|f| features.contains(f))
                        && want.2.iter().all(|c| contexts.contains(c))
                        && !adds_role(features, contexts, &want)
                });
                if !preserved {
                    anyhow::bail!(
                        "JMAP ContactCard write dropped or re-roled phone {want:?} (stored {got:?})"
                    );
                }
            }
        }
    }

    // Anniversaries: the `kind` (birth/wedding/...) is part of the entry's
    // identity, so a backend that exchanges two dates still round-trips every
    // *value* and a date-only check would pass a card whose birthday became
    // the wedding date.
    if let Some(sent_ann) = sent.get("anniversaries") {
        let got = contact_anniversary_pairs(
            stored
                .get("anniversaries")
                .unwrap_or(&serde_json::Value::Null),
        );
        if sent_ann.is_null() {
            if !got.is_empty() {
                anyhow::bail!(
                    "JMAP ContactCard write kept `anniversaries` entry {got:?} after a null-out"
                );
            }
        } else {
            let want = contact_anniversary_pairs(sent_ann);
            for w in &want {
                if !got.contains(w) {
                    anyhow::bail!(
                        "JMAP ContactCard write dropped `anniversaries` entry {w:?} \
                         (stored {got:?}); the backend silently discards or rewrites \
                         unknown properties"
                    );
                }
            }
        }
    }

    // personalInfo: `kind` selects the EAS field (Spouse / Child / ...), so a
    // backend that exchanges two kinds still round-trips every *value* and a
    // value-only check would pass a card whose spouse became the child.
    if let Some(sent_pi) = sent.get("personalInfo") {
        let got = contact_kind_value_pairs(
            stored
                .get("personalInfo")
                .unwrap_or(&serde_json::Value::Null),
        );
        if sent_pi.is_null() {
            if !got.is_empty() {
                anyhow::bail!(
                    "JMAP ContactCard write kept `personalInfo` entry {got:?} after a null-out"
                );
            }
        } else {
            let want = contact_kind_value_pairs(sent_pi);
            for w in &want {
                if !got.contains(w) {
                    anyhow::bail!(
                        "JMAP ContactCard write dropped `personalInfo` entry {w:?} \
                         (stored {got:?}); the backend silently discards or rewrites \
                         unknown properties"
                    );
                }
            }
        }
    }

    // FileAs: JSContact has no built-in field, so the producer stores it as a
    // `file-as:` keyword (a native property Stalwart persists). Compare
    // through the SAME reader the sync path uses (it also accepts the legacy
    // extension encoding), so a backend that normalises the storage form
    // still passes. A REMOVED FileAs (the replacement carries no value) must
    // be verified absent too, or the client's clear silently did not happen.
    let want_file_as = crate::jscard::jscard_file_as(sent)
        .map(|fa| fa.trim().to_string())
        .filter(|s| !s.is_empty());
    let got_file_as = crate::jscard::jscard_file_as(stored).unwrap_or_default();
    match want_file_as {
        Some(want) => {
            if got_file_as.trim() != want {
                anyhow::bail!(
                    "JMAP ContactCard write dropped `fileAs`: sent {want:?}, stored {got_file_as:?}"
                );
            }
        }
        None => {
            if !got_file_as.trim().is_empty() {
                anyhow::bail!(
                    "JMAP ContactCard write kept `fileAs` {got_file_as:?} after it was removed"
                );
            }
        }
    }

    // Structured name: a component's `kind` is part of its identity, so a
    // backend that swaps `given`/`surname` still round-trips every *value*
    // and a value-only check would pass a name whose roles changed.
    if let Some(sent_name) = sent.get("name") {
        let got = contact_name_components(stored.get("name").unwrap_or(&serde_json::Value::Null));
        if sent_name.is_null() {
            if !got.is_empty() {
                anyhow::bail!(
                    "JMAP ContactCard write kept name component(s) {got:?} after a null-out"
                );
            }
        } else {
            let want = contact_name_components(sent_name);
            for w in &want {
                if !got.contains(w) {
                    anyhow::bail!(
                        "JMAP ContactCard write dropped name component {w:?} (stored {got:?}); \
                         the backend silently discards or rewrites unknown properties"
                    );
                }
            }
        }
    }
    Ok(())
}

/// Verify that the photo the client sent is the photo the backend stored.
///
/// The `blobId` cannot be compared: Stalwart embeds the photo in the stored
/// vCard and re-derives a contact-scoped id (a hash of the bytes) on read, so
/// the upload id never comes back — comparing ids failed EVERY create with a
/// photo and rolled the contact back. Download the stored blob (bounded) and
/// compare the bytes instead.
async fn verify_contact_photo_round_trip(
    jmap: &crate::jmap::JmapClient,
    username: &str,
    secret: &secrecy::SecretString,
    sent_blob_id: &str,
    sent: &[u8],
    stored: &serde_json::Value,
) -> anyhow::Result<()> {
    let Some(blob_id) = photo_blob_id(stored) else {
        anyhow::bail!("JMAP ContactCard write dropped the contact photo");
    };
    // The backend handed back the very blob that was uploaded: nothing to
    // download.
    if blob_id == sent_blob_id {
        return Ok(());
    }
    let account = jmap.get_contacts_account_id(username, secret).await?;
    // One byte of slack: a stored blob that is LARGER than what was sent is a
    // different image, and the capped download reports that as an error.
    let (bytes, _mime) = jmap
        .download_blob_capped(
            &account,
            &blob_id,
            username,
            secret,
            sent.len().saturating_add(1),
        )
        .await
        .with_context(|| format!("reading back the stored contact photo {blob_id}"))?;
    if bytes != sent {
        anyhow::bail!(
            "JMAP ContactCard write stored a different photo ({} bytes sent, {} stored)",
            sent.len(),
            bytes.len()
        );
    }
    Ok(())
}

/// `(digits, features, contexts)` triples of a JSContact `phones` map (or the
/// tolerated array form), order-independent and map-key-independent.
///
/// `features` are the names whose value is `true` (cell/voice/fax/...), sorted;
/// `contexts` are the sorted context strings (private/work/...). Extra stored
/// features/contexts are allowed — a backend may add one the client did not
/// send — but the ones the client sent must survive.
fn contact_phone_entries(v: &serde_json::Value) -> Vec<(String, Vec<String>, Vec<String>)> {
    let entry = |item: &serde_json::Value| -> Option<(String, Vec<String>, Vec<String>)> {
        let number = item.get("number")?.as_str()?.trim();
        let digits: String = number.chars().filter(char::is_ascii_digit).collect();
        if digits.is_empty() {
            return None;
        }
        // Punctuation and spacing are formatting; a LEADING `+` is not — it
        // makes the number international, so a backend that drops it changed
        // the value and must fail the guard.
        let digits = if number.starts_with('+') {
            format!("+{digits}")
        } else {
            digits
        };
        let mut features: Vec<String> = item
            .get("features")
            .and_then(|f| f.as_object())
            .map(|f| {
                f.iter()
                    .filter(|(_, enabled)| enabled.as_bool() == Some(true))
                    .map(|(name, _)| name.clone())
                    .collect()
            })
            .unwrap_or_default();
        features.sort_unstable();
        // The gateway WRITES `contexts` as a JSContact map (`{"home":true}`),
        // so the verifier must read the enabled KEYS of that map — reading only
        // the array form compared empty-vs-empty and accepted a backend that
        // dropped `home` (which re-renders the number in the wrong slot). Both
        // forms are accepted so a card that uses the array form still verifies.
        let mut contexts: Vec<String> = match item.get("contexts") {
            Some(serde_json::Value::Object(m)) => m
                .iter()
                .filter(|(_, on)| on.as_bool() == Some(true))
                .map(|(k, _)| k.clone())
                .collect(),
            Some(serde_json::Value::Array(a)) => a
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect(),
            _ => Vec::new(),
        };
        contexts.sort_unstable();
        Some((digits, features, contexts))
    };
    match v {
        serde_json::Value::Object(map) => map.values().filter_map(entry).collect(),
        serde_json::Value::Array(items) => items.iter().filter_map(entry).collect(),
        _ => Vec::new(),
    }
}

/// `(kind, value)` pairs of a JSContact `name.components` array, trimmed,
/// order-independent and map-key-independent. Extra stored components are
/// allowed (a backend may add, e.g., a `credential` the client did not send).
fn contact_name_components(v: &serde_json::Value) -> Vec<(String, String)> {
    let empty = Vec::new();
    let comps = v
        .get("components")
        .and_then(|c| c.as_array())
        .unwrap_or(&empty);
    comps
        .iter()
        .filter_map(|comp| {
            let value = comp.get("value")?.as_str()?.trim();
            if value.is_empty() {
                return None;
            }
            let kind = comp.get("kind").and_then(|k| k.as_str()).unwrap_or("");
            Some((kind.to_string(), value.to_string()))
        })
        .collect()
}

/// `(kind, date)` pairs of a JSContact `anniversaries` map (RFC 9555: a map
/// keyed by an arbitrary id, each entry carrying its own `kind`), trimmed,
/// order-independent and map-key-independent. An array form is tolerated.
/// Extra stored entries are allowed (a backend may add one the client did not
/// send).
fn contact_anniversary_pairs(v: &serde_json::Value) -> Vec<(String, String)> {
    let entry = |item: &serde_json::Value| -> Option<(String, String)> {
        let date = match item.get("date")? {
            serde_json::Value::Object(o)
                if o.get("@type").and_then(|t| t.as_str()) == Some("PartialDate") =>
            {
                partial_date_key(o)
            }
            other => other.as_str()?.trim().to_string(),
        };
        if date.is_empty() {
            return None;
        }
        let kind = item.get("kind").and_then(|k| k.as_str()).unwrap_or("");
        Some((kind.to_string(), date))
    };
    match v {
        serde_json::Value::Object(map) => map.values().filter_map(entry).collect(),
        serde_json::Value::Array(items) => items.iter().filter_map(entry).collect(),
        _ => Vec::new(),
    }
}

/// `(kind, value)` pairs of a JSContact `personalInfo` (RFC 9553 §1.4.8),
/// trimmed, order-independent and map-key-independent.
fn contact_kind_value_pairs(v: &serde_json::Value) -> Vec<(String, String)> {
    let entry = |item: &serde_json::Value| -> Option<(String, String)> {
        let value = item.get("value")?.as_str()?.trim();
        if value.is_empty() {
            return None;
        }
        let kind = item.get("kind").and_then(|k| k.as_str()).unwrap_or("");
        Some((kind.to_string(), value.to_string()))
    };
    match v {
        serde_json::Value::Object(map) => map.values().filter_map(entry).collect(),
        serde_json::Value::Array(items) => items.iter().filter_map(entry).collect(),
        _ => Vec::new(),
    }
}

/// One address as a TYPED record: every field is kept SEPARATE so a delimiter
/// that one value happens to contain can never make two DISTINCT addresses
/// compare equal (a joined string could: locality `A region=B`/region `C` and
/// locality `A`/region `B region=C` render identically). Map keys are dropped
/// so a re-keyed card still matches.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct AddressRecord {
    contexts: Vec<String>,
    street: Vec<(String, String)>,
    locality: String,
    region: String,
    post_code: String,
    country: String,
}

/// Canonical, order-independent identity of each address RECORD in a JSCard
/// `addresses` map: its effective contexts, its street component (kind, value)
/// pairs, and the scalar locality/region/postCode/country.
///
/// Map keys (`a0`, `a1`, street `s0`…) are ignored so a backend that re-keys
/// entries still matches, while a read-back that swaps fields BETWEEN
/// addresses produces a different record set and is rejected.
fn contact_address_records(v: &serde_json::Value) -> Vec<AddressRecord> {
    let Some(map) = v.as_object() else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(map.len());
    for addr in map.values() {
        let mut contexts: Vec<String> = addr
            .get("contexts")
            .and_then(|c| c.as_object())
            .map(|m| {
                m.iter()
                    .filter(|(_, on)| on.as_bool() == Some(true))
                    .map(|(k, _)| k.clone())
                    .collect()
            })
            .unwrap_or_default();
        contexts.sort_unstable();
        let mut street: Vec<(String, String)> = addr
            .get("street")
            .and_then(|s| s.as_object())
            .map(|m| {
                m.values()
                    .filter_map(|comp| {
                        let kind = comp.get("kind").and_then(|k| k.as_str())?;
                        let value = comp.get("value").and_then(|x| x.as_str())?.trim();
                        (!value.is_empty()).then(|| (kind.to_string(), value.to_string()))
                    })
                    .collect()
            })
            .unwrap_or_default();
        street.sort_unstable();
        let field = |k: &str| {
            addr.get(k)
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim()
                .to_string()
        };
        let record = AddressRecord {
            contexts,
            street,
            locality: field("locality"),
            region: field("region"),
            post_code: field("postCode"),
            country: field("country"),
        };
        let has_content = !record.contexts.is_empty()
            || !record.street.is_empty()
            || !record.locality.is_empty()
            || !record.region.is_empty()
            || !record.post_code.is_empty()
            || !record.country.is_empty();
        if has_content {
            out.push(record);
        }
    }
    // Order-independent so a backend that REORDERS the address map still
    // matches (the map key order is not part of an address's identity).
    out.sort_unstable();
    out
}

/// The `kind` of every JSContact `media` entry (map or array form), sorted and
/// de-duplicated. Scoped to the media value on purpose: a generic leaf scan
/// for `kind` would also collect the structured-name components' kinds.
fn media_kinds(v: &serde_json::Value) -> Vec<String> {
    let entries: Vec<&serde_json::Value> = match v {
        serde_json::Value::Object(o) => o.values().collect(),
        serde_json::Value::Array(a) => a.iter().collect(),
        _ => Vec::new(),
    };
    let mut kinds: Vec<String> = entries
        .into_iter()
        .filter_map(|m| m.get("kind").and_then(|k| k.as_str()))
        .filter(|k| !k.is_empty())
        .map(str::to_string)
        .collect();
    kinds.sort();
    kinds.dedup();
    kinds
}

fn contact_leaves(v: &serde_json::Value, keys: &[&str], mode: LeafNorm) -> Vec<String> {
    let mut raw = Vec::new();
    collect_contact_leaves(v, keys, &mut raw);
    raw.into_iter()
        .map(|s| match mode {
            LeafNorm::Exact => s.trim().to_string(),
            LeafNorm::Lower => s.trim().to_ascii_lowercase(),
        })
        .filter(|s| !s.is_empty())
        .collect()
}

fn collect_contact_leaves(v: &serde_json::Value, keys: &[&str], out: &mut Vec<String>) {
    match v {
        serde_json::Value::Object(o) => {
            for (k, val) in o {
                if keys.contains(&k.as_str()) {
                    push_contact_strings(val, out);
                }
                collect_contact_leaves(val, keys, out);
            }
        }
        serde_json::Value::Array(a) => {
            for x in a {
                collect_contact_leaves(x, keys, out);
            }
        }
        _ => {}
    }
}

fn push_contact_strings(v: &serde_json::Value, out: &mut Vec<String>) {
    match v {
        serde_json::Value::String(s) => out.push(s.clone()),
        serde_json::Value::Array(a) => {
            for x in a {
                push_contact_strings(x, out);
            }
        }
        // A JSCalendar `PartialDate` (RFC 8984 §1.4.4) carries its value in
        // NUMERIC year/month/day fields, so the generic object arm below would
        // emit nothing and an anniversary the backend dropped would still
        // verify. Render the components as one canonical key.
        serde_json::Value::Object(o)
            if o.get("@type").and_then(|v| v.as_str()) == Some("PartialDate") =>
        {
            out.push(partial_date_key(o));
        }
        serde_json::Value::Object(o) => {
            for x in o.values() {
                push_contact_strings(x, out);
            }
        }
        _ => {}
    }
}

/// Canonical comparison key for a JSCalendar `PartialDate`: one dash-separated
/// triple with `-` for an absent component, so `1970-01-31` and `1970-01` never
/// collapse into the same key.
fn partial_date_key(o: &serde_json::Map<String, serde_json::Value>) -> String {
    let part = |name: &str| match o.get(name).and_then(|v| v.as_i64()) {
        Some(n) => n.to_string(),
        None => "-".to_string(),
    };
    format!("{}-{}-{}", part("year"), part("month"), part("day"))
}

// --------------------------------------------------------------------------
// HTML/XML escaping helpers (kept local to this module)
// --------------------------------------------------------------------------

/// xml_escape used above.
fn xml_escape(s: &str) -> String {
    crate::util::escape_xml_text(s).to_string()
}

// --------------------------------------------------------------------------
// Tests
// --------------------------------------------------------------------------

#[cfg(test)]
mod tests;

/// End-to-end tests for the shared JMAP Contacts (RFC 9610) read/write helpers
/// against an in-process stub JMAP server, covering the EWS/MAPI contact path
/// fixed by AUDIT3.MD #3.
#[cfg(test)]
pub(crate) mod contact_test_support;
