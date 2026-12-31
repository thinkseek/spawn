//! Speculative pre-gate admission and suite-aware floor helpers backed by the
//! verified Cairn kernel `spec/cairn/gate_pregate_scheduler.ca`.

use std::path::Path;

use spawn_core::verified::{GateSuite, gate_suite_for};

use super::gate_pregate_scheduler_verified::{
    SpawnGatePregateSchedulerPregateVerdict as PregateVerdict,
    spawn_gate_pregate_scheduler_base_freshness_ok,
    spawn_gate_pregate_scheduler_clamp_max_inflight_gates,
    spawn_gate_pregate_scheduler_decide_pregate_admission,
    spawn_gate_pregate_scheduler_node_is_idle_eligible,
};
use super::{Mission, ScenarioFloor, halt_naming};

pub(super) const GATE_SUITE_ENV: &str = "SPAWN_GATE_SUITE";
pub(super) const GATE_SUITE_FULL: &str = "full";
pub(super) const GATE_SUITE_WEB_DOCS_FAST: &str = "web_docs_fast";

fn has_ext_ci(path: &str, ext: &str) -> bool {
    path.rsplit_once('.')
        .is_some_and(|(_, e)| !e.contains('/') && e.eq_ignore_ascii_case(ext))
}

fn is_safe_repo_rel(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.ends_with('/')
        && !path.bytes().any(|b| b < 0x20 || b == 0x7f || b == b'\\')
        && path
            .split('/')
            .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

/// Classify candidate-vs-main paths via the Cairn-verified `gate_suite_for` kernel.
/// Fails closed to `GateSuite::Full` for empty, invalid, Rust, SQL, script,
/// protected `web/` config/scripts, SSOT docs pinned by Rust tests, or unknown paths.
pub(super) fn classify_gate_suite(paths: &[String]) -> GateSuite {
    let (mut rust, mut sql, mut script, mut other, mut web, mut docs) =
        (false, false, false, false, false, false);
    for raw in paths {
        let path = raw.as_str();
        if !is_safe_repo_rel(path) {
            other = true;
        } else if path.starts_with("crates/")
            || has_ext_ci(path, "rs")
            || matches!(
                path,
                "Cargo.toml"
                    | "Cargo.lock"
                    | "rust-toolchain"
                    | "rustfmt.toml"
                    | "clippy.toml"
                    | ".clippy.toml"
                    | ".cargo"
            )
            || path.starts_with("rust-toolchain.")
            || path.starts_with(".cargo/")
        {
            rust = true;
        } else if has_ext_ci(path, "sql") {
            sql = true;
        } else if path.starts_with("scripts/")
            || path.starts_with("rsi/")
            || path.starts_with("deploy/")
            || has_ext_ci(path, "sh")
            || has_ext_ci(path, "py")
            || (has_ext_ci(path, "mjs")
                && !path.starts_with("web/src/")
                && !path.starts_with("web/test/"))
        {
            script = true;
        } else if path.starts_with("web/src/")
            || path.starts_with("web/test/")
            || path == "web/index.html"
        {
            web = true;
        } else if path.starts_with("docs/")
            && !matches!(path, "docs/api.md" | "docs/SPAWN-MANUAL.tree.md")
        {
            docs = true;
        } else {
            other = true;
        }
    }
    gate_suite_for(rust, sql, script, other, web, docs)
}

/// Record the Cairn-verified gate suite intent in `gate_env`.
/// Probes, base checks, task-scoped scenarios, owner-candidate runs, and
/// red-unsolved runs always fail closed to `full`.
/// Note: protected `scripts/rsi/gate.sh` currently ignores `SPAWN_GATE_SUITE`
/// and runs the full suite until wired on the protected side.
pub(super) fn apply_gate_suite_env(
    gate_env: &mut Vec<(String, String)>,
    changed_paths: &[String],
    probe: bool,
    base_check_target: Option<&str>,
    task_scenario: Option<&str>,
) -> GateSuite {
    let has_override = gate_env.iter().any(|(n, v)| {
        matches!(
            n.as_str(),
            "SPAWN_GATE_RED_UNSOLVED" | "SPAWN_GATE_BASE_CHECK" | "SPAWN_GATE_OWNER_CANDIDATE"
        ) && !v.is_empty()
    });
    let allowed = !probe && base_check_target.is_none() && task_scenario.is_none() && !has_override;
    let suite = if allowed {
        classify_gate_suite(changed_paths)
    } else {
        GateSuite::Full
    };
    gate_env.retain(|(n, _)| n != GATE_SUITE_ENV);
    let value = match suite {
        GateSuite::Full => GATE_SUITE_FULL,
        GateSuite::WebDocsFastPath => GATE_SUITE_WEB_DOCS_FAST,
    };
    gate_env.push((GATE_SUITE_ENV.to_string(), value.to_string()));
    suite
}

/// Reduced scenario set enforced when `SPAWN_GATE_SUITE=web_docs_fast` is active
/// (preparing for protected `scripts/rsi/gate.sh` wiring).
pub(super) const WEB_DOCS_FAST_SCENARIOS: &[&str] =
    &["check-web.sh", "check-features.sh", "check-code-health.sh"];

pub(super) fn is_web_docs_fast_scenario(name: &str) -> bool {
    WEB_DOCS_FAST_SCENARIOS.contains(&name)
}

fn fast_suite_floor_names<'a>(then: &'a [String]) -> Vec<&'a str> {
    let mut names: Vec<&'a str> = then
        .iter()
        .map(String::as_str)
        .filter(|n| is_web_docs_fast_scenario(n))
        .collect();
    names.sort_unstable();
    names.dedup();
    names
}

