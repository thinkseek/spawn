//! A contracted task's handoff: the draft its worker wrote
//! (`.spawn/handoff.json`, after the delivery's mark, read the safe way as
//! a report is), sealed against the turn's checkpoint ([`super::seal`]),
//! checked against the contract's path-only invariants before any gate
//! runs ([`super::invariants`]), and recorded as the task's report
//! (`spawn_task_reported` with the packet: the report is its summary).
//!
//! A draft that does not seal, or whose changes break an invariant, is not
//! taken: the task stays delivered, the file stays, and the worker is told
//! once per content (a note keyed by the content's digest under
//! [`REFUSED_KEY`]), the note sent again only when it was refused before
//! anything was typed. A contracted task's report is its handoff only: a
//! prose report is never taken in its place (its worker is told so), so
//! no change of a contracted task reaches a gate unchecked. A store or
//! database that fails is the host's fault: logged, and the next pass
//! tries again.

use std::path::Path;

use spawn_core::coord::{RECORD_CAP, Sha256};
use spawn_core::id::CommitId;
use spawn_core::port::StoreError;
use spawn_host::tree_path::TreePath;
use spawn_postgres::{HeldContract, PostgresStore, TaskMerge};

use super::REPORT;
use super::invariants::{self, Violation};
use super::lines::one_line;
use super::mounts::Mounts;
use super::rows::TaskRow;
use super::seal::{SealRefusal, Sealing, parse_draft, seal};
use super::seal_d6::D6Tree;
use super::stub::HANDOFF;
use super::taken::{delivery_mark, taken};
use super::unfinished_note::{REFUSED_KEY, note_retry, send_note};
use super::waits::Waits;
use crate::coord_store::cas::ContextCas;
use crate::dispatch::Facts;

/// Where a sealed handoff's draft is kept, relative to the workspace.
fn kept(task: i64) -> TreePath {
    TreePath::from(format!(".spawn/reports/task-{task}.handoff.json").as_str())
}

/// The draft in `workspace` written for the delivery `key`, if there is a
/// new one (at or after the delivery's mark, as [`super::reports`] reads a
/// report); none otherwise. An unreadable one is an error.
fn draft_bytes(workspace: &Path, key: &str) -> Result<Option<Vec<u8>>, String> {
    use spawn_host::agent_files::{open_regular, read_regular};
    let limit = u64::try_from(RECORD_CAP + 1).unwrap_or(u64::MAX);
    let Some((bytes, metadata, _)) = read_regular(workspace, &TreePath::from(HANDOFF), limit)
        .map_err(|error| format!("{HANDOFF}: {error}"))?
    else {
        return Ok(None);
    };
    let written = metadata
        .modified()
        .map_err(|error| format!("{HANDOFF}: {error}"))?;
    let sent = open_regular(workspace, &delivery_mark(key))
        .map_err(|error| format!("the delivery's mark: {error}"))?
        .map(|mark| mark.metadata.modified())
        .transpose()
        .map_err(|error| format!("the delivery's mark: {error}"))?;
    Ok((sent.is_none_or(|sent| written >= sent)).then_some(bytes))
}

/// Why a draft was not taken: said to the worker.
enum NotTaken {
    /// It did not seal.
    Seal(SealRefusal),
    /// Its changes break invariants of the contract.
    Broken(Vec<Violation>),
    /// The store refused the sealed packet's content (credential-shaped
    /// text: masked, it would be another record).
    Rejected(String),
    /// The worker wrote a prose report and no handoff: a contracted task's
    /// report is its sealed handoff only, so its changes are always
    /// checked against its contract before any gate.
    Prose,
}

impl NotTaken {
    fn describe(&self) -> String {
        match self {
            Self::Seal(refusal) => refusal.describe(),
            Self::Rejected(why) => format!("the store refused it ({why})"),
            Self::Prose => format!(
                "the task has a contract, so its report is `{HANDOFF}` (JSON, as your prompt \
                 says), never `{REPORT}`; `{REPORT}` is left where it is"
            ),
            Self::Broken(violations) => violations
                .iter()
                .map(Violation::describe)
                .collect::<Vec<_>>()
                .join("; "),
        }
    }
}

