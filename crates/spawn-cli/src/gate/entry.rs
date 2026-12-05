//! Judging a candidate ([`judge`]): the entry points, and the load guard
//! around one run.

use super::cpu::{Cpu, host_cores, load_domain_cores, measured_load_1m, on_shared_server};
use super::env::env_value;
use super::failure::{GateFailure, Verdict};
use super::load::{preflight_load, retry_rejected_under_load, with_bounded_jobs, with_jobs_cap};
use super::once::run_once;
use super::policy::{GateHost, GateRequest, LoadPolicy};
use super::room::measured_free_kb;
use std::path::Path;
use std::time::{Duration, Instant};

/// Reject an empty revision at the trusted caller boundary. A nonexistent
/// non-empty revision still goes through git and keeps its old abort class.
pub(crate) fn validate_revision(parameter: &str, value: &str) -> Result<(), String> {
    if value.trim().is_empty() {
        Err(format!("gate {parameter} revision is empty or whitespace"))
    } else {
        Ok(())
    }
}

/// Judge `candidate` against `base` in `repo` with the scenarios in
/// `scenarios`, and the task scenario when there is one. `env` is the
/// gate's whole environment ([`gate_env`](super::env::gate_env)).
#[allow(clippy::too_many_arguments)]
pub(crate) fn judge(
    gate: &Path,
    repo: &Path,
    base: &str,
    candidate: &str,
    scenarios: &Path,
    scenario: Option<&Path>,
    env: &[(String, String)],
    limit: Duration,
    host_load: &crate::config::GateLoadEnv,
) -> Result<Verdict, GateFailure> {
    judge_seeing_base_check(
        gate, repo, base, candidate, scenarios, scenario, env, limit, host_load,
    )
    .0
}

/// [`judge`], and the red check the gate found passing on the base before
/// any candidate code ran (SPAWN_GATE_BASE_CHECK), whatever the gate's
/// outcome: a verdict, a host fault on another check, no room, a scenario
/// it cannot judge, an abort. The gate writes it to its verdict file as soon
/// as it passes ([`seen_base_check`](super::facts::seen_base_check)), and only that file is believed.
#[allow(clippy::too_many_arguments)]
pub(crate) fn judge_seeing_base_check(
    gate: &Path,
    repo: &Path,
    base: &str,
    candidate: &str,
    scenarios: &Path,
    scenario: Option<&Path>,
    env: &[(String, String)],
    limit: Duration,
    host_load: &crate::config::GateLoadEnv,
) -> (Result<Verdict, GateFailure>, Option<String>) {
    let mut seen = None;
    // In a judging's directory when this thread runs one (gate v2 step 2,
    // integrate::judging), else under the temporary directory as before.
    let parent = crate::integrate::judging::directory().unwrap_or_else(std::env::temp_dir);
    let judged = judge_in(
        &parent,
        &measured_free_kb,
        gate,
        repo,
        base,
        candidate,
        scenarios,
        scenario,
        env,
        limit,
        host_load,
        &mut seen,
    );
    (judged, seen)
}

pub(super) fn judge_with_load(
    host: &GateHost<'_>,
    req: &GateRequest<'_>,
    env: &[(String, String)],
    limit: Duration,
    seen: &mut Option<String>,
) -> Result<Verdict, GateFailure> {
    for (parameter, value) in [("base", req.base), ("candidate", req.candidate)] {
        validate_revision(parameter, value).map_err(GateFailure::Parameter)?;
    }
    let deadline = Instant::now() + limit;
    // A judging adopted from an earlier integrator (gate v2 step 2, D5)
    // takes over the gate that one left running, once: its private
    // directory, its verdict file and its unit.
    let adopted = crate::integrate::judging::take_adopted();
    let adopting = adopted.is_some();

    let (load_before, run_env) = if adopting {
        (None, env.to_vec())
    } else {
        let sampled = preflight_load(host, deadline)?;
        let effective = if host.policy.is_high(sampled) {
            with_bounded_jobs(env)
        } else if let (Some(limit), Some(load_1m)) = (host.policy.max_load, sampled) {
            // The threshold is in the system loadavg domain
            // ([`load_domain_cores`]); the Cpu budget stays affinity
            // scoped ([`host_cores`]). `jobs_under_load` sheds against
            // the absolute threshold, so the two scopes never mix
            // (LOAD-SCOPE-01).
            let shared = on_shared_server(env);
            match Cpu::from_env(
                |name| env_value(env, name).map(str::to_string),
                host_cores(),
            ) {
                Ok(cpu) => {
                    let scaled = cpu.jobs_under_load(shared, 1, load_1m, limit);
                    if scaled < cpu.jobs_for(shared, 1) {
                        with_jobs_cap(env, scaled)
                    } else {
                        env.to_vec()
                    }
                }
                Err(_) => env.to_vec(),
            }
        } else {
            env.to_vec()
        };
        (sampled, effective)
    };

    let remaining = deadline
        .saturating_duration_since(Instant::now())
        .max(Duration::from_millis(1));
    let outcome = run_once(host, req, &run_env, remaining, adopted, seen);
    let load_after = (host.load_1m)();
    let under_high_load = host.policy.is_high(load_before) || host.policy.is_high(load_after);

    match outcome {
        Ok(verdict)
            if !verdict.accepted
                && under_high_load
                && !adopting
                && host.policy.max_load_retries > 0 =>
        {
            retry_rejected_under_load(host, req, env, deadline, verdict, load_after, seen)
        }
        Err(GateFailure::Timeout) if under_high_load && !adopting => {
            Err(GateFailure::CannotJudge {
                scenario: "gate".to_string(),
                log: format!(
                    "gate timed out under elevated host load (load_1m before={load_before:?}, \
                     after={load_after:?})"
                ),
                load_sensitive: Vec::new(),
            })
        }
        other => other,
    }
}

/// [`judge`], with the private directory made under `parent` and free space
/// measured by `free_kb` (a seam for tests: a disk with no room at all).
#[allow(clippy::too_many_arguments)]
pub(super) fn judge_in(
    parent: &Path,
    free_kb: &dyn Fn(&Path) -> Option<u64>,
    gate: &Path,
    repo: &Path,
    base: &str,
    candidate: &str,
    scenarios: &Path,
    scenario: Option<&Path>,
    env: &[(String, String)],
    limit: Duration,
    host_load: &crate::config::GateLoadEnv,
    seen: &mut Option<String>,
) -> Result<Verdict, GateFailure> {
    let policy = LoadPolicy::from_env(
        |name| {
            env_value(env, name)
                .map(str::to_string)
                .or_else(|| host_load.get(name).map(str::to_string))
        },
        // `/proc/loadavg` is system-wide; the threshold must scale by the
        // machine's online cores, not this process's affinity mask
        // (LOAD-SCOPE-01). Job concurrency budgeting still uses host_cores.
        load_domain_cores(),
    );
    let host = GateHost {
        parent,
        free_kb,
        load_1m: &measured_load_1m,
        sleep: &std::thread::sleep,
        policy,
    };
    let req = GateRequest {
        gate,
        repo,
        base,
        candidate,
        scenarios,
        scenario,
    };
    judge_with_load(&host, &req, env, limit, seen)
}
