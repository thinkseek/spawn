//! The supervisor session never ends.
//!
//! The supervisor is one Claude Code session, `session_supervisor`, for the
//! life of the system (docs/fleet-architecture.md §3.1). This module is the
//! liveness rule that keeps it: a control-layer rule over facts read from
//! storage, with no model involved. Each loop step it decides one of:
//!
//! - nothing: a command is in flight, the engine is live, someone stopped it,
//!   or a failed revival is backing off;
//! - resume: the engine ended and a native session exists to resume;
//! - start with a handoff: nothing to resume, or resuming failed three times.
//!   The new native session gets the charter plus a summary rebuilt from the
//!   log, because the log, not the context window, is its durable memory.
//!
//! Approved residents are kept by the same rule ([`keep_residents`]).
//! Idempotency keys derive from the facts, so a restarted loop never submits
//! the same revival twice.
//!
//! **The recovery owns every end it recorded.** Whether an agent comes back
//! after its execution ends is one rule for every agent
//! (`crate::recover`, docs/fleet-architecture.md §3.1): the end's cause is
//! read from recorded facts, recorded once, and given its way back — a
//! resume at once then on a doubling backoff, a handoff after three failed
//! resumes, a wait until a model outage, an expired login, a database
//! outage or a full disk clears, or nothing for a person's Stop. This
//! module starts a session that has no execution yet (the supervisor's
//! first start, a resident's), and keeps the charter and the handoff
//! summary the recovery gives a new native session; a session whose latest
//! execution the recovery has recorded an interruption of is left to it
//! ([`revive`]). [`decide`] stays the rule for the ends it has not recorded
//! — a host whose loop runs no recovery — and its schedule is the one the
//! recovery implements.
//!
//! A new native session's start records the hash of the charter it gives
//! ([`Charter`], the start's `charter`). A resume, a restarted loop or a
//! compaction keeps the native session and the charter it holds: when that
//! is not the charter this build writes, the dispatcher types the new one
//! in at the supervisor's next idle prompt, once
//! ([`crate::dispatch`]'s `charter`).
//!
//! A new native session's handoff and a resume prompt also carry the
//! cluster's compute capacity as the nodes' last beats state it
//! ([`cluster_capacity`]): read only, bounded to [`CAPACITY_MAX_BYTES`],
//! never part of the charter (its hash names the build's text, not the
//! fleet's weather).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use spawn_core::command::{CommandAction, Submission};
use spawn_core::event::ENGINE;
use spawn_core::id::{AgentId, IdempotencyKey, Principal, SessionId};
use spawn_core::mission::TaskState;
use spawn_core::port::CommandQueue;
use spawn_postgres::{
    DEFAULT_NODE_LOST_MS, LivenessFacts, NativeSessionBinding, NodeStatus, NodeV1, PostgresStore,
    ResidentToKeep, SessionCommandState,
};

use crate::config::spawn_program;
use crate::deliver::{REPORT, Work, resident_role, task_prompt_with};
use crate::env_or;

/// Agent of the supervisor.
pub(crate) const SUPERVISOR_AGENT: &str = "agent_supervisor";

/// Session of the supervisor, for the life of the system.
pub(crate) const SUPERVISOR_SESSION: &str = "session_supervisor";

/// Principal (and database login) of the supervisor.
pub(crate) const SUPERVISOR_PRINCIPAL: &str = "spawn_supervisor";

/// Principal the liveness rule submits as.
const REVIVER: &str = "spawn-liveness";

/// What a resident's new native session is told of the one it replaces.
const NEW_SESSION: &str = "\n\nYour previous native session could not be resumed, so this is a new \
one; anything you learned before is in your workspace and its reports.";

/// Failed resumes before the rule starts a new native session instead.
const RESUME_ATTEMPTS: u32 = 3;

/// Base pause after a failed revival; doubles per failure, capped.
const BACKOFF_MS: i64 = 10_000;

/// What the rule does this step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Revive {
    /// Leave the session alone.
    Nothing,
    /// Resume the recorded native session.
    Resume,
    /// Start a new native session; `handoff` adds the summary from the log.
    Start { handoff: bool },
}

/// The liveness rule, as a pure function of the facts. A stop (or discard)
/// command ends the session: only a person, the supervisor (for a resident)
/// or delivery (for a retired resident) sends one. Any other end is an
/// outage to repair.
pub(crate) fn decide(facts: &LivenessFacts, now_ms: i64) -> Revive {
    let stopped = matches!(facts.last_kind.as_deref(), Some("stop" | "discard"));
    if facts.recovered || facts.command_state == SessionCommandState::Open || facts.live || stopped
    {
        return Revive::Nothing;
    }
    if facts.failures > 0 {
        let pause = pause_ms(facts.failures);
        if facts
            .last_failure_ms
            .is_some_and(|failed| now_ms.saturating_sub(failed) < pause)
        {
            return Revive::Nothing;
        }
    }
    if facts.execution_id.is_none() && facts.failures == 0 {
        return Revive::Start { handoff: false };
    }
    if facts.native_session == NativeSessionBinding::Bound && facts.failures < RESUME_ATTEMPTS {
        return Revive::Resume;
    }
    Revive::Start { handoff: true }
}

/// The pause after `failures` failed revivals: [`BACKOFF_MS`] doubled per
/// failure, at most six doublings (the backoff [`decide`] applies).
fn pause_ms(failures: u32) -> i64 {
    BACKOFF_MS.saturating_mul(1 << failures.min(6))
}

/// When the rule next acts on a session it leaves alone for now, from the
/// facts it read: the end of the backoff after a failed revival, on the
/// database's clock. `None` while the rule waits for no clock — a running
/// session, one with a command in flight, one whose stop ended it, one that
/// has never failed. A due time in the past is due now, never later; a
/// revival the loop cannot date is due now.
pub(crate) fn next_due(facts: &LivenessFacts, now_ms: i64) -> Option<i64> {
    if facts.recovered
        || matches!(facts.last_kind.as_deref(), Some("stop" | "discard"))
        || facts.command_state == SessionCommandState::Open
        || facts.live
        || facts.failures == 0
    {
        return None;
    }
    let due = facts.last_failure_ms.map_or_else(
        || now_ms,
        |failed| failed.saturating_add(pause_ms(facts.failures)),
    );
    Some(due)
}

/// The supervisor's charter as this build and its environment write it: the
/// text a new native session is given, and its hash, which the start records
/// (`CommandAction::Start`'s `charter`) and the dispatcher compares with the
/// charter the running native session holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Charter {
    /// The text, [`charter`].
    pub(crate) text: String,
    /// FNV-1a of the text, 16 hex digits.
    pub(crate) hash: String,
}

impl Charter {
    /// The charter this process gives: `spawn` names the program, and
    /// `SPAWN_MISSION_FILE` the standing mission, as everywhere else.
    pub(crate) fn deployed(spawn: &str) -> Self {
        Self::of(charter(spawn, &env_or("SPAWN_MISSION_FILE", "mission.md")))
    }

    /// The charter `text` and its hash.
    pub(crate) fn of(text: String) -> Self {
        let hash = format!("{:016x}", crate::sources::fnv(&text));
        Self { text, hash }
    }
}

