//! The commands of the shared context plane (`spawn_core::coord`): a
//! task's contract (`spawn task assign --contract-file`, `spawn task
//! contract`), a decision (`spawn decide`), any record by its digest
//! (`spawn context show`), DB/CAS chain export (`spawn context
//! export-chain`), stateless chain verification (`spawn context
//! verify-chain`), and stateless DAG folds (`spawn context plan-waves`,
//! `spawn context verify-dag`).
//!
//! The log is the truth: every record is written through its SQL function,
//! which keeps it inline. The `context` namespace of the D6 store
//! ([`crate::coord_store::cas`]) is how workers and nodes read a record by
//! digest without the database; an open task's records are pinned there,
//! and a record that was evicted is rebuilt from the log ([`show`]).
//! Nothing here writes the D6 `tree` or `blob` namespaces directly (`export_chain`
//! reads them read-only with `OnDamage::Keep`; missing `main` base hydration delegates to
//! `crate::sources::hydrate_source_main_snapshot`).

mod contracted;
mod dag_cmd;
mod decide;
mod export_chain;
mod input;
mod preflight;
mod revision;
mod show;
mod split;
mod verify_chain;

#[cfg(test)]
pub(crate) mod bundle_tests;
#[cfg(test)]
mod guard_tests;
#[cfg(test)]
mod tests;

use serde_json::json;
use spawn_core::coord::Invariant;

pub(crate) use contracted::assign_contracted;
pub(crate) use export_chain::{
    TaskChainVerifyError, configured_trust_policy, persist_verified_chain_bundle,
    verify_mission_chain_classified, verify_task_chain, verify_task_chain_classified,
};
#[cfg(test)]
pub(crate) use export_chain::{
    test_ed25519_public_key, test_ed25519_sign_b64u, with_test_trust_policy,
};
pub(crate) use revision::ContractFile;
pub(crate) use split::task_split_command;

/// `spawn decide`'s usage.
pub(crate) const DECIDE_USAGE: &str = "usage: spawn decide --about mission:N|task:N|fleet (--text <text|-> | --text-file <path>) [--supersedes <digest>] [--cas-dir <dir>]
      (records a decision of the supervisor or the owner, decision.recorded: at most 2 KiB of
       text, about a mission or a task that exists, or the fleet; --supersedes names a recorded
       decision still in force, which it replaces. Its canonical spawn-context-v1 bytes go into
       the D6 store's context namespace (--cas-dir: that store, else SPAWN_D6_CAS_DIR or
       <SPAWN_WORKSPACE_ROOT>/.d6/cas). The same decision again is the record already made.
       Prints {digest, event})";

/// `spawn context`'s usage.
pub(crate) const CONTEXT_USAGE: &str = "usage: spawn context show <digest> [--cas-dir <dir>]
       spawn context export-chain --tasks <id1[,id2,...]> [--cas-dir <dir>]
       spawn context verify-chain --trust-anchors <file> <file|->
       spawn context plan-waves <file|->
       spawn context verify-dag <file|->
       spawn context preflight [--plan <file|->] [--changed-node <id>] [--contract <file>] [--protected <file>] [--touched <p1,p2,...>] [--repo-root <dir>]
      (show: prints the coordination object sha256:<hex> byte for byte, its spawn-context-v1
       bytes: from the D6 store's context namespace, or, when it is not there, rebuilt from
       the log (a contract, a decision or a sealed handoff) and written back. The bytes are
       checked against the digest before they are printed; a digest nothing holds is an error.
       export-chain: assembles a ChainBundle JSON from PG contracts, handoffs, signed acceptance
       records, D6 Merkle diffs/sources, and protected lists for `verify-chain`.
       verify-chain: stateless verification of a chain bundle JSON against --trust-anchors,
       exiting 0 on receipt or 1 on violations.
       plan-waves: folds a dag plan JSON into waves, exiting 0 when the plan folds or 1 when
       refused.
       verify-dag: folds a dag verify request JSON against its event log, exiting 0 when the
       log folds or 1 when refused.
       preflight: offline coordination, contract, ADR-013, and crate-impact check, exiting 0
       when clear or 1 on violations)";

/// `spawn context ...`
pub(crate) fn context_command(rest: &[String]) -> Result<i32, String> {
    match rest.split_first() {
        Some((verb, tail)) if verb == "show" => show::show(tail),
        Some((verb, tail)) if verb == "export-chain" => export_chain::command(tail),
        Some((verb, tail)) if verb == "verify-chain" => verify_chain::command(tail),
        Some((verb, tail)) if verb == "plan-waves" => dag_cmd::plan_waves_command(tail),
        Some((verb, tail)) if verb == "verify-dag" => dag_cmd::verify_dag_command(tail),
        Some((verb, tail)) if verb == "preflight" => preflight::command(tail),
        _ => Err(CONTEXT_USAGE.to_string()),
    }
}

/// `spawn decide ...`
pub(crate) fn decide_command(rest: &[String]) -> Result<i32, String> {
    decide::command(rest)
}

/// `spawn task contract <id> [--contract-file <path>] [--cas-dir <dir>]`:
/// the task's latest contract, written back into the context store and
/// pinned for the task; with `--contract-file`, its next revision written
/// first (its source and base kept unless the file names its own, its
/// context bundle folded again).
pub(crate) fn task_contract_command(rest: &[String]) -> Result<i32, String> {
    let Some((word, tail)) = rest.split_first() else {
        return Err(
            "usage: spawn task contract <id> [--contract-file <path>] [--cas-dir <dir>]".into(),
        );
    };
    let task: i64 = word
        .parse()
        .ok()
        .filter(|task| *task > 0)
        .ok_or_else(|| format!("spawn task contract: <id> is a task id, not {word}"))?;
    let flags = crate::Flags::parse(tail)?;
    let file = ContractFile::from_flags(&flags)?;
    let store = crate::open_store()?;
    let cas = contracted::open_cas(&flags)?;
    let held = store
        .task_contract_held(task)
        .map_err(|error| error.to_string())?;
    let answer = match (file, held) {
        (Some(file), held) => {
            let (mission, revision, prior) = if let Some(held) = &held {
                (
                    held.contract.mission,
                    held.revision
                        .checked_add(1)
                        .ok_or("no revision follows the last")?,
                    Some(&held.contract),
                )
            } else {
                let mission = store
                    .task_mission(task)
                    .map_err(|error| error.to_string())?
                    .ok_or_else(|| format!("no task {task}"))?;
                (mission, 1, None)
            };
            let plan = revision::plan(&store, Some(cas.root()), mission, &file, prior)?;
            let written = contracted::write_revision(&store, &cas, task, revision, &file, &plan)
                .map_err(revision::Refusal::message)?;
            json!({ "task": task, "contract": written.view() })
        }
        (None, Some(held)) => {
            let mut pinned = vec![cas.put(&held.contract)?, held.contract.context.bundle];
            pinned.extend(held.contract.invariants.iter().filter_map(
                |invariant| match invariant {
                    Invariant::ProtectedPathsUntouched { list } => Some(*list),
                    _ => None,
                },
            ));
            cas.pin_task(task, &pinned)?;
            json!({
                "task": task,
                "revision": held.revision,
                "digest": held.digest.to_string(),
                "contract": held.contract,
            })
        }
        (None, None) => return Err(format!("task {task} has no contract")),
    };
    println!(
        "{}",
        serde_json::to_string_pretty(&answer).unwrap_or_default()
    );
    Ok(0)
}
