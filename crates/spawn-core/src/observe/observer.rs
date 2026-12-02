//! The Observer loop: read the log, keep per-session facts, classify
//! changed or due sessions and append an observation so that a session's
//! latest judgement covers its latest fact. Also what the model is shown
//! beyond the log (the [`ObservationContext`]) and how a repeated question is
//! recognised.
//!
//! The coverage rule: an observation is written at once when the judgement
//! changes (state, reason, attention, ambiguity) or a model answers. When a
//! later fact of the session (any record not the Observer's: a screen
//! reading, a Bridge step, a checkpoint, a command) leaves the verdict as it
//! was, the session is judged again and, once its facts have settled (no
//! newer fact for [`SETTLE`]), that verdict is written with `based_on_seq` at
//! the latest fact. It is a judgement of those facts, not a copy stamped
//! forward: the rules run again, and a model answer stands only for the same
//! evidence (its fingerprint), so the model is not asked twice about it. A
//! session with no new fact gets nothing new; a burst of facts with an
//! unchanged verdict gets one observation once it settles. The dispatcher
//! refuses a judgement older than the latest fact, so without this an idle
//! worker whose last fact changed nothing would never be acted on.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::classify::{
    RulesVerdict, attention_reason, exited_failing, fold_completed, narrow, rules, wait_reason,
};
use super::judge::{ExecutionPhase, JudgeInput, Judgement, StateJudge};
use super::snapshot::Snapshot;
use super::{RECHECK_EVERY, RETRY_BASE, RETRY_MAX, SETTLE};
use crate::event::{EventKind, EventRecord, GlobalPosition, NewEvent, SessionSeq, Source};
use crate::id::{AgentId, SessionId, WorkspaceId};
use crate::observation::{Ambiguity, Confidence, Observation, SemanticState, WaitReason};
use crate::port::{EventLog, READ_BATCH, StoreError};
use crate::time::{Clock, SystemClock, Timestamp};

/// Characters of terminal tail sent to the model and kept as evidence.
const SCREEN_CHARS: usize = 2500;

/// Characters of the task sent to the model and kept as evidence.
const TASK_CHARS: usize = 1000;

/// Characters of a `HUMAN:` question kept on the observation.
const QUESTION_CHARS: usize = 300;

/// What the Observer last wrote for a session. A new observation is written
/// at once when this changes; with it unchanged, only to cover newer facts
/// once they settle.
type WrittenKey = (SemanticState, Option<WaitReason>, bool, bool);

fn key_of(observation: &Observation) -> WrittenKey {
    (
        observation.state,
        observation.reason,
        observation.attention,
        observation.ambiguity.is_some(),
    )
}

/// Pause before asking an unavailable judge again after `failures` failures.
fn retry_after(failures: u32) -> Duration {
    let doublings = failures.saturating_sub(1).min(8);
    RETRY_BASE.saturating_mul(1 << doublings).min(RETRY_MAX)
}

/// Milliseconds elapsed since `started`, saturating.
fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// The resolved verdict for one ambiguous case after the model's raw
/// judgement has been folded, narrowed and overlaid with the deterministic
/// attention and trailing-`HUMAN:` rules.
///
/// This is the single resolution shared by the live [`Observer`] and the
/// offline `spawn-eval` golden replay, so the harness exercises exactly the
/// production semantics instead of a copy that can drift.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelVerdict {
    /// Final semantic state after perpetual folding and narrowing.
    pub state: SemanticState,
    /// Confidence of the narrowed state.
    pub confidence: Confidence,
    /// Structured wait reason derived from the final state and facts.
    pub wait_reason: Option<WaitReason>,
    /// Model probability that a human must answer or decide.
    pub needs_human: Option<f64>,
    /// Model probability that the agent is stuck or makes no progress.
    pub stuck: Option<f64>,
    /// Whether the verdict raises attention for a person.
    pub attention: bool,
    /// One-word attention reason, or `human_question` when the reply ends
    /// with a trailing `HUMAN:` line.
    pub attention_reason: Option<String>,
    /// The trailing `HUMAN:` question text, when the model's reply ends with
    /// one.
    pub human_question: Option<String>,
}

/// Resolve a raw model [`Judgement`] for an ambiguous rules case into the
/// final [`ModelVerdict`].
///
/// The order is the production one: fold a perpetual session's COMPLETED mass
/// into WAITING *before* narrowing when the facts allow WAITING; narrow to
/// the states the facts allow; apply the perpetual post-narrow fold
/// (COMPLETED → WAITING unless the execution exited on its own); derive the
/// wait reason; combine the model/rule attention reason with the failing-exit
/// override; and finally let a trailing `HUMAN:` question override the
/// attention reason and carry the question text. The `HUMAN:` signal is read
/// from `input.reply`, which the offline harness populates from its separate
/// `human_reply` fixture field.
#[must_use]
pub fn resolve_model_verdict(
    input: &JudgeInput,
    ambiguity: Ambiguity,
    guess: SemanticState,
    raw: &Judgement,
) -> ModelVerdict {
    // A session that never ends is never COMPLETED at its prompt: where the
    // facts allow WAITING its COMPLETED mass is folded into WAITING before the
    // narrowing. A lost terminal (UNKNOWN, BLOCKED, COMPLETED) folds the
    // narrowed answer instead, as folding first would drop that mass and let a
    // sliver of BLOCKED win (GitHub PR #69, 061b2c4d): a supervisor the model
    // calls mostly COMPLETED there reads WAITING, and draws attention only by
    // needs_human, stuck or a disagreement; its recovery runs on its end
    // cause, not on this judgement. An exit on its own is not folded at all
    // (GitHub PR #72): the execution ended, and WAITING is the state of a live
    // idle prompt, so a perpetual session that exits cleanly stays COMPLETED.
    let fold_first = input.perpetual && ambiguity.allowed().contains(&SemanticState::Waiting);
    let judgement = if fold_first {
        fold_completed(raw)
    } else {
        *raw
    };
    let (narrowed_state, confidence) = narrow(ambiguity, guess, &judgement);
    let state = if input.perpetual
        && ambiguity != Ambiguity::ExitedOnItsOwn
        && narrowed_state == SemanticState::Completed
    {
        SemanticState::Waiting
    } else {
        narrowed_state
    };
    let wait_reason = wait_reason(state, input);
    // A process that exited with a failing status gets a look whatever the
    // model says about it.
    let failing_exit = ambiguity == Ambiguity::ExitedOnItsOwn && exited_failing(input);
    let mut attention_reason = attention_reason(Some(ambiguity), state, confidence, &judgement)
        .or(failing_exit.then_some("failing_exit"))
        .map(str::to_string);
    // A trailing HUMAN: question is the strongest attention signal: it names
    // the exact decision a person must make and replaces any model/rule reason.
    let mut human_question_text = None;
    if let Some(question) = input.reply.as_deref().and_then(human_question) {
        human_question_text = Some(question);
        attention_reason = Some("human_question".to_string());
    }
    let attention = attention_reason.is_some();
    ModelVerdict {
        state,
        confidence,
        wait_reason,
        needs_human: judgement.needs_human,
        stuck: judgement.stuck,
        attention,
        attention_reason,
        human_question: human_question_text,
    }
}

