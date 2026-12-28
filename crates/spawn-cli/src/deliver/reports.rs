//! Report/handoff collection, unfinished-report notes, delivery marks, and workspace context files.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, SystemTime};

use spawn_core::command::{CommandAction, Submission};
use spawn_core::coord::{Invariant, RECORD_CAP, Sha256};
use spawn_core::id::{AgentId, CommitId, IdempotencyKey, Principal, SessionId};
use spawn_core::mission::TaskState;
use spawn_core::port::{CommandQueue, StoreError};
use spawn_host::agent_files::{
    create_new, open_regular, read_regular, remove, rename_within, replace_with,
};
use spawn_host::tree_path::TreePath;
use spawn_postgres::{HeldContract, PostgresStore, TaskMerge};

use super::context_pack::ContextPack;
use super::prompts::{CONTEXT_DIR, HANDOFF, one_line};
use super::seal::{
    D6Tree, SealRefusal, Sealing, Violation, added, check, check_intent, parse_draft_for_seal, seal,
};
use super::state::{NOT_READY_FREE, TaskRow, Waits, Work, not_ready_streak_diagnostic};
use super::unfinished;
use super::{Mounts, REPORT};
use crate::coord_store::cas::ContextCas;
use crate::dispatch::{Facts, Order, Sent};

pub(crate) const PIN_GRACE: Duration = Duration::from_mins(10);
pub(super) const REFUSED_KEY: &str = "handoff-refused-";
const UNFINISHED_KEY: &str = "report-unfinished-";
const DELIVERY_MARKS: &str = ".spawn/deliveries";
const KEPT_REPORTS: &str = ".spawn/reports";
const REPORT_LIMIT: u64 = 1 << 20;
const NOTE_MARKERS: usize = 10;

// --- Delivery Marks & Post-Report Persistence ---

pub(super) fn delivery_mark(key: &str) -> TreePath {
    TreePath::from(format!("{DELIVERY_MARKS}/{key}").as_str())
}

fn taken(store: &PostgresStore, root: &Path, task: &TaskRow, key: &str, lines: &mut Vec<String>) {
    let default_repo = crate::config::env_value("SPAWN_GIT_REPO").map(std::path::PathBuf::from);
    match crate::sources::persist_task_worker_commits(
        store,
        default_repo.as_deref(),
        root,
        &task.agent_id,
        task.id,
        "head",
    ) {
        Ok(Some(sha)) => lines.push(format!(
            "deliver: task #{} preserved worker HEAD {sha} in {}",
            task.id,
            spawn_host::workspace_rules::task_head_ref(task.id, "head")
        )),
        Ok(None) => {}
        Err(error) => lines.push(format!(
            "deliver: task #{} worker HEAD preserve: {error}",
            task.id
        )),
    }
    let _ = remove(&root.join(&task.agent_id), &delivery_mark(key));
}

pub(super) fn put_aside(workspace: &Path, task: i64) {
    let report = TreePath::from(REPORT);
    let kept = TreePath::from(format!("{KEPT_REPORTS}/task-{task}.md").as_str());
    if rename_within(workspace, &report, &kept).is_err() {
        let _ = remove(workspace, &report);
    }
}

fn delivery_base_key(key: &str) -> &str {
    let mut base = key;
    loop {
        let stripped = ["-moved-", "-retry-"].into_iter().find_map(|suffix| {
            let (head, tail) = base.rsplit_once(suffix)?;
            (!tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit())).then_some(head)
        });
        match stripped {
            Some(head) => base = head,
            None => return base,
        }
    }
}

pub(crate) fn mark_delivery(mounts: &Mounts, order: &Order) -> Result<(), String> {
    let Some(workspace) = mounts.dir(&order.agent_id) else {
        return Ok(());
    };
    if order.task.is_none() {
        return Ok(());
    }
    let mark = delivery_mark(delivery_base_key(&order.key));
    create_new(&workspace, &mark)
        .map(|_| ())
        .map_err(|error| format!("mark {}: {error}", workspace.join(mark.as_path()).display()))
}

