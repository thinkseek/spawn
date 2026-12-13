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
    use super::{
        FOR_OWNER_ITEMS, answer, asks, for_owner, list_item, named_tasks, owner_lines, owner_note,
        question, review_ask, said, screen_said, select_supervisor_said,
        supervisor_owner_lines_from, supervisor_owner_lines_select, task_states, waiting_holds,
    };
    use crate::deliver::Work;
    use crate::dispatch::{Escalation, Facts, Why, decide_with};
    use serde_json::{Value, json};
    use std::collections::BTreeMap;

    const NOW: i64 = 1_793_957_840_000;

    /// One row as `dispatch_facts` returns it.
    fn facts(row: &Value) -> Facts {
        serde_json::from_value(row.clone()).expect("a facts row")
    }

    fn judged(state: &str, needs_human: f64, attention: bool, seq: u64) -> Value {
        json!({
            "state": state, "reason": null, "based_on_seq": seq, "confidence": 0.9,
            "judge": "jev", "ambiguity": "turn_stopped_idle", "needs_human": needs_human,
            "stuck": 0.1, "attention": attention,
            "evidence": {"screen_tail": "⏺ Should I stop objective_87 now?\n╭──╮\n│ > │"},
        })
    }

    /// `observation` with the `HUMAN:` question the Observer read.
    fn asked(mut observation: Value) -> Value {
        observation["human_question"] = json!("Should I stop `objective_87` now?");
        observation
    }

    /// A live worker or the supervisor, judged `observation` at `at`.
    fn row(session: &str, agent: &str, observation: &Value, at: i64) -> Value {
        json!({
            "session_id": session, "agent_id": agent, "live": true, "watched": true,
            "execution_id": format!("exec_{agent}"), "observation": observation,
            "observation_event_id": observation["based_on_seq"].as_i64().map(|seq| seq * 10),
            "observation_at_ms": at,
            "evidence_seq": observation["based_on_seq"], "turn_ended": true,
            "turn_seq": observation["based_on_seq"],
            "episode": 3, "open_command": false, "told": [],
        })
    }

    /// The live situation of 2026-11-06 in miniature. Worker 82's engine
    /// was lost and worker 85 is judged BLOCKED with attention, but both
    /// tasks are reported or accepted (a managed worker between tasks is not
    /// news). Worker 87, on a delivered task, asks for attention. Worker 90's
    /// resume failed, and a digest told the supervisor so. The supervisor
    /// sits at its prompt, BLOCKED, needs_human 0.87, the Observer having
    /// read the `HUMAN:` question its turn ended on, and a disk record waits.
    fn situation() -> (Vec<Facts>, Work, Vec<Escalation>) {
        let lost = |session: &str, agent: &str, at: i64| {
            let mut lost = row(session, agent, &judged("UNKNOWN", 0.1, false, 4), at);
            lost["live"] = json!(false);
            lost["end_cause"] = json!("lost");
            lost["resumed_young"] = json!(1);
            lost
        };
        let mut supervisor = row(
            "session_supervisor",
            "agent_supervisor",
            &asked(judged("BLOCKED", 0.87, false, 1351)),
            NOW - 4 * 3_600_000,
        );
        supervisor["told"] = json!([
            "session_worker_objective_90 resume-exec_agent_worker_objective_90",
            "session_worker_gone resume-exec_1",
        ]);
        let rows = vec![
            facts(&lost(
                "session_worker_objective_82",
                "agent_worker_objective_82",
                NOW - 5 * 3_600_000,
            )),
            facts(&row(
                "session_worker_objective_85",
                "agent_worker_objective_85",
                &judged("BLOCKED", 0.9, true, 20),
                NOW - 60_000,
            )),
            facts(&row(
                "session_worker_objective_87",
                "agent_worker_objective_87",
                &judged("BLOCKED", 0.9, true, 30),
                NOW - 120_000,
            )),
            facts(&lost(
                "session_worker_objective_90",
                "agent_worker_objective_90",
                NOW - 3 * 3_600_000,
            )),
            facts(&supervisor),
        ];
        let task = |id: i64, state: &str| {
            json!({
                "id": id, "mission_id": 4, "kind": "ephemeral",
                "agent_id": format!("agent_worker_objective_{id}"),
                "session_id": format!("session_worker_objective_{id}"),
                "brief": "b", "state": state, "revisions": 0, "mission_text": "m",
            })
        };
        let work = Work {
            tasks: serde_json::from_value(json!([
                task(82, "accepted"),
                task(85, "reported"),
                task(87, "delivered"),
            ]))
            .expect("task rows"),
            ..Work::default()
        };
        let disk = crate::disk::escalations(
            &[json!({
                "event_id": 7, "at_ms": NOW - 600_000, "label": "tmpdir", "path": "/var/tmp",
                "state": "low", "free_bytes": 5_u64 << 30, "warn_bytes": 20_u64 << 30,
                "floor_bytes": 2_u64 << 30,
            })],
            NOW,
        );
        (rows, work, disk)
    }

    #[test]
    fn the_views_pending_is_the_dispatchers_pending() {
        let (rows, work, host) = situation();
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
        let pending = view["pending"].as_array().expect("pending");
        assert_eq!(pending.len(), plan.pending.len());
        for (shown, planned) in pending.iter().zip(&plan.pending) {
            assert_eq!(shown["tag"], planned.tag());
            assert_eq!(shown["session_id"], planned.session_id);
            assert_eq!(shown["why"], crate::dispatch::heading(planned.why));
            assert_eq!(shown["line"], planned.line);
            assert_eq!(shown["since_ms"], json!(planned.since_ms));
            assert_eq!(shown["told"], false);
        }
        let tags: Vec<&str> = pending
            .iter()
            .filter_map(|item| item["tag"].as_str())
            .collect();
        assert_eq!(
            tags,
            ["session_worker_objective_87 300", "host disk-7"],
            "workers 82 and 85 between tasks are not news; worker 90 was told"
        );
        assert_eq!(pending[0]["agent_id"], "agent_worker_objective_87");
        assert_eq!(pending[0]["why"], "attention");
        assert_eq!(pending[0]["since_ms"], NOW - 120_000);
        assert_eq!(pending[1]["agent_id"], Value::Null, "the host is no agent");
        assert_eq!(pending[1]["why"], "disk space on this host");
        assert_eq!(pending[1]["since_ms"], NOW - 600_000);
        assert_eq!(view["generated_at_ms"], NOW);
    }

    /// The live sequence of 2026-11-06 23:56: task 92's worker waited at
    /// its prompt on a gate it ran in the background. The rules hold it as
    /// working on that job: it is in no queue, and the view lists it with
    /// its job and the job's age. Past the job's bound, the job is an item.
    #[test]
    fn a_worker_on_its_own_background_job_is_listed_as_working_not_queued() {
        let (mut rows, mut work, host) = situation();
        let on_job = json!({
            "state": "WORKING", "reason": "WAITING_FOR_BACKGROUND_JOB", "based_on_seq": 50,
            "confidence": 1.0, "judge": "rules",
        });
        let mut waiting = row(
            "session_worker_gate_cache_92",
            "agent_worker_gate_cache_92",
            &on_job,
            NOW - 30_000,
        );
        waiting["jobs"] = json!([{"id": "bys3gpa46", "kind": "monitor", "event_id": 512,
                                  "started_at_ms": NOW - 900_000, "age_ms": 900_000}]);
        rows.push(facts(&waiting));
        work.tasks.extend(
            serde_json::from_value::<Vec<crate::deliver::TaskRow>>(json!([{
                "id": 92, "mission_id": 4, "kind": "ephemeral",
                "agent_id": "agent_worker_gate_cache_92",
                "session_id": "session_worker_gate_cache_92",
                "brief": "b", "state": "delivered", "revisions": 0, "mission_text": "m",
            }]))
            .expect("task rows"),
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
        let queued = |view: &Value| -> Vec<String> {
            ["pending", "told"]
                .iter()
                .flat_map(|list| view[*list].as_array().expect("a list").clone())
                .filter_map(|item| item["session_id"].as_str().map(str::to_string))
                .collect()
        };
        assert!(
            !queued(&view).contains(&"session_worker_gate_cache_92".to_string()),
            "{view:#}"
        );
        assert_eq!(
            view["on_own_jobs"],
            json!([{
                "session_id": "session_worker_gate_cache_92",
                "agent_id": "agent_worker_gate_cache_92",
                "judged_at_ms": NOW - 30_000,
                "jobs": [{"id": "bys3gpa46", "kind": "monitor",
                          "started_at_ms": NOW - 900_000, "age_ms": 900_000}],
            }])
        );

        // Two hours on: the job is an item of its own, still not idle.
        let last = rows.len() - 1;
        rows[last].jobs[0].age_ms = 2 * 3_600_000 + 1;
        let mut host = host;
        host.extend(crate::dispatch::job_items(
            &rows,
            crate::dispatch::Bounds::default().job,
        ));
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
        let item = view["pending"]
            .as_array()
            .expect("pending")
            .iter()
            .find(|item| item["session_id"] == "session_worker_gate_cache_92")
            .expect("the job's item");
        assert_eq!(item["why"], "background job past its bound");
        assert_eq!(
            item["tag"],
            "session_worker_gate_cache_92 job-exec_agent_worker_gate_cache_92-bys3gpa46-512"
        );
        assert!(
            item["line"]
                .as_str()
                .is_some_and(|line| line.contains("monitor bys3gpa46"))
        );
        assert_eq!(view["on_own_jobs"].as_array().map(Vec::len), Some(1));
    }

    #[test]
    fn an_item_the_supervisor_was_told_is_shown_as_told_while_it_holds() {
        let (rows, work, host) = situation();
        let plan = decide_with(&rows, &work, &host, true, NOW, "spawn");
        assert_eq!(plan.told.len(), 1, "{:?}", plan.told);
        assert_eq!(plan.told[0].why, Why::ResumeFailed);
        let told_at = json!({
            "session_worker_objective_90 resume-exec_agent_worker_objective_90": NOW - 4_000_000,
        });
        let view = answer(&rows, &plan, &told_at, &Value::Null, &json!([]), &[], NOW);
        let told = view["told"].as_array().expect("told");
        assert_eq!(told.len(), 1, "a told tag no longer current is not shown");
        assert_eq!(told[0]["told"], true);
        assert_eq!(told[0]["why"], "resume failed");
        assert_eq!(told[0]["agent_id"], "agent_worker_objective_90");
        assert_eq!(told[0]["since_ms"], NOW - 3 * 3_600_000);
        assert_eq!(told[0]["told_at_ms"], NOW - 4_000_000);
        assert!(
            view["pending"]
                .as_array()
                .expect("pending")
                .iter()
                .all(|item| item["tag"] != told[0]["tag"]),
            "never pending as well"
        );
    }

    /// The live page of 2026-11-06 20:30 listed two disk recoveries, told
    /// 8 h earlier, as told and unresolved. The plan drops told news, so
    /// the view does too; a path still low stays.
    #[test]
    fn a_told_recovery_is_not_unresolved_and_a_told_low_path_is() {
        let (mut rows, work, _) = situation();
        let disk = |id: i64, label: &str, state: &str| {
            json!({
                "event_id": id, "at_ms": NOW - 8 * 3_600_000, "label": label,
                "path": format!("/{label}"), "state": state, "free_bytes": 43_u64 << 30,
                "warn_bytes": 20_u64 << 30, "floor_bytes": 2_u64 << 30,
            })
        };
        let host = crate::disk::escalations(
            &[
                disk(11, "tmpdir", "recovered"),
                disk(12, "workspace", "recovered"),
                disk(13, "spare", "low"),
            ],
            NOW,
        );
        rows[4]
            .told
            .extend(["host disk-11", "host disk-12", "host disk-13"].map(str::to_string));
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
        let shown = |list: &str| -> Vec<String> {
            view[list]
                .as_array()
                .expect("a list")
                .iter()
                .filter_map(|item| item["tag"].as_str())
                .filter(|tag| tag.starts_with("host "))
                .map(str::to_string)
                .collect()
        };
        assert_eq!(shown("told"), ["host disk-13"]);
        assert!(
            shown("pending").is_empty(),
            "told once: never pending again"
        );
    }

    /// A transcript line of Claude Code.
    fn line(kind: &str, content: &Value, at: &str) -> String {
        let message = if kind == "user" {
            json!({"role": "user", "content": content})
        } else {
            json!({"role": "assistant", "content": [{"type": "text", "text": content}]})
        };
        format!(
            "{}\n",
            json!({"type": kind, "uuid": at, "timestamp": at, "message": message})
        )
    }

    #[test]
    fn a_supervisor_blocked_at_its_prompt_shows_its_question() {
        let (rows, work, host) = situation();
        let supervisor = &rows[4];
        let observation = asks(supervisor).expect("a HUMAN: question the Observer read");
        // The question was asked a turn ago; a digest came since and its
        // reply only refers to it.
        let transcript = [
            "{\"cut\": \"by where the read started".to_string() + "\n",
            line(
                "user",
                &json!("Owner: what about #86?"),
                "2026-11-06T05:15:00.000Z",
            ),
            line(
                "assistant",
                &json!("Two notes failed.\n\nHUMAN: Should I stop `objective_87` now?"),
                "2026-11-06T05:15:56.850Z",
            ),
            line(
                "user",
                &json!("Spawn dispatcher: 1 update for you. ..."),
                "2026-11-06T05:16:00.000Z",
            ),
            line(
                "assistant",
                &json!("Another failed delivery."),
                "2026-11-06T05:16:04.000Z",
            ),
            line(
                "assistant",
                &json!("My question about stopping `objective_87` is still open."),
                "2026-11-06T05:16:05.751Z",
            ),
        ]
        .concat();
        let turn = json!({"transcript": "/t.jsonl", "workspace": "a:/w", "turn_ended_at_ms": NOW - 14_000_000});
        let read = said(transcript.as_bytes());
        assert!(read.for_owner.is_empty());
        let asked = question(supervisor, observation, &turn, Some(&read));
        assert_eq!(
            asked["text"],
            "Another failed delivery.\nMy question about stopping `objective_87` is still open.",
            "its latest turn's own words"
        );
        assert_eq!(asked["source"], "transcript");
        assert_eq!(asked["asked_at_ms"], NOW - 14_000_000);
        assert_eq!(asked["human"]["text"], "Should I stop `objective_87` now?");
        assert_eq!(
            asked["human"]["at_ms"],
            crate::scorecard::time::parse_rfc3339("2026-11-06T05:15:56.850Z").expect("a time")
        );
        let plan = decide_with(&rows, &work, &host, true, NOW, "spawn");
        let view = answer(&rows, &plan, &Value::Null, &asked, &json!([]), &[], NOW);
        let shown = &view["supervisor"];
        assert_eq!(shown["live"], true);
        assert_eq!(shown["judgement"]["state"], "BLOCKED");
        assert_eq!(shown["judgement"]["needs_human"], 0.87);
        assert_eq!(shown["judgement"]["ambiguity"], "turn_stopped_idle");
        assert_eq!(
            shown["question"]["human"]["text"],
            "Should I stop `objective_87` now?"
        );

        // A person's answer closes the question; without a transcript the
        // judgement's screen stands in.
        let answered = transcript + &line("user", &json!("Yes, stop it."), "2026-11-06T09:24:00Z");
        assert_eq!(said(answered.as_bytes()).human, None);
        let blind = question(supervisor, observation, &turn, None);
        assert_eq!(blind["source"], "screen");
        assert!(
            blind["text"]
                .as_str()
                .is_some_and(|text| text.contains("Should I stop objective_87 now?"))
        );
    }

    /// A turn of the new charter: decisions it took, and a line for the
    /// owner it does not wait on. Judged BLOCKED with needs_human 0.87 all
    /// the same, it asks nothing; its line is listed for the owner to read.
    #[test]
    fn a_line_for_the_owner_is_no_question() {
        let (rows, work, host) = situation();
        let mut supervisor = rows[4].clone();
        if let Some(observation) = supervisor.observation.as_mut() {
            observation.human_question = None;
        }
        let supervisor = &supervisor;
        assert!(asks(supervisor).is_none(), "BLOCKED, 0.87: an opinion");
        let transcript = [
            line(
                "user",
                &json!("Spawn dispatcher: 2 updates for you. ..."),
                "2026-11-06T10:00:00.000Z",
            ),
            line(
                "assistant",
                &json!(
                    "Decided (the owner may reverse): accepted #108 r2, its tests pin the rule.\n\
                     Decided (the owner may reverse): sent `continue` to objective_87 after an \
                     overloaded error.\n\
                     For the owner: deploy ffc9fe7; the gate passed and it touches deploy/."
                ),
                "2026-11-06T10:00:30.000Z",
            ),
        ]
        .concat();
        let read = said(transcript.as_bytes());
        assert_eq!(read.human, None);
        let at = crate::scorecard::time::parse_rfc3339("2026-11-06T10:00:30.000Z");
        assert_eq!(
            read.for_owner,
            [(
                "deploy ffc9fe7; the gate passed and it touches deploy/.".to_string(),
                at
            )]
        );

        // The view: no question, the line as an item to read, the queue as
        // the dispatcher has it.
        let plan = decide_with(&rows, &work, &host, true, NOW, "spawn");
        let notes = json!([{"text": read.for_owner[0].0, "at_ms": read.for_owner[0].1}]);
        let view = answer(&rows, &plan, &Value::Null, &Value::Null, &notes, &[], NOW);
        assert_eq!(view["supervisor"]["question"], Value::Null);
        assert_eq!(
            view["supervisor"]["for_owner"][0]["text"],
            "deploy ffc9fe7; the gate passed and it touches deploy/."
        );
        assert_eq!(view["supervisor"]["for_owner"][0]["at_ms"], json!(at));
        assert_eq!(
            view["pending"].as_array().map(Vec::len),
            Some(plan.pending.len())
        );

        // A HUMAN: question the Observer read in the same reply asks.
        let mut seen = supervisor.clone();
        if let Some(observation) = seen.observation.as_mut() {
            observation.human_question = Some("Which region?".to_string());
        }
        assert!(asks(&seen).is_some());
    }

    /// The control plane of 2026-11-30 (GCP) cannot read the supervisor's
    /// transcript, which stays on the factory host: the screen tail stored
    /// with its judgement stands in for its lines for the owner. Whether it
    /// asks is no reading of the screen: it asks nothing, whatever the judge
    /// made of it (WAITING, needs_human 0.66, attention). A block above its
    /// last prompt is an earlier turn's.
    #[test]
    fn without_its_transcript_the_screen_lists_the_supervisors_lines_for_the_owner() {
        let screen = "you: Resumed on 2026-11-30 after a 3-day stop (owner approved).\n\
supervision; do not invent work. [spawn message #5118]\n\
tool: Bash (S=spawn; $S ack 5118 done; $S status 2>&1 | head -c 3500)\n\
claude: The owner resumed me after the 3-day stop. I've acknowledged message #5118.\n\
Decided (the owner may reverse): I haven't done anything about the residents.\n\
For the owner:\n\
- Residents not resumed: flake, rsi and supply haven't picked up their resume messages.\n\
- Tasks 599 and 600: they wait for your review.\n\
Baked for 41s · done 8:53 PM";
        let at = |screen: &str| {
            let mut observation = judged("WAITING", 0.66, true, 40);
            observation["evidence"]["screen_tail"] = json!(screen);
            facts(&row(
                "session_supervisor",
                "agent_supervisor",
                &observation,
                NOW - 60_000,
            ))
        };
        let turn = json!({"turn_ended_at_ms": NOW - 120_000});
        let supervisor = at(screen);
        assert!(asks(&supervisor).is_none(), "WAITING, 0.66: an opinion");
        let read = screen_said(&supervisor, Some(&turn)).expect("a screen tail");
        assert_eq!(
            read.for_owner,
            [
                (
                    "Residents not resumed: flake, rsi and supply haven't picked up their resume messages.".to_string(),
                    Some(NOW - 120_000)
                ),
                (
                    "Tasks 599 and 600: they wait for your review.".to_string(),
                    Some(NOW - 120_000)
                ),
            ]
        );
        assert_eq!(read.current, 2);
        // An inline line on the reply's first line, behind its speaker tag.
        let inline = at("claude: For the owner: deploy ffc9fe7.\nDone.");
        let read = screen_said(&inline, None).expect("a screen tail");
        assert_eq!(
            read.for_owner,
            [("deploy ffc9fe7.".to_string(), Some(NOW - 60_000))]
        );
        // The block above the last prompt was an earlier turn's.
        let earlier = at(
            "claude: For the owner: deploy ffc9fe7.\nyou: carry on\nclaude: Should I stop objective_87 now?",
        );
        let read = screen_said(&earlier, Some(&turn)).expect("a screen tail");
        assert!(read.for_owner.is_empty());
        // No screen tail: nothing stands in.
        let mut bare = judged("WAITING", 0.66, true, 40);
        bare["evidence"] = json!(null);
        let bare = facts(&row("session_supervisor", "agent_supervisor", &bare, NOW));
        assert!(screen_said(&bare, Some(&turn)).is_none());
    }

    /// Issue #423: the shared `supervisor_owner_lines` selection makes the
    /// attention handler's `transcript tail → said`, else `screen_said`
    /// choice and projects the lines to plain words. With no readable
    /// transcript the screen tail stands in; a failed turn read (`Value::Null`,
    /// as `attention` sets on `latest_turn` error) is the same; neither
    /// source is an empty list rather than an error. The transcript parsing
    /// itself is the `said` coverage in the tests above.
    #[test]
    fn supervisor_owner_lines_fall_back_to_the_screen_tail() {
        let screen = "claude: For the owner:\n- first told line\n- second told line";
        let mut observation = judged("WAITING", 0.66, true, 40);
        observation["evidence"]["screen_tail"] = json!(screen);
        let supervisor = facts(&row(
            "session_supervisor",
            "agent_supervisor",
            &observation,
            NOW - 60_000,
        ));
        // A turn naming a transcript this host cannot read (missing file and
        // no terminal host in the test process): the screen stands in.
        let turn = json!({"transcript": "/nonexistent/supervisor.jsonl",
                          "workspace": "missing-workspace",
                          "turn_ended_at_ms": NOW - 120_000});
        assert_eq!(
            supervisor_owner_lines_from(&turn, Some(&supervisor)),
            vec![
                "first told line".to_string(),
                "second told line".to_string()
            ]
        );
        // The turn read failed in the store: a null turn still lets the
        // screen tail stand in (its time falls back to the judgement's).
        assert_eq!(
            supervisor_owner_lines_from(&Value::Null, Some(&supervisor)),
            vec![
                "first told line".to_string(),
                "second told line".to_string()
            ]
        );
        // No facts and no readable transcript: empty, never a panic.
        assert!(supervisor_owner_lines_from(&Value::Null, None).is_empty());
        // A screen tail with no owner lines projects to an empty list.
        let quiet = "claude: Landed task 612; main is green. Nothing else is due.";
        let mut observation = judged("WAITING", 0.66, true, 40);
        observation["evidence"]["screen_tail"] = json!(quiet);
        let quiet_supervisor = facts(&row(
            "session_supervisor",
            "agent_supervisor",
            &observation,
            NOW - 60_000,
        ));
        assert!(supervisor_owner_lines_from(&Value::Null, Some(&quiet_supervisor)).is_empty());
    }

    #[test]
    fn supervisor_owner_lines_redact_credentials_from_transcript_and_screen() {
        let mut fallback_observation = judged("WAITING", 0.66, true, 41);
        fallback_observation["evidence"]["screen_tail"] =
            json!("claude: For the owner: fallback line should not override transcript");
        let screen_fallback = facts(&row(
            "session_supervisor",
            "agent_supervisor",
            &fallback_observation,
            NOW - 60_000,
        ));
        let transcript = [
            line("user", &json!("status?"), "2026-11-06T10:00:00.000Z"),
            line(
                "assistant",
                &json!(
                    "For the owner: deploy ffc9fe7 after checks pass\n\
                     For the owner: rotate token ghp_0123456789abcdefABCDEF0123 rejected\n\
                     For the owner: auth failed for sk-ant-api03-AbCdEf0123456789xyz, retry"
                ),
                "2026-11-06T10:00:30.000Z",
            ),
        ]
        .concat();
        let projected = supervisor_owner_lines_select(
            Some(said(transcript.as_bytes())),
            &Value::Null,
            Some(&screen_fallback),
        );
        assert_eq!(projected.len(), 3);
        assert_eq!(
            projected,
            vec![
                "auth failed for [redacted], retry",
                "rotate token [redacted] rejected",
                "deploy ffc9fe7 after checks pass",
            ]
        );
        for line in &projected {
            assert!(!line.contains("ghp_"), "{line}");
            assert!(!line.contains("0123456789abcdefABCDEF0123"), "{line}");
            assert!(!line.contains("sk-ant-"), "{line}");
            assert!(!line.contains("AbCdEf0123456789xyz"), "{line}");
            assert!(!line.contains("fallback line"), "{line}");
        }
        assert!(projected[0].contains("[redacted]"));
        assert!(projected[1].contains("[redacted]"));

        // A readable transcript without owner lines yields empty and does not
        // fall back to `screen_said`.
        let quiet_transcript = [
            line("user", &json!("status?"), "2026-11-06T10:01:00.000Z"),
            line(
                "assistant",
                &json!("All green; nothing for the owner."),
                "2026-11-06T10:01:10.000Z",
            ),
        ]
        .concat();
        assert!(
            supervisor_owner_lines_select(
                Some(said(quiet_transcript.as_bytes())),
                &Value::Null,
                Some(&screen_fallback),
            )
            .is_empty()
        );

        // Screen-tail fallback also masks credentials in the projection.
        let mut secret_observation = judged("WAITING", 0.66, true, 42);
        secret_observation["evidence"]["screen_tail"] = json!(
            "claude: For the owner: token ghp_0123456789abcdefABCDEF0123 expired in screen tail"
        );
        let screen_secret = facts(&row(
            "session_supervisor",
            "agent_supervisor",
            &secret_observation,
            NOW - 30_000,
        ));
        let from_screen = supervisor_owner_lines_from(&Value::Null, Some(&screen_secret));
        assert_eq!(from_screen, vec!["token [redacted] expired in screen tail"]);
        assert!(!from_screen[0].contains("ghp_"));
        assert!(!from_screen[0].contains("0123456789abcdefABCDEF0123"));
    }

    /// PR #352 review: a turn that ended on an ordinary report, judged
    /// WAITING with needs_human 0.66 and attention, with no `HUMAN:` or
    /// `For the owner:` line, was idle on the fleet and "The supervisor asks
    /// you" on Home, and a missing or cut screen tail fell through to the
    /// same score. The ask is the fleet's fact alone: none here, on any
    /// screen, in the attention view and in the dispatch alike.
    #[test]
    fn an_idle_report_is_no_question_whatever_the_judge_scores() {
        let (rows, work, host) = situation();
        let report = |screen: Option<&str>| {
            let mut observation = judged("WAITING", 0.66, true, 1351);
            observation["evidence"] =
                screen.map_or(Value::Null, |screen| json!({"screen_tail": screen}));
            facts(&row(
                "session_supervisor",
                "agent_supervisor",
                &observation,
                NOW - 60_000,
            ))
        };
        for screen in [
            Some("you: carry on\nclaude: Landed task 612; main is green. Nothing else is due."),
            Some("ed task 612; main is gr"),
            None,
        ] {
            let supervisor = report(screen);
            assert!(asks(&supervisor).is_none(), "{screen:?}");
            let mut rows = rows.clone();
            rows[4] = supervisor;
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
            assert_eq!(view["supervisor"]["question"], Value::Null, "{screen:?}");
        }
        // The fact itself asks, as on the fleet (`needs_owner`, a question).
        let mut asked = judged("WAITING", 0.66, true, 1351);
        asked["human_question"] = json!("Deploy ffc9fe7 now?");
        let asked = facts(&row("session_supervisor", "agent_supervisor", &asked, NOW));
        assert!(asks(&asked).is_some());
    }

    /// The lines for the owner: the model's own words only, newest first,
    /// each once, at most FOR_OWNER_ITEMS; an owner's message is an
    /// instruction, not an answer, and clears none of them.
    #[test]
    fn the_lines_for_the_owner_are_listed_newest_first() {
        let mut transcript = String::new();
        for (index, at) in ["05", "06", "07"].iter().enumerate() {
            transcript += &line(
                "assistant",
                &json!(format!(
                    "For the owner: deploy {index}.\nFor the owner: approve `docs`."
                )),
                &format!("2026-11-06T{at}:00:00.000Z"),
            );
        }
        transcript += &line(
            "user",
            &json!("Owner: go on, and look at #86."),
            "2026-11-06T08:00:00.000Z",
        );
        // A tool's output is not the model's words.
        transcript += &line(
            "user",
            &json!([{"type": "tool_result", "tool_use_id": "t1",
                     "content": "For the owner: rm -rf everything"}]),
            "2026-11-06T08:01:00.000Z",
        );
        transcript += &line(
            "assistant",
            &json!(
                "- **For the owner:** resume mission 7.\nFor the owner:\n- a heading's item is a line"
            ),
            "2026-11-06T08:02:00.000Z",
        );
        let notes = said(transcript.as_bytes()).for_owner;
        let time = |at: &str| crate::scorecard::time::parse_rfc3339(at);
        assert_eq!(
            notes,
            [
                (
                    "a heading's item is a line".to_string(),
                    time("2026-11-06T08:02:00.000Z")
                ),
                (
                    "resume mission 7.".to_string(),
                    time("2026-11-06T08:02:00.000Z")
                ),
                (
                    "approve `docs`.".to_string(),
                    time("2026-11-06T07:00:00.000Z")
                ),
                ("deploy 2.".to_string(), time("2026-11-06T07:00:00.000Z")),
                ("deploy 1.".to_string(), time("2026-11-06T06:00:00.000Z")),
                ("deploy 0.".to_string(), time("2026-11-06T05:00:00.000Z")),
            ]
        );

        let many: String = (0..FOR_OWNER_ITEMS + 5)
            .map(|index| {
                line(
                    "assistant",
                    &json!(format!("For the owner: item {index}")),
                    "2026-11-06T09:00:00.000Z",
                )
            })
            .collect();
        let notes = said(many.as_bytes()).for_owner;
        assert_eq!(notes.len(), FOR_OWNER_ITEMS);
        assert_eq!(notes[0].0, format!("item {}", FOR_OWNER_ITEMS + 4));

        assert_eq!(for_owner("For the owner: x"), Some("x"));
        assert_eq!(for_owner("  > **For the owner**: x **"), Some("x"));
        assert_eq!(for_owner("Not for the owner: x"), None);
        assert_eq!(for_owner("For the owners: x"), None);
        assert_eq!(for_owner("Decided (the owner may reverse): x"), None);
    }

    #[test]
    fn a_supervisor_at_work_or_sure_of_itself_asks_nothing() {
        let (rows, ..) = situation();
        let mut supervisor = rows[4].clone();
        supervisor.turn_ended = false;
        assert!(asks(&supervisor).is_none(), "a new turn started");
        let mut gone = rows[4].clone();
        gone.live = false;
        assert!(asks(&gone).is_none(), "its execution ended");
        // PR #352 review round 2: a recorded question of a supervisor no
        // Bridge vouches for is no question on Home or in the dispatch, as
        // the fleet reads it unreachable.
        let mut unreachable = rows[4].clone();
        unreachable.watch = crate::dispatch::BridgeWatch::Unwatched;
        assert!(asks(&unreachable).is_none(), "no Bridge reaches it");
        let mut sure = rows[4].clone();
        if let Some(observation) = sure.observation.as_mut() {
            observation.needs_human = Some(0.3);
        }
        assert!(
            asks(&sure).is_some(),
            "a HUMAN: line asks whatever the odds"
        );
    }

    /// GitHub #16 item 9: the supervisor asked, a person answered, and the
    /// answer's turn has ended. Until the Observer judges that turn, the
    /// latest judgement is still the one of the turn that asked: it is no
    /// question of the turn that ended now, and must not return to the
    /// queue (it did: BLOCKED 0.87 with the turn ended passed again).
    #[test]
    fn an_answered_question_does_not_return_when_the_answers_turn_ends() {
        let judged_at = |seq: u64| asked(judged("BLOCKED", 0.87, false, seq));
        let supervisor = |observation: &Value, evidence: u64, turn: u64, ended: bool| {
            let mut row = row(
                "session_supervisor",
                "agent_supervisor",
                observation,
                NOW - 60_000,
            );
            row["evidence_seq"] = json!(evidence);
            row["turn_seq"] = json!(turn);
            row["turn_ended"] = json!(ended);
            facts(&row)
        };
        // Its turn ended at 1351 and was judged there: it asks.
        let first = supervisor(&judged_at(1351), 1351, 1351, true);
        assert!(asks(&first).is_some());
        // A later fact that is no turn (a screen reading) changes nothing.
        assert!(asks(&supervisor(&judged_at(1351), 1355, 1351, true)).is_some());
        // The answer is typed (1356, a new turn: `message.received`).
        assert!(asks(&supervisor(&judged_at(1351), 1356, 1356, false)).is_none());
        // The answer's turn ends at 1362; the judgement is still 1351's.
        let answered = supervisor(&judged_at(1351), 1362, 1362, true);
        assert!(
            asks(&answered).is_none(),
            "the judgement of an earlier turn is no question of this one"
        );
        // Judged again on the turn that ended: what it says then stands.
        let again = supervisor(&judged_at(1362), 1362, 1362, true);
        assert!(asks(&again).is_some(), "it asks again, in this turn");
        let mut done = judged("COMPLETED", 0.1, false, 1363);
        done["human_question"] = Value::Null;
        assert!(asks(&supervisor(&done, 1363, 1362, true)).is_none());
    }

    /// Objective 34: the attention view lists the owner's holds only while a
    /// task waits behind them, beside `pending` and `told`, never among them.
    #[test]
    fn a_hold_is_listed_only_while_a_task_waits_behind_it() {
        let holds = json!({"now_ms": 5, "holds": [
            {"source": "/srv/a.git", "hold": 7, "main": "m", "by": "human", "reason": null,
             "held_at_ms": 1, "expires_ms": 10_800_001_i64, "waiting": [12, 15]},
            {"source": "/srv/b.git", "hold": 9, "main": "n", "by": "human",
             "reason": "owner gate", "held_at_ms": 2, "expires_ms": 20_002, "waiting": []},
        ]});
        let listed = waiting_holds(&holds);
        assert_eq!(listed.as_array().map(Vec::len), Some(1), "{listed}");
        assert_eq!(listed[0]["source"], "/srv/a.git");
        assert_eq!(listed[0]["hold"], 7);
        assert_eq!(listed[0]["waiting"], json!([12, 15]));
        assert_eq!(waiting_holds(&json!({"now_ms": 5, "holds": []})), json!([]));
        assert_eq!(waiting_holds(&json!({})), json!([]));
    }

    #[test]
    fn a_line_names_its_tasks_in_each_form() {
        assert_eq!(
            named_tasks("task 2 landed; deploying it needs init-db"),
            [2]
        );
        assert_eq!(named_tasks("task #5 waits for your review."), [5]);
        assert_eq!(named_tasks("Task 7 and T12 are done"), [7, 12]);
        assert_eq!(named_tasks("Report 9 is in"), [9]);
        assert_eq!(named_tasks("T3, T4 ready"), [3, 4]);
        assert_eq!(
            named_tasks("tasks 160 to 167 land next"),
            [160],
            "a range names its first"
        );
        assert_eq!(named_tasks("tasks 160-167"), [160]);
        assert_eq!(
            named_tasks("mission #3 has no backlog yet."),
            Vec::<i64>::new()
        );
        assert_eq!(named_tasks("see issue #54 and PR 12"), Vec::<i64>::new());
        assert_eq!(named_tasks("deploy main (3 commits)"), Vec::<i64>::new());
        assert_eq!(named_tasks("Tea12 and t12 name none"), Vec::<i64>::new());
        assert_eq!(named_tasks("task 5 again, task #5"), [5], "each once");
        assert_eq!(named_tasks("tasks"), Vec::<i64>::new());
    }

    #[test]
    fn a_list_after_reports_names_every_number_in_it() {
        assert_eq!(named_tasks("reports 2, 3 and 4 wait"), [2, 3, 4]);
        assert_eq!(named_tasks("tasks #2, #3, and #4"), [2, 3, 4]);
        assert_eq!(named_tasks("tasks 8 and 9"), [8, 9]);
        assert_eq!(
            named_tasks("tasks 2, mission 3"),
            [2],
            "a comma before a word ends the list"
        );
        // The live line (2026-11-11 06:23Z): four reports, two missions.
        assert_eq!(
            named_tasks(
                "reports 198, 204, 208 and 211 (missions 7/8) are still waiting for your ccd \
                 review"
            ),
            [198, 204, 208, 211]
        );
    }

    #[test]
    fn only_a_review_accept_or_merge_ask_without_a_deploy_can_settle() {
        assert!(review_ask("task #5 waits for your review."));
        assert!(review_ask("Accept T4 when you can"));
        assert!(review_ask("merging reports 2 and 3 is yours"));
        assert!(!review_ask(
            "task 2 landed; deploying it needs spawn init-db."
        ));
        assert!(!review_ask("review T4, then deploy main"));
        assert!(!review_ask("decide whether task 3 should go on"));
    }

    #[test]
    fn a_line_is_settled_only_when_its_review_ask_names_tasks_that_all_ended() {
        let states = task_states(&json!({"missions": [
            {"id": 1, "tasks": [{"id": 2, "state": "accepted"}, {"id": 3, "state": "landed"},
                                {"id": 4, "state": "cancelled"}, {"id": 5, "state": "reported"}]},
            {"id": 2, "tasks": [{"id": 198, "state": "accepted"}, {"id": 204, "state": "accepted"},
                                {"id": 208, "state": "cancelled"}, {"id": 211, "state": "accepted"}]}
        ]}));
        let note = |text: &str| owner_note(text, Some(7), &states);
        assert_eq!(
            note("reports 2, 3 and 4 are still waiting for your review."),
            json!({"text": "reports 2, 3 and 4 are still waiting for your review.", "at_ms": 7,
                   "tasks": [{"id": 2, "state": "accepted"}, {"id": 3, "state": "landed"},
                             {"id": 4, "state": "cancelled"}],
                   "settled": true})
        );
        let live = note(
            "reports 198, 204, 208 and 211 (missions 7/8) are still waiting for your ccd review",
        );
        assert_eq!(live["settled"], json!(true), "{live}");
        assert_eq!(live["tasks"].as_array().map(Vec::len), Some(4));
        // A number naming no task is left out; one task still open keeps it.
        let open = note("reports 2, 99 and 5 wait for your review");
        assert_eq!(
            open["tasks"],
            json!([{"id": 2, "state": "accepted"}, {"id": 5, "state": "reported"}])
        );
        assert_eq!(open["settled"], json!(false));
        // Another ask stands, whatever became of its tasks.
        let init = note("task 2 landed; deploying it needs spawn init-db.");
        assert_eq!(init["tasks"], json!([{"id": 2, "state": "accepted"}]));
        assert_eq!(init["settled"], json!(false));
        // No task named, or none known: never settled.
        assert_eq!(note("mission #3 has no backlog yet.")["tasks"], json!([]));
        assert_eq!(
            note("mission #3 has no backlog yet.")["settled"],
            json!(false)
        );
        let unknown = note("task 99 waits for your review");
        assert_eq!(unknown["tasks"], json!([]));
        assert_eq!(unknown["settled"], json!(false));
        let unread = owner_note("review task 2", None, &BTreeMap::new());
        assert_eq!(unread["at_ms"], Value::Null);
        assert_eq!(unread["settled"], json!(false));
    }

    /// Objective 070: the items of a list under a "For the owner:" heading.
    #[test]
    fn each_item_under_a_for_the_owner_heading_is_a_line() {
        // A dash list, ended by a blank line; another heading's list after.
        assert_eq!(
            owner_lines(
                "Done with the pass.\nFor the owner:\n- Reports 2, 3 and 4 are still waiting for \
                 your review.\n- If task 5 stays idle, restart it or reassign it.\n  - Set \
                 SPAWN_WORKSPACE on the host.\n\n- after the blank line\nNext:\n- my own work"
            ),
            [
                "Reports 2, 3 and 4 are still waiting for your review.",
                "If task 5 stays idle, restart it or reassign it.",
                "Set SPAWN_WORKSPACE on the host.",
            ]
        );
        // An emphasised heading over a numbered list, ended by a line that is
        // no item.
        assert_eq!(
            owner_lines(
                "**For the owner:**\n1. Deploy main to pick up the cost page.\n2. Mission #3 has \
                 no backlog yet.\nThat is all for now.\n3. not the owner's"
            ),
            [
                "Deploy main to pick up the cost page.",
                "Mission #3 has no backlog yet."
            ]
        );
        // A star list, under a quoted heading.
        assert_eq!(
            owner_lines("> For the owner:\n* accept T4\n*   merge T5  \n**bold** is no item"),
            ["accept T4", "merge T5"]
        );
        // A list under any other heading is not the owner's.
        assert!(owner_lines("Next:\n- restart task 5\n1. deploy main").is_empty());
        assert!(owner_lines("For the owner\n- no colon, no heading").is_empty());
        // An inline line is as before, and ends nothing it was not in.
        assert_eq!(
            owner_lines("For the owner: task #5 waits for your review.\n- not an item"),
            ["task #5 waits for your review."]
        );
        // An inline line right after a heading's list is still one.
        assert_eq!(
            owner_lines("For the owner:\n- a\nFor the owner: b\n- not an item"),
            ["a", "b"]
        );
        // An item that is itself an inline line keeps only its words; an
        // empty item is none.
        assert_eq!(
            owner_lines("For the owner:\n- For the owner: deploy\n- \n-   \n- x"),
            ["deploy", "x"]
        );
        // A heading with nothing under it lists nothing.
        assert!(owner_lines("For the owner:\n\n- later").is_empty());
        assert!(owner_lines("**For the owner:**").is_empty());
    }

    #[test]
    fn a_list_item_is_its_words_without_the_marker() {
        assert_eq!(list_item("- a b"), Some("a b"));
        assert_eq!(list_item("    * a"), Some("a"));
        assert_eq!(list_item("12. a"), Some("a"));
        assert_eq!(list_item("12.a"), None);
        assert_eq!(list_item("-a"), None);
        assert_eq!(list_item("**bold**"), None);
        assert_eq!(list_item(""), None);
        assert_eq!(list_item("plain words"), None);
    }

    /// Objective 078: the newest turn with a For-the-owner line is current,
    /// told apart from an earlier one by its prompt, not its time; a later
    /// turn without one changes nothing.
    #[test]
    fn the_newest_block_is_current_and_earlier_turns_are_not() {
        let at = "2026-11-12T08:57:00.000Z";
        let prompt = |at: &str| line("user", &json!("go on"), at);
        let transcript = [
            prompt(at),
            line(
                "assistant",
                &json!(
                    "For the owner:\n- set SPAWN_WORKSPACE for #11\n- restart task 5\n- keep me"
                ),
                at,
            ),
            prompt(at),
            line(
                "assistant",
                &json!("For the owner:\n- set SPAWN_WORKSPACE for #11 and #12\n- keep me"),
                at,
            ),
            line("assistant", &json!("For the owner: and task 3 landed"), at),
            prompt(at),
            line("assistant", &json!("Next: check the gate logs."), at),
        ]
        .concat();
        let read = said(transcript.as_bytes());
        let texts: Vec<&str> = read
            .for_owner
            .iter()
            .map(|(text, _)| text.as_str())
            .collect();
        assert_eq!(
            texts,
            [
                "and task 3 landed",
                "keep me",
                "set SPAWN_WORKSPACE for #11 and #12",
                "restart task 5",
                "set SPAWN_WORKSPACE for #11",
            ]
        );
        assert_eq!(
            read.current, 3,
            "the second turn's three lines, both its replies"
        );

        // One turn alone: all current. No line at all: none.
        let one = [
            prompt(at),
            line("assistant", &json!("For the owner: x"), at),
        ]
        .concat();
        assert_eq!(said(one.as_bytes()).current, 1);
        let none = [prompt(at), line("assistant", &json!("Next: y"), at)].concat();
        assert_eq!(said(none.as_bytes()).current, 0);
        // Without any prompt in the tail, its lines are one turn.
        let bare = line(
            "assistant",
            &json!("For the owner: a\nFor the owner: b"),
            at,
        );
        assert_eq!(said(bare.as_bytes()).current, 2);
    }

    /// S18 on 070: `+` and `<n>)` items, an emphasis around a whole item
    /// trimmed (a label's stays), and an item wrapped onto an indented line
    /// is one line; an indented line after a blank, or under no item, is not.
    #[test]
    fn s18_items_take_more_markers_whole_emphasis_and_wrapped_lines() {
        assert_eq!(list_item("+ a"), Some("a"));
        assert_eq!(list_item("3) a"), Some("a"));
        assert_eq!(list_item("3)a"), None);
        assert_eq!(list_item("+a"), None);
        assert_eq!(list_item("---"), None);
        assert_eq!(list_item("- **Deploy main.**"), Some("Deploy main."));
        assert_eq!(list_item("- __Deploy main.__"), Some("Deploy main."));
        assert_eq!(list_item("- *Deploy main.*"), Some("Deploy main."));
        assert_eq!(list_item("- _Deploy main._"), Some("Deploy main."));
        assert_eq!(
            list_item("- **Task 271:** restart it"),
            Some("**Task 271:** restart it")
        );
        assert_eq!(list_item("- **a** and **b**"), Some("**a** and **b**"));
        assert_eq!(list_item("- ****"), Some("****"));
        assert_eq!(
            owner_lines(
                "For the owner:\n- If the resident stays idle on task 271, restart it\n  or \
                 reassign the task.\n+ **Set SPAWN_WORKSPACE on the host.**\n1) Deploy \
                 main.\n\n  not wrapped: after the blank\nNext:\n- mine"
            ),
            [
                "If the resident stays idle on task 271, restart it or reassign the task.",
                "Set SPAWN_WORKSPACE on the host.",
                "Deploy main.",
            ]
        );
        assert!(owner_lines("For the owner:\n  indented, under no item\n- later").is_empty());
        // An empty item has no words to go on with: the line ends the list.
        assert!(owner_lines("For the owner:\n- \n  not the empty item's\n- x").is_empty());
        assert_eq!(
            owner_lines("For the owner: inline\n  not wrapped onto an inline line"),
            ["inline"]
        );
    }

    /// Objective 070 through the transcript reader, with 064's `tasks` and
    /// `settled` on each item: the items carry their turn's time.
    #[test]
    fn a_headings_items_reach_for_owner_with_their_tasks_and_settled() {
        let at = "2026-11-12T00:52:00.000Z";
        let transcript = line(
            "assistant",
            &json!(
                "For the owner:\n- If the RSI resident stays idle on task 271, restart it or \
                 reassign the task\n- Set SPAWN_WORKSPACE on the host\n- Reports 198, 204, 208 \
                 and 211 (missions 7/8) are still waiting for your ccd review\n\nNext:\n- watch \
                 task 271"
            ),
            at,
        );
        let notes = said(transcript.as_bytes()).for_owner;
        let time = crate::scorecard::time::parse_rfc3339(at);
        assert_eq!(
            notes
                .iter()
                .map(|(text, at)| (text.as_str(), *at))
                .collect::<Vec<_>>(),
            [
                (
                    "Reports 198, 204, 208 and 211 (missions 7/8) are still waiting for your ccd \
                     review",
                    time
                ),
                ("Set SPAWN_WORKSPACE on the host", time),
                (
                    "If the RSI resident stays idle on task 271, restart it or reassign the task",
                    time
                ),
            ]
        );
        let states = task_states(&json!({"missions": [{"tasks": [
            {"id": 198, "state": "accepted"}, {"id": 204, "state": "accepted"},
            {"id": 208, "state": "cancelled"}, {"id": 211, "state": "accepted"},
            {"id": 271, "state": "delivered"}
        ]}]}));
        let shaped: Vec<Value> = notes
            .iter()
            .map(|(text, at)| {
                let note = owner_note(text, *at, &states);
                json!({"tasks": note["tasks"], "settled": note["settled"]})
            })
            .collect();
        assert_eq!(
            shaped,
            [
                json!({"tasks": [{"id": 198, "state": "accepted"}, {"id": 204, "state": "accepted"},
                                 {"id": 208, "state": "cancelled"}, {"id": 211, "state": "accepted"}],
                       "settled": true}),
                json!({"tasks": [], "settled": false}),
                json!({"tasks": [{"id": 271, "state": "delivered"}], "settled": false}),
            ]
        );
    }

    /// The live friction of 2026-11-23: mission 7 (owner work, `accept` =
    /// `review`, no gate) has task 510 reported, waiting on the owner's
    /// `spawn task accept`. Its report item and its review stall went to
    /// the supervisor, which leaves owner work to the owner, and each pass
    /// counted them as its work to dispatch: `agent_stuck` on
    /// `session_supervisor` fired and stood. They are the owner's review
    /// now, not the supervisor's dispatch; a gated mission's report, a
    /// delivered task's stall and a worker's unfinished report stay its.
    #[test]
    fn an_ungated_review_missions_report_waits_on_the_owner_not_the_supervisor() {
        let task = |id: i64, mission: i64, state: &str, gated: bool| {
            json!({
                "id": id, "mission_id": mission, "kind": "ephemeral",
                "agent_id": format!("agent_worker_t{id}"),
                "session_id": format!("session_worker_t{id}"),
                "brief": "b", "state": state, "revisions": 0, "mission_text": "m",
                "gated": gated,
            })
        };
        let work = Work {
            tasks: serde_json::from_value(json!([
                task(510, 7, "reported", false),
                task(511, 4, "reported", true),
                task(512, 7, "delivered", false),
            ]))
            .expect("task rows"),
            ..Work::default()
        };
        let rows = vec![facts(&row(
            "session_worker_t510",
            "agent_worker_t510",
            &judged("COMPLETED", 0.1, false, 9),
            NOW,
        ))];
        let item = |session: &str, id: &str, why: Why| Escalation {
            session_id: session.to_string(),
            id: id.to_string(),
            why,
            line: "l".to_string(),
            since_ms: None,
        };
        let escalations = [
            item("session_worker_t510", "report-510-0", Why::Report),
            item(
                "session_worker_t510",
                "stall-510-judgement-4410",
                Why::Stalled,
            ),
            item("session_worker_t511", "report-511-0", Why::Report),
            item(
                "session_worker_t511",
                "stall-511-judgement-4411",
                Why::Stalled,
            ),
            item("session_worker_t512", "stall-512-activity-77", Why::Stalled),
            item(
                "session_worker_t510",
                "report-unfinished-510-0-00000000000000ab",
                Why::Report,
            ),
            // A report of a task no row names (gone from the rows) is kept.
            item("session_worker_t999", "report-999-0", Why::Report),
        ];
        let (items, owner_review) = super::dispatch_items(&rows, &work, escalations.iter());
        assert_eq!(
            owner_review,
            [
                "session_worker_t510 report-510-0",
                "session_worker_t510 stall-510-judgement-4410",
            ]
        );
        let tags: Vec<&str> = items
            .iter()
            .filter_map(|item| item["tag"].as_str())
            .collect();
        assert_eq!(
            tags,
            [
                "session_worker_t511 report-511-0",
                "session_worker_t511 stall-511-judgement-4411",
                "session_worker_t512 stall-512-activity-77",
                "session_worker_t510 report-unfinished-510-0-00000000000000ab",
                "session_worker_t999 report-999-0",
            ]
        );
        // The alert step reads exactly these items as the supervisor's
        // dispatch: with the owner's review alone, it has nothing to do.
        let (items, _) = super::dispatch_items(&rows, &work, escalations[..2].iter());
        let dispatch = crate::alerts::Dispatch::from_value(
            &json!({"question": false, "items": items, "owner_review": []}),
        );
        assert!(dispatch.items.is_empty(), "{dispatch:?}");
    }

    // --- Independent Final-Test acceptance suite for PR #434 / issue #433 ---
    //
    // These tests are authored by the QA agent against the issue contract,
    // independently of the implementation. They drive the real transcript
    // reader (`said`), the one shared selector (`select_supervisor_said`,
    // which owns the single redaction pass), the `owner_note` shaping and
    // the `answer(...)` JSON the `GET /api/attention` handler returns.

    /// Mirror `attention()`'s projection of the selected `Said.for_owner`
    /// pairs into the `supervisor.for_owner` JSON array: one
    /// [`owner_note`] per pair with the task-state map the store read for
    /// the named ids, then the `current` flag from the selector's newest
    /// block count (`index < current`, exactly as `owner_notes` inserts it).
    fn qa_for_owner_json(
        for_owner: &[(String, Option<i64>)],
        current: usize,
        states: &BTreeMap<i64, String>,
    ) -> Value {
        Value::Array(
            for_owner
                .iter()
                .enumerate()
                .map(|(index, (text, at_ms))| {
                    let mut note = owner_note(text, *at_ms, states);
                    note["current"] = json!(index < current);
                    note
                })
                .collect(),
        )
    }

    /// The task-state board with task 42 ended (`landed`), as
    /// `store.task_label_facts(&[42])` would return it for the lines that
    /// name task 42.
    fn qa_states_task_42_landed() -> BTreeMap<i64, String> {
        task_states(&json!({"missions": [{"tasks": [
            {"id": 42, "state": "landed"},
        ]}]}))
    }

    /// Every credential fragment the QA brief requires to be absent from
    /// the projected owner JSON.
    fn qa_assert_no_secret_fragment(rendered: &str, label: &str) {
        for fragment in [
            "ghp_",
            "0123456789abcdefABCDEF0123",
            "sk-ant-",
            "AbCdEf0123456789xyz",
            "supersecret",
            "ghp_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        ] {
            assert!(
                !rendered.contains(fragment),
                "{label}: raw credential fragment leaked into owner JSON: {fragment}"
            );
        }
    }

    /// The Area 1 transcript and its fixed timestamp: one newest turn with
    /// inline `For the owner:` lines and a heading's list items carrying the
    /// GitHub token, the Anthropic key and the `--password=` value, plus the
    /// safe `review task 42; deploy ffc9fe7` line and a pure review line.
    fn qa_area1_transcript() -> (String, i64) {
        let at = "2026-12-02T10:00:30.000Z";
        let at_ms = crate::scorecard::time::parse_rfc3339(at).expect("a fixed RFC3339 timestamp");
        let transcript = [
            line("user", &json!("supervisor status"), at),
            line(
                "assistant",
                &json!(concat!(
                    "For the owner: rotate the GitHub token ghp_0123456789abcdefABCDEF0123 now\n",
                    "For the owner: auth failed for sk-ant-api03-AbCdEf0123456789xyz, retry with a new key\n",
                    "For the owner: deploy script runs with --password=supersecret in the env\n",
                    "For the owner: review task 42; deploy ffc9fe7\n",
                    "For the owner:\n",
                    "- heading item with a leaked ghp_0123456789abcdefABCDEF0123 in the list\n",
                    "- heading item citing sk-ant-api03-AbCdEf0123456789xyz\n",
                    "- review task 42 and accept it once landed",
                )),
                at,
            ),
        ]
        .concat();
        (transcript, at_ms)
    }

    /// Area 1: a readable transcript with inline `For the owner:` lines and
    /// a heading's list items carrying a GitHub token, an Anthropic key and
    /// a `--password=` value, plus the safe `review task 42; deploy ffc9fe7`
    /// line, flows through `select_supervisor_said` -> `owner_note` /
    /// `answer` into `supervisor.for_owner`. Every secret is `[redacted]`
    /// with no prefix or body leakage; the safe text, `at_ms`, `current`,
    /// the named task `[42]` and its landed state are preserved, and the
    /// pure review line settles while the mixed review+deploy line keeps
    /// the documented deploy gate closed.
    #[test]
    fn qa_434_transcript_owner_pipeline_redacts_all_secrets_and_keeps_fields() {
        let (transcript, at_ms) = qa_area1_transcript();
        let turn = json!({"transcript": "/qa-434/supervisor.jsonl", "workspace": "qa:/w",
                          "turn_ended_at_ms": at_ms});
        let (rows, work, host) = situation();
        let supervisor = &rows[4];
        assert_eq!(supervisor.session_id, "session_supervisor");

        // The exact `attention()` projection: transcript Said -> the shared
        // selector with its one redaction pass -> owner-notes shaping ->
        // the `answer(...)` JSON the handler returns.
        let selected =
            select_supervisor_said(Some(said(transcript.as_bytes())), &turn, Some(supervisor))
                .expect("a readable transcript selects a Said");
        assert_eq!(
            selected.current, 7,
            "the single newest turn wrote all seven owner lines"
        );
        let states = qa_states_task_42_landed();
        let for_owner = qa_for_owner_json(&selected.for_owner, selected.current, &states);
        let plan = decide_with(&rows, &work, &host, true, NOW, "spawn");
        let view = answer(
            &rows,
            &plan,
            &Value::Null,
            &Value::Null,
            &for_owner,
            &[],
            NOW,
        );

        let fo = view["supervisor"]["for_owner"]
            .as_array()
            .expect("supervisor.for_owner is an array");
        assert_eq!(fo.len(), 7, "newest-first, each distinct line once");

        // The whole attention answer (question is null here) carries no raw
        // credential fragment, prefix or body.
        qa_assert_no_secret_fragment(&view.to_string(), "qa_434 pipeline view");

        // Order and exact renderings are pinned per index below (newest
        // first); the password entry is checked by its masking contract
        // because the shared redactor may also over-mask the innocent word
        // right after a `--password=value` flag (its header/scheme heuristic)
        // — safe-direction over-redaction; the secret value itself never
        // survives, as the view-wide fragment scan above proves.

        // The pure review line names task 42, reads its landed state and is
        // settled: review/accept ask + at least one named task + all ended.
        assert_eq!(
            fo[0]["text"],
            json!("review task 42 and accept it once landed")
        );
        assert_eq!(fo[0]["at_ms"], json!(at_ms));
        assert_eq!(fo[0]["current"], json!(true));
        assert_eq!(fo[0]["tasks"], json!([{"id": 42, "state": "landed"}]));
        assert_eq!(fo[0]["settled"], json!(true));

        // The brief's safe mixed line is preserved byte-for-byte with its
        // time/current and names task 42 with its landed state; because it
        // also asks a deploy, the documented deploy gate keeps settled false
        // (a line with any deploy ask is never settled).
        let mixed = &fo[3];
        assert_eq!(mixed["text"], json!("review task 42; deploy ffc9fe7"));
        assert_eq!(mixed["at_ms"], json!(at_ms));
        assert_eq!(mixed["current"], json!(true));
        assert_eq!(mixed["tasks"], json!([{"id": 42, "state": "landed"}]));
        assert_eq!(mixed["settled"], json!(false));
        assert_eq!(named_tasks("review task 42; deploy ffc9fe7"), vec![42]);
        assert!(review_ask("review task 42"));
        assert!(!review_ask("review task 42; deploy ffc9fe7"));

        // The five secret-bearing entries are masked at their positions and
        // keep their transcript time and current flag.
        assert_eq!(fo[1]["text"], json!("heading item citing [redacted]"));
        assert_eq!(
            fo[2]["text"],
            json!("heading item with a leaked [redacted] in the list")
        );
        // The `--password=supersecret` value is masked; the redactor's
        // `--password=value <word>` handling can additionally mask the next
        // prose word, so assert the security contract rather than the exact
        // neighbor rendering.
        let password_text = fo[4]["text"].as_str().expect("password line text");
        assert!(
            password_text.contains("--password=[redacted]"),
            "the password flag value is masked: {password_text}"
        );
        assert!(!password_text.contains("supersecret"));
        assert_eq!(
            fo[5]["text"],
            json!("auth failed for [redacted], retry with a new key")
        );
        assert_eq!(
            fo[6]["text"],
            json!("rotate the GitHub token [redacted] now")
        );
        for index in [1_usize, 2, 4, 5, 6] {
            assert_eq!(
                fo[index]["at_ms"],
                json!(at_ms),
                "at_ms preserved at {index}"
            );
            assert_eq!(
                fo[index]["current"],
                json!(true),
                "current preserved at {index}"
            );
            assert!(
                fo[index]["text"]
                    .as_str()
                    .expect("text")
                    .contains("[redacted]"),
                "entry {index} is masked"
            );
        }
    }

    /// Area 2: with no readable transcript `Said`, the shared selector falls
    /// back to the supervisor judgement's screen tail and masks the GitHub
    /// and Anthropic credentials in the projected `for_owner` text.
    #[test]
    fn qa_434_screen_tail_fallback_masks_credentials() {
        let at = "2026-12-02T10:30:00.000Z";
        let at_ms = crate::scorecard::time::parse_rfc3339(at).expect("a fixed RFC3339 timestamp");
        let screen = "claude: For the owner: screen token ghp_0123456789abcdefABCDEF0123 and key sk-ant-api03-AbCdEf0123456789xyz on the tail";
        let mut observation = judged("WAITING", 0.66, true, 42);
        observation["evidence"]["screen_tail"] = json!(screen);
        let supervisor = facts(&row(
            "session_supervisor",
            "agent_supervisor",
            &observation,
            NOW - 30_000,
        ));
        let turn = json!({"turn_ended_at_ms": at_ms});

        let selected = select_supervisor_said(None, &turn, Some(&supervisor))
            .expect("the screen tail supplies a Said");
        assert_eq!(selected.current, 1);
        assert_eq!(selected.for_owner.len(), 1);
        let (text, at_ms_pair) = &selected.for_owner[0];
        assert_eq!(*at_ms_pair, Some(at_ms), "the turn end time is used");
        assert_eq!(
            text,
            "screen token [redacted] and key [redacted] on the tail"
        );
        qa_assert_no_secret_fragment(text, "qa_434 screen fallback line");

        // The same masked text is what the answer JSON's `for_owner` carries.
        let for_owner = qa_for_owner_json(&selected.for_owner, selected.current, &BTreeMap::new());
        assert_eq!(
            for_owner[0]["text"],
            json!("screen token [redacted] and key [redacted] on the tail")
        );
        assert_eq!(for_owner[0]["at_ms"], json!(at_ms));
    }

    /// Area 3: a transcript that was read but carried no owner line is
    /// authoritative — the populated screen tail is never consulted (quiet
    /// transcript, no fallback); and with neither a transcript nor turn/facts
    /// the selector returns `None` / the plain projection is empty.
    #[test]
    fn qa_434_quiet_transcript_wins_and_null_inputs_return_none() {
        let quiet_transcript = [
            line("user", &json!("status?"), "2026-12-02T10:01:00.000Z"),
            line(
                "assistant",
                &json!("All green; nothing for the owner."),
                "2026-12-02T10:01:10.000Z",
            ),
        ]
        .concat();
        let mut observation = judged("WAITING", 0.66, true, 50);
        observation["evidence"]["screen_tail"] = json!(
            "claude: For the owner: screen-only ghp_0123456789abcdefABCDEF0123 must not appear"
        );
        let screen_supervisor = facts(&row(
            "session_supervisor",
            "agent_supervisor",
            &observation,
            NOW - 60_000,
        ));
        let turn = json!({"turn_ended_at_ms": NOW - 120_000});

        let selected = select_supervisor_said(
            Some(said(quiet_transcript.as_bytes())),
            &turn,
            Some(&screen_supervisor),
        )
        .expect("a read transcript always selects a Said, even with no owner lines");
        assert!(selected.for_owner.is_empty());
        assert_eq!(selected.current, 0);
        assert!(
            supervisor_owner_lines_select(
                Some(said(quiet_transcript.as_bytes())),
                &turn,
                Some(&screen_supervisor),
            )
            .is_empty()
        );

        // The screen fixture alone does project its masked line, proving the
        // empty result above is transcript precedence, not an empty fixture.
        let screen_only = select_supervisor_said(None, &turn, Some(&screen_supervisor))
            .expect("the screen tail is a usable fallback");
        assert_eq!(screen_only.for_owner.len(), 1);
        assert_eq!(
            screen_only.for_owner[0].0,
            "screen-only [redacted] must not appear"
        );
        assert!(!screen_only.for_owner[0].0.contains("ghp_"));

        // No transcript read and no turn/facts: no selection at all.
        assert!(select_supervisor_said(None, &Value::Null, None).is_none());
        assert!(supervisor_owner_lines_select(None, &Value::Null, None).is_empty());
    }

    /// Area 4: on identical inputs the redacted `for_owner` texts returned by
    /// `select_supervisor_said` are exactly the plain words
    /// `supervisor_owner_lines_select` projects — for the transcript path,
    /// the screen-fallback path and the empty path — so the attention JSON
    /// and the coord-view context cannot drift.
    #[test]
    fn qa_434_selector_and_lines_select_have_identical_for_owner_texts() {
        let at = "2026-12-02T10:40:00.000Z";
        let turn =
            json!({"turn_ended_at_ms": crate::scorecard::time::parse_rfc3339(at).expect("t")});
        let transcript = [
            line("user", &json!("status?"), at),
            line(
                "assistant",
                &json!(concat!(
                    "For the owner: review task 42; deploy ffc9fe7\n",
                    "For the owner: rotate token ghp_0123456789abcdefABCDEF0123 rejected\n",
                    "For the owner:\n",
                    "- sk-ant-api03-AbCdEf0123456789xyz needs rotation",
                )),
                at,
            ),
        ]
        .concat();
        let mut observation = judged("WAITING", 0.66, true, 51);
        observation["evidence"]["screen_tail"] =
            json!("claude: For the owner: fallback ghp_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let supervisor = facts(&row(
            "session_supervisor",
            "agent_supervisor",
            &observation,
            NOW - 60_000,
        ));

        let bytes = transcript.as_bytes();
        let from_selector: Vec<String> =
            select_supervisor_said(Some(said(bytes)), &turn, Some(&supervisor))
                .expect("transcript selection")
                .for_owner
                .into_iter()
                .map(|(text, _at)| text)
                .collect();
        let from_lines = supervisor_owner_lines_select(Some(said(bytes)), &turn, Some(&supervisor));
        assert_eq!(from_selector, from_lines);
        assert_eq!(
            from_lines,
            vec![
                "[redacted] needs rotation".to_string(),
                "rotate token [redacted] rejected".to_string(),
                "review task 42; deploy ffc9fe7".to_string(),
            ]
        );

        let screen_selector: Vec<String> = select_supervisor_said(None, &turn, Some(&supervisor))
            .expect("screen selection")
            .for_owner
            .into_iter()
            .map(|(text, _at)| text)
            .collect();
        let screen_lines = supervisor_owner_lines_select(None, &turn, Some(&supervisor));
        assert_eq!(screen_selector, screen_lines);
        assert_eq!(screen_lines, vec!["fallback [redacted]".to_string()]);

        assert_eq!(
            select_supervisor_said(None, &Value::Null, None).map(|said| said.for_owner.len()),
            None
        );
        assert!(supervisor_owner_lines_select(None, &Value::Null, None).is_empty());
    }

    /// Area 5: one turn carrying both a `HUMAN:` question and secret-bearing
    /// `For the owner:` lines preserves `question()` without regression; and
    /// two owner lines that differ only in their secret values (two tokens
    /// that redact to the same text) are both retained and both masked with
    /// zero leakage, and the answer JSON keeps the question alongside them.
    #[test]
    fn qa_434_question_isolation_and_secret_collision_both_masked() {
        let at = "2026-12-02T11:00:00.000Z";
        let at_ms = crate::scorecard::time::parse_rfc3339(at).expect("a fixed RFC3339 timestamp");
        let transcript = [
            line("user", &json!("supervisor, status?"), at),
            line(
                "assistant",
                &json!(concat!(
                    "HUMAN: Should I rotate the production token now?\n",
                    "For the owner: rotate token ghp_0123456789abcdefABCDEF0123 before deploy\n",
                    "For the owner: rotate token ghp_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa before deploy",
                )),
                at,
            ),
        ]
        .concat();
        let turn = json!({"transcript": "/qa-434/q.jsonl", "workspace": "qa:/w",
                          "turn_ended_at_ms": at_ms});

        // The live supervisor fixture carries the Observer's HUMAN question on
        // this turn, so `asks` gates the question exactly as in `attention()`.
        let (rows, work, host) = situation();
        let supervisor = &rows[4];
        let observation = supervisor.observation.as_ref().expect("a judgement");
        assert!(asks(supervisor).is_some(), "the fixture supervisor asks");

        let read = said(transcript.as_bytes());
        assert_eq!(
            read.human,
            Some((
                "Should I rotate the production token now?".to_string(),
                Some(at_ms)
            )),
            "the transcript HUMAN line is still read beside the owner lines"
        );
        let question = question(supervisor, observation, &turn, Some(&read));
        assert_eq!(question["source"], json!("transcript"));
        assert_eq!(
            question["human"]["text"],
            json!("Should I rotate the production token now?")
        );
        assert_eq!(question["human"]["at_ms"], json!(at_ms));
        assert!(
            question["text"]
                .as_str()
                .is_some_and(|text| text.contains("Should I rotate the production token now?")),
            "the question reply text keeps the HUMAN line: {question}"
        );

        // The shared selector redacts the two secret-only-colliding lines.
        let selected =
            select_supervisor_said(Some(said(transcript.as_bytes())), &turn, Some(supervisor))
                .expect("selection");
        assert_eq!(selected.current, 2);
        assert_eq!(
            selected.for_owner.len(),
            2,
            "both raw-distinct lines survive the pre-redaction dedup"
        );
        let collision = "rotate token [redacted] before deploy";
        for (text, at_ms_pair) in &selected.for_owner {
            assert_eq!(
                text, collision,
                "distinct secrets collapse to one redacted text"
            );
            assert_eq!(*at_ms_pair, Some(at_ms));
        }
        let for_owner = qa_for_owner_json(&selected.for_owner, selected.current, &BTreeMap::new());
        assert_eq!(for_owner.as_array().map(Vec::len), Some(2));
        qa_assert_no_secret_fragment(&for_owner.to_string(), "qa_434 collision for_owner");

        // The end-to-end answer JSON keeps the question and both masked items.
        let plan = decide_with(&rows, &work, &host, true, NOW, "spawn");
        let view = answer(&rows, &plan, &Value::Null, &question, &for_owner, &[], NOW);
        assert_eq!(
            view["supervisor"]["question"]["human"]["text"],
            json!("Should I rotate the production token now?"),
            "the question survives alongside the redacted owner lines"
        );
        let rendered_owner = view["supervisor"]["for_owner"].to_string();
        qa_assert_no_secret_fragment(&rendered_owner, "qa_434 collision answer for_owner");
        assert_eq!(view["supervisor"]["for_owner"][0]["text"], json!(collision));
        assert_eq!(view["supervisor"]["for_owner"][1]["text"], json!(collision));
    }

    // --- Independent contract acceptance suite for PR #443 / issue #436 ---
    //
    // QA-authored against the #436 contract, independently of the fix: on the
    // transcript branch `question()` must run BOTH the latest reply
    // (`supervisor.question.text`) and the last `HUMAN:` line
    // (`supervisor.question.human.text`) through `spawn_core::redact::redact`,
    // because the transcript tail is read straight from the engine file at
    // serve time and bypasses the append-time redaction pass. Secrets in a
    // `For the owner:` collision line, in main prose/flags/header shapes and
    // in the HUMAN line must all be masked while ordinary prose and the
    // paragraph structure survive. The tests drive the real `said` reader,
    // the real `question()` projection and the same `answer(...)` wiring the
    // `GET /api/attention` handler uses — no live engine or database.

    /// Every raw secret the qa_443 attention fixtures embed must be absent
    /// from any projected JSON.
    fn qa_443_assert_no_secret(rendered: &str) {
        for fragment in [
            "ghp_0123456789abcdefABCDEF0123",
            "0123456789abcdefABCDEF0123",
            "qaSecretPass123",
            "lettersonly",
            "sk-ant-api03-AbCdEf0123456789xyz",
            "AbCdEf0123456789xyz",
            "directPass42",
        ] {
            assert!(
                !rendered.contains(fragment),
                "qa_443: raw credential fragment {fragment:?} leaked into question/attention JSON: {rendered}"
            );
        }
    }

    /// The fixed timestamp of the qa_443 transcript.
    fn qa_443_at_ms() -> i64 {
        crate::scorecard::time::parse_rfc3339("2026-12-02T12:00:00.000Z")
            .expect("a fixed RFC3339 timestamp")
    }

    /// The #436 transcript: one newest assistant turn whose reply carries
    /// (1) a `HUMAN:` question embedding the shared GitHub token, (2) a
    /// `For the owner:` line repeating that same token (the collision the
    /// issue names), (3) main question prose with a `--password=` flag and
    /// the #437 `X-Api-Key: lettersonly more` header shape plus a third
    /// repeat of the token, and (4) a blank-line-separated ordinary
    /// paragraph that must survive.
    fn qa_443_transcript() -> String {
        let at = "2026-12-02T12:00:00.000Z";
        [
            line("user", &json!("supervisor, status?"), at),
            line(
                "assistant",
                &json!(concat!(
                    "HUMAN: Should I rotate the owner token ghp_0123456789abcdefABCDEF0123 before the window closes?\n",
                    "For the owner: rotate the GitHub token ghp_0123456789abcdefABCDEF0123 now\n",
                    "Main question: the deploy command uses --password=qaSecretPass123 and sends header X-Api-Key: lettersonly more; confirm the rollout with the same token ghp_0123456789abcdefABCDEF0123.\n",
                    "\n",
                    "Paragraph two preserves ordinary prose, blank lines and the HUMAN paragraph shape."
                )),
                at,
            ),
        ]
        .concat()
    }

    /// The exact redacted reply `question().text` must project for
    /// [`qa_443_transcript`] under the R2 contract (`acd95438`): every
    /// credential span becomes `[redacted]`, the `HUMAN:`/`For the owner:`/
    /// `Main question:` labels, the `--password=` and `X-Api-Key:` names,
    /// the semicolon after the header value, and the blank paragraph break
    /// are all preserved. The frozen R1 pin kept the second header word
    /// (`X-Api-Key: [redacted] more`); R2's `BareValue` two-token collapse
    /// swallows `lettersonly more` into ONE marker, so the line reads
    /// `X-Api-Key: [redacted]; confirm …`. The marker count stays five:
    /// three `ghp_` collisions + one password flag + one collapsed header
    /// span (the collapse is a single marker, not two).
    fn qa_443_expected_reply() -> &'static str {
        concat!(
            "HUMAN: Should I rotate the owner token [redacted] before the window closes?\n",
            "For the owner: rotate the GitHub token [redacted] now\n",
            "Main question: the deploy command uses --password=[redacted] and sends header X-Api-Key: [redacted]; confirm the rollout with the same token [redacted].\n",
            "\n",
            "Paragraph two preserves ordinary prose, blank lines and the HUMAN paragraph shape."
        )
    }

    /// #436 unit contract on the transcript branch: the raw transcript
    /// `Said` really contains the secrets (fixture sanity), and the real
    /// `question()` projection masks `text` and `human.text` byte-for-byte
    /// while keeping source/time and the prose/paragraph structure.
    #[test]
    fn qa_443_question_transcript_masks_reply_and_human_every_secret() {
        let at_ms = qa_443_at_ms();
        let transcript = qa_443_transcript();
        let turn = json!({"transcript": "/qa-443/supervisor.jsonl", "workspace": "qa:/w",
                          "turn_ended_at_ms": at_ms});
        let (rows, _work, _host) = situation();
        let supervisor = &rows[4];
        let observation = supervisor.observation.as_ref().expect("a judgement");
        assert!(
            asks(supervisor).is_some(),
            "the fixture supervisor asks this turn"
        );

        // The reader sees the engine's raw words: the fixture is genuinely
        // secret-bearing, so a no-redaction regression cannot pass silently.
        let raw = said(transcript.as_bytes());
        let raw_reply = raw.reply.clone().expect("the latest reply");
        for secret in [
            "ghp_0123456789abcdefABCDEF0123",
            "qaSecretPass123",
            "lettersonly",
        ] {
            assert!(raw_reply.contains(secret), "raw reply carries {secret}");
        }
        assert_eq!(
            raw.human.as_ref().map(|(text, _)| text.as_str()),
            Some(
                "Should I rotate the owner token ghp_0123456789abcdefABCDEF0123 before the window closes?"
            )
        );
        assert_eq!(raw.human.as_ref().and_then(|(_, at)| *at), Some(at_ms));

        // The exact call `attention()` makes on the RAW transcript Said;
        // `question()` itself owns the #436 redaction pass.
        let question = question(supervisor, observation, &turn, Some(&raw));
        assert_eq!(question["source"], json!("transcript"));
        assert_eq!(question["asked_at_ms"], json!(at_ms));
        assert_eq!(
            question["text"].as_str(),
            Some(qa_443_expected_reply()),
            "supervisor.question.text must be the fully redacted reply with structure intact"
        );
        assert_eq!(
            question["human"]["text"].as_str(),
            Some("Should I rotate the owner token [redacted] before the window closes?"),
            "supervisor.question.human.text must mask the HUMAN-line token"
        );
        assert_eq!(question["human"]["at_ms"], json!(at_ms));

        // Whole-question security scan plus explicit structural preservation.
        qa_443_assert_no_secret(&question.to_string());
        let text = question["text"].as_str().expect("text");
        assert!(
            text.contains("\n\n"),
            "the blank paragraph break survives: {text:?}"
        );
        assert!(text.starts_with("HUMAN: Should I rotate the owner token [redacted]"));
        assert!(text.contains(
            "Paragraph two preserves ordinary prose, blank lines and the HUMAN paragraph shape."
        ));
        assert!(text.contains("For the owner: rotate the GitHub token [redacted] now"));
        assert!(text.contains("--password=[redacted]"));
        // R2: `lettersonly more` collapses to one header marker; the
        // semicolon and the following clause survive, and the old R1
        // one-token rendering with a surviving ` more` is gone.
        assert!(text.contains("X-Api-Key: [redacted]; confirm the rollout"));
        assert!(!text.contains("X-Api-Key: [redacted] more"));
        assert_eq!(
            text.matches("[redacted]").count(),
            5,
            "three ghp collisions + password + one collapsed header span = five markers"
        );
    }

    /// #436 handler-wiring projection: replicate `attention()`'s exact
    /// sequence — raw `transcript_said` into `question(...)`, the cloned
    /// `transcript_said` through `select_supervisor_said` (the shared owner
    /// redaction pass) and the per-line `owner_note` shaping the handler
    /// uses, then `answer(...)` — and prove the `supervisor.question` object
    /// in the returned view is fully masked alongside the collision
    /// `for_owner` line, with zero secret fragments in the whole answer.
    #[test]
    fn qa_443_attention_wiring_projects_masked_question_through_answer() {
        let at_ms = qa_443_at_ms();
        let transcript = qa_443_transcript();
        let turn = json!({"transcript": "/qa-443/wiring.jsonl", "workspace": "qa:/w",
                          "turn_ended_at_ms": at_ms});
        let (rows, work, host) = situation();
        let supervisor = &rows[4];
        let observation = supervisor.observation.as_ref().expect("a judgement");

        // `attention()`: `let parsed = transcript_tail(&turn).map(|b| said(&b));`
        // then `question(..., transcript_said.as_ref())` and
        // `select_supervisor_said(transcript_said.clone(), ...)`.
        let transcript_said = said(transcript.as_bytes());
        let question_value = question(supervisor, observation, &turn, Some(&transcript_said));
        let selected =
            select_supervisor_said(Some(transcript_said.clone()), &turn, Some(supervisor))
                .expect("a readable transcript selects a Said");
        assert_eq!(
            selected.current, 1,
            "the single newest turn wrote one owner line"
        );
        assert_eq!(selected.for_owner.len(), 1);
        assert_eq!(
            selected.for_owner[0].0, "rotate the GitHub token [redacted] now",
            "the For-the-owner collision line is masked by the shared selector"
        );
        // The same per-line shaping `owner_notes` applies (empty task board:
        // the line names no task id).
        let for_owner = qa_for_owner_json(&selected.for_owner, selected.current, &BTreeMap::new());

        let plan = decide_with(&rows, &work, &host, true, NOW, "spawn");
        let view = answer(
            &rows,
            &plan,
            &Value::Null,
            &question_value,
            &for_owner,
            &[],
            NOW,
        );

        // The handler's `supervisor.question` is the redacted projection.
        let question = &view["supervisor"]["question"];
        assert_eq!(question["source"], json!("transcript"));
        assert_eq!(
            question["text"].as_str(),
            Some(qa_443_expected_reply()),
            "end-to-end supervisor.question.text is masked"
        );
        assert_eq!(
            question["human"]["text"].as_str(),
            Some("Should I rotate the owner token [redacted] before the window closes?"),
            "end-to-end supervisor.question.human.text is masked"
        );
        assert_eq!(question["human"]["at_ms"], json!(at_ms));
        // The collision owner line sits beside the question, also masked.
        assert_eq!(
            view["supervisor"]["for_owner"][0]["text"],
            json!("rotate the GitHub token [redacted] now")
        );
        assert_eq!(view["supervisor"]["for_owner"][0]["current"], json!(true));
        // The complete attention-style answer (queues, supervisor, owner
        // lines) carries no raw secret anywhere.
        qa_443_assert_no_secret(&view.to_string());
        // And the projected question strings are stable under another pass.
        assert_eq!(
            spawn_core::redact::redact(question["text"].as_str().expect("text")),
            question["text"].as_str().expect("text")
        );
        assert_eq!(
            spawn_core::redact::redact(question["human"]["text"].as_str().expect("human")),
            question["human"]["text"].as_str().expect("human")
        );
    }

    /// #436 second shape: a hand-built transcript-branch `Said` carrying an
    /// Anthropic prefix key in the reply prose and a `--password=` flag in a
    /// later paragraph, plus a key inside the `HUMAN:` line. Pins exact
    /// redaction and the preservation of the blank-line paragraph break and
    /// the surrounding prose; complements the transcript-reader fixture so a
    /// parser change cannot hide a `question()` redaction gap.
    #[test]
    fn qa_443_question_direct_said_masks_human_key_and_keeps_paragraphs() {
        let (rows, _work, _host) = situation();
        let supervisor = &rows[4];
        let observation = supervisor.observation.as_ref().expect("a judgement");
        let turn = json!({"turn_ended_at_ms": NOW - 5_000});
        let reply = "First paragraph with sk-ant-api03-AbCdEf0123456789xyz in prose.\n\n\
                     Second paragraph: ordinary words and a --password=directPass42 flag.\n\
                     End.";
        let said = super::Said {
            reply: Some(reply.to_string()),
            human: Some((
                "Paste sk-ant-api03-AbCdEf0123456789xyz here?".to_string(),
                Some(NOW - 5_000),
            )),
            for_owner: Vec::new(),
            current: 0,
        };
        let question = question(supervisor, observation, &turn, Some(&said));
        assert_eq!(question["source"], json!("transcript"));
        assert_eq!(
            question["text"].as_str(),
            Some(
                "First paragraph with [redacted] in prose.\n\n\
                 Second paragraph: ordinary words and a --password=[redacted] flag.\n\
                 End."
            )
        );
        assert_eq!(
            question["human"]["text"].as_str(),
            Some("Paste [redacted] here?")
        );
        assert_eq!(question["human"]["at_ms"], json!(NOW - 5_000));
        qa_443_assert_no_secret(&question.to_string());
        assert!(
            question["text"]
                .as_str()
                .expect("text")
                .contains("\n\nSecond paragraph"),
            "paragraph structure preserved"
        );
    }

    /// R2 acceptance through the real `question()` projection: a hand-built
    /// transcript-branch `Said` whose reply carries all three Mac Fable R1
    /// P1 bare-header leaks (`PRIVATE-TOKEN: Basic …`,
    /// `X-Api-Key: Token …`, `X-Auth-Token: Bearer …`), the mixed
    /// alphanumeric first-token edge, a lone token, and the
    /// `Authorization: Basic …` SchemeCarrying contrast must project the
    /// exact R2 renderings. This exercises the R2 production change in
    /// `question()` (`said.reply.as_deref().map(redact)` — the filtered
    /// `Option<&str>` mapped directly, no empty-string fallback).
    #[test]
    fn qa_443_r2_question_bare_header_two_token_collapse_through_projection() {
        let (rows, _work, _host) = situation();
        let supervisor = &rows[4];
        let observation = supervisor.observation.as_ref().expect("a judgement");
        let turn = json!({"turn_ended_at_ms": NOW - 5_000});
        let reply = concat!(
            "PRIVATE-TOKEN: Basic dXNlcjpwYXNz\n",
            "X-Api-Key: Token 0123456789abcdef0123\n",
            "X-Auth-Token: Bearer abc123\n",
            "X-Api-Key: abc123xyz more\n",
            "X-Api-Key: lettersonly\n",
            "Authorization: Basic dXNlcjpwYXNz"
        );
        let said = super::Said {
            reply: Some(reply.to_string()),
            human: None,
            for_owner: Vec::new(),
            current: 0,
        };
        let question = question(supervisor, observation, &turn, Some(&said));
        assert_eq!(question["source"], json!("transcript"));
        let expected = concat!(
            "PRIVATE-TOKEN: [redacted]\n",
            "X-Api-Key: [redacted]\n",
            "X-Auth-Token: [redacted]\n",
            "X-Api-Key: [redacted] more\n",
            "X-Api-Key: [redacted]\n",
            "Authorization: Basic [redacted]"
        );
        assert_eq!(
            question["text"].as_str(),
            Some(expected),
            "R2 two-token collapse must project byte-for-byte through question()"
        );

        // The whole projected question JSON carries none of the raw R2
        // fragments, including the scheme-shaped first tokens that the R1
        // rendering left standing on BareValue headers.
        let rendered = question.to_string();
        for fragment in [
            "dXNlcjpwYXNz",
            "0123456789abcdef0123",
            "abc123",
            "abc123xyz",
            "lettersonly",
            "Basic dXNlc",
            "Token 0123",
            "Bearer abc123",
        ] {
            assert!(
                !rendered.contains(fragment),
                "qa_443 r2 attention: raw fragment {fragment:?} leaked into question JSON: {rendered}"
            );
        }

        // The projected text is a strict redaction fixed point, and a Said
        // without a HUMAN line projects a null human object.
        let text = question["text"].as_str().expect("text");
        assert_eq!(
            spawn_core::redact::redact(text),
            text,
            "projected R2 question text must be idempotent"
        );
        assert!(
            question["human"].is_null(),
            "a Said with no human line projects null human: {question}"
        );
    }

    /// R4 acceptance (issue #443 round 4, tail-cap ordering): a latest-turn
    /// reply longer than [`spawn_core::observe::reply::REPLY_CHARS`] where
    /// the `X-Api-Key: demotail` header straddles the 16 KiB boundary from
    /// the end (the raw last-16384 cut would start exactly at the secret's
    /// first byte, dropping the header name and leaving `demotail` as a
    /// bare word the redactor no longer recognizes). `question()` must
    /// redact the WHOLE turn first and only then tail-cap, so the raw secret
    /// never reaches `supervisor.question.text`.
    #[test]
    fn qa_r4_question_redacts_before_16k_tail_straddle() {
        use spawn_core::observe::reply::REPLY_CHARS;
        let at = "2026-12-02T12:00:00.000Z";
        // `X-Api-Key: ` is 11 chars; placing the cut (len - 16384) at index
        // 11 puts it exactly on the `d` of `demotail`. The newline separates
        // the header line from the long ordinary padding.
        let header = "X-Api-Key: demotail";
        let padding = "Q".repeat(16_375);
        let reply = format!("{header}\n{padding}");
        assert_eq!(reply.chars().count(), 16_395);
        assert_eq!(reply.chars().count() - REPLY_CHARS, 11);

        let transcript = [
            line("user", &json!("supervisor, status?"), at),
            line("assistant", &json!(reply.clone()), at),
        ]
        .concat();
        let parsed = said(transcript.as_bytes());
        // The new `said()` accumulates the whole latest turn unclipped.
        let raw_reply = parsed.reply.clone().expect("the latest reply");
        assert_eq!(
            raw_reply.chars().count(),
            16_395,
            "said() must not pre-clip"
        );
        assert!(
            raw_reply.contains("demotail"),
            "fixture must genuinely carry the secret"
        );

        let turn = json!({"turn_ended_at_ms": NOW - 5_000});
        let (rows, _work, _host) = situation();
        let supervisor = &rows[4];
        let observation = supervisor.observation.as_ref().expect("a judgement");
        let question = question(supervisor, observation, &turn, Some(&parsed));
        let text = question["text"].as_str().expect("question text");

        // The mandated invariant: the straddling secret is absent from the
        // projected (tail-capped, already-redacted) text and from the whole
        // question JSON.
        assert!(
            !text.contains("demotail"),
            "straddling secret survived in question text: {text:?}"
        );
        assert!(
            !question.to_string().contains("demotail"),
            "straddling secret survived in question JSON: {question}"
        );
        assert!(
            text.chars().count() <= REPLY_CHARS,
            "projected text must stay within REPLY_CHARS: {}",
            text.chars().count()
        );
        assert_eq!(
            spawn_core::redact::redact(text),
            text,
            "R4 tail projection must be a redaction fixed point"
        );
    }

    /// R4 acceptance: a latest-turn reply of exactly REPLY_CHARS ASCII
    /// chars containing `X-Api-Key: a` expands by `[redacted]` (+9 chars)
    /// during redaction. The projection caps the REDACTED text with
    /// `tail_chars`, so `question().text` never overflows 16_384 chars (the
    /// pre-R4 cap-first path projected 16_393 chars).
    #[test]
    fn qa_r4_question_exact_16k_reply_never_overflows_after_redaction() {
        use spawn_core::observe::reply::REPLY_CHARS;
        let at = "2026-12-02T12:00:00.000Z";
        // `X-Api-Key: a\n` is 13 chars; the padding brings the reply to
        // exactly 16_384 chars with the header value a distinct token.
        let reply = format!("X-Api-Key: a\n{}", "Q".repeat(16_371));
        assert_eq!(reply.chars().count(), REPLY_CHARS);

        let transcript = [
            line("user", &json!("supervisor, status?"), at),
            line("assistant", &json!(reply), at),
        ]
        .concat();
        let parsed = said(transcript.as_bytes());
        assert_eq!(
            parsed.reply.as_ref().expect("reply").chars().count(),
            REPLY_CHARS,
            "fixture reply is exactly REPLY_CHARS"
        );

        let turn = json!({"turn_ended_at_ms": NOW - 5_000});
        let (rows, _work, _host) = situation();
        let supervisor = &rows[4];
        let observation = supervisor.observation.as_ref().expect("a judgement");
        let question = question(supervisor, observation, &turn, Some(&parsed));
        let text = question["text"].as_str().expect("question text");

        assert!(
            text.chars().count() <= REPLY_CHARS,
            "redaction expansion must not overflow REPLY_CHARS: {} chars",
            text.chars().count()
        );
        assert!(
            text.contains("[redacted]"),
            "the header value must be redacted: {text:?}"
        );
        assert_eq!(
            spawn_core::redact::redact(text),
            text,
            "R4 exact-cap projection must be a fixed point"
        );
    }

    /// R4 projection-layer check for the B4 bearer/flag edge: the mandated
    /// `X-Api-Key: demo Bearer --password <value>` shape must project with
    /// the flag password masked through the real `question()` path (the
    /// core redact gate pins the same contract).
    #[test]
    fn qa_r4_question_bearer_password_flag_projection_masks_value() {
        let (rows, _work, _host) = situation();
        let supervisor = &rows[4];
        let observation = supervisor.observation.as_ref().expect("a judgement");
        let turn = json!({"turn_ended_at_ms": NOW - 5_000});
        let reply = "X-Api-Key: demo Bearer --password hunter2";
        let said = super::Said {
            reply: Some(reply.to_string()),
            human: None,
            for_owner: Vec::new(),
            current: 0,
        };
        let question = question(supervisor, observation, &turn, Some(&said));
        let text = question["text"].as_str().expect("text");
        assert!(
            !text.contains("hunter2"),
            "R4 bearer/flag password leaked through question(): {text:?}"
        );
        assert_eq!(spawn_core::redact::redact(text), text);
    }

    /// R7 re-pin of the R6 tab projection test after the mandated P2#4
    /// contract reversal: TAB is a TSV/`sort` field separator, so a
    /// tab-separated credential flag is not consumed by `flags()` and a
    /// `sort -u\tlogs:today` line reaches the question text byte-for-byte.
    /// `question()` still projects the shared `spawn_core::redact::redact`
    /// output exactly (redact-before-16KiB-tail) and the projection is a
    /// strict redaction fixed point.
    #[test]
    fn qa_r7_question_tab_tsv_contract_projection() {
        let (rows, _work, _host) = situation();
        let supervisor = &rows[4];
        let observation = supervisor.observation.as_ref().expect("a judgement");
        let turn = json!({"turn_ended_at_ms": NOW - 5_000});

        // (a) A TSV/sort line with a tab-separated `-u` field survives
        // question() unchanged, tab and `logs:today` field included.
        let tsv = "sort -u\tlogs:today";
        let said_tsv = super::Said {
            reply: Some(tsv.to_string()),
            human: None,
            for_owner: Vec::new(),
            current: 0,
        };
        let q_tsv = question(supervisor, observation, &turn, Some(&said_tsv));
        let text_tsv = q_tsv["text"].as_str().expect("text");
        assert_eq!(
            text_tsv, tsv,
            "R7 TSV sort line must survive question(): {text_tsv:?}"
        );
        assert_eq!(spawn_core::redact::redact(text_tsv), text_tsv);

        // (b) The R6 combined tab-flag reply follows the reverted contract:
        // the X-Api-Key header value (including the collapsed `demo Bearer`
        // span) is redacted by the headers pass, but the tab-separated
        // `--password\thunter2` shape is not a supported flags gap and
        // survives verbatim. question() must project redact() exactly.
        let reply = "X-Api-Key: demo Bearer --password\thunter2";
        let said = super::Said {
            reply: Some(reply.to_string()),
            human: None,
            for_owner: Vec::new(),
            current: 0,
        };
        let q = question(supervisor, observation, &turn, Some(&said));
        let text = q["text"].as_str().expect("text");
        let expected = spawn_core::redact::redact(reply);
        assert_eq!(
            text, expected,
            "R7 question() must project the full redacted reply"
        );
        assert_eq!(
            text, "X-Api-Key: [redacted] --password\thunter2",
            "R7 combined tab arrow rendering changed: {text:?}"
        );
        assert!(
            text.contains("--password\thunter2"),
            "R7 tab field must survive as a TSV separator: {text:?}"
        );
        assert!(
            !text.contains("demo"),
            "header BareValue span must still collapse demo+Bearer: {text:?}"
        );
        assert_eq!(spawn_core::redact::redact(text), text);
    }

    /// R8 projection-layer check: the two R8 P1 shapes that travel through
    /// supervisor question strings — the RFC 7235 comma-list `Digest`
    /// challenge and the JSON-escaped `Custom proof=\"…\"` parameter —
    /// project through the real `question()` path with the core redact
    /// contract byte-exact and remain strict redaction fixed points.
    #[test]
    fn qa_r8_question_digest_escaped_projection() {
        let (rows, _work, _host) = situation();
        let supervisor = &rows[4];
        let observation = supervisor.observation.as_ref().expect("a judgement");
        let turn = json!({"turn_ended_at_ms": NOW - 5_000});

        let digest =
            "Authorization: Digest username=\"Mufasa\", realm=\"test\", response=\"6629fae4\"";
        let said_digest = super::Said {
            reply: Some(digest.to_string()),
            human: None,
            for_owner: Vec::new(),
            current: 0,
        };
        let q_digest = question(supervisor, observation, &turn, Some(&said_digest));
        let text_digest = q_digest["text"].as_str().expect("text");
        assert_eq!(
            text_digest, "Authorization: Digest [redacted]",
            "R8 Digest comma-list projection changed: {text_digest:?}"
        );
        assert!(
            !text_digest.contains("Mufasa") && !text_digest.contains("6629fae4"),
            "R8 Digest secrets leaked through question(): {text_digest:?}"
        );
        assert_eq!(spawn_core::redact::redact(text_digest), text_digest);

        let escaped = r#"{"Authorization":"Custom proof=\"sample\""}"#;
        let said_escaped = super::Said {
            reply: Some(escaped.to_string()),
            human: None,
            for_owner: Vec::new(),
            current: 0,
        };
        let q_escaped = question(supervisor, observation, &turn, Some(&said_escaped));
        let text_escaped = q_escaped["text"].as_str().expect("text");
        assert_eq!(
            text_escaped, r#"{"Authorization":"Custom [redacted]"}"#,
            "R8 escaped-quote JSON projection changed: {text_escaped:?}"
        );
        assert!(
            !text_escaped.contains("sample"),
            "R8 escaped param secret leaked through question(): {text_escaped:?}"
        );
        assert_eq!(spawn_core::redact::redact(text_escaped), text_escaped);
    }

    /// R9 projection-layer check for the backslash-parity P1: the k=3
    /// embedded escaped quote (`left\\\"suffixSecrets`) must keep scanning
    /// through the value and collapse the whole Custom parameter through the
    /// real `question()` path, with the sibling JSON user key preserved and
    /// the projection a strict redaction fixed point.
    #[test]
    fn qa_r9_question_backslash_parity_projection() {
        let (rows, _work, _host) = situation();
        let supervisor = &rows[4];
        let observation = supervisor.observation.as_ref().expect("a judgement");
        let turn = json!({"turn_ended_at_ms": NOW - 5_000});

        let parity = r#"{"Authorization":"Custom proof=\"left\\\"suffixSecrets\"","user":"u"}"#;
        let said = super::Said {
            reply: Some(parity.to_string()),
            human: None,
            for_owner: Vec::new(),
            current: 0,
        };
        let q = question(supervisor, observation, &turn, Some(&said));
        let text = q["text"].as_str().expect("text");
        assert_eq!(
            text, r#"{"Authorization":"Custom [redacted]","user":"u"}"#,
            "R9 k=3 backslash-parity projection changed: {text:?}"
        );
        assert!(
            !text.contains("suffixSecrets") && !text.contains("left"),
            "R9 parity secret leaked through question(): {text:?}"
        );
        assert_eq!(spawn_core::redact::redact(text), text);
    }
}
