//! `spawn features observe|probe`: record or execute online runtime `EffectProbe` checks in `mission_feature_runtime_probes`.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::json;
use spawn_core::coord::is_commit_sha;
use spawn_core::feature_coverage::EffectProbe;
use spawn_postgres::FeatureRuntimeProbe;

const USAGE: &str = "usage: spawn features observe --mission <id> --commit <40-hex> (--scenario <name> | --file <path> | --route <path>) --status <healthy|red> --source <name> [--detail <text>] [--ttl-secs <secs>] [--observed-at-ms <ms>]";
const FLAGS: &str = "--mission --commit --scenario --file --route --status --source --detail --ttl-secs --observed-at-ms";
const DEFAULT_TTL_SECS: i64 = 900;
const MAX_TTL_SECS: i64 = 86_400;

#[derive(Debug, PartialEq, Eq)]
struct ParsedObserve {
    mission_id: i64,
    commit: String,
    target_kind: &'static str,
    target: String,
    status: &'static str,
    source: String,
    detail: Option<String>,
    observed_at_ms: i64,
    expires_at_ms: i64,
}

fn parse_args(args: &[String], clock_ms: i64) -> Result<ParsedObserve, String> {
    let mut flags = BTreeMap::<&str, String>::new();
    let mut rest = args.iter();
    while let Some(flag) = rest.next() {
        let Some(val) = rest.next().filter(|_| FLAGS.split(' ').any(|f| f == flag)) else {
            return Err(USAGE.to_string());
        };
        flags.insert(flag.as_str(), val.clone());
    }
    let mission_id = flags
        .get("--mission")
        .ok_or(USAGE)?
        .parse::<i64>()
        .map_err(|_| format!("invalid --mission\n{USAGE}"))?;
    let commit = flags.get("--commit").ok_or(USAGE)?.trim().to_string();
    if !is_commit_sha(&commit) {
        return Err(format!("--commit must be 40 lowercase hex digits\n{USAGE}"));
    }
    let targets: Vec<(&'static str, String)> = [
        ("--scenario", "scenario"),
        ("--file", "file"),
        ("--route", "route"),
    ]
    .into_iter()
    .filter_map(|(f, k)| {
        flags
            .get(f)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .map(|v| (k, v))
    })
    .collect();
    if targets.len() != 1 {
        return Err(format!(
            "specify exactly one of --scenario, --file, or --route\n{USAGE}"
        ));
    }
    let (target_kind, raw_target) = targets.into_iter().next().expect("checked len == 1");
    let target = match target_kind {
        "file" => raw_target.trim_start_matches("./").to_string(),
        "route" if !raw_target.starts_with('/') => return Err("--route must start with '/'".into()),
        _ => raw_target,
    };
    let status = match flags.get("--status").map(String::as_str) {
        Some("healthy") => "healthy",
        Some("red") => "red",
        _ => return Err(format!("--status must be healthy or red\n{USAGE}")),
    };
    let source = flags
        .get("--source")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("--source is required\n{USAGE}"))?;
    let detail = flags
        .get("--detail")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let opt_i64 = |flag: &str, default: i64| -> Result<i64, String> {
        match flags.get(flag) {
            Some(raw) => raw
                .parse()
                .map_err(|_| format!("invalid {flag} {raw:?}\n{USAGE}")),
            None => Ok(default),
        }
    };
    let ttl_secs = opt_i64("--ttl-secs", DEFAULT_TTL_SECS)?;
    if !(1..=MAX_TTL_SECS).contains(&ttl_secs) {
        return Err(format!("--ttl-secs must be within 1..={MAX_TTL_SECS}"));
    }
    let observed_at_ms = opt_i64("--observed-at-ms", clock_ms)?;
    if observed_at_ms <= 0 || observed_at_ms > clock_ms {
        return Err("--observed-at-ms must be positive and not in the future".into());
    }
    let expires_at_ms = observed_at_ms
        .checked_add(ttl_secs.saturating_mul(1_000))
        .ok_or_else(|| "expires_at_ms overflow".to_string())?;
    Ok(ParsedObserve {
        mission_id,
        commit,
        target_kind,
        target,
        status,
        source,
        detail,
        observed_at_ms,
        expires_at_ms,
    })
}