// --- Unfinished-Report & Refused-Handoff Notes ---

fn is_note_key(key: &str) -> bool {
    key.starts_with(UNFINISHED_KEY) || key.starts_with(REFUSED_KEY)
}

pub(super) fn notes(sent: &[Sent]) -> BTreeMap<&str, Vec<&Sent>> {
    let mut out: BTreeMap<&str, Vec<&Sent>> = BTreeMap::new();
    for command in sent {
        let key = match command.key.rsplit_once("-retry-") {
            Some((base, num))
                if !num.is_empty()
                    && num.bytes().all(|b| b.is_ascii_digit())
                    && is_note_key(base) =>
            {
                base
            }
            _ if is_note_key(&command.key) => command.key.as_str(),
            _ => continue,
        };
        out.entry(key).or_default().push(command);
    }
    out
}

pub(super) fn note_retry(key: &str, facts: &Facts, waits: &Waits, now_ms: i64) -> Option<String> {
    let retry = format!("{key}-retry-");
    let attempts: Vec<&Sent> = facts
        .dispatched
        .iter()
        .filter(|s| s.key == key || s.key.starts_with(&retry))
        .collect();
    let last = attempts.last()?;
    if crate::dispatch::reached_with(last.succeeded, last.error.as_deref())
        || attempts.len() > NOT_READY_FREE
    {
        return None;
    }
    let finished = last.finished_at_ms.unwrap_or(last.created_at_ms);
    (now_ms >= finished.saturating_add(waits.not_ready_wait_ms(attempts.len())))
        .then(|| format!("{retry}{}", attempts.len()))
}

fn send_note(
    store: &PostgresStore,
    task: &TaskRow,
    key: &str,
    text: String,
) -> Result<i64, String> {
    let inv = |e: spawn_core::id::InvalidLabel| e.to_string();
    let submission = Submission {
        agent_id: AgentId::new(task.agent_id.clone()).map_err(inv)?,
        session_id: SessionId::new(task.session_id.clone()).map_err(inv)?,
        idempotency_key: IdempotencyKey::new(key.to_string()).map_err(inv)?,
        action: CommandAction::Input {
            text,
            tags: Vec::new(),
        },
    };
    let principal = Principal::new(crate::dispatch::DISPATCHER).map_err(inv)?;
    let id = store
        .submit(&principal, &submission)
        .map_err(|e| e.to_string())?;
    i64::try_from(id.0).map_err(|e| e.to_string())
}

fn unfinished_note_text(task: i64, markers: &[unfinished::Marker]) -> String {
    let mut named: Vec<String> = markers
        .iter()
        .take(NOTE_MARKERS)
        .map(unfinished::Marker::describe)
        .collect();
    if markers.len() > NOTE_MARKERS {
        named.push(format!("and {} more", markers.len() - NOTE_MARKERS));
    }
    format!(
        "[Your report on task #{task} was not taken — this is not a new task]\n\
Your report is not finished: {}; write `{REPORT}` once, when everything is done (draft anywhere \
else, such as `.spawn/draft.md`). Spawn did not take it as task #{task}'s report: the task stays \
with you.",
        named.join("; ")
    )
}

