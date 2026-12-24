//! Unit tests for resource-envelope settings and `host.envelope` record matching.

use std::collections::HashMap;

use serde_json::json;

use super::exec::{
    AdmissionDecision, Measure, check_admission, classify_scope_oom, execution_scope_name,
    parse_meminfo_available_bytes, parse_memory_events_key, parse_memory_stat_held, slice_stem,
};
use super::{
    ActiveEnvelope, ENV_EXEC_HIGH, ENV_EXEC_MAX, ENV_EXEC_SWAP, ENV_MANAGER_CG, ENV_SLICE,
    EnvelopeMode, EnvelopeSettings, envelope_record_matches, execution_scope_command,
    execution_scope_from_lookup, parse_memory_limit_evidence, parse_size,
};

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

#[test]
fn scope_names_launch_env_and_command_wrapping_contract() {
    assert_eq!(slice_stem("spawn.slice"), "spawn");
    assert_eq!(
        execution_scope_name("spawn.slice", "exec_12"),
        "spawn-exec_12.scope"
    );
    assert_eq!(
        execution_scope_name("bb029_7.slice", "exec_1"),
        "bb029_7-exec_1.scope"
    );

    let settings = EnvelopeSettings::from_lookup(&env_map(&[
        ("SPAWN_SLICE", "bb029_7.slice"),
        ("SPAWN_SLICE_MEMORY_HIGH", "128M"),
        ("SPAWN_SLICE_MEMORY_MAX", "144M"),
        ("SPAWN_EXECUTION_MEMORY_HIGH", "92M"),
        ("SPAWN_EXECUTION_MEMORY_MAX", "96M"),
        ("SPAWN_EXECUTION_MEMORY_SWAP_MAX", "16M"),
        ("SPAWN_GATE_MEMORY_HIGH", "30M"),
        ("SPAWN_GATE_MEMORY_MAX", "32M"),
        ("SPAWN_GATE_MEMORY_SWAP_MAX", "8M"),
    ]))
    .expect("settings");
    let active = ActiveEnvelope::Systemd {
        manager_cg: "/user.slice/user-1000.slice/user@1000.service".to_string(),
        settings,
    };
    let mut forwarded = active.launch_env(&env_map(&[
        ("XDG_RUNTIME_DIR", "/run/user/1000"),
        ("DBUS_SESSION_BUS_ADDRESS", "unix:path=/run/user/1000/bus"),
    ]));
    assert!(
        forwarded
            .iter()
            .any(|(k, v)| k == ENV_SLICE && v == "bb029_7.slice")
    );
    assert!(
        forwarded
            .iter()
            .any(|(k, v)| k == ENV_MANAGER_CG
                && v == "/user.slice/user-1000.slice/user@1000.service")
    );
    assert!(
        forwarded
            .iter()
            .any(|(k, v)| k == ENV_EXEC_HIGH && v == &(92 * 1024 * 1024).to_string())
    );
    assert!(
        forwarded
            .iter()
            .any(|(k, v)| k == ENV_EXEC_MAX && v == &(96 * 1024 * 1024).to_string())
    );
    assert!(
        forwarded
            .iter()
            .any(|(k, v)| k == ENV_EXEC_SWAP && v == &(16 * 1024 * 1024).to_string())
    );
    assert!(
        forwarded
            .iter()
            .any(|(k, v)| k == "XDG_RUNTIME_DIR" && v == "/run/user/1000")
    );
    assert!(ActiveEnvelope::Off.launch_env(&env_map(&[])).is_empty());

    forwarded.push(("SPAWN_EXECUTION_ID".to_string(), "exec_9".to_string()));
    let pairs: Vec<(&str, &str)> = forwarded
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let parsed = execution_scope_from_lookup(&env_map(&pairs)).expect("scope env");
    assert_eq!(parsed.scope, "bb029_7-exec_9.scope");
    let cmd = execution_scope_command(&parsed, "/bin/claude", &["--resume".to_string()]);
    let args: Vec<String> = cmd
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert_eq!(cmd.get_program(), "systemd-run");
    assert!(args.contains(&"--slice=bb029_7.slice".to_string()));
    assert!(args.contains(&"--unit=bb029_7-exec_9.scope".to_string()));
    assert!(args.contains(&"--property=OOMPolicy=stop".to_string()));
    assert_eq!(args.last().map(String::as_str), Some("--resume"));
}

#[test]
fn admission_checks_slice_first_then_host_and_parses_stat_and_meminfo() {
    let mib = 1024 * 1024;
    let slice_max = 144 * mib;
    let exec_max = 96 * mib;
    let threshold = slice_max - exec_max; // 48 MiB

    assert_eq!(
        check_admission(Some(threshold), slice_max, Some(exec_max), exec_max),
        AdmissionDecision::Fit
    );
    assert_eq!(
        check_admission(Some(56 * mib), slice_max, Some(10 * mib), exec_max),
        AdmissionDecision::Wait {
            measure: Measure::Slice,
            measured_bytes: 56 * mib,
            threshold_bytes: threshold,
        },
        "slice measure is checked before host measure"
    );
    assert_eq!(
        check_admission(Some(10 * mib), slice_max, Some(80 * mib), exec_max),
        AdmissionDecision::Wait {
            measure: Measure::Host,
            measured_bytes: 80 * mib,
            threshold_bytes: exec_max,
        }
    );

    let stat = "anon 40000000\nfile 99999999\nshmem 18720256\nslab 100\n";
    assert_eq!(parse_memory_stat_held(stat), Some(58_720_256));
    assert_eq!(parse_memory_stat_held("file 123\n"), None);
    let meminfo = "MemTotal: 16384000 kB\nMemAvailable: 102400 kB\n";
    assert_eq!(parse_meminfo_available_bytes(meminfo), Some(102_400 * 1024));
}

