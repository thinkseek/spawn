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

use spawn_core::command::{CommandAction, Submission};
use spawn_core::event::ENGINE;
use spawn_core::id::{AgentId, IdempotencyKey, Principal, SessionId};
use spawn_core::mission::TaskState;
use spawn_core::port::CommandQueue;
use spawn_postgres::{LivenessFacts, PostgresStore};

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
    if facts.open_command || facts.live || stopped {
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
    if facts.native_bound && facts.failures < RESUME_ATTEMPTS {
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
    if matches!(facts.last_kind.as_deref(), Some("stop" | "discard"))
        || facts.open_command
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
    handoff_text(crate::coord_view::CoordinatorView::read(store))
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
    resume: impl FnOnce(&LivenessFacts) -> String,
    start: impl FnOnce(bool) -> (String, Option<String>),
) -> Result<(Option<String>, Option<i64>), String> {
    let error = |error: &dyn std::fmt::Display| error.to_string();
    let session_id = SessionId::new(session).map_err(|e| error(&e))?;
    // The recovery owns every end it recorded (crate::recover): this rule
    // starts a session that never ran, and leaves the rest to it.
    if store.recovered(&session_id).map_err(|e| error(&e))? {
        return Ok((None, None));
    }
    let facts = store
        .liveness_facts(&session_id, REVIVER)
        .map_err(|e| error(&e))?;
    let now = spawn_core::time::Clock::now(&spawn_core::time::SystemClock).0;
    let decision = decide(&facts, now);
    let execution = facts.execution_id.as_deref().unwrap_or("none");
    let (action, key) = match decision {
        Revive::Nothing => return Ok((None, next_due(&facts, now))),
        Revive::Resume => (
            // No profile named: a revived session keeps the one it last
            // started with, so a resident keeps its models.
            CommandAction::Resume {
                prompt: Some(resume(&facts)),
                model: None,
            },
            format!("{session}-resume-{execution}-{}", facts.failures),
        ),
        Revive::Start { handoff } => {
            let (prompt, charter) = start(handoff);
            (
                CommandAction::Start {
                    engine: ENGINE.to_string(),
                    prompt,
                    parent_session_id: None,
                    from: None,
                    model: None,
                    charter,
                    model_label: None,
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
            format!(
                "Spawn restarted your engine (the previous execution {} ended: {}). Run `{spawn} \
fleet` and continue supervising per your charter.",
                facts.execution_id.as_deref().unwrap_or("none"),
                facts.cause.as_deref().unwrap_or("unknown")
            )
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

/// Keep every approved resident alive: resumed after an outage, given its
/// charter (and its current task) when a new native session must start.
/// Returns the log lines, and the earliest time the rule waits for (a
/// resident whose revival is backing off).
pub(crate) fn keep_residents(store: &PostgresStore) -> Result<(Vec<String>, Option<i64>), String> {
    let mut lines = Vec::new();
    let mut due: Option<i64> = None;
    for (agent, session, charter) in store
        .residents_to_keep()
        .map_err(|error| error.to_string())?
    {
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
        // the revival's header names; a brief-only one reports.
        let contracted = store
            .contracted_tasks_held(&session)
            .map_err(|error| error.to_string())?
            .len()
            == 1;
        let resume = |facts: &LivenessFacts| {
            let finish = if contracted {
                "hand off as your contract says, never through the report file".to_string()
            } else {
                format!("write `{REPORT}` once, with everything done (draft anywhere else)")
            };
            format!(
                "Spawn restarted your engine (execution {} ended: {}). Continue your current \
task; when it is finished, {finish}.",
                facts.execution_id.as_deref().unwrap_or("none"),
                facts.cause.as_deref().unwrap_or("unknown")
            )
        };
        let (line, next) = revive(store, &agent, &session, resume, start)?;
        lines.extend(line);
        if let Some(next) = next {
            due = Some(due.map_or(next, |known| known.min(next)));
        }
    }
    Ok((lines, due))
}

#[cfg(test)]
mod tests {
    use super::{Charter, Revive, charter, decide, next_due};
    use spawn_postgres::LivenessFacts;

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

    fn facts() -> LivenessFacts {
        LivenessFacts {
            open_command: false,
            execution_id: Some("exec_3".to_string()),
            live: false,
            cause: Some("lost".to_string()),
            last_kind: Some("resume".to_string()),
            native_bound: true,
            failures: 0,
            last_failure_ms: None,
        }
    }

    #[test]
    fn a_live_or_busy_supervisor_is_left_alone() {
        let live = LivenessFacts {
            live: true,
            ..facts()
        };
        assert_eq!(decide(&live, 0), Revive::Nothing);
        let busy = LivenessFacts {
            open_command: true,
            ..facts()
        };
        assert_eq!(decide(&busy, 0), Revive::Nothing);
    }

    #[test]
    fn the_first_start_has_no_handoff() {
        let fresh = LivenessFacts {
            execution_id: None,
            native_bound: false,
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
            native_bound: false,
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
            open_command: true,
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
}