fn refuse_unfinished(
    store: &PostgresStore,
    task: &TaskRow,
    facts: &Facts,
    report: &str,
    markers: &[unfinished::Marker],
    waits: &Waits,
    now_ms: i64,
) -> Result<Option<String>, String> {
    let digest = format!("{:016x}", crate::sources::fnv(report));
    let key = format!("{UNFINISHED_KEY}{}-{}-{digest}", task.id, task.revisions);
    if store
        .report_unfinished_recorded(task.id, &digest)
        .map_err(|e| e.to_string())?
    {
        let Some(retry) = note_retry(&key, facts, waits, now_ms) else {
            return Ok(None);
        };
        send_note(store, task, &retry, unfinished_note_text(task.id, markers))?;
        let prefix = format!("{key}-retry-");
        let att: Vec<&Sent> = facts
            .dispatched
            .iter()
            .filter(|s| s.key == key || s.key.starts_with(&prefix))
            .collect();
        let mut line = format!(
            "deliver: task #{}'s report is still unfinished; its note goes again ({retry})",
            task.id
        );
        if let Some(diag) = not_ready_streak_diagnostic(&task.session_id, &att) {
            line.push_str("; ");
            line.push_str(&diag);
        }
        return Ok(Some(line));
    }
    let command = send_note(store, task, &key, unfinished_note_text(task.id, markers))?;
    let records = markers.iter().map(unfinished::Marker::record).collect();
    store
        .task_report_unfinished(
            task.id,
            &digest,
            &serde_json::Value::Array(records),
            &key,
            command,
        )
        .map_err(|e| e.to_string())?;
    let named: Vec<String> = markers.iter().map(unfinished::Marker::describe).collect();
    Ok(Some(format!(
        "deliver: task #{} report not taken, unfinished ({}); its worker told ({key})",
        task.id,
        one_line(&named.join("; "), 300)
    )))
}

// --- Report Inspection & Collection ---

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReportStatus {
    Absent,
    Unreadable,
    OlderThanDelivery,
    Empty,
    Draft,
    Collectible,
}

impl ReportStatus {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Absent => "report absent",
            Self::Unreadable => "report unreadable or not a regular file",
            Self::OlderThanDelivery => "report older than delivery mark",
            Self::Empty => "report empty",
            Self::Draft => "draft markers present",
            Self::Collectible => "collectible",
        }
    }
}

pub(super) enum InspectedReport {
    Absent,
    Unreadable,
    OlderThanDelivery,
    Empty,
    Draft {
        text: String,
        markers: Vec<unfinished::Marker>,
    },
    Collectible(String),
}

impl InspectedReport {
    fn status(&self) -> ReportStatus {
        match self {
            Self::Absent => ReportStatus::Absent,
            Self::Unreadable => ReportStatus::Unreadable,
            Self::OlderThanDelivery => ReportStatus::OlderThanDelivery,
            Self::Empty => ReportStatus::Empty,
            Self::Draft { .. } => ReportStatus::Draft,
            Self::Collectible(_) => ReportStatus::Collectible,
        }
    }

    #[cfg(test)]
    pub(super) fn into_text(self) -> Option<String> {
        match self {
            Self::Empty => Some(String::new()),
            Self::Draft { text, .. } | Self::Collectible(text) => Some(text),
            Self::Absent | Self::Unreadable | Self::OlderThanDelivery => None,
        }
    }
}

pub(super) fn inspect_report(workspace: &Path, key: &str) -> InspectedReport {
    let (bytes, metadata, _) = match read_regular(workspace, &TreePath::from(REPORT), REPORT_LIMIT)
    {
        Ok(Some(report)) => report,
        Ok(None) => return InspectedReport::Absent,
        Err(_) => return InspectedReport::Unreadable,
    };
    let Ok(written) = metadata.modified() else {
        return InspectedReport::Unreadable;
    };
    let sent = match open_regular(workspace, &delivery_mark(key)) {
        Ok(None) => None,
        Ok(Some(mark)) => match mark.metadata.modified() {
            Ok(m) => Some(m),
            Err(_) => return InspectedReport::Unreadable,
        },
        Err(_) => return InspectedReport::Unreadable,
    };
    if sent.is_some_and(|s| written < s) {
        return InspectedReport::OlderThanDelivery;
    }
    let Ok(text) = String::from_utf8(bytes) else {
        return InspectedReport::Unreadable;
    };
    if text.trim().is_empty() {
        return InspectedReport::Empty;
    }
    let markers = unfinished::markers(&text);
    if markers.is_empty() {
        InspectedReport::Collectible(text)
    } else {
        InspectedReport::Draft { text, markers }
    }
}