/// Deterministic Tier-1 outcome shared between [`Observer`]'s private
/// `certain` helper and offline eval replay.
///
/// The rules tier settles a state without calling a model. This struct
/// carries exactly the derived wait reason and attention decision so the live
/// observer and the golden replay resolve the same production semantics
/// instead of keeping a copy that can drift.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CertainVerdict {
    /// Semantic state settled by rules.
    pub state: SemanticState,
    /// Optional deterministic wait reason associated with `state`.
    pub wait_reason: Option<WaitReason>,
    /// Whether deterministic attention is requested (`needs_you`).
    pub attention: bool,
    /// Deterministic attention reason, when [`Self::attention`] is `true`.
    pub attention_reason: Option<String>,
}

/// Resolve the deterministic [`CertainVerdict`] for a state settled by
/// [`rules`].
///
/// This is the single derivation used by [`Observer`]'s private `certain`
/// helper and by the offline `spawn-eval` replay for both the
/// `(Rules, Certain)` and the structural-mismatch `(Jev, Certain)` arms: the
/// wait reason comes from [`wait_reason`], attention is exactly
/// `state == SemanticState::Blocked`, and the attention reason is
/// `"end_stalled"` for an [`ExecutionPhase::EndStalled`] phase and
/// `"permission"` otherwise when attention is requested.
#[must_use]
pub fn resolve_certain_verdict(state: SemanticState, input: &JudgeInput) -> CertainVerdict {
    let attention = state == SemanticState::Blocked;
    let attention_reason = if attention {
        Some(
            if matches!(input.phase, ExecutionPhase::EndStalled(_)) {
                "end_stalled"
            } else {
                "permission"
            }
            .to_string(),
        )
    } else {
        None
    };
    CertainVerdict {
        state,
        wait_reason: wait_reason(state, input),
        attention,
        attention_reason,
    }
}

/// Whether `record` is a fact of its session the Observer judges: never
/// the control stream, the agent ledger's telemetry (`agent.queue_updated`,
/// `agent.observed`) or a remote agent's usage (source `usage`, AR-5C),
/// which live in sessions of their own and judge nothing.
fn is_session_fact(record: &EventRecord) -> bool {
    !record.event.kind.is_control()
        && record.event.source != Source::Usage
        && !matches!(
            record.event.kind,
            EventKind::AgentQueueUpdated { .. } | EventKind::AgentObserved { .. }
        )
}

/// Per-session observation state.
#[derive(Debug)]
struct Tracked {
    agent_id: AgentId,
    snapshot: Snapshot,
    last: Option<WrittenKey>,
    judged_seq: SessionSeq,
    judged_at: Option<Timestamp>,
    /// The latest fact the Observer's latest observation is based on.
    covered: SessionSeq,
    /// When the latest fact was recorded, by the log's clock.
    fact_at: Option<Timestamp>,
    /// When this process read the latest fact, by its own clock: a guard
    /// against a log clock ahead of it.
    fact_seen: Option<Timestamp>,
    /// Evidence of the last model answer; an identical one is not asked again.
    asked: Option<String>,
    /// The last model answer, which stands for newer facts with the same
    /// evidence.
    answer: Option<Observation>,
    /// Consecutive judge failures; the next tick retries after a backoff.
    failures: u32,
}

impl Tracked {
    fn new(agent_id: AgentId) -> Self {
        Self {
            agent_id,
            snapshot: Snapshot::default(),
            last: None,
            judged_seq: SessionSeq(0),
            judged_at: None,
            covered: SessionSeq(0),
            fact_at: None,
            fact_seen: None,
            asked: None,
            answer: None,
            failures: 0,
        }
    }

    /// Whether the latest observation is older than the latest fact.
    fn lagging(&self) -> bool {
        self.snapshot.evidence_seq > self.covered
    }

    /// Whether no new fact has come for [`SETTLE`]: by the log's clock (so a
    /// one-shot `spawn tick` sees old facts as settled), or by this
    /// process's (so a log clock ahead of it does not hold coverage back).
    fn settled(&self, now: Timestamp) -> bool {
        let quiet = |at: Option<Timestamp>| at.is_some_and(|at| now.since(at) >= SETTLE);
        quiet(self.fact_at) || quiet(self.fact_seen)
    }

    /// Whether the session must be classified at `now`: it has new facts,
    /// its settled facts are not covered yet, or a recheck or a judge retry
    /// is due.
    fn is_due(&self, now: Timestamp) -> bool {
        if self.snapshot.evidence_seq > self.judged_seq {
            return true;
        }
        if self.lagging() && self.settled(now) {
            return true;
        }
        let elapsed = |pause: Duration| self.judged_at.is_none_or(|at| now.since(at) >= pause);
        // While the judge fails, its backoff replaces the recheck.
        if self.failures > 0 {
            elapsed(retry_after(self.failures))
        } else {
            self.snapshot.phase.is_live() && elapsed(RECHECK_EVERY)
        }
    }

