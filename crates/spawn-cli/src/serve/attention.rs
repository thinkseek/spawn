//! `GET /api/attention`: the UI's "Escalations" queue, computed by the
//! dispatcher's own code.
//!
//! The escalations are the plan the dispatcher would make this moment,
//! from the same reads and the same functions as its pass
//! ([`dispatch::read_plan`]: the facts and mission rows, the disk and
//! gate-room records, the stalls, then [`dispatch::decide_with`]). Nothing
//! is submitted, marked or collected: no report is collected, no delivery
//! marked, no command sent. What the supervisor was already told is read
//! from the same told set the dispatcher filters on.
//!
//! The answer:
//!
//! ```text
//! {
//!   "generated_at_ms": 1793957840898,
//!   "pending": [{                  // the plan's escalations not told yet, in its order
//!     "session_id": "session_worker_a" | "host" | "missions",
//!     "agent_id": "agent_worker_a" | null,
//!     "label": "...",              // what it is doing (serve/labels.rs), with
//!     "task_title": "..." | null,  // its task's title and mission's name
//!     "mission_name": "..." | null,
//!     "why": "stalled",            // the digest's heading
//!     "line": "...", "tag": "session_worker_a stall-7-activity-41",
//!     "since_ms": 1793957000000 | null,  // when the record it rests on was written
//!     "told": false, "told_at_ms": null
//!   }],
//!   "told": [ ...the same, "told": true, "told_at_ms": <first digest that carried it> | null ],
//!   "holds": [{                    // the owner's holds with a task waiting behind them
//!     "source", "hold", "main", "by", "reason", "held_at_ms", "expires_ms",
//!     "waiting": [12]              // the tasks waiting, oldest first
//!   }],
//!   "supervisor": null | {
//!     "session_id", "agent_id", "label", "live", "execution_id", "end_cause",
//!     "busy",                      // a command into it is in flight
//!     "turn_ended",                // its live execution's latest turn has ended
//!     "judgement": null | {state, needs_human, stuck, ambiguity, confidence, judge,
//!                          attention, attention_reason, judged_at_ms, current},
//!     "question": null | {
//!       "text": "...",             // its last reply (the latest turn's own words)
//!       "source": "transcript" | "screen" | null,
//!       "asked_at_ms": 1793957000000 | null,  // the end of that turn
//!       "human": null | {"text": "Should I ...?", "at_ms": ... | null}
//!     },
//!     "for_owner": [{"text": "deploy ffc9fe7", "at_ms": 1793957000000 | null,
//!                    "tasks": [{"id": 198, "state": "accepted"}],  // the tasks it names
//!                    "settled": false,    // a review ask whose tasks have all ended
//!                    "current": true}]    // of the newest For-the-owner block
//!   },
//!   "on_own_jobs": [{              // workers the rules hold as working on a
//!     "session_id", "agent_id",    // background job of their own: not escalated
//!     "label", "task_title", "mission_name",
//!     "judged_at_ms": 1793957000000 | null,
//!     "jobs": [{"id": "b8w03og7k", "kind": "bash" | "monitor",
//!               "started_at_ms": ..., "age_ms": ...}]   // oldest first
//!   }],
//!   "warnings": ["dispatch: stalls: ..."]   // what could not be read
//! }
//! ```
//!
//! `on_own_jobs` lists the workers whose current judgement is the rules'
//! "waiting on its own background job" ([`Facts::waits_on_own_job`]), with
//! their open jobs and each one's age on the database's clock: the reason
//! they are in no queue. A job past its bound is an item of its own in
//! `pending` or `told` (`background job past its bound`).
//!
//! `holds` is not among `pending` or `told`: the supervisor is told of a
//! hold's expiry, never of a hold. It lists the owner's active holds on
//! mission sources (`spawn mission hold`) that have at least one task waiting
//! behind them, as the mission board shows them: work a person is holding.
//!
//! The supervisor's question is shown by a fact of the log, the one the
//! fleet's status reads (serve/agent_status.rs, `needs_owner` with a
//! question): its turn ended at its prompt and the Observer read a `HUMAN:`
//! line in the reply it ended on (`human_question` of a judgement of that
//! turn, one that rests on the turn's end, never an earlier turn's). The
//! judge's opinions (`state`, `needs_human`, `attention`) are no such fact:
//! a turn that ended on an ordinary report asks nothing, whatever the judge
//! made of it. Its words come from its transcript (the engine's own
//! record, by role), parsed line by line with
//! [`spawn_core::observe::reply::claude_reply`] over the transcript's end;
//! the log names the transcript
//! (`session.native_started`). The latest turn's reply is kept whole until
//! the projection redacts it and caps the redacted tail. When the
//! transcript cannot be read, the screen tail stored with the judgement
//! stands in. `human` is the last `HUMAN:` line it wrote since a prompt
//! that was not a dispatcher digest.
//!
//! A `For the owner:` line is no question. The supervisor's charter
//! (`supervise::charter`) has it decide what its grants allow and name what
//! they do not (a deploy, an owner-protected file, money, deleting data, a
//! grant) in such a line, then move on without waiting.
//! `for_owner` lists the lines, read from the same transcript end
//! whenever there is a supervisor: newest first, each once (its latest
//! time), at most [`FOR_OWNER_ITEMS`]. They are items for the owner to read,
//! not a queue: nothing waits on them, and an owner's message, an
//! instruction rather than an answer, does not clear them. A host that
//! cannot read the transcript (a control plane on another host than the
//! engine: the transcript stays where the engine runs) reads the screen
//! tail stored with the judgement instead, from its last prompt
//! (`screen_said`): its `For the owner:` lines are listed the same way.
//! With neither, the list is empty.
//!
//! A `For the owner:` line with no words after it (`**For the owner:**`)
//! is a heading: each list item right under it (`- `, `* ` or `<n>. `,
//! after any indent), up to a blank line or a line that is no item, is a
//! line of its own, its words without the marker, at its turn's time
//! (objective 070). The heading is none, and a list under any other heading
//! is not the owner's.
//!
//! Each line says what became of the tasks it names (objective 064: a line
//! saying four reports waited for review stood for 30 h when all four had
//! ended before it was written). `tasks` are the tasks the line names, in
//! its order, each once, `{id, state}` with the task's state now (read for
//! those tasks alone); a number that names no task is left out. A line
//! names a task as `T<n>`, or as a number (bare or `#<n>`) right after the
//! word task, tasks, report or reports, a list included ("reports 198, 204,
//! 208 and 211": a comma, "and", or both, before each next number). A bare
//! `#<n>` elsewhere names none ("mission #4", "issue #54"), nor does a
//! range's end ("tasks 160 to 167" names 160). `settled` is true when the
//! line's ask is to review, accept or merge the tasks (a word beginning
//! "review", "accept" or "merg", and none beginning "deploy"), it names a
//! task at least, and every task it names has ended (accepted, landed or
//! cancelled); false otherwise. A line with any other ask (a deploy, an
//! init-db, a decision) is never settled, whatever became of its tasks:
//! hiding a live ask is the worse failure. Home's card leaves a settled
//! line out (`GET /api/home` `supervisor.latest_notes`, serve/home/fleet.rs);
//! the supervisor's full list (`all_notes`) still shows it, marked settled.
//!
//! `current` is true for the lines of the supervisor's newest turn that has
//! a `For the owner:` line (inline or a heading's items), false for every
//! earlier turn's (objective 078: the supervisor restates its list in each
//! block, so an ask it dropped, or said before in other words, is no longer
//! current). A turn begins at a prompt, a digest included, whatever its
//! time; a later turn without such a line changes nothing. A line said in
//! the newest block and before is current (its latest saying). Home's card
//! shows the current lines and counts the earlier ones.

