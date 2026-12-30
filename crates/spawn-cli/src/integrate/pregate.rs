//! Speculative pre-gate admission and suite-aware floor helpers backed by the
//! verified Cairn kernel `spec/cairn/gate_pregate_scheduler.ca`.

use spawn_core::verified::GateSuite;

use super::gate_pregate_scheduler_verified::{
    SpawnGatePregateSchedulerPregateVerdict as PregateVerdict,
    spawn_gate_pregate_scheduler_base_freshness_ok,
    spawn_gate_pregate_scheduler_clamp_max_inflight_gates,
    spawn_gate_pregate_scheduler_decide_pregate_admission,
    spawn_gate_pregate_scheduler_node_is_idle_eligible,
};
use super::{GATE_SUITE_ENV, GATE_SUITE_WEB_DOCS_FAST, Mission, ScenarioFloor};

/// Reduced scenario set enforced when `SPAWN_GATE_SUITE=web_docs_fast` is active
/// (preparing for protected `scripts/rsi/gate.sh` wiring).
pub(super) const WEB_DOCS_FAST_SCENARIOS: &[&str] =
    &["check-web.sh", "check-features.sh", "check-code-health.sh"];

pub(super) fn is_web_docs_fast_scenario(name: &str) -> bool {
    WEB_DOCS_FAST_SCENARIOS.contains(&name)
}

/// Parse `SPAWN_GATE_SUITE`, failing closed to `GateSuite::Full` for unset or unknown values.
pub(super) fn parse_gate_suite_env(raw: Option<&str>) -> GateSuite {
    match raw.map(str::trim) {
        Some(GATE_SUITE_WEB_DOCS_FAST) => GateSuite::WebDocsFastPath,
        _ => GateSuite::Full,
    }
}

pub(super) fn active_gate_suite_from_env() -> GateSuite {
    parse_gate_suite_env(crate::config::env_value(GATE_SUITE_ENV).as_deref())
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

pub(super) fn floor_gone_for_suite(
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
}

pub(super) fn node_from_v1(node: &spawn_postgres::NodeV1) -> PreGateNode {
    let ready = node.status == spawn_postgres::NodeStatus::Active
        && !node.drained
        && !node.degraded
        && node.unready_reasons.is_empty()
        && node.beat_state.as_deref() != Some("draining");
    let active_grants = node
        .capacities
        .as_ref()
        .and_then(|c| c.get("gate_sandbox"))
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
    }
}

pub(super) fn count_eligible_idle_nodes(nodes: &[PreGateNode]) -> i32 {
    let mut eligible: i32 = 0;
    for node in nodes {
        if spawn_gate_pregate_scheduler_node_is_idle_eligible(
            node.gate_capable,
            node.ready,
            node.active_grants,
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