pub(crate) fn cmd_observe(args: &[String]) -> Result<i32, String> {
    let p = parse_args(args, crate::serve::now_ms())?;
    let written = crate::config::open_store()?
        .feature_runtime_probe_upsert(&FeatureRuntimeProbe {
            mission_id: p.mission_id,
            target_kind: p.target_kind,
            target: &p.target,
            commit: &p.commit,
            status: p.status,
            source: &p.source,
            detail: p.detail.as_deref(),
            observed_at_ms: p.observed_at_ms,
            expires_at_ms: p.expires_at_ms,
        })
        .map_err(|e| e.to_string())?;
    if written == 0 {
        return Err("probe superseded by an observation at the same or a later time".into());
    }
    println!(
        "{}",
        json!({
            "mission_id": p.mission_id, "commit": p.commit, "target_kind": p.target_kind,
            "target": p.target, "status": p.status, "source": p.source, "detail": p.detail,
            "observed_at_ms": p.observed_at_ms, "expires_at_ms": p.expires_at_ms,
        })
    );
    Ok(0)
}

const PROBE_USAGE: &str = "usage: spawn features probe [--root <dir>] [--registry <file>] [--host <name>] [--mission <id>] [--record] [--source <name>] [--ttl-secs <secs>] [--json]";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
enum ProbeOutcome {
    Healthy { detail: String },
    Red { detail: String },
    SkippedRemote { expected_host: String },
    Parked { consumer: String },
    Declarative { probe_kind: &'static str },
}

#[derive(Debug, PartialEq, Eq)]
struct ProbeArgs {
    root: PathBuf,
    registry: PathBuf,
    host: String,
    mission_id: Option<i64>,
    record: bool,
    source: String,
    ttl_secs: i64,
    json: bool,
}

fn local_host_id() -> String {
    let raw = std::fs::read_to_string("/etc/hostname")
        .ok()
        .or_else(|| crate::config::env_value("HOSTNAME"))
        .unwrap_or_else(|| "local".to_string());
    raw.trim()
        .split('.')
        .next()
        .unwrap_or("local")
        .to_ascii_lowercase()
}

fn validate_probe_url(url: &str) -> Result<(), String> {
    if url.is_empty() || url.len() > 512 || !url.bytes().all(|b| b > b' ' && b < 0x7f) {
        return Err(format!("refused unsafe probe URL {url:?}"));
    }
    let (is_https, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        return Err(format!("refused unsafe probe URL {url:?}"));
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return Err(format!("refused unsafe probe URL {url:?}"));
    }
    let (host, port) = if let Some(after_bracket) = authority.strip_prefix('[') {
        let (addr, tail) = after_bracket
            .split_once(']')
            .ok_or_else(|| format!("refused unsafe probe URL {url:?}"))?;
        let port = match tail {
            "" => None,
            t => Some(
                t.strip_prefix(':')
                    .ok_or_else(|| format!("refused unsafe probe URL {url:?}"))?,
            ),
        };
        (format!("[{addr}]"), port)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        (h.to_string(), Some(p))
    } else {
        (authority.to_string(), None)
    };
    if let Some(p) = port
        && (p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) || p.parse::<u16>().is_err())
    {
        return Err(format!("refused unsafe probe URL {url:?}"));
    }
    if host.is_empty()
        || (!is_https && !matches!(host.as_str(), "127.0.0.1" | "localhost" | "[::1]"))
    {
        return Err(format!("refused unsafe probe URL {url:?}"));
    }
    Ok(())
}

fn validate_systemd_unit(unit: &str) -> Result<(), String> {
    if unit.is_empty()
        || unit.len() > 128
        || unit.starts_with('-')
        || !unit
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'@'))
    {
        return Err(format!("refused invalid systemd unit {unit:?}"));
    }
    Ok(())
}