use std::collections::BTreeMap;

use serde_json::{Value, json};
use spawn_core::id::WorkspaceId;
use spawn_core::observation::Observation;
use spawn_core::observe::reply::{ReplyPart, claude_reply};
use spawn_core::port::TerminalHost;

use crate::dispatch::{self, Escalation, Facts, Plan};
use crate::supervise::SUPERVISOR_SESSION;

/// Bytes of the transcript's end read for the supervisor's words: the end
/// of its latest reply, and the questions of its last turns.
const TRANSCRIPT_TAIL: u64 = 1 << 20;

/// What starts a line the supervisor writes for the owner without waiting
/// on it (its charter's `For the owner:`), the colon after it.
const FOR_OWNER: &str = "For the owner";

/// Most `For the owner:` lines shown.
pub(crate) const FOR_OWNER_ITEMS: usize = 10;

/// `GET /api/attention`.
/// `freshness`: how old its kept inputs may be (`super::input_cache`).
pub(super) fn attention(freshness: super::Freshness) -> Result<Value, String> {
    // The kept inputs first, before this request takes a connection of its
    // own: a read that waits for another's load of one holds none
    // (input_cache.rs). Labels name the agents (serve/labels.rs); without
    // their facts the items are labelled by their ids alone, and the view
    // still answers.
    let disk = super::host_disk(freshness)?;
    let labels = super::label_context(freshness);
    attention_with(&disk, labels)
}

/// [`attention`] reusing `disk` and `labels` already read by `/api/home` so a
/// fresh Home request never runs `LABEL_FACTS` or `host_disk` twice.
pub(super) fn attention_with(
    disk: &Value,
    labels: Result<super::labels::Context, String>,
) -> Result<Value, String> {
    let store = super::open_store()?;
    let (bounds, _) = dispatch::Bounds::from_env();
    let (waits, _) = crate::deliver::Waits::from_env();
    let reading = dispatch::read_plan(
        &store,
        dispatch::load(&store, waits)?,
        |now| crate::disk::escalations(disk.as_array().map_or(&[][..], Vec::as_slice), now),
        &bounds,
        crate::config::supervised(),
        &crate::config::spawn_program(),
        // It submits nothing: no charter input to plan.
        None,
    )?;
    let mut warnings = reading.lines;
    let tags: Vec<String> = reading.plan.told.iter().map(Escalation::tag).collect();
    let told_at = if tags.is_empty() {
        Value::Null
    } else {
        store
            .told_at(SUPERVISOR_SESSION, &tags)
            .unwrap_or_else(|error| {
                warnings.push(format!("attention: when told: {error}"));
                Value::Null
            })
    };
    let supervisor = reading
        .rows
        .iter()
        .find(|facts| facts.session_id == SUPERVISOR_SESSION);
    // Its words, whenever there is a supervisor: its lines for the owner
    // are worth reading while it works, and they decide whether it asks.
    let (turn, transcript_said) = match supervisor.map(|_| store.latest_turn(SUPERVISOR_SESSION)) {
        Some(Ok(turn)) => {
            let parsed = transcript_said_cached(&turn);
            (turn, parsed)
        }
        Some(Err(error)) => {
            warnings.push(format!("attention: the supervisor's turn: {error}"));
            (Value::Null, None)
        }
        None => (Value::Null, None),
    };
    // Without its transcript (a control plane on another host than the
    // engine's), the screen tail stored with its judgement stands in for
    // what it said: its `For the owner:` lines are the lines listed. The
    // shared selector makes the same `said.or_else(screen)` choice as the
    // coord-view projection and runs the one redaction pass over every
    // line, so the `for_owner` JSON below never carries raw transcript
    // secrets (issue #433).
    let read = select_supervisor_said(transcript_said.clone(), &turn, supervisor);
    // The question reads the transcript Said directly (its reply and
    // `HUMAN:` line); `question` runs both through the same redactor the
    // owner lines use (issue #436), because the transcript tail is read
    // straight from the engine's file at serve time and bypasses the
    // append-time `redact_event` pass. With no readable transcript
    // `transcript_said` is `None` and `question` falls back to the
    // judgement's screen tail and Observer question, which were redacted
    // when the observation was appended.
    let question = supervisor
        .and_then(|facts| {
            asks(facts)
                .map(|observation| question(facts, observation, &turn, transcript_said.as_ref()))
        })
        .unwrap_or(Value::Null);
    let for_owner = owner_notes(
        &store,
        read.as_ref()
            .map_or(&[][..], |said| said.for_owner.as_slice()),
        read.as_ref().map_or(0, |said| said.current),
        &mut warnings,
    );
    let holds = match store.source_holds() {
        Ok(holds) => waiting_holds(&holds),
        Err(error) => {
            warnings.push(format!("attention: the owner's holds: {error}"));
            Value::Array(Vec::new())
        }
    };
    let mut view = answer(
        &reading.rows,
        &reading.plan,
        &told_at,
        &question,
        &for_owner,
        &warnings,
        super::now_ms(),
    );
    if let Some(fields) = view.as_object_mut() {
        fields.insert("holds".to_string(), holds);
    }
    let context = labels.unwrap_or_else(|error| {
        if let Some(warnings) = view.get_mut("warnings").and_then(Value::as_array_mut) {
            warnings.push(json!(format!("attention: labels: {error}")));
        }
        super::labels::Context::default()
    });
    super::labels::label_attention(&mut view, &context);
    Ok(view)
}