pub(super) fn floor_reason_for_suite(
    mission: &Mission,
    scenarios: u32,
    suite: GateSuite,
) -> Option<String> {
    let Ok(ScenarioFloor::Set { count, names }) = mission.scenario_floor_state() else {
        return None;
    };
    let expected = match suite {
        GateSuite::Full => count.get(),
        GateSuite::WebDocsFastPath => {
            if let Some(then) = names {
                let fast = fast_suite_floor_names(then);
                if fast.is_empty() {
                    // Fail closed to the full floor when no web/docs scenarios were recorded.
                    count.get()
                } else {
                    u32::try_from(fast.len()).unwrap_or(u32::MAX)
                }
            } else {
                let cap = u32::try_from(WEB_DOCS_FAST_SCENARIOS.len()).unwrap_or(u32::MAX);
                count.get().min(cap)
            }
        }
    };
    (scenarios < expected).then(|| match suite {
        GateSuite::Full => format!("the scenarios fell from {expected} to {scenarios}"),
        GateSuite::WebDocsFastPath => {
            format!("the scenarios fell from {expected} to {scenarios} (suite {GATE_SUITE_WEB_DOCS_FAST})")
        }
    })
}

pub(crate) fn floor_gone_for_suite(
    mission: &Mission,
    now: &[String],
    suite: GateSuite,
) -> Option<Vec<String>> {
    let Ok(ScenarioFloor::Set {
        names: Some(then), ..
    }) = mission.scenario_floor_state()
    else {
        return None;
    };
    let mut gone: Vec<String> = match suite {
        GateSuite::Full => then.iter().filter(|n| !now.contains(n)).cloned().collect(),
        GateSuite::WebDocsFastPath => {
            let fast = fast_suite_floor_names(then);
            if fast.is_empty() {
                // Fail closed to full floor names when no web/docs scenarios were recorded.
                then.iter().filter(|n| !now.contains(n)).cloned().collect()
            } else {
                fast.into_iter()
                    .filter(|n| !now.iter().any(|cur| cur == n))
                    .map(str::to_string)
                    .collect()
            }
        }
    };
    gone.sort();
    gone.dedup();
    Some(gone)
}

pub(super) fn run_scenarios_for_suite(
    mission: &Mission,
    dir_names: &[String],
    suite: GateSuite,
) -> Vec<String> {
    let mut names: Vec<String> = match suite {
        GateSuite::Full => dir_names.to_vec(),
        GateSuite::WebDocsFastPath => {
            let has_fast_floor = match mission.scenario_floor_state() {
                Ok(ScenarioFloor::Set {
                    names: Some(then), ..
                }) => !fast_suite_floor_names(then).is_empty(),
                _ => dir_names.iter().any(|n| is_web_docs_fast_scenario(n)),
            };
            if has_fast_floor {
                dir_names
                    .iter()
                    .filter(|n| is_web_docs_fast_scenario(n))
                    .cloned()
                    .collect()
            } else {
                dir_names.to_vec()
            }
        }
    };
    names.sort();
    names.dedup();
    names
}

pub(super) fn per_run_floor_halt(
    mission: &Mission,
    dir_names: &[String],
    suite: GateSuite,
) -> Option<(String, Option<Vec<String>>)> {
    let run_names = run_scenarios_for_suite(mission, dir_names, suite);
    let run_count = u32::try_from(run_names.len()).unwrap_or(u32::MAX);
    let reason = floor_reason_for_suite(mission, run_count, suite)?;
    let gone = floor_gone_for_suite(mission, &run_names, suite);
    Some((reason, gone))
}

