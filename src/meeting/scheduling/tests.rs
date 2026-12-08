use super::{DateTime, Utc, format_ical_datetime};

#[test]
fn test_format_ical_datetime() {
    let dt = DateTime::parse_from_rfc3339("2024-01-15T10:30:00Z")
        .unwrap()
        .with_timezone(&Utc);
    assert_eq!(format_ical_datetime(dt), "20240115T103000Z");
}