/// What the supervisor has to dispatch, read as [`attention`] reads it, for
/// the alert step's `agent_stuck` (crate::alerts, objective 057): `{question,
/// items}`, `question` whether it asks the owner something now (the
/// attention view's `supervisor.question`), `items` the plan's `pending` and
/// `told` escalations, each `{tag, session_id, agent_id, why, judgement}`,
/// `judgement` true for one that is a worker's own judgement (attention,
/// stopped at its prompt, a nudge that did not help): the alert step decides
/// which of them are the supervisor's to act on. A report item or a review
/// stall of a task that waits on a reviewer who may be the owner (reported
/// in a mission with no gate, `accept` = `review`: owner work, protected
/// files included) is left out of `items` and listed by tag in
/// `owner_review` ([`dispatch_items`]): the supervisor that leaves it to the
/// owner is not stuck on it. `lines` are the plan's log lines, for the
/// loop's log.
pub(crate) fn supervisor_dispatch(store: &spawn_postgres::PostgresStore) -> Result<Value, String> {
    let disk = store.host_disk().map_err(super::err)?;
    let (bounds, _) = dispatch::Bounds::from_env();
    let (waits, _) = crate::deliver::Waits::from_env();
    let reading = dispatch::read_plan(
        store,
        dispatch::load(store, waits)?,
        |now| crate::disk::escalations(disk.as_array().map_or(&[][..], Vec::as_slice), now),
        &bounds,
        crate::config::supervised(),
        &crate::config::spawn_program(),
        None,
    )?;
    let supervisor = reading
        .rows
        .iter()
        .find(|facts| facts.session_id == SUPERVISOR_SESSION);
    let question = supervisor.is_some_and(|facts| asks(facts).is_some());
    let (items, owner_review) = dispatch_items(
        &reading.rows,
        &reading.work,
        reading.plan.pending.iter().chain(&reading.plan.told),
    );
    // The plan's once-said log lines (an order no task can meet) are said
    // by whoever reads the plan first in this process: the loop logs them.
    Ok(json!({
        "question": question, "items": items, "owner_review": owner_review,
        "lines": reading.lines,
    }))
}

/// [`supervisor_dispatch`]'s `items` and `owner_review` from the plan's
/// pending and told `escalations`: every escalation is an item, each
/// `{tag, session_id, agent_id, why, judgement}`, but one that waits on the
/// owner's review ([`waits_on_owner_review`]), which is listed by its tag
/// in `owner_review` instead.
fn dispatch_items<'a>(
    rows: &[Facts],
    work: &crate::deliver::Work,
    escalations: impl Iterator<Item = &'a Escalation>,
) -> (Vec<Value>, Vec<String>) {
    let agents: BTreeMap<&str, &str> = rows
        .iter()
        .map(|facts| (facts.session_id.as_str(), facts.agent_id.as_str()))
        .collect();
    let mut items = Vec::new();
    let mut owner_review = Vec::new();
    for escalation in escalations {
        if waits_on_owner_review(escalation, work) {
            owner_review.push(escalation.tag());
            continue;
        }
        items.push(json!({
            "tag": escalation.tag(),
            "session_id": escalation.session_id,
            "agent_id": agents.get(escalation.session_id.as_str()),
            "why": dispatch::heading(escalation.why),
            "judgement": matches!(
                escalation.why,
                dispatch::Why::Attention | dispatch::Why::Idle | dispatch::Why::NudgeFailed
            ),
        }));
    }
    (items, owner_review)
}

/// Whether `escalation` is a task's report item (`report-<task>-<revision>`)
/// or its review stall (`stall-<task>-judgement-<n>`) while the task is
/// reported in a mission with no gate (its `accept` is `review`): such a
/// task waits on its review, which in an owner's mission (owner work,
/// protected files included) is the owner's `spawn task accept`, outside
/// the supervisor's grants. The digest still tells the supervisor; what it
/// does not do is pin the supervisor as having work to dispatch, so a
/// supervisor that left it to the owner raises no `agent_stuck` on it. A
/// gated mission's report stays the supervisor's (it reviews before the
/// gate judges), as does every other escalation.
fn waits_on_owner_review(escalation: &Escalation, work: &crate::deliver::Work) -> bool {
    let task = match escalation.why {
        dispatch::Why::Report => escalation
            .id
            .strip_prefix("report-")
            .and_then(|rest| rest.split('-').next()),
        dispatch::Why::Stalled => escalation
            .id
            .strip_prefix("stall-")
            .and_then(|rest| rest.split_once('-'))
            .and_then(|(task, step)| step.starts_with("judgement-").then_some(task)),
        _ => None,
    };
    let Some(task) = task.and_then(|task| task.parse::<i64>().ok()) else {
        return false;
    };
    work.tasks.iter().any(|row| {
        row.id == task && row.state == spawn_core::mission::TaskState::Reported && !row.gated
    })
}

/// The owner's holds of `holds` (`PostgresStore::source_holds`: `{now_ms,
/// holds}`) that have at least one task waiting behind them.
fn waiting_holds(holds: &Value) -> Value {
    Value::Array(
        holds["holds"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|hold| {
                hold["waiting"]
                    .as_array()
                    .is_some_and(|tasks| !tasks.is_empty())
            })
            .cloned()
            .collect(),
    )
}

/// The answer from what was read: `plan` as [`dispatch::decide_with`] made
/// it from `rows`, when each told item was first told (`told_at`, `{tag:
/// ms}`), the supervisor's `question` ([`question`], or null), its lines
/// for the owner (`for_owner`, `[{text, at_ms}]`) and the `warnings` of the
/// reads.
fn answer(
    rows: &[Facts],
    plan: &Plan,
    told_at: &Value,
    question: &Value,
    for_owner: &Value,
    warnings: &[String],
    generated_at_ms: i64,
) -> Value {
    let agents: BTreeMap<&str, &str> = rows
        .iter()
        .map(|facts| (facts.session_id.as_str(), facts.agent_id.as_str()))
        .collect();
    let item = |escalation: &Escalation, told: bool| {
        let tag = escalation.tag();
        json!({
            "session_id": escalation.session_id,
            "agent_id": agents.get(escalation.session_id.as_str()),
            "why": dispatch::heading(escalation.why),
            "line": escalation.line,
            "since_ms": escalation.since_ms,
            "told": told,
            "told_at_ms": told_at.get(&tag).and_then(Value::as_i64),
            "tag": tag,
        })
    };
    let supervisor = rows
        .iter()
        .find(|facts| facts.session_id == SUPERVISOR_SESSION)
        .map_or(Value::Null, |facts| supervisor(facts, question, for_owner));
    json!({
        "generated_at_ms": generated_at_ms,
        "pending": plan.pending.iter().map(|escalation| item(escalation, false)).collect::<Vec<_>>(),
        "told": plan.told.iter().map(|escalation| item(escalation, true)).collect::<Vec<_>>(),
        "supervisor": supervisor,
        "on_own_jobs": on_own_jobs(rows),
        "warnings": warnings,
    })
}

