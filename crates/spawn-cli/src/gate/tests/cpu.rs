#![cfg(test)]

use super::{Cpu, host_cores, load_domain_cores, on_shared_server, parse_online_cpus};

fn cpu(pairs: &[(&str, &str)], cores: usize) -> Result<Cpu, String> {
    let pairs: Vec<(String, String)> = pairs
        .iter()
        .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
        .collect();
    Cpu::from_env(
        |name| {
            pairs
                .iter()
                .find(|(known, _)| known == name)
                .map(|(_, value)| value.clone())
        },
        cores,
    )
}

/// SPAWN_GATE_JOBS and SPAWN_GATE_WORKER_CORES parse as gate.sh reads a
/// whole number (digits, no leading zero); unset or empty is the
/// default; anything else refuses to start, naming the variable.
#[test]
fn the_cpu_settings_parse_like_the_others() {
    let plain = cpu(&[], 9).expect("defaults");
    assert_eq!(
        plain,
        Cpu {
            cores: 9,
            reserved: 2,
            jobs: None
        }
    );
    assert_eq!(cpu(&[("SPAWN_GATE_JOBS", "")], 9), Ok(plain.clone()));
    assert_eq!(
        cpu(&[("SPAWN_GATE_JOBS", " 2 ")], 9).map(|c| c.jobs),
        Ok(Some(2))
    );
    for bad in ["0", "-1", "two", "01", "2.5", "+3"] {
        let error = cpu(&[("SPAWN_GATE_JOBS", bad)], 9).expect_err(bad);
        assert!(
            error.contains("SPAWN_GATE_JOBS is a whole number from 1"),
            "{error}"
        );
    }
    assert_eq!(
        cpu(&[("SPAWN_GATE_WORKER_CORES", "0")], 9).map(|c| c.reserved),
        Ok(0)
    );
    assert_eq!(
        cpu(&[("SPAWN_GATE_WORKER_CORES", "8")], 9).map(|c| c.reserved),
        Ok(8)
    );
    for bad in ["9", "12", "x", "-1", "03"] {
        let error = cpu(&[("SPAWN_GATE_WORKER_CORES", bad)], 9).expect_err(bad);
        assert!(
            error.contains("SPAWN_GATE_WORKER_CORES is a whole number from 0 to 8"),
            "{error}"
        );
    }
    // Small hosts: a quarter of the cores, at least 1, never all of them.
    assert_eq!(cpu(&[], 2).map(|c| c.reserved), Ok(1));
    assert_eq!(cpu(&[], 1).map(|c| c.reserved), Ok(0));
    assert_eq!(cpu(&[], 16).map(|c| c.reserved), Ok(4));
}

/// The room decision at its boundary, on the 9-core host of 2026-11-08
/// (2 cores kept for the workers).
#[test]
fn a_gate_starts_only_within_the_cores() {
    let host = cpu(&[], 9).expect("defaults");
    // The default divides the 7 cores among the gates that can run at once.
    assert_eq!(host.jobs_for(false, 1), 7);
    assert_eq!(host.jobs_for(false, 2), 3);
    assert_eq!(host.jobs_for(false, 3), 2);
    assert_eq!(host.jobs_for(false, 9), 1, "at least one");
    assert_eq!(
        cpu(&[], 64).expect("big").jobs_for(false, 1),
        8,
        "at most 8"
    );
    assert_eq!(host.jobs_for(true, 1), 1, "the shared test server");
    // Exactly the cores: starts; one more: waits.
    assert!(host.fits(3, 4), "3 + 4 + 2 = 9");
    assert!(!host.fits(3, 5), "3 + 5 + 2 = 10");
    assert!(!host.fits(4, 4), "SPAWN_GATE_JOBS=4: a second gate waits");
    // The defaults for two gates fit together; a third does not.
    let two = host.jobs_for(false, 2);
    assert!(host.fits(two, two));
    assert!(!host.fits(two + two, two));
    // No gate running: one always starts, however many jobs.
    assert!(host.fits(0, 20));
    // The owner's SPAWN_GATE_JOBS is every gate's.
    let owner = cpu(&[("SPAWN_GATE_JOBS", "2")], 9).expect("set");
    assert_eq!(owner.jobs_for(false, 3), 2);
    assert_eq!(owner.jobs_for(true, 1), 2);
    assert!(owner.fits(4, 2) && !owner.fits(6, 2));
}

