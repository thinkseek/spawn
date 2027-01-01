//! Speculative disjoint merge-train gate scheduling for a single mission/source.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use spawn_core::coord::{FileLockLease, leases_conflict};
use spawn_core::feature_priority::PriorityBand;
use spawn_postgres::PostgresStore;

use super::landing::{landing_candidate, landing_message, materialize_candidate};
use super::{
    D6SnapshotLookup, Judge, Mission, Ready, Task, TaskState, git_in, integrator_ref,
    mission_task_bands,
};
use crate::sources::{self, StrErr as _, source_head};

pub(super) const GATE_TRAIN_DEPTH_ENV: &str = "SPAWN_GATE_TRAIN_DEPTH";
pub(super) const DEFAULT_GATE_TRAIN_DEPTH: usize = 4;
pub(super) const MAX_GATE_TRAIN_DEPTH: usize = 8;

/// Speculative merge-train metadata carried on `Ready` and `JudgeTask`.
#[derive(Clone, Debug)]
pub(super) enum TrainSlot {
    /// Slot 0 precomputed on live `main`; lands eagerly on accept.
    Head { candidate: String },
    /// Speculative follow-on slot (`slot >= 1`) stacked on a prior slot's
    /// candidate; defers landing to `advance_mission_source` and skips
    /// head re-gate on failure until `main` reaches its base.
    Speculative {
        slot: usize,
        candidate: String,
        root_main: String,
    },
}

impl TrainSlot {
    pub(super) fn slot(&self) -> usize {
        match self {
            Self::Head { .. } => 0,
            Self::Speculative { slot, .. } => *slot,
        }
    }

    pub(super) fn candidate(&self) -> &str {
        match self {
            Self::Head { candidate } | Self::Speculative { candidate, .. } => candidate,
        }
    }

    pub(super) fn root_main(&self) -> Option<&str> {
        match self {
            Self::Head { .. } => None,
            Self::Speculative { root_main, .. } => Some(root_main),
        }
    }

    pub(super) fn is_speculative(&self) -> bool {
        matches!(self, Self::Speculative { .. })
    }
}

pub(super) fn parse_train_depth(raw: Option<&str>) -> usize {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(DEFAULT_GATE_TRAIN_DEPTH)
        .clamp(1, MAX_GATE_TRAIN_DEPTH)
}

pub(super) fn gate_train_depth() -> usize {
    parse_train_depth(crate::config::env_value(GATE_TRAIN_DEPTH_ENV).as_deref())
}

/// True when no lease in `wanted` conflicts with any lease in `held`.
pub(super) fn leases_disjoint(held: &[FileLockLease], wanted: &[FileLockLease]) -> bool {
    !wanted
        .iter()
        .any(|w| held.iter().any(|h| leases_conflict(w, h)))
}

fn commit_tree_oid(mirror: &Path, commit: &str) -> Option<String> {
    let mpath = mirror.to_string_lossy();
    let _hold = sources::hold_safe_mirror(mirror).ok()?;
    let tree = git_in(&mpath, &["rev-parse", &format!("{commit}^{{tree}}")]).ok()?;
    let trimmed = tree.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// True when commits `a` and `b` in `mirror` resolve to the exact same Git tree OID.
pub(super) fn trees_equal(mirror: &Path, a: &str, b: &str) -> bool {
    a == b
        || matches!(
            (commit_tree_oid(mirror, a), commit_tree_oid(mirror, b)),
            (Some(ta), Some(tb)) if ta == tb
        )
}

/// True when live `source` `HEAD` equals `base` or shares its exact tree OID.
pub(super) fn base_matches_live_main(mirror: &Path, source: &str, base: &str) -> bool {
    source_head(source).is_ok_and(|(_, head)| trees_equal(mirror, &head, base))
}

/// Choose the next `TaskState::Landing` task for `mission`, preferring exact
/// `HEAD` base match, then tree-equivalent match (after Graft squash land),
/// before falling back to the first landing task so stale slots clear cleanly.
pub(super) fn select_next_landing<'a>(
    tasks: &'a [Task],
    mirror: &Path,
    source: &str,
) -> Option<&'a Task> {
    let mut landing = tasks.iter().filter(|t| t.state == TaskState::Landing);
    let first = landing.next()?;
    let rest: Vec<&Task> = landing.collect();
    if rest.is_empty() {
        return Some(first);
    }
    let Ok((_, head)) = source_head(source) else {
        return Some(first);
    };
    let all = std::iter::once(first).chain(rest);
    if let Some(exact) = all
        .clone()
        .find(|t| t.base.as_deref() == Some(head.as_str()))
    {
        return Some(exact);
    }
    if let Some(ht) = commit_tree_oid(mirror, &head)
        && let Some(eq) = all.clone().find(|t| {
            t.base
                .as_deref()
                .and_then(|b| commit_tree_oid(mirror, b))
                .as_deref()
                == Some(ht.as_str())
        })
    {
        return Some(eq);
    }
    Some(first)
}