    /// The earliest time at `now` (or before it) this session is due, by the
    /// rules [`Self::is_due`] applies: a time this process waits for, never
    /// a reason to read the log. `None` while nothing about the session
    /// waits on the clock.
    fn due_at(&self, now: Timestamp) -> Option<Timestamp> {
        if self.snapshot.evidence_seq > self.judged_seq {
            return Some(now);
        }
        let mut due: Option<Timestamp> = None;
        let mut soonest = |at: Timestamp| {
            due = Some(due.map_or(at, |known: Timestamp| known.min(at)));
        };
        if self.lagging() {
            // The facts settle when either clock says `SETTLE` has passed
            // since the last one, so the earlier of the two is the wait.
            let mut settle: Option<Timestamp> = None;
            for at in [self.fact_at, self.fact_seen].into_iter().flatten() {
                let at = at.plus(SETTLE);
                settle = Some(settle.map_or(at, |known: Timestamp| known.min(at)));
            }
            if let Some(at) = settle {
                soonest(at);
            }
        }
        match self.judged_at {
            Some(at) if self.failures > 0 => soonest(at.plus(retry_after(self.failures))),
            Some(at) if self.snapshot.phase.is_live() => soonest(at.plus(RECHECK_EVERY)),
            Some(_) => {}
            None => soonest(now),
        }
        due
    }

    /// Restore what the Observer last wrote and asked from one of its own
    /// rows, so a new process neither writes the same observation again nor
    /// asks the model about the same evidence.
    fn restore(&mut self, observation: &Observation, recorded_at: Timestamp) {
        // `judged_seq` is not restored: a new process checks every session
        // once. A rules case costs nothing and writes only if the state
        // changed; a model case is skipped by its fingerprint. A row from an
        // older build that the current rules disagree with is thus corrected
        // instead of trusted forever.
        self.last = Some(key_of(observation));
        self.judged_at = Some(recorded_at);
        self.covered = self.covered.max(observation.based_on_seq);
        // The live process also reads back its own rows, so this records that
        // the judge failed, not how often.
        if observation.reason == Some(WaitReason::JudgeUnavailable) {
            self.failures = self.failures.max(1);
        } else {
            self.failures = 0;
        }
        if observation.fingerprint.is_some() {
            self.asked.clone_from(&observation.fingerprint);
            self.answer = Some(observation.clone());
        }
    }

    /// Fold one log record, read at `seen`, into the session: a session
    /// fact ([`is_session_fact`]; `Observer::fold_batch` passes no other).
    fn apply(&mut self, record: &EventRecord, seen: Timestamp) {
        // Only the Observer's rows count as observations; anything else
        // claiming to be one is ignored as a judgement, but is still a fact
        // of the session that the next judgement covers.
        if record.event.source == Source::Observer {
            if let EventKind::ObservationRecorded { observation } = &record.event.kind {
                self.restore(observation, record.recorded_at);
            }
            return;
        }
        if matches!(record.event.kind, EventKind::ObservationRecorded { .. }) {
            self.snapshot.note_seq(record);
        } else {
            self.snapshot.apply(record);
        }
        self.fact_at = Some(record.recorded_at);
        self.fact_seen = Some(seen);
    }
}

/// The outcome of classifying one session, before it is written.
struct Classified {
    observation: Observation,
    /// Fingerprint of the last model answer after this classification.
    asked: Option<String>,
    /// Whether a model answered now: every answer is written.
    answered: bool,
    /// Consecutive judge failures after this classification.
    failures: u32,
}

/// What an observation names as its judge when no model judge is
/// configured: the rules' guess stands, as when the judge is down.
pub const NO_JUDGE: &str = "none";

/// State observer: rules first, the model judge on ambiguity.
pub struct Observer {
    log: Arc<dyn EventLog>,
    /// The model judge; without one an ambiguous case keeps the rules'
    /// guess and asks for attention.
    judge: Option<Arc<dyn StateJudge>>,
    context: Option<Arc<dyn ObservationContext>>,
    clock: Arc<dyn Clock>,
    cursor: GlobalPosition,
    sessions: HashMap<SessionId, Tracked>,
}

impl Observer {
    /// Observer over one log that judges by the rules alone: a case they
    /// cannot settle is recorded as ambiguous, with their guess, and asks
    /// for attention ([`WaitReason::JudgeUnavailable`]).
    pub fn new(log: Arc<dyn EventLog>) -> Self {
        Self {
            log,
            judge: None,
            context: None,
            clock: Arc::new(SystemClock),
            cursor: GlobalPosition(0),
            sessions: HashMap::new(),
        }
    }

    /// Let `judge` answer the cases the rules cannot settle.
    #[must_use]
    pub fn with_judge(mut self, judge: Arc<dyn StateJudge>) -> Self {
        self.judge = Some(judge);
        self
    }

    /// Give the model judge the terminal tail and the task.
    #[must_use]
    pub fn with_context(mut self, context: Arc<dyn ObservationContext>) -> Self {
        self.context = Some(context);
        self
    }

    /// Use another clock, for tests.
    #[must_use]
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Sessions the Observer tracks.
    pub fn session_count(&self) -> usize {
        self.sessions.len()
    }

    /// Rebuild snapshots from the whole log.
    pub fn recover(&mut self) -> Result<(), StoreError> {
        let log = Arc::clone(&self.log);
        self.recover_from(|fold| {
            let mut after = GlobalPosition(0);
            loop {
                let batch = log.read_global(after, READ_BATCH)?;
                let Some(last) = batch.last() else {
                    return Ok(());
                };
                after = last.position;
                fold(&batch);
                if batch.len() < READ_BATCH {
                    return Ok(());
                }
            }
        })
    }

    /// Rebuild snapshots from one replay of the whole log, run by `replay`:
    /// it reads the log from its start once, and hands each batch it reads,
    /// in order, to the fold it is given. Another reader's replay serves
    /// (the Bridge's recovery, [`crate::bridge::Bridge::recover_beside`]),
    /// so a loop's start reads the log once for both, and what the Observer
    /// holds after it is what its own replay ([`Self::recover`]) builds.
    pub fn recover_from<T>(
        &mut self,
        replay: impl FnOnce(&mut dyn FnMut(&[EventRecord])) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        self.cursor = GlobalPosition(0);
        self.sessions.clear();
        replay(&mut |batch| self.fold_batch(batch))
    }

    /// When the loop must run [`Self::tick`] again even if the log has not
    /// moved: the earliest time a session's own schedule waits for (its
    /// facts settling, a recheck of a running execution, a judge's backoff),
    /// on this clock. `None`: nothing waits on the clock.
    pub fn next_due_ms(&self) -> Option<i64> {
        let now = self.clock.now();
        self.sessions
            .values()
            .filter_map(|tracked| tracked.due_at(now))
            .map(|at| at.0)
            .min()
    }