/// What became of a new draft.
enum Decided {
    /// Sealed, checked and recorded as the task's report.
    Taken { digest: Sha256, lines: Vec<String> },
    /// Sealed and checked, but the task was no longer delivered: nothing
    /// recorded.
    NotDelivered,
    /// Not taken: the worker is told.
    Refused(NotTaken),
}

/// Collect the handoff of the contracted `task`, whose worker's turn ended
/// ([`Facts::report_due`]). Without a new draft, its report (`prose`, if
/// it wrote one) is never taken in its place: the worker is told the
/// handoff is the report ([`NotTaken::Prose`]), and the task stays
/// delivered. Returns log lines.
pub(super) fn collect_handoff(
    store: &PostgresStore,
    task: &TaskRow,
    facts: &Facts,
    mounts: &Mounts,
    prose: Option<&str>,
    waits: &Waits,
    now_ms: i64,
) -> Vec<String> {
    let Some(held) = &task.contract else {
        return Vec::new();
    };
    let Some(workspace) = mounts.dir(&task.agent_id) else {
        return Vec::new();
    };
    let failed = |error: String| vec![format!("deliver: task #{} handoff: {error}", task.id)];
    let bytes = match draft_bytes(&workspace, &task.delivery_key()) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => {
            return prose.map_or_else(Vec::new, |text| {
                refuse(
                    store,
                    task,
                    facts,
                    text.as_bytes(),
                    &NotTaken::Prose,
                    waits,
                    now_ms,
                )
            });
        }
        Err(error) => return failed(error),
    };
    match decide(store, task, held, facts, mounts.root(), &workspace, &bytes) {
        Ok(Decided::Taken { digest, mut lines }) => {
            lines.push(format!(
                "deliver: task #{} reported, handoff {digest}",
                task.id
            ));
            lines
        }
        Ok(Decided::NotDelivered) => Vec::new(),
        Ok(Decided::Refused(not_taken)) => {
            refuse(store, task, facts, &bytes, &not_taken, waits, now_ms)
        }
        Err(error) => failed(error),
    }
}