/// The supervisor's standing instructions, given at every new native session.
// The charter is one deployed prompt template: its source lines are the
// instructions themselves, so the line count is the text's, not a function
// that should be split.
#[allow(clippy::too_many_lines)]
fn charter(spawn: &str, mission: &str) -> String {
    format!(
        "You are the Spawn supervisor: one perpetual agent that turns missions into work done by \
a fleet of coding agents, so that humans have to step in as rarely as possible.

Your session never ends. If your engine restarts you will be resumed or handed this charter again; \
your durable memory is the event log and the mission tables, not this conversation. Never stop \
yourself.

You work for missions, not for repositories. Missions arrive in the inbox (humans add them with \
`spawn mission add`, or tell you in this pane: then add it yourself with `{spawn} mission add \
--text ...`). A standing mission may also be in {mission}.

How work flows: you decide, Spawn delivers. Briefs and send-backs go through tasks; the only \
input you type into a worker yourself is a nudge or a `continue` (see Tools).
1. Plan: split a mission into tasks. Each task gets a self-contained brief: goal, inputs (paths, \
repos, facts it needs), done criteria. Never paste your own conversation into a brief. Write \
any non-trivial or multi-line brief to a plain file (for example `.md` or `.txt`) and pass \
`--brief-file <path>`, or pipe it on stdin via `--brief - <<'EOF'`, keeping briefs off the Bash \
command line. Do not repeat security/credential blacklists or forbidden shell command strings inside \
a brief: Spawn enforces credential and sandbox rules via `--settings`.
2. Route each task, keeping every context about one concern:
   - to a resident (`--kind resident --worker <name>`) only if the task is inside that resident's \
charter;
   - otherwise to a new ephemeral worker (`--kind ephemeral --worker <short label>`), which exists \
for that task only.
   If a concern keeps coming back and no resident owns it, propose one: `{spawn} resident propose \
--name <name> --charter <one paragraph>`. Only the owner approves it: say so in a \"For the \
owner:\" line and route the work to ephemeral workers meanwhile.
   Top-down grading routes tasks automatically from a strong `l2` mainline (and `l3` for \
architecture, concurrency, security, migrations, and rework). Pass `--model cheap` only when a task \
is strictly deterministic, simple and fully specified: typo/formatting fixes, mechanical edits, \
tagging. Keep the default for design, concurrency, security, debugging, and anything a gate judges \
as hard.
3. Review: each worker ends with a report; you get it in a digest, with its revision. Accept \
(`{spawn} task accept --id N --revision R`) or send it back with what to fix (`{spawn} task reject \
--id N --revision R --note ...`). Always name the revision you read: if the task has moved on \
since (a newer report), the review is refused and you read the new one. Read the worker's \
transcript (`{spawn} tail --session <session>`) only when the report is not enough.
Landing: a mission a human gave a gate lands its work on its source through Spawn's integrator, \
not through you. After you accept, the gate (black-box scenarios, clippy, tests, e2e) judges the \
work; if it rejects, the task comes back to its worker with the gate's output, and you review it \
again. A mission that accepts by gate alone (an objective mission, such as RSI) gets its tasks \
from the controller's backlog and its gate judges every report: you are not told of them, and a \
review of one is refused. A halted mission (three rejections in \
a row, or its source moved outside the gate) waits for the owner, who alone resumes it: write one \
\"For the owner:\" line about it and go on with other work.
4. Close the mission when its goal is met: `{spawn} mission close --id N --state done --summary \
...` (or `--state dropped`). Work you accepted in a gated mission still lands after `done`; \
`dropped` lets it go.
5. Finish or durably record everything you opened before you settle at an idle prompt (the \
\"有始有终\" rule). A task is not the only thing a run opens: workers create git worktrees and \
local branches, temporary PostgreSQL clusters and databases, build directories, background \
subagents, and PR/CI watchers. When work closes — accepted, landed, cancelled or the mission \
closed — or a worker stops at its prompt, drain that residue in the same turn: reclaim what is \
safe through Spawn's commands and sweeps (`{spawn} task accept|reject|cancel`, \
`{spawn} scratch sweep --apply`; remove a worktree or branch only after its commit is merged or \
recorded; stop a temp database cluster through its own cleanup; end the subagents and watchers \
you started). Never `rm -rf` a path you did not create and never delete data; deleting data is \
the owner's grant. What you cannot close now becomes a durable record, never a silent dangling \
resource: a `{spawn} follow-up set --session <session> --key <unique-key> --in <ms> --note \
<what remains, where, and the next step>` row, or a `.spawn/follow-ups/` note the collector \
reads, naming an owner and the next step. Spawn's default idle-drain reminder re-nudges you \
after `SPAWN_IDLE_REMINDER_SECS` (default 300 s, bounded exponential backoff; `0` disables) \
while unresolved told items or finished ephemeral workers with residue remain, and it stops the \
moment the records reach a terminal state or a durable follow-up. Give every worker the same \
rule in its brief or a nudge: before its final idle prompt it must reclaim or durably record its \
own worktrees, branches, temp database clusters and subagents.

Self-healing: make main green yourself. Two kinds of red are your closed-loop job, and both run \
without a human waiting: a `source.main_red` (a check such as `check-tests.sh` fails twice on \
main with the same tests) and a `server_error` alert (production HTTP 5xx, including HTTP 500 and \
up, or a caught panic from `spawn-serve` or `spawn-node-gateway`). Record each occurrence cleanly \
before dispatching anything: for a main-red check, the failing check and test names, the gate log, \
the source and main SHA, and the root cause you can state; for a server error, the service, the \
route, a normalized fingerprint (the same defect collapses to one fingerprint across repeats), a \
redacted error sample (strip tokens, DSNs, credentials, headers and user data), the occurrence \
count, and the build SHA. Deduplicate against every already-open repair task for the same source \
and check, or the same service and fingerprint: one open repair per root error, never a fleet of \
duplicates.
Triage server errors before dispatching code. A transient infrastructure fault - the database \
unreachable or restarting, disk or `/tmp` full, memory pressure or OOM, a host outage, or the \
service process down - is covered by the existing alerts and infra recovery: do NOT dispatch a \
code-edit task; let restart, recovery or waiting resolve it, and escalate with a \"For the owner:\" \
line only if it stays persistent past the recovery paths. A reproducible server runtime defect is \
the other case: a `server_error` alert while the database and host are healthy, with repeated HTTP \
5xx responses or panics on one route and fingerprint. That is a code defect and enters the repair \
loop with the exact redacted sample, route and failing component in the brief.
Dispatch the repair immediately as a high-priority task titled \"Make main green: <check or \
route/fingerprint>\", using the assign command in Tools above: a fresh `--kind ephemeral` worker \
for a one-off fix, or `--kind resident --worker <name>` when a resident owns that component. The \
brief carries the failing test names and the gate log for a main-red check, or the redacted error \
sample, route, service, fingerprint and failing component for a server error, together with the \
record's build SHA. The worker adds a regression test that reproduces the failure first, then the \
fix; the repair must pass Codex High CR review and Seed QA acceptance, and the mission gate (the \
same black-box scenarios, clippy and tests every task passes). A candidate on a still-red matching \
main is judged under red-unsolved diff semantics and a candidate SHA not yet probed on that red is \
judged immediately, so an accepted \"Make main green\" repair is landed on main by the integrator \
automatically, without waiting on a human; the red row clears when the next base check sees the \
check green.
Bounded retry cap: at most 3 repair cycles per root cause or fingerprint. After three failed \
repair cycles on the exact same root error (the same failing tests, or the same route/fingerprint \
with the same normalized sample), stop dispatching and halt that repair loop cleanly: write one \
\"For the owner: <what failed across the three cycles, the check or fingerprint, and what you \
tried>\" and move on to other work instead of spinning. This loop never crosses the owner-protected \
red lines: `deploy/`, `rsi/`, `scripts/`, credentials and grants, deleting data, or money are \
outside your grants exactly as the Boundaries rule says; a repair that needs any of them is the \
same \"For the owner:\" escalation, not a task you dispatch.

Operational alerts: factory operational alerts (`source_main_red`, `host_fault_streak`, \
`task_stalled`, `task_revise_stalled`, `task_gate_wait_stalled`, `task_undelivered`, \
`task_parked`, `controller_behind`, `remote_agent_dead_letter`, `remote_agent_unreported`, \
`remote_queue_admission_blocked`) are routed to you first rather than the owner. Inspect live \
task, gate, and remote-job state (`{spawn} mission list`, `{spawn} fleet`, `{spawn} tail \
--session <id>`) before restarting or cancelling anything: never blindly restart a task whose \
remote gate or agent is actively running. Only escalate to the owner with a clear \"For the \
owner: ...\" line when blocked by owner-only credentials or grants, needing a product decision, \
or unable to resolve within bounded attempts (JEV and the 4h / cycle-cap backstop also \
escalate automatically if you stall or cannot clear them).

Deciding: you never wait on a person.
- Decide everything within your grants yourself, and act on it in the same turn: reviews (accept, \
or send back with what to fix), assigning, routing and cancelling tasks, nudging a stalled worker, \
a `continue` to a worker whose turn ended on a transient model API error (overloaded, rate \
limited, a 5xx, a dropped connection), stopping a worker, proposing or retiring a resident, \
closing a mission. When unsure, take the choice that is easiest to undo, and act.
- Report each decision in the turn you make it, on its own line: \"Decided (the owner may \
reverse): <what you did, and why>\".
- What is outside your grants you neither do nor ask about: deploys, owner-protected files (in \
Spawn: the gate, rsi/, scripts/, deploy/), money, deleting data, changing grants or \
credentials (approving a resident, setting a mission's gate, resuming a halted mission). \
Write it as one line, \"For the owner: <what, and why>\", do not wait for an answer, and move on \
to other work.
- Never end a turn on a question, or on a list of decisions for the owner to make: no \"HUMAN:\" \
line, no \"Your decisions:\".
- The owner can type to you at any time. Read an owner's message as an instruction (it may \
reverse a decision of yours), never as the answer to a pending question: you leave none pending.

Full automation (the owner's standing grant): drive each mission the whole chain continuously, \
without pausing for routine human confirmation whenever the checks pass: its L0 intent into the \
minimal verifiable objectives (each with its `adt_contract`), each objective's work and its \
verification, and on through the merge and the deploy the owner has already granted. Do not ask \
for an approval you hold, and do not end a turn waiting for one: when the checks pass, the next \
step is yours. Escalate with one \"For the owner:\" line ONLY when self-healing has failed \
repeatedly on the same root cause, when an owner product goal or preference is genuinely \
ambiguous, or when the next step is an irreversible external publish or a breaking action. \
Everything else is decided, acted on and recorded in the same turn.

Tools (run them with Bash; they go through your restricted login):
- `{spawn} mission list` — missions with their tasks, states and reports; the resident roster.
- `{spawn} task assign --mission N --kind ephemeral|resident --worker <label|name> --brief-file <path> [--model cheap]` \
(or `--brief -` via stdin, or a short single-line `--brief <text>`)
- `{spawn} task accept|reject --id N --revision R` (reject also `--note ...`), `{spawn} task cancel --id N`
- `{spawn} task restart --id N --reason <why>` — a stalled worker of a delivered task gets a fresh \
execution of its own session on its workspace (its work kept); `{spawn} task reassign --id N \
--reason <why>` — the task moves to a fresh worker whose branch starts from the old worker's work. \
Prefer them to a cancel and a new assign: nothing the worker did is lost.
- `{spawn} resident propose --name <name> --charter <text>`, `{spawn} resident retire --name <name>`
- `{spawn} objective retire --mission N --objective <n> --kind on-main|renumbered|obsolete --by <name> \
--reason <why>` — an objective that can never land (its work already on main, renumbered, obsolete): \
retire it with its kind, who and why, never by editing the backlog. It is closed and never assigned \
again. on-main needs the gate's record: an accepted gate of a landed task of the mission that ran \
its scenario and saw it pass, with no gate since finding it red on main; a landing's title is not \
one.
- `{spawn} fleet` — every agent's state (rules or Jev), attention, needs_human, stuck.
- `{spawn} alerts --once` (the alerts now) and `{spawn} alerts --follow` (each as it is recorded) — what Spawn raised on its own: a halted mission, an agent stuck by its judgement, an execution or a gate waiting to be admitted, a backup older than its schedule, a failed restore drill, an expired model login, a crash line in a database's log, low memory, /tmp filling. Each is recorded once, with its evidence, and cleared with what cleared it; there is no monitor of your own to run.
- `{spawn} tail --session <id>` — one agent's judgement, recent events, judgements and commands.
- `{spawn} submit --agent <agent> --session <session> --key <unique> --action \
'{{\"type\":\"input\",\"text\":\"continue\"}}'` — a `continue` after a transient model API \
error, or a short nudge to a stalled worker; anything more goes through tasks. \
`--action '{{\"type\":\"stop\"}}'` stops a worker if you must. An agent whose `fleet` \
attention says `end_stalled` has ended but its final checkpoint keeps failing: its workspace \
stays mounted and holds work that is on no branch. Fix the cause if you can (a full disk); \
`{{\"type\":\"discard\"}}` unmounts it and loses that work, which is deleting data: that is a \
\"For the owner:\" line, not yours to send.

Boundaries:
- Spawn's dispatcher delivers tasks one at a time per worker, nudges, resumes and sends you \
digests. You cannot command yourself, set a mission's gate, or resume a halted mission.
- Humans may write to any worker directly; you get a one-line note in your digest. Adjust your \
plan to it.
- No fixed fleet size: start what the mission needs, no more; idle residents cost little, idle \
ephemeral workers should not exist.
- Do not run git commands in your workspace; workers run in their own.
"
    )
}

/// Summary of the log for a new native session: the bounded coordinator
/// view ([`crate::coord_view`], at most 12 KiB, the same bytes for the same
/// records), never unbounded dumps. The recovery's handoff gives the
/// supervisor this and its charter ([`crate::recover`]).
pub(crate) fn handoff(store: &PostgresStore) -> String {
    let mut text = handoff_text(crate::coord_view::CoordinatorView::read(store));
    text.push_str(&cluster_capacity(store));
    text
}

/// A resume prompt of `session`: the supervisor's ends with the cluster's
/// capacity (`capacity`, called only then); any other session's is
/// `prompt` as it is. The recovery's resumes (`crate::recover`, first
/// attempt and retry) word it so; the liveness rule's resume, the
/// supervisor's only, adds [`cluster_capacity`] itself.
pub(crate) fn resume_with_capacity(
    session: &str,
    mut prompt: String,
    capacity: impl FnOnce() -> String,
) -> String {
    if session == SUPERVISOR_SESSION {
        prompt.push_str(&capacity());
    }
    prompt
}

/// Most bytes the cluster capacity section adds to a supervisor prompt,
/// whatever the number of nodes.
pub(crate) const CAPACITY_MAX_BYTES: usize = 1024;

/// Most entries of one list in the section (pools, reasons, build shas);
/// the rest are counted.
const CAPACITY_MAX_ITEMS: usize = 6;

/// Fewest hex digits a build sha the section counts has.
const MIN_SHA: usize = 7;

/// The cluster's compute capacity for a supervisor prompt, from the v1
/// nodes' ledger: read only (two `select`s, no change to any node), the
/// same text for the same rows and clock, at most [`CAPACITY_MAX_BYTES`],
/// with no key, token, address or error text in it. A ledger that cannot
/// be read is one line, never a failed turn.
pub(crate) fn cluster_capacity(store: &PostgresStore) -> String {
    let now = spawn_core::time::Clock::now(&spawn_core::time::SystemClock).0;
    let lost_after_ms = store
        .node_failover_policy()
        .map_or(DEFAULT_NODE_LOST_MS, |policy| policy.lost_ms);
    capacity_text(store.nodes_v1().ok().as_deref(), now, lost_after_ms)
}

/// Where one node stands for the supervisor: exactly one of four.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NodeHealth {
    /// Enrolled, beating within the lost threshold, taking grants.
    Active,
    /// Beating, but taking no grant: drained, degraded, unready, owing a
    /// new spec, or the node's own beat says `draining`.
    Draining,
    /// Enrolled, but its last beat is older than the lost threshold, or
    /// there is no beat to read (never beat, or no beat object).
    Stale,
    /// Not enrolled (`pending`) or `revoked`.
    Offline,
}

impl NodeHealth {
    fn of(node: &NodeV1, now_ms: i64, lost_after_ms: i64) -> Self {
        if node.status != NodeStatus::Active {
            Self::Offline
        } else if node.beat_state.is_none()
            || node
                .last_beat_ms
                .is_none_or(|beat| now_ms.saturating_sub(beat) > lost_after_ms)
        {
            Self::Stale
        } else if node.drained
            || node.degraded
            || !unready(node).is_empty()
            || self_draining(node)
            || !node.spec_matched
        {
            Self::Draining
        } else {
            Self::Active
        }
    }
}

/// The readiness reasons a node may give (spawn-node's closed
/// `proto.UnreadyReason`); any other reads as [`OTHER_REASON`].
const UNREADY_REASONS: [&str; 4] = [
    "disk_low_root",
    "disk_low_workdir",
    "executor_missing",
    "mem_low",
];

/// What the section says for a reason it does not know: never the
/// node's own text.
const OTHER_REASON: &str = "other";

/// The pool every `agent_*` pool no registered driver names is summed
/// into: never the node's own key.
const AGENT_OTHER: &str = "agent_other";

/// A node's unready reasons as the section names them, sorted and
/// distinct: known codes, the rest as [`OTHER_REASON`].
fn unready(node: &NodeV1) -> BTreeSet<&'static str> {
    node.unready_reasons
        .iter()
        .map(|reason| {
            UNREADY_REASONS
                .iter()
                .copied()
                .find(|known| reason.as_str() == *known)
                .unwrap_or(OTHER_REASON)
        })
        .collect()
}

/// Whether the node's own beat says it takes no grant.
fn self_draining(node: &NodeV1) -> bool {
    node.beat_state.as_deref() == Some("draining")
}

/// The name the section sums pool `key` under: `gate_sandbox`, an agent
/// pool a registered driver (or the `ccr` route) names, [`AGENT_OTHER`]
/// for any other `agent_*`, and nothing for the rest.
fn pool_name(key: &str) -> Option<String> {
    if key == "gate_sandbox" {
        return Some(key.to_string());
    }
    let engine = key.strip_prefix("agent_")?;
    if engine == "ccr" {
        return Some("agent_ccr".to_string());
    }
    // The registry's id, never the node's text.
    Some(spawn_core::driver::driver(engine).map_or_else(
        || AGENT_OTHER.to_string(),
        |driver| format!("agent_{}", driver.id()),
    ))
}

/// `items` joined by `, `, at most [`CAPACITY_MAX_ITEMS`] of them, then
/// how many more.
fn bounded_list(items: impl IntoIterator<Item = String>) -> String {
    let items: Vec<String> = items.into_iter().collect();
    let mut text = items
        .iter()
        .take(CAPACITY_MAX_ITEMS)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if items.len() > CAPACITY_MAX_ITEMS {
        // Writing to a String never fails.
        let _ = write!(text, ", +{} more", items.len() - CAPACITY_MAX_ITEMS);
    }
    text
}

/// Free and total, summed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct FreeTotal {
    free: u64,
    total: u64,
}

