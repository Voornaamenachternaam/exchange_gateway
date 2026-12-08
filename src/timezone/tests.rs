use super::{
    BASE64, Engine, NO_DST, Offset, TZ_BLOB_LEN, TZ_PARAMS_CACHE, Tz, TziSystemTime,
    canonical_iana_id, compute_iana_to_windows_params, decode_eas_timezone_bias,
    decode_eas_timezone_blob, eas_timezone_blob_to_iana, fixed_offset_zone,
    iana_to_eas_timezone_blob, iana_to_windows_display_description, iana_to_windows_params,
    iana_to_windows_timezone_pair, match_rule_weekday_of_month, match_vtimezone_to_iana,
    month_days, render_vtimezone_block, scan_full_year, tzi_offset_minutes_at, write_wchar_name,
};

/// Decode little-endian WORD from a SYSTEMTIME slice at `off`.
fn word(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

/// `(month, weekday, week, hour)` for a Windows TZI SYSTEMTIME.
fn parse_rule(b: &[u8; 16]) -> (u16, u16, u16, u16) {
    (word(b, 2), word(b, 4), word(b, 6), word(b, 8))
}

/// C11: the memo must be transparent — a cached lookup returns exactly
/// what the uncached computation returns, for every spelling (the raw key
/// is kept, so `UTC` and `Etc/UTC` are separate entries with separate
/// results), and repeating a lookup cannot change its answer.
#[test]
fn tz_params_memo_is_transparent_to_the_computation() {
    for zone in [
        "UTC",
        "Etc/UTC",
        "Etc/GMT",
        "GMT",
        "America/New_York",
        "Europe/Berlin",
        "Asia/Kolkata",
        "Australia/Lord_Howe",
        "Pacific/Apia",
        "W. Europe Standard Time",
        "Not/AZone",
        "",
    ] {
        let first = iana_to_windows_params(zone);
        let second = iana_to_windows_params(zone);
        assert_eq!(first, second, "the memo must be stable for {zone:?}");
        assert_eq!(
            first,
            compute_iana_to_windows_params(zone),
            "the memo must equal the computation for {zone:?}"
        );
    }
}

/// C11: the key space is client-controlled, so a MISS must not be
/// memoised — otherwise every invented TZID would pin an entry for the
/// life of the process.
#[test]
fn tz_params_memo_does_not_cache_misses() {
    let bogus = "Not/AZone-C11-Miss";
    assert!(iana_to_windows_params(bogus).is_none());
    TZ_PARAMS_CACHE.run_pending_tasks();
    assert!(
        !TZ_PARAMS_CACHE.contains_key(bogus),
        "a miss must not occupy a cache entry"
    );

    // A hit IS memoised.
    let hit = iana_to_windows_params("Europe/Berlin").expect("Berlin params");
    TZ_PARAMS_CACHE.run_pending_tasks();
    assert!(TZ_PARAMS_CACHE.contains_key("Europe/Berlin"));
    assert_eq!(TZ_PARAMS_CACHE.get("Europe/Berlin"), Some(hit));
}

/// C11: the map is capacity-bounded. Entries are pure, so eviction only
/// costs a recomputation — but an unbounded map is a memory leak a client
/// could drive with distinct TZIDs.
#[test]
fn tz_params_memo_is_capacity_bounded() {
    let params = iana_to_windows_params("UTC").expect("UTC params");
    for i in 0..(TZ_PARAMS_CACHE.policy().max_capacity().unwrap_or(4096) + 1024) {
        TZ_PARAMS_CACHE.insert(format!("bounded-c11-{i}"), params.clone());
    }
    TZ_PARAMS_CACHE.run_pending_tasks();
    assert!(
        TZ_PARAMS_CACHE.entry_count() <= 4096,
        "cache must stay bounded, holds {}",
        TZ_PARAMS_CACHE.entry_count()
    );
}

#[test]
fn iana_to_windows_us_eastern_emits_second_sunday_march() {
    // America/New_York: DST begins 2nd Sunday of March at 02:00 EST (gap),
    // resumes 1st Sunday of November at 02:00 EDT (fold). The Windows TZI
    // wHour is the naive boundary hour in the outgoing phase = 02:00 both
    // directions (US 2007+ rules). Verifies the chrono_tz derivation matches
    // the documented Windows TZI for Eastern time.
    let (bias, _, _, std_date, dst_date, _, dst_bias) =
        iana_to_windows_params("America/New_York").expect("Eastern tz params");

    assert_eq!(bias, 300, "Eastern standard bias is UTC-5 => +300 bias");
    assert_eq!(dst_bias, -60);
    let dst = parse_rule(&dst_date);
    assert_eq!(dst.0, 3, "DST starts in March");
    assert_eq!(dst.1, 0, "DST starts on a Sunday");
    assert_eq!(dst.2, 2, "DST starts on the 2nd Sunday");
    assert_eq!(dst.3, 2, "DST starts at 02:00 (EST gap start)");
    let std = parse_rule(&std_date);
    assert_eq!(std.0, 11, "Standard resumes in November");
    assert_eq!(std.1, 0, "Standard resumes on a Sunday");
    assert_eq!(std.2, 1, "Standard resumes on the 1st Sunday");
    assert_eq!(std.3, 2, "Standard resumes at 02:00 (EDT fold boundary)");
}

#[test]
fn iana_to_windows_santiago_southern_hemisphere_dst() {
    // America/Santiago observes DST Sep→Apr (southern hemisphere). The old
    // hardcoded approximation mis-encoded this as EU (Mar dst / Oct std),
    // i.e. the *reversed* hemisphere. The chrono_tz derivation must place
    // the DST-start month in September/October and the std-resume month in
    // April, with a -04 standard bias / -03 daylight (standard + 60).
    // Chile's autumn resume falls at midnight local (00:00) — a SYSTEMTIME
    // wHour of 0 — which the old `.clamp(1, 23)` erroneously shifted to 01:00;
    // this regression-asserts the boundary survives at 0 (gap #1 / C7 fix).
    let (bias, _, _, std_date, dst_date, _, dst_bias) =
        iana_to_windows_params("America/Santiago").expect("Santiago tz params");

    assert_eq!(bias, 240, "Santiago standard offset is UTC-4 => +240 bias");
    assert_eq!(dst_bias, -60);
    let dst = parse_rule(&dst_date);
    let std = parse_rule(&std_date);
    // DST begins in Sep or Oct, resumes standard in Apr.
    assert!(
        matches!(dst.0, 9 | 10),
        "Santiago DST begins Sep/Oct, got {}",
        dst.0
    );
    assert_eq!(std.0, 4, "Santiago standard resumes in April");
    // The autumn (std-resume) hour is 00:00 — verify the midnight boundary
    // survives the encoder rather than being clamped to 1.
    assert_eq!(
        std.3, 0,
        "Santiago standard resumes at 00:00 (midnight), got {}",
        std.3
    );
    // Sanity: a rule was actually produced (not the zeroed NO_DST).
    assert_ne!(dst_date, NO_DST);
    assert_ne!(std_date, NO_DST);
}

#[test]
fn render_vtimezone_block_us_eastern_is_local_naive_no_z() {
    // The synthesised VTIMEZONE must use *local* wall-clock DTSTART values
    // (RFC 5545 §3.6.5: a UTC-suffixed DTSTART is forbidden inside a
    // VTIMEZONE subcomponent) anchored at the epoch year, with the STANDARD
    // and DAYLIGHT transitions emitted in the right order. This is a direct
    // regression guard for the C13 fix (no trailing `Z`, no offset math).
    let block = render_vtimezone_block("America/New_York").expect("Eastern VTIMEZONE");
    assert!(block.starts_with("BEGIN:VTIMEZONE\r\n"), "block = {block}");
    assert!(block.contains("TZID:America/New_York\r\n"));
    assert!(
        block.contains("BEGIN:DAYLIGHT\r\n") && block.contains("END:DAYLIGHT\r\n"),
        "DAYLIGHT subcomponent missing: {block}"
    );
    assert!(
        block.contains("BEGIN:STANDARD\r\n") && block.contains("END:STANDARD\r\n"),
        "STANDARD subcomponent missing: {block}"
    );
    // No DTSTART inside the VTIMEZONE may carry a UTC `Z` suffix.
    for line in block.lines() {
        if line.starts_with("DTSTART:") {
            assert!(
                !line.ends_with('Z'),
                "VTIMEZONE DTSTART must be local (no Z): {line}"
            );
        }
    }
    // The epoch-year anchor (1970) is the conventional first occurrence for
    // the RRULE; assert the DAYLIGHT DTSTART's month/day reflects the 2nd
    // Sunday of March 1970 (March 8, 1970 was a Sunday).
    assert!(
        block.contains("DTSTART:19700308T020000"),
        "expected 2nd-Sunday-of-March local DTSTART, block = {block}"
    );
}

#[test]
fn render_vtimezone_block_kolkata_fixed_offset_no_dst() {
    // A fixed-offset (no-DST) zone synthesises a single STANDARD
    // subcomponent with no DAYLIGHT block, no RRULE, and a 1970-epoch
    // DTSTART. Guards the fixed-offset branch of render_vtimezone_block.
    let block = render_vtimezone_block("Asia/Kolkata").expect("Kolkata VTIMEZONE");
    assert!(block.contains("BEGIN:STANDARD\r\n"));
    assert!(
        !block.contains("BEGIN:DAYLIGHT\r\n"),
        "Kolkata must not carry a DAYLIGHT subcomponent: {block}"
    );
    assert!(
        !block.contains("RRULE:"),
        "Kolkata fixed-offset block must not carry an RRULE: {block}"
    );
    assert!(block.contains("DTSTART:19700101T000000"));
    assert!(block.contains("TZOFFSETFROM:+0530"));
    assert!(block.contains("TZOFFSETTO:+0530"));
    assert!(!block.contains("\r\nZ\r\n"), "no stray UTC Z: {block}");
}

#[test]
fn iana_to_windows_no_dst_zone_emits_zeroed_transitions() {
    // Asia/Kolkata never observes DST; the blob must carry zeroed
    // StandardDate/DaylightDate so clients treat it as fixed-offset.
    let (bias, _, _, std_date, dst_date, _, dst_bias) =
        iana_to_windows_params("Asia/Kolkata").expect("Kolkata tz params");

    assert_eq!(bias, -330, "IST is UTC+5:30 => -330 bias");
    assert_eq!(dst_bias, 0);
    assert_eq!(std_date, NO_DST);
    assert_eq!(dst_date, NO_DST);
}

#[test]
fn eas_timezone_blob_round_trips_via_decode_for_eastern() {
    // The synthesised base64 EAS Timezone blob must decode back to a bias
    // the EAS->IANA path accepts (i.e. the blob is structurally valid and
    // carries the correct bias for the zone).
    let blob = iana_to_eas_timezone_blob("America/New_York").expect("blob for Eastern");
    let bytes = BASE64.decode(blob.trim()).unwrap();
    assert_eq!(bytes.len(), TZ_BLOB_LEN);
    let bias = i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    assert_eq!(bias, 300);
    // Round-trip the bias via the decoder the EAS parse path uses.
    assert_eq!(decode_eas_timezone_bias(&blob), Some(300));
}

#[test]
fn iana_to_windows_sydney_southern_hemisphere_dst() {
    // Australia/Sydney: DST begins 1st Sunday October at 02:00, resumes
    // standard 1st Sunday April at 03:00 (AEDT +11 / AEST +10).
    let (bias, _, _, std_date, dst_date, _, dst_bias) =
        iana_to_windows_params("Australia/Sydney").expect("Sydney tz params");

    assert_eq!(bias, -600, "AEST is UTC+10 => -600 bias");
    assert_eq!(dst_bias, -60);
    let dst = parse_rule(&dst_date);
    let std = parse_rule(&std_date);
    assert_eq!(dst.0, 10, "Sydney DST begins in October");
    assert_eq!(dst.3, 2, "Sydney DST begins at 02:00 (AEST gap start)");
    assert_eq!(std.0, 4, "Sydney standard resumes in April");
    assert_eq!(
        std.3, 3,
        "Sydney standard resumes at 03:00 (AEDT fold boundary)"
    );
    assert_ne!(dst_date, NO_DST);
    assert_ne!(std_date, NO_DST);
}

#[test]
fn iana_to_windows_london_emits_last_sunday_march() {
    // Europe/London: DST begins last Sunday March 01:00 UTC (02:00 BST),
    // resumes last Sunday October at 02:00. Verifies the EU rules are still
    // produced by the chrono_tz path (not regressed by the rewrite).
    let (bias, _, _, std_date, dst_date, _, dst_bias) =
        iana_to_windows_params("Europe/London").expect("London tz params");

    assert_eq!(bias, 0, "London standard is UTC => 0 bias");
    assert_eq!(dst_bias, -60);
    let dst = parse_rule(&dst_date);
    let std = parse_rule(&std_date);
    assert_eq!(dst.0, 3, "London DST begins in March");
    assert_eq!(dst.2, 5, "last Sunday of March");
    assert_eq!(dst.3, 1, "London DST begins at 01:00 (GMT gap start)");
    assert_eq!(std.0, 10, "London standard resumes in October");
    assert_eq!(std.2, 5, "last Sunday of October");
    assert_eq!(
        std.3, 2,
        "London standard resumes at 02:00 (BST fold boundary)"
    );
}

/// The 172-byte `TimeZone` structure of [MS-ASDTYPE] §2.7.6, built from a
/// decoded field set — the inverse of `decode_eas_timezone_blob` and the
/// exact wire form the [MS-ASCAL] §2.2.2.44 examples carry.
fn build_tzi_blob(
    bias: i32,
    std_name: &str,
    std_rule: TziSystemTime,
    dst_name: &str,
    dst_rule: TziSystemTime,
    dst_bias: i32,
) -> String {
    let mut bytes = vec![0u8; TZ_BLOB_LEN];
    bytes[0..4].copy_from_slice(&bias.to_le_bytes());
    write_wchar_name(&mut bytes, 4, std_name);
    bytes[68..84].copy_from_slice(&std_rule_bytes(std_rule));
    // StandardBias: 0 in every real Windows TZI.
    bytes[84..88].copy_from_slice(&0i32.to_le_bytes());
    write_wchar_name(&mut bytes, 88, dst_name);
    bytes[152..168].copy_from_slice(&std_rule_bytes(dst_rule));
    bytes[168..172].copy_from_slice(&dst_bias.to_le_bytes());
    BASE64.encode(bytes)
}

fn std_rule_bytes(rule: TziSystemTime) -> [u8; 16] {
    let mut b = [0u8; 16];
    for (off, v) in [
        (0, rule.year),
        (2, rule.month),
        (4, rule.day_of_week),
        (6, rule.day),
        (8, rule.hour),
        (10, rule.minute),
        (12, rule.second),
        (14, rule.millisecond),
    ] {
        b[off..off + 2].copy_from_slice(&v.to_le_bytes());
    }
    b
}

/// [MS-ASCMD]/[MS-DTYP] rule form: `wYear=0` recurrence.
fn rule(month: u16, day_of_week: u16, day: u16, hour: u16) -> TziSystemTime {
    TziSystemTime {
        year: 0,
        month,
        day_of_week,
        day,
        hour,
        minute: 0,
        second: 0,
        millisecond: 0,
    }
}

/// The Windows `TZI` rules for a zone, as an assertion-friendly tuple.
fn expected_tzi(iana: &str) -> (i32, TziSystemTime, TziSystemTime, i32) {
    let (bias, _, _, std, dst, _, dst_bias) =
        iana_to_windows_params(iana).unwrap_or_else(|| panic!("params for {iana}"));
    (
        bias,
        TziSystemTime::from_le_bytes(std),
        TziSystemTime::from_le_bytes(dst),
        dst_bias,
    )
}

#[test]
fn eas_timezone_blob_decodes_full_structure() {
    // The [MS-ASDTYPE] §2.7.6 decode must surface every field, not just the
    // bias: names, both transition records and both bias deltas.
    let blob = build_tzi_blob(
        480,
        "Pacific Standard Time",
        rule(11, 0, 1, 2),
        "Pacific Daylight Time",
        rule(3, 0, 2, 2),
        -60,
    );
    let decoded = decode_eas_timezone_blob(&blob).expect("decodable 172-byte TZI");
    assert_eq!(decoded.bias, 480);
    assert_eq!(decoded.standard_name, "Pacific Standard Time");
    assert_eq!(decoded.daylight_name, "Pacific Daylight Time");
    assert_eq!(decoded.standard_bias, 0);
    assert_eq!(decoded.daylight_bias, -60);
    assert_eq!(decoded.standard_date, rule(11, 0, 1, 2));
    assert_eq!(decoded.daylight_date, rule(3, 0, 2, 2));
}

#[test]
fn eas_blob_with_registry_names_decodes_to_matching_iana_zone() {
    // A registry-name blob (the form Classic Outlook / Outlook Android emit
    // for their Windows zones) must resolve to the zone whose DST rules
    // the blob actually carries.
    let blob = build_tzi_blob(
        480,
        "Pacific Standard Time",
        rule(11, 0, 1, 2),
        "Pacific Daylight Time",
        rule(3, 0, 2, 2),
        -60,
    );
    assert_eq!(
        eas_timezone_blob_to_iana(&blob).as_deref(),
        Some("America/Los_Angeles")
    );
}

#[test]
fn eas_blob_with_display_names_decodes_by_dst_rules_not_fixed_offset() {
    // [MS-ASDTYPE] §3.6.6's example `TimeZone` blob carries Windows
    // DISPLAY names ("(GMT-08:00) Pacific Time (US & C" in the legacy
    // spelling) rather than registry ids. The name is unresolvable, so
    // the old decode degraded to `Etc/GMT+8` — a fixed UTC-8 zone that
    // silently drops Pacific DST and shifts every summer event by an
    // hour. The structural matcher must instead read the blob's own
    // (bias, DST rules, DST bias) and resolve America/Los_Angeles.
    let blob = build_tzi_blob(
        480,
        "(GMT-08:00) Pacific Time (US & C",
        rule(11, 0, 1, 2),
        "(GMT-08:00) Pacific Time (US & C",
        rule(3, 0, 2, 2),
        -60,
    );
    assert_eq!(
        eas_timezone_blob_to_iana(&blob).as_deref(),
        Some("America/Los_Angeles"),
        "display-name blob must resolve by its DST rules, not collapse to Etc/GMT+8"
    );
}

#[test]
fn eas_blob_with_display_names_europe_resolves_dst_zone() {
    // The classic Berlin/Amsterdam breakage: a "(GMT+01:00) Amsterdam,
    // Berlin, Bern, Rome, Stockholm, Vienna"-style blob must resolve to
    // a REAL EU DST zone — NOT to fixed Etc/GMT-1, which silently drops
    // DST and shifts every summer event by an hour. The Windows registry
    // has several structurally identical +01:00/+02:00 EU zones
    // (W. Europe / Romance / Central Europe …), so without a resolvable
    // name hint the exact spelling is an equivalence-class pick; the
    // guaranteed properties are (1) not a fixed Etc zone, and (2) rules
    // byte-identical to the blob's EU rules (last Sunday March 02:00 /
    // last Sunday October 03:00, ±60 DST delta).
    let blob = build_tzi_blob(
        -60,
        "(GMT+01:00) Amsterdam, Berlin, Bern, Rome, Stockholm, Vienna",
        rule(10, 0, 5, 3),
        "(GMT+02:00) Amsterdam, Berlin, Bern, Rome, Stockholm, Vienna",
        rule(3, 0, 5, 2),
        -60,
    );
    let iana = eas_timezone_blob_to_iana(&blob).expect("must resolve");
    assert!(
        !fixed_offset_zone(&iana),
        "display-name blob collapsed to fixed-offset zone {iana} (DST silently dropped)"
    );
    let (bias, std_rule, dst_rule, dst_bias) = expected_tzi(&iana);
    assert_eq!(bias, -60, "resolved zone must be the +01:00 EU cluster");
    assert_eq!(dst_bias, -60, "resolved zone must observe one-hour DST");
    assert_eq!(dst_rule.month, 3, "EU DST begins in March");
    assert_eq!(dst_rule.day, 5, "last Sunday of March");
    assert_eq!(dst_rule.hour, 2, "02:00 CET outgoing");
    assert_eq!(std_rule.month, 10, "EU standard resumes in October");
    assert_eq!(std_rule.day, 5, "last Sunday of October");
    assert_eq!(std_rule.hour, 3, "03:00 CEST outgoing");
}

#[test]
fn eas_blob_fixed_date_transitions_normalise_to_rule_form() {
    // Some Android OEM EAS stacks encode the transitions as fixed-date
    // SYSTEMTIMEs (`wYear != 0`). The matcher normalises them to the
    // equivalent rule form so such blobs still resolve.
    let fixed = TziSystemTime {
        year: 2025,
        month: 3,
        day_of_week: 0,
        day: 9,
        hour: 2,
        ..TziSystemTime::default()
    };
    let blob = build_tzi_blob(
        480,
        "Pacific Standard Time",
        rule(11, 0, 1, 2),
        "Pacific Daylight Time",
        fixed,
        -60,
    );
    assert_eq!(
        eas_timezone_blob_to_iana(&blob).as_deref(),
        Some("America/Los_Angeles")
    );
}

#[test]
fn eas_blob_no_dst_zeroed_blob_decodes_fixed_offset() {
    // An all-zero transition pair (no DST) with a non-zero bias resolves
    // to the matching fixed-offset zone, and a zero bias to UTC. Bias is
    // minutes WEST of UTC, so India's +05:30 is -330.
    let blob = build_tzi_blob(
        -330,
        "India Standard Time",
        TziSystemTime::default(),
        "India Standard Time",
        TziSystemTime::default(),
        0,
    );
    assert_eq!(
        eas_timezone_blob_to_iana(&blob).as_deref(),
        Some("Asia/Kolkata")
    );
    let utc_blob = build_tzi_blob(
        0,
        "UTC",
        TziSystemTime::default(),
        "UTC",
        TziSystemTime::default(),
        0,
    );
    assert_eq!(eas_timezone_blob_to_iana(&utc_blob).as_deref(), Some("UTC"));
}

#[test]
fn half_hour_dst_zone_encodes_dst_bias() {
    // Australia/Lord_Howe shifts only +30 minutes for DST
    // (+10:30/+11:00). The blob must carry DaylightBias=-30 — the old
    // `standard+60` assumption produced -60 and moved every Lord Howe
    // summer event by half an hour.
    let (bias, _, _, std_date, dst_date, _, dst_bias) =
        iana_to_windows_params("Australia/Lord_Howe").expect("Lord Howe params");
    assert_eq!(bias, -630, "LHST is UTC+10:30 => -630 bias");
    assert_eq!(dst_bias, -30, "Lord Howe DST delta is +30 minutes");
    assert_ne!(std_date, NO_DST);
    assert_ne!(dst_date, NO_DST);
}

#[test]
fn every_windows_timezone_blob_round_trips_to_same_iana() {
    // The §14 proof test: EVERY Windows timezone id the clients can emit
    // maps to an IANA zone, the zone synthesizes a 172-byte TZI blob,
    // and decoding that blob resolves back to the SAME IANA zone —
    // names and DST rules agreeing end to end.
    use strum::IntoEnumIterator;
    use windows_timezones::WindowsTimezone;

    let mut checked = 0;
    let mut failures = Vec::new();
    for variant in WindowsTimezone::iter() {
        let iana = canonical_iana_id(variant.tzdb_id());
        let Some(blob) = iana_to_eas_timezone_blob(iana) else {
            failures.push(format!("{iana}: no blob"));
            continue;
        };
        let decoded = match eas_timezone_blob_to_iana(&blob) {
            Some(z) => z,
            None => {
                failures.push(format!("{iana}: decode returned None"));
                continue;
            }
        };
        if decoded != iana {
            failures.push(format!("{iana}: decoded as {decoded}"));
            continue;
        }
        checked += 1;
    }
    assert!(
        failures.is_empty(),
        "{} of {} zones failed round-trip:\n{}",
        failures.len(),
        WindowsTimezone::iter().count(),
        failures.join("\n")
    );
    assert_eq!(checked, WindowsTimezone::iter().count());
}

#[test]
fn tzi_blob_offsets_match_chrono_tz_ground_truth() {
    // The no-offset-drift proof: for a representative spread of zones —
    // northern/southern DST, half-hour DST delta, half-hour standard
    // offset, no-DST — the offset the Windows TZI blob prescribes must
    // equal the offset chrono_tz (the tzdb ground truth) reports, at
    // wall-clock samples across BOTH the standard and the daylight
    // phases of the reference year.
    let zones = [
        "America/Los_Angeles",
        "America/New_York",
        "Europe/Berlin",
        "Europe/Amsterdam",
        "Europe/London",
        "Australia/Sydney",
        "America/Santiago",
        "Australia/Lord_Howe",
        "Asia/Kolkata",
        "Asia/Tokyo",
        "Pacific/Chatham",
        "America/Sao_Paulo",
    ];
    let mut failures = Vec::new();
    for iana in zones {
        let tz: Tz = iana.parse().expect("parseable IANA id");
        let Some(b64) = iana_to_eas_timezone_blob(iana) else {
            failures.push(format!("{iana}: no blob"));
            continue;
        };
        let Some(blob) = decode_eas_timezone_blob(&b64) else {
            failures.push(format!("{iana}: blob did not decode"));
            continue;
        };
        // Sample the 1st and 15th of every month at 09:00 and 21:00 —
        // 48 samples spanning both daily halves and both DST phases.
        for (month, day) in (1..=12u32).flat_map(|m| [(m, 1u32), (m, 15u32)]) {
            for hour in [9u32, 21u32] {
                let ndt = chrono::NaiveDate::from_ymd_opt(2025, month, day)
                    .and_then(|d| d.and_hms_opt(hour, 0, 0))
                    .expect("valid sample date");
                let tzi_minutes = tzi_offset_minutes_at(&blob, ndt);
                let chrono_minutes = ndt
                    .and_local_timezone(tz)
                    .earliest()
                    .map(|dt| dt.offset().fix().local_minus_utc() / 60);
                if chrono_minutes != Some(tzi_minutes) {
                    failures.push(format!(
                            "{iana} {month:02}-{day:02}T{hour:02}:00: TZI says {tzi_minutes}, chrono_tz says {chrono_minutes:?}"
                        ));
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "offset drift detected:\n{}",
        failures.join("\n")
    );
}

#[test]
fn vtimezone_structural_match_resolves_exchange_display_tzid() {
    // The [MS-ASCMD]-documented Exchange iCalendar TZID form ("(GMT-08.00)
    // Pacific Time (US & Canada)/Tijuana") with its authoritative
    // VTIMEZONE: the block's STANDARD/DAYLIGHT rules identify
    // America/Los_Angeles even though the TZID string is unparseable.
    let block = "BEGIN:VTIMEZONE\r\n\
             TZID:(GMT-08.00) Pacific Time (US & Canada)/Tijuana\r\n\
             BEGIN:STANDARD\r\n\
             DTSTART:16010101T020000\r\n\
             TZOFFSETFROM:-0700\r\n\
             TZOFFSETTO:-0800\r\n\
             RRULE:FREQ=YEARLY;BYDAY=1SU;BYMONTH=11\r\n\
             END:STANDARD\r\n\
             BEGIN:DAYLIGHT\r\n\
             DTSTART:16010101T020000\r\n\
             TZOFFSETFROM:-0800\r\n\
             TZOFFSETTO:-0700\r\n\
             RRULE:FREQ=YEARLY;BYDAY=2SU;BYMONTH=3\r\n\
             END:DAYLIGHT\r\n\
             END:VTIMEZONE\r\n";
    assert_eq!(
        match_vtimezone_to_iana(block).as_deref(),
        Some("America/Los_Angeles")
    );
}

#[test]
fn vtimezone_structural_match_resolves_eu_zone() {
    // EU form: last-Sunday March / last-Sunday October with the
    // 02:00/03:00 outgoing-phase wall clocks, +01:00/+02:00 offsets.
    let block = "BEGIN:VTIMEZONE\r\n\
             TZID:Custom-W-Europe\r\n\
             BEGIN:STANDARD\r\n\
             DTSTART:19701025T030000\r\n\
             TZOFFSETFROM:+0200\r\n\
             TZOFFSETTO:+0100\r\n\
             RRULE:FREQ=YEARLY;BYDAY=-1SU;BYMONTH=10\r\n\
             END:STANDARD\r\n\
             BEGIN:DAYLIGHT\r\n\
             DTSTART:19700329T020000\r\n\
             TZOFFSETFROM:+0100\r\n\
             TZOFFSETTO:+0200\r\n\
             RRULE:FREQ=YEARLY;BYDAY=-1SU;BYMONTH=3\r\n\
             END:DAYLIGHT\r\n\
             END:VTIMEZONE\r\n";
    let matched = match_vtimezone_to_iana(block).expect("resolvable");
    // The structurally identical W. Europe / Central Europe zones — the
    // matcher must land on a zone whose rules ARE the EU rules (verified
    // via its own synthesized params), not any +01:00 zone.
    let (_, std_rule, dst_rule, dst_bias) = expected_tzi(&matched);
    assert_eq!(std_rule.month, 10);
    assert_eq!(std_rule.day, 5, "last Sunday of October");
    assert_eq!(std_rule.hour, 3, "03:00 CEST outgoing");
    assert_eq!(dst_rule.month, 3);
    assert_eq!(dst_rule.day, 5, "last Sunday of March");
    assert_eq!(dst_rule.hour, 2, "02:00 CET outgoing");
    assert_eq!(dst_bias, -60);
}

#[test]
fn vtimezone_structural_match_fixed_offset_block() {
    // A VTIMEZONE with only a STANDARD subcomponent (+05:30) resolves to
    // the matching fixed-offset zone.
    let block = "BEGIN:VTIMEZONE\r\n\
             TZID:Custom-Kolkata\r\n\
             BEGIN:STANDARD\r\n\
             DTSTART:19700101T000000\r\n\
             TZOFFSETFROM:+0530\r\n\
             TZOFFSETTO:+0530\r\n\
             END:STANDARD\r\n\
             END:VTIMEZONE\r\n";
    assert_eq!(
        match_vtimezone_to_iana(block).as_deref(),
        Some("Asia/Kolkata")
    );
}

#[test]
fn tzi_offset_evaluator_us_eastern_window() {
    // Reference evaluator spot-check: US Eastern 2025 DST window is
    // [Mar 9 02:00, Nov 2 02:00). Outside it UTC-5, inside it UTC-4.
    let blob = build_tzi_blob(
        300,
        "Eastern Standard Time",
        rule(11, 0, 1, 2),
        "Eastern Daylight Time",
        rule(3, 0, 2, 2),
        -60,
    );
    let at = |s: &str| chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S").unwrap();
    let blob = decode_eas_timezone_blob(&blob).expect("decodable");
    // Offsets are minutes EAST of UTC (chrono's `local_minus_utc`
    // convention): Eastern standard is -300, Eastern daylight is -240.
    assert_eq!(
        tzi_offset_minutes_at(&blob, at("2025-03-08T09:00:00")),
        -300
    );
    assert_eq!(
        tzi_offset_minutes_at(&blob, at("2025-03-09T03:00:00")),
        -240
    );
    assert_eq!(
        tzi_offset_minutes_at(&blob, at("2025-07-04T12:00:00")),
        -240
    );
    assert_eq!(
        tzi_offset_minutes_at(&blob, at("2025-11-01T12:00:00")),
        -240
    );
    assert_eq!(
        tzi_offset_minutes_at(&blob, at("2025-11-02T03:00:00")),
        -300
    );
}

#[test]
fn tzi_offset_evaluator_southern_hemisphere_wrapping_window() {
    // Southern-hemisphere DST wraps the new year: Sydney is in DST for
    // Jan–Apr and Oct–Dec. The evaluator's window logic must keep both
    // legs at +11:00.
    let blob = build_tzi_blob(
        -600,
        "AUS Eastern Standard Time",
        rule(4, 0, 1, 3),
        "AUS Eastern Daylight Time",
        rule(10, 0, 1, 2),
        -60,
    );
    let at = |s: &str| chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S").unwrap();
    let blob = decode_eas_timezone_blob(&blob).expect("decodable");
    // East-positive: AEST is +600, AEDT is +660, and the wrap keeps both
    // summer legs (January, December) at +660.
    assert_eq!(tzi_offset_minutes_at(&blob, at("2025-01-15T09:00:00")), 660);
    assert_eq!(tzi_offset_minutes_at(&blob, at("2025-06-15T09:00:00")), 600);
    assert_eq!(tzi_offset_minutes_at(&blob, at("2025-12-15T09:00:00")), 660);
}

#[test]
fn iana_to_windows_timezone_pair_is_a_matched_variant_pair() {
    // EWS renders `t:StartTimeZone Id="…" Name="…"` — the registry id and
    // the display description must come from the SAME Windows zone, never
    // two independently-resolved lookups. Cross-check the pair against
    // the crate's own variant for the same zone, and the UTC-class
    // collapse onto the canonical "UTC" registry id.
    let (id, name) =
        iana_to_windows_timezone_pair("America/Los_Angeles").expect("LA pair resolves");
    assert_eq!(id, "Pacific Standard Time");
    assert_eq!(
        name,
        iana_to_windows_display_description("America/Los_Angeles").expect("description resolves"),
        "pair Name must equal the variant's display description"
    );
    assert_ne!(id, name, "id and Name are distinct attribute roles");

    for utc_class in ["UTC", "Etc/UTC", "Etc/GMT", "GMT"] {
        let (id, _) = iana_to_windows_timezone_pair(utc_class)
            .unwrap_or_else(|| panic!("{utc_class}: pair must resolve"));
        assert_eq!(
            id, "UTC",
            "{utc_class}: UTC-class zones share one registry id"
        );
    }

    assert_eq!(
        iana_to_windows_timezone_pair("Not/A_Real_Zone"),
        None,
        "unresolvable zone yields no pair"
    );
}

#[test]
fn out_of_range_years_do_not_panic() {
    // Years outside chrono's supported range make `from_ymd_opt` return
    // None; the helpers must return a neutral value, never unwrap or
    // overflow (`year.saturating_add(1)`).
    assert_eq!(month_days(300_000, 12), 28);
    assert_eq!(match_rule_weekday_of_month(300_000, 1, 0, 1), 1);
    assert_eq!(
        scan_full_year(chrono_tz::UTC, 300_000, 0, 60),
        (NO_DST, NO_DST)
    );

    assert_eq!(month_days(i32::MAX, 12), 28);
    assert_eq!(match_rule_weekday_of_month(i32::MAX, 1, 0, 1), 1);
    assert_eq!(
        scan_full_year(chrono_tz::UTC, i32::MAX, 0, 60),
        (NO_DST, NO_DST)
    );
}