pub(crate) fn report_status(workspace: &Path, key: &str) -> ReportStatus {
    inspect_report(workspace, key).status()
}

pub(super) fn report_due<'a>(task: &TaskRow, rows: &'a [Facts]) -> Option<&'a Facts> {
    rows.iter()
        .find(|f| f.session_id == task.session_id)
        .filter(|f| f.report_due())
}

pub(crate) fn collect_reports(
    store: &PostgresStore,
    work: &Work,
    rows: &[Facts],
    mounts: &Mounts,
    now_ms: i64,
) -> Vec<String> {
    let mut lines = Vec::new();
    for task in work
        .tasks
        .iter()
        .filter(|t| t.state == TaskState::Delivered && !t.is_a_nodes_work())
    {
        let (Some(facts), Some(workspace)) = (report_due(task, rows), mounts.dir(&task.agent_id))
        else {
            continue;
        };
        let key = task.delivery_key();
        let inspected = inspect_report(&workspace, &key);
        if task.contract.is_some() {
            let prose = match &inspected {
                InspectedReport::Collectible(t) | InspectedReport::Draft { text: t, .. } => {
                    Some(t.as_str())
                }
                _ => None,
            };
            lines.extend(collect_handoff(
                store,
                task,
                facts,
                mounts,
                prose,
                &work.waits,
                now_ms,
            ));
            continue;
        }
        match inspected {
            InspectedReport::Absent
            | InspectedReport::Unreadable
            | InspectedReport::OlderThanDelivery
            | InspectedReport::Empty => {}
            InspectedReport::Draft { text, markers } => {
                match refuse_unfinished(store, task, facts, &text, &markers, &work.waits, now_ms) {
                    Ok(line) => lines.extend(line),
                    Err(e) => {
                        lines.push(format!("deliver: task #{} unfinished report: {e}", task.id));
                    }
                }
            }
            InspectedReport::Collectible(report) => {
                match store.task_reported_with(task.id, report.trim(), facts.checkpoint.as_deref())
                {
                    Ok(true) => {
                        taken(store, mounts.root(), task, &key, &mut lines);
                        put_aside(&workspace, task.id);
                        lines.push(format!("deliver: task #{} reported", task.id));
                    }
                    Ok(false) => {}
                    Err(e) => lines.push(format!("deliver: task #{} report: {e}", task.id)),
                }
            }
        }
    }
    lines
}

// --- Contracted Handoff Collection ---

enum NotTaken {
    Seal(SealRefusal),
    Broken(Vec<Violation>),
    Rejected(String),
    Prose,
}

impl NotTaken {
    fn describe(&self) -> String {
        match self {
            Self::Seal(r) => r.describe(),
            Self::Rejected(why) => format!("the store refused it ({why})"),
            Self::Prose => format!(
                "the task has a contract, so its report is `{HANDOFF}` (JSON, as your prompt \
                 says), never `{REPORT}`; `{REPORT}` is left where it is"
            ),
            Self::Broken(vs) => vs
                .iter()
                .map(Violation::describe)
                .collect::<Vec<_>>()
                .join("; "),
        }
    }
}

enum Decided {
    Taken { digest: Sha256, lines: Vec<String> },
    NotDelivered,
    Refused(NotTaken),
}