fn parse_probe_args(args: &[String], default_host: &str) -> Result<ProbeArgs, String> {
    let (mut root, mut reg, mut host, mut source) = (None, None, None, None);
    let (mut mission_id, mut record, mut ttl_secs, mut json) =
        (None, false, DEFAULT_TTL_SECS, false);
    let mut rest = args.iter();
    while let Some(flag) = rest.next() {
        match flag.as_str() {
            "--record" => record = true,
            "--json" => json = true,
            "--root" => root = Some(PathBuf::from(rest.next().ok_or(PROBE_USAGE)?)),
            "--registry" => reg = Some(PathBuf::from(rest.next().ok_or(PROBE_USAGE)?)),
            "--host" => host = Some(rest.next().ok_or(PROBE_USAGE)?.trim().to_ascii_lowercase()),
            "--source" => source = Some(rest.next().ok_or(PROBE_USAGE)?.trim().to_string()),
            "--mission" => {
                mission_id = Some(
                    rest.next()
                        .ok_or(PROBE_USAGE)?
                        .parse::<i64>()
                        .map_err(|_| format!("invalid --mission\n{PROBE_USAGE}"))?,
                );
            }
            "--ttl-secs" => {
                ttl_secs = rest
                    .next()
                    .ok_or(PROBE_USAGE)?
                    .parse::<i64>()
                    .map_err(|_| format!("invalid --ttl-secs\n{PROBE_USAGE}"))?;
            }
            _ => return Err(PROBE_USAGE.to_string()),
        }
    }
    if !(1..=MAX_TTL_SECS).contains(&ttl_secs) {
        return Err(format!("--ttl-secs must be within 1..={MAX_TTL_SECS}"));
    }
    if record && mission_id.is_none() {
        return Err(format!("--record requires --mission <id>\n{PROBE_USAGE}"));
    }
    let root = root.unwrap_or_else(|| PathBuf::from("."));
    let registry = reg.unwrap_or_else(|| root.join("docs/feature-map/registry.json"));
    let host = host
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| default_host.to_string());
    let source = source
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("effect-probe:{host}"));
    Ok(ProbeArgs {
        root,
        registry,
        host,
        mission_id,
        record,
        source,
        ttl_secs,
        json,
    })
}

fn evaluate_effect_probe(
    probe: &EffectProbe,
    local_host: &str,
    http_check: &impl Fn(&str) -> Result<u16, String>,
    service_check: &impl Fn(&str) -> String,
) -> ProbeOutcome {
    match probe {
        EffectProbe::HttpHealth { url, expect_status } => {
            if let Err(err) = validate_probe_url(url) {
                return ProbeOutcome::Red { detail: err };
            }
            match http_check(url) {
                Ok(code) if code == *expect_status => ProbeOutcome::Healthy {
                    detail: format!("HTTP {code} {url}"),
                },
                Ok(code) => ProbeOutcome::Red {
                    detail: format!("HTTP {code} (expected {expect_status}) {url}"),
                },
                Err(err) => ProbeOutcome::Red { detail: err },
            }
        }
        EffectProbe::ServiceActive { host, unit } => {
            if !host.eq_ignore_ascii_case(local_host) {
                return ProbeOutcome::SkippedRemote {
                    expected_host: host.clone(),
                };
            }
            if let Err(err) = validate_systemd_unit(unit) {
                return ProbeOutcome::Red { detail: err };
            }
            let state = service_check(unit);
            if state == "active" {
                ProbeOutcome::Healthy {
                    detail: format!("{host}:{unit} active"),
                }
            } else {
                ProbeOutcome::Red {
                    detail: format!("{host}:{unit} {state}"),
                }
            }
        }
        EffectProbe::ParkedUntilConsumer { consumer, .. } => ProbeOutcome::Parked {
            consumer: consumer.clone(),
        },
        EffectProbe::CrossRepoConsumer { .. } => ProbeOutcome::Declarative {
            probe_kind: "cross_repo_consumer",
        },
        EffectProbe::ExternalOutcome { .. } => ProbeOutcome::Declarative {
            probe_kind: "external_outcome",
        },
    }
}

