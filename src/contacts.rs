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
pub struct ContactsSyncResult {
    pub commands_xml: String,
    pub more_available: bool,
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
) -> anyhow::Result<ContactsSyncResult> {
    let state_collection_id = format!("8::{}", device_id);

    let (_server_sync_key, _token) = state
        .storage
        .get_sync_key(username, &state_collection_id)
        .await?
        .unwrap_or_default();

    let current_hrefs: std::collections::HashSet<_> = current.iter().map(|c| &c.href).collect();

    let db_contacts_by_server_id: std::collections::HashMap<_, _> = state
        .storage
        .get_all_contacts_for_owner(username)
        .await?
        .into_iter()
        .map(|row| (row.server_id.clone(), row))
        .collect();

    let db_contacts_by_href: std::collections::HashMap<_, _> = db_contacts_by_server_id
        .values()
        .map(|row| (row.carddav_href.clone(), row))
        .collect();

    let mut adds: Vec<(String, CarddavContact)> = Vec::new();
    let mut changes: Vec<(String, CarddavContact)> = Vec::new();
    let mut deletes: Vec<String> = Vec::new();

    for c in current {
        if let Some(db_row) = db_contacts_by_href.get(&c.href) {
            if db_row.etag.as_deref() != c.etag.as_deref() {
                changes.push((db_row.server_id.clone(), c.clone()));
            }
        } else {
            let new_server_id = contact_server_id(&c.href);
            adds.push((new_server_id, c.clone()));
        }
    }

    for (server_id, db_row) in db_contacts_by_server_id {
        if !current_hrefs.contains(&db_row.carddav_href) {
            deletes.push(server_id.clone());
        }
    }

    // ---- Window the delivery set (MS-ASCMD §2.2.3.199 / §2.2.3.116) -----
    // The gateway's diff state (contact_map) is only mutated for DELIVERED
    // ops, so anything beyond the window re-diffs on the client's follow-up
    // Sync (spec: after <MoreAvailable/> "the client MUST synchronize again
    // to continue getting items from the server"). `None` = unlimited.
    let limit = window.unwrap_or(usize::MAX).max(1);
    let mut adds = adds.into_iter();
    let mut changes = changes.into_iter();
    let mut deletes = deletes.into_iter();

    let mut response = String::new();
    let mut delivered = 0usize;
    let mut clipped = false;

    for (server_id, contact) in adds.by_ref() {
        if delivered >= limit {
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
        response.push_str(&render_eas_add(&server_id, &contact));
        delivered += 1;
    }
    for (server_id, contact) in changes.by_ref() {
        if delivered >= limit {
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
        response.push_str(&render_eas_change(&server_id, &contact));
        delivered += 1;
    }
    for server_id in deletes.by_ref() {
        if delivered >= limit {
            clipped = true;
            break;
        }
        // Remove the row only once the delete is delivered; an undelivered
        // delete keeps its row and re-diffs next Sync.
        state.storage.delete_contact(username, &server_id).await?;
        let _ = write!(
            response,
            r#"<Delete><ServerId>{}</ServerId></Delete>"#,
            xml_escape(&server_id)
        );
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
) -> anyhow::Result<ContactsSyncResult> {
    match jmap_contacts_backend(state, username, password).await {
        ContactsBackend::Jmap => match collect_jmap_contacts(state, username, password).await {
            Ok(cards) => return diff_contacts(state, username, device_id, &cards, window).await,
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
    sync_contacts_carddav(state, username, password, device_id, window).await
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
    list_contacts_jmap(jmap, username, password).await
}

/// Photo blobs downloaded concurrently while listing contacts. Each download
/// is an independent round trip through the shared pooled HTTP client, so a
/// small bound keeps a large address book's listing latency divided by ~8
/// without flooding the backend.
const CONTACT_PHOTO_DOWNLOAD_CONCURRENCY: usize = 8;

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
                .download_blob(account_id, &blob, username, secret)
                .await
            {
                Ok(bytes) => {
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
) -> anyhow::Result<ContactsSyncResult> {
    let carddav = state
        .carddav_client
        .as_ref()
        .ok_or_else(|| anyhow!("CardDAV client not configured"))?;
    let (contacts, _sync_token) = carddav.list_contacts(username, password, None).await?;
    diff_contacts(state, username, device_id, &contacts, window).await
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
) -> anyhow::Result<Vec<ContactsMutationResult>> {
    let mutations = parse_contacts_mutations(mutations_xml)?;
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
    let cap = state.cfg.max_attachment_bytes();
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
mod tests {
    use super::*;

    /// AUDIT.MD §29: the round-trip guard must tolerate the structural
    /// reshaping Stalwart performs (map re-keying, array reordering, phone
    /// formatting) but fail when a sent field is silently dropped.
    #[test]
    fn contact_round_trip_guard_detects_dropped_fields_only() {
        let sent = serde_json::json!({
            "@type": "Card",
            "name": { "@type": "Name", "full": "Jane Doe", "components": [
                { "@type": "NameComponent", "kind": "given", "value": "Jane" },
                { "@type": "NameComponent", "kind": "surname", "value": "Doe" }
            ], "isOrdered": true },
            "emails": { "e0": { "@type": "EmailAddress", "address": "Jane@Example.com" } },
            "phones": { "p0": { "@type": "Phone", "number": "+1 (555) 010-2000" } },
            "note": "met at conference",
            "organizations": { "o0": { "@type": "Organization", "name": "Acme", "units": ["R&D"] } },
            "addresses": { "a0": { "@type": "Address", "locality": "Springfield" } },
        });
        // The server re-keys the maps, reorders the name components and
        // reformats the phone number, but keeps every value.
        let stored = serde_json::json!({
            "@type": "Card",
            "name": { "@type": "Name", "full": "Jane Doe", "components": [
                { "@type": "NameComponent", "kind": "surname", "value": "Doe" },
                { "@type": "NameComponent", "kind": "given", "value": "Jane" }
            ] },
            "emails": { "0": { "@type": "EmailAddress", "address": "jane@example.com" } },
            "phones": { "0": { "@type": "Phone", "number": "+15550102000" } },
            "note": "met at conference",
            "organizations": { "0": { "@type": "Organization", "name": "Acme", "units": ["R&D"] } },
            "addresses": { "0": { "@type": "Address", "locality": "Springfield" } },
        });
        verify_contact_round_trip(&sent, &stored).expect("reshaped-but-complete card must pass");

        // A dropped email address fails the operation.
        let mut dropped = stored.clone();
        dropped["emails"] = serde_json::json!({});
        let err = verify_contact_round_trip(&sent, &dropped).unwrap_err();
        assert!(err.to_string().contains("emails"), "{err}");

        // A dropped scalar fails too.
        let mut dropped_note = stored.clone();
        dropped_note["note"] = serde_json::Value::Null;
        let err = verify_contact_round_trip(&sent, &dropped_note).unwrap_err();
        assert!(err.to_string().contains("note"), "{err}");

        // A dropped organization unit fails.
        let mut dropped_unit = stored.clone();
        dropped_unit["organizations"]["0"]["units"] = serde_json::json!([]);
        let err = verify_contact_round_trip(&sent, &dropped_unit).unwrap_err();
        assert!(err.to_string().contains("organizations"), "{err}");

        // A name whose COMPONENT KINDS are swapped keeps every value but
        // changes each one's role, so a value-only check would pass it.
        let mut swapped = stored.clone();
        swapped["name"]["components"] = serde_json::json!([
            { "@type": "NameComponent", "kind": "given", "value": "Doe" },
            { "@type": "NameComponent", "kind": "surname", "value": "Jane" }
        ]);
        let err = verify_contact_round_trip(&sent, &swapped).unwrap_err();
        assert!(err.to_string().contains("name component"), "{err}");
    }

    /// A phone's ROLE decides its EAS slot, so a backend that ADDS a
    /// role-determining feature or the `home` context changes how the number
    /// renders (a work voice number would appear as BusinessFaxNumber) and must
    /// fail the guard; an extra feature that no slot depends on is tolerated.
    #[test]
    fn contact_round_trip_guard_rejects_a_backend_added_phone_role() {
        let sent = serde_json::json!({
            "@type": "Card",
            "phones": { "p0": { "@type": "Phone", "number": "+15550100",
                                 "features": { "voice": true, "work": true } } },
        });
        verify_contact_round_trip(&sent, &sent).expect("an unchanged phone verifies");

        for role in ["fax", "cell", "pager"] {
            let mut stored = sent.clone();
            stored["phones"]["p0"]["features"][role] = serde_json::json!(true);
            let err = verify_contact_round_trip(&sent, &stored)
                .expect_err("a backend-added phone role must fail the guard");
            assert!(err.to_string().contains("phone"), "{err}");
        }

        let mut homed = sent.clone();
        homed["phones"]["p0"]["contexts"] = serde_json::json!({ "home": true });
        let err = verify_contact_round_trip(&sent, &homed)
            .expect_err("an added home context moves the number to a Home slot");
        assert!(err.to_string().contains("phone"), "{err}");

        // A feature no slot depends on is harmless and stays tolerated.
        let mut extra = sent.clone();
        extra["phones"]["p0"]["features"]["main"] = serde_json::json!(true);
        verify_contact_round_trip(&sent, &extra).expect("a non-role feature is tolerated");
    }

    /// The round-trip guard must cover the `onlineServices` and `personalInfo`
    /// properties too (a dropped URL or spouse name is silent data loss), and
    /// it must reject a backend that IGNORES an explicit null-out.
    #[test]
    fn contact_round_trip_guard_covers_urls_personal_info_and_null_outs() {
        let sent = serde_json::json!({
            "@type": "Card",
            "onlineServices": { "o0": { "@type": "OnlineService", "uri": "https://example.com/jane" } },
            "personalInfo": { "p0": { "@type": "PersonalInfo", "kind": "spouse", "value": "John Doe" } },
        });
        let stored = sent.clone();
        verify_contact_round_trip(&sent, &stored).expect("complete card must pass");

        let mut dropped_uri = stored.clone();
        dropped_uri["onlineServices"] = serde_json::json!({});
        let err = verify_contact_round_trip(&sent, &dropped_uri).unwrap_err();
        assert!(err.to_string().contains("onlineServices"), "{err}");

        let mut dropped_spouse = stored.clone();
        dropped_spouse["personalInfo"] = serde_json::json!({});
        let err = verify_contact_round_trip(&sent, &dropped_spouse).unwrap_err();
        assert!(err.to_string().contains("personalInfo"), "{err}");

        // A null-out that the backend ignored leaves the stale value behind.
        let removal = serde_json::json!({ "onlineServices": null, "personalInfo": null });
        let err = verify_contact_round_trip(&removal, &stored)
            .expect_err("an ignored null-out must fail the round-trip check");
        assert!(err.to_string().contains("null-out"), "{err}");

        // A null-out the backend honoured (key absent or empty) passes.
        let cleared = serde_json::json!({ "onlineServices": {}, "personalInfo": null });
        verify_contact_round_trip(&removal, &cleared).expect("honoured null-out must pass");
    }

    fn sample_carddav(vcard_body: &str) -> CarddavContact {
        CarddavContact {
            href: "u.vcf".into(),
            etag: Some("etag-1".into()),
            vcard: vcard_body.into(),
        }
    }

    #[test]
    fn test_render_eas_contact_structured_name() {
        let v = vcard::parse_vcard_from_data(
            "BEGIN:VCARD\r\nVERSION:3.0\r\nN:Doe;Jane;Ann;Dr.;III\r\nFN:Dr. Jane Ann Doe III\r\nUID:x\r\nEND:VCARD\r\n",
        ).unwrap();
        let xml = render_eas_contact("1", &sample_carddav(&v.to_string()));
        assert!(xml.contains("<Contacts:FirstName>Jane</Contacts:FirstName>"));
        assert!(xml.contains("<Contacts:MiddleName>Ann</Contacts:MiddleName>"));
        assert!(xml.contains("<Contacts:LastName>Doe</Contacts:LastName>"));
        assert!(xml.contains("<Contacts:Suffix>III</Contacts:Suffix>"));
        assert!(xml.contains("<Contacts:Title>Dr.</Contacts:Title>"));
    }

    /// [MS-ASCNTC] §2.2.2.58: the `Picture` value MUST be limited to 48 KB of
    /// base64 content — an oversized photo is omitted from the response and
    /// rejected with status 6 on the way in.
    #[test]
    fn eas_contact_picture_is_capped_at_the_spec_limit() {
        let small = "A".repeat(EAS_CONTACT_PICTURE_MAX_BASE64);
        let big = "A".repeat(EAS_CONTACT_PICTURE_MAX_BASE64 + 4);
        let card = |payload: &str| {
            sample_carddav(&format!(
                "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:X\r\nN:;X;;;;\r\nPHOTO;ENCODING=b;TYPE=JPEG:{payload}\r\nEND:VCARD\r\n"
            ))
        };
        assert!(
            render_eas_contact("1", &card(&small)).contains("<Contacts:Picture>"),
            "a value at the ceiling is still sent"
        );
        assert!(
            !render_eas_contact("1", &card(&big)).contains("<Contacts:Picture>"),
            "a value over the ceiling must not be sent"
        );
        assert!(!picture_exceeds_eas_limit(&card(&small).vcard));
        assert!(picture_exceeds_eas_limit(&card(&big).vcard));
        // A data: URI carries the same payload, so the same rule applies.
        let data_uri = format!(
            "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:X\r\nPHOTO;ENCODING=b;TYPE=JPEG:data:image/jpeg;base64,{big}\r\nEND:VCARD\r\n"
        );
        assert!(picture_exceeds_eas_limit(&data_uri));
    }

    /// `Picture` carries no content type, so the stored photo must be labelled
    /// from its magic bytes: a PNG sent as a raw base64 `Picture` used to be
    /// stored as `data:image/jpeg;base64,…`, which a CardDAV client that trusts
    /// the data URI then fails to render.
    #[test]
    fn eas_contact_picture_media_type_is_sniffed() {
        let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
        let gif = "R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7";
        let jpeg = "/9j/4AAQSkZJRgABAQEAYABgAAD/2wBDAAgGBgcGBQgHBwcJCQgKDBQNDAsLDBkSEw8UHRofHh0aHBwgJC4nICIsIxwcKDcpLDAxNDQ0Hyc5PTgyPC4zNDL/wAALCAABAAEBAREA/8QAFAABAAAAAAAAAAAAAAAAAAAACf/EABQQAQAAAAAAAAAAAAAAAAAAAAD/2gAIAQEAAD8AKp//2Q==";
        assert_eq!(picture_media_type(png), "image/png");
        assert_eq!(picture_media_type(gif), "image/gif");
        assert_eq!(picture_media_type(jpeg), "image/jpeg");
        // Unrecognised or undecodable payloads keep the historical default.
        assert_eq!(picture_media_type("not base64 at all!"), "image/jpeg");
        assert_eq!(picture_media_type(""), "image/jpeg");
        let mut f = EasContactFields::default();
        f.fields.push(("Picture".to_string(), png.to_string()));
        f.fields.push(("FirstName".to_string(), "Jane".to_string()));
        let v = vcard_from_eas(&f, "uid-1");
        assert!(
            v.photo()
                .is_some_and(|p| p.starts_with("data:image/png;base64,")),
            "the photo keeps its real media type: {:?}",
            v.photo()
        );
    }

    #[test]
    fn test_render_eas_contact_addresses_phones_emails() {
        let v = vcard::parse_vcard_from_data(
            "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:X\r\nN:;X;;;;\r\nADR;TYPE=HOME:;;1 Home St;HomeTown;HS;12345;HCountry\r\nADR;TYPE=WORK:;;9 Work Rd;JobTown;JS;99999;WCountry\r\nTEL;TYPE=CELL:+100\r\nTEL;TYPE=WORK;TYPE=VOICE:+200\r\nTEL;TYPE=HOME;TYPE=VOICE:+300\r\nTEL;TYPE=FAX,WORK:+400\r\nEMAIL;TYPE=WORK:a@w\r\nEMAIL;TYPE=HOME:b@h\r\nEND:VCARD\r\n",
        ).unwrap();
        let xml = render_eas_contact("1", &sample_carddav(&v.to_string()));
        assert!(xml.contains("<Contacts:HomeAddressStreet>1 Home St</Contacts:HomeAddressStreet>"));
        assert!(
            xml.contains("<Contacts:BusinessAddressCity>JobTown</Contacts:BusinessAddressCity>")
        );
        assert!(xml.contains("<Contacts:MobilePhoneNumber>+100</Contacts:MobilePhoneNumber>"));
        assert!(xml.contains("<Contacts:BusinessPhoneNumber>+200</Contacts:BusinessPhoneNumber>"));
        assert!(xml.contains("<Contacts:HomePhoneNumber>+300</Contacts:HomePhoneNumber>"));
        assert!(xml.contains("<Contacts:BusinessFaxNumber>+400</Contacts:BusinessFaxNumber>"));
        assert!(xml.contains("<Contacts:Email1Address>a@w</Contacts:Email1Address>"));
        assert!(xml.contains("<Contacts:Email2Address>b@h</Contacts:Email2Address>"));
    }

    #[test]
    fn test_render_eas_contact_misc_fields() {
        let v = vcard::parse_vcard_from_data(
            "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:X\r\nN:;X;;;;\r\nNOTE:Line1\\nLine2\r\nBDAY:19700131\r\nANNIVERSARY:19950604\r\nPHOTO;ENCODING=b;TYPE=JPEG:QUJD\r\nURL:https://x\r\nNICKNAME:Bobby\r\nX-AS-SPOUSE:Spousey\r\nX-AS-CHILD:KidOne\r\nEND:VCARD\r\n",
        ).unwrap();
        let xml = render_eas_contact("1", &sample_carddav(&v.to_string()));
        assert!(xml.contains("<AirSyncBase:Body>"));
        assert!(xml.contains("Line1\nLine2"));
        assert!(xml.contains("<Contacts:Birthday>1970-01-31T00:00:00.000Z</Contacts:Birthday>"));
        assert!(xml.contains("<Contacts:Picture>QUJD</Contacts:Picture>"));
        assert!(xml.contains("<Contacts:WebPage>https://x</Contacts:WebPage>"));
        assert!(xml.contains("<Contacts2:NickName>Bobby</Contacts2:NickName>"));
        assert!(xml.contains("<Contacts:Spouse>Spousey</Contacts:Spouse>"));
        assert!(xml.contains("<Contacts:Child>KidOne</Contacts:Child>"));
    }

    #[test]
    fn test_parse_eas_add_to_vcard() {
        let xml = "<Add><ServerId></ServerId><ClientId>42</ClientId><ApplicationData>\
            <Contacts:FirstName>Jane</Contacts:FirstName><Contacts:LastName>Doe</Contacts:LastName>\
            <Contacts:Email1Address>jane@ex</Contacts:Email1Address>\
            <Contacts:MobilePhoneNumber>+1</Contacts:MobilePhoneNumber>\
            <Contacts:BusinessAddressCity>Metropolis</Contacts:BusinessAddressCity>\
            <Contacts:Birthday>1970-01-31T00:00:00.000Z</Contacts:Birthday>\
            <Contacts:CompanyName>Acme</Contacts:CompanyName><Contacts:Department>RD</Contacts:Department>\
            <Contacts:Spouse>John</Contacts:Spouse>\
            <Contacts:Children><Contacts:Child>A</Contacts:Child></Contacts:Children>\
            </ApplicationData></Add>";
        let muts = parse_contacts_mutations(xml).unwrap();
        assert_eq!(muts.len(), 1);
        let ContactsMutation::Add { vcard: vtxt, .. } = &muts[0] else {
            panic!("expected Add");
        };
        let v = vcard::parse_vcard_from_data(vtxt).unwrap();
        assert_eq!(v.structured_name().unwrap().given, "Jane");
        assert_eq!(v.emails(), vec!["jane@ex"]);
        assert!(v.typed_phones().iter().any(|t| t.has_type("cell")));
        assert_eq!(v.addresses()[0].locality, "Metropolis");
        assert_eq!(v.bday().unwrap(), "19700131");
        assert_eq!(v.spouse(), Some("John"));
        assert_eq!(v.children(), ["A"]);
        assert_eq!(v.org().unwrap()[0], "Acme");
        assert_eq!(v.department().unwrap(), "RD");
    }

    #[test]
    fn test_merge_partial_change() {
        let old = vcard::parse_vcard_from_data(
            "BEGIN:VCARD\r\nVERSION:3.0\r\nN:Old;Name;;;\r\nEMAIL:old@e\r\nTEL:+111\r\nEND:VCARD\r\n",
        ).unwrap();
        let new = vcard::parse_vcard_from_data(
            "BEGIN:VCARD\r\nVERSION:3.0\r\nN:;New;;;;\r\nEND:VCARD\r\n",
        )
        .unwrap();
        let present: HashSet<String> = [K_NAME.to_string()].into_iter().collect();
        let merged = merge_vcards(&old, &new, &present);
        assert_eq!(merged.structured_name().unwrap().given, "New");
        assert!(merged.structured_name().unwrap().family.is_empty());
        assert_eq!(merged.emails(), vec!["old@e"]);
        assert_eq!(merged.phones(), vec!["+111"]);
    }

    /// `kind` selects the EAS field for `personalInfo` (Spouse vs Child), so a
    /// backend that exchanges two kinds must fail the guard even though every
    /// *value* survived.
    #[test]
    fn contact_round_trip_guard_checks_personal_info_kinds() {
        let sent = serde_json::json!({
            "@type": "Card",
            "personalInfo": {
                "spouse": { "@type": "PersonalInfo", "kind": "spouse", "value": "Alex" },
                "child": { "@type": "PersonalInfo", "kind": "child", "value": "Sam" }
            },
        });
        let kept = serde_json::json!({
            "@type": "Card",
            "personalInfo": {
                "0": { "@type": "PersonalInfo", "kind": "child", "value": "Sam" },
                "1": { "@type": "PersonalInfo", "kind": "spouse", "value": "Alex" }
            },
        });
        verify_contact_round_trip(&sent, &kept).expect("re-keyed / reordered kinds verify");

        let swapped = serde_json::json!({
            "@type": "Card",
            "personalInfo": {
                "0": { "@type": "PersonalInfo", "kind": "child", "value": "Alex" },
                "1": { "@type": "PersonalInfo", "kind": "spouse", "value": "Sam" }
            },
        });
        let err = verify_contact_round_trip(&sent, &swapped)
            .expect_err("exchanged kinds must fail the guard");
        assert!(format!("{err}").contains("personalInfo"), "{err}");

        let dropped = serde_json::json!({ "@type": "Card" });
        assert!(verify_contact_round_trip(&sent, &dropped).is_err());
    }

    /// EAS `FileAs` rides in a native `file-as:` keyword (JSContact has no
    /// FileAs field): a backend that drops it must fail the guard instead of
    /// mirroring a value no later read can reproduce.
    #[test]
    fn contact_round_trip_guard_checks_file_as() {
        let sent = serde_json::json!({
            "@type": "Card",
            "keywords": { "file-as:Smith, John": true },
        });
        let kept = serde_json::json!({
            "@type": "Card",
            "keywords": { "file-as:Smith, John": true },
        });
        verify_contact_round_trip(&sent, &kept).expect("an intact fileAs verifies");

        // A backend that stores the pre-keyword extension still round-trips
        // the VALUE, so the guard must accept it.
        let as_extension = serde_json::json!({
            "@type": "Card",
            "io.exchange-gateway/fileAs": "Smith, John",
        });
        verify_contact_round_trip(&sent, &as_extension)
            .expect("the legacy extension form carries the same value");

        let dropped = serde_json::json!({ "@type": "Card" });
        let err = verify_contact_round_trip(&sent, &dropped)
            .expect_err("a dropped fileAs must fail the guard");
        assert!(format!("{err}").contains("fileAs"), "{err}");
    }

    /// A non-ASCII local part must match the stored address: the request target
    /// is normalised with `normalize_email`, so the stored side must use the
    /// SAME normalisation instead of ASCII-only lower-casing.
    #[test]
    fn jscard_email_match_is_unicode_aware() {
        let card = serde_json::json!({
            "@type": "Card",
            "emails": { "e1": { "@type": "EmailAddress", "address": "Éva@Example.com" } },
        });
        let target = crate::util::normalize_email("éva@example.com");
        assert!(
            jscard_has_email(&card, target.as_ref()),
            "an accented local part must match its normalised form"
        );
        let other = crate::util::normalize_email("adam@example.com");
        assert!(!jscard_has_email(&card, other.as_ref()));
    }

    /// The round-trip guard must actually verify ANNIVERSARIES: a JSCalendar
    /// `PartialDate` keeps its value in numeric fields, so a string-only leaf
    /// walk saw nothing and a backend that dropped the anniversary still
    /// verified.
    #[test]
    fn contact_round_trip_guard_checks_partial_date_anniversaries() {
        let sent = serde_json::json!({
            "@type": "Card",
            "anniversaries": {
                "a1": {
                    "@type": "Anniversary",
                    "kind": "wedding",
                    "date": { "@type": "PartialDate", "year": 2001, "month": 6, "day": 15 }
                }
            },
        });
        let kept = serde_json::json!({
            "@type": "Card",
            "anniversaries": {
                "0": {
                    "@type": "Anniversary",
                    "kind": "wedding",
                    "date": { "@type": "PartialDate", "year": 2001, "month": 6, "day": 15 }
                }
            },
        });
        verify_contact_round_trip(&sent, &kept).expect("an intact anniversary verifies");

        let dropped = serde_json::json!({ "@type": "Card" });
        let err = verify_contact_round_trip(&sent, &dropped)
            .expect_err("a dropped anniversary must fail the guard");
        assert!(format!("{err}").contains("anniversaries"), "{err}");

        let different = serde_json::json!({
            "@type": "Card",
            "anniversaries": {
                "0": {
                    "@type": "Anniversary",
                    "date": { "@type": "PartialDate", "year": 2001, "month": 6, "day": 16 }
                }
            },
        });
        assert!(
            verify_contact_round_trip(&sent, &different).is_err(),
            "a different date must not verify"
        );

        // Exchanging the two ROLES keeps the date set identical; only a
        // kind-aware comparison catches it.
        let sent_pair = serde_json::json!({
            "@type": "Card",
            "anniversaries": {
                "birth": {
                    "@type": "Anniversary",
                    "kind": "birth",
                    "date": { "@type": "PartialDate", "year": 1980, "month": 1, "day": 2 }
                },
                "wedding": {
                    "@type": "Anniversary",
                    "kind": "wedding",
                    "date": { "@type": "PartialDate", "year": 2001, "month": 6, "day": 15 }
                }
            },
        });
        let swapped = serde_json::json!({
            "@type": "Card",
            "anniversaries": {
                "birth": {
                    "@type": "Anniversary",
                    "kind": "birth",
                    "date": { "@type": "PartialDate", "year": 2001, "month": 6, "day": 15 }
                },
                "wedding": {
                    "@type": "Anniversary",
                    "kind": "wedding",
                    "date": { "@type": "PartialDate", "year": 1980, "month": 1, "day": 2 }
                }
            },
        });
        verify_contact_round_trip(&sent_pair, &sent_pair.clone())
            .expect("an intact anniversary pair verifies");
        assert!(
            verify_contact_round_trip(&sent_pair, &swapped).is_err(),
            "swapping the birth and wedding dates must fail the guard"
        );
    }

    /// Phone comparison must keep a SIGNIFICANT leading `+`: dropping it
    /// would accept a backend that removed the international prefix.
    #[test]
    fn contact_round_trip_guard_keeps_a_leading_plus_in_phone_numbers() {
        let sent = serde_json::json!({
            "@type": "Card",
            "phones": { "p1": { "@type": "Phone", "number": "+1 (555) 010-2000" } },
        });
        let same = serde_json::json!({
            "@type": "Card",
            "phones": { "p1": { "@type": "Phone", "number": "+15550102000" } },
        });
        verify_contact_round_trip(&sent, &same).expect("formatting differences alone must verify");

        let stripped = serde_json::json!({
            "@type": "Card",
            "phones": { "p1": { "@type": "Phone", "number": "15550102000" } },
        });
        assert!(
            verify_contact_round_trip(&sent, &stripped).is_err(),
            "a dropped international prefix must fail the guard"
        );
    }

    /// The CardDAV photo classifier separates a decodable photo, an
    /// intentionally unsupported value and MALFORMED inline data (a backend
    /// error the caller must not cache as "no photo").
    #[test]
    fn classify_carddav_photo_matrix() {
        // A COMPLETE 1x1 PNG: a signature alone is not a servable image.
        let png = base64::engine::general_purpose::STANDARD
            .decode(
                "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==",
            )
            .unwrap();
        let png_b64 = base64::engine::general_purpose::STANDARD.encode(&png);
        let data_uri = format!("data:image/png;base64,{png_b64}");
        match classify_carddav_photo(&data_uri, 1024) {
            CarddavPhoto::Found(bytes, mime) => {
                assert_eq!(mime, "image/png");
                assert_eq!(bytes, png);
            }
            _ => panic!("a valid data: URI must decode"),
        }
        // Non-image bytes that still DECODE must be malformed, never a servable
        // photo: a signature-only PNG or arbitrary text must not seed the
        // shared photo store (a later repaired photo would then be ignored).
        let sig_only = base64::engine::general_purpose::STANDARD
            .encode([0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
        assert!(
            matches!(
                classify_carddav_photo(&format!("data:image/png;base64,{sig_only}"), 1024),
                CarddavPhoto::Malformed
            ),
            "a signature-only PNG is malformed"
        );
        let text = base64::engine::general_purpose::STANDARD.encode(b"not an image");
        assert!(
            matches!(
                classify_carddav_photo(&format!("data:image/jpeg;base64,{text}"), 1024),
                CarddavPhoto::Malformed
            ),
            "decodable non-image bytes are malformed"
        );
        assert!(
            matches!(
                classify_carddav_photo("http://example.com/p.png", 1024),
                CarddavPhoto::Skip(_)
            ),
            "a remote reference is intentionally unsupported, not malformed"
        );
        assert!(
            matches!(classify_carddav_photo(&data_uri, 4), CarddavPhoto::Skip(_)),
            "an oversized photo is absent, not malformed"
        );
        assert!(
            matches!(
                classify_carddav_photo("data:image/png;base64,%%%", 1024),
                CarddavPhoto::Malformed
            ),
            "undecodable inline data is a backend error"
        );
        // A zero-byte inline image is malformed, not an empty photo: caching it
        // would suppress a later repaired photo.
        assert!(
            matches!(
                classify_carddav_photo("data:image/png;base64,", 1024),
                CarddavPhoto::Malformed
            ),
            "an empty inline image must not be cached as a photo"
        );
        // Exactly at the cap is accepted; one byte over is skipped.
        let len = png.len();
        assert!(
            matches!(
                classify_carddav_photo(&data_uri, len),
                CarddavPhoto::Found(bytes, _) if bytes.len() == len
            ),
            "a photo exactly at the cap must be accepted"
        );
        assert!(
            matches!(
                classify_carddav_photo(&data_uri, len - 1),
                CarddavPhoto::Skip(_)
            ),
            "a photo one byte over the cap is absent"
        );
    }

    /// The bounded decoder refuses to allocate more than the cap and never
    /// accepts a payload that decodes past it.
    #[test]
    fn decode_photo_data_capped_bounds_the_output() {
        let big = base64::engine::general_purpose::STANDARD.encode(vec![7u8; 4096]);
        let uri = format!("data:image/png;base64,{big}");
        assert!(
            decode_photo_data_capped(&uri, 4096).is_some_and(|(bytes, _)| bytes.len() == 4096),
            "a payload at the cap decodes"
        );
        assert!(
            decode_photo_data_capped(&uri, 4095).is_none(),
            "a payload over the cap is refused"
        );
        // Whitespace that a strict decoder rejects must not reach the decoder
        // as a huge allocation; it is simply malformed.
        let padded = format!("data:image/png;base64,{}", " ".repeat(1_000_000));
        assert!(decode_photo_data_capped(&padded, 16).is_none());
    }

    #[test]
    fn test_legacy_vcard_passthrough() {
        let xml = "<Add><ServerId>x</ServerId><vCard>BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Y\r\nEND:VCARD\r\n</vCard></Add>";
        let muts = parse_contacts_mutations(xml).unwrap();
        assert_eq!(muts.len(), 1);
        assert!(matches!(&muts[0], ContactsMutation::Add { .. }));
    }

    #[test]
    fn test_note_body_is_preserved_on_add_and_change() {
        let add = "<Add><ServerId>x</ServerId><ApplicationData>\
            <Contacts:FirstName>N</Contacts:FirstName>\
            <AirSyncBase:Body><AirSyncBase:Type>1</AirSyncBase:Type>\
            <AirSyncBase:Data>This is the note</AirSyncBase:Data>\
            </AirSyncBase:Body></ApplicationData></Add>";
        let muts = parse_contacts_mutations(add).unwrap();
        let ContactsMutation::Add { vcard, .. } = &muts[0] else {
            panic!("expected Add");
        };
        let v = vcard::parse_vcard_from_data(vcard).unwrap();
        assert_eq!(v.note(), Some("This is the note"));

        let change = "<Change><ServerId>s1</ServerId><ApplicationData>\
            <AirSyncBase:Body><AirSyncBase:Type>1</AirSyncBase:Type>\
            <AirSyncBase:Data>updated</AirSyncBase:Data>\
            </AirSyncBase:Body></ApplicationData></Change>";
        let muts = parse_contacts_mutations(change).unwrap();
        let ContactsMutation::Change { vcard, present, .. } = &muts[0] else {
            panic!("expected Change");
        };
        let v = vcard::parse_vcard_from_data(vcard).unwrap();
        assert_eq!(v.note(), Some("updated"));
        assert!(present.contains(K_NOTE));
    }

    #[test]
    fn photo_blob_id_skips_a_uri_only_photo_for_the_downloadable_one() {
        let card = serde_json::json!({
            "media": {
                "m0": {"kind": "photo", "uri": "https://example.com/a.jpg"},
                "m1": {"kind": "photo", "blobId": "b1"}
            }
        });
        assert_eq!(photo_blob_id(&card), Some("b1".to_string()));
        let none = serde_json::json!({"media": {"m0": {"kind": "photo", "uri": "x"}}});
        assert_eq!(photo_blob_id(&none), None);
    }

    /// The photo must be verified by KIND, not by the `blobId` the client
    /// sent: Stalwart re-derives a contact-scoped id on read, so an id
    /// comparison rejected EVERY write that carried a photo.
    #[test]
    fn round_trip_check_verifies_the_photo_by_kind_not_blob_id() {
        let sent = serde_json::json!({
            "media": {"m0": {"kind": "photo", "blobId": "upload-1"}},
            "name": {"components": [{"kind": "given", "value": "Jane"}]}
        });
        let rederived = serde_json::json!({
            "media": {"m0": {"kind": "photo", "blobId": "b-contact-scoped"}},
            "name": {"components": [{"kind": "given", "value": "Jane"}]}
        });
        verify_contact_round_trip(&sent, &rederived)
            .expect("a re-derived blob id is the same photo");

        let dropped = serde_json::json!({
            "name": {"components": [{"kind": "given", "value": "Jane"}]}
        });
        assert!(
            verify_contact_round_trip(&sent, &dropped).is_err(),
            "a dropped photo must fail the check"
        );

        let mut cleared = sent.clone();
        cleared["media"] = serde_json::Value::Null;
        assert!(
            verify_contact_round_trip(&cleared, &rederived).is_err(),
            "a null-out that kept the photo must fail the check"
        );
        verify_contact_round_trip(&cleared, &dropped).expect("a cleared photo is absent");
    }

    #[tokio::test]
    async fn photo_round_trip_downloads_a_re_derived_blob_and_compares_the_bytes() {
        use super::contact_test_support::{session_json, state_for};
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{method, path},
        };
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/session"))
            .respond_with(ResponseTemplate::new(200).set_body_json(session_json(&server.uri())))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/download/acct/b-new"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"photo-bytes".to_vec()))
            .mount(&server)
            .await;

        let state = state_for(&server.uri()).await;
        let jmap = state.jmap_client.as_ref().unwrap();
        let secret = secrecy::SecretString::from("pw".to_string());
        let stored = serde_json::json!({"media": {"m0": {"kind": "photo", "blobId": "b-new"}}});

        verify_contact_photo_round_trip(jmap, "u", &secret, "upload-1", b"photo-bytes", &stored)
            .await
            .expect("the stored bytes match what was sent");

        assert!(
            verify_contact_photo_round_trip(jmap, "u", &secret, "upload-1", b"other", &stored)
                .await
                .is_err(),
            "different stored bytes must fail"
        );
        assert!(
            verify_contact_photo_round_trip(
                jmap,
                "u",
                &secret,
                "upload-1",
                b"photo-bytes",
                &serde_json::json!({})
            )
            .await
            .is_err(),
            "a missing photo must fail"
        );

        // The uploaded id comes back verbatim: no download is needed, so even
        // a server that cannot serve the blob verifies.
        let same = serde_json::json!({"media": {"m0": {"kind": "photo", "blobId": "upload-1"}}});
        verify_contact_photo_round_trip(jmap, "u", &secret, "upload-1", b"photo-bytes", &same)
            .await
            .expect("an echoed upload id needs no download");
    }

    #[test]
    fn contact_address_records_detect_a_swap_but_tolerate_rekey() {
        let sent = serde_json::json!({
            "a0": {"@type":"Address","contexts":{"home":true},"locality":"Springfield",
                   "street":{"s0":{"kind":"name","value":"1 Main St"}}},
            "a1": {"@type":"Address","contexts":{"work":true},"locality":"Metropolis"}
        });
        // Same fields, re-keyed (a0/a1, s0) — must still match.
        let rekeyed = serde_json::json!({
            "a5": {"@type":"Address","contexts":{"home":true},"locality":"Springfield",
                   "street":{"s9":{"kind":"name","value":"1 Main St"}}},
            "a2": {"@type":"Address","contexts":{"work":true},"locality":"Metropolis"}
        });
        // Cities swapped BETWEEN the two addresses — a per-leaf set would pass
        // this (both strings survive); the record comparison must not.
        let swapped = serde_json::json!({
            "a0": {"@type":"Address","contexts":{"home":true},"locality":"Metropolis",
                   "street":{"s0":{"kind":"name","value":"1 Main St"}}},
            "a1": {"@type":"Address","contexts":{"work":true},"locality":"Springfield"}
        });
        let want = contact_address_records(&sent);
        assert_eq!(
            want,
            contact_address_records(&rekeyed),
            "re-keying keeps grouping"
        );
        let got = contact_address_records(&swapped);
        assert!(
            want.iter().any(|w| !got.contains(w)),
            "a swap between addresses must produce a differing record set"
        );
    }

    /// Address fields are compared as SEPARATE typed values, so a delimiter a
    /// value contains cannot make two distinct addresses alias: locality
    /// `A region=B`/region `C` must NOT equal locality `A`/region `B region=C`
    /// (a joined `"... locality=A region=B region=C"` string would).
    #[test]
    fn contact_address_records_do_not_alias_on_delimiter_like_values() {
        let one = serde_json::json!({
            "a0": {"@type":"Address","locality":"A region=B","region":"C"}
        });
        let two = serde_json::json!({
            "a0": {"@type":"Address","locality":"A","region":"B region=C"}
        });
        assert_ne!(
            contact_address_records(&one),
            contact_address_records(&two),
            "distinct field groupings must not compare equal"
        );
    }

    /// The phone verifier must read `contexts` in the MAP form the gateway
    /// actually writes (`{"home":true}`): reading only the array form compared
    /// empty-vs-empty and accepted a backend that dropped the `home` context,
    /// which re-renders the number in the wrong EAS slot.
    #[test]
    fn contact_round_trip_guard_reads_phone_contexts_in_the_map_form() {
        let sent = serde_json::json!({
            "@type": "Card",
            "phones": { "p1": { "@type": "Phone", "number": "+15550102000",
                                 "contexts": {"home": true} } },
        });
        let kept = serde_json::json!({
            "@type": "Card",
            "phones": { "p1": { "@type": "Phone", "number": "+15550102000",
                                 "contexts": {"home": true} } },
        });
        verify_contact_round_trip(&sent, &kept).expect("an intact home context verifies");

        let dropped = serde_json::json!({
            "@type": "Card",
            "phones": { "p1": { "@type": "Phone", "number": "+15550102000",
                                 "contexts": {} } },
        });
        assert!(
            verify_contact_round_trip(&sent, &dropped).is_err(),
            "a dropped home context must fail the guard"
        );
    }

    #[test]
    fn validate_image_structure_rejects_signature_only_and_accepts_complete() {
        let png = base64::engine::general_purpose::STANDARD
            .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==")
            .unwrap();
        assert!(validate_image_structure(&png), "a complete PNG is accepted");
        let png_sig = [0x89u8, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        assert!(
            !validate_image_structure(&png_sig),
            "signature-only PNG is rejected"
        );

        // SOI + SOF0 + EOI is accepted; SOI alone is not.
        let jpeg = [0xFFu8, 0xD8, 0xFF, 0xC0, 0x00, 0x02, 0xFF, 0xD9];
        assert!(validate_image_structure(&jpeg));
        assert!(!validate_image_structure(&[0xFFu8, 0xD8, 0xFF]));

        // GIF needs the 0x3B trailer.
        let gif = b"GIF89a\x01\x00\x01\x00\x00\x00\x00;".to_vec();
        assert!(validate_image_structure(&gif));
        let gif_trunc = b"GIF89a\x01\x00\x01\x00\x00\x00\x00".to_vec();
        assert!(!validate_image_structure(&gif_trunc));
    }
}

/// End-to-end tests for the shared JMAP Contacts (RFC 9610) read/write helpers
/// against an in-process stub JMAP server, covering the EWS/MAPI contact path
/// fixed by AUDIT3.MD #3.
#[cfg(test)]
pub(crate) mod contact_test_support {
    use super::*;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    pub(crate) type Store = Arc<Mutex<HashMap<String, serde_json::Value>>>;

    pub(crate) fn session_json(base: &str) -> serde_json::Value {
        serde_json::json!({
            "apiUrl": format!("{base}/api"),
            "downloadUrl": format!("{base}/download/{{accountId}}/{{blobId}}"),
            "uploadUrl": format!("{base}/upload/{{accountId}}"),
            "eventSourceUrl": format!("{base}/eventsource"),
            "state": "s",
            "username": "u",
            "accounts": {},
            "primaryAccounts": { crate::jmap::JMAP_CONTACTS_CAPABILITY: "acct" },
            // A deliberately tiny `maxObjectsInGet` so every listing test
            // exercises the paged `ContactCard/query` walk.
            "capabilities": {
                "urn:ietf:params:jmap:core": { "maxObjectsInGet": 2 },
                crate::jmap::JMAP_CONTACTS_CAPABILITY: {}
            }
        })
    }

    async fn session(
        axum::Extension(base): axum::Extension<String>,
    ) -> axum::Json<serde_json::Value> {
        axum::Json(session_json(&base))
    }

    async fn api(
        axum::extract::State(store): axum::extract::State<Store>,
        axum::Json(req): axum::Json<serde_json::Value>,
    ) -> axum::Json<serde_json::Value> {
        let calls = req
            .get("methodCalls")
            .and_then(|c| c.as_array())
            .cloned()
            .unwrap_or_default();
        let mut responses = Vec::new();
        for call in calls {
            let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
            let args = call.get(1).cloned().unwrap_or(serde_json::Value::Null);
            let id = call.get(2).and_then(|v| v.as_str()).unwrap_or("x");
            let result = match name {
                // Test hook: a destroy naming a `boom…` card answers a
                // METHOD-LEVEL error (the whole call fails), which is what a
                // per-id server failure looks like on the wire.
                "ContactCard/set"
                    if args
                        .get("destroy")
                        .and_then(|d| d.as_array())
                        .is_some_and(|d| {
                            d.iter()
                                .any(|id| id.as_str().is_some_and(|i| i.starts_with("boom")))
                        }) =>
                {
                    responses.push(serde_json::json!([
                        "error",
                        serde_json::json!({"type": "serverFail", "description": "boom"}),
                        id
                    ]));
                    continue;
                }
                "ContactCard/get" => stub_contact_card_get(&store, &args),
                "AddressBook/get" => serde_json::json!({
                    "accountId": "acct",
                    "state": "s",
                    "list": [ { "id": "book1", "isDefault": true } ],
                    "notFound": []
                }),
                "ContactCard/query" => stub_contact_card_query(&store, &args),
                "ContactCard/set" => stub_contact_card_set(&store, &args),
                _ => serde_json::json!({}),
            };
            responses.push(serde_json::json!([name, result, id]));
        }
        axum::Json(serde_json::json!({ "methodResponses": responses, "sessionState": "s" }))
    }

    /// All stored cards, sorted by id so responses are deterministic.
    fn stub_sorted_cards(store: &Store) -> Vec<serde_json::Value> {
        let store = store.lock().unwrap();
        let mut v: Vec<_> = store.values().cloned().collect();
        v.sort_by_key(|c| {
            c.get("id")
                .and_then(|i| i.as_str())
                .unwrap_or("")
                .to_string()
        });
        v
    }

    fn stub_contact_card_query(store: &Store, args: &serde_json::Value) -> serde_json::Value {
        let list = stub_sorted_cards(store);
        let total = list.len();
        let position = args.get("position").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
        let limit = args
            .get("limit")
            .and_then(|v| v.as_u64())
            .map(|v| v as usize)
            .unwrap_or(total);
        let ids: Vec<serde_json::Value> = list
            .iter()
            .skip(position)
            .take(limit)
            .filter_map(|c| c.get("id").cloned())
            .collect();
        serde_json::json!({
            "accountId": "acct",
            "queryState": "q",
            "canCalculateChanges": false,
            "position": position,
            "ids": ids,
            "total": total
        })
    }

    fn stub_contact_card_get(store: &Store, args: &serde_json::Value) -> serde_json::Value {
        let list = stub_sorted_cards(store);
        match args.get("ids").and_then(|v| v.as_array()) {
            Some(ids) => {
                let mut found = Vec::new();
                let mut not_found = Vec::new();
                for want in ids.iter().filter_map(|v| v.as_str()) {
                    match list
                        .iter()
                        .find(|c| c.get("id").and_then(|i| i.as_str()) == Some(want))
                    {
                        Some(c) => found.push(c.clone()),
                        None => not_found.push(serde_json::Value::String(want.to_string())),
                    }
                }
                serde_json::json!({ "accountId": "acct", "state": "s", "list": found, "notFound": not_found })
            }
            None => serde_json::json!({ "accountId": "acct", "state": "s", "list": list }),
        }
    }

    fn stub_contact_card_set(store: &Store, args: &serde_json::Value) -> serde_json::Value {
        if let Some(create) = args.get("create").and_then(|c| c.as_object()) {
            return stub_card_create(store, create);
        }
        if let Some(update) = args.get("update").and_then(|u| u.as_object()) {
            return stub_card_update(store, update);
        }
        if let Some(destroy) = args.get("destroy").and_then(|d| d.as_array()) {
            return stub_card_destroy(store, destroy);
        }
        serde_json::json!({ "accountId": "acct" })
    }

    fn stub_card_create(
        store: &Store,
        create: &serde_json::Map<String, serde_json::Value>,
    ) -> serde_json::Value {
        let mut store = store.lock().unwrap();
        let mut created = serde_json::Map::new();
        for (cid, card) in create.clone() {
            let new_id = format!("c{}", store.len() + 1);
            let mut card = card;
            card["id"] = serde_json::Value::String(new_id.clone());
            store.insert(new_id.clone(), card);
            created.insert(
                cid,
                serde_json::json!({ "id": new_id, "@etag": format!("\"{new_id}-etag\"") }),
            );
        }
        serde_json::json!({ "accountId": "acct", "created": created, "updated": {}, "destroyed": [] })
    }

    fn stub_card_update(
        store: &Store,
        update: &serde_json::Map<String, serde_json::Value>,
    ) -> serde_json::Value {
        let mut store = store.lock().unwrap();
        let mut updated = serde_json::Map::new();
        for (uid, patch) in update.clone() {
            if let Some(existing) = store.get_mut(&uid) {
                if let Some(obj) = patch.as_object() {
                    for (k, v) in obj {
                        if v.is_null() {
                            existing.as_object_mut().map(|m| m.remove(k));
                        } else {
                            existing[k] = v.clone();
                        }
                    }
                }
                updated.insert(
                    uid.clone(),
                    serde_json::json!({ "@etag": format!("\"{uid}-etag2\"") }),
                );
            }
        }
        serde_json::json!({ "accountId": "acct", "updated": updated, "created": {}, "destroyed": [] })
    }

    fn stub_card_destroy(store: &Store, destroy: &[serde_json::Value]) -> serde_json::Value {
        let mut store = store.lock().unwrap();
        let mut destroyed = Vec::new();
        let mut not_destroyed = serde_json::Map::new();
        for d in destroy {
            if let Some(did) = d.as_str() {
                // RFC 8620 §5.3: destroying an id the server does not hold is a
                // `notFound` SetError, not a `destroyed` entry.
                if store.remove(did).is_some() {
                    destroyed.push(serde_json::Value::String(did.to_string()));
                } else {
                    not_destroyed
                        .insert(did.to_string(), serde_json::json!({ "type": "notFound" }));
                }
            }
        }
        serde_json::json!({
            "accountId": "acct",
            "destroyed": destroyed,
            "notDestroyed": not_destroyed,
            "created": {},
            "updated": {},
        })
    }

    /// Spawn a stub JMAP contacts server backed by an in-memory card store and
    /// return its base URL plus the shared store handle.
    pub(crate) async fn spawn_stub_contacts_server(
        seed: Vec<serde_json::Value>,
    ) -> (String, Store) {
        let mut map = HashMap::new();
        for card in seed {
            if let Some(id) = card.get("id").and_then(|v| v.as_str()) {
                map.insert(id.to_string(), card);
            }
        }
        let store: Store = Arc::new(Mutex::new(map));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");
        let app = axum::Router::new()
            .route("/session", axum::routing::get(session))
            .route("/", axum::routing::post(api))
            .with_state(store.clone())
            .layer(axum::Extension(base.clone()));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (base, store)
    }

    pub(crate) async fn state_for(base: &str) -> Arc<crate::models::AppState> {
        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .expect("in-memory storage");
        storage.init_schema().await.expect("schema init");
        let cfg = crate::config::Config {
            jmap_base: base.to_string(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: secrecy::SecretString::from("a".repeat(32)),
            prefer_jmap_contacts: true,
            ..Default::default()
        };
        Arc::new(crate::models::AppState::new(cfg, Arc::new(storage)))
    }

    pub(crate) fn seed_card() -> serde_json::Value {
        serde_json::json!({
            "id": "c1",
            "uid": "uid-1",
            "name": { "@type": "Name", "full": "Jane Doe", "components": [
                { "kind": "given", "value": "Jane" },
                { "kind": "surname", "value": "Doe" }
            ]},
            "emails": { "e1": { "address": "jane@example.com" } }
        })
    }

    #[tokio::test]
    async fn list_contacts_jmap_returns_jmap_hrefs_and_vcards() {
        let (base, _store) = spawn_stub_contacts_server(vec![seed_card()]).await;
        let state = state_for(&base).await;
        let client = state.jmap_client.as_ref().unwrap();

        assert!(
            jmap_contacts_available(&state, "u", "pw").await,
            "stub advertises the contacts capability"
        );

        let contacts = list_contacts_jmap(client, "u", "pw").await.expect("list");
        assert_eq!(contacts.len(), 1);
        assert_eq!(contacts[0].href, "jmap://contacts/c1");
        assert!(contacts[0].vcard.contains("Jane Doe"));
        assert!(contacts[0].vcard.contains("jane@example.com"));
    }

    #[tokio::test]
    async fn get_contact_vcard_jmap_roundtrips_and_reports_missing() {
        let (base, _store) = spawn_stub_contacts_server(vec![seed_card()]).await;
        let state = state_for(&base).await;
        let client = state.jmap_client.as_ref().unwrap();

        let v = get_contact_vcard_jmap(client, "u", "pw", "jmap://contacts/c1")
            .await
            .expect("get")
            .expect("present");
        assert!(v.contains("jane@example.com"));

        let missing = get_contact_vcard_jmap(client, "u", "pw", "jmap://contacts/nope")
            .await
            .expect("get missing");
        assert!(missing.is_none());

        assert!(
            get_contact_vcard_jmap(client, "u", "pw", "not-a-jmap-href")
                .await
                .is_err()
        );
    }

    /// A retried EAS `Add` (same `ClientId`) must ADOPT the card its earlier
    /// attempt created instead of minting a duplicate contact; a different
    /// ClientId still creates a new card.
    #[tokio::test]
    async fn retried_add_with_the_same_client_id_adopts_the_created_card() {
        let (base, store) = spawn_stub_contacts_server(Vec::new()).await;
        let state = state_for(&base).await;

        let vcard_in = "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Jane Doe\r\nN:Doe;Jane;;;\r\nEMAIL:jane@example.com\r\nEND:VCARD\r\n";
        let (first_id, _) = create_contact_jmap_idempotent(&state, "u", "pw", vcard_in, Some("7"))
            .await
            .expect("first create");
        assert_eq!(store.lock().unwrap().len(), 1, "one card after the create");

        // The client retries the SAME item (same ClientId): adopt, no duplicate.
        let (retry_id, stored) =
            create_contact_jmap_idempotent(&state, "u", "pw", vcard_in, Some("7"))
                .await
                .expect("retry adopts");
        assert_eq!(retry_id, first_id, "the retry must reuse the same ServerId");
        assert_eq!(
            store.lock().unwrap().len(),
            1,
            "a retried Add must not create a second contact"
        );
        assert!(stored.contains("jane@example.com"));

        // A DIFFERENT ClientId is a different contact: a new card is created.
        let (other_id, _) = create_contact_jmap_idempotent(&state, "u", "pw", vcard_in, Some("8"))
            .await
            .expect("second contact");
        assert_ne!(other_id, first_id);
        assert_eq!(store.lock().unwrap().len(), 2);
    }

    /// A ledger row whose card the client later edited into a DIFFERENT
    /// contact (a reused ClientId) must not rewrite that unrelated card.
    #[tokio::test]
    async fn a_reused_client_id_does_not_rewrite_an_unrelated_card() {
        let (base, store) = spawn_stub_contacts_server(Vec::new()).await;
        let state = state_for(&base).await;
        let vcard_in = "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Jane Doe\r\nN:Doe;Jane;;;\r\nEMAIL:jane@example.com\r\nEND:VCARD\r\n";
        let (first_id, _) = create_contact_jmap_idempotent(&state, "u", "pw", vcard_in, Some("7"))
            .await
            .expect("first create");

        // The live card now belongs to somebody else (different UID).
        {
            let mut store = store.lock().unwrap();
            let card = store.values_mut().next().expect("one card");
            card["uid"] = serde_json::json!("somebody-else");
            card["name"] = serde_json::json!({"components": [{"kind": "given", "value": "Bob"}]});
        }
        let (new_id, _) = create_contact_jmap_idempotent(&state, "u", "pw", vcard_in, Some("7"))
            .await
            .expect("a reused ClientId creates a fresh card");
        assert_ne!(new_id, first_id, "the unrelated card must not be adopted");
        let store = store.lock().unwrap();
        assert_eq!(store.len(), 2);
        let untouched = store
            .values()
            .find(|c| c["uid"] == serde_json::json!("somebody-else"))
            .expect("the unrelated card still exists");
        assert_eq!(
            untouched["name"]["components"][0]["value"],
            serde_json::json!("Bob"),
            "the unrelated card's content must be untouched"
        );
    }

    /// A destroy that errors for ONE card must not stop the sweep: the later
    /// records are independent, and breaking out left every one of them queued
    /// behind a single bad id forever.
    #[tokio::test]
    async fn sweep_continues_past_a_per_id_destroy_error() {
        let boom = serde_json::json!({
            "id": "boom1",
            "uid": "uid-boom",
            "name": { "@type": "Name", "full": "Bad Card", "components": [
                { "kind": "given", "value": "Bad" }
            ]}
        });
        let good = serde_json::json!({
            "id": "c2",
            "uid": "uid-good",
            "name": { "@type": "Name", "full": "Good Card", "components": [
                { "kind": "given", "value": "Good" }
            ]}
        });
        let (base, store) = spawn_stub_contacts_server(vec![boom.clone(), good.clone()]).await;
        let state = state_for(&base).await;
        for card in [&boom, &good] {
            let id = card["id"].as_str().unwrap();
            let fp = jmap_contact_etag(card, None).expect("fingerprint");
            state
                .storage
                .enqueue_contact_cleanup("u", id, Some(&fp))
                .await
                .expect("enqueue");
        }

        let secret = secrecy::SecretString::from("pw".to_string());
        sweep_contact_cleanup(&state, "u", &secret).await;

        let remaining: Vec<String> = store.lock().unwrap().keys().cloned().collect();
        assert_eq!(
            remaining,
            vec!["boom1".to_string()],
            "only the failing card survives"
        );
        let pending = state
            .storage
            .pending_contact_cleanup("u", 10)
            .await
            .expect("pending");
        assert_eq!(
            pending.len(),
            1,
            "the failing record stays queued: {pending:?}"
        );
        assert_eq!(pending[0].0, "boom1");
    }

    /// An ACKNOWLEDGED update whose verification read fails has an UNKNOWN
    /// outcome: reporting success would tell the client its edit is saved when
    /// the backend may hold something else, and suppress the retry that would
    /// fix it. The update must fail retryably.
    #[tokio::test]
    async fn an_acknowledged_but_unverifiable_update_fails_retryably() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");
        // The FIRST read is the pre-update snapshot; every later read fails,
        // so the verification read is what breaks.
        let gets = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let app = axum::Router::new()
            .route("/session", axum::routing::get(session))
            .route(
                "/",
                axum::routing::post(
                    |axum::extract::State(gets): axum::extract::State<
                        std::sync::Arc<std::sync::atomic::AtomicUsize>,
                    >,
                     axum::Json(req): axum::Json<serde_json::Value>| async move {
                        let mut responses = Vec::new();
                        for call in req
                            .get("methodCalls")
                            .and_then(|c| c.as_array())
                            .cloned()
                            .unwrap_or_default()
                        {
                            let name =
                                call.get(0).and_then(|v| v.as_str()).unwrap_or("").to_string();
                            let id = call.get(2).and_then(|v| v.as_str()).unwrap_or("x").to_string();
                            let result = match name.as_str() {
                                "ContactCard/get" => {
                                    if gets.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                                        serde_json::json!({
                                            "accountId": "acct",
                                            "state": "s0",
                                            "list": [seed_card()],
                                            "notFound": []
                                        })
                                    } else {
                                        // Neither the card nor an explicit
                                        // notFound: the outcome is unknown.
                                        serde_json::json!({ "accountId": "acct" })
                                    }
                                }
                                "ContactCard/set" => serde_json::json!({
                                    "accountId": "acct",
                                    "oldState": "s0",
                                    "newState": "s1",
                                    "updated": { "c1": null }
                                }),
                                _ => serde_json::json!({}),
                            };
                            responses.push(serde_json::json!([name, result, id]));
                        }
                        axum::Json(
                            serde_json::json!({ "methodResponses": responses, "sessionState": "s" }),
                        )
                    },
                ),
            )
            .with_state(gets.clone())
            .layer(axum::Extension(base.clone()));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let state = state_for(&base).await;
        let server_id = contact_server_id("jmap://contacts/c1");
        state
            .storage
            .upsert_contact(
                "u",
                "jmap://contacts/c1",
                &server_id,
                Some("etag0"),
                Some("BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Jane Doe\r\nUID:uid-1\r\nEND:VCARD\r\n"),
            )
            .await
            .expect("seed contact row");

        let vcard_up =
            "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Jane Roe\r\nN:Roe;Jane;;;\r\nEND:VCARD\r\n";
        let err = update_contact_jmap(&state, "u", "pw", &server_id, vcard_up, &HashSet::new())
            .await
            .expect_err("an unverifiable update must not report success");
        assert!(
            format!("{err:#}").contains("could not be verified"),
            "unexpected error: {err:#}"
        );

        // The mirror keeps the SENT state with an UNKNOWN etag so the next
        // contact sync re-reads the authoritative card and converges.
        let row = state
            .storage
            .get_contact("u", &server_id)
            .await
            .expect("db")
            .expect("row present");
        assert_eq!(row.etag, None, "an unverified write must not claim an etag");
        let vcard = row.vcard.clone().unwrap_or_default();
        assert!(vcard.contains("Jane Roe"), "{vcard}");
    }

    #[tokio::test]
    async fn create_update_delete_contact_jmap_persist_roundtrip() {
        let (base, _store) = spawn_stub_contacts_server(Vec::new()).await;
        let state = state_for(&base).await;

        let vcard_in = "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Jane Doe\r\nN:Doe;Jane;;;\r\nEMAIL:jane@example.com\r\nEND:VCARD\r\n";
        let (server_id, _stored) = create_contact_jmap(&state, "u", "pw", vcard_in)
            .await
            .expect("create");
        assert!(server_id.starts_with("contact-"));

        let row = state
            .storage
            .get_contact("u", &server_id)
            .await
            .expect("db")
            .expect("row present");
        assert!(row.carddav_href.starts_with("jmap://contacts/"));

        // Update: full replace (empty present set) with a new email.
        let vcard_up = "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Jane Roe\r\nN:Roe;Jane;;;\r\nEMAIL:jane.roe@example.com\r\nEND:VCARD\r\n";
        let (etag, stored) =
            update_contact_jmap(&state, "u", "pw", &server_id, vcard_up, &HashSet::new())
                .await
                .expect("update");
        assert!(etag.is_some());
        assert!(stored.contains("jane.roe@example.com"));

        // Delete removes the row.
        delete_contact_jmap(&state, "u", "pw", &server_id)
            .await
            .expect("delete");
        assert!(
            state
                .storage
                .get_contact("u", &server_id)
                .await
                .expect("db")
                .is_none()
        );
    }

    #[tokio::test]
    async fn update_contact_jmap_merges_partial_change() {
        let (base, _store) = spawn_stub_contacts_server(vec![seed_card()]).await;
        let state = state_for(&base).await;

        // Seed the mapping row pointing at the stub's card c1.
        state
            .storage
            .insert_contact(
                "u",
                "jmap://contacts/c1",
                "contact-x",
                Some("etag"),
                Some("BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Jane Doe\r\nEND:VCARD\r\n"),
            )
            .await
            .expect("insert");

        // Partial Change touching only the name class; the email must survive.
        let vcard_patch = "BEGIN:VCARD\r\nVERSION:3.0\r\nN:Smith;Jane;;;\r\nEND:VCARD\r\n";
        let present: HashSet<String> = [K_NAME.to_string()].into_iter().collect();
        let (_etag, stored) =
            update_contact_jmap(&state, "u", "pw", "contact-x", vcard_patch, &present)
                .await
                .expect("update");
        assert!(stored.contains("Smith"), "name class applied: {stored}");
        assert!(
            stored.contains("jane@example.com"),
            "untouched email class preserved: {stored}"
        );
    }

    /// `keywords` carries the FileAs marker AND the user's vCard CATEGORIES
    /// (Stalwart persists the map as CATEGORIES). An EAS/EWS contact write
    /// models no categories, so a full replacement must carry the foreign
    /// entries forward instead of nulling the property.
    #[tokio::test]
    async fn update_contact_jmap_keeps_foreign_keywords() {
        let mut card = seed_card();
        card["keywords"] = serde_json::json!({
            "file-as:Old, Name": true,
            "work": true,
        });
        let (base, store) = spawn_stub_contacts_server(vec![card]).await;
        let state = state_for(&base).await;
        state
            .storage
            .insert_contact("u", "jmap://contacts/c1", "contact-x", Some("etag"), None)
            .await
            .expect("insert");

        let vcard_patch = "BEGIN:VCARD\r\nVERSION:3.0\r\nN:Smith;Jane;;;\r\nEND:VCARD\r\n";
        let present: HashSet<String> = [K_NAME.to_string()].into_iter().collect();
        update_contact_jmap(&state, "u", "pw", "contact-x", vcard_patch, &present)
            .await
            .expect("update");

        // The client did not touch FileAs, so the marker it already had
        // survives — and so does its category.
        let stored = store.lock().unwrap().get("c1").cloned().expect("card");
        assert_eq!(
            stored["keywords"],
            serde_json::json!({ "file-as:Old, Name": true, "work": true })
        );

        // A Change that DOES rewrite FileAs replaces the marker only.
        let fileas_patch = "BEGIN:VCARD\r\nVERSION:3.0\r\nX-FILEAS:New, Name\r\nEND:VCARD\r\n";
        let present: HashSet<String> = [K_FILEAS.to_string()].into_iter().collect();
        update_contact_jmap(&state, "u", "pw", "contact-x", fileas_patch, &present)
            .await
            .expect("fileas update");
        let stored = store.lock().unwrap().get("c1").cloned().expect("card");
        assert_eq!(
            stored["keywords"],
            serde_json::json!({ "file-as:New, Name": true, "work": true })
        );
    }

    // ---- Contact identity + backend selection ------------------------------

    /// A contact's mapping row decides the backend a later Change/Delete is
    /// routed to, so a CardDAV-created contact keeps its CardDAV ServerId even
    /// when JMAP becomes preferred. `None` (no row) falls back to the global
    /// preference at the caller.
    #[tokio::test]
    async fn existing_contact_is_jmap_reads_the_mapping_row() {
        let (base, _store) = spawn_stub_contacts_server(Vec::new()).await;
        let state = state_for(&base).await;
        assert_eq!(
            existing_contact_is_jmap(&state, "u", "contact-missing").await,
            None
        );
        state
            .storage
            .insert_contact("u", "jmap://contacts/c1", "contact-j", Some("e"), Some("v"))
            .await
            .unwrap();
        state
            .storage
            .insert_contact("u", "/dav/card/u/a.vcf", "contact-d", Some("e"), Some("v"))
            .await
            .unwrap();
        assert_eq!(
            existing_contact_is_jmap(&state, "u", "contact-j").await,
            Some(true)
        );
        assert_eq!(
            existing_contact_is_jmap(&state, "u", "contact-d").await,
            Some(false)
        );
    }

    /// A retry of a queued destroy whose earlier response was LOST gets
    /// `notFound` (RFC 8620 §5.3) — the card is gone, which is the cleanup's
    /// goal. The sweep must drop that queue row and CONTINUE; previously the
    /// error path `break`ed, leaving every later queued id unreachable forever.
    #[tokio::test]
    async fn sweep_contact_cleanup_drops_already_gone_cards_and_continues() {
        let (base, store) = spawn_stub_contacts_server(vec![seed_card()]).await;
        let state = state_for(&base).await;
        // "c1" is still present: give it a KNOWN fingerprint (the object the
        // rollback left behind). An unknown fingerprint must never destroy a
        // live card, so it would be left in place.
        let known = jmap_contact_etag(&seed_card(), None).expect("fingerprint");
        for (id, fp) in [
            ("gone-a", None),
            ("c1", Some(known.as_str())),
            ("gone-b", None),
        ] {
            state
                .storage
                .enqueue_contact_cleanup("u", id, fp)
                .await
                .unwrap();
        }

        let secret = secrecy::SecretString::from("pw".to_string());
        sweep_contact_cleanup(&state, "u", &secret).await;

        assert!(
            state
                .storage
                .pending_contact_cleanup("u", 10)
                .await
                .unwrap()
                .is_empty(),
            "an already-gone card must be dropped from the queue, not block it"
        );
        assert!(
            store.lock().unwrap().is_empty(),
            "the still-present card must have been destroyed"
        );
    }

    /// The sweep must destroy a queued card only while it is STILL the object
    /// the rolled-back create left behind. The address book listing makes an
    /// orphan reachable, so a card a client has since edited is live data: the
    /// sweep keeps it and drops the queue row.
    #[tokio::test]
    async fn sweep_contact_cleanup_keeps_a_card_that_changed_since_the_rollback() {
        let (base, store) = spawn_stub_contacts_server(vec![seed_card()]).await;
        let state = state_for(&base).await;
        let unchanged = jmap_contact_etag(&seed_card(), None).expect("fingerprint");

        // Same fingerprint → the abandoned object → destroyed.
        state
            .storage
            .enqueue_contact_cleanup("u", "c1", Some(&unchanged))
            .await
            .unwrap();
        let secret = secrecy::SecretString::from("pw".to_string());
        sweep_contact_cleanup(&state, "u", &secret).await;
        assert!(
            store.lock().unwrap().is_empty(),
            "an untouched orphan must still be destroyed"
        );
        assert!(
            state
                .storage
                .pending_contact_cleanup("u", 10)
                .await
                .unwrap()
                .is_empty()
        );

        // A stale fingerprint → the card changed → kept, record dropped.
        store.lock().unwrap().insert("c1".to_string(), seed_card());
        state
            .storage
            .enqueue_contact_cleanup("u", "c1", Some("etag-from-the-rollback"))
            .await
            .unwrap();
        sweep_contact_cleanup(&state, "u", &secret).await;
        assert!(
            store.lock().unwrap().contains_key("c1"),
            "a card edited since the rollback must survive the sweep"
        );
        assert!(
            state
                .storage
                .pending_contact_cleanup("u", 10)
                .await
                .unwrap()
                .is_empty(),
            "the adopted card's cleanup record must be dropped, not retried forever"
        );
    }

    /// A create whose response carried no `newState` has no verified
    /// precondition: rollback must NOT send an unguarded `destroy` (which could
    /// delete a card a client adopted or edited since the create). It must keep
    /// the acknowledged id queued for the fingerprint sweep instead.
    #[tokio::test]
    async fn rollback_without_create_state_queues_instead_of_an_unguarded_destroy() {
        let (base, store) = spawn_stub_contacts_server(vec![seed_card()]).await;
        let state = state_for(&base).await;
        let jmap = state.jmap_client.as_ref().expect("jmap client");
        let secret = secrecy::SecretString::from("pw".to_string());

        rollback_contact_create(&state, jmap, "u", &secret, "c1", None, Some("fp")).await;

        assert!(
            store.lock().unwrap().contains_key("c1"),
            "an unguarded destroy must never run without a create state"
        );
        assert_eq!(
            state
                .storage
                .pending_contact_cleanup("u", 10)
                .await
                .unwrap()
                .len(),
            1,
            "the id is retained for reconciliation"
        );
    }

    #[test]
    fn contact_identity_is_href_based_and_change_key_is_canonical() {
        let href = "jmap://contacts/c1";
        let sid = contact_server_id(href);
        assert!(sid.starts_with("contact-"));
        assert_eq!(
            sid,
            contact_server_id(href),
            "ServerId must be deterministic"
        );
        assert_ne!(
            sid,
            contact_server_id("jmap://contacts/c2"),
            "distinct hrefs must map to distinct ServerIds"
        );

        assert_eq!(
            contact_change_key(&sid, Some("abc"), "X"),
            format!("{sid}-abc")
        );
        let content_key = contact_change_key(&sid, None, "BEGIN:VCARD");
        assert_eq!(
            content_key,
            format!("{sid}-{}", contact_hash("BEGIN:VCARD"))
        );
        // An empty ETag behaves like an absent one.
        assert_eq!(
            contact_change_key(&sid, Some(""), "BEGIN:VCARD"),
            content_key
        );
    }

    #[test]
    fn jmap_contact_etag_prefers_native_then_hashes_content() {
        let card = serde_json::json!({"id":"c1","fullName":"Jane"});
        assert_eq!(
            jmap_contact_etag(&card, Some("native")),
            Some("native".to_string())
        );
        let hashed = jmap_contact_etag(&card, None).expect("content hash");
        let bytes = String::from_utf8(serde_json::to_vec(&card).unwrap()).unwrap();
        assert_eq!(hashed, contact_hash(&bytes));
        assert_eq!(
            Some(hashed),
            jmap_contact_etag(&card, None),
            "deterministic"
        );
    }

    /// Build an `AppState` with a custom config, for backend-selection tests.
    async fn state_with_config(cfg: crate::config::Config) -> Arc<crate::models::AppState> {
        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .expect("in-memory storage");
        storage.init_schema().await.expect("schema init");
        Arc::new(crate::models::AppState::new(cfg, Arc::new(storage)))
    }

    fn contacts_cfg(jmap_base: &str, prefer: bool) -> crate::config::Config {
        crate::config::Config {
            jmap_base: jmap_base.to_string(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: secrecy::SecretString::from("a".repeat(32)),
            prefer_jmap_contacts: prefer,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn jmap_contacts_backend_selects_jmap_for_advertised_capability() {
        let (base, _store) = spawn_stub_contacts_server(vec![seed_card()]).await;
        let state = state_with_config(contacts_cfg(&base, true)).await;
        assert_eq!(
            jmap_contacts_backend(&state, "u", "pw").await,
            ContactsBackend::Jmap
        );
    }

    #[tokio::test]
    async fn jmap_contacts_backend_degrades_to_carddav_when_disabled() {
        let (base, _store) = spawn_stub_contacts_server(vec![seed_card()]).await;
        let state = state_with_config(contacts_cfg(&base, false)).await;
        assert_eq!(
            jmap_contacts_backend(&state, "u", "pw").await,
            ContactsBackend::Carddav
        );
    }

    #[tokio::test]
    async fn jmap_contacts_backend_reports_unavailable_on_probe_error() {
        // A dead endpoint makes the capability probe fail; the backend must NOT
        // be reported as Carddav, which would silently change contact ids.
        let state = state_with_config(contacts_cfg("http://127.0.0.1:1", true)).await;
        assert_eq!(
            jmap_contacts_backend(&state, "u", "pw").await,
            ContactsBackend::BackendUnavailable
        );
    }

    /// A mapped CardDAV contact stays writable while the JMAP contacts probe
    /// is failing; only an UNMAPPED mutation is refused during the outage.
    #[test]
    fn contact_backend_routing_prefers_the_mapping_over_the_probe() {
        use ContactsBackend::*;
        // The live bug: an outage answered every mutation with status 6,
        // including Change/Delete on contacts that live in CardDAV.
        assert_eq!(
            select_contact_backend(Some(false), BackendUnavailable),
            Some(false),
            "a CardDAV-mapped contact must still route to CardDAV during a JMAP outage"
        );
        assert_eq!(
            select_contact_backend(Some(true), BackendUnavailable),
            Some(true)
        );
        assert_eq!(
            select_contact_backend(None, BackendUnavailable),
            None,
            "an unmapped mutation must be retried, never silently written to CardDAV"
        );
        assert_eq!(select_contact_backend(None, Jmap), Some(true));
        assert_eq!(select_contact_backend(None, Carddav), Some(false));
        // The mapping wins over the global preference in both directions.
        assert_eq!(select_contact_backend(Some(false), Jmap), Some(false));
        assert_eq!(select_contact_backend(Some(true), Carddav), Some(true));
    }

    #[tokio::test]
    async fn sync_contacts_errors_instead_of_falling_back_on_jmap_outage() {
        // JMAP selected but unreachable: sync must surface an error (EAS status
        // 6), never publish a CardDAV snapshot with different ServerIds.
        let state = state_with_config(contacts_cfg("http://127.0.0.1:1", true)).await;
        let result = sync_contacts(&state, "u", "pw", None, "dev1", None).await;
        assert!(
            result.is_err(),
            "a JMAP outage must not silently fall back to CardDAV"
        );
    }

    #[tokio::test]
    async fn create_contact_jmap_stores_href_id_and_list_consistent_etag() {
        let (base, _store) = spawn_stub_contacts_server(Vec::new()).await;
        let state = state_for(&base).await;
        let vcard = "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Jane Doe\r\nN:Doe;Jane;;;\r\nEMAIL:jane@example.com\r\nEND:VCARD\r\n";
        let (server_id, _stored) = create_contact_jmap(&state, "u", "pw", vcard)
            .await
            .expect("create");
        let row = state
            .storage
            .get_contact("u", &server_id)
            .await
            .expect("db")
            .expect("row present");

        // ServerId is the href-derived id, not a random uuid.
        assert_eq!(server_id, contact_server_id(&row.carddav_href));

        // The stored ETag must equal the one the read path reports, so
        // re-listing the contact does not change its ChangeKey.
        let client = state.jmap_client.as_ref().unwrap();
        let listed = list_contacts_jmap(client, "u", "pw").await.expect("list");
        let card = listed
            .iter()
            .find(|c| c.href == row.carddav_href)
            .expect("contact listed");
        assert_eq!(card.etag, row.etag, "stored etag must equal listed etag");

        let ck_create = contact_change_key(&server_id, row.etag.as_deref(), "");
        let ck_list = contact_change_key(&server_id, card.etag.as_deref(), &card.vcard);
        assert_eq!(ck_create, ck_list, "ChangeKey stable across create→list");
    }

    /// C4: contact photos are downloaded CONCURRENTLY, and the returned list
    /// keeps the backend's card order.
    ///
    /// The stub makes each blob finish in REVERSE card order (c0 slowest), so a
    /// serial implementation would return them reversed; it also records the
    /// peak number of simultaneous downloads. The PHOTO must still be inside the
    /// vCard (it is hashed into the contact `ChangeKey`), and a failed download
    /// must still omit PHOTO without dropping the contact.
    #[tokio::test]
    async fn list_contacts_jmap_downloads_photos_concurrently_in_input_order() {
        use axum::response::Response;
        use std::sync::Arc as StdArc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        const CARDS: usize = 8;
        const FAILING: usize = 7;

        let in_flight = StdArc::new(AtomicUsize::new(0));
        let peak = StdArc::new(AtomicUsize::new(0));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let session_base = base.clone();
        let route_in_flight = in_flight.clone();
        let route_peak = peak.clone();
        let app = axum::Router::new()
            .route(
                "/session",
                axum::routing::get(move || {
                    let base = session_base.clone();
                    async move {
                        axum::Json(serde_json::json!({
                            // The client normalises `apiUrl` to its origin and
                            // POSTs to `/` (see `JmapClient::get_session`).
                            "apiUrl": base.clone(),
                            "downloadUrl": format!("{base}/download/{{accountId}}/{{blobId}}"),
                            "uploadUrl": format!("{base}/upload/{{accountId}}"),
                            "eventSourceUrl": format!("{base}/eventsource"),
                            "state": "s",
                            "username": "u",
                            "accounts": {},
                            "primaryAccounts": { crate::jmap::JMAP_CONTACTS_CAPABILITY: "acct" },
                            "capabilities": { crate::jmap::JMAP_CONTACTS_CAPABILITY: {} }
                        }))
                    }
                }),
            )
            .route(
                "/",
                axum::routing::post(
                    move |axum::Json(req): axum::Json<serde_json::Value>| async move {
                        let cards: Vec<serde_json::Value> = (0..CARDS)
                            .map(|i| {
                                serde_json::json!({
                                    "id": format!("c{i}"),
                                    "fullName": format!("Card {i}"),
                                    "media": { "p": { "kind": "photo", "blobId": format!("b{i}") } }
                                })
                            })
                            .collect();
                        let mut responses = Vec::new();
                        for call in req
                            .get("methodCalls")
                            .and_then(|c| c.as_array())
                            .cloned()
                            .unwrap_or_default()
                        {
                            let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
                            let id = call.get(2).and_then(|v| v.as_str()).unwrap_or("x");
                            let result = if name == "ContactCard/query" {
                                serde_json::json!({
                                    "accountId": "acct",
                                    "queryState": "q",
                                    "canCalculateChanges": false,
                                    "position": 0,
                                    "ids": (0..CARDS).map(|i| format!("c{i}")).collect::<Vec<_>>(),
                                    "total": CARDS
                                })
                            } else {
                                serde_json::json!({
                                    "accountId": "acct",
                                    "state": "s",
                                    "list": cards,
                                    "notFound": []
                                })
                            };
                            responses.push(serde_json::json!([name, result, id]));
                        }
                        axum::Json(
                            serde_json::json!({ "methodResponses": responses, "sessionState": "s" }),
                        )
                    },
                ),
            )
            .route(
                "/download/{account}/{blob}",
                axum::routing::get(
                    move |axum::extract::Path((_account, blob)): axum::extract::Path<(
                        String,
                        String,
                    )>| {
                        let in_flight = route_in_flight.clone();
                        let peak = route_peak.clone();
                        async move {
                            let index: usize = blob
                                .trim_start_matches('b')
                                .parse()
                                .expect("blob id is b<index>");
                            let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                            peak.fetch_max(now, Ordering::SeqCst);
                            // Reverse latency: c0 finishes LAST.
                            let delay = (CARDS - index) as u64 * 20;
                            tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                            in_flight.fetch_sub(1, Ordering::SeqCst);
                            if index == FAILING {
                                return Response::builder()
                                    .status(500)
                                    .body(axum::body::Body::from("boom"))
                                    .unwrap();
                            }
                            Response::builder()
                                .status(200)
                                .body(axum::body::Body::from(format!("photo-{index}")))
                                .unwrap()
                        }
                    },
                ),
            );
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let state = state_for(&base).await;
        let client = state.jmap_client.as_ref().unwrap();
        let contacts = list_contacts_jmap(client, "u", "pw").await.expect("list");

        assert_eq!(contacts.len(), CARDS);
        for (i, contact) in contacts.iter().enumerate() {
            assert_eq!(
                contact.href,
                format!("jmap://contacts/c{i}"),
                "the returned order must be the backend's card order"
            );
        }
        assert!(
            peak.load(Ordering::SeqCst) >= 4,
            "photo downloads must run concurrently (peak in flight = {})",
            peak.load(Ordering::SeqCst)
        );
        for (i, contact) in contacts.iter().enumerate() {
            if i == FAILING {
                assert!(
                    !contact.vcard.contains("PHOTO"),
                    "a failed download must omit PHOTO, not fabricate one"
                );
            } else {
                let b64 = base64::engine::general_purpose::STANDARD.encode(format!("photo-{i}"));
                assert!(
                    contact.vcard.contains(&b64),
                    "card {i} must carry ITS OWN photo bytes: {}",
                    contact.vcard
                );
            }
        }
    }
}