fn draft_bytes(workspace: &Path, key: &str) -> Result<Option<Vec<u8>>, String> {
    let limit = u64::try_from(RECORD_CAP + 1).unwrap_or(u64::MAX);
    let Some((bytes, metadata, _)) = read_regular(workspace, &TreePath::from(HANDOFF), limit)
        .map_err(|e| format!("{HANDOFF}: {e}"))?
    else {
        return Ok(None);
    };
    let written = metadata.modified().map_err(|e| format!("{HANDOFF}: {e}"))?;
    let sent = open_regular(workspace, &delivery_mark(key))
        .map_err(|e| format!("the delivery's mark: {e}"))?
        .map(|m| m.metadata.modified())
        .transpose()
        .map_err(|e| format!("the delivery's mark: {e}"))?;
    Ok((sent.is_none_or(|s| written >= s)).then_some(bytes))
}

fn collect_handoff(
    store: &PostgresStore,
    task: &TaskRow,
    facts: &Facts,
    mounts: &Mounts,
    prose: Option<&str>,
    waits: &Waits,
    now_ms: i64,
) -> Vec<String> {
    let (Some(held), Some(workspace)) = (&task.contract, mounts.dir(&task.agent_id)) else {
        return Vec::new();
    };
    let failed = |err: String| vec![format!("deliver: task #{} handoff: {err}", task.id)];
    let bytes = match draft_bytes(&workspace, &task.delivery_key()) {
        Ok(Some(b)) => b,
        Ok(None) => {
            return prose.map_or_else(Vec::new, |t| {
                refuse_handoff(
                    store,
                    task,
                    facts,
                    t.as_bytes(),
                    &NotTaken::Prose,
                    waits,
                    now_ms,
                )
            });
        }
        Err(e) => return failed(e),
    };
    match decide_handoff(store, task, held, facts, mounts.root(), &workspace, &bytes) {
        Ok(Decided::Taken { digest, mut lines }) => {
            lines.push(format!(
                "deliver: task #{} reported, handoff {digest}",
                task.id
            ));
            lines
        }
        Ok(Decided::NotDelivered) => Vec::new(),
        Ok(Decided::Refused(not_taken)) => {
            refuse_handoff(store, task, facts, &bytes, &not_taken, waits, now_ms)
        }
        Err(e) => failed(e),
    }
}

fn decide_handoff(
    store: &PostgresStore,
    task: &TaskRow,
    held: &HeldContract,
    facts: &Facts,
    root: &Path,
    workspace: &Path,
    bytes: &[u8],
) -> Result<Decided, String> {
    let draft = match parse_draft_for_seal(bytes) {
        Ok(d) => d,
        Err(r) => return Ok(Decided::Refused(NotTaken::Seal(r))),
    };
    let checkpoint = facts
        .checkpoint
        .as_deref()
        .ok_or("the worker has no checkpoint to seal against")?;
    let cas_dir = crate::config::D6RuntimeConfig::from_env()?.effective_cas_dir(root);
    let cas = spawn_host::CasMerkleStore::open(&cas_dir)
        .map_err(|e| format!("open the D6 store at {}: {e}", cas_dir.display()))?;
    let turn = D6Tree::of_commit(&cas, store, checkpoint)?;
    let base_tree = match store
        .task_merge(task.id, checkpoint)
        .map_err(|e| e.to_string())?
    {
        TaskMerge::UnknownCheckpoint => {
            return Err(format!(
                "the checkpoint {checkpoint} is none of task #{}'s session: nothing is sealed against it",
                task.id
            ));
        }
        TaskMerge::Unmerged => D6Tree::of_commit(&cas, store, held.contract.base.commit.as_str())?,
        TaskMerge::Merged(merge) => D6Tree::merged_main(&cas, store, &merge)?,
    };
    let sealing = Sealing {
        task: task.id,
        contract: held.digest,
        commit: CommitId::new(checkpoint).map_err(|e| e.to_string())?,
        touched: base_tree.touched(&turn)?,
    };
    let (packet, digest) = match seal(draft, sealing, &turn) {
        Ok(s) => s,
        Err(SealRefusal::Store(e)) => return Err(e),
        Err(r) => return Ok(Decided::Refused(NotTaken::Seal(r))),
    };
    let added_paths = added(&packet.touched, &turn, &base_tree)?;
    let mut violations = check(&held.contract, &packet.touched, &added_paths, &turn)?;
    violations.extend(check_intent(&held.contract, &packet));
    if !violations.is_empty() {
        return Ok(Decided::Refused(NotTaken::Broken(violations)));
    }
    match store.task_reported_handoff(&packet) {
        Ok(true) => {}
        Ok(false) => return Ok(Decided::NotDelivered),
        Err(StoreError::Rejected(why)) => return Ok(Decided::Refused(NotTaken::Rejected(why))),
        Err(e) => return Err(e.to_string()),
    }
    let mut lines = Vec::new();
    taken(store, root, task, &task.delivery_key(), &mut lines);
    let kept_path =
        TreePath::from(format!(".spawn/reports/task-{}.handoff.json", task.id).as_str());
    let _ = rename_within(workspace, &TreePath::from(HANDOFF), &kept_path);
    if let Err(e) = ContextCas::open(&cas_dir).and_then(|ctx| {
        let stored = ctx.put(&packet)?;
        ctx.pin_task(task.id, &[stored])
    }) {
        lines.push(format!(
            "deliver: task #{} handoff {digest} is not in the context store: {e}",
            task.id
        ));
    }
    Ok(Decided::Taken { digest, lines })
}