fn run_http_probe(url: &str) -> Result<u16, String> {
    let out = Command::new("curl")
        .args([
            "-sS",
            "-m",
            "8",
            "-o",
            "/dev/null",
            "-w",
            "%{http_code}",
            "-A",
            "spawn-effect-probe/1.0",
            "--",
            url,
        ])
        .output()
        .map_err(|e| format!("curl exec failed: {e}"))?;
    let raw = String::from_utf8_lossy(&out.stdout).trim().to_string();
    raw.parse::<u16>()
        .map_err(|_| format!("curl status {raw:?} (exit {:?})", out.status.code()))
}

fn run_command_stdout_bounded(program: &str, args: &[&str], timeout: Duration) -> Option<String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                let mut buf = String::new();
                if let Some(mut out) = child.stdout.take() {
                    let _ = out.read_to_string(&mut buf);
                }
                return Some(buf.trim().to_string());
            }
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Some("timeout".to_string());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(25)),
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

fn choose_service_probe_state(user: Option<String>, system: Option<String>) -> String {
    let is_terminal = |s: &str| s == "active" || s == "timeout";
    if let Some(ref s) = user
        && is_terminal(s)
    {
        return s.clone();
    }
    if let Some(ref s) = system
        && is_terminal(s)
    {
        return s.clone();
    }
    system
        .filter(|s| !s.is_empty())
        .or_else(|| user.filter(|s| !s.is_empty()))
        .unwrap_or_else(|| "inactive".to_string())
}

fn run_service_probe(unit: &str) -> String {
    let timeout = Duration::from_secs(8);
    let user = run_command_stdout_bounded("systemctl", &["--user", "is-active", unit], timeout);
    if matches!(user.as_deref(), Some("active" | "timeout")) {
        return user.unwrap_or_else(|| "inactive".to_string());
    }
    let system = run_command_stdout_bounded("systemctl", &["is-active", unit], timeout);
    choose_service_probe_state(user, system)
}

pub(crate) struct ProbeRecordTarget<'a> {
    pub(crate) store: &'a spawn_postgres::PostgresStore,
    pub(crate) mission_id: i64,
    pub(crate) commit: &'a str,
    pub(crate) source: &'a str,
    pub(crate) ttl_secs: i64,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProbeCounts {
    pub(crate) healthy: usize,
    pub(crate) red: usize,
    pub(crate) skipped_remote: usize,
    pub(crate) parked: usize,
    pub(crate) declarative: usize,
    pub(crate) recorded: usize,
}

pub(crate) fn local_host_name() -> String {
    local_host_id()
}

const MAX_PARALLEL_PROBES: usize = 8;

fn evaluate_probes_bounded<T, F>(
    items: &[T],
    max_workers: usize,
    eval: F,
) -> Result<Vec<ProbeOutcome>, String>
where
    T: Sync,
    F: Fn(&T) -> ProbeOutcome + Sync,
{
    if items.is_empty() {
        return Ok(Vec::new());
    }
    let worker_count = items.len().min(max_workers.max(1));
    if worker_count == 1 {
        return Ok(items.iter().map(eval).collect());
    }
    let next = AtomicUsize::new(0);
    let mut slots: Vec<Option<ProbeOutcome>> = (0..items.len()).map(|_| None).collect();
    let results: Result<Vec<Vec<(usize, ProbeOutcome)>>, String> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..worker_count)
            .map(|_| {
                scope.spawn(|| {
                    let mut done = Vec::new();
                    loop {
                        let idx = next.fetch_add(1, Ordering::Relaxed);
                        if idx >= items.len() {
                            break;
                        }
                        done.push((idx, eval(&items[idx])));
                    }
                    done
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|w| w.join().map_err(|_| "probe worker panicked".to_string()))
            .collect()
    });
    for batch in results? {
        for (idx, outcome) in batch {
            slots[idx] = Some(outcome);
        }
    }
    Ok(slots
        .into_iter()
        .map(|s| s.expect("every probe evaluated"))
        .collect())
}

