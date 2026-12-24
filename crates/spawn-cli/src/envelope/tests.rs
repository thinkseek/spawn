//! Unit tests for resource-envelope settings and `host.envelope` record matching.

use std::collections::HashMap;

use serde_json::json;

use super::{ActiveEnvelope, EnvelopeMode, EnvelopeSettings, envelope_record_matches, parse_size};

fn env_map(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
    let map: HashMap<String, String> = pairs
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect();
    move |k: &str| map.get(k).cloned()
}

#[test]
fn settings_parse_defaults_sizes_and_refuse_inconsistent_bounds() {
    let def = EnvelopeSettings::from_lookup(&env_map(&[])).expect("defaults");
    assert_eq!(def.mode, EnvelopeMode::Systemd);
    assert_eq!(def.slice, "spawn.slice");
    assert_eq!(def.slice_high, 16 * 1024 * 1024 * 1024);
    assert_eq!(def.slice_max, 20 * 1024 * 1024 * 1024);
    assert_eq!(def.cpu_weight, 50);
    assert_eq!(def.exec.high, 10 * 1024 * 1024 * 1024);
    assert_eq!(def.exec.max, 12 * 1024 * 1024 * 1024);
    assert_eq!(def.exec.swap, 4 * 1024 * 1024 * 1024);
    assert_eq!(def.gate.high, 10 * 1024 * 1024 * 1024);
    assert_eq!(def.gate.max, 12 * 1024 * 1024 * 1024);
    assert_eq!(def.gate.swap, 4 * 1024 * 1024 * 1024);

    assert_eq!(parse_size("512", false).unwrap(), 512);
    assert_eq!(parse_size("4K", false).unwrap(), 4096);
    assert_eq!(parse_size("96M", false).unwrap(), 96 * 1024 * 1024);
    assert_eq!(parse_size("12G", false).unwrap(), 12 * 1024 * 1024 * 1024);
    assert_eq!(parse_size("1T", false).unwrap(), 1024_u64.pow(4));
    assert_eq!(parse_size("0", true).unwrap(), 0);
    assert!(parse_size("0", false).is_err());
    assert!(parse_size("12X", false).is_err());

    let custom = EnvelopeSettings::from_lookup(&env_map(&[
        ("SPAWN_SLICE", "bb029_1.slice"),
        ("SPAWN_SLICE_MEMORY_HIGH", "128M"),
        ("SPAWN_SLICE_MEMORY_MAX", "144M"),
        ("SPAWN_EXECUTION_MEMORY_HIGH", "92M"),
        ("SPAWN_EXECUTION_MEMORY_MAX", "96M"),
        ("SPAWN_EXECUTION_MEMORY_SWAP_MAX", "16M"),
        ("SPAWN_GATE_MEMORY_HIGH", "30M"),
        ("SPAWN_GATE_MEMORY_MAX", "32M"),
        ("SPAWN_GATE_MEMORY_SWAP_MAX", "8M"),
    ]))
    .expect("029 shape");
    assert_eq!(custom.slice, "bb029_1.slice");

    for (bad, needle) in [
        (vec![("SPAWN_ENVELOPE", "bogus")], "SPAWN_ENVELOPE"),
        (vec![("SPAWN_SLICE", "badname")], "SPAWN_SLICE"),
        (
            vec![("SPAWN_SLICE_MEMORY_MAX", "nope")],
            "SPAWN_SLICE_MEMORY_MAX",
        ),
        (
            vec![("SPAWN_SLICE_CPU_WEIGHT", "0")],
            "SPAWN_SLICE_CPU_WEIGHT",
        ),
        (
            vec![
                ("SPAWN_SLICE_MEMORY_HIGH", "22G"),
                ("SPAWN_SLICE_MEMORY_MAX", "20G"),
            ],
            "SPAWN_SLICE_MEMORY_HIGH",
        ),
        (
            vec![
                ("SPAWN_EXECUTION_MEMORY_HIGH", "13G"),
                ("SPAWN_EXECUTION_MEMORY_MAX", "12G"),
            ],
            "SPAWN_EXECUTION_MEMORY_HIGH",
        ),
        (
            vec![
                ("SPAWN_SLICE_MEMORY_MAX", "144M"),
                ("SPAWN_SLICE_MEMORY_HIGH", "128M"),
            ],
            "SPAWN_EXECUTION_MEMORY_MAX",
        ),
        (
            vec![
                ("SPAWN_GATE_MEMORY_HIGH", "13G"),
                ("SPAWN_GATE_MEMORY_MAX", "12G"),
            ],
            "SPAWN_GATE_MEMORY_HIGH",
        ),
        (
            vec![
                ("SPAWN_SLICE_MEMORY_HIGH", "128M"),
                ("SPAWN_SLICE_MEMORY_MAX", "144M"),
                ("SPAWN_EXECUTION_MEMORY_HIGH", "92M"),
                ("SPAWN_EXECUTION_MEMORY_MAX", "96M"),
            ],
            "SPAWN_GATE_MEMORY_MAX",
        ),
    ] {
        let err = EnvelopeSettings::from_lookup(&env_map(&bad)).unwrap_err();
        assert!(err.contains(needle), "expected {needle} in {err}");
    }
}

#[test]
fn host_envelope_record_matching_for_systemd_unavailable_and_off() {
    let off = ActiveEnvelope::Off.record_payload();
    assert!(envelope_record_matches(
        &json!({"type": "host.envelope", "state": "off", "event_id": 1, "at_ms": 10}),
        &off
    ));
    let unavail = ActiveEnvelope::Unavailable {
        error: "no bus".to_string(),
    }
    .record_payload();
    assert!(!envelope_record_matches(&off, &unavail));
    assert!(envelope_record_matches(
        &json!({"type": "host.envelope", "state": "unavailable", "error": "no bus", "event_id": 2}),
        &unavail
    ));
}