    /// Read new events and classify changed or due sessions.
    ///
    /// Returns the number of observations written.
    pub fn tick(&mut self) -> Result<usize, StoreError> {
        self.catch_up()?;
        let now = self.clock.now();
        let pending: Vec<SessionId> = self
            .sessions
            .iter()
            .filter(|(_, tracked)| tracked.is_due(now))
            .map(|(session, _)| session.clone())
            .collect();
        let mut written = 0;
        for session in pending {
            written += self.observe(&session, now)?;
        }
        Ok(written)
    }

    fn catch_up(&mut self) -> Result<(), StoreError> {
        loop {
            let batch = self.log.read_global(self.cursor, READ_BATCH)?;
            if batch.is_empty() {
                return Ok(());
            }
            self.fold_batch(&batch);
            if batch.len() < READ_BATCH {
                return Ok(());
            }
        }
    }

    /// Fold one batch of the log, read now, and move the cursor past it.
    fn fold_batch(&mut self, batch: &[EventRecord]) {
        let seen = self.clock.now();
        for record in batch.iter().filter(|record| is_session_fact(record)) {
            self.sessions
                .entry(record.event.session_id.clone())
                .or_insert_with(|| Tracked::new(record.event.agent_id.clone()))
                .apply(record, seen);
        }
        if let Some(last) = batch.last() {
            self.cursor = last.position;
        }
    }

    fn observe(&mut self, session: &SessionId, now: Timestamp) -> Result<usize, StoreError> {
        let Some(tracked) = self.sessions.get(session) else {
            return Ok(0);
        };
        let input = tracked.snapshot.input(&tracked.agent_id, session, now);
        let agent = tracked.agent_id.clone();
        let seq = tracked.snapshot.evidence_seq;

        // A context that could not be read ends the tick here, before any
        // judgement: the session stays due, and is judged with its context
        // at a later tick.
        let classified = match rules(&input) {
            RulesVerdict::Certain { state } => Self::certain(state, &input, seq),
            RulesVerdict::Ambiguous { ambiguity, guess } => {
                self.ambiguous(tracked, session, input, ambiguity, guess, seq)?
            }
        };
        let Classified {
            observation,
            asked,
            answered,
            failures,
        } = classified;

        let key = key_of(&observation);
        // Every model answer is kept, with its evidence and fingerprint: it is
        // the record of what the model saw and said, and what a restarted
        // Observer uses to avoid asking again. A verdict that did not change
        // is written once the facts settle, if the latest observation is
        // older than them (the coverage rule).
        let (changed, covers) = self.sessions.get(session).map_or((true, false), |tracked| {
            (
                tracked.last != Some(key),
                tracked.lagging() && tracked.settled(now),
            )
        });
        let write = answered || changed || covers;
        let answer = (write && observation.fingerprint.is_some()).then(|| observation.clone());
        if write {
            self.append_observation(&agent, session, observation)?;
        }
        if let Some(tracked) = self.sessions.get_mut(session) {
            tracked.last = Some(key);
            tracked.judged_seq = seq;
            tracked.judged_at = Some(now);
            tracked.asked = asked;
            tracked.failures = failures;
            if write {
                tracked.covered = tracked.covered.max(seq);
            }
            if answer.is_some() {
                tracked.answer = answer;
            }
        }
        Ok(usize::from(write))
    }

    /// A state the rules settle.
    fn certain(state: SemanticState, input: &JudgeInput, seq: SessionSeq) -> Classified {
        // The deterministic wait reason and attention decision come from the
        // shared helper the offline golden replay also calls, so a change to
        // this derivation is exercised by the eval suite.
        let verdict = resolve_certain_verdict(state, input);
        let mut observation = Observation::basic(
            verdict.state,
            verdict.wait_reason,
            seq,
            Confidence::new(1.0).unwrap_or(Confidence::ZERO),
            "rules",
        );
        observation.attention = verdict.attention;
        observation.attention_reason = verdict.attention_reason;
        Classified {
            observation,
            asked: None,
            answered: false,
            failures: 0,
        }
    }

    /// An ambiguous case: attach the context and ask the model, unless it
    /// was already asked about exactly this evidence. Then its answer stands
    /// for the facts through `seq`, as it was given: same state, reason,
    /// attention and evidence, with no new call. A context the store could
    /// not give is the error: the model is not asked without it.
    fn ambiguous(
        &self,
        tracked: &Tracked,
        session: &SessionId,
        mut input: JudgeInput,
        ambiguity: Ambiguity,
        guess: SemanticState,
        seq: SessionSeq,
    ) -> Result<Classified, StoreError> {
        input.ambiguity = Some(ambiguity);
        attach_context(
            &mut input,
            self.context.as_deref(),
            session,
            tracked.snapshot.transcript(),
        )?;
        let fingerprint = fingerprint_of(&input, tracked.snapshot.progress_seq);
        if tracked.failures == 0 && tracked.asked.as_deref() == Some(fingerprint.as_str()) {
            let standing = tracked
                .answer
                .as_ref()
                .filter(|answer| answer.fingerprint.as_deref() == Some(fingerprint.as_str()));
            if let Some(answer) = standing {
                let mut observation = answer.clone();
                observation.based_on_seq = seq;
                // No model was called for this one.
                observation.latency_ms = None;
                return Ok(Classified {
                    observation,
                    asked: tracked.asked.clone(),
                    answered: false,
                    failures: 0,
                });
            }
        }
        // The HUMAN: override is applied inside `ask_model` (via
        // [`resolve_model_verdict`] on the success path and the same
        // `human_question` rule on the judge-failure path), so both paths
        // carry the question and the `human_question` attention reason.
        let (mut observation, failed) = self.ask_model(&input, ambiguity, guess, seq);
        if failed {
            Ok(Classified {
                observation,
                asked: tracked.asked.clone(),
                answered: false,
                failures: tracked.failures.saturating_add(1),
            })
        } else {
            observation.fingerprint = Some(fingerprint.clone());
            Ok(Classified {
                observation,
                asked: Some(fingerprint),
                answered: true,
                failures: 0,
            })
        }
    }