pub(crate) fn probe_registry(
    reg: &spawn_core::feature_coverage::FeatureRegistry,
    host: &str,
    record: Option<&ProbeRecordTarget<'_>>,
) -> Result<(ProbeCounts, Vec<serde_json::Value>), String> {
    let now_ms = crate::serve::now_ms();
    let targets: Vec<_> = reg
        .features
        .iter()
        .filter_map(|feat| feat.effect_probe().map(|probe| (feat, probe)))
        .collect();
    let outcomes = evaluate_probes_bounded(&targets, MAX_PARALLEL_PROBES, |(_, probe)| {
        evaluate_effect_probe(probe, host, &run_http_probe, &run_service_probe)
    })?;
    let mut counts = ProbeCounts::default();
    let mut rows = Vec::with_capacity(targets.len());
    for ((feat, _), outcome) in targets.into_iter().zip(outcomes) {
        match &outcome {
            ProbeOutcome::Healthy { .. } => counts.healthy += 1,
            ProbeOutcome::Red { .. } => counts.red += 1,
            ProbeOutcome::SkippedRemote { .. } => counts.skipped_remote += 1,
            ProbeOutcome::Parked { .. } => counts.parked += 1,
            ProbeOutcome::Declarative { .. } => counts.declarative += 1,
        }
        let target_file = feat.files.first().map(|f| f.trim_start_matches("./"));
        if let (Some(rec), Some(file)) = (record, target_file)
            && let Some((status, detail)) = match &outcome {
                ProbeOutcome::Healthy { detail } => Some(("healthy", detail.as_str())),
                ProbeOutcome::Red { detail } => Some(("red", detail.as_str())),
                _ => None,
            }
        {
            let expires_at_ms = now_ms.saturating_add(rec.ttl_secs.saturating_mul(1_000));
            counts.recorded += usize::from(
                rec.store
                    .feature_runtime_probe_upsert(&FeatureRuntimeProbe {
                        mission_id: rec.mission_id,
                        target_kind: "file",
                        target: file,
                        commit: rec.commit,
                        status,
                        source: rec.source,
                        detail: Some(detail),
                        observed_at_ms: now_ms,
                        expires_at_ms,
                    })
                    .map_err(|e| e.to_string())?
                    > 0,
            );
        }
        rows.push(json!({"id": feat.id, "target_file": target_file, "result": outcome}));
    }
    Ok((counts, rows))
}

pub(crate) fn cmd_probe(args: &[String]) -> Result<i32, String> {
    let p = parse_probe_args(args, &local_host_id())?;
    let reg = crate::feature_inventory::load_registry(&p.registry)?;
    let head =
        crate::feature_inventory::snapshot_head_for_root(&p.root)?.filter(|h| is_commit_sha(h));
    if p.record && head.is_none() {
        return Err(format!(
            "--record requires git HEAD in {}",
            p.root.display()
        ));
    }
    let store = if p.record {
        Some(crate::config::open_store()?)
    } else {
        None
    };
    let rec = match (store.as_ref(), p.mission_id, head.as_deref()) {
        (Some(st), Some(mid), Some(sha)) => Some(ProbeRecordTarget {
            store: st,
            mission_id: mid,
            commit: sha,
            source: &p.source,
            ttl_secs: p.ttl_secs,
        }),
        _ => None,
    };
    let (counts, rows) = probe_registry(&reg, &p.host, rec.as_ref())?;
    if p.json {
        println!(
            "{}",
            json!({
                "head": head, "host": p.host, "recorded": counts.recorded,
                "counts": {"healthy": counts.healthy, "red": counts.red, "skipped_remote": counts.skipped_remote, "parked": counts.parked, "declarative": counts.declarative},
                "probes": rows,
            })
        );
    } else {
        println!(
            "effect-probe host={} head={} healthy={} red={} remote={} parked={} declarative={} recorded={}",
            p.host,
            head.as_deref().unwrap_or("none"),
            counts.healthy,
            counts.red,
            counts.skipped_remote,
            counts.parked,
            counts.declarative,
            counts.recorded
        );
    }
    Ok(i32::from(counts.red > 0))
}

