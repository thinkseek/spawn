//! Host memory report from `/proc/meminfo` for `GET /api/fleet`.

use std::path::Path;

use serde_json::{Value, json};

const MIB: u64 = 1024 * 1024;
pub(crate) const WARN_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MIN_WARN_BYTES: u64 = 128 * MIB;

pub(crate) fn warn_bytes_for_total(total_bytes: Option<u64>) -> u64 {
    let Some(total) = total_bytes.filter(|&b| b > 0) else {
        return WARN_BYTES;
    };
    let floor = MIN_WARN_BYTES.min((total / 2).max(1));
    (total / 5).clamp(floor.min(WARN_BYTES), WARN_BYTES)
}

fn parse_meminfo(text: &str) -> (Option<u64>, Option<u64>) {
    (
        crate::disk::meminfo_bytes(text, "MemAvailable"),
        crate::disk::meminfo_bytes(text, "MemTotal"),
    )
}

pub(crate) fn report() -> Value {
    report_of(Path::new("/proc/meminfo"))
}

fn report_of(path: &Path) -> Value {
    let (available, total) = std::fs::read_to_string(path)
        .map(|text| parse_meminfo(&text))
        .unwrap_or_default();
    report_for(available, total)
}

fn report_for(available: Option<u64>, total: Option<u64>) -> Value {
    json!({
        "available_bytes": available,
        "total_bytes": total,
        "warn_bytes": warn_bytes_for_total(total),
    })
}

#[cfg(test)]
mod tests {
    use super::{MIB, WARN_BYTES, parse_meminfo, report_for, report_of, warn_bytes_for_total};
    use serde_json::json;
    use std::path::Path;

    #[test]
    fn meminfo_parsing_report_and_warn_bytes_clamping_contract() {
        let text = "MemTotal:       65536000 kB\nMemFree:         1000 kB\n\
                    MemAvailable:    8388608 kB\nBuffers:          12 kB\n";
        assert_eq!(
            parse_meminfo(text),
            (Some(8_388_608 * 1024), Some(65_536_000 * 1024))
        );
        assert_eq!(parse_meminfo("MemTotal: 10 kB\n"), (None, Some(10_240)));
        assert_eq!(
            parse_meminfo("MemAvailableX: 5 kB\nMemTotal: 7 MB\n"),
            (None, None)
        );

        let here = report_of(Path::new("/proc/meminfo"));
        if Path::new("/proc/meminfo").exists() {
            assert!(here["available_bytes"].as_u64().is_some_and(|b| b > 0));
            assert!(here["total_bytes"].as_u64().is_some_and(|b| b > 0));
            assert_eq!(
                here["warn_bytes"],
                json!(warn_bytes_for_total(here["total_bytes"].as_u64()))
            );
        }
        assert_eq!(
            report_of(Path::new("/no/such/meminfo")),
            json!({"available_bytes": null, "total_bytes": null, "warn_bytes": WARN_BYTES})
        );

        let thin_text = "MemTotal:         984064 kB\nMemAvailable:     524288 kB\n";
        let (thin_avail, thin_total) = parse_meminfo(thin_text);
        let thin_report = report_for(thin_avail, thin_total);
        let thin_warn = thin_report["warn_bytes"].as_u64().unwrap();
        assert_eq!((thin_total, thin_warn), (Some(961 * MIB), (961 * MIB) / 5));
        assert!(512 * MIB > thin_warn && 128 * MIB < thin_warn);
        assert_eq!(
            thin_report,
            json!({"available_bytes": 512 * MIB, "total_bytes": 961 * MIB, "warn_bytes": (961 * MIB) / 5})
        );

        let (la, lt) = parse_meminfo("MemTotal:       67108864 kB\nMemAvailable:    8388608 kB\n");
        assert_eq!(
            (lt, report_for(la, lt)["warn_bytes"].clone()),
            (Some(64 * 1024 * MIB), json!(WARN_BYTES))
        );

        let fixture = std::env::temp_dir().join(format!(
            "spawn-memory-test-{}-{:?}.txt",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::write(&fixture, thin_text).unwrap();
        let file_report = report_of(&fixture);
        let _ = std::fs::remove_file(&fixture);
        assert_eq!(file_report, thin_report);

        let gib = 1024 * MIB;
        for (input, expected) in [
            (None, WARN_BYTES),
            (Some(0), WARN_BYTES),
            (Some(20 * gib), WARN_BYTES),
            (Some(640 * MIB), 128 * MIB),
            (Some(512 * MIB), 128 * MIB),
            (Some(256 * MIB), 128 * MIB),
            (Some(100 * MIB), 50 * MIB),
            (Some(1), 1),
        ] {
            assert_eq!(warn_bytes_for_total(input), expected, "{input:?}");
        }
    }
}