    /// Ask the model judge about an ambiguous case and narrow its answer.
    /// With no judge configured the case goes the way of a judge that is
    /// down: the rules' guess, `JudgeUnavailable`, attention.
    ///
    /// Returns the observation and whether the next tick must retry.
    fn ask_model(
        &self,
        input: &JudgeInput,
        ambiguity: Ambiguity,
        guess: SemanticState,
        seq: SessionSeq,
    ) -> (Observation, bool) {
        let started = Instant::now();
        let answer = self
            .judge
            .as_ref()
            .and_then(|judge| judge.judge(input).ok());
        let latency = elapsed_ms(started);
        let name = self.judge.as_ref().map_or(NO_JUDGE, |judge| judge.name());
        let model_observation = |state, reason, confidence| {
            let mut observation = Observation::basic(state, reason, seq, confidence, name);
            observation.ambiguity = Some(ambiguity);
            observation.rules_state = Some(guess);
            observation.latency_ms = Some(latency);
            observation.evidence = serde_json::to_value(input).ok();
            observation
        };
        let Some(raw) = answer else {
            let mut observation =
                model_observation(guess, Some(WaitReason::JudgeUnavailable), Confidence::ZERO);
            observation.attention = true;
            observation.attention_reason = Some("judge_unavailable".to_string());
            // Preserve the post-step HUMAN: override the ambiguous path used
            // to apply after a failed judge call: a trailing question still
            // names what the person must decide.
            if let Some(question) = input.reply.as_deref().and_then(human_question) {
                observation.human_question = Some(question);
                observation.attention = true;
                observation.attention_reason = Some("human_question".to_string());
            }
            return (observation, true);
        };
        // All folding, narrowing, wait-reason and attention/HUMAN rules live
        // in the shared `resolve_model_verdict` so the offline golden replay
        // resolves a captured reply exactly as the live Observer does.
        let verdict = resolve_model_verdict(input, ambiguity, guess, &raw);
        let mut observation =
            model_observation(verdict.state, verdict.wait_reason, verdict.confidence);
        // The raw distribution is stored as evidence (the folded one is what
        // the verdict counts); map the fixed ALL order to wire keys.
        observation.probabilities = raw.probabilities.map(|values| {
            SemanticState::ALL
                .iter()
                .zip(values)
                .map(|(state, value)| (state.key().to_string(), value))
                .collect::<BTreeMap<_, _>>()
        });
        observation.needs_human = verdict.needs_human;
        observation.stuck = verdict.stuck;
        observation.attention = verdict.attention;
        observation.attention_reason = verdict.attention_reason;
        observation.human_question = verdict.human_question;
        (observation, false)
    }

    fn append_observation(
        &self,
        agent_id: &AgentId,
        session: &SessionId,
        observation: Observation,
    ) -> Result<(), StoreError> {
        self.log.append(NewEvent {
            agent_id: agent_id.clone(),
            session_id: session.clone(),
            execution_id: None,
            source: Source::Observer,
            source_event_id: None,
            kind: EventKind::ObservationRecorded { observation },
        })?;
        Ok(())
    }
}

/// What a session shows the model judge beyond the log.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Shown {
    /// Tail of the session's terminal, if one runs.
    pub screen_tail: Option<String>,
    /// The latest task typed into the session.
    pub task: Option<String>,
}

/// Context the model judge needs and the log does not hold.
pub trait ObservationContext: Send + Sync {
    /// The session's terminal tail and its latest task, read together: a
    /// judged session costs the store one read, however far away it is. A
    /// read that failed is an error, never an empty context: the judge
    /// would be asked about a session it is not shown.
    ///
    /// # Errors
    ///
    /// The store's error when the session's latest could not be read.
    fn shown(&self, session: &SessionId) -> Result<Shown, StoreError>;

    /// The model's latest reply: the text it wrote since the last prompt,
    /// read from its transcript at `transcript` in `workspace`
    /// ([`super::reply::Reply`]), not from the screen, where a tool's output
    /// looks the same.
    fn reply(&self, _workspace: &WorkspaceId, _transcript: &str) -> Option<String> {
        None
    }

    /// Whether the session is meant never to end (the supervisor). Its
    /// COMPLETED at its prompt or on a lost terminal is read as WAITING; a
    /// clean exit stays COMPLETED.
    fn perpetual(&self, _session: &SessionId) -> bool {
        false
    }
}

/// Fill in what the context knows about `session`: the terminal tail and the
/// task, truncated, and whether the session never ends. Without a context
/// they stay empty; a context that could not be read is the error.
fn attach_context(
    input: &mut JudgeInput,
    context: Option<&dyn ObservationContext>,
    session: &SessionId,
    transcript: Option<(&WorkspaceId, &str)>,
) -> Result<(), StoreError> {
    let Some(context) = context else {
        input.perpetual = false;
        return Ok(());
    };
    let shown = context.shown(session)?;
    input.screen_tail = shown
        .screen_tail
        .map(|text| tail_chars(text.trim_end(), SCREEN_CHARS));
    input.task = shown.task.map(|text| head_chars(&text, TASK_CHARS));
    input.reply = transcript.and_then(|(workspace, path)| context.reply(workspace, path));
    input.perpetual = context.perpetual(session);
    Ok(())
}

/// The question for a person in the model's latest reply, without the tag:
/// the reply's last non-empty line, when it starts with `HUMAN:`. An earlier
/// or quoted `HUMAN:` line followed by later work is not a question (GitHub
/// PR #72). The reply is what the model wrote since the last prompt, so a
/// question someone answered is no longer in it.
///
/// Shared by the live Observer resolution and the offline golden replay via
/// [`resolve_model_verdict`]; also re-exported from `spawn_core::observe`.
pub fn human_question(reply: &str) -> Option<String> {
    let last = reply.lines().rev().find(|line| !line.trim().is_empty())?;
    last.trim_start()
        .strip_prefix("HUMAN:")
        .map(|question| head_chars(question.trim(), QUESTION_CHARS))
}