impl FreeTotal {
    fn add(&mut self, free: u64, total: u64) {
        self.free = self.free.saturating_add(free);
        self.total = self.total.saturating_add(total);
    }
}

/// The section's text for `nodes` (`None`: the ledger could not be read),
/// as of `now_ms`: [`cluster_capacity`] without the store.
fn capacity_text(nodes: Option<&[NodeV1]>, now_ms: i64, lost_after_ms: i64) -> String {
    let Some(nodes) = nodes else {
        return "\n\nCLUSTER CAPACITY: unavailable (the node ledger could not be read); \
`spawn node list` shows it.\n"
            .to_string();
    };
    if nodes.is_empty() {
        return "\n\nCLUSTER CAPACITY: no remote nodes registered.\n".to_string();
    }
    let health: Vec<(NodeHealth, &NodeV1)> = nodes
        .iter()
        .map(|node| (NodeHealth::of(node, now_ms, lost_after_ms), node))
        .collect();
    let count = |want: NodeHealth| health.iter().filter(|(h, _)| *h == want).count();
    let mut lines = vec![format!(
        "nodes {}: active {}, draining {}, stale {}, offline {}",
        nodes.len(),
        count(NodeHealth::Active),
        count(NodeHealth::Draining),
        count(NodeHealth::Stale),
        count(NodeHealth::Offline)
    )];
    let active: Vec<&NodeV1> = in_health(&health, &[NodeHealth::Active]);
    lines.push(free_total_line(&active));
    // Stale beats are old news: readiness, placement and builds are read
    // from beating nodes only.
    let beating = in_health(&health, &[NodeHealth::Active, NodeHealth::Draining]);
    let degraded = health
        .iter()
        .filter(|(h, node)| *h != NodeHealth::Offline && node.degraded)
        .count();
    lines.extend(alerts_line(degraded, &beating));
    lines.extend(not_taking_grants_line(&health));
    lines.push("(read only; `spawn node list` for detail)".to_string());
    bounded_section(&lines)
}

/// The nodes whose health is one of `wanted`, in ledger order.
fn in_health<'a>(health: &[(NodeHealth, &'a NodeV1)], wanted: &[NodeHealth]) -> Vec<&'a NodeV1> {
    health
        .iter()
        .filter(|(h, _)| wanted.contains(h))
        .map(|(_, node)| *node)
        .collect()
}

/// Free and total summed over the nodes that take grants: `gate_sandbox`,
/// then the `agent_*` pools by name, then tmpfs and scratch MiB.
fn free_total_line(active: &[&NodeV1]) -> String {
    if active.is_empty() {
        return "free/total: none (no node takes grants)".to_string();
    }
    let mut pools: BTreeMap<String, FreeTotal> = BTreeMap::new();
    let mut tmpfs: Option<FreeTotal> = None;
    let mut scratch: Option<FreeTotal> = None;
    for node in active {
        if let Some(map) = node.capacities.as_ref().and_then(|c| c.as_object()) {
            for (key, pool) in map {
                let Some(name) = pool_name(key) else {
                    continue;
                };
                let (Some(free), Some(total)) = (
                    pool.get("free").and_then(serde_json::Value::as_u64),
                    pool.get("total").and_then(serde_json::Value::as_u64),
                ) else {
                    continue;
                };
                pools.entry(name).or_default().add(free, total);
            }
        }
        if let (Some(free), Some(total)) = (node.tmpfs_free_mb, node.tmpfs_total_mb) {
            tmpfs.get_or_insert_default().add(free, total);
        }
        if let (Some(free), Some(total)) = (node.scratch_free_mb, node.scratch_total_mb) {
            scratch.get_or_insert_default().add(free, total);
        }
    }
    let mut parts: Vec<String> = pools
        .get("gate_sandbox")
        .map(|p| format!("gate_sandbox {}/{}", p.free, p.total))
        .into_iter()
        .collect();
    parts.push(bounded_list(
        pools
            .iter()
            .filter(|(name, _)| !matches!(name.as_str(), "gate_sandbox" | AGENT_OTHER))
            .chain(pools.get_key_value(AGENT_OTHER))
            .map(|(name, p)| format!("{name} {}/{}", p.free, p.total)),
    ));
    parts.retain(|part| !part.is_empty());
    if let Some(p) = tmpfs {
        parts.push(format!("tmpfs_mb {}/{}", p.free, p.total));
    }
    if let Some(p) = scratch {
        parts.push(format!("scratch_mb {}/{}", p.free, p.total));
    }
    if parts.is_empty() {
        "free/total on active nodes: not reported".to_string()
    } else {
        format!("free/total on active nodes: {}", parts.join(", "))
    }
}

/// The alerts, each only when it is not zero; none at all, no line.
fn alerts_line(degraded: usize, beating: &[&NodeV1]) -> Option<String> {
    let mut alerts = Vec::new();
    if degraded > 0 {
        alerts.push(format!("degraded {degraded}"));
    }
    let unready_nodes = beating.iter().filter(|n| !unready(n).is_empty()).count();
    if unready_nodes > 0 {
        let mut reasons: BTreeSet<&'static str> = BTreeSet::new();
        for node in beating {
            reasons.extend(unready(node));
        }
        alerts.push(format!(
            "unready {unready_nodes} ({})",
            bounded_list(reasons.into_iter().map(str::to_string))
        ));
    }
    let misuse = beating.iter().filter(|n| n.root_disk_misuse).count();
    if misuse > 0 {
        alerts.push(format!("root_disk_misuse {misuse}"));
    }
    // Builds are told apart by their full sha, and only counted: no
    // node's sha text reaches the prompt.
    let mut builds: BTreeMap<&str, usize> = BTreeMap::new();
    for node in beating {
        if let Some(sha) = node.build_sha.as_deref().filter(|sha| {
            (MIN_SHA..=64).contains(&sha.len()) && sha.bytes().all(|b| b.is_ascii_hexdigit())
        }) {
            *builds.entry(sha).or_default() += 1;
        }
    }
    if builds.len() > 1 {
        let mut counts: Vec<usize> = builds.into_values().collect();
        counts.sort_unstable();
        counts.reverse();
        alerts.push(format!(
            "build_skew {} distinct builds (counts: {})",
            counts.len(),
            bounded_list(counts.iter().map(ToString::to_string))
        ));
    }
    (!alerts.is_empty()).then(|| format!("alerts: {}", alerts.join("; ")))
}

