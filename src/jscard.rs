// src/jscard.rs
// Conversion between the gateway vCard model (crate::vcard) and JSCard
// (RFC 9553) JSON as served by Stalwart's `urn:ietf:params:jmap:contacts`
// capability (RFC 9610 ContactCard objects with "@type": "Card").
//
// The mapping covers: structured names (title/given/given2/surname/credential
// + generation), full name, e-mails, phones (voice/cell/fax features and
// work/home contexts), structured addresses, organizations with units, job
// titles, nicknames, notes, birthdays and anniversaries, photos (as JMAP
// blob references), URLs, spouse/children (personalInfo), department
// (organization units), and FileAs (keyword entry).

use crate::vcard::{self, Adr, Email, Name, Parameter, Tel, Vcard};
use serde_json::{Map, Value, json};

/// Vendor-prefixed extension used by builds before the keyword carrier.
///
/// It is read for compatibility but never written: Stalwart v1.1.0 parses a
/// key containing `/` as a JSON Pointer (RFC 8620 §5.3), so a create fails
/// with `invalidProperties` ("Patch operation failed") and an update with
/// `invalidPatch`. An escaped (`~1`) key is not a known JSContact property
/// and is rejected as "Invalid property."; JSContact itself has no FileAs.
const FILE_AS_EXTENSION: &str = "io.exchange-gateway/fileAs";
/// Keyword prefix under which FileAs is stored. `keywords` is a native
/// JSContact property (RFC 9553 §2.8.5) that Stalwart persists (as vCard
/// `CATEGORIES`), so it survives the backend's vCard round trip.
pub(crate) const FILE_AS_KEYWORD_PREFIX: &str = "file-as:";

/// Carry the existing card's non-FileAs `keywords` into a replacement card.
///
/// `keywords` is the only JSContact property this gateway writes that a client
/// can also own: it holds the FileAs marker AND the user's vCard `CATEGORIES`
/// (Stalwart persists the map as CATEGORIES). An EAS/EWS contact write sends a
/// FULL replacement and models no categories, so without this the first edit
/// from Outlook would null the whole property and silently delete them.
pub(crate) fn preserve_foreign_keywords(
    card: &mut serde_json::Value,
    existing: &serde_json::Value,
) {
    let Some(existing_keywords) = existing.get("keywords").and_then(|k| k.as_object()) else {
        return;
    };
    let foreign: Vec<(&String, &serde_json::Value)> = existing_keywords
        .iter()
        .filter(|(k, _)| !k.starts_with(FILE_AS_KEYWORD_PREFIX))
        .collect();
    if foreign.is_empty() {
        return;
    }
    let mut merged = card
        .get("keywords")
        .and_then(|k| k.as_object())
        .cloned()
        .unwrap_or_default();
    for (k, v) in foreign {
        merged.entry(k.clone()).or_insert_with(|| v.clone());
    }
    card["keywords"] = serde_json::Value::Object(merged);
}