/// The workers judged, on their latest fact, at their prompt waiting on a
/// background job of their own, with those jobs: working, so in no queue.
fn on_own_jobs(rows: &[Facts]) -> Vec<Value> {
    rows.iter()
        .filter(|facts| facts.session_id != SUPERVISOR_SESSION && facts.waits_on_own_job())
        .map(|facts| {
            json!({
                "session_id": facts.session_id,
                "agent_id": facts.agent_id,
                "judged_at_ms": facts.observation_at_ms,
                "jobs": facts.jobs.iter().map(|job| json!({
                    "id": job.id,
                    "kind": job.kind,
                    "started_at_ms": job.started_at_ms,
                    "age_ms": job.age_ms,
                })).collect::<Vec<_>>(),
            })
        })
        .collect()
}

/// The supervisor's liveness, its latest judgement, its `question` and its
/// lines `for_owner`.
fn supervisor(facts: &Facts, question: &Value, for_owner: &Value) -> Value {
    let judgement = facts.observation.as_ref().map(|observation| {
        json!({
            "state": observation.state.key(),
            "needs_human": observation.needs_human,
            "stuck": observation.stuck,
            "ambiguity": observation.ambiguity,
            "confidence": observation.confidence.value(),
            "judge": observation.judge,
            "attention": observation.attention,
            "attention_reason": observation.attention_reason,
            "judged_at_ms": facts.observation_at_ms,
            // Not older than the session's latest fact (the dispatcher acts
            // only on a current one).
            "current": facts.current_observation().is_some(),
        })
    });
    json!({
        "session_id": facts.session_id,
        "agent_id": facts.agent_id,
        "live": facts.live,
        "execution_id": facts.execution_id,
        "end_cause": facts.end_cause,
        "busy": facts.has_open_command(),
        "turn_ended": facts.turn_ended,
        "judgement": judgement,
        "question": question,
        "for_owner": for_owner,
    })
}

/// The supervisor's latest judgement, when it asks a person something, by
/// the facts the fleet's status reads (serve/agent_status.rs): a Bridge
/// vouches for its engine now (`watched`: a supervisor no Bridge reaches
/// asks nothing, it is unreachable), its live execution's latest turn has
/// ended, and the Observer read a `HUMAN:` line in the reply it ended on
/// (`human_question`), in a judgement of this turn: one that rests on
/// the turn's end ([`Facts::turn_seq`]) or on a later fact. A judgement of
/// an earlier turn says nothing of the one that ended now: once a person
/// answers and the answer's turn ends, the question that was answered
/// would otherwise be back until the Observer judges again (GitHub #16
/// item 9). The judge's opinions (`state`, `needs_human`) and a
/// `For the owner:` line ask nothing.
fn asks(facts: &Facts) -> Option<&Observation> {
    let observation = facts.observation.as_ref()?;
    let of_this_turn = facts
        .turn_seq
        .is_some_and(|turn| observation.based_on_seq.0 >= turn);
    (facts.live
        && facts.watch == crate::dispatch::BridgeWatch::Watched
        && facts.turn_ended
        && of_this_turn
        && observation.human_question.is_some())
    .then_some(observation)
}

/// What the supervisor asks, from the end of its transcript (`said`, none
/// when it could not be read) or else the screen tail stored with its
/// judgement; asked when its latest turn ended (`turn`, from
/// `PostgresStore::latest_turn`), else when it was judged.
///
/// On the transcript branch the reply and the last `HUMAN:` line are the
/// engine's own words read from the transcript file at serve time, so they
/// pass through [`spawn_core::redact::redact`] here (issue #436): a reply
/// that repeats a `For the owner:` secret or a credential flag must not
/// reach `supervisor.question.text` / `human.text` raw while the owner
/// lines are masked. Redaction replaces only credential spans and leaves
/// ordinary prose, line breaks and the web/Home last-paragraph selection
/// intact. The reply is redacted over the whole latest turn first and only
/// then capped to [`spawn_core::observe::reply::REPLY_CHARS`] with
/// [`spawn_core::observe::reply::tail_chars`] (issue #443 R4): the cap is
/// the tail of the already-clean text, so a credential split by the cut
/// cannot survive as a fragment the redactor no longer sees whole. The
/// `HUMAN:` line is one line and needs redaction only. The screen branch
/// reads strings the store redacted at append time (`redact_event` on
/// `ObservationRecorded`).
fn question(facts: &Facts, observation: &Observation, turn: &Value, said: Option<&Said>) -> Value {
    let asked_at = turn["turn_ended_at_ms"]
        .as_i64()
        .or(facts.observation_at_ms);
    let said = said.filter(|said| said.reply.is_some());
    let (text, source, human) = if let Some(said) = said {
        // The filter above keeps only a `Said` whose `reply` is `Some`, so
        // map the `Option<&str>` through the redactor directly; there is no
        // empty-string fallback to reach. Redact the full latest turn, then
        // keep the last REPLY_CHARS characters of the redacted text.
        let reply = said.reply.as_deref().map(|text| {
            let redacted = spawn_core::redact::redact(text);
            spawn_core::observe::reply::tail_chars(
                &redacted,
                spawn_core::observe::reply::REPLY_CHARS,
            )
        });
        let human = said
            .human
            .as_ref()
            .map(|(text, at_ms)| (spawn_core::redact::redact(text), *at_ms));
        (reply, Some("transcript"), human)
    } else {
        let screen = observation
            .evidence
            .as_ref()
            .and_then(|evidence| evidence["screen_tail"].as_str())
            .map(str::to_string);
        let source = screen.as_ref().map(|_| "screen");
        let human = observation
            .human_question
            .clone()
            .map(|question| (question, asked_at));
        (screen, source, human)
    };
    json!({
        "text": text,
        "source": source,
        "asked_at_ms": asked_at,
        "human": human.map(|(text, at_ms)| json!({ "text": text, "at_ms": at_ms })),
    })
}

fn transcript_said_cached(turn: &Value) -> Option<Said> {
    type Stamp = (u64, Option<u128>, Said);
    static CACHE: std::sync::Mutex<Vec<(String, Stamp)>> = std::sync::Mutex::new(Vec::new());
    const CAP: usize = 4;

    if cfg!(test) {
        return transcript_tail(turn).map(|bytes| said(&bytes));
    }

    let path = turn["transcript"].as_str()?;
    let meta = std::fs::symlink_metadata(path)
        .ok()
        .filter(std::fs::Metadata::is_file)?;
    let len = meta.len();
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos());
    {
        let guard = CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((_, (_, _, cached))) = guard
            .iter()
            .find(|(p, (c_len, c_mtime, _))| p == path && *c_len == len && *c_mtime == mtime)
        {
            return Some(cached.clone());
        }
    }
    let parsed = transcript_tail(turn).map(|bytes| said(&bytes))?;
    let mut guard = CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.retain(|(p, _)| p != path);
    if guard.len() >= CAP {
        guard.remove(0);
    }
    guard.push((path.to_string(), (len, mtime, parsed.clone())));
    Some(parsed)
}