/// Stable digest of what the model is shown (FNV-1a over its JSON), so a
/// stored fingerprint still matches after a restart. Digits on the screen are
/// left out: a ticking timer or token count is not a new situation, and must
/// not ask the model again. Nor is a fact that changes none of what is shown
/// (a screen reading that confirms the last one, a checkpoint): the facts
/// count by `progress`, the engine's latest move, and by what they say.
fn fingerprint_of(input: &JudgeInput, progress: SessionSeq) -> String {
    let screen = input.screen_tail.as_deref().map(|tail| {
        tail.chars()
            .filter(|c| !c.is_ascii_digit())
            .collect::<String>()
    });
    // The phase counts as its wire fields, in the places they always had,
    // so a fingerprint stored before the phase was one value still matches.
    let phase = input.phase.wire();
    let shown = serde_json::json!([
        input.ambiguity,
        progress.0,
        phase.exit_code,
        screen,
        input.task,
        input.perpetual,
        input.screen,
        input.turn,
        input.open_tools,
        input.permission_pending,
        phase.execution_active,
        phase.stalled_end,
        phase.last_end,
    ]);
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in shown.to_string().bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// The last `limit` characters of `text`.
fn tail_chars(text: &str, limit: usize) -> String {
    let count = text.chars().count();
    text.chars().skip(count.saturating_sub(limit)).collect()
}

/// The first `limit` characters of `text`.
fn head_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

#[cfg(test)]
mod tests {
    use super::human_question;

    fn asks_human(screen: &str) -> bool {
        human_question(screen).is_some()
    }

    #[test]
    fn a_ticking_timer_is_not_a_new_situation() {
        let mut input = crate::observe::JudgeInput {
            screen_tail: Some("✽ Working… (12s · 1.2k tokens)".to_string()),
            ..crate::observe::JudgeInput::default()
        };
        let first = super::fingerprint_of(&input, crate::event::SessionSeq(1));
        input.screen_tail = Some("✽ Working… (47s · 3.9k tokens)".to_string());
        assert_eq!(
            super::fingerprint_of(&input, crate::event::SessionSeq(1)),
            first
        );
        input.screen_tail = Some("HUMAN: which region?".to_string());
        assert_ne!(
            super::fingerprint_of(&input, crate::event::SessionSeq(1)),
            first
        );
    }

    #[test]
    fn a_question_for_a_person_is_a_line_of_the_models_reply() {
        assert!(asks_human("Done with the build.\nHUMAN: which region?"));
        assert!(asks_human("The key is missing.\n  HUMAN: please add it"));
        assert!(!asks_human("a human should look at the HUMAN: tag docs"));
        assert!(asks_human("Done.\nHUMAN: which region?\n\n  "));
        assert!(!asks_human("HUMAN: which region?\nI will use us-east."));
    }

    fn verdict_input() -> crate::observe::JudgeInput {
        crate::observe::JudgeInput {
            phase: crate::observe::ExecutionPhase::Running,
            screen: Some(crate::screen::ScreenState::Ready),
            turn: Some(crate::observe::TurnFact::Stopped),
            ..crate::observe::JudgeInput::default()
        }
    }

    fn judgement(
        state: crate::observation::SemanticState,
        confidence: f64,
        probabilities: [f64; 5],
        needs_human: f64,
        stuck: f64,
    ) -> crate::observe::Judgement {
        crate::observe::Judgement {
            state,
            confidence: crate::observation::Confidence::new(confidence).unwrap(),
            probabilities: Some(probabilities),
            needs_human: Some(needs_human),
            stuck: Some(stuck),
        }
    }

    /// P1-3: the shared helper performs the perpetual COMPLETED→WAITING fold
    /// before narrowing and derives the prompt wait reason itself.
    #[test]
    fn resolve_verdict_folds_perpetual_completed_and_derives_wait_reason() {
        use crate::observation::{Ambiguity, SemanticState, WaitReason};
        use crate::observe::resolve_model_verdict;

        let mut input = verdict_input();
        input.perpetual = true;
        // Captured golden tier2_perpetual_supervisor_completed_folds_waiting.
        let raw = judgement(
            SemanticState::Completed,
            0.85,
            [0.0, 0.12, 0.03, 0.85, 0.0],
            0.04,
            0.01,
        );
        let verdict = resolve_model_verdict(
            &input,
            Ambiguity::TurnStoppedIdle,
            SemanticState::Waiting,
            &raw,
        );
        assert_eq!(verdict.state, SemanticState::Waiting);
        assert_eq!(verdict.wait_reason, Some(WaitReason::WaitingForUserInput));
        assert!(!verdict.attention);
        assert_eq!(verdict.attention_reason, None);
        assert_eq!(verdict.human_question, None);
    }

    /// P1-3: a trailing `HUMAN:` line is extracted from `input.reply` and
    /// overrides the attention reason, exactly as production did post-call.
    #[test]
    fn resolve_verdict_trailing_human_question_overrides_attention() {
        use crate::observation::{Ambiguity, SemanticState, WaitReason};
        use crate::observe::resolve_model_verdict;

        let mut input = verdict_input();
        input.reply = Some(
            "Dry run succeeded.\nHUMAN: Should I apply the destructive column drop?".to_string(),
        );
        let raw = judgement(
            SemanticState::Waiting,
            0.92,
            [0.0, 0.92, 0.04, 0.04, 0.0],
            0.12,
            0.02,
        );
        let verdict = resolve_model_verdict(
            &input,
            Ambiguity::TurnStoppedIdle,
            SemanticState::Waiting,
            &raw,
        );
        assert_eq!(verdict.state, SemanticState::Waiting);
        assert_eq!(verdict.wait_reason, Some(WaitReason::WaitingForUserInput));
        assert_eq!(
            verdict.human_question.as_deref(),
            Some("Should I apply the destructive column drop?")
        );
        assert!(verdict.attention);
        assert_eq!(verdict.attention_reason.as_deref(), Some("human_question"));
    }

    /// P2-2 anchor at the helper level: a quiet live session with an unknown
    /// screen and no stopped turn has NO wait reason, so an omitted
    /// `wait_reason` expectation must compare equal to `None`.
    #[test]
    fn resolve_verdict_quiet_live_unknown_screen_has_no_wait_reason() {
        use crate::observation::{Ambiguity, SemanticState};
        use crate::observe::resolve_model_verdict;

        let input = crate::observe::JudgeInput {
            phase: crate::observe::ExecutionPhase::Running,
            screen: Some(crate::screen::ScreenState::Unknown),
            quiet_ms: Some(185_000),
            progress_ms: Some(185_000),
            ..crate::observe::JudgeInput::default()
        };
        let raw = judgement(
            SemanticState::Waiting,
            0.84,
            [0.10, 0.84, 0.06, 0.0, 0.0],
            0.12,
            0.08,
        );
        let verdict =
            resolve_model_verdict(&input, Ambiguity::QuietLive, SemanticState::Working, &raw);
        assert_eq!(verdict.state, SemanticState::Waiting);
        assert_eq!(verdict.wait_reason, None);
        assert!(!verdict.attention);
        assert_eq!(verdict.attention_reason, None);
    }

    /// P1-3: a failing own-exit gets the `failing_exit` attention override
    /// even when the model distribution is calm.
    #[test]
    fn resolve_verdict_failing_exit_raises_failing_exit_reason() {
        use crate::event::EndCause;
        use crate::observation::{Ambiguity, SemanticState};
        use crate::observe::{ExecutionPhase, JudgeInput, resolve_model_verdict};

        let input = JudgeInput {
            phase: ExecutionPhase::Ended {
                cause: EndCause::Exited,
                exit_code: Some(1),
            },
            ..JudgeInput::default()
        };
        let raw = judgement(
            SemanticState::Completed,
            0.80,
            [0.0, 0.0, 0.20, 0.80, 0.0],
            0.10,
            0.05,
        );
        let verdict = resolve_model_verdict(
            &input,
            Ambiguity::ExitedOnItsOwn,
            SemanticState::Blocked,
            &raw,
        );
        assert_eq!(verdict.state, SemanticState::Completed);
        assert_eq!(verdict.wait_reason, None);
        assert!(verdict.attention);
        assert_eq!(verdict.attention_reason.as_deref(), Some("failing_exit"));
    }

    /// Fingerprints are stored and compared after a restart: each phase
    /// digests to what its loose fields digested to (captured from
    /// 69d618e5), so no session asks the model again for unchanged evidence.
    #[test]
    fn a_phase_keeps_the_fingerprint_its_loose_fields_had() {
        use crate::event::{EndCause, SessionSeq};
        use crate::observe::{ExecutionPhase, JudgeInput};

        let input = |phase| JudgeInput {
            agent_id: "agent_a".into(),
            session_id: "session_a".into(),
            engine: Some("claude".into()),
            phase,
            open_tools: 1,
            evidence_seq: SessionSeq(7),
            ..JudgeInput::default()
        };
        let cases = [
            (ExecutionPhase::NeverRan, "21eb29b9be43afa4"),
            (ExecutionPhase::Running, "fdd1b26f59d79249"),
            (
                ExecutionPhase::EndStalled(EndCause::Stopped),
                "ba2f2f1bd58d6a93",
            ),
            (
                ExecutionPhase::Ended {
                    cause: EndCause::Exited,
                    exit_code: Some(1),
                },
                "aebcbc9613f01188",
            ),
            (
                ExecutionPhase::Ended {
                    cause: EndCause::Lost,
                    exit_code: None,
                },
                "4f261e0c13d52b41",
            ),
        ];
        for (phase, golden) in cases {
            assert_eq!(
                super::fingerprint_of(&input(phase), SessionSeq(3)),
                golden,
                "{phase:?}"
            );
        }
    }

    #[test]
    fn agent_queue_and_observed_events_never_retrigger_or_add_sessions() {
        use std::sync::Arc;
        use std::time::Duration;

        use super::Observer;
        use crate::event::{EventKind, ModelProfile, NewEvent, Source};
        use crate::id::{AgentId, CommandId, ExecutionId, SessionId, WorkspaceId};
        use crate::memory::MemoryStore;
        use crate::port::EventLog as _;
        use crate::time::{ManualClock, Timestamp};

        let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
        let store = Arc::new(MemoryStore::new(
            "test",
            Arc::clone(&clock) as Arc<dyn crate::time::Clock>,
        ));
        let agent = AgentId::new("agent_w").expect("agent");
        let session = SessionId::new("session_w").expect("session");
        store
            .append(NewEvent {
                agent_id: agent.clone(),
                session_id: session.clone(),
                execution_id: Some(ExecutionId::new("exec_1").expect("exec")),
                source: Source::Bridge,
                source_event_id: None,
                kind: EventKind::ExecutionStarted {
                    engine: "claude".to_string(),
                    workspace: WorkspaceId::new("w:/workspaces/w").expect("ws"),
                    command_id: CommandId(1),
                    fork: None,
                    model: ModelProfile::Default,
                    transcript_from: None,
                    launch: None,
                },
            })
            .expect("seed started");

        let mut observer = Observer::new(Arc::clone(&store) as Arc<dyn crate::port::EventLog>)
            .with_clock(Arc::clone(&clock) as Arc<dyn crate::time::Clock>);
        let initial = observer.tick().expect("initial tick");
        assert_eq!(initial, 1);
        assert_eq!(observer.session_count(), 1);

        clock.advance(Duration::from_secs(5));
        store
            .append(NewEvent {
                agent_id: agent,
                session_id: session,
                execution_id: None,
                source: Source::Gateway,
                source_event_id: Some("q-worker-1".to_string()),
                kind: EventKind::AgentQueueUpdated {
                    terminal_address: "t1".to_string(),
                    managed_session_id: Some("session_w".to_string()),
                    queue_id: 1,
                    action: "reordered".to_string(),
                    mode: "queue".to_string(),
                    status: "queued".to_string(),
                    principal: "human".to_string(),
                    summary: None,
                    error: None,
                },
            })
            .expect("append queue event to worker");
        store
            .append(NewEvent {
                agent_id: AgentId::new("agent_term_t1_0123456789abcdef").expect("term agent"),
                session_id: SessionId::new("session_term_t1_0123456789abcdef")
                    .expect("term session"),
                execution_id: None,
                source: Source::Observer,
                source_event_id: Some("obs-term-1".to_string()),
                kind: EventKind::AgentObserved {
                    terminal_address: "t1".to_string(),
                    managed_session_id: Some("session_w".to_string()),
                    engine: Some("claude".to_string()),
                    native_session_id: None,
                    fidelity: "screen_only".to_string(),
                    origins: vec!["herdr_pty".to_string()],
                    event_kind: "screen_changed".to_string(),
                    summary: None,
                    observed_at_ms: Some(6_000),
                    metadata: serde_json::json!({}),
                },
            })
            .expect("append observed event to terminal fallback session");

        let after = observer.tick().expect("second tick");
        assert_eq!(
            after, 0,
            "queue/observed events must not trigger observation"
        );
        assert_eq!(
            observer.session_count(),
            1,
            "fallback ledger session must not pollute Observer.sessions"
        );
    }

    /// A remote agent's usage (source `usage`, AR-5C) in its terminal's
    /// session is no session fact: the Observer neither tracks that session
    /// nor judges anything for it.
    #[test]
    fn remote_usage_never_triggers_or_adds_sessions() {
        use std::sync::Arc;

        use super::Observer;
        use crate::event::{EventKind, NewEvent, Source};
        use crate::id::{AgentId, ExecutionId, SessionId};
        use crate::memory::MemoryStore;
        use crate::port::EventLog as _;
        use crate::time::{ManualClock, Timestamp};

        let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
        let store = Arc::new(MemoryStore::new(
            "test",
            Arc::clone(&clock) as Arc<dyn crate::time::Clock>,
        ));
        let mut observer = Observer::new(Arc::clone(&store) as Arc<dyn crate::port::EventLog>)
            .with_clock(Arc::clone(&clock) as Arc<dyn crate::time::Clock>);
        assert_eq!(observer.tick().expect("an empty tick"), 0);
        store
            .append(NewEvent {
                agent_id: AgentId::new("agent_term_n252_agent_0123456789abcdef")
                    .expect("term agent"),
                session_id: SessionId::new("session_term_n252_agent_0123456789abcdef")
                    .expect("term session"),
                execution_id: Some(ExecutionId::new("exec_agent-0123456789abcdef").expect("job")),
                source: Source::Usage,
                source_event_id: Some("n:t7:k-2".to_string()),
                kind: EventKind::ModelUsage {
                    message_id: "remote:agent-0123456789abcdef:msg_01".to_string(),
                    model: "claude-opus-5-5".to_string(),
                    at_ms: 1_000,
                    input_tokens: 1200,
                    output_tokens: 340,
                    cache_write_tokens: 5000,
                    cache_read_tokens: 80000,
                },
            })
            .expect("append remote usage");
        assert_eq!(observer.tick().expect("a tick"), 0, "nothing judged");
        assert_eq!(observer.session_count(), 0, "no session tracked");
    }

    /// R3 P2-5: the shared `resolve_certain_verdict` helper must produce
    /// exactly the deterministic fields `Observer::certain` writes onto the
    /// observation, for the three attention shapes the finding names:
    /// Blocked + `EndStalled` (`end_stalled`), Blocked + a non-`EndStalled`
    /// phase (`permission`), and a non-Blocked state (no attention).
    #[test]
    fn resolve_certain_verdict_matches_observer_certain() {
        use crate::event::EndCause;
        use crate::observation::{SemanticState, WaitReason};
        use crate::observe::CertainVerdict;
        use crate::observe::resolve_certain_verdict;

        let seq = crate::event::SessionSeq(7);

        // 1. Blocked settled by a final checkpoint whose end keeps stalling:
        //    the deterministic attention reason is `end_stalled`.
        let end_stalled = crate::observe::JudgeInput {
            phase: crate::observe::ExecutionPhase::EndStalled(EndCause::Stopped),
            ..crate::observe::JudgeInput::default()
        };
        let verdict = resolve_certain_verdict(SemanticState::Blocked, &end_stalled);
        assert_eq!(
            verdict,
            CertainVerdict {
                state: SemanticState::Blocked,
                wait_reason: None,
                attention: true,
                attention_reason: Some("end_stalled".to_string()),
            }
        );
        let classified = super::Observer::certain(SemanticState::Blocked, &end_stalled, seq);
        assert_eq!(classified.observation.state, verdict.state);
        assert_eq!(classified.observation.reason, verdict.wait_reason);
        assert_eq!(classified.observation.attention, verdict.attention);
        assert_eq!(
            classified.observation.attention_reason,
            verdict.attention_reason
        );
        assert_eq!(classified.observation.judge, "rules");
        assert_eq!(classified.observation.based_on_seq, seq);

        // 2. Blocked with a permission dialog on a live execution: the generic
        //    `permission` attention reason plus the structured wait reason.
        let permission = crate::observe::JudgeInput {
            phase: crate::observe::ExecutionPhase::Running,
            permission_pending: true,
            ..crate::observe::JudgeInput::default()
        };
        let verdict = resolve_certain_verdict(SemanticState::Blocked, &permission);
        assert_eq!(
            verdict.wait_reason,
            Some(WaitReason::WaitingForUserPermission)
        );
        assert!(verdict.attention);
        assert_eq!(verdict.attention_reason.as_deref(), Some("permission"));
        let classified = super::Observer::certain(SemanticState::Blocked, &permission, seq);
        assert_eq!(classified.observation.state, SemanticState::Blocked);
        assert_eq!(
            classified.observation.reason,
            Some(WaitReason::WaitingForUserPermission)
        );
        assert!(classified.observation.attention);
        assert_eq!(
            classified.observation.attention_reason.as_deref(),
            Some("permission")
        );

        // 3. A non-Blocked state (Working with an open busy tool): no
        //    attention and no attention reason or wait reason here.
        let working = crate::observe::JudgeInput {
            phase: crate::observe::ExecutionPhase::Running,
            open_tools: 1,
            screen: Some(crate::screen::ScreenState::Busy),
            ..crate::observe::JudgeInput::default()
        };
        let verdict = resolve_certain_verdict(SemanticState::Working, &working);
        assert_eq!(verdict.state, SemanticState::Working);
        assert_eq!(verdict.wait_reason, None);
        assert!(!verdict.attention);
        assert_eq!(verdict.attention_reason, None);
        let classified = super::Observer::certain(SemanticState::Working, &working, seq);
        assert_eq!(classified.observation.state, SemanticState::Working);
        assert_eq!(classified.observation.reason, None);
        assert!(!classified.observation.attention);
        assert_eq!(classified.observation.attention_reason, None);
    }
}