/// Convert a parsed vCard into a JSCard object (RFC 9553).
///
/// `photo_blob_id` may carry an already-uploaded blob id for the contact
/// photo; when the vCard carries inline photo data the caller must upload it
/// first and pass the resulting blob id here.
pub fn vcard_to_jscard(v: &Vcard, uid: &str, photo_blob_id: Option<&str>) -> Value {
    let mut card = Map::new();
    card.insert("@type".into(), json!("Card"));
    card.insert("version".into(), json!("1.0"));
    card.insert("uid".into(), json!(uid));

    // Name: structured components plus the formatted name. JSContact has no
    // top-level `fullName`; the full name is `name/full` (RFC 9553 §2.2.1).
    // Stalwart rejects an unknown top-level property outright, so sending
    // `fullName` failed EVERY contact write that carried a formatted name.
    let mut name_obj = Map::new();
    name_obj.insert("@type".into(), json!("Name"));
    let mut comps = Vec::new();
    if let Some(n) = v.structured_name() {
        let mut push_comp = |kind: &str, value: &str| {
            if !value.is_empty() {
                comps.push(json!({
                    "@type": "NameComponent",
                    "kind": kind,
                    "value": value,
                }));
            }
        };
        push_comp("title", &n.prefix);
        push_comp("given", &n.given);
        push_comp("given2", &n.additional);
        push_comp("surname", &n.family);
        push_comp("credential", &n.suffix);
    }
    let has_components = !comps.is_empty();
    name_obj.insert("components".into(), Value::Array(comps));
    name_obj.insert("isOrdered".into(), json!(true));
    if let Some(fn_val) = v.full_name()
        && !fn_val.is_empty()
    {
        name_obj.insert("full".into(), json!(fn_val));
    }
    if has_components || name_obj.contains_key("full") {
        card.insert("name".into(), Value::Object(name_obj));
    }

    // Emails
    let typed_emails = v.typed_emails();
    if !typed_emails.is_empty() {
        let mut emails = Map::new();
        for (i, e) in typed_emails.iter().enumerate() {
            let contexts = contexts_for(e.has_type("home"), e.has_type("work"));
            let mut obj = Map::new();
            obj.insert("@type".into(), json!("EmailAddress"));
            obj.insert("address".into(), json!(e.email));
            if let Some(c) = contexts {
                obj.insert("contexts".into(), c);
            }
            emails.insert(format!("e{i}"), Value::Object(obj));
        }
        card.insert("emails".into(), Value::Object(emails));
    }

    // Phones
    let typed_phones = v.typed_phones();
    if !typed_phones.is_empty() {
        let mut phones = Map::new();
        for (i, t) in typed_phones.iter().enumerate() {
            let contexts = contexts_for(t.has_type("home"), t.has_type("work"));
            let mut features = Map::new();
            if t.has_type("cell") || t.has_type("mob") {
                features.insert("cell".into(), json!(true));
                features.insert("voice".into(), json!(true));
            } else if t.has_type("fax") {
                features.insert("fax".into(), json!(true));
            } else if t.has_type("pager") {
                features.insert("pager".into(), json!(true));
            } else if t.has_type("video") {
                features.insert("video".into(), json!(true));
            } else {
                features.insert("voice".into(), json!(true));
            }
            let mut obj = Map::new();
            obj.insert("@type".into(), json!("Phone"));
            obj.insert("number".into(), json!(t.number));
            obj.insert("features".into(), Value::Object(features));
            if let Some(c) = contexts {
                obj.insert("contexts".into(), c);
            }
            phones.insert(format!("p{i}"), Value::Object(obj));
        }
        card.insert("phones".into(), Value::Object(phones));
    }

    // Addresses
    let addresses = v.addresses();
    if !addresses.is_empty() {
        let mut addrs = Map::new();
        for (i, a) in addresses.iter().enumerate() {
            let mut obj = Map::new();
            obj.insert("@type".into(), json!("Address"));
            // Spec-faithful StreetComponent kinds (RFC 9555): street text as
            // "name", the PO box as "postOfficeBox", and the extended address
            // as "extension". This gives a lossless vCard round trip.
            let mut street = Map::new();
            for (i, (kind, value)) in [
                ("name", a.street.as_str()),
                ("extension", a.extension.as_str()),
                ("postOfficeBox", a.po_box.as_str()),
            ]
            .into_iter()
            .filter(|(_, v)| !v.is_empty())
            .enumerate()
            {
                street.insert(
                    format!("s{i}"),
                    json!({
                        "@type": "StreetComponent",
                        "kind": kind,
                        "value": value,
                    }),
                );
            }
            if !street.is_empty() {
                obj.insert("street".into(), Value::Object(street));
            }
            if !a.locality.is_empty() {
                obj.insert("locality".into(), json!(a.locality));
            }
            if !a.region.is_empty() {
                obj.insert("region".into(), json!(a.region));
            }
            if !a.postal_code.is_empty() {
                obj.insert("postCode".into(), json!(a.postal_code));
            }
            if !a.country.is_empty() {
                obj.insert("country".into(), json!(a.country));
            }
            match a.context() {
                "home" => {
                    obj.insert("contexts".into(), json!({"home": true}));
                }
                "work" => {
                    obj.insert("contexts".into(), json!({"work": true}));
                }
                _ => {}
            }
            addrs.insert(format!("a{i}"), Value::Object(obj));
        }
        card.insert("addresses".into(), Value::Object(addrs));
    }

    // Organization (+ department/unit). An explicit X-DEPARTMENT is stored
    // as an organization unit (RFC 9555) so it round-trips losslessly.
    let org_comps = v.org().unwrap_or_default();
    let org_name = org_comps.first().cloned().unwrap_or_default();
    let mut units: Vec<String> = org_comps
        .iter()
        .skip(1)
        .filter(|u| !u.is_empty())
        .cloned()
        .collect();
    if let Some(dept) = v.department() {
        let dept = dept.to_string();
        if !dept.is_empty() && !units.contains(&dept) {
            units.push(dept);
        }
    }
    if !org_name.is_empty() || !units.is_empty() {
        let mut obj = Map::new();
        obj.insert("@type".into(), json!("Organization"));
        if !org_name.is_empty() {
            obj.insert("name".into(), json!(org_name));
        }
        if !units.is_empty() {
            obj.insert(
                "units".into(),
                Value::Array(
                    units
                        .iter()
                        .map(|u| json!({"@type": "OrgUnit", "name": u}))
                        .collect(),
                ),
            );
        }
        card.insert("organizations".into(), json!({"o0": Value::Object(obj)}));
    }

    // Job title
    if let Some(title) = v.title()
        && !title.is_empty()
    {
        card.insert(
            "titles".into(),
            json!({
                "t0": {"@type": "Title", "name": title, "organizationId": "o0"},
            }),
        );
    }

    // Note
    if let Some(note) = v.note()
        && !note.is_empty()
    {
        card.insert("note".into(), json!(note));
    }

    // Birthdays / wedding anniversaries via JSCard anniversaries (PartialDate),
    // with the RFC 9555 kinds "birth" and "wedding".
    let mut anni = Map::new();
    if let Some(b) = v.bday()
        && let Some(pd) = parse_partial_date(b)
    {
        anni.insert(
            "birth".into(),
            json!({"@type": "Anniversary", "kind": "birth", "date": pd}),
        );
    }
    if let Some(a) = v.anniversary()
        && let Some(pd) = parse_partial_date(a)
    {
        anni.insert(
            "wedding".into(),
            json!({"@type": "Anniversary", "kind": "wedding", "date": pd}),
        );
    }
    if !anni.is_empty() {
        card.insert("anniversaries".into(), Value::Object(anni));
    }

    // Nicknames
    let nicks = v.nicknames();
    if !nicks.is_empty() {
        card.insert(
            "nicknames".into(),
            json!({
                "n0": {"@type": "Nickname", "name": nicks.join(", ")},
            }),
        );
    }

    // Photo: blob reference if one was uploaded.
    if let Some(blob_id) = photo_blob_id {
        card.insert(
            "media".into(),
            json!({
                "photo0": {"@type": "Media", "kind": "photo", "blobId": blob_id},
            }),
        );
    }

    // URLs (web page)
    if let Some(url) = v.url()
        && !url.is_empty()
    {
        card.insert(
            "onlineServices".into(),
            json!({
                "u0": {"@type": "OnlineService", "service": "URL", "uri": url},
            }),
        );
    }

    // FileAs has no JSContact counterpart, so it rides in a `keywords` entry.
    // `keywords` is a native property Stalwart persists (vCard CATEGORIES),
    // unlike an extension name, which the backend rejects outright.
    if let Some(fa) = v.file_as()
        && !fa.is_empty()
    {
        let mut keywords = Map::new();
        keywords.insert(format!("{FILE_AS_KEYWORD_PREFIX}{fa}"), json!(true));
        card.insert("keywords".into(), Value::Object(keywords));
    }

    // Spouse / children via personalInfo (RFC 9553 §1.4.8).
    let mut personal_info = Map::new();
    if let Some(spouse) = v.spouse()
        && !spouse.is_empty()
    {
        let mut obj = Map::new();
        obj.insert("@type".into(), json!("PersonalInfo"));
        obj.insert("kind".into(), json!("spouse"));
        obj.insert("value".into(), json!(spouse));
        personal_info.insert("spouse".into(), Value::Object(obj));
    }
    for (i, child) in v.children().iter().enumerate() {
        if child.is_empty() {
            continue;
        }
        let mut obj = Map::new();
        obj.insert("@type".into(), json!("PersonalInfo"));
        obj.insert("kind".into(), json!("child"));
        obj.insert("value".into(), json!(child));
        personal_info.insert(format!("child{i}"), Value::Object(obj));
    }
    if !personal_info.is_empty() {
        card.insert("personalInfo".into(), Value::Object(personal_info));
    }

    Value::Object(card)
}