#[test]
fn a_gate_is_on_the_shared_server_without_one_of_its_own() {
    let env = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
            .collect()
    };
    assert!(on_shared_server(&env(&[(
        "SPAWN_TEST_DATABASE_URL",
        "postgres://x"
    )])));
    assert!(!on_shared_server(&env(&[
        ("SPAWN_TEST_DATABASE_URL", "postgres://x"),
        ("SPAWN_GATE_PG_BIN", "/usr/lib/postgresql/16/bin")
    ])));
    assert!(!on_shared_server(&env(&[
        ("SPAWN_TEST_DATABASE_URL", "postgres://x"),
        ("SPAWN_GATE_PG_IMAGE", "postgres:16-alpine")
    ])));
    assert!(!on_shared_server(&env(&[])));
}

#[test]
fn parse_loadavg_parses_valid_and_rejects_malformed() {
    assert_eq!(
        super::parse_loadavg("25.40 18.12 12.01 4/1920 9981\n"),
        Some((25.40, 18.12, 12.01))
    );
    assert_eq!(
        super::parse_loadavg("0.00 0.00 0.00"),
        Some((0.0, 0.0, 0.0))
    );
    assert_eq!(super::parse_loadavg("-1.0 1.0 1.0"), None);
    assert_eq!(super::parse_loadavg("NaN 1.0 1.0"), None);
    assert_eq!(super::parse_loadavg("1.0 2.0"), None);
    assert_eq!(super::parse_loadavg(""), None);
}

#[test]
fn parse_online_cpus_counts_ranges_and_lists() {
    // /sys/devices/system/cpu/online cpulist grammar.
    assert_eq!(parse_online_cpus("0-8\n"), Some(9));
    // 0..=8 is 9 CPUs and 10..=11 is 2: eleven online CPUs total.
    assert_eq!(parse_online_cpus("0-8,10-11"), Some(11));
    assert_eq!(parse_online_cpus("0"), Some(1));
    assert_eq!(parse_online_cpus("191"), Some(1));
    // Malformed lists fall back to the caller's next source.
    assert_eq!(parse_online_cpus(""), None);
    assert_eq!(parse_online_cpus("0-"), None);
    assert_eq!(parse_online_cpus("8-0"), None);
    assert_eq!(parse_online_cpus("0,,1"), None);
    assert_eq!(parse_online_cpus("a-b"), None);
    // The load domain is never narrower than this process's affinity mask.
    assert!(load_domain_cores() >= host_cores().max(1));
}

/// LOAD-SCOPE-01 invariant: the load-average threshold scales by the
/// machine's online CPU count (the `/proc/loadavg` domain), NOT by this
/// process's `sched_getaffinity` mask. Under `taskset -c 0-8` on a
/// 192-core host this must still report 192; a mutant that delegates to
/// `host_cores()` reports 9 and goes red.
#[test]
fn load_domain_cores_is_the_machine_online_count_not_affinity() {
    if let Ok(text) = std::fs::read_to_string("/sys/devices/system/cpu/online")
        && let Some(online) = parse_online_cpus(&text)
    {
        assert_eq!(load_domain_cores(), online);
        assert!(online >= host_cores().max(1));
    }
}

#[test]
fn cpu_jobs_under_load_sheds_concurrency_above_absolute_ceiling() {
    let host = cpu(&[], 16).expect("defaults");
    // base = (16 - 4) / 2 = 6; the ceiling is the loadavg-domain threshold
    // itself (32.0 here; 75% = 24.0), not per-core times this Cpu's cores.
    assert_eq!(host.jobs_under_load(false, 2, 10.0, 32.0), 6);
    assert_eq!(host.jobs_under_load(false, 2, 24.0, 32.0), 3);
    assert_eq!(host.jobs_under_load(false, 2, 32.0, 32.0), 1);
    assert_eq!(host.jobs_under_load(false, 2, f64::NAN, 32.0), 6);
    // An unusable ceiling keeps the default base instead of shedding.
    assert_eq!(host.jobs_under_load(false, 2, 100.0, 0.0), 6);
    assert_eq!(host.jobs_under_load(false, 2, 100.0, f64::NAN), 6);
}
