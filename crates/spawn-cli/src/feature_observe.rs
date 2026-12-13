//! `spawn features observe`: record one attributable online runtime probe
//! observation (`scenario`, `file`, or `route`) for a deployed/baseline commit
//! in `mission_feature_runtime_probes`. Never substitutes for cryptographic
//! verification and never fabricates missing observations.

use std::collections::BTreeMap;

use serde_json::json;
use spawn_core::coord::is_commit_sha;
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
        let Some(value) = rest.next().filter(|_| FLAGS.split(' ').any(|f| f == flag)) else {
            return Err(USAGE.to_string());
        };
        flags.insert(flag.as_str(), value.clone());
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
    .filter_map(|(flag, kind)| {
        flags
            .get(flag)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .map(|v| (kind, v))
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
        "route" => {
            if !raw_target.starts_with('/') {
                return Err("--route must start with '/'".into());
            }
            raw_target
        }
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
    let ttl_secs = match flags.get("--ttl-secs") {
        Some(raw) => raw
            .parse::<i64>()
            .map_err(|_| format!("invalid --ttl-secs {raw:?}\n{USAGE}"))?,
        None => DEFAULT_TTL_SECS,
    };
    if !(1..=MAX_TTL_SECS).contains(&ttl_secs) {
        return Err(format!("--ttl-secs must be within 1..={MAX_TTL_SECS}"));
    }
    let observed_at_ms = match flags.get("--observed-at-ms") {
        Some(raw) => raw
            .parse::<i64>()
            .map_err(|_| format!("invalid --observed-at-ms {raw:?}\n{USAGE}"))?,
        None => clock_ms,
    };
    if observed_at_ms <= 0 {
        return Err("--observed-at-ms must be positive".into());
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
    let parsed = parse_args(args, crate::serve::now_ms())?;
    let store = crate::config::open_store()?;
    let probe = FeatureRuntimeProbe {
        mission_id: parsed.mission_id,
        target_kind: parsed.target_kind,
        target: &parsed.target,
        commit: &parsed.commit,
        status: parsed.status,
        source: &parsed.source,
        detail: parsed.detail.as_deref(),
        observed_at_ms: parsed.observed_at_ms,
        expires_at_ms: parsed.expires_at_ms,
    };
    store
        .feature_runtime_probe_upsert(&probe)
        .map_err(|e| e.to_string())?;
    println!(
        "{}",
        json!({
            "mission_id": parsed.mission_id,
            "commit": parsed.commit,
            "target_kind": parsed.target_kind,
            "target": parsed.target,
            "status": parsed.status,
            "source": parsed.source,
            "detail": parsed.detail,
            "observed_at_ms": parsed.observed_at_ms,
            "expires_at_ms": parsed.expires_at_ms,
        })
    );
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::parse_args;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn parses_valid_route_and_file_probes() {
        let sha = "a".repeat(40);
        let parsed = parse_args(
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
        .expect("valid route probe");
        assert_eq!(parsed.target_kind, "route");
        assert_eq!(parsed.target, "/api/features");
        assert_eq!(parsed.status, "healthy");
        assert_eq!(parsed.expires_at_ms, 1_600_000);

        let file = parse_args(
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
        .expect("valid file probe");
        assert_eq!(file.target_kind, "file");
        assert_eq!(file.target, "crates/a/lib.rs");
    }

    #[test]
    fn refuses_ambiguous_or_invalid_observe_inputs() {
        let sha = "a".repeat(40);
        let bad_cases = [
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
        ];
        for case in bad_cases {
            assert!(parse_args(&args(&case), 1_000).is_err(), "{case:?}");
        }
    }
}