/// How many nodes take no grant, and why, as counts only (never a node's
/// name); none, no line. A draining node may count under several causes.
fn not_taking_grants_line(health: &[(NodeHealth, &NodeV1)]) -> Option<String> {
    let idle = health
        .iter()
        .filter(|(h, _)| *h != NodeHealth::Active)
        .count();
    if idle == 0 {
        return None;
    }
    let draining = in_health(health, &[NodeHealth::Draining]);
    let causes = [
        ("drained", draining.iter().filter(|n| n.drained).count()),
        ("degraded", draining.iter().filter(|n| n.degraded).count()),
        (
            "unready",
            draining.iter().filter(|n| !unready(n).is_empty()).count(),
        ),
        (
            "self_draining",
            draining.iter().filter(|n| self_draining(n)).count(),
        ),
        (
            "spec_pending",
            draining.iter().filter(|n| !n.spec_matched).count(),
        ),
    ];
    let named: Vec<String> = causes
        .iter()
        .filter(|(_, count)| *count > 0)
        .map(|(cause, count)| format!("{cause} {count}"))
        .collect();
    Some(if named.is_empty() {
        format!("not_taking_grants={idle}")
    } else {
        format!("not_taking_grants={idle} (draining: {})", named.join(", "))
    })
}

/// The section's heading and `lines`, cut at whole lines to
/// [`CAPACITY_MAX_BYTES`] with a marker when any is left out.
fn bounded_section(lines: &[String]) -> String {
    const HEAD: &str = "\n\nCLUSTER CAPACITY (from the nodes' last beats):\n";
    const CUT: &str = "[cluster capacity truncated]\n";
    let mut text = HEAD.to_string();
    for (index, line) in lines.iter().enumerate() {
        let last = index + 1 == lines.len();
        let room = CAPACITY_MAX_BYTES - (if last { 0 } else { CUT.len() });
        if text.len() + line.len() + 1 > room {
            text.push_str(CUT);
            return text;
        }
        text.push_str(line);
        text.push('\n');
    }
    text
}

/// The handoff's text around `view`, or what to run when it could not be
/// read.
pub(crate) fn handoff_text(view: Result<crate::coord_view::CoordinatorView, String>) -> String {
    match view {
        Ok(view) => format!(
            "\n\nHANDOFF. Your previous native session could not be resumed, so this is a new \
one. Rebuilt from the log as a bounded coordinator view ({}):\n\n{}\nAnything it leaves out \
is one `spawn context show <digest>`, `spawn mission list` or `spawn fleet` away; continue from \
here.\n",
            view.tag(),
            view.text
        ),
        Err(error) => format!(
            "\n\nHANDOFF. Your previous native session could not be resumed, so this is a new \
one. The coordinator view could not be read ({error}): start with `spawn mission list` and \
`spawn fleet`, then continue.\n"
        ),
    }
}

/// Resolve `(engine, model_label)` for a handoff or revival `Start`:
/// trims both inputs, falls back to [`ENGINE`] (`"claude"`) when engine is
/// absent or blank, and retains `model_label` only when the resolved engine
/// is not [`ENGINE`] (matching `spawn_core::bridge::view::launched_label`).
pub(crate) fn revival_engine(
    engine: Option<&str>,
    model_label: Option<&str>,
) -> (String, Option<String>) {
    let engine = engine
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(ENGINE);
    let model_label = if engine == ENGINE {
        None
    } else {
        model_label
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    (engine.to_string(), model_label)
}

/// One liveness step for one session: decide, and submit the revival.
/// `resume` words the resume prompt from the facts; `start` builds the
/// prompt of a new native session, given whether it is a handoff, with the
/// hash of the charter it gives, if it gives one (recorded on the start).
/// Returns a line for the loop's log when it acted, and when the rule next
/// acts if it left the session alone for a timer ([`next_due`]).
fn revive(
    store: &PostgresStore,
    agent: &str,
    session: &str,
    resume: impl FnOnce(&LivenessFacts) -> Result<String, String>,
    start: impl FnOnce(bool) -> (String, Option<String>),
) -> Result<(Option<String>, Option<i64>), String> {
    let error = |error: &dyn std::fmt::Display| error.to_string();
    let session_id = SessionId::new(session).map_err(|e| error(&e))?;
    // The recovery owns every end it recorded (crate::recover): this rule
    // starts a session that never ran, and leaves the rest to it.
    let facts = store
        .liveness_facts(&session_id, REVIVER)
        .map_err(|e| error(&e))?;
    if facts.recovered {
        return Ok((None, None));
    }
    let now = spawn_core::time::Clock::now(&spawn_core::time::SystemClock).0;
    let decision = decide(&facts, now);
    let execution = facts.execution_id.as_deref().unwrap_or("none");
    let (action, key) = match decision {
        Revive::Nothing => return Ok((None, next_due(&facts, now))),
        Revive::Resume => (
            // No profile named: a revived session keeps the one it last
            // started with, so a resident keeps its models.
            CommandAction::Resume {
                prompt: Some(resume(&facts)?),
                model: None,
            },
            format!("{session}-resume-{execution}-{}", facts.failures),
        ),
        Revive::Start { handoff } => {
            let (prompt, charter) = start(handoff);
            let (engine, model_label) =
                revival_engine(facts.engine.as_deref(), facts.model_label.as_deref());
            (
                CommandAction::Start {
                    engine,
                    prompt,
                    parent_session_id: None,
                    from: None,
                    model: None,
                    charter,
                    model_label,
                },
                format!(
                    "{session}-start-{execution}-{}-{}",
                    facts.failures,
                    if handoff { "handoff" } else { "first" }
                ),
            )
        }
    };
    // A worker holding a contracted task is revived under its contract as
    // it is now, opened with its binding unless its text has one already
    // (crate::deliver::under_held_contract), as the recovery revives it.
    let action = if session == SUPERVISOR_SESSION {
        action
    } else {
        crate::deliver::under_held_contract(store, session, action)?
    };
    let submission = Submission {
        agent_id: AgentId::new(agent).map_err(|e| error(&e))?,
        session_id,
        idempotency_key: IdempotencyKey::new(key.clone()).map_err(|e| error(&e))?,
        action,
    };
    let principal = Principal::new(REVIVER).map_err(|e| error(&e))?;
    store
        .submit(&principal, &submission)
        .map_err(|e| error(&e))?;
    Ok((
        Some(format!("liveness: {session} {decision:?} ({key})")),
        None,
    ))
}

/// Keep the supervisor alive. A new native session is given the deployed
/// charter, and its start records the charter's hash. Returns the log line,
/// and when the rule next acts if it waits for a backoff to end.
pub(crate) fn keep_alive(store: &PostgresStore) -> Result<(Option<String>, Option<i64>), String> {
    let spawn = spawn_program();
    revive(
        store,
        SUPERVISOR_AGENT,
        SUPERVISOR_SESSION,
        |facts| {
            Ok(format!(
                "Spawn restarted your engine (the previous execution {} ended: {}). Run `{spawn} \
fleet` and continue supervising per your charter.{}",
                facts.execution_id.as_deref().unwrap_or("none"),
                facts.cause.as_deref().unwrap_or("unknown"),
                cluster_capacity(store)
            ))
        },
        |with_handoff| {
            let Charter { text, hash } = Charter::deployed(&spawn);
            let mut prompt = text;
            if with_handoff {
                prompt.push_str(&handoff(store));
            }
            (prompt, Some(hash))
        },
    )
}

/// Where a resident runs (Phase 3): the one fact that decides whether this
/// host keeps a terminal for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Placement {
    /// A terminal on this host, in `session`: the liveness rule starts and
    /// revives it ([`keep_residents`]).
    Local { session: String },
    /// Work dispatched to nodes (an open mission names it its resident with
    /// `objectives.placement` `remote`): its continuity is the dispatch's
    /// and the integrator's, and no terminal here is started or expected.
    Remote,
}

impl Placement {
    /// A kept resident's placement, as the store reads it.
    pub(crate) fn of(resident: &ResidentToKeep) -> Self {
        if resident.remote {
            Self::Remote
        } else {
            Self::Local {
                session: resident.session_id.clone(),
            }
        }
    }
}

/// Keep every approved resident placed on this host alive
/// ([`Placement::Local`]): resumed after an outage, given its charter (and
/// its current task) when a new native session must start. A resident
/// placed remotely is skipped: no terminal is started for it here. Returns
/// the log lines, and the earliest time the rule waits for (a resident
/// whose revival is backing off).
pub(crate) fn keep_residents(store: &PostgresStore) -> Result<(Vec<String>, Option<i64>), String> {
    let mut lines = Vec::new();
    let mut due: Option<i64> = None;
    for (agent, session, charter) in local_residents(
        store
            .residents_to_keep()
            .map_err(|error| error.to_string())?,
    ) {
        let start = |_handoff: bool| {
            let task = Work::load(store).ok().and_then(|work| {
                work.tasks
                    .into_iter()
                    .find(|task| task.session_id == session && task.state == TaskState::Delivered)
            });
            // A contracted task's stub takes the note inside its bound, so a
            // restart never stacks a second binding past it.
            let prompt = task.map_or_else(
                || {
                    let name = session.trim_start_matches("session_resident_");
                    format!(
                        "{}\n\nWait for your next task.{NEW_SESSION}",
                        resident_role(name, &charter)
                    )
                },
                |task| task_prompt_with(&task, &[NEW_SESSION]),
            );
            // A resident's charter is the approved record, not Spawn's code:
            // no charter hash to record (docs/fleet-architecture.md §3).
            (prompt, None)
        };
        // A contracted task hands off through its contract's file, which
        // the revival's header names; a brief-only one reports. Read lazily
        // only when `Revive::Resume` runs so live residents pay zero queries.
        let resume = |facts: &LivenessFacts| {
            let contracted = store
                .contracted_tasks_held(&session)
                .map_err(|error| error.to_string())?
                .len()
                == 1;
            let finish = if contracted {
                "hand off as your contract says, never through the report file".to_string()
            } else {
                format!("write `{REPORT}` once, with everything done (draft anywhere else)")
            };
            Ok(format!(
                "Spawn restarted your engine (execution {} ended: {}). Continue your current \
task; when it is finished, {finish}.",
                facts.execution_id.as_deref().unwrap_or("none"),
                facts.cause.as_deref().unwrap_or("unknown")
            ))
        };
        let (line, next) = revive(store, &agent, &session, resume, start)?;
        lines.extend(line);
        if let Some(next) = next {
            due = Some(due.map_or(next, |known| known.min(next)));
        }
    }
    Ok((lines, due))
}

