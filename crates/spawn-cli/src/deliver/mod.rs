//! Delivery: the dispatcher's half of the mission layer.
//!
//! The supervisor decides tasks (`spawn task assign`); delivery only carries
//! them out, by rule:
//!
//! - one task in flight per worker, oldest first;
//! - a worker that never ran is started, one that ran before is resumed (its
//!   context is the point of a resident), a live one gets the task typed in,
//!   but only while it is idle at its prompt, after the source's main is
//!   merged into its workspace ([`crate::main_merge`], done by
//!   [`crate::dispatch::step`]);
//! - a task sent back is delivered again with the reviewer's note;
//! - a task runs on its own model profile: a start or resume names it, and a
//!   live worker on another profile is stopped first, then resumed on the
//!   task's (a running engine keeps the models it started with);
//! - **a task runs on its graded preset's engine** (design 7.1): a start
//!   names the preset's engine ([`spawn_core::grading::preset_driver`]:
//!   Claude Code for a label that names no registered driver) and, for an
//!   engine told its model at launch (agy), the preset's `model_label`. An
//!   ephemeral worker that ran on another engine, or on agy with another
//!   model label than its task's preset names, is stopped, then started
//!   afresh on the task's (a resume would keep the old one); a resident
//!   keeps the one engine it ran on. A resume runs the model label its
//!   session last started on (its `execution.started`, which the Bridge
//!   reads too), the host's (`SPAWN_AGY_MODEL`) only when that recorded
//!   none, and is checked against `agy models` as a start is. When the
//!   engine cannot run here
//!   (not enabled, not installed, its probe failed, or the label is not one
//!   `agy models` lists: [`Engines`], from the capability probe), **no
//!   command is made**: the task waits and one `engine_unavailable`
//!   escalation names the engine and the label. Never a silent fall back
//!   to Claude Code. Before the first probe a task on another engine waits
//!   silently;
//! - a worker whose stop is under way gets nothing typed in; a Stop that
//!   fails (this module's, or anyone's) is pursued and escalated by the
//!   dispatcher (`dispatch::stops`), and the task keeps waiting;
//! - a report (`.spawn/report.md`) is collected once its worker is idle, if
//!   it was written after the delivery's mark in the workspace (one clock,
//!   the filesystem's, sets both times), and moved aside so the next task
//!   starts clean. **A report is judged against the checkpoint of the turn
//!   that produced it.** The Bridge commits a turn's workspace and records
//!   its `artifact.committed` before the turn's end (`turn.stopped`,
//!   `turn.failed`), so a report is collected only once the worker's latest
//!   turn event in the log is a turn's end, not a newer `message.received`,
//!   and never on a ready screen alone ([`Facts::report_due`](crate::dispatch::Facts::report_due)). The
//!   `task.reported` record names in `commit` the agent's latest checkpoint
//!   read with that turn's end (null only when the agent has none); a turn
//!   that changed nothing leaves the branch head, the earlier checkpoint, as
//!   its own. An idle judgement with no model answer need not be newer than
//!   the turn's end: such a judgement is written again only when its verdict
//!   changes (a model's answer is written for every new situation, and a
//!   stale one waits for the next);
//! - **a report that is still a draft is not taken.** A turn that stopped
//!   and a file that exists say only that the worker wrote something; the
//!   file is read first for the marks of a draft ([`unfinished`]: template
//!   placeholders, a line that is only `(pending)`, `TBD` or `TODO`, an
//!   Outcome that says draft or in progress). One with any is left where it
//!   is and the task stays delivered; the first time a content is seen (per
//!   revision), its worker is told which markers on which lines, in one
//!   note keyed by the content's digest, and the check is recorded
//!   (`task.report_unfinished`, naming the markers and the note). The same
//!   file again changes nothing; a rewritten one is read like any other
//!   ([`refuse_unfinished`](unfinished_note::refuse_unfinished));
//! - an ephemeral worker whose task was accepted or cancelled is stopped, and
//!   so is a retired resident. In a mission with a gate, acceptance is not
//!   the end: the worker's workspace is the candidate, so it stays (and its
//!   next task waits) until the work lands or the gate sends it back;
//! - a resident whose latest delivered task is cancelled, whatever cancelled
//!   it (`spawn task cancel`, the supervisor, the integrator's abort over
//!   budget, the closure rule), is stopped at once if it runs, idle or in
//!   the middle of a turn: a Stop takes a final checkpoint, and nothing of
//!   the task's turn is left to finish. Once it no longer runs, the task's
//!   work is set aside ([`crate::set_aside`]: a commit on top of its branch
//!   whose tree is the checkpoint the task started from; the work stays in
//!   the branch's history) and the worker is resumed with a notice that
//!   names the task, says it is cancelled and where its work is. Its next
//!   task waits until that notice reached it ([`Work::blocked`]). A task
//!   never delivered, or not the latest delivery, changes nothing for its
//!   worker; an ephemeral worker is only stopped, and a retired resident is
//!   stopped and not told. A cancelled task's report is never collected: only
//!   delivered tasks are, and only a report written after their own mark.
//!
//! - **a paused mission's workers get nothing** (`spawn mission pause`,
//!   objective 099; [`PausedMission`](pause::PausedMission)): none of its tasks is delivered (nor queued
//!   for its turn, so no delivery stall), no restart or cancel notice
//!   resumes its workers, and its resident and the worker of each of its
//!   delivered tasks are stopped at once if they run, by a Stop keyed
//!   `pause-<mission>-<pause record>-<execution>` (its final checkpoint on
//!   the branch; the recovery records the end `stopped`, final, and
//!   revives nothing). Their delivered tasks stay delivered. At the
//!   owner's resume (`mission.unpaused`) each of them whose latest
//!   execution started before the unpause and ended final is resumed once,
//!   keyed `unpause-<mission>-<unpause record>-<session>`, in its own
//!   native session, on its workspace rebuilt from its branch
//!   ([`pause_orders`](pause::pause_orders)).
//!
//! Missions, reports, approvals, human commands to workers (with their
//! outcome) and failed deliveries become digest items for the supervisor
//! ([`news_items`]). Like the dispatcher, delivery keeps no state:
//! idempotency keys and the task rows say what was already done.
//!
//! **A delivery that never reached its worker** (docs/fleet-architecture.md
//! §3). A delivery that fails having typed nothing is retried, under
//! `<key>-retry-<n>`, after `SPAWN_DELIVERY_RETRY_SECS` (60) doubling, up
//! to [`DELIVERY_RETRIES`] times past the free refusals of a pane not ready
//! ([`attempts`], [`Waits`]). Its retries spent:
//!
//! - a task's first delivery (the task `assigned`, revision 0), none of
//!   whose attempts may have typed ([`MAY_HAVE_TYPED`](spawn_core::bridge::MAY_HAVE_TYPED)), is re-issued, not
//!   escalated: `SPAWN_REISSUE_AFTER_SECS` (300) after its last attempt
//!   finished (the database's clock), the task is cancelled and assigned
//!   again in one transaction (`spawn_task_reissue`, [`reissues`]), the
//!   `task.cancelled` naming `by` `spawn-dispatch`, `reissued_as` and every
//!   attempt, the new `task.assigned` naming `reissue_of` and copying the
//!   task. The new task is delivered by the usual rules; the old one was
//!   never delivered, so its worker is not stopped, set aside or told, and
//!   an objective keeps a task in flight throughout;
//! - a re-issue is never re-issued again: its spent delivery is escalated
//!   ([`Why::DeliveryFailed`](crate::dispatch::Why::DeliveryFailed), tag `<session> deliver-<task>-<revision>`),
//!   naming the task, the task it re-issued and the attempts of both. A
//!   delivery that may have typed, and a revision's, are escalated and never
//!   re-issued;
//! - after a deploy (the latest `source.moved` record, which `spawn mission
//!   moved` writes for every deploy) every spent delivery, spent before the
//!   record and none of whose attempts may have typed, gets exactly one more
//!   attempt, at once, keyed `<key>-moved-<the record's event id>`
//!   ([`moved_attempt`](attempts::moved_attempt)). A success delivers the task (a re-issue still due
//!   is then not made); a failure leaves it as it was, with no new
//!   escalation and no further attempt until the next record. A re-issue
//!   due goes before it.
//!
//! The re-issue rests on the recorded attempts and their outcomes, the
//! extra attempt on a recorded `source.moved`, never on time or absence
//! alone, and each is itself recorded (docs/design.md §14).
//!
//! A waiting task that does not move is not left to wait silently: the
//! task whose turn it is ([`next_up`]) is at its `delivery` step from the
//! record that put it there, and the dispatcher's stall layer
//! (`dispatch::stall`) escalates it once its bound
//! (`SPAWN_STALL_DELIVERY_SECS`) has passed, naming every attempt and its
//! outcome and the retry still due or held ([`delivery_status`]). One whose
//! retries are spent is re-issued or was escalated as delivery failed, and
//! gets no stall.
//!
//! **A contracted task** (one with a `task.contracted` record,
//! `spawn task assign --contract-file`) is delivered, at a start, a resume
//! or typed in, by a text of at most 2 KiB in all that names its contract
//! ([`stub`]) instead of the mission text and the brief. Right before that
//! text is sent, its contract and the records it names are written into
//! `.spawn/context/` of its worker's workspace, where it is mounted (under
//! the root, or in D6's L1 tier, [`mounts`]), or the delivery waits
//! ([`before_send`]); a workspace a start or a resume mounts gets them
//! from the Bridge's start hook, before its engine is launched, for the
//! contract its prompt was rendered under ([`start_hook`]), and every pass
//! writes them again for the one task each worker holds
//! ([`context_files`]). Its records
//! are unpinned from the context store once it closes. Its worker hands
//! off in `.spawn/handoff.json`: the draft is sealed against the turn's
//! checkpoint ([`seal`], over the D6 tree, [`seal_d6`]), its touched paths
//! are checked against the contract's protected paths, registry and
//! leases before any gate runs ([`invariants`]), and it is recorded as the
//! task's report, or its worker told why not ([`handoffs`]). Its prose
//! report is never taken in its place.
//!
//! **A contracted task delivered to a node** (Phase 2A,
//! [`crate::agent_jobs`]) takes the same context as one deterministic
//! archive ([`context_pack`]: one serializer for both deliveries, with its
//! resident's portable memory), published as its grant's `context_pack`.
//! Its agent commits its draft in the work it returns; the collection seals
//! it from that commit in the source's mirror ([`seal_git`], the same
//! [`seal`] and [`invariants`] over git) and records it as the report, or
//! raises why not to a person.
//!
//! [`orders`](orders()) is pure; [`collect_reports`] is the one step with side effects
//! (the report file and the task row).

