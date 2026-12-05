//! The load guard around a run: the gate's jobs bounded, a wait for the
//! load to drop, and a rejection under high load retried serially
//! ([`retry_rejected_under_load`]).

use super::control::check_stop_or_halt;
use super::cpu::whole;
use super::failing::{extract_failing_tests, failing_scenario_name, has_load_timeout_signature};
use super::failure::{GateFailure, Verdict};
use super::names::{is_check_name, is_scenario_name};
use super::once::run_once;
use super::policy::{GateHost, GateRequest};
use std::fmt::Write as _;
use std::time::{Duration, Instant};

pub(super) fn with_jobs_cap(env: &[(String, String)], cap: usize) -> Vec<(String, String)> {
    let cap = cap.max(1);
    let cap_str = cap.to_string();
    let mut bounded = Vec::with_capacity(env.len() + 1);
    let mut saw_jobs = false;
    for (name, value) in env {
        if name == "SPAWN_GATE_JOBS" {
            let next = whole(value)
                .map_or(cap, |current| current.min(cap))
                .to_string();
            bounded.push((name.clone(), next));
            saw_jobs = true;
        } else if name == "SPAWN_GATE_HOST_JOBS" && whole(value).is_some_and(|n| n > cap) {
            bounded.push((name.clone(), cap_str.clone()));
        } else {
            bounded.push((name.clone(), value.clone()));
        }
    }
    if !saw_jobs {
        bounded.push(("SPAWN_GATE_JOBS".to_string(), cap_str));
    }
    bounded
}

pub(super) fn with_bounded_jobs(env: &[(String, String)]) -> Vec<(String, String)> {
    with_jobs_cap(env, 1)
}

pub(super) fn preflight_load(
    host: &GateHost<'_>,
    deadline: Instant,
) -> Result<Option<f64>, GateFailure> {
    let mut current = (host.load_1m)();
    let mut attempt = 0_usize;
    while host.policy.is_high(current) && attempt < host.policy.max_backoff_attempts {
        check_stop_or_halt()?;
        let wait_ms = host
            .policy
            .backoff_ms
            .saturating_mul(1_u64 << attempt.min(10))
            .min(15_000);
        let wait = Duration::from_millis(wait_ms);
        let remaining = deadline.saturating_duration_since(Instant::now());
        if wait.is_zero() || remaining <= wait.saturating_mul(2) {
            break;
        }
        (host.sleep)(wait);
        attempt += 1;
        current = (host.load_1m)();
    }
    Ok(current)
}

pub(super) fn retry_rejected_under_load(
    host: &GateHost<'_>,
    req: &GateRequest<'_>,
    env: &[(String, String)],
    deadline: Instant,
    mut first: Verdict,
    load_after: Option<f64>,
    seen: &mut Option<String>,
) -> Result<Verdict, GateFailure> {
    let first_tests = extract_failing_tests(&first.output);
    let first_timeout = has_load_timeout_signature(&first.reason, &first.output);
    let bounded_env = with_bounded_jobs(env);
    let first_scenario = failing_scenario_name(&first.reason);

    for attempt in 0..host.policy.max_load_retries {
        check_stop_or_halt()?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining < Duration::from_secs(1) {
            break;
        }
        let wait = Duration::from_millis(host.policy.backoff_ms);
        if !wait.is_zero() && remaining > wait.saturating_mul(2) {
            (host.sleep)(wait);
        }
        let budget = deadline.saturating_duration_since(Instant::now());
        if budget.is_zero() {
            break;
        }
        match run_once(host, req, &bounded_env, budget, None, seen) {
            Ok(mut retry) if retry.accepted => {
                if is_check_name(&first_scenario)
                    && !retry.flakes.iter().any(|item| item == &first_scenario)
                {
                    retry.flakes.push(first_scenario);
                }
                let _ = writeln!(
                    retry.output,
                    "! gate: initial rejection under high host load recovered on serial retry \
                     (SPAWN_GATE_JOBS=1, attempt {})",
                    attempt + 1
                );
                return Ok(retry);
            }
            Ok(retry) => {
                let load_retry = (host.load_1m)();
                let retry_tests = extract_failing_tests(&retry.output);
                let retry_timeout = has_load_timeout_signature(&retry.reason, &retry.output);
                let deterministic = (!first_timeout && !retry_timeout)
                    && ((!first_tests.is_empty() && first_tests == retry_tests)
                        || (first_tests.is_empty()
                            && retry_tests.is_empty()
                            && (!host.policy.is_high(load_retry) || first.reason == retry.reason)));
                if deterministic {
                    return Ok(retry);
                }
                let load_induced = (first_timeout
                    || retry_timeout
                    || (!first_tests.is_empty()
                        && !retry_tests.is_empty()
                        && first_tests != retry_tests))
                    && (host.policy.is_high(load_after) || host.policy.is_high(load_retry));
                if load_induced {
                    let scenario = failing_scenario_name(&retry.reason);
                    let load_sensitive = if is_scenario_name(&scenario) {
                        vec![scenario.clone()]
                    } else {
                        Vec::new()
                    };
                    let log = format!(
                        "{}\n! gate: load-sensitive failure persisted across serial retry \
                         (load_1m after={load_after:?}, retry={load_retry:?}, \
                         high_load_threshold={:?}, threshold_scope=system_loadavg_online_cores)\n{}",
                        first.output.trim_end(),
                        host.policy.max_load,
                        retry.output
                    );
                    return Err(GateFailure::CannotJudge {
                        scenario,
                        log,
                        load_sensitive,
                    });
                }
                first = retry;
            }
            Err(GateFailure::Timeout) if host.policy.is_high((host.load_1m)()) => {
                return Err(GateFailure::CannotJudge {
                    scenario: first_scenario,
                    log: first.output,
                    load_sensitive: Vec::new(),
                });
            }
            Err(other) => return Err(other),
        }
    }
    Ok(first)
}