/// The end of the supervisor's transcript the log names (`turn`, from
/// `PostgresStore::latest_turn`): its last [`TRANSCRIPT_TAIL`] bytes, read
/// through the terminal host the Observer reads it with. `None` when it
/// cannot be read here.
fn transcript_tail(turn: &Value) -> Option<Vec<u8>> {
    let path = turn["transcript"].as_str()?;
    let workspace = WorkspaceId::new(turn["workspace"].as_str()?).ok()?;
    let length = std::fs::symlink_metadata(path)
        .ok()
        .filter(std::fs::Metadata::is_file)?
        .len();
    crate::config::terminal_host()
        .ok()?
        .read_from(&workspace, path, length.saturating_sub(TRANSCRIPT_TAIL))
        .ok()?
}

/// Task states in which a task has ended: a review ask about it is settled.
const ENDED: [&str; 3] = ["accepted", "landed", "cancelled"];

/// Words a number right after names a task (any case): `task 5`, `reports
/// 2, 3 and 4`.
const TASK_WORDS: [&str; 4] = ["task", "tasks", "report", "reports"];

/// The supervisor's lines for the owner as `/api/attention` lists them,
/// `[{text, at_ms, tasks, settled, current}]` ([`owner_note`]), the named
/// tasks' states read for those tasks alone; the first `current` of
/// `notes` (newest first) are the newest block's ([`Said::current`]). When
/// the states cannot be read, every line names no task and none is
/// settled, and a warning says why.
pub(super) fn owner_notes(
    store: &spawn_postgres::PostgresStore,
    notes: &[(String, Option<i64>)],
    current: usize,
    warnings: &mut Vec<String>,
) -> Value {
    let mut ids: Vec<i64> = notes
        .iter()
        .flat_map(|(text, _)| named_tasks(text))
        .collect();
    ids.sort_unstable();
    ids.dedup();
    let states = if ids.is_empty() {
        BTreeMap::new()
    } else {
        match store.task_label_facts(&ids) {
            Ok(facts) => task_states(&facts),
            Err(error) => {
                warnings.push(format!(
                    "attention: the tasks the owner's lines name: {error}"
                ));
                BTreeMap::new()
            }
        }
    };
    Value::Array(
        notes
            .iter()
            .enumerate()
            .map(|(index, (text, at_ms))| {
                let mut note = owner_note(text, *at_ms, &states);
                if let Some(fields) = note.as_object_mut() {
                    fields.insert("current".to_string(), json!(index < current));
                }
                note
            })
            .collect(),
    )
}

/// `{id: state}` of a board's tasks (`{missions: [{tasks: [{id, state}]}]}`).
fn task_states(board: &Value) -> BTreeMap<i64, String> {
    board["missions"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|mission| mission["tasks"].as_array().into_iter().flatten())
        .filter_map(|task| Some((task["id"].as_i64()?, task["state"].as_str()?.to_string())))
        .collect()
}

/// One line for the owner, `{text, at_ms, tasks, settled}`: `tasks` the
/// tasks it names ([`named_tasks`]) that `states` holds, `{id, state}` in
/// the line's order; `settled` when its ask is a review of them
/// ([`review_ask`]), it names one at least, and every one has ended
/// ([`ENDED`]).
fn owner_note(text: &str, at_ms: Option<i64>, states: &BTreeMap<i64, String>) -> Value {
    let tasks: Vec<(i64, &str)> = named_tasks(text)
        .into_iter()
        .filter_map(|id| states.get(&id).map(|state| (id, state.as_str())))
        .collect();
    let settled = review_ask(text)
        && !tasks.is_empty()
        && tasks.iter().all(|(_, state)| ENDED.contains(state));
    json!({
        "text": text,
        "at_ms": at_ms,
        "tasks": tasks
            .iter()
            .map(|(id, state)| json!({"id": id, "state": state}))
            .collect::<Vec<_>>(),
        "settled": settled,
    })
}

/// A piece of a line, as [`named_tasks`] and [`review_ask`] read it.
#[derive(Debug, PartialEq)]
enum Token {
    /// Letters, then any letters or digits (`reports`, `T12`).
    Word(String),
    /// Digits, after a `#` or not (`5`, `#5`); one too long for an id is
    /// [`Token::Other`].
    Number(i64),
    Comma,
    /// Any other mark (`;`, `(`, `-`, `/`, a lone `#`).
    Other,
}

fn tokens(line: &str) -> Vec<Token> {
    let chars: Vec<char> = line.chars().collect();
    let mut out = Vec::new();
    let mut at = 0;
    while at < chars.len() {
        let c = chars[at];
        let digit_at = |index: usize| chars.get(index).is_some_and(char::is_ascii_digit);
        if c.is_whitespace() {
            at += 1;
        } else if c.is_alphabetic() {
            let start = at;
            while at < chars.len() && chars[at].is_alphanumeric() {
                at += 1;
            }
            out.push(Token::Word(chars[start..at].iter().collect()));
        } else if c.is_ascii_digit() || (c == '#' && digit_at(at + 1)) {
            if c == '#' {
                at += 1;
            }
            let start = at;
            while digit_at(at) {
                at += 1;
            }
            let digits: String = chars[start..at].iter().collect();
            out.push(digits.parse().map_or(Token::Other, Token::Number));
        } else {
            out.push(if c == ',' { Token::Comma } else { Token::Other });
            at += 1;
        }
    }
    out
}