#[test]
fn oom_classification_requires_cgroup_or_unit_result_never_exit_137_alone() {
    let events = "low 0\nhigh 14\nmax 3\noom 1\noom_kill 2\n";
    assert_eq!(parse_memory_events_key(events, "oom_kill"), Some(2));
    assert_eq!(parse_memory_events_key(events, "high"), Some(14));

    assert_eq!(
        classify_scope_oom("spawn-exec_1.scope", 100, 0, Some("signal"), Some(90)),
        None,
        "non-oom signal (exit 137) without oom_kill or Result=oom-kill is never memory_limit"
    );
    let by_cg =
        classify_scope_oom("spawn-exec_1.scope", 100, 2, Some("signal"), Some(95)).expect("cg");
    assert_eq!(by_cg.oom_kills, 2);
    assert_eq!(by_cg.memory_peak, Some(95));
    let by_res =
        classify_scope_oom("spawn-exec_2.scope", 100, 0, Some("oom-kill"), None).expect("res");
    assert_eq!(by_res.oom_kills, 1);

    let encoded = by_cg.to_evidence_json().to_string();
    let decoded = parse_memory_limit_evidence(Some(&encoded)).expect("valid evidence");
    assert_eq!(decoded["scope"], json!("spawn-exec_1.scope"));
    assert_eq!(decoded["memory_peak"], json!(95));
    assert!(parse_memory_limit_evidence(Some("exit 137")).is_none());
    assert!(
        parse_memory_limit_evidence(Some(
            r#"{"memory_limit":true,"scope":"s","memory_max":10,"oom_kills":0}"#
        ))
        .is_none()
    );
}

#[test]
fn gate_scope_naming_command_bytes_format_and_fleet_enrichment() {
    use super::gate::{
        enrich_fleet, format_bytes, gate_scope_command, gate_scope_name, read_cgroup_stats,
    };
    use super::{GateScopeSpec, ScopeLimits};

    assert_eq!(
        gate_scope_name("spawn.slice", 42, 1),
        "spawn-gate-42-1.scope"
    );
    assert_eq!(
        gate_scope_name("bb029_3.slice", 7, 2),
        "bb029_3-gate-7-2.scope"
    );
    assert_eq!(format_bytes(32 * 1024 * 1024), "32 MiB");
    assert_eq!(format_bytes(12 * 1024 * 1024 * 1024), "12 GiB");

    let spec = GateScopeSpec {
        slice: "bb029_3.slice".to_string(),
        manager_cg: "/user.slice".to_string(),
        scope: "bb029_3-gate-7-1.scope".to_string(),
        limits: ScopeLimits {
            high: 30 * 1024 * 1024,
            max: 32 * 1024 * 1024,
            swap: 8 * 1024 * 1024,
        },
    };
    let mut inner = std::process::Command::new("/bin/sh");
    inner.args(["/tmp/run.sh", "/tmp/dir"]);
    let cmd = gate_scope_command(&spec, &inner);
    let args: Vec<String> = cmd
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert_eq!(cmd.get_program(), "systemd-run");
    assert!(args.contains(&"--slice=bb029_3.slice".to_string()));
    assert!(args.contains(&"--unit=bb029_3-gate-7-1.scope".to_string()));
    assert!(args.contains(&"/usr/bin/env".to_string()));
    assert!(args.contains(&"/bin/sh".to_string()));

    let dir = std::env::temp_dir().join(format!("spawn-cg-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("memory.current"), "1048576\n").unwrap();
    std::fs::write(dir.join("memory.peak"), "2097152\n").unwrap();
    std::fs::write(dir.join("memory.high"), "31457280\n").unwrap();
    std::fs::write(dir.join("memory.max"), "33554432\n").unwrap();
    std::fs::write(dir.join("memory.swap.current"), "4096\n").unwrap();
    std::fs::write(dir.join("memory.events"), "low 0\nhigh 5\nmax 1\n").unwrap();
    let stats = read_cgroup_stats(&dir.to_string_lossy()).expect("stats");
    assert_eq!(stats["memory_current"], json!(1_048_576));
    assert_eq!(stats["memory_peak"], json!(2_097_152));
    assert_eq!(stats["memory_swap_current"], json!(4096));
    assert_eq!(stats["memory_high_events"], json!(5));
    let _ = std::fs::remove_dir_all(&dir);

    let mut agents = json!([{"agent_id": "agent_resident_late", "live": false}]);
    let waits = json!([{
        "agent_id": "agent_resident_late", "measure": "slice",
        "measured_bytes": 58_720_256, "threshold_bytes": 50_331_648,
        "envelope_bytes": 100_663_296, "at_ms": 1234
    }]);
    enrich_fleet(&mut agents, &json!({"state": "off"}), &waits);
    assert_eq!(agents[0]["admission_waiting"]["measure"], json!("slice"));
}