fn pin_train_ref(mirror: &Path, mission_id: i64, task_id: i64, commit: &str) {
    let mpath = mirror.to_string_lossy();
    if sources::hold_safe_mirror(mirror).is_ok() {
        let _ = git_in(
            &mpath,
            &[
                "update-ref",
                &format!("refs/spawn-train/{mission_id}/{task_id}"),
                commit,
            ],
        );
    }
}

fn clear_mission_train_refs(mirror: &Path, mission_id: i64) {
    let mpath = mirror.to_string_lossy();
    let Ok(_hold) = sources::hold_safe_mirror(mirror) else {
        return;
    };
    let prefix = format!("refs/spawn-train/{mission_id}/");
    if let Ok(out) = git_in(&mpath, &["for-each-ref", "--format=%(refname)", &prefix]) {
        for r in out.lines().map(str::trim).filter(|l| !l.is_empty()) {
            let _ = git_in(&mpath, &["update-ref", "-d", r]);
        }
    }
}

fn build_speculative_candidate(
    ctx: &TrainSource<'_>,
    base: &str,
    task: &Task,
    branch: &str,
) -> Result<Option<String>, String> {
    let repo = sources::open_workspace_store_readonly(&ctx.mirror, ctx.root, ctx.store)?;
    let mpath = ctx.mirror.to_string_lossy();
    Judge::sync_judge_main_into_d6(
        repo.d6_workspace(),
        &ctx.mirror,
        base,
        Some(branch),
        Some(&integrator_ref(&task.agent_id)),
    )?;
    if Judge::store_has_pending_merge(&repo, &task.agent_id)
        || !Judge::store_conflict_markers(&repo, &mpath, base, branch)?.is_empty()
    {
        return Ok(None);
    }
    let msg = landing_message(task, branch);
    let cand = if matches!(
        Judge::lookup_d6_snapshot(repo.d6_workspace(), base)?,
        D6SnapshotLookup::Found(_)
    ) {
        Judge::d6_landing_candidate(repo.d6_workspace(), base, branch, &msg)?
    } else {
        landing_candidate(&mpath, base, branch, &msg)?
    };
    let Some(candidate) = cand else {
        return Ok(None);
    };
    materialize_candidate(ctx.store, ctx.root, &ctx.mirror, &candidate)?;
    let changed = Judge::store_tree_id(&repo, &mpath, &candidate)?
        != Judge::store_tree_id(&repo, &mpath, base)?;
    Ok(changed.then_some(candidate))
}

pub(super) struct TrainSource<'a> {
    pub(super) store: &'a Arc<PostgresStore>,
    pub(super) root: &'a Path,
    pub(super) mission: &'a Mission,
    pub(super) source: &'a str,
    pub(super) mirror: PathBuf,
    pub(super) main: String,
    pub(super) scenarios: &'a Path,
    pub(super) names: Vec<String>,
    pub(super) count: u32,
    pub(super) shares_server: bool,
}

impl TrainSource<'_> {
    fn make_ready(
        &self,
        bands: &HashMap<i64, PriorityBand>,
        main: String,
        task: &Task,
        probe: Option<String>,
        candidate: Option<String>,
        train: Option<TrainSlot>,
    ) -> Ready {
        let mut gated = self.mission.clone();
        gated.gate = self.scenarios.to_string_lossy().into_owned();
        gated.scenarios_now = Some(self.names.clone());
        Ready {
            mission: self.mission.id,
            source: self.source.to_string(),
            mirror: self.mirror.clone(),
            main,
            gated,
            count: self.count,
            task: task.clone(),
            priority_band: bands.get(&task.id).copied().unwrap_or(PriorityBand::P2),
            probe,
            candidate,
            train,
        }
    }
}

fn resolve_pushed_branch(
    ctx: &TrainSource<'_>,
    task: &Task,
    existing: Option<String>,
) -> Option<String> {
    if existing.is_some() {
        return existing;
    }
    let sha = sources::fetch_pushed_into(
        &ctx.mirror,
        ctx.source,
        &task.agent_id,
        &integrator_ref(&task.agent_id),
    )
    .ok()??;
    match super::validate_pushed_freshness(ctx.store, &ctx.mirror, task, Some(&sha)).ok()? {
        super::Freshness::Fresh(validated) => Some(validated),
        super::Freshness::Nothing => Some(sha),
        super::Freshness::Stale(_) => None,
    }
}

