#![cfg(test)]
//! Times an engine writes, read as epoch milliseconds, and a line kept
//! whatever time it claims.

use crate::ingest::{claude_line, utc_ms};

#[test]
fn utc_times_parse_to_epoch_milliseconds() {
    assert_eq!(utc_ms("1970-01-01T00:00:00.000Z"), Some(0));
    assert_eq!(utc_ms("2000-03-01T00:00:01.5Z"), Some(951_868_801_500));
    assert_eq!(utc_ms("2026-11-04T05:46:12.345Z"), Some(1_793_771_172_345));
    assert_eq!(utc_ms("2026-11-04 05:46:12"), None);
    // A numeric offset names the same instant.
    assert_eq!(
        utc_ms("2026-11-04T13:46:12.345+08:00"),
        Some(1_793_771_172_345)
    );
    assert_eq!(
        utc_ms("2026-11-04T00:46:12.345-05:00"),
        Some(1_793_771_172_345)
    );
    assert_eq!(
        utc_ms("2026-11-04T05:46:12.345+00:00"),
        Some(1_793_771_172_345)
    );
}

#[test]
fn a_line_is_kept_whatever_time_it_claims() {
    for timestamp in [
        None,
        Some("yesterday"),
        Some("1970-01-01T00:00:00.000Z"),
        Some("99999999999999999-11-04T05:46:12.000Z"),
        Some("2026-11-04T99999999999999999:46:12.000Z"),
    ] {
        let at = timestamp.map_or(String::new(), |at| format!(r#""timestamp":"{at}","#));
        let line = format!(r#"{{"type":"user","uuid":"u9",{at}"message":{{"content":"x"}}}}"#);
        assert_eq!(claude_line(&line).len(), 1, "{timestamp:?}");
    }
}

#[test]
fn utc_ms_is_total() {
    for text in [
        "99999999999999999-11-04T05:46:12.000Z",
        "2026-11-04T99999999999999999:46:12.000Z",
        "2026-11-04T05:99999999999999999:12.000Z",
        "2026-11-04T05:46:99999999999999999.000Z",
        "-99999999999999999-11-04T05:46:12.000Z",
        "10000-01-01T00:00:00.000Z",
        "0-01-01T00:00:00.000Z",
        "2026-11-04T24:00:00.000Z",
        "2026-11-04T05:60:00.000Z",
        "2026-11-04T05:46:12.000+99999999999999999:00",
        "2026-11-04T05:46:12.000+24:00",
    ] {
        assert_eq!(utc_ms(text), None, "{text}");
    }
    // Every byte string of a few shapes: never a panic.
    let pieces = [
        "9",
        "99999999999999999999",
        "-",
        "T",
        ":",
        ".",
        "Z",
        "+",
        "0",
    ];
    for a in pieces {
        for b in pieces {
            for c in pieces {
                let _ = utc_ms(&format!("{a}-{b}-{c}T{a}:{b}:{c}.{a}Z"));
                let _ = utc_ms(&format!("2026-01-01T00:00:00{a}{b}:{c}"));
            }
        }
    }
    assert_eq!(
        utc_ms("9999-12-31T23:59:60.999Z"),
        Some(253_402_300_800_999)
    );
}