#[cfg(test)]
mod tests {
    use super::{
        MAX_PARALLEL_PROBES, ProbeOutcome, choose_service_probe_state, evaluate_effect_probe,
        evaluate_probes_bounded, parse_args, parse_probe_args, validate_probe_url,
        validate_systemd_unit,
    };
    use spawn_core::feature_coverage::EffectProbe;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn parses_valid_probes() {
        let sha = "a".repeat(40);
        let r = parse_args(
            &args(&[
                "--mission",
                "4",
                "--commit",
                &sha,
                "--route",
                "/api/features",
                "--status",
                "healthy",
                "--source",
                "http_probe",
                "--detail",
                "200 OK",
                "--ttl-secs",
                "600",
            ]),
            1_000_000,
        )
        .unwrap();
        assert_eq!(
            (r.target_kind, r.target.as_str(), r.status, r.expires_at_ms),
            ("route", "/api/features", "healthy", 1_600_000)
        );

        let f = parse_args(
            &args(&[
                "--mission",
                "4",
                "--commit",
                &sha,
                "--file",
                "./crates/a/lib.rs",
                "--status",
                "red",
                "--source",
                "canary",
            ]),
            5_000,
        )
        .unwrap();
        assert_eq!(
            (f.target_kind, f.target.as_str()),
            ("file", "crates/a/lib.rs")
        );
    }

    #[test]
    fn refuses_invalid_probe_inputs() {
        let sha = "a".repeat(40);
        for case in [
            vec![
                "--mission",
                "4",
                "--commit",
                &sha,
                "--route",
                "/api/features",
                "--file",
                "a.rs",
                "--status",
                "healthy",
                "--source",
                "p",
            ],
            vec![
                "--mission",
                "4",
                "--commit",
                "short",
                "--route",
                "/api/features",
                "--status",
                "healthy",
                "--source",
                "p",
            ],
            vec![
                "--mission",
                "4",
                "--commit",
                &sha,
                "--route",
                "api/features",
                "--status",
                "healthy",
                "--source",
                "p",
            ],
            vec![
                "--mission",
                "4",
                "--commit",
                &sha,
                "--scenario",
                "check-web",
                "--status",
                "unknown",
                "--source",
                "p",
            ],
            vec![
                "--mission",
                "4",
                "--commit",
                &sha,
                "--route",
                "/api/features",
                "--status",
                "healthy",
                "--source",
                "p",
                "--observed-at-ms",
                "2000",
            ],
        ] {
            assert!(parse_args(&args(&case), 1_000).is_err(), "{case:?}");
        }
    }