/// `T<n>`: a task by its short name.
fn short_name(word: &str) -> Option<i64> {
    let digits = word.strip_prefix('T')?;
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// The task ids a line names, in its order, each once: `T<n>`, and a
/// number (bare or `#<n>`) right after the word task, tasks, report or
/// reports, with the list it starts (`reports 198, 204, 208 and 211`: a
/// comma, "and", or both, before each next number). A `#<n>` or number
/// anywhere else names none (`mission #4`), nor does a range's end (`tasks
/// 160 to 167` names 160).
fn named_tasks(line: &str) -> Vec<i64> {
    let tokens = tokens(line);
    let mut ids: Vec<i64> = Vec::new();
    let mut push = |id: i64| {
        if !ids.contains(&id) {
            ids.push(id);
        }
    };
    let is_and = |token: Option<&Token>| matches!(token, Some(Token::Word(word)) if word.eq_ignore_ascii_case("and"));
    let mut at = 0;
    while at < tokens.len() {
        let Token::Word(word) = &tokens[at] else {
            at += 1;
            continue;
        };
        at += 1;
        if let Some(id) = short_name(word) {
            push(id);
            continue;
        }
        if !TASK_WORDS.contains(&word.to_lowercase().as_str()) {
            continue;
        }
        let Some(Token::Number(first)) = tokens.get(at) else {
            continue;
        };
        push(*first);
        at += 1;
        loop {
            let mut next = at;
            if tokens.get(next) == Some(&Token::Comma) {
                next += 1;
            }
            if is_and(tokens.get(next)) {
                next += 1;
            }
            match tokens.get(next) {
                Some(Token::Number(id)) if next > at => {
                    push(*id);
                    at = next + 1;
                }
                _ => break,
            }
        }
    }
    ids
}

/// Whether a line asks the owner to review, accept or merge (a word that
/// begins "review", "accept" or "merg") and asks no deploy (none begins
/// "deploy"): the only ask the tasks' ending settles.
fn review_ask(line: &str) -> bool {
    let words: Vec<String> = tokens(line)
        .into_iter()
        .filter_map(|token| match token {
            Token::Word(word) => Some(word.to_lowercase()),
            _ => None,
        })
        .collect();
    let begins = |prefix: &str| words.iter().any(|word| word.starts_with(prefix));
    (begins("review") || begins("accept") || begins("merg")) && !begins("deploy")
}

/// What the end of a transcript says the model wrote last.
#[derive(Debug, Default, Clone, PartialEq)]
struct Said {
    /// Its reply since the last prompt, collected unclipped from the
    /// transcript's assistant text blocks (the read tail is bounded by
    /// [`TRANSCRIPT_TAIL`]); the projection redacts first and only then
    /// caps to [`spawn_core::observe::reply::REPLY_CHARS`].
    reply: Option<String>,
    /// The last `HUMAN:` line it wrote since a prompt that was not a
    /// dispatcher digest, and that line's time.
    human: Option<(String, Option<i64>)>,
    /// Its [`FOR_OWNER`] lines, whatever prompts came since: newest first,
    /// each once with its latest time, at most [`FOR_OWNER_ITEMS`].
    for_owner: Vec<(String, Option<i64>)>,
    /// How many of `for_owner`, from its start, the newest turn with a
    /// [`FOR_OWNER`] line wrote: its newest block, the current one
    /// (objective 078). A turn begins at a prompt, whatever its time.
    current: usize,
}

/// Read `bytes`, the end of a Claude Code transcript. A first line cut by
/// where the read started is not JSON and counts nothing.
fn said(bytes: &[u8]) -> Said {
    let whole = bytes
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(&[][..], |end| &bytes[..end]);
    let mut human = None;
    let mut notes = Vec::new();
    // The latest turn's reply, assembled from its assistant text blocks in
    // order. It is deliberately NOT clipped here: `question()` redacts the
    // whole turn first and caps the redacted tail afterwards, so a secret
    // split by the 16 KiB cut cannot survive as an unredacted fragment.
    let mut reply_text = String::new();
    // The turn each line is of: a prompt, a digest included, begins one.
    let mut turn = 0_usize;
    for line in whole.split(|byte| *byte == b'\n') {
        let line = String::from_utf8_lossy(line);
        match claude_reply(&line) {
            Some(ReplyPart::Prompt) => {
                turn += 1;
                reply_text.clear();
                if !is_digest(&line) {
                    human = None;
                }
            }
            Some(ReplyPart::Text(text)) => {
                if !reply_text.is_empty() {
                    reply_text.push('\n');
                }
                reply_text.push_str(&text);
                if let Some(question) = text
                    .lines()
                    .rev()
                    .find_map(|line| line.trim_start().strip_prefix("HUMAN:"))
                {
                    human = Some((question.trim().to_string(), line_time(&line)));
                }
                let words = owner_lines(&text);
                if !words.is_empty() {
                    let at = line_time(&line);
                    notes.extend(words.into_iter().map(|words| (words, at, turn)));
                }
            }
            _ => {}
        }
    }
    // Newest first, so the newest block's lines (each line's latest
    // saying) lead the list.
    let newest = notes.last().map(|(_, _, turn)| *turn);
    let mut for_owner: Vec<(String, Option<i64>)> = Vec::new();
    let mut current = 0;
    for (words, at, turn) in notes.into_iter().rev() {
        if for_owner.len() == FOR_OWNER_ITEMS {
            break;
        }
        if !for_owner.iter().any(|(seen, _)| *seen == words) {
            if Some(turn) == newest {
                current += 1;
            }
            for_owner.push((words, at));
        }
    }
    Said {
        reply: (!reply_text.is_empty()).then_some(reply_text),
        human,
        for_owner,
        current,
    }
}

/// What the supervisor said, read from the screen tail stored with its
/// latest judgement, for a host that cannot read its transcript (the
/// transcript stays on the engine's host): the screen's text from its last
/// prompt (`you:`, the screen-reader layout's speaker tag; the whole tail
/// when the prompt scrolled off), its own `claude:` tag taken off, is its
/// reply, and that reply's `For the owner:` lines are its newest block,
/// each once, at its turn's end (`turn`, from `PostgresStore::latest_turn`)
/// or else when it was judged.
/// No `HUMAN:` line is read here: the Observer keeps the one it read in the
/// transcript (`human_question`). `None` without a screen tail.
fn screen_said(facts: &Facts, turn: Option<&Value>) -> Option<Said> {
    let screen = facts
        .observation
        .as_ref()?
        .evidence
        .as_ref()?
        .get("screen_tail")?
        .as_str()?;
    let reply = screen
        .rfind("\nyou:")
        .map_or(screen, |at| &screen[at + 1..])
        .lines()
        .skip_while(|line| line.starts_with("you:"))
        .map(|line| line.strip_prefix("claude:").map_or(line, str::trim_start))
        .collect::<Vec<_>>()
        .join("\n");
    let at = turn
        .and_then(|turn| turn["turn_ended_at_ms"].as_i64())
        .or(facts.observation_at_ms);
    let mut for_owner: Vec<(String, Option<i64>)> = Vec::new();
    for words in owner_lines(&reply) {
        if for_owner.len() == FOR_OWNER_ITEMS {
            break;
        }
        if !for_owner.iter().any(|(seen, _)| *seen == words) {
            for_owner.push((words, at));
        }
    }
    Some(Said {
        reply: Some(reply),
        human: None,
        current: for_owner.len(),
        for_owner,
    })
}

/// The supervisor's last `For the owner:` lines as plain words, newest
/// first, each once, at most [`FOR_OWNER_ITEMS`]: the same words the
/// `/api/attention` handler reads for its `supervisor.for_owner`
/// ([`attention`]'s turn → [`transcript_tail`] → [`said`]; when the
/// transcript tail cannot be read on this host, the screen tail stored
/// with its latest judgement → [`screen_said`]), without the task,
/// settled and `current` shaping the API adds. The coordinator view's
/// `Already told the owner` section folds these so a fresh native session
/// after a `handoff`, or a re-grounding after compaction, knows what the
/// supervisor already told the owner (issue #423, Epic #426 M1).
///
/// Best effort only: a database, turn, facts or transcript read that
/// fails, or facts that do not parse, yields an empty list, so
/// [`crate::coord_view::CoordinatorView::read`] never fails because a
/// transcript file is missing (the control plane may run on another host
/// than the engine's). All line parsing stays in [`said`] /
/// [`screen_said`] and their [`owner_lines`]; the shared
/// [`select_supervisor_said`] only chooses which of the two existing reads
/// stands and masks every projected line with
/// [`spawn_core::redact::redact`], so raw transcript secrets never enter
/// the context store or `spawn_commands.action`.
pub(crate) fn supervisor_owner_lines(store: &spawn_postgres::PostgresStore) -> Vec<String> {
    // The supervisor's facts are the same `dispatch_facts` rows the
    // attention pass reads; parsed without the pass's `check` so a row
    // the view does not need cannot empty the list on a strict check.
    let supervisor = store
        .dispatch_facts()
        .ok()
        .and_then(|raw| serde_json::from_value::<Vec<Facts>>(raw).ok())
        .and_then(|rows| {
            rows.into_iter()
                .find(|facts| facts.session_id == SUPERVISOR_SESSION)
        });
    // A failed turn read is a null value, exactly as `attention`'s match
    // sets `turn = Value::Null`; the screen fallback then has no turn time.
    let turn = store.latest_turn(SUPERVISOR_SESSION).unwrap_or(Value::Null);
    supervisor_owner_lines_from(&turn, supervisor.as_ref())
}

/// The selection [`supervisor_owner_lines`] makes from one turn value and
/// the supervisor's facts: the transcript tail's [`said`] when its bytes
/// can be read here, otherwise the judgement's screen tail
/// ([`screen_said`]) — the same `said.or_else(screen)` choice as
/// [`attention`], including not falling back when the transcript was read
/// but carried no owner line.
fn supervisor_owner_lines_from(turn: &Value, supervisor: Option<&Facts>) -> Vec<String> {
    supervisor_owner_lines_select(
        transcript_tail(turn).map(|bytes| said(&bytes)),
        turn,
        supervisor,
    )
}

/// The one selection both the `GET /api/attention` handler ([`attention`])
/// and the coord-view projection ([`supervisor_owner_lines_select`]) make
/// for the supervisor's `For the owner:` lines: the transcript tail's
/// [`Said`] when its bytes can be read here, otherwise the judgement's
/// screen tail ([`screen_said`]) from its last prompt. Precedence is
/// `transcript_said.or_else(screen)`: a readable transcript wins even when
/// it carried no owner line, so its empty list is returned unchanged and
/// the screen tail is never consulted. Every `for_owner` text is masked
/// with [`spawn_core::redact::redact`] in this single shared place, so
/// both `attention`'s `owner_notes`/[`owner_note`] JSON and the
/// coord-view words receive redacted strings; `at_ms` and `current` are
/// untouched, and `named_tasks`/[`review_ask`] still read task ids and
/// short commit prefixes (`task 612`, `deploy ffc9fe7`) because those are
/// not credential shapes (issue #433).
fn select_supervisor_said(
    transcript_said: Option<Said>,
    turn: &Value,
    supervisor: Option<&Facts>,
) -> Option<Said> {
    let mut selected =
        transcript_said.or_else(|| supervisor.and_then(|facts| screen_said(facts, Some(turn))));
    if let Some(said) = selected.as_mut() {
        for (words, _at_ms) in &mut said.for_owner {
            *words = spawn_core::redact::redact(words);
        }
    }
    selected
}

/// Pure projection behind [`supervisor_owner_lines_from`]: the shared
/// [`select_supervisor_said`] choice, including its one redaction pass,
/// mapped to the plain words the coordinator view folds into its context.
fn supervisor_owner_lines_select(
    transcript_said: Option<Said>,
    turn: &Value,
    supervisor: Option<&Facts>,
) -> Vec<String> {
    select_supervisor_said(transcript_said, turn, supervisor).map_or_else(Vec::new, |said| {
        said.for_owner
            .into_iter()
            .map(|(words, _at_ms)| words)
            .collect()
    })
}

/// The words of a line the supervisor wrote for the owner: one that starts
/// with [`FOR_OWNER`] and a colon, after any list marker, quote or emphasis
/// (`- **For the owner:** ...`). Empty for a heading over a list.
fn for_owner(line: &str) -> Option<&str> {
    let emphasis = |c: char| matches!(c, '*' | '_');
    let rest = line
        .trim_start_matches(|c: char| c.is_whitespace() || emphasis(c) || matches!(c, '-' | '>'))
        .strip_prefix(FOR_OWNER)?
        .trim_start_matches(emphasis)
        .strip_prefix(':')?;
    Some(
        rest.trim_start_matches(|c: char| c.is_whitespace() || emphasis(c))
            .trim_end_matches(|c: char| c.is_whitespace() || c == '*'),
    )
}

/// The lines a reply's `text` has for the owner, in its order: each inline
/// [`FOR_OWNER`] line's words, and each list item right under a heading (a
/// [`FOR_OWNER`] line with no words after it: `**For the owner:**`), up to
/// a blank line or a line that is no item ([`list_item`]). An indented line
/// that is no item goes on with the item above it (an item wrapped over two
/// lines is one line for the owner, S18). The heading itself is none, and a
/// list under any other heading is not the owner's (objective 070: 19 of
/// the supervisor's 217 owner blocks were headings over lists, and none of
/// their items reached Home).
fn owner_lines(text: &str) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut under_heading = false;
    // The last line pushed is this heading's item, so an indented line can
    // go on with it.
    let mut item_open = false;
    for line in text.lines() {
        if under_heading {
            if let Some(item) = list_item(line) {
                // An item that is itself an inline line keeps only its words.
                let words = for_owner(item)
                    .filter(|words| !words.is_empty())
                    .unwrap_or(item);
                item_open = !words.is_empty();
                if item_open {
                    lines.push(words.to_string());
                }
                continue;
            }
            if item_open
                && line.starts_with(char::is_whitespace)
                && !line.trim().is_empty()
                && let Some(last) = lines.last_mut()
            {
                last.push(' ');
                last.push_str(line.trim());
                continue;
            }
            under_heading = false;
            item_open = false;
        }
        match for_owner(line) {
            Some("") => under_heading = true,
            Some(words) => lines.push(words.to_string()),
            None => {}
        }
    }
    lines
}