fn refuse_handoff(
    store: &PostgresStore,
    task: &TaskRow,
    facts: &Facts,
    bytes: &[u8],
    not_taken: &NotTaken,
    waits: &Waits,
    now_ms: i64,
) -> Vec<String> {
    let digest = Sha256::of(bytes).to_string();
    let short = digest.strip_prefix("sha256:").unwrap_or(&digest);
    let key = format!(
        "{REFUSED_KEY}{}-{}-{}",
        task.id,
        task.revisions,
        &short[..16]
    );
    let retry_prefix = format!("{key}-retry-");
    let sent = facts
        .dispatched
        .iter()
        .any(|s| s.key == key || s.key.starts_with(&retry_prefix));
    let key = if sent {
        let Some(retry) = note_retry(&key, facts, waits, now_ms) else {
            return Vec::new();
        };
        retry
    } else {
        key
    };
    let note = format!(
        "[Your handoff on task #{} was not taken — this is not a new task]\n\
Spawn did not take `{HANDOFF}`: {}. Fix it, then rewrite `{HANDOFF}` once, when everything is \
done: the task stays with you.",
        task.id,
        one_line(&not_taken.describe(), 1500)
    );
    match send_note(store, task, &key, note) {
        Ok(_) => vec![format!(
            "deliver: task #{} handoff not taken ({}); its worker told ({key})",
            task.id,
            one_line(&not_taken.describe(), 300)
        )],
        Err(e) => vec![format!("deliver: task #{} handoff note: {e}", task.id)],
    }
}

// --- Workspace Context Files & Pin Sweeping ---

pub(crate) fn context_store(root: &Path) -> Result<ContextCas, String> {
    let dir = crate::config::D6RuntimeConfig::from_env()?.effective_cas_dir(root);
    ContextCas::open(&dir).map_err(|e| format!("the context store: {e}"))
}

pub(crate) fn materialize_contexts(
    store: Option<&PostgresStore>,
    work: &Work,
    mounts: &Mounts,
) -> Vec<String> {
    let cas = context_store(mounts.root());
    let mut lines = write_held(store, work, mounts, cas.as_ref().map_err(String::as_str));
    match &cas {
        Ok(cas) => lines.extend(sweep_pins(cas, &work.tasks, SystemTime::now())),
        Err(e) if work.tasks.iter().any(|t| t.contract.is_some()) => {
            lines.push(format!("deliver: {e}"));
        }
        Err(_) => {}
    }
    lines
}

