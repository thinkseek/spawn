//! `spawn gc --host` (and `--all`): the host's own scratch, in two tiers.
//! L0 first: Spawn's scratch directories on the RAM root (a tmpfs,
//! `/dev/shm` by default), as memory runs out before disk does; under
//! memory pressure the biggest go first. Then L1, the disk: Spawn's scratch
//! directories and runner logs and the PostgreSQL test clusters in the tmp
//! roots, and the build directories of the linked worktrees under
//! `--worktree-root`. A tier is found, walked, judged and reclaimed before
//! the next is walked.
//!
//! Fail-closed. Only entries named as Spawn's (or a `*-pg*` cluster, or a
//! tagged `target`) are candidates, and each stays for the first reason
//! that holds: a symlink; another user's; moved; on, in or around a
//! protected path (D6's `spawn-d6*` stores whatever this run's environment
//! says, the configured Spawn directories); a mount point or holding one;
//! a main checkout's; holding another filesystem, another user's entry, a
//! D6 store, a transcript or anything that cannot be read (walked from
//! descriptors, nothing passed over); a held lock, a running pid, owner
//! record or postmaster, or (Linux) a process using it, a lock on a file
//! in it or a socket bound in it; a change within its TTL; else the dry
//! run. Only `--apply` removes, from file descriptors (`remove`).
//!
//! Modules, lowest first (acyclic): `verdict` (the algebra), `walk` (one
//! walk of a candidate), `live` (signs of life), `rules` (TTLs, protected
//! paths, the host's facts and the judgment), `options` (the flags and the
//! plan they make), `finders`, `remove` and `report`; this file runs them.

mod finders;
mod live;
mod options;
mod remove;
mod report;
mod rules;
mod verdict;
mod walk;

use std::cmp::Reverse;
use std::fs;
use std::time::SystemTime;

use remove::remove;
use rules::Judge;
use verdict::{Candidate, Tier};
use walk::{Footprint, footprint};

pub(super) use options::{HostFlags, HostPlan};
pub(super) use remove::Removal;
pub(super) use report::{HostGcOutcome, print_host_report};
pub(super) use rules::{HostFacts, MemoryPressure, Mounts, Ttls};
pub(super) use verdict::{GcDecision, GcItem, SkipReason};

// What the tests build plans and facts from, beside the above.
#[cfg(test)]
pub(super) use live::{Procs, parse_locks, parse_sockets};
#[cfg(test)]
pub(super) use options::{RamAbsence, RamRoot};
#[cfg(test)]
pub(super) use remove::Judged;
#[cfg(test)]
pub(super) use rules::Protected;
#[cfg(test)]
pub(super) use verdict::GcKind;
#[cfg(test)]
pub(super) use walk::footprint as walk_footprint;

/// Sweeps the host as `plan` says, judging by `facts` at `now`; removes
/// only when `apply`.
pub(super) fn sweep_host(
    plan: &HostPlan,
    facts: &HostFacts,
    apply: bool,
    now: SystemTime,
    warnings: &mut Vec<String>,
) -> HostGcOutcome {
    let candidates = finders::find(plan, warnings);
    let judge = Judge {
        ttl: plan.ttl,
        protected: &plan.protected,
        facts,
        now,
    };
    let mut items = Vec::with_capacity(candidates.len());
    for tier in [Tier::L0, Tier::L1] {
        let mut order: Vec<&Candidate> = candidates
            .iter()
            .filter(|candidate| candidate.kind.tier() == tier)
            .collect();
        if tier == Tier::L0 && facts.pressure == MemoryPressure::High {
            order.sort_by_cached_key(|candidate| Reverse(would_free(&judge, candidate)));
        }
        // Each is walked just before it is judged, and removed at once.
        for candidate in order {
            let walked = judge.before_walk(candidate).map_or_else(
                || Ok(footprint(&candidate.path, &candidate.meta, facts.uid)),
                Err,
            );
            items.push(decide(&judge, candidate, walked, apply, warnings));
        }
    }
    HostGcOutcome::new(plan, facts.pressure, items)
}

/// What `candidate` holds, to order the RAM tier under pressure: 0 when it
/// is refused before any walk, or by the walk (the same descriptor walk,
/// on its own filesystem only).
fn would_free(judge: &Judge<'_>, candidate: &Candidate) -> u64 {
    if judge.before_walk(candidate).is_some() {
        return 0;
    }
    let walked = footprint(&candidate.path, &candidate.meta, judge.facts.uid);
    if walked.refused.is_some() {
        return 0;
    }
    walked.bytes
}

/// The one decision `candidate` gets, and the removal it calls for.
fn decide(
    judge: &Judge<'_>,
    candidate: &Candidate,
    walked: Result<Footprint, SkipReason>,
    apply: bool,
    warnings: &mut Vec<String>,
) -> GcItem {
    let (bytes, decision) = match walked {
        Err(reason) => (0, GcDecision::Skip(reason)),
        Ok(walked) => {
            let decision = match judge.after_walk(candidate, &walked) {
                Some(reason) => GcDecision::Skip(reason),
                None if !apply => GcDecision::Skip(SkipReason::DryRun),
                None => reclaim(candidate, walked.bytes, judge.facts.uid, warnings),
            };
            (walked.bytes, decision)
        }
    };
    GcItem {
        kind: candidate.kind,
        path: candidate.path.display().to_string(),
        bytes,
        decision,
    }
}

/// Removes `candidate` (`bytes` when judged) as the user `uid`: what it
/// freed, or why it stays when it is not the entry judged any more.
fn reclaim(candidate: &Candidate, bytes: u64, uid: u32, warnings: &mut Vec<String>) -> GcDecision {
    match remove(candidate, uid) {
        Ok(()) => GcDecision::Reclaim { bytes },
        Err(Removal::Moved) => GcDecision::Skip(SkipReason::OutsideAllowedRoot),
        Err(Removal::Failed(why)) => {
            warnings.push(format!(
                "host gc: removing {} stopped part way: {why}",
                candidate.path.display()
            ));
            let left = fs::symlink_metadata(&candidate.path)
                .map_or(0, |meta| footprint(&candidate.path, &meta, uid).bytes);
            GcDecision::Reclaim {
                bytes: bytes.saturating_sub(left),
            }
        }
    }
}