/// Convert a JSCard object (RFC 9553) returned by Stalwart into the gateway
/// vCard model.
pub fn jscard_to_vcard(card: &Value, uid: &str) -> Vcard {
    let mut v = Vcard::default();

    if let Some(uid_val) = card.get("uid").and_then(|u| u.as_str()) {
        v.properties.push(card_uid_prop(uid_val));
    } else {
        v.properties.push(card_uid_prop(uid));
    }

    let full = card
        .get("name")
        .and_then(|n| n.get("full"))
        .and_then(|f| f.as_str())
        // Legacy rows (and other backends) may carry the old top-level key.
        .or_else(|| card.get("fullName").and_then(|f| f.as_str()));
    if let Some(full) = full
        && !full.is_empty()
    {
        v.properties.push(vcard::Property::Fn(vcard::Fn {
            value: full.to_string(),
        }));
    }

    if let Some(name) = card.get("name")
        && let Some(comps) = name.get("components").and_then(|c| c.as_array())
    {
        let mut n = Name::default();
        for comp in comps {
            let kind = comp.get("kind").and_then(|k| k.as_str()).unwrap_or("");
            let value = comp.get("value").and_then(|v| v.as_str()).unwrap_or("");
            match kind {
                "title" => n.prefix = value.to_string(),
                "given" => n.given = value.to_string(),
                "given2" => n.additional = value.to_string(),
                "surname" => n.family = value.to_string(),
                "credential" => n.suffix = value.to_string(),
                _ => {}
            }
        }
        if !n.family.is_empty()
            || !n.given.is_empty()
            || !n.additional.is_empty()
            || !n.prefix.is_empty()
            || !n.suffix.is_empty()
        {
            v.properties.push(vcard::Property::N(n));
        }
    }

    if let Some(emails) = card.get("emails").and_then(|e| e.as_object()) {
        let mut entries: Vec<_> = emails.iter().collect();
        entries.sort_by(|a, b| a.0.cmp(b.0));
        for (_, e) in entries {
            if let Some(addr) = e.get("address").and_then(|a| a.as_str()) {
                let mut params = Vec::new();
                if ctx_has(e, "home") {
                    params.push(Parameter::Type("home".into()));
                }
                if ctx_has(e, "work") {
                    params.push(Parameter::Type("work".into()));
                }
                v.properties.push(vcard::Property::Email(Email {
                    email: addr.to_string(),
                    params,
                }));
            }
        }
    }

    if let Some(phones) = card.get("phones").and_then(|p| p.as_object()) {
        let mut entries: Vec<_> = phones.iter().collect();
        entries.sort_by(|a, b| a.0.cmp(b.0));
        for (_, p) in entries {
            if let Some(num) = p.get("number").and_then(|n| n.as_str()) {
                let mut params = Vec::new();
                let features = p.get("features").and_then(|f| f.as_object());
                let feat = |k: &str| {
                    features
                        .and_then(|f| f.get(k).and_then(|x| x.as_bool()))
                        .unwrap_or(false)
                };
                if feat("cell") {
                    params.push(Parameter::Type("cell".into()));
                }
                if feat("fax") {
                    params.push(Parameter::Type("fax".into()));
                }
                if feat("pager") {
                    params.push(Parameter::Type("pager".into()));
                }
                if feat("video") {
                    params.push(Parameter::Type("video".into()));
                }
                if feat("voice") || params.is_empty() {
                    params.push(Parameter::Type("voice".into()));
                }
                if ctx_has(p, "home") {
                    params.push(Parameter::Type("home".into()));
                }
                if ctx_has(p, "work") {
                    params.push(Parameter::Type("work".into()));
                }
                v.properties.push(vcard::Property::Tel(Tel {
                    number: num.to_string(),
                    params,
                }));
            }
        }
    }

    if let Some(addrs) = card.get("addresses").and_then(|a| a.as_object()) {
        let mut entries: Vec<_> = addrs.iter().collect();
        entries.sort_by(|a, b| a.0.cmp(b.0));
        for (_, a) in entries {
            let mut street = String::new();
            let mut extension = String::new();
            let mut po_box = String::new();
            if let Some(street_map) = a.get("street").and_then(|s| s.as_object()) {
                for comp in street_map.values() {
                    let kind = comp.get("kind").and_then(|k| k.as_str()).unwrap_or("name");
                    let Some(val) = comp.get("value").and_then(|v| v.as_str()) else {
                        continue;
                    };
                    if val.is_empty() {
                        continue;
                    }
                    let target = match kind {
                        "extension" => &mut extension,
                        "postOfficeBox" => &mut po_box,
                        _ => &mut street,
                    };
                    if !target.is_empty() {
                        target.push(' ');
                    }
                    target.push_str(val);
                }
            }
            // Legacy: earlier builds stored the PO box in extraStreet.
            if po_box.is_empty()
                && let Some(extra) = a.get("extraStreet").and_then(|s| s.as_str())
                && extension.is_empty()
            {
                extension = extra.to_string();
            }
            let mut params = Vec::new();
            if ctx_has(a, "home") {
                params.push(Parameter::Type("home".into()));
            }
            if ctx_has(a, "work") {
                params.push(Parameter::Type("work".into()));
            }
            let adr = Adr {
                po_box,
                extension,
                street,
                locality: js_str(a, "locality"),
                region: js_str(a, "region"),
                postal_code: js_str(a, "postCode"),
                country: js_str(a, "country"),
                params,
            };
            if !adr.street.is_empty()
                || !adr.locality.is_empty()
                || !adr.postal_code.is_empty()
                || !adr.country.is_empty()
                || !adr.po_box.is_empty()
                || !adr.extension.is_empty()
            {
                v.properties.push(vcard::Property::Adr(adr));
            }
        }
    }

    if let Some(orgs) = card.get("organizations").and_then(|o| o.as_object())
        && let Some((_, org)) = first_org(orgs)
    {
        let mut comps = Vec::new();
        let name = org.get("name").and_then(|n| n.as_str()).unwrap_or("");
        let mut units_found = Vec::new();
        if let Some(units) = org.get("units").and_then(|u| u.as_array()) {
            for u in units {
                if let Some(u_name) = u.get("name").and_then(|n| n.as_str())
                    && !u_name.is_empty()
                {
                    units_found.push(u_name.to_string());
                }
            }
        }
        if !name.is_empty() || !units_found.is_empty() {
            // Preserve ordering: company name first, department/unit(s) after.
            comps.push(name.to_string());
            comps.extend(units_found);
            v.properties
                .push(vcard::Property::Org(vcard::Org { value: comps }));
        }
    }

    if let Some(titles) = card.get("titles").and_then(|t| t.as_object())
        && let Some((_, t)) = titles.iter().next()
        && let Some(name) = t.get("name").and_then(|n| n.as_str())
        && !name.is_empty()
    {
        v.properties.push(vcard::Property::Title(vcard::Title {
            value: name.to_string(),
        }));
    }

    if let Some(note) = card.get("note").and_then(|n| n.as_str())
        && !note.is_empty()
    {
        v.properties.push(vcard::Property::Note(note.to_string()));
    }

    // Anniversaries: RFC 9553 uses the "kind" key (an earlier revision used
    // "type"); accept both on read.
    if let Some(anni) = card.get("anniversaries").and_then(|a| a.as_object()) {
        fn kind_of(a: &Value) -> &str {
            a.get("kind")
                .and_then(|t| t.as_str())
                .or_else(|| a.get("type").and_then(|t| t.as_str()))
                .unwrap_or("")
        }
        for a in anni.values() {
            let Some(date) = a.get("date") else { continue };
            let Some(year) = date.get("year").and_then(|y| y.as_i64()) else {
                continue;
            };
            let month = date.get("month").and_then(|m| m.as_i64()).unwrap_or(1);
            let day = date.get("day").and_then(|d| d.as_i64()).unwrap_or(1);
            let iso = format!("{:04}{:02}{:02}", year, month, day);
            match kind_of(a) {
                "birth" => v.properties.push(vcard::Property::Bday(iso)),
                "wedding" => v.properties.push(vcard::Property::Anniversary(iso)),
                _ => {}
            }
        }
    }

    if let Some(nicks) = card.get("nicknames").and_then(|n| n.as_object()) {
        for (_, n) in nicks {
            if let Some(name) = n.get("name").and_then(|s| s.as_str())
                && !name.is_empty()
            {
                for part in name.split(',') {
                    let part = part.trim();
                    if !part.is_empty() {
                        v.properties
                            .push(vcard::Property::Nickname(part.to_string()));
                    }
                }
            }
        }
    }

    if let Some(services) = card.get("onlineServices").and_then(|o| o.as_object()) {
        for (_, s) in services {
            if let Some(uri) = s.get("uri").and_then(|u| u.as_str())
                && !uri.is_empty()
            {
                v.properties.push(vcard::Property::Url(uri.to_string()));
            }
        }
    }

    if let Some(info) = card.get("personalInfo").and_then(|p| p.as_object()) {
        for (_, p) in info {
            let kind = p.get("kind").and_then(|k| k.as_str()).unwrap_or("");
            let value = p.get("value").and_then(|v| v.as_str()).unwrap_or("");
            match kind {
                "spouse" => v
                    .properties
                    .push(vcard::Property::Spouse(value.to_string())),
                "child" => v.properties.push(vcard::Property::Child(value.to_string())),
                // Legacy: earlier builds stored the wedding date here.
                "anniversary" => v
                    .properties
                    .push(vcard::Property::Anniversary(value.to_string())),
                _ => {}
            }
        }
    }

    if let Some(fa) = jscard_file_as(card) {
        v.properties.push(vcard::Property::FileAs(fa));
    }

    v
}