pub(super) fn halt_for_run_floor(
    store: &spawn_postgres::PostgresStore,
    mission: &Mission,
    scenarios: &Path,
    suite: GateSuite,
) -> Result<bool, String> {
    let dir_names = match &mission.scenarios_now {
        Some(names) => names.clone(),
        None => crate::gate::scenario_names(scenarios)?,
    };
    if let Some((reason, gone)) = per_run_floor_halt(mission, &dir_names, suite) {
        halt_naming(store, mission, &reason, gone)?;
        return Ok(true);
    }
    Ok(false)
}

pub(super) fn admission_wait_reason(
    verdict: PregateVerdict,
    inflight: usize,
    configured_max: usize,
) -> Option<String> {
    match verdict {
        PregateVerdict::Admit | PregateVerdict::RejectBaseStale => None,
        PregateVerdict::RejectMaxInflight => {
            let cap = clamp_max_inflight(configured_max);
            Some(format!("a gate ({inflight} of {cap} running)"))
        }
        PregateVerdict::RejectNoIdleNode => Some("an idle gate-capable node".to_string()),
        PregateVerdict::RejectInvalidBounds => Some(format!(
            "invalid pre-gate concurrency bounds (code={})",
            verdict.as_i32()
        )),
    }
}

pub(super) struct PreGateNode {
    pub(super) gate_capable: bool,
    pub(super) ready: bool,
    pub(super) active_grants: i32,
    pub(super) free_slots: Option<u64>,
}

impl PreGateNode {
    fn effective_active_grants(&self) -> i32 {
        if self.free_slots.is_some_and(|free| free > 0) {
            0
        } else {
            self.active_grants
        }
    }
}

pub(super) fn node_from_v1(node: &spawn_postgres::NodeV1) -> PreGateNode {
    let ready = node.status == spawn_postgres::NodeStatus::Active
        && !node.drained
        && !node.degraded
        && node.unready_reasons.is_empty()
        && node.beat_state.as_deref() != Some("draining");
    let gate_cap = node.capacities.as_ref().and_then(|c| c.get("gate_sandbox"));
    let free_slots = gate_cap.and_then(|g| g.get("free")?.as_u64());
    let active_grants = gate_cap
        .and_then(|g| {
            let free = g.get("free")?.as_u64()?;
            let total = g.get("total")?.as_u64()?;
            Some(if total == 0 {
                1
            } else {
                i32::try_from(total.saturating_sub(free)).unwrap_or(i32::MAX)
            })
        })
        .unwrap_or_else(|| i32::from(node.beat_state.as_deref() != Some("idle")));
    PreGateNode {
        gate_capable: node.is_gate_capable(),
        ready,
        active_grants,
        free_slots,
    }
}

pub(super) fn count_eligible_idle_nodes(nodes: &[PreGateNode]) -> i32 {
    let mut eligible: i32 = 0;
    for node in nodes {
        if spawn_gate_pregate_scheduler_node_is_idle_eligible(
            node.gate_capable,
            node.ready,
            node.effective_active_grants(),
        ) {
            eligible = eligible.saturating_add(1);
        }
    }
    eligible
}

pub(super) fn clamp_max_inflight(configured: usize) -> i32 {
    spawn_gate_pregate_scheduler_clamp_max_inflight_gates(
        i32::try_from(configured).unwrap_or(i32::MAX),
    )
}

pub(super) fn evaluate_admission(
    inflight_gates: usize,
    max_inflight_gates: usize,
    require_idle_node: bool,
    nodes: &[PreGateNode],
    base_matches_main: bool,
    head_fresh: bool,
) -> PregateVerdict {
    if !spawn_gate_pregate_scheduler_base_freshness_ok(base_matches_main, head_fresh) {
        return PregateVerdict::RejectBaseStale;
    }
    let clamped_max = clamp_max_inflight(max_inflight_gates);
    let inflight = i32::try_from(inflight_gates).unwrap_or(i32::MAX);
    let idle_nodes = count_eligible_idle_nodes(nodes);
    let raw = spawn_gate_pregate_scheduler_decide_pregate_admission(
        inflight,
        clamped_max,
        require_idle_node,
        idle_nodes,
        base_matches_main,
        head_fresh,
    );
    PregateVerdict::from_i32(raw.as_i32()).unwrap_or(PregateVerdict::RejectInvalidBounds)
}