/// Push Slot 0 (plus up to `gate_train_depth() - 1` disjoint speculative
/// follow-on slots when `!shares_server` and tasks hold disjoint contracts).
pub(super) fn collect_ready_train(
    integrator: &super::Integrator,
    ctx: &TrainSource<'_>,
    ready: &mut Vec<Ready>,
) -> Result<(), String> {
    let bands = mission_task_bands(ctx.mission, Some(ctx.root));
    let ordered = ctx.mission.ready_in_fairness_order_with_priorities(&bands);
    let depth = if ctx.shares_server {
        1
    } else {
        gate_train_depth()
    };
    let mut eligible = Vec::new();
    for task in ordered {
        if integrator.backs_off(ctx.mission, task).is_some() {
            continue;
        }
        let Ok((probe, pushed)) = integrator.red_probe_decision(
            ctx.store,
            ctx.mission,
            ctx.source,
            &ctx.main,
            task,
            &ctx.mirror,
        ) else {
            continue;
        };
        if integrator.controller_behind(
            ctx.store,
            ctx.mission,
            task,
            ctx.source,
            &ctx.mirror,
            ctx.scenarios,
        )? || integrator.nightly_holds(ctx.mission, task, ctx.source)
        {
            return Ok(());
        }
        let is_probe = probe.is_some();
        eligible.push((task, probe, pushed));
        if depth <= 1 || is_probe {
            break;
        }
    }
    let Some((t0, p0, b0)) = eligible.first().cloned() else {
        return Ok(());
    };
    let c0_bundle = if depth > 1 && p0.is_none() && eligible.len() >= 2 {
        match (
            ctx.store.task_contract_held(t0.id).se()?,
            resolve_pushed_branch(ctx, t0, b0.clone()),
        ) {
            (Some(h), Some(br)) => build_speculative_candidate(ctx, &ctx.main, t0, &br)
                .ok()
                .flatten()
                .map(|c0| (c0, br, h.contract.leases.into_iter().collect::<Vec<_>>())),
            _ => None,
        }
    } else {
        None
    };
    let Some((tip, b0_resolved, acc_leases)) = c0_bundle else {
        ready.push(ctx.make_ready(&bands, ctx.main.clone(), t0, p0, b0, None));
        return Ok(());
    };
    clear_mission_train_refs(&ctx.mirror, ctx.mission.id);
    pin_train_ref(&ctx.mirror, ctx.mission.id, t0.id, &tip);
    ready.push(ctx.make_ready(
        &bands,
        ctx.main.clone(),
        t0,
        None,
        Some(b0_resolved),
        Some(TrainSlot::Head {
            candidate: tip.clone(),
        }),
    ));
    append_speculative_slots(
        ctx,
        &bands,
        eligible.into_iter().skip(1),
        (tip, acc_leases, depth),
        ready,
    );
    Ok(())
}

fn append_speculative_slots<'a>(
    ctx: &TrainSource<'_>,
    bands: &HashMap<i64, PriorityBand>,
    rest: impl Iterator<Item = (&'a Task, Option<String>, Option<String>)>,
    (mut tip, mut acc_leases, depth): (String, Vec<FileLockLease>, usize),
    ready: &mut Vec<Ready>,
) {
    let mut slot = 1usize;
    for (task, probe, pushed) in rest {
        if slot >= depth {
            break;
        }
        if probe.is_some() {
            continue;
        }
        let Ok(Some(held)) = ctx.store.task_contract_held(task.id) else {
            continue;
        };
        let wanted: Vec<FileLockLease> = held.contract.leases.into_iter().collect();
        if !leases_disjoint(&acc_leases, &wanted) {
            continue;
        }
        let Some(branch) = resolve_pushed_branch(ctx, task, pushed) else {
            continue;
        };
        let Ok(Some(next_cand)) = build_speculative_candidate(ctx, &tip, task, &branch) else {
            continue;
        };
        pin_train_ref(&ctx.mirror, ctx.mission.id, task.id, &next_cand);
        acc_leases.extend(wanted);
        ready.push(ctx.make_ready(
            bands,
            tip,
            task,
            None,
            Some(branch),
            Some(TrainSlot::Speculative {
                slot,
                candidate: next_cand.clone(),
                root_main: ctx.main.clone(),
            }),
        ));
        tip = next_cand;
        slot += 1;
    }
}

#[cfg(test)]
#[path = "train_tests.rs"]
mod tests;