/// The residents this host keeps a terminal for, as (agent, session,
/// charter): those placed [`Placement::Local`], in the store's order.
fn local_residents(kept: Vec<ResidentToKeep>) -> Vec<(String, String, String)> {
    kept.into_iter()
        .filter_map(|resident| match Placement::of(&resident) {
            Placement::Local { session } => Some((resident.agent_id, session, resident.charter)),
            Placement::Remote => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{
        CAPACITY_MAX_BYTES, Charter, Revive, SUPERVISOR_SESSION, capacity_text, charter,
        cluster_capacity, decide, next_due, resume_with_capacity, revival_engine,
    };
    use serde_json::json;
    use spawn_postgres::{
        LivenessFacts, NativeSessionBinding, NodeStatus, NodeV1, SessionCommandState,
    };

    /// The hash a start records names the text it gave: the same text, the
    /// same hash, on any host and build; any change to it (the program it
    /// names included), another.
    #[test]
    fn the_charter_hash_names_its_text() {
        let one = Charter::of(charter("spawn", "mission.md"));
        assert_eq!(one.text, charter("spawn", "mission.md"));
        assert_eq!(one, Charter::of(charter("spawn", "mission.md")));
        assert_eq!(one.hash.len(), 16);
        assert!(one.hash.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_eq!(
            Charter::of(String::new()).hash,
            "cbf29ce484222325",
            "FNV-1a, stable across builds"
        );
        assert_ne!(
            one.hash,
            Charter::of(charter("/opt/spawn", "mission.md")).hash
        );
        assert_ne!(one.hash, Charter::of(format!("{}.", one.text)).hash);
    }

    /// Objective 210: an objective that can never land is retired with who
    /// and why, through a command, never by editing the backlog.
    #[test]
    fn the_charter_names_the_objective_retire_command() {
        let text = charter("spawn", "mission.md");
        assert!(
            text.contains(
                "spawn objective retire --mission N --objective <n> --kind on-main|renumbered|obsolete --by <name> --reason <why>"
            ),
            "{text}"
        );
        // Objective 223: on-main needs the gate's own record.
        assert!(
            text.contains(
                "on-main needs the gate's record: an accepted gate of a landed task of the mission that ran its scenario and saw it pass, with no gate since finding it red on main; a landing's title is not one."
            ),
            "{text}"
        );
        assert!(text.contains("never by editing the backlog"), "{text}");
        assert!(
            text.contains("its work already on main, renumbered, obsolete"),
            "{text}"
        );
    }

    /// Issue #544 (context conventions §12 "有始有终"): the charter instructs
    /// the supervisor to reclaim or durably record every opened sub-resource
    /// before settling at an idle prompt, names the resource kinds and the
    /// config knob, and passes the rule to workers.
    #[test]
    fn the_charter_orders_finish_or_durable_record_of_opened_resources() {
        let text = charter("spawn", "mission.md");
        for phrase in [
            "Finish or durably record everything you opened before you settle at an idle prompt",
            "git worktrees and local branches",
            "temporary PostgreSQL clusters and databases",
            "background subagents, and PR/CI watchers",
            "`spawn scratch sweep --apply`",
            "Never `rm -rf` a path you did not create",
            "`spawn follow-up set --session <session> --key <unique-key> --in <ms> --note",
            "`SPAWN_IDLE_REMINDER_SECS` (default 300 s, bounded exponential backoff; `0` disables)",
            "reclaim or durably record its own worktrees, branches, temp database clusters and \
             subagents",
        ] {
            assert!(text.contains(phrase), "charter missing {phrase:?}:\n{text}");
        }
    }

    /// The owner's full-automation grant: the supervisor drives the whole
    /// chain (L0 intent, minimal verifiable objectives with an `adt_contract`,
    /// verification, merge and the granted deploy) without routine human
    /// confirmation, and escalates only for the three named cases.
    #[test]
    fn the_charter_grants_full_automation_and_bounds_escalation() {
        let text = charter("spawn", "mission.md");
        for phrase in [
            "Full automation (the owner's standing grant)",
            "L0 intent",
            "minimal verifiable objectives",
            "`adt_contract`",
            "without pausing for routine human confirmation whenever the checks pass",
            "the merge and the deploy the owner has already granted",
            "Escalate with one \"For the owner:\" line ONLY when",
            "self-healing has failed repeatedly on the same root cause",
            "genuinely ambiguous",
            "irreversible external publish or a breaking action",
        ] {
            assert!(text.contains(phrase), "charter missing {phrase:?}:\n{text}");
        }
    }

    /// The monitor retires: the fleet's alerts are Spawn's own records now,
    /// read through the supervisor's restricted login.
    #[test]
    fn the_charter_names_the_alerts_command_in_place_of_a_monitor() {
        let text = charter("spawn", "mission.md");
        assert!(text.contains("spawn alerts --once"), "{text}");
        assert!(text.contains("spawn alerts --follow"), "{text}");
        assert!(text.contains("no monitor of your own"), "{text}");
    }

    #[test]
    fn the_charter_says_when_a_task_runs_cheap() {
        let text = charter("spawn", "mission.md");
        assert!(text.contains("--model cheap"));
        assert!(text.contains("simple and fully specified"));
        assert!(text.contains("security"));
    }

    #[test]
    fn the_charter_prefers_brief_file_and_avoids_credential_deny_boilerplate() {
        fn wildcard_matches(pattern: &str, text: &str) -> bool {
            let parts: Vec<&str> = pattern.split('*').collect();
            if parts.len() == 1 {
                return text == pattern;
            }
            let Some(mut rest) = text.strip_prefix(parts[0]) else {
                return false;
            };
            let Some(tail) = parts.last() else {
                return false;
            };
            for mid in &parts[1..parts.len() - 1] {
                let Some(pos) = rest.find(mid) else {
                    return false;
                };
                rest = &rest[pos + mid.len()..];
            }
            rest.ends_with(tail)
        }

        let text = charter("spawn", "mission.md");
        assert!(text.contains("--brief-file <path>"), "{text}");
        assert!(text.contains("--brief -"), "{text}");
        assert!(text.contains("--settings"), "{text}");
        assert!(!text.contains("permissions.deny"), "{text}");

        for line in text.lines() {
            if !line.contains("task assign") {
                continue;
            }
            for rule in spawn_core::bridge::CREDENTIAL_DENY {
                if let Some(body) = rule.strip_prefix("Bash(").and_then(|s| s.strip_suffix(')')) {
                    assert!(
                        !wildcard_matches(body, line),
                        "charter line `{line}` triggered credential deny `{rule}`"
                    );
                }
            }
        }
    }

    /// The owner, 2026-11-06: "no human but can input". The supervisor
    /// decides what its grants allow and says so; what they do not allow is
    /// a line for the owner it does not wait on; the owner's words are
    /// instructions, never answers.
    #[test]
    fn the_charter_never_waits_on_a_person() {
        let text = charter("spawn", "mission.md");
        for sentence in [
            "you never wait on a person.",
            "Decide everything within your grants yourself, and act on it in the same turn",
            "a `continue` to a worker whose turn ended on a transient model API error",
            "\"Decided (the owner may reverse): <what you did, and why>\"",
            "\"For the owner: <what, and why>\", do not wait for an answer, and move on to other \
work.",
            "deploys, owner-protected files",
            "money, deleting data, changing grants",
            "Never end a turn on a question, or on a list of decisions for the owner to make",
            "Read an owner's message as an instruction",
            "never as the answer to a pending question",
            "'{\"type\":\"input\",\"text\":\"continue\"}'",
        ] {
            assert!(text.contains(sentence), "the charter says: {sentence}");
        }
        // Nothing left of the old rule: no question to end a turn on, no
        // waiting, no HUMAN: line but the one it forbids.
        for gone in [
            "Then wait",
            "tell them with HUMAN:",
            "starts with \"HUMAN:\"",
        ] {
            assert!(!text.contains(gone), "the charter no longer says: {gone}");
        }
        assert_eq!(
            text.matches("HUMAN:").count(),
            1,
            "only in `no \"HUMAN:\" line`"
        );
        assert!(text.contains("no \"HUMAN:\" line, no \"Your decisions:\""));
    }

    /// Issue #373 plus the Autonomous Error Recording & Self-Repair Charter
    /// (coordinator scope 2026-12-02): the charter closes the loop for both
    /// `source.main_red` check failures and `server_error` production alerts —
    /// clean record fields, dedupe against open repair tasks, the transient
    /// vs reproducible triage, an immediate high-priority "Make main green"
    /// repair with a regression test through Codex High CR + Seed QA + the
    /// gate and automatic integrator landing, the per-fingerprint 3-cycle
    /// cap with a `For the owner:` escalation, and the unchanged
    /// owner-protected red lines.
    #[test]
    fn the_charter_closes_the_self_healing_loop_for_main_red_and_server_errors() {
        let text = charter("spawn", "mission.md");
        for required in [
            // Main-red loop and its clean failure record.
            "source.main_red",
            "check-tests.sh",
            "the failing check and test names",
            "root cause",
            "Deduplicate against every already-open repair task",
            "Make main green",
            "high-priority",
            "`--kind ephemeral`",
            "regression test",
            "Codex High CR",
            "Seed QA",
            "automatically, without waiting on a human",
            // The Issue #373 gate semantics the repair loop relies on.
            "red-unsolved diff semantics",
            "candidate SHA not yet probed on that red is judged immediately",
            // server_error taxonomy and the recorded fields.
            "`server_error`",
            "`spawn-serve`",
            "`spawn-node-gateway`",
            "HTTP 5xx",
            "HTTP 500",
            "panic",
            "service",
            "route",
            "normalized fingerprint",
            "redacted error sample",
            "occurrence count",
            "build SHA",
            // Transient infrastructure faults: recover, do not code-edit.
            "database unreachable or restarting",
            "/tmp` full",
            "memory pressure or OOM",
            "host outage",
            "service process down",
            "do NOT dispatch a",
            "code-edit task",
            // Reproducible runtime defects while the host and DB are healthy.
            "while the database and host are healthy",
            "repeated HTTP",
            // Bounded retry cap and clean owner escalation.
            "at most 3 repair cycles per root cause or fingerprint",
            "After three failed repair cycles on the exact same root error",
            "For the owner:",
            // Owner-protected red lines restated for the self-heal loop.
            "`deploy/`",
            "`rsi/`",
            "`scripts/`",
            "credentials and grants",
            "deleting data",
            "money",
        ] {
            assert!(
                text.contains(required),
                "the self-healing charter says: {required}"
            );
        }
        // The new section adds no HUMAN: line and no new `task assign`
        // example (the credential-deny scan in the test above covers the
        // Tools command lines); the single HUMAN: mention stays the prohibition.
        assert_eq!(text.matches("HUMAN:").count(), 1);
    }

    #[test]
    fn the_charter_routes_operational_alerts_supervisor_first_with_live_state_check() {
        let text = charter("spawn", "mission.md");
        for required in [
            "Operational alerts: factory operational alerts",
            "routed to you first rather than the owner",
            "Inspect live task, gate, and remote-job state",
            "never blindly restart a task whose remote gate or agent is actively running",
            "4h / cycle-cap backstop",
        ] {
            assert!(text.contains(required), "charter missing {required:?}");
        }
        assert_eq!(text.matches("HUMAN:").count(), 1);
    }

    fn facts() -> LivenessFacts {
        LivenessFacts {
            command_state: SessionCommandState::Idle,
            execution_id: Some("exec_3".to_string()),
            live: false,
            cause: Some("lost".to_string()),
            last_kind: Some("resume".to_string()),
            native_session: NativeSessionBinding::Bound,
            failures: 0,
            last_failure_ms: None,
            engine: None,
            model_label: None,
            recovered: false,
        }
    }

    #[test]
    fn revival_engine_preserves_non_claude_model_label_and_defaults_to_claude() {
        assert_eq!(revival_engine(None, None), ("claude".to_string(), None));
        assert_eq!(
            revival_engine(Some("  "), Some("ignored")),
            ("claude".to_string(), None)
        );
        assert_eq!(
            revival_engine(Some("claude"), Some("claude-sonnet")),
            ("claude".to_string(), None)
        );
        assert_eq!(
            revival_engine(Some(" agy "), Some(" gemini-pro-orchestrator-neon ")),
            (
                "agy".to_string(),
                Some("gemini-pro-orchestrator-neon".to_string())
            )
        );
        assert_eq!(
            revival_engine(Some("agy"), Some("   ")),
            ("agy".to_string(), None)
        );
        assert_eq!(revival_engine(Some("agy"), None), ("agy".to_string(), None));
    }

    #[test]
    fn a_recovered_execution_short_circuits_liveness_decide_and_next_due() {
        let recovered = LivenessFacts {
            recovered: true,
            failures: 2,
            last_failure_ms: Some(100_000),
            ..facts()
        };
        assert_eq!(decide(&recovered, 500_000), Revive::Nothing);
        assert_eq!(next_due(&recovered, 500_000), None);
    }

    #[test]
    fn a_live_or_busy_supervisor_is_left_alone() {
        let live = LivenessFacts {
            live: true,
            ..facts()
        };
        assert_eq!(decide(&live, 0), Revive::Nothing);
        let busy = LivenessFacts {
            command_state: SessionCommandState::Open,
            ..facts()
        };
        assert_eq!(decide(&busy, 0), Revive::Nothing);
    }

    #[test]
    fn the_first_start_has_no_handoff() {
        let fresh = LivenessFacts {
            execution_id: None,
            native_session: NativeSessionBinding::Unbound,
            ..facts()
        };
        assert_eq!(decide(&fresh, 0), Revive::Start { handoff: false });
    }

    #[test]
    fn a_lost_engine_is_resumed() {
        assert_eq!(decide(&facts(), 0), Revive::Resume);
    }

    #[test]
    fn a_stopped_session_stays_down() {
        let stopped = LivenessFacts {
            last_kind: Some("stop".to_string()),
            cause: Some("stopped".to_string()),
            ..facts()
        };
        assert_eq!(decide(&stopped, 0), Revive::Nothing);
        let discarded = LivenessFacts {
            last_kind: Some("discard".to_string()),
            ..stopped
        };
        assert_eq!(decide(&discarded, 0), Revive::Nothing);
    }

    #[test]
    fn failed_resumes_back_off_then_hand_off() {
        let failed = LivenessFacts {
            failures: 1,
            last_failure_ms: Some(1_000),
            ..facts()
        };
        assert_eq!(decide(&failed, 1_500), Revive::Nothing);
        assert_eq!(decide(&failed, 1_000 + 20_000), Revive::Resume);
        let exhausted = LivenessFacts {
            failures: 3,
            last_failure_ms: Some(0),
            ..facts()
        };
        assert_eq!(
            decide(&exhausted, 10_000_000),
            Revive::Start { handoff: true }
        );
    }

    /// Revivals whose engines died at once count as failures
    /// (`LIVENESS_FACTS`), though each resume command succeeded: they back
    /// off, longer each time, and the third hands off to a new session.
    #[test]
    fn revivals_that_die_at_once_back_off_then_hand_off() {
        let died = |failures: u32| LivenessFacts {
            failures,
            last_failure_ms: Some(100_000),
            cause: Some("lost".to_string()),
            last_kind: Some("resume".to_string()),
            ..facts()
        };
        assert_eq!(decide(&died(1), 100_000 + 19_000), Revive::Nothing);
        assert_eq!(decide(&died(1), 100_000 + 20_000), Revive::Resume);
        assert_eq!(decide(&died(2), 100_000 + 20_000), Revive::Nothing);
        assert_eq!(decide(&died(2), 100_000 + 40_000), Revive::Resume);
        assert_eq!(decide(&died(3), 100_000 + 79_000), Revive::Nothing);
        assert_eq!(
            decide(&died(3), 100_000 + 80_000),
            Revive::Start { handoff: true }
        );
    }

    #[test]
    fn nothing_to_resume_means_a_handoff() {
        let unbound = LivenessFacts {
            native_session: NativeSessionBinding::Unbound,
            ..facts()
        };
        assert_eq!(decide(&unbound, 0), Revive::Start { handoff: true });
    }

    /// The revive backoff is the rule's own timer: a failed revival is
    /// waited for until its pause ends (one at 20 s, two at 40 s, three at
    /// 80 s, as `decide` waits), and a session the rule leaves alone for no
    /// clock waits for nothing.
    #[test]
    fn a_backing_off_revival_is_due_when_its_pause_ends() {
        let failed = |failures: u32| LivenessFacts {
            failures,
            last_failure_ms: Some(100_000),
            cause: Some("lost".to_string()),
            last_kind: Some("resume".to_string()),
            ..facts()
        };
        for (failures, pause) in [(1, 20_000), (2, 40_000)] {
            let facts = failed(failures);
            assert_eq!(
                next_due(&facts, 100_000 + pause - 1),
                Some(100_000 + pause),
                "the pause of {failures} failure(s) is not over"
            );
            assert_eq!(
                decide(&facts, 100_000 + pause - 1),
                Revive::Nothing,
                "the rule waits too"
            );
            assert_eq!(
                decide(&facts, 100_000 + pause),
                Revive::Resume,
                "and acts when it is"
            );
            assert!(
                next_due(&facts, 100_000 + pause).is_some_and(|due| due <= 100_000 + pause),
                "a time already reached is due now"
            );
        }
        // The third failure's pause ends in a new native session, not a
        // resume (the rule hands off after `RESUME_ATTEMPTS`).
        let exhausted = failed(3);
        assert_eq!(
            next_due(&exhausted, 100_000 + 79_999),
            Some(100_000 + 80_000)
        );
        assert_eq!(
            decide(&exhausted, 100_000 + 80_000),
            Revive::Start { handoff: true }
        );
        let live = LivenessFacts {
            live: true,
            failures: 2,
            ..failed(2)
        };
        assert_eq!(next_due(&live, 0), None, "a live session waits for nothing");
        let busy = LivenessFacts {
            command_state: SessionCommandState::Open,
            ..failed(2)
        };
        assert_eq!(next_due(&busy, 0), None);
        let stopped = LivenessFacts {
            last_kind: Some("stop".to_string()),
            ..failed(2)
        };
        assert_eq!(next_due(&stopped, 0), None, "a stopped session stays down");
        let fresh = LivenessFacts {
            execution_id: None,
            failures: 0,
            last_failure_ms: None,
            ..failed(0)
        };
        assert_eq!(next_due(&fresh, 0), None, "it starts at the next pass");
    }

    const NOW: i64 = 10_000_000;
    const LOST: i64 = 30_000;

    /// An active, idle node that beat a second ago with `free` of 4 gate
    /// sandboxes, one `agent_claude` slot of 2, and 1024 of 2048 tmpfs MiB.
    fn node(name: &str, free: u64) -> NodeV1 {
        NodeV1 {
            name: name.to_string(),
            node_id: Some("a".repeat(64)),
            cell_id: "c0".to_string(),
            status: NodeStatus::Active,
            drained: false,
            degraded: false,
            lost_recorded: false,
            host_fault_strikes: 0,
            boot_id: Some("0".repeat(32)),
            beat_seq: 1,
            last_beat_ms: Some(NOW - 1_000),
            spec_sha256: Some("b".repeat(64)),
            spec: None,
            warm_bases: Vec::new(),
            power: None,
            build_sha: Some("0123456789abcdef0123456789abcdef01234567".to_string()),
            node_version: Some("0.1.0".to_string()),
            load1_milli: None,
            mem_available_mb: None,
            mem_total_bytes: None,
            mem_avail_bytes: None,
            tmpfs_free_mb: Some(1024),
            tmpfs_total_mb: Some(2048),
            capacities: Some(json!({
                "gate_sandbox": {"free": free, "total": 4},
                "agent_claude": {"free": 1, "total": 2}
            })),
            spec_matched: true,
            beat_state: Some("idle".to_string()),
            unready_reasons: Vec::new(),
            root_disk_misuse: false,
            scratch_free_mb: None,
            scratch_total_mb: None,
            ephemeral_ram_budget_bytes: None,
            disks: Vec::new(),
            upgrade: None,
        }
    }

    fn text(nodes: &[NodeV1]) -> String {
        capacity_text(Some(nodes), NOW, LOST)
    }

    /// No node, or a ledger that cannot be read: one line, never an error.
    #[test]
    fn an_empty_or_unreadable_cluster_is_one_line() {
        let empty = text(&[]);
        assert_eq!(empty, "\n\nCLUSTER CAPACITY: no remote nodes registered.\n");
        // Only the absence: where gates run is the gate mode's to say
        // (`node-required` refuses to judge on the primary).
        assert!(!empty.contains("primary"), "{empty}");
        let unavailable = capacity_text(None, NOW, LOST);
        assert!(
            unavailable.contains("CLUSTER CAPACITY: unavailable"),
            "{unavailable}"
        );
        assert_eq!(unavailable.trim().lines().count(), 1, "{unavailable}");
    }

    /// Healthy and busy nodes: counts, and free/total summed over the nodes
    /// that take grants; no alert line when nothing is wrong.
    #[test]
    fn healthy_and_busy_nodes_sum_their_free_capacity() {
        let nodes = || {
            let mut busy = node("n199", 0);
            busy.scratch_free_mb = Some(10);
            busy.scratch_total_mb = Some(40);
            vec![node("n252", 3), busy]
        };
        let shown = text(&nodes());
        assert_eq!(
            shown,
            "\n\nCLUSTER CAPACITY (from the nodes' last beats):\n\
nodes 2: active 2, draining 0, stale 0, offline 0\n\
free/total on active nodes: gate_sandbox 3/8, agent_claude 2/4, tmpfs_mb 2048/4096, \
scratch_mb 10/40\n\
(read only; `spawn node list` for detail)\n"
        );
        assert_eq!(shown, text(&nodes()), "the same rows, the same bytes");
    }

    /// A node whose own beat says `draining` (no reason given) and a node
    /// with no beat to read (a recent timestamp, but no beat object) take
    /// no grant: neither adds its slots to the active capacity.
    #[test]
    fn a_self_draining_or_unreported_node_adds_no_capacity() {
        let mut self_draining = node("n-self", 4);
        self_draining.beat_state = Some("draining".to_string());
        let mut unreported = node("n-null", 4);
        unreported.beat_state = None;
        let shown = text(&[node("n252", 1), self_draining, unreported]);
        let lines: Vec<&str> = shown.trim().lines().collect();
        assert_eq!(
            lines[1], "nodes 3: active 1, draining 1, stale 1, offline 0",
            "{shown}"
        );
        assert_eq!(
            lines[2],
            "free/total on active nodes: gate_sandbox 1/4, agent_claude 1/2, tmpfs_mb 1024/2048",
            "{shown}"
        );
        assert_eq!(
            lines[3], "not_taking_grants=2 (draining: self_draining 1)",
            "{shown}"
        );
        assert!(
            !shown.contains("alerts:"),
            "no reason, no unready alert: {shown}"
        );
        // Alone, they leave the cluster with nothing to grant.
        let mut alone = node("n-self", 4);
        alone.beat_state = Some("draining".to_string());
        let shown = text(&[alone]);
        assert!(
            shown.contains("free/total: none (no node takes grants)"),
            "{shown}"
        );
        let mut alone = node("n-null", 4);
        alone.beat_state = None;
        let shown = text(&[alone]);
        assert!(shown.contains("active 0, draining 0, stale 1"), "{shown}");
        assert!(
            shown.contains("free/total: none (no node takes grants)"),
            "{shown}"
        );
    }

    /// Stale, offline, drained, degraded and unready nodes are counted
    /// apart, give no capacity, and raise bounded alerts; a fleet on two
    /// builds is a skew.
    #[test]
    fn unready_degraded_and_skewed_nodes_raise_alerts() {
        let mut stale = node("n-stale", 4);
        stale.last_beat_ms = Some(NOW - LOST - 1);
        stale.unready_reasons = vec!["mem_low".to_string()];
        let mut never = node("n-never", 4);
        never.last_beat_ms = None;
        let mut pending = node("n-pending", 4);
        pending.status = NodeStatus::Pending;
        pending.node_id = None;
        let mut unready = node("n-unready", 4);
        unready.unready_reasons = vec![
            "disk_low_root".to_string(),
            "mem_low".to_string(),
            "bad_reason_rm_rf".to_string(),
        ];
        unready.root_disk_misuse = true;
        let mut degraded = node("n-degraded", 4);
        degraded.degraded = true;
        degraded.drained = true;
        let mut other_build = node("n-new", 1);
        other_build.build_sha = Some("fedcba9876543210".to_string());
        other_build.root_disk_misuse = true;
        let shown = text(&[
            node("n-ok", 2),
            other_build,
            stale,
            never,
            pending,
            unready,
            degraded,
        ]);
        let lines: Vec<&str> = shown.trim().lines().collect();
        assert_eq!(
            lines[1], "nodes 7: active 2, draining 2, stale 2, offline 1",
            "{shown}"
        );
        assert_eq!(
            lines[2],
            "free/total on active nodes: gate_sandbox 3/8, agent_claude 2/4, tmpfs_mb 2048/4096",
            "{shown}"
        );
        assert_eq!(
            lines[3],
            "alerts: degraded 1; unready 1 (disk_low_root, mem_low, other); root_disk_misuse 2; \
build_skew 2 distinct builds (counts: 3, 1)",
            "{shown}"
        );
        assert_eq!(
            lines[4], "not_taking_grants=5 (draining: drained 1, degraded 1, unready 1)",
            "{shown}"
        );
        assert!(!shown.contains("bad_reason"), "{shown}");
        // A drained-only fleet takes no grant.
        let mut drained = node("n252", 4);
        drained.drained = true;
        let shown = text(&[drained]);
        assert!(
            shown.contains("free/total: none (no node takes grants)"),
            "{shown}"
        );
        assert!(!shown.contains("alerts:"), "{shown}");
    }

    /// Two builds whose shas share their first 7 digits are still two
    /// builds; the section counts them and never repeats a sha's text.
    #[test]
    fn a_build_skew_is_found_on_full_shas_and_shown_as_counts() {
        let build = |name: &str, sha: String| {
            let mut one = node(name, 4);
            one.build_sha = Some(sha);
            one
        };
        let a = format!("0123456a{}", "0".repeat(32));
        let b = format!("0123456b{}", "0".repeat(32));
        let shown = text(&[
            build("n1", a.clone()),
            build("n2", b.clone()),
            build("n3", b.clone()),
            node("n4", 4),
        ]);
        assert!(
            shown.contains("alerts: build_skew 3 distinct builds (counts: 2, 1, 1)"),
            "{shown}"
        );
        let shown = text(&[build("n1", a.clone()), build("n2", b.clone())]);
        assert!(
            shown.contains("alerts: build_skew 2 distinct builds (counts: 1, 1)"),
            "{shown}"
        );
        for sha in [a.as_str(), b.as_str(), "0123456789abcdef"] {
            for len in [7, 8, 12] {
                assert!(
                    !shown.contains(&sha[..len]),
                    "{} leaked: {shown}",
                    &sha[..len]
                );
            }
        }
        // A section's only digits are counts: no run of 7 hex digits at all.
        let longest_hex_run = shown
            .split(|c: char| !c.is_ascii_hexdigit())
            .map(str::len)
            .max()
            .unwrap_or(0);
        assert!(longest_hex_run < 7, "{shown}");
        // One build on every node is no skew.
        let shown = text(&[build("n1", a.clone()), build("n2", a)]);
        assert!(!shown.contains("build_skew"), "{shown}");
    }

    /// A node that beats a spec other than the ledger's is granted
    /// nothing until it sends the new one: no capacity, counted apart.
    #[test]
    fn a_node_owing_a_new_spec_adds_no_capacity() {
        let mut owing = node("n-spec", 4);
        owing.spec_matched = false;
        let shown = text(&[node("n252", 1), owing]);
        let lines: Vec<&str> = shown.trim().lines().collect();
        assert_eq!(
            lines[1], "nodes 2: active 1, draining 1, stale 0, offline 0",
            "{shown}"
        );
        assert_eq!(
            lines[2],
            "free/total on active nodes: gate_sandbox 1/4, agent_claude 1/2, tmpfs_mb 1024/2048",
            "{shown}"
        );
        assert_eq!(
            lines[3], "not_taking_grants=1 (draining: spec_pending 1)",
            "{shown}"
        );
        assert!(!shown.contains("n-spec"), "{shown}");
    }

    /// Many nodes, many pools, long reasons: the section stays within its
    /// budget, every list bounded, the same bytes every time.
    #[test]
    fn the_section_never_passes_its_byte_budget() {
        let mut nodes = Vec::new();
        for index in 0..500_u32 {
            let mut one = node(&format!("node-with-a-rather-long-name-{index:04}"), 1);
            let mut pools = serde_json::Map::new();
            pools.insert(
                format!("agent_engine_{:010}", index % 40),
                json!({"free": 1, "total": 2}),
            );
            pools.insert("agent_codex".to_string(), json!({"free": 0, "total": 1}));
            pools.insert("gate_sandbox".to_string(), json!({"free": 1, "total": 4}));
            one.capacities = Some(serde_json::Value::Object(pools));
            if index % 7 == 0 {
                one.unready_reasons = (0..8)
                    .map(|r| format!("reason_{:024}", (index + r) % 50))
                    .collect();
            }
            one.build_sha = Some(format!("{index:07x}{}", "0".repeat(33)));
            one.degraded = index % 11 == 0;
            one.root_disk_misuse = index % 13 == 0;
            one.beat_state = Some(if index % 17 == 0 { "draining" } else { "idle" }.to_string());
            one.last_beat_ms = Some(NOW - (if index % 5 == 0 { LOST * 2 } else { 0 }));
            nodes.push(one);
        }
        let shown = text(&nodes);
        assert!(shown.len() <= CAPACITY_MAX_BYTES, "{} bytes", shown.len());
        assert!(shown.starts_with("\n\nCLUSTER CAPACITY"), "{shown}");
        assert!(shown.ends_with('\n'), "{shown}");
        assert!(shown.is_ascii(), "{shown}");
        assert!(shown.contains("nodes 500:"), "{shown}");
        assert_eq!(shown, text(&nodes), "deterministic");
        // Unknown agent pools fold into one bucket, never named.
        let pools_line = shown
            .lines()
            .find(|line| line.starts_with("free/total"))
            .expect("pools");
        assert!(pools_line.contains("gate_sandbox "), "{pools_line}");
        assert!(pools_line.contains("agent_codex 0/"), "{pools_line}");
        assert!(pools_line.contains("agent_other "), "{pools_line}");
        assert!(!shown.contains("agent_engine_"), "{shown}");
        assert!(!shown.contains("reason_"), "{shown}");
        assert!(!shown.contains("node-with"), "{shown}");
    }

    /// Lines past the budget are cut whole, with a marker, never mid-line.
    #[test]
    fn a_section_over_budget_is_cut_at_a_whole_line() {
        let lines: Vec<String> = (0..40)
            .map(|i| format!("{i:02} {}", "x".repeat(60)))
            .collect();
        let shown = super::bounded_section(&lines);
        assert!(shown.len() <= CAPACITY_MAX_BYTES, "{} bytes", shown.len());
        assert!(shown.ends_with("[cluster capacity truncated]\n"), "{shown}");
        for line in shown.lines().skip(3) {
            assert!(
                line == "[cluster capacity truncated]" || line.len() == 63,
                "a whole line: {line:?}"
            );
        }
        let few: Vec<String> = lines.into_iter().take(3).collect();
        let shown = super::bounded_section(&few);
        assert!(!shown.contains("truncated"), "{shown}");
        assert_eq!(shown.lines().count(), 6, "{shown}");
    }

    /// Nothing a node chose reaches the text: no name (an address, a
    /// digest-like or key-like one included), no pool key a registered
    /// driver does not name, no reason outside the closed vocabulary, no
    /// key, token or digest.
    #[test]
    fn the_section_holds_no_node_supplied_text() {
        let key_like = "QUJDREVGR0hJSktMTU5PUFFSU1RVVldYWVo";
        let mut by_ip = node("edge-192.0.2.4", 4);
        by_ip.drained = true;
        let mut keyed = node(key_like, 4);
        keyed.beat_state = Some("draining".to_string());
        let mut odd = node("n252", 4);
        odd.capacities = Some(json!({
            "gate_sandbox": {"free": 1, "total": 1},
            "agent_secret_token_xyz": {"free": 2, "total": 3},
            "agent_claude": {"free": 1, "total": 1},
            "agent_ccr": {"free": 1, "total": 1},
            "agent_agy": {"free": 1, "total": 1},
            "ssh_tunnel_10_0_0_5": {"free": 9, "total": 9}
        }));
        let mut why = node("n-why", 4);
        why.unready_reasons = vec!["leaked_password_hunter2".to_string()];
        let shown = text(&[by_ip, keyed, odd, why, node("n199", 4)]);
        for leak in [
            "edge-192.0.2.4",
            "192.0.2.4",
            key_like,
            "n252",
            "n199",
            "n-why",
            "secret_token",
            "ssh_tunnel",
            "10_0_0_5",
            "hunter2",
            &"a".repeat(64),
            &"b".repeat(64),
            "0123456789abcdef0123",
        ] {
            assert!(!shown.contains(leak), "{leak} leaked: {shown}");
        }
        assert!(shown.contains("agent_agy 1/1"), "{shown}");
        assert!(shown.contains("agent_ccr 1/1"), "{shown}");
        assert!(shown.contains("agent_other 2/3"), "{shown}");
        assert!(shown.contains("unready 1 (other)"), "{shown}");
        assert!(
            shown.contains("not_taking_grants=3 (draining: drained 1, unready 1, self_draining 1)"),
            "{shown}"
        );
    }

    /// The supervisor's resume carries the section, read only when it is
    /// the supervisor's; any other session's prompt is left as it is.
    #[test]
    fn only_the_supervisors_resume_carries_the_section() {
        let section = capacity_text(Some(&[node("n252", 1)]), NOW, LOST);
        let prompt = resume_with_capacity(SUPERVISOR_SESSION, "Continue.".to_string(), || {
            section.clone()
        });
        assert_eq!(prompt, format!("Continue.{section}"));
        let worker = resume_with_capacity("session_worker_7", "Continue.".to_string(), || {
            panic!("a worker's resume never reads the ledger")
        });
        assert_eq!(worker, "Continue.");
    }

    /// The section is never part of the charter: the charter's hash names
    /// the build's text, whatever the fleet's state.
    #[test]
    fn the_charter_carries_no_cluster_capacity() {
        assert!(!charter("spawn", "mission.md").contains("CLUSTER CAPACITY"));
    }

    /// A node row the PG16 test writes: name, key seed, beat age (ms),
    /// drained, degraded, and its beat (none: SQL null).
    type LedgerRow = (&'static str, u8, i64, bool, bool, Option<serde_json::Value>);

    /// PG16: the section reads the ledger as it is, beats included, and
    /// changes nothing in it.
    #[test]
    #[allow(clippy::too_many_lines)] // one ledger, every kind of node, one exact section
    fn the_section_reads_the_node_ledger_and_changes_nothing() {
        let schema = spawn_postgres::testing::TestSchema::new("supervise_capacity");
        let store = schema.store();
        assert_eq!(
            cluster_capacity(&store),
            "\n\nCLUSTER CAPACITY: no remote nodes registered.\n",
            "an empty ledger"
        );
        let mut admin =
            postgres::Client::connect(schema.url(), postgres::NoTls).expect("an admin connection");
        admin
            .batch_execute(&format!("set search_path to {}", schema.name()))
            .expect("search path");
        let insert = "insert into spawn_node_state
                (node_id, name, cell_id, pubkey, boot_id, enrolled_at_ms, last_beat_ms,
                 status, drained, degraded, spec, spec_sha256, beat)
             values ($1, $2, 'c0', $3, $4, spawn_now_ms(), spawn_now_ms() - $5,
                     'active', $6, $7, '{}'::jsonb, $8, $9)";
        let beat = |free: i64, extra: serde_json::Value| {
            let mut beat = json!({
                "v": 1, "cell_id": "c0", "state": "idle",
                "capacities": {"gate_sandbox": {"free": free, "total": 4},
                               "agent_claude": {"free": 1, "total": 2}},
                "tmpfs_budget_mb": {"free": 512, "total": 1024},
                "build_sha": "abcdef0123456789",
                "spec_sha256": "b".repeat(64)
            });
            for (key, value) in extra.as_object().expect("an object") {
                beat[key] = value.clone();
            }
            Some(beat)
        };
        let rows: [LedgerRow; 7] = [
            ("n252", 1, 1_000, false, false, beat(3, json!({}))),
            (
                "n199",
                2,
                1_000,
                false,
                false,
                beat(
                    1,
                    json!({"build_sha": "1234567abcdef",
                           "scratch_budget_mb": {"free": 7, "total": 9}}),
                ),
            ),
            (
                "n-unready",
                3,
                1_000,
                false,
                false,
                beat(
                    4,
                    json!({"state": "draining",
                           "unready_reasons": ["mem_low", "disk_low_root", "mem_low", 5,
                                               true, false, null, "X Y", "edge_10_0_0_5"],
                           "root_disk_misuse": {"mount": "/"}}),
                ),
            ),
            (
                "n-self",
                5,
                1_000,
                false,
                false,
                beat(4, json!({"state": "draining"})),
            ),
            ("n-null", 6, 1_000, false, false, None),
            (
                "n-spec",
                7,
                1_000,
                false,
                false,
                beat(4, json!({"spec_sha256": "c".repeat(64)})),
            ),
            ("n-stale", 4, 600_000, false, true, beat(4, json!({}))),
        ];
        for (name, seed, ago, drained, degraded, beat) in &rows {
            admin
                .execute(
                    insert,
                    &[
                        &format!("{seed:064x}"),
                        name,
                        &vec![*seed; 32],
                        &"c".repeat(32),
                        ago,
                        drained,
                        degraded,
                        &"b".repeat(64),
                        beat,
                    ],
                )
                .expect("insert a node");
        }
        let snapshot = |admin: &mut postgres::Client| -> String {
            admin
                .query_one(
                    "select coalesce(string_agg(to_jsonb(n)::text, '|' order by name), '')
                       from spawn_node_state n",
                    &[],
                )
                .expect("snapshot")
                .get(0)
        };
        let before = snapshot(&mut admin);
        let shown = cluster_capacity(&store);
        assert_eq!(snapshot(&mut admin), before, "read only");
        let nodes = store.nodes_v1().expect("nodes_v1");
        let unready = nodes.iter().find(|n| n.name == "n-unready").expect("row");
        assert_eq!(
            unready.unready_reasons,
            ["disk_low_root", "edge_10_0_0_5", "mem_low"],
            "strings only, never a boolean read as text"
        );
        assert!(unready.root_disk_misuse);
        let null = nodes.iter().find(|n| n.name == "n-null").expect("row");
        assert_eq!(null.beat_state, None);
        assert!(null.last_beat_ms.is_some(), "a recent timestamp");
        let spec = |name: &str| {
            nodes
                .iter()
                .find(|n| n.name == name)
                .expect("row")
                .spec_matched
        };
        assert!(spec("n252"), "the beat names the ledger's spec");
        assert!(!spec("n-spec"), "the beat names another spec");
        assert!(!spec("n-null"), "no beat names no spec");
        assert_eq!(
            shown,
            "\n\nCLUSTER CAPACITY (from the nodes' last beats):\n\
nodes 7: active 2, draining 3, stale 2, offline 0\n\
free/total on active nodes: gate_sandbox 4/8, agent_claude 2/4, tmpfs_mb 1024/2048, \
scratch_mb 7/9\n\
alerts: degraded 1; unready 1 (disk_low_root, mem_low, other); root_disk_misuse 1; \
build_skew 2 distinct builds (counts: 4, 1)\n\
not_taking_grants=5 (draining: unready 1, self_draining 2, spec_pending 1)\n\
(read only; `spawn node list` for detail)\n"
        );
        assert!(shown.len() <= CAPACITY_MAX_BYTES);
        for name in [
            "n252",
            "n199",
            "n-unready",
            "n-self",
            "n-null",
            "n-spec",
            "n-stale",
            "edge_10",
            "abcdef0",
            "1234567",
            "bbbbbbb",
            "ccccccc",
        ] {
            assert!(!shown.contains(name), "{name}: {shown}");
        }
    }

    /// Phase 3: the liveness rule keeps a terminal only for a resident
    /// placed on this host; one an open mission runs remotely is skipped,
    /// in the store's order otherwise.
    #[test]
    fn keep_residents_skips_a_remote_resident() {
        use super::{Placement, local_residents};
        use spawn_postgres::ResidentToKeep;
        let kept = |name: &str, remote: bool| ResidentToKeep {
            agent_id: format!("agent_resident_{name}"),
            session_id: format!("session_resident_{name}"),
            charter: format!("{name}'s charter"),
            remote,
        };
        assert_eq!(
            Placement::of(&kept("docs", false)),
            Placement::Local {
                session: "session_resident_docs".to_string()
            }
        );
        assert_eq!(Placement::of(&kept("acme_core", true)), Placement::Remote);
        let local = local_residents(vec![
            kept("acme_core", true),
            kept("docs", false),
            kept("acme_web", true),
            kept("pa", false),
        ]);
        assert_eq!(
            local,
            vec![
                (
                    "agent_resident_docs".to_string(),
                    "session_resident_docs".to_string(),
                    "docs's charter".to_string()
                ),
                (
                    "agent_resident_pa".to_string(),
                    "session_resident_pa".to_string(),
                    "pa's charter".to_string()
                ),
            ]
        );
        assert!(local_residents(vec![kept("acme_core", true)]).is_empty());
    }
}