    #[test]
    fn effect_probe_validation_and_evaluation_contract() {
        assert!(validate_probe_url("https://creator.chenllm.com/healthz").is_ok());
        assert!(validate_probe_url("http://127.0.0.1:8796/health").is_ok());
        assert!(validate_probe_url("http://localhost:8790/").is_ok());
        assert!(validate_probe_url("http://[::1]:8796/health").is_ok());
        for bad_url in [
            "http://example.com/x",
            "http://localhost.evil.com/pwn",
            "http://127.0.0.1.evil.com/pwn",
            "http://localhost@127.0.0.1:8796/health",
            "https://user@creator.chenllm.com/healthz",
            "http://127.0.0.1:99999/health",
            "https://a.com/\r\nX",
            "https://a.com/café",
        ] {
            assert!(
                validate_probe_url(bad_url).is_err(),
                "must reject {bad_url}"
            );
        }
        assert!(validate_systemd_unit("mobile-sandbox.service").is_ok());
        assert!(validate_systemd_unit("-evil").is_err());
        assert!(validate_systemd_unit("a;rm").is_err());

        let ok_http = |_u: &str| Ok(200u16);
        let ok_svc = |_u: &str| "active".to_string();
        let bad_svc = |_u: &str| "failed".to_string();

        let h = evaluate_effect_probe(
            &EffectProbe::HttpHealth {
                url: "https://creator.chenllm.com/healthz".into(),
                expect_status: 200,
            },
            "n252",
            &ok_http,
            &ok_svc,
        );
        assert!(matches!(h, ProbeOutcome::Healthy { .. }));

        let r = evaluate_effect_probe(
            &EffectProbe::ServiceActive {
                host: "desktop".into(),
                unit: "graftd.service".into(),
            },
            "n252",
            &ok_http,
            &ok_svc,
        );
        assert!(matches!(r, ProbeOutcome::SkippedRemote { .. }));

        let f = evaluate_effect_probe(
            &EffectProbe::ServiceActive {
                host: "n252".into(),
                unit: "creator-studio.service".into(),
            },
            "n252",
            &ok_http,
            &bad_svc,
        );
        assert!(matches!(f, ProbeOutcome::Red { .. }));

        let p = evaluate_effect_probe(
            &EffectProbe::ParkedUntilConsumer {
                consumer: "ummInfer".into(),
                reason: "waiting".into(),
            },
            "n252",
            &ok_http,
            &ok_svc,
        );
        assert!(matches!(p, ProbeOutcome::Parked { .. }));

        assert!(parse_probe_args(&args(&["--record"]), "n252").is_err());
        let parsed = parse_probe_args(&args(&["--root", "/tmp", "--json"]), "n252").unwrap();
        assert_eq!(
            (parsed.host.as_str(), parsed.json, parsed.record),
            ("n252", true, false)
        );

        // System-level unit must not be shadowed when `--user is-active` prints "inactive".
        assert_eq!(
            choose_service_probe_state(Some("inactive".into()), Some("active".into())),
            "active"
        );
        assert_eq!(
            choose_service_probe_state(Some("active".into()), Some("inactive".into())),
            "active"
        );
        assert_eq!(
            choose_service_probe_state(Some("inactive".into()), Some("failed".into())),
            "failed"
        );
        assert_eq!(choose_service_probe_state(None, None), "inactive");
    }

    #[test]
    fn bounded_parallel_probes_preserve_order_and_bound_concurrency() {
        let active = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        let items: Vec<usize> = (0..16).collect();
        let outcomes = evaluate_probes_bounded(&items, MAX_PARALLEL_PROBES, |&idx| {
            let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(cur, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(if idx < 4 { 35 } else { 10 }));
            active.fetch_sub(1, Ordering::SeqCst);
            if idx % 4 == 0 {
                ProbeOutcome::SkippedRemote {
                    expected_host: format!("host-{idx}"),
                }
            } else {
                ProbeOutcome::Healthy {
                    detail: format!("probe-{idx}"),
                }
            }
        })
        .unwrap();
        assert_eq!(outcomes.len(), 16);
        let max_seen = peak.load(Ordering::SeqCst);
        assert!(
            max_seen > 1 && max_seen <= MAX_PARALLEL_PROBES,
            "peak={max_seen}"
        );
        for (idx, outcome) in outcomes.into_iter().enumerate() {
            if idx % 4 == 0 {
                assert_eq!(
                    outcome,
                    ProbeOutcome::SkippedRemote {
                        expected_host: format!("host-{idx}"),
                    }
                );
            } else {
                assert_eq!(
                    outcome,
                    ProbeOutcome::Healthy {
                        detail: format!("probe-{idx}"),
                    }
                );
            }
        }
        assert!(
            evaluate_probes_bounded::<usize, _>(&[], MAX_PARALLEL_PROBES, |_| { unreachable!() })
                .unwrap()
                .is_empty()
        );
    }
}