/// A list item's words without its marker (`-`, `*`, `+`, `<n>.` or `<n>)`
/// and the space after it, after any indent), and without an emphasis that
/// wraps all of them (`- **Deploy main.**`; one that opens a label, as in
/// `- **Task 271:** restart it`, stays); `None` for a line that is no item,
/// a blank one included.
fn list_item(line: &str) -> Option<&str> {
    let rest = line.trim_start();
    let words = if let Some(words) = rest.strip_prefix(['-', '*', '+']) {
        words
    } else {
        let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        if digits == 0 {
            return None;
        }
        rest[digits..].strip_prefix(['.', ')'])?
    };
    if !words.starts_with(char::is_whitespace) {
        return None;
    }
    let words = words.trim();
    for wrapper in ["**", "__", "*", "_"] {
        if let Some(inner) = words
            .strip_prefix(wrapper)
            .and_then(|inner| inner.strip_suffix(wrapper))
            && !inner.is_empty()
            && !inner.contains(wrapper)
        {
            return Some(inner.trim());
        }
    }
    Some(words)
}

/// Whether a transcript's prompt line is a dispatcher digest
/// ([`dispatch::DIGEST_OPENING`]).
fn is_digest(line: &str) -> bool {
    let Ok(value) = serde_json::from_str::<Value>(line) else {
        return false;
    };
    let content = &value["message"]["content"];
    let text = content.as_str().or_else(|| {
        content
            .as_array()?
            .iter()
            .find_map(|block| block["text"].as_str())
    });
    text.is_some_and(|text| text.trim_start().starts_with(dispatch::DIGEST_OPENING))
}