/// Seal the draft `bytes` of `task` under `held` against the turn's
/// checkpoint, check it, and record it; its draft is put aside in
/// `workspace`, where it is mounted, of the host whose workspaces are
/// under `root`.
fn decide(
    store: &PostgresStore,
    task: &TaskRow,
    held: &HeldContract,
    facts: &Facts,
    root: &Path,
    workspace: &Path,
    bytes: &[u8],
) -> Result<Decided, String> {
    let draft = match parse_draft(bytes) {
        Ok(draft) => draft,
        Err(refusal) => return Ok(Decided::Refused(NotTaken::Seal(refusal))),
    };
    let checkpoint = facts
        .checkpoint
        .as_deref()
        .ok_or("the worker has no checkpoint to seal against")?;
    let cas_dir = crate::config::D6RuntimeConfig::from_env()?.effective_cas_dir(root);
    let cas = spawn_host::CasMerkleStore::open(&cas_dir)
        .map_err(|error| format!("open the D6 store at {}: {error}", cas_dir.display()))?;
    let turn = D6Tree::of_commit(&cas, store, checkpoint)?;
    // The contract's base, or the main the latest merge since the contract
    // took in: never the merge itself, which holds the task's earlier work.
    let base_tree = match store
        .task_merge(task.id, checkpoint)
        .map_err(|error| error.to_string())?
    {
        TaskMerge::UnknownCheckpoint => {
            return Err(format!(
                "the checkpoint {checkpoint} is none of task #{}'s session: nothing is sealed \
                 against it",
                task.id
            ));
        }
        TaskMerge::Unmerged => D6Tree::of_commit(&cas, store, held.contract.base.commit.as_str())?,
        TaskMerge::Merged(merge) => D6Tree::merged_main(&cas, store, &merge)?,
    };
    let sealing = Sealing {
        task: task.id,
        contract: held.digest,
        commit: CommitId::new(checkpoint).map_err(|error| error.to_string())?,
        touched: base_tree.touched(&turn)?,
    };
    let (packet, digest) = match seal(draft, sealing, &turn) {
        Ok(sealed) => sealed,
        Err(SealRefusal::Store(error)) => return Err(error),
        Err(refusal) => return Ok(Decided::Refused(NotTaken::Seal(refusal))),
    };
    let added = invariants::added(&packet.touched, &turn, &base_tree)?;
    let violations = invariants::check(&held.contract, &packet.touched, &added, &turn)?;
    if !violations.is_empty() {
        return Ok(Decided::Refused(NotTaken::Broken(violations)));
    }
    match store.task_reported_handoff(&packet) {
        Ok(true) => {}
        Ok(false) => return Ok(Decided::NotDelivered),
        Err(StoreError::Rejected(why)) => return Ok(Decided::Refused(NotTaken::Rejected(why))),
        Err(error) => return Err(error.to_string()),
    }
    let mut lines = Vec::new();
    taken(store, root, task, &task.delivery_key(), &mut lines);
    let _ =
        spawn_host::agent_files::rename_within(workspace, &TreePath::from(HANDOFF), &kept(task.id));
    // The packet's copy for distribution; the log already holds it.
    let context = ContextCas::open(&cas_dir).and_then(|context| {
        let stored = context.put(&packet)?;
        context.pin_task(task.id, &[stored])
    });
    if let Err(error) = context {
        lines.push(format!(
            "deliver: task #{} handoff {digest} is not in the context store: {error}",
            task.id
        ));
    }
    Ok(Decided::Taken { digest, lines })
}

/// The key of the note about `task`'s draft whose content is `bytes`.
fn refused_key(task: &TaskRow, bytes: &[u8]) -> String {
    let digest = Sha256::of(bytes).to_string();
    let short = digest.strip_prefix("sha256:").unwrap_or(&digest);
    format!(
        "{REFUSED_KEY}{}-{}-{}",
        task.id,
        task.revisions,
        &short[..16]
    )
}

/// What a worker whose draft was not taken is told. It opens with a header
/// no one can read as a new task or as the answer to a question.
fn refused_note(task: i64, not_taken: &NotTaken) -> String {
    format!(
        "[Your handoff on task #{task} was not taken — this is not a new task]\n\
Spawn did not take `{HANDOFF}`: {}. Fix it, then rewrite `{HANDOFF}` once, when everything is \
done: the task stays with you.",
        one_line(&not_taken.describe(), 1500)
    )
}

/// Tell `task`'s worker its draft `bytes` was not taken, once per content:
/// a note already sent is sent again only when it was refused before
/// anything was typed ([`note_retry`]). Returns log lines.
fn refuse(
    store: &PostgresStore,
    task: &TaskRow,
    facts: &Facts,
    bytes: &[u8],
    not_taken: &NotTaken,
    waits: &Waits,
    now_ms: i64,
) -> Vec<String> {
    let key = refused_key(task, bytes);
    let retry_prefix = format!("{key}-retry-");
    let sent = facts
        .dispatched
        .iter()
        .any(|sent| sent.key == key || sent.key.starts_with(&retry_prefix));
    let key = if sent {
        let Some(retry) = note_retry(&key, facts, waits, now_ms) else {
            return Vec::new();
        };
        retry
    } else {
        key
    };
    match send_note(store, task, &key, refused_note(task.id, not_taken)) {
        Ok(_) => vec![format!(
            "deliver: task #{} handoff not taken ({}); its worker told ({key})",
            task.id,
            one_line(&not_taken.describe(), 300)
        )],
        Err(error) => vec![format!("deliver: task #{} handoff note: {error}", task.id)],
    }
}