/// The EAS `FileAs` a JSCard carries, if any.
///
/// JSContact has no built-in FileAs, so the producer writes it as a
/// `file-as:<value>` keyword entry (persisted by Stalwart as vCard
/// `CATEGORIES`). The pre-keyword vendor extension is still accepted on read.
/// Shared with the round-trip guard so a write that the backend silently drops
/// cannot pass verification.
pub(crate) fn jscard_file_as(card: &Value) -> Option<String> {
    if let Some(keywords) = card.get("keywords").and_then(|k| k.as_object())
        && let Some(fa) = keywords.iter().find_map(|(k, enabled)| {
            if enabled.as_bool() != Some(true) {
                return None;
            }
            k.strip_prefix(FILE_AS_KEYWORD_PREFIX)
                .filter(|fa| !fa.is_empty())
                .map(str::to_string)
        })
    {
        return Some(fa);
    }
    card.get(FILE_AS_EXTENSION)
        .and_then(|v| v.as_str())
        .filter(|fa| !fa.is_empty())
        .map(str::to_string)
}

fn card_uid_prop(uid: &str) -> vcard::Property {
    vcard::Property::Uid(vcard::Uid {
        value: uid.to_string(),
    })
}

fn ctx_has(o: &Value, key: &str) -> bool {
    o.get("contexts")
        .and_then(|c| c.get(key))
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

fn js_str(o: &Value, key: &str) -> String {
    o.get(key)
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string()
}

fn first_org(orgs: &serde_json::Map<String, Value>) -> Option<(&String, &Value)> {
    let mut it = orgs.iter().collect::<Vec<_>>();
    it.sort_by(|a, b| a.0.cmp(b.0));
    it.into_iter().next()
}

fn contexts_for(home: bool, work: bool) -> Option<Value> {
    if home && work {
        Some(json!({"home": true, "work": true}))
    } else if home {
        Some(json!({"home": true}))
    } else if work {
        Some(json!({"work": true}))
    } else {
        None
    }
}

/// Parse "YYYYMMDD" / "YYYY-MM-DD" into a JSCard PartialDate.
fn parse_partial_date(s: &str) -> Option<Value> {
    let digits: String = s.chars().filter(|c| c.is_ascii_digit()).collect();
    let (y, m, d) = match digits.len() {
        8 => (&digits[0..4], &digits[4..6], &digits[6..8]),
        _ => return None,
    };
    let year: i64 = y.parse().ok()?;
    let month: i64 = m.parse().ok()?;
    let day: i64 = d.parse().ok()?;
    Some(json!({
        "@type": "PartialDate",
        "year": year,
        "month": month,
        "day": day,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_vcard() -> Vcard {
        let text = "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:contact-1\r\nN:Smith;John;Quincy;Dr.;Jr.\r\nFN:Dr. John Quincy Smith Jr.\r\nORG:Acme;Engineering\r\nTITLE:Researcher\r\nEMAIL;TYPE=WORK;PREF=1:john@work.example\r\nEMAIL;TYPE=HOME:john@home.example\r\nTEL;TYPE=CELL:+1 555 0100\r\nTEL;TYPE=WORK;TYPE=VOICE:+1 555 0200\r\nTEL;TYPE=HOME;TYPE=FAX:+1 555 0300\r\nADR;TYPE=HOME:;;1 Main St;Springfield;IL;62701;USA\r\nADR;TYPE=WORK:;;2 Corp Ave;Metropolis;NY;10001;USA\r\nNOTE:Hello\\nWorld\r\nBDAY:19700131\r\nNICKNAME:Johnny\r\nURL:https://john.example\r\nX-FILEAS:Smith, John\r\nX-AS-SPOUSE:Jane\r\nX-AS-CHILD:Little\r\nEND:VCARD\r\n";
        vcard::parse_vcard_from_data(text).unwrap()
    }

    #[test]
    fn vcard_to_jscard_full_and_back() {
        let v = sample_vcard();
        let card = vcard_to_jscard(&v, "contact-1", None);
        assert_eq!(card["@type"].as_str(), Some("Card"));

        // Name components
        let comps = card["name"]["components"].as_array().unwrap();
        assert!(
            comps
                .iter()
                .any(|c| c["kind"] == "given" && c["value"] == "John")
        );
        assert!(
            comps
                .iter()
                .any(|c| c["kind"] == "surname" && c["value"] == "Smith")
        );
        assert!(
            comps
                .iter()
                .any(|c| c["kind"] == "given2" && c["value"] == "Quincy")
        );

        // Emails
        let emails = card["emails"].as_object().unwrap();
        assert_eq!(emails.len(), 2);

        // Phones incl. features
        let phones = card["phones"].as_object().unwrap();
        assert_eq!(phones.len(), 3);
        assert!(
            phones
                .values()
                .any(|p| p.get("features").and_then(|f| f.get("cell")) == Some(&json!(true)))
        );

        // Addresses
        let addrs = card["addresses"].as_object().unwrap();
        assert_eq!(addrs.len(), 2);

        // Round-trip back keeps the key fields intact.
        let back = jscard_to_vcard(&card, "contact-1");
        assert_eq!(back.full_name(), Some("Dr. John Quincy Smith Jr."));
        assert_eq!(back.structured_name().unwrap().given, "John");
        assert_eq!(back.structured_name().unwrap().family, "Smith");
        assert_eq!(back.structured_name().unwrap().additional, "Quincy");
        assert_eq!(back.emails().len(), 2);
        assert!(back.typed_phones().iter().any(|t| t.has_type("cell")));
        assert!(back.typed_phones().iter().any(|t| t.has_type("fax")));
        assert_eq!(back.addresses().len(), 2);
        assert_eq!(back.org().unwrap()[..2], ["Acme", "Engineering"]);
        assert_eq!(back.title(), Some("Researcher"));
        assert_eq!(back.note(), Some("Hello\nWorld"));
        assert_eq!(back.bday(), Some("19700131"));
        assert_eq!(back.nicknames(), ["Johnny"]);
        assert_eq!(back.url(), Some("https://john.example"));
        assert_eq!(back.spouse(), Some("Jane"));
        assert_eq!(back.children(), ["Little"]);

        // UIDs of both forms must round-trip.
        assert!(
            back.properties
                .iter()
                .any(|p| matches!(p, vcard::Property::Uid(u) if u.value == "contact-1"))
        );
    }

    #[test]
    fn jscard_emails_follow_lexicographic_key_order() {
        // The emitted vCard property order is part of the vCard bytes and thus
        // the EWS contact ChangeKey; the JSCalendar map key order must be
        // preserved verbatim (`"1"`, `"10"`, `"2"`, …).
        let mut emails = serde_json::Map::new();
        emails.insert("2".into(), json!({"address": "two@example.com"}));
        emails.insert("10".into(), json!({"address": "ten@example.com"}));
        emails.insert("1".into(), json!({"address": "one@example.com"}));
        let card = json!({
            "@type": "Card",
            "uid": "x",
            "emails": Value::Object(emails),
        });
        let v = jscard_to_vcard(&card, "x");
        let order: Vec<&str> = v
            .properties
            .iter()
            .filter_map(|p| match p {
                vcard::Property::Email(e) => Some(e.email.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            order,
            ["one@example.com", "ten@example.com", "two@example.com"]
        );
    }

    #[test]
    fn jscard_handles_missing_optional_fields() {
        let card = json!({
            "@type": "Card",
            "version": "1.0",
            "uid": "x",
            "fullName": "Only Name",
        });
        let v = jscard_to_vcard(&card, "x");
        assert_eq!(v.full_name(), Some("Only Name"));
        assert!(v.addresses().is_empty());
        assert!(v.structured_name().is_none());
    }

    #[test]
    fn po_box_and_extension_roundtrip_via_street_component_kinds() {
        let mut v = Vcard::default();
        v.properties.push(vcard::Property::Fn(vcard::Fn {
            value: "Boxed".into(),
        }));
        v.properties.push(vcard::Property::Adr(Adr {
            po_box: "PO Box 9".into(),
            extension: "Suite 4".into(),
            street: "1 Main St".into(),
            locality: "Town".into(),
            region: String::new(),
            postal_code: "10001".into(),
            country: String::new(),
            params: vec![Parameter::Type("home".into())],
        }));
        let card = vcard_to_jscard(&v, "contact-x", None);
        // Street components must use dedicated kinds; nothing in extraStreet.
        let addr = &card["addresses"]["a0"];
        assert!(addr.get("extraStreet").is_none() || addr["extraStreet"].is_null());
        let street = addr["street"].as_object().unwrap();
        let has_kind = |k: &str, val: &str| {
            street.values().any(|c| {
                c.get("kind").and_then(|x| x.as_str()) == Some(k)
                    && c.get("value").and_then(|x| x.as_str()) == Some(val)
            })
        };
        assert!(has_kind("name", "1 Main St"));
        assert!(has_kind("extension", "Suite 4"));
        assert!(has_kind("postOfficeBox", "PO Box 9"));

        let back = jscard_to_vcard(&card, "contact-x");
        let adr = &back.addresses()[0];
        assert_eq!(adr.po_box, "PO Box 9");
        assert_eq!(adr.extension, "Suite 4");
        assert_eq!(adr.street, "1 Main St");
        assert_eq!(adr.locality, "Town");
    }

    #[test]
    fn wedding_anniversary_uses_kind_wedding_and_reads_kind() {
        let mut v = Vcard::default();
        v.properties
            .push(vcard::Property::Anniversary("19950604".into()));
        let card = vcard_to_jscard(&v, "contact-a", None);
        let anni = card["anniversaries"].as_object().unwrap();
        assert!(
            anni.values()
                .any(|a| a.get("kind").and_then(|k| k.as_str()) == Some("wedding"))
        );

        let back = jscard_to_vcard(&card, "contact-a");
        assert_eq!(back.anniversary(), Some("19950604"));
    }

    #[test]
    fn bday_reads_from_kind_birth() {
        let card = json!({
            "@type": "Card", "version": "1.0", "uid": "u",
            "anniversaries": {
                "k1": {"@type": "Anniversary", "kind": "birth",
                       "date": {"year": 1970, "month": 1, "day": 31}}
            }
        });
        let v = jscard_to_vcard(&card, "u");
        assert_eq!(v.bday(), Some("19700131"));
    }

    #[test]
    fn file_as_uses_a_native_keyword_not_an_extension_name() {
        let mut v = Vcard::default();
        v.properties
            .push(vcard::Property::FileAs("Smith, John".into()));
        let card = vcard_to_jscard(&v, "contact-f", None);
        assert_eq!(card["keywords"]["file-as:Smith, John"], true);
        assert!(
            card.get("io.exchange-gateway/fileAs").is_none(),
            "an extension property is rejected by Stalwart v1.1.0"
        );
        assert!(card.get("keyboardText").is_none());

        let back = jscard_to_vcard(&card, "contact-f");
        assert_eq!(back.file_as(), Some("Smith, John"));

        // The pre-keyword extension is still accepted on read.
        let legacy = json!({
            "@type": "Card", "version": "1.0", "uid": "u",
            "io.exchange-gateway/fileAs": "Doe, Jane"
        });
        assert_eq!(jscard_to_vcard(&legacy, "u").file_as(), Some("Doe, Jane"));
    }

    #[test]
    fn foreign_keywords_survive_a_replacement_that_only_rewrites_file_as() {
        let existing = json!({
            "keywords": {"file-as:Old, Name": true, "work": true, "friend": true}
        });

        // No FileAs in the new card: the stale marker goes, the client's own
        // categories stay (the property must NOT be nulled).
        let mut card = json!({"@type": "Card", "version": "1.0", "uid": "u"});
        preserve_foreign_keywords(&mut card, &existing);
        assert_eq!(card["keywords"], json!({"work": true, "friend": true}));

        // FileAs rewritten: the new marker wins, the categories still stay.
        let mut card = json!({"keywords": {"file-as:New, Name": true}});
        preserve_foreign_keywords(&mut card, &existing);
        assert_eq!(
            card["keywords"],
            json!({"file-as:New, Name": true, "work": true, "friend": true})
        );

        // A card with no foreign keywords is left untouched.
        let only_marker = json!({"keywords": {"file-as:Old, Name": true}});
        let mut card = json!({"@type": "Card"});
        preserve_foreign_keywords(&mut card, &only_marker);
        assert!(card.get("keywords").is_none());
    }

    #[test]
    fn full_name_is_stored_at_name_full() {
        let mut v = Vcard::default();
        v.properties.push(vcard::Property::Fn(vcard::Fn {
            value: "Only Name".into(),
        }));
        let card = vcard_to_jscard(&v, "contact-n", None);
        assert_eq!(card["name"]["full"], "Only Name");
        assert!(
            card.get("fullName").is_none(),
            "`fullName` is not a JSContact property; Stalwart rejects the whole write"
        );
        assert_eq!(
            jscard_to_vcard(&card, "contact-n").full_name(),
            Some("Only Name")
        );

        // Legacy top-level key still reads.
        let legacy = json!({
            "@type": "Card", "version": "1.0", "uid": "u", "fullName": "Jane Doe"
        });
        assert_eq!(jscard_to_vcard(&legacy, "u").full_name(), Some("Jane Doe"));
    }

    #[test]
    fn department_only_becomes_org_units() {
        let mut v = Vcard::default();
        v.properties.push(vcard::Property::Department("R&D".into()));
        let card = vcard_to_jscard(&v, "contact-d", None);
        let org = &card["organizations"]["o0"];
        assert_eq!(org["units"][0]["name"], "R&D");
        assert!(org.get("name").is_none() || org["name"].is_null());

        let back = jscard_to_vcard(&card, "contact-d");
        let org = back.org().unwrap();
        assert_eq!(org[1], "R&D");
        assert!(org[0].is_empty());
    }
}