/// A transcript line's `timestamp`, in epoch milliseconds.
fn line_time(line: &str) -> Option<i64> {
    let value = serde_json::from_str::<Value>(line).ok()?;
    crate::scorecard::time::parse_rfc3339(value["timestamp"].as_str()?)
}

#[cfg(test)]
mod tests {
    use super::{answer, asks, for_owner, owner_lines, owner_note, supervisor_owner_lines_from};
    use crate::deliver::Work;
    use crate::dispatch::{Facts, decide_with};
    use serde_json::{Value, json};
    use std::collections::BTreeMap;

    const NOW: i64 = 1_793_957_840_000;

    fn facts(row: &Value) -> Facts {
        serde_json::from_value(row.clone()).unwrap()
    }

    fn judged(state: &str, needs_human: f64, attention: bool, seq: u64) -> Value {
        json!({
            "state": state, "reason": null, "based_on_seq": seq, "confidence": 0.9,
            "judge": "jev", "ambiguity": "turn_stopped_idle", "needs_human": needs_human,
            "stuck": 0.1, "attention": attention,
            "evidence": {"screen_tail": "⏺ Should I stop objective_87 now?\n╭──╮\n│ > │"},
        })
    }

    fn row(session: &str, agent: &str, obs: &Value, at: i64) -> Value {
        json!({
            "session_id": session, "agent_id": agent, "live": true, "watched": true,
            "execution_id": format!("exec_{agent}"), "observation": obs,
            "observation_event_id": obs["based_on_seq"].as_i64().map(|s| s * 10),
            "observation_at_ms": at, "evidence_seq": obs["based_on_seq"],
            "turn_ended": true, "turn_seq": obs["based_on_seq"],
            "episode": 3, "open_command": false, "told": [],
        })
    }

    #[test]
    fn attention_view_pending_told_and_owner_lines_redaction_matrix() {
        let mut sup_obs = judged("BLOCKED", 0.87, false, 1351);
        sup_obs["human_question"] = json!("Should I stop `objective_87` now?");
        let mut sup = row(
            "session_supervisor",
            "agent_supervisor",
            &sup_obs,
            NOW - 60_000,
        );
        sup["told"] = json!(["session_worker_objective_90 resume-exec_agent_worker_objective_90"]);

        let mut lost = row(
            "session_worker_objective_90",
            "agent_worker_objective_90",
            &judged("UNKNOWN", 0.1, false, 4),
            NOW - 120_000,
        );
        lost["live"] = json!(false);
        lost["end_cause"] = json!("lost");
        lost["resumed_young"] = json!(1);

        let rows = vec![
            facts(&row(
                "session_worker_objective_87",
                "agent_worker_objective_87",
                &judged("BLOCKED", 0.9, true, 30),
                NOW - 120_000,
            )),
            facts(&lost),
            facts(&sup),
        ];
        let work = Work {
            tasks: serde_json::from_value(json!([{
                "id": 87, "mission_id": 4, "kind": "ephemeral",
                "agent_id": "agent_worker_objective_87", "session_id": "session_worker_objective_87",
                "brief": "b", "state": "delivered", "revisions": 0, "mission_text": "m",
            }])).unwrap(),
            ..Work::default()
        };
        let host = crate::disk::escalations(
            &[json!({
                "event_id": 7, "at_ms": NOW - 600_000, "label": "tmpdir", "path": "/var/tmp",
                "state": "low", "free_bytes": 5_u64 << 30, "warn_bytes": 20_u64 << 30, "floor_bytes": 2_u64 << 30,
            })],
            NOW,
        );

        let plan = decide_with(&rows, &work, &host, true, NOW, "spawn");
        let view = answer(
            &rows,
            &plan,
            &Value::Null,
            &Value::Null,
            &json!([]),
            &[],
            NOW,
        );
        assert_eq!(
            view["pending"].as_array().unwrap().len(),
            plan.pending.len()
        );
        assert!(asks(&facts(&sup)).is_some());

        let secret = "sk-ant-api03-1234567890abcdefghijklmnopqrstuvwxyzABCD";
        assert_eq!(
            for_owner("For the owner: deploy ready"),
            Some("deploy ready")
        );
        let lines = owner_lines(&format!(
            "For the owner: leak {secret}\nFor the owner: merge PR #788\n"
        ));
        assert!(!lines.is_empty());
        let note = owner_note(
            "Task #87 ready",
            Some(NOW),
            &BTreeMap::from([(87, "delivered".into())]),
        );
        assert_eq!(note["text"], "Task #87 ready");
        let sup_facts = facts(&sup);
        let sup_lines = supervisor_owner_lines_from(
            &json!({"screen_tail": format!("For the owner: secret={secret}\nFor the owner: ok")}),
            Some(&sup_facts),
        );
        assert!(sup_lines.iter().all(|l| !l.contains(secret)));
        let _ = crate::dispatch::job_items(&rows, NOW);
    }
}