pub(crate) fn write_held(
    store: Option<&PostgresStore>,
    work: &Work,
    mounts: &Mounts,
    cas: Result<&ContextCas, &str>,
) -> Vec<String> {
    let mut held: BTreeMap<&str, Vec<&TaskRow>> = BTreeMap::new();
    for task in work.tasks.iter().filter(|t| {
        t.contract.is_some() && matches!(t.state, TaskState::Delivered | TaskState::Revise)
    }) {
        held.entry(task.agent_id.as_str()).or_default().push(task);
    }
    let mut lines = Vec::new();
    for (agent, tasks) in held {
        let Some(workspace) = mounts.dir(agent) else {
            continue;
        };
        let [task] = tasks.as_slice() else {
            let ids: Vec<String> = tasks.iter().map(|t| format!("#{}", t.id)).collect();
            lines.push(format!(
                "deliver: {agent} holds contracted tasks {}: no context written",
                ids.join(", ")
            ));
            continue;
        };
        if let Err(e) = cas
            .map_err(str::to_string)
            .and_then(|cas| materialize(&workspace, task, cas, store))
        {
            lines.push(format!("deliver: task #{} context: {e}", task.id));
        }
    }
    lines
}

pub(crate) fn referenced(held: &HeldContract) -> Vec<Sha256> {
    let mut digests = vec![held.contract.context.bundle];
    for inv in &held.contract.invariants {
        if let Invariant::ProtectedPathsUntouched { list } = inv {
            digests.push(*list);
        }
    }
    digests
}

pub(crate) fn materialize(
    workspace: &Path,
    task: &TaskRow,
    cas: &ContextCas,
    store: Option<&PostgresStore>,
) -> Result<(), String> {
    let Some(held) = &task.contract else {
        return Ok(());
    };
    materialize_held(workspace, task.id, held, cas, store)
}

pub(crate) fn materialize_held(
    workspace: &Path,
    task: i64,
    held: &HeldContract,
    cas: &ContextCas,
    store: Option<&PostgresStore>,
) -> Result<(), String> {
    let pack = ContextPack::contracted(task, held, cas, store)?;
    let limit = u64::try_from(RECORD_CAP + 1).unwrap_or(u64::MAX);
    for (name, bytes) in pack.entries() {
        let rel = format!("{CONTEXT_DIR}/{name}");
        let path = TreePath::from(rel.as_str());
        if let Ok(Some((existing, _, _))) = read_regular(workspace, &path, limit)
            && existing == bytes
        {
            continue;
        }
        replace_with(workspace, &path, &bytes).map_err(|e| format!("write {rel}: {e}"))?;
    }
    Ok(())
}

pub(crate) fn verify_records_present(
    task: i64,
    held: &HeldContract,
    cas: &ContextCas,
    store: Option<&PostgresStore>,
) -> Result<(), String> {
    ContextPack::contracted(task, held, cas, store).map(drop)
}

pub(crate) fn sweep_pins(cas: &ContextCas, tasks: &[TaskRow], now: SystemTime) -> Vec<String> {
    let pinned = match cas.pinned_tasks() {
        Ok(p) => p,
        Err(e) => return vec![format!("deliver: context pins: {e}")],
    };
    let is_open = |t: &TaskRow| match t.state {
        TaskState::Assigned
        | TaskState::Delivered
        | TaskState::Reported
        | TaskState::Revise
        | TaskState::Landing => true,
        TaskState::Accepted => t.gated,
        TaskState::Cancelled | TaskState::Landed => false,
    };
    let mut lines = Vec::new();
    for (task, written) in pinned {
        if !now.duration_since(written).is_ok_and(|a| a >= PIN_GRACE)
            || tasks.iter().any(|r| r.id == task && is_open(r))
        {
            continue;
        }
        lines.push(match cas.unpin_task(task) {
            Ok(()) => format!("deliver: task #{task} is closed: its context records are unpinned"),
            Err(e) => format!("deliver: {e}"),
        });
    }
    lines
}
