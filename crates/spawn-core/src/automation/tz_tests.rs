use super::*;

#[test]
fn posix_offset_parser_rejects_overflow_and_out_of_range() {
    assert!(parse_posix_signed_hms("9999999999").is_err());
    assert!(parse_posix_signed_hms("999999999999999999999999").is_err());
    assert!(parse_posix_signed_hms("168:00:00").is_err());
    assert!(parse_posix_signed_hms("8:60").is_err());
    assert!(parse_posix_signed_hms("8:0:60").is_err());
    assert_eq!(
        parse_posix_signed_hms("-8:30:15").expect("valid offset"),
        (-8 * 3600 - 30 * 60 - 15, "")
    );
}

#[test]
fn tzif_rejects_malformed_size_headers_without_panicking() {
    let mut bytes = vec![0u8; 44];
    bytes[0..4].copy_from_slice(b"TZif");
    bytes[4] = b'2';
    for at in [20, 24, 28, 32, 36, 40] {
        bytes[at..at + 4].copy_from_slice(&u32::MAX.to_be_bytes());
    }
    assert!(parse_tzif_v2(&bytes).is_err());
    assert!(parse_tzif_v2(&bytes[..43]).is_err());
}

#[test]
fn resolve_local_detects_fall_overlap_beyond_utc_plus_12() {
    let tz = TimeZoneSpec::resolve("Pacific/Auckland", None).expect("Auckland");
    let local = CivilDateTime {
        year: 2026,
        month: 4,
        day: 5,
        hour: 2,
        minute: 30,
        second: 0,
    };
    let resolution = tz.resolve_local(local);
    let LocalResolution::FallOverlap {
        first_epoch_ms,
        second_epoch_ms,
    } = resolution
    else {
        panic!("expected FallOverlap, got {resolution:?}");
    };
    assert_eq!(second_epoch_ms - first_epoch_ms, 3_600_000);
    assert!(first_epoch_ms < second_epoch_ms);
}