mod attempts;
mod before_send;
mod binding;
mod cancel;
mod context_files;
pub(crate) mod context_pack;
mod engines;
mod handoffs;
mod invariants;
mod lines;
mod mounts;
mod news;
mod orders;
mod pause;
mod prompts;
mod reports;
mod rows;
mod seal;
mod seal_d6;
mod seal_git;
mod start_hook;
mod status;
mod stub;
mod taken;
mod unfinished;
mod unfinished_note;
mod waits;
mod work;

#[cfg(test)]
mod tests;

pub(crate) use attempts::{delivered, delivery_of, delivery_spent, reissues};
pub(crate) use before_send::{prepare, text_len};
pub(crate) use binding::{delivered_task, under_held_contract};
pub(crate) use cancel::{Cancelled, notice_task};
pub(crate) use context_files::{context_store, materialize_contexts};
#[cfg(test)]
pub(crate) use context_pack::unpack;
pub(crate) use context_pack::{
    ContextPack, brief_only_archive, pack_archive_with_brief, pack_cap, remote_context,
};
pub(crate) use engines::{EngineReady, Engines};
pub(crate) use mounts::{Mount, Mounts};
pub(crate) use news::news_items;
pub(crate) use orders::{next_due, next_up, orders};
pub(crate) use prompts::{one_line, resident_role, task_prompt_with};
pub(crate) use reports::{collect_reports, mark_delivery, report_status};
pub(crate) use rows::TaskPin;
pub(crate) use rows::{Reissue, Resident, TaskRow};
pub(crate) use seal::{HANDOFF_USAGE, handoff_command};
pub(crate) use seal_d6::D6Tree;
pub(crate) use seal_git::{RemoteRefusal, RemoteReport, feature_slice_at, remote_report};
pub(crate) use start_hook::context_start_hook;
pub(crate) use status::delivery_status;
pub(crate) use waits::{
    DELIVERY_RETRIES, NOT_READY_WARN_THRESHOLD, NotReadyStreak, Waits, env_not_ready_ms,
    retry_wait_ms, trailing_not_ready_streak,
};
pub(crate) use work::Work;

#[cfg(test)]
pub(crate) use engines::Runs;
#[cfg(test)]
pub(crate) use pause::PausedMission;
#[cfg(test)]
pub(crate) use rows::Restart;
#[cfg(test)]
pub(crate) use rows::TaskPlacement;

/// Where a worker writes its report, relative to its workspace.
pub(crate) const REPORT: &str = ".spawn/report.md";
