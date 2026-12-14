//! The Observer loop: read the log, keep per-session facts, classify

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

const SCREEN_CHARS: usize = 2500;

const TASK_CHARS: usize = 1000;

const QUESTION_CHARS: usize = 300;

type WrittenKey = (SemanticState, Option<WaitReason>, bool, bool);

fn key_of(observation: &Observation) -> WrittenKey {
    (
        observation.state,
        observation.reason,
        observation.attention,
        observation.ambiguity.is_some(),
    )
}

fn retry_after(failures: u32) -> Duration {
    let doublings = failures.saturating_sub(1).min(8);
    RETRY_BASE.saturating_mul(1 << doublings).min(RETRY_MAX)
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// The resolved verdict for one ambiguous case after the model's raw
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
    pub attention_reason: Option<String>,
    /// The trailing `HUMAN:` question text, when the model's reply ends with
    pub human_question: Option<String>,
}

/// Resolve a raw model [`Judgement`] for an ambiguous rules case into the
#[must_use]
pub fn resolve_model_verdict(
    input: &JudgeInput,
    ambiguity: Ambiguity,
    guess: SemanticState,
    raw: &Judgement,
) -> ModelVerdict {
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
    let failing_exit = ambiguity == Ambiguity::ExitedOnItsOwn && exited_failing(input);
    let mut attention_reason = attention_reason(Some(ambiguity), state, confidence, &judgement)
        .or(failing_exit.then_some("failing_exit"))
        .map(str::to_string);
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

fn is_session_fact(record: &EventRecord) -> bool {
    !record.event.kind.is_control()
        && record.event.source != Source::Usage
        && !matches!(
            record.event.kind,
            EventKind::AgentQueueUpdated { .. } | EventKind::AgentObserved { .. }
        )
}

#[derive(Debug)]
struct Tracked {
    agent_id: AgentId,
    snapshot: Snapshot,
    last: Option<WrittenKey>,
    judged_seq: SessionSeq,
    judged_at: Option<Timestamp>,
    covered: SessionSeq,
    fact_at: Option<Timestamp>,
    fact_seen: Option<Timestamp>,
    asked: Option<String>,
    answer: Option<Observation>,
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

    fn lagging(&self) -> bool {
        self.snapshot.evidence_seq > self.covered
    }

    fn settled(&self, now: Timestamp) -> bool {
        let quiet = |at: Option<Timestamp>| at.is_some_and(|at| now.since(at) >= SETTLE);
        quiet(self.fact_at) || quiet(self.fact_seen)
    }

    fn is_due(&self, now: Timestamp) -> bool {
        if self.snapshot.evidence_seq > self.judged_seq {
            return true;
        }
        if self.lagging() && self.settled(now) {
            return true;
        }
        let elapsed = |pause: Duration| self.judged_at.is_none_or(|at| now.since(at) >= pause);
        if self.failures > 0 {
            elapsed(retry_after(self.failures))
        } else {
            self.snapshot.phase.is_live() && elapsed(RECHECK_EVERY)
        }
    }

    fn due_at(&self, now: Timestamp) -> Option<Timestamp> {
        if self.snapshot.evidence_seq > self.judged_seq {
            return Some(now);
        }
        let mut due: Option<Timestamp> = None;
        let mut soonest = |at: Timestamp| {
            due = Some(due.map_or(at, |known: Timestamp| known.min(at)));
        };
        if self.lagging() {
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

    fn restore(&mut self, observation: &Observation, recorded_at: Timestamp) {
        self.last = Some(key_of(observation));
        self.judged_at = Some(recorded_at);
        self.covered = self.covered.max(observation.based_on_seq);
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

    fn apply(&mut self, record: &EventRecord, seen: Timestamp) {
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

struct Classified {
    observation: Observation,
    asked: Option<String>,
    answered: bool,
    failures: u32,
}

/// What an observation names as its judge when no model judge is
pub const NO_JUDGE: &str = "none";

/// State observer: rules first, the model judge on ambiguity.
pub struct Observer {
    log: Arc<dyn EventLog>,
    /// The model judge; without one an ambiguous case keeps the rules'
    judge: Option<Arc<dyn StateJudge>>,
    context: Option<Arc<dyn ObservationContext>>,
    clock: Arc<dyn Clock>,
    cursor: GlobalPosition,
    sessions: HashMap<SessionId, Tracked>,
}

impl Observer {
    /// Observer over one log that judges by the rules alone: a case they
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

    /// Rebuild snapshots from one replay of the whole log, run by `replay`.
    pub fn recover_from<T>(
        &mut self,
        replay: impl FnOnce(&mut dyn FnMut(&[EventRecord])) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        self.cursor = GlobalPosition(0);
        self.sessions.clear();
        replay(&mut |batch| self.fold_batch(batch))
    }

    /// When the loop must run [`Self::tick`] again even if the log has not
    pub fn next_due_ms(&self) -> Option<i64> {
        let now = self.clock.now();
        self.sessions
            .values()
            .filter_map(|tracked| tracked.due_at(now))
            .map(|at| at.0)
            .min()
    }

    /// Read new events and classify changed or due sessions.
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

    fn certain(state: SemanticState, input: &JudgeInput, seq: SessionSeq) -> Classified {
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
                observation.latency_ms = None;
                return Ok(Classified {
                    observation,
                    asked: tracked.asked.clone(),
                    answered: false,
                    failures: 0,
                });
            }
        }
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
            if let Some(question) = input.reply.as_deref().and_then(human_question) {
                observation.human_question = Some(question);
                observation.attention = true;
                observation.attention_reason = Some("human_question".to_string());
            }
            return (observation, true);
        };
        let verdict = resolve_model_verdict(input, ambiguity, guess, &raw);
        let mut observation =
            model_observation(verdict.state, verdict.wait_reason, verdict.confidence);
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
    fn shown(&self, session: &SessionId) -> Result<Shown, StoreError>;

    /// The model's latest reply: the text it wrote since the last prompt,
    fn reply(&self, _workspace: &WorkspaceId, _transcript: &str) -> Option<String> {
        None
    }

    /// Whether the session is meant never to end (the supervisor). Its
    fn perpetual(&self, _session: &SessionId) -> bool {
        false
    }
}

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

/// The question for a person in the model's latest reply, without the tag.
pub fn human_question(reply: &str) -> Option<String> {
    let last = reply.lines().rev().find(|line| !line.trim().is_empty())?;
    last.trim_start()
        .strip_prefix("HUMAN:")
        .map(|question| head_chars(question.trim(), QUESTION_CHARS))
}

fn fingerprint_of(input: &JudgeInput, progress: SessionSeq) -> String {
    let screen = input.screen_tail.as_deref().map(|tail| {
        tail.chars()
            .filter(|c| !c.is_ascii_digit())
            .collect::<String>()
    });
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
    format!("{:016x}", crate::server_error::fnv1a64(&shown.to_string()))
}

fn tail_chars(text: &str, limit: usize) -> String {
    let count = text.chars().count();
    text.chars().skip(count.saturating_sub(limit)).collect()
}

fn head_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use super::{Observer, fingerprint_of, human_question};
    use crate::event::{EndCause, EventKind, ModelProfile, NewEvent, SessionSeq, Source};
    use crate::id::{AgentId, CommandId, ExecutionId, SessionId, WorkspaceId};
    use crate::memory::MemoryStore;
    use crate::observation::{Ambiguity, Confidence, SemanticState, WaitReason};
    use crate::observe::{
        CertainVerdict, ExecutionPhase, JudgeInput, Judgement, TurnFact, resolve_certain_verdict,
        resolve_model_verdict,
    };
    use crate::port::EventLog as _;
    use crate::screen::ScreenState;
    use crate::time::{Clock, ManualClock, Timestamp};

    fn asks_human(screen: &str) -> bool {
        human_question(screen).is_some()
    }

    fn verdict_input() -> JudgeInput {
        JudgeInput {
            phase: ExecutionPhase::Running,
            screen: Some(ScreenState::Ready),
            turn: Some(TurnFact::Stopped),
            ..JudgeInput::default()
        }
    }

    fn judgement(
        state: SemanticState,
        confidence: f64,
        probabilities: [f64; 5],
        needs_human: f64,
        stuck: f64,
    ) -> Judgement {
        Judgement {
            state,
            confidence: Confidence::new(confidence).unwrap(),
            probabilities: Some(probabilities),
            needs_human: Some(needs_human),
            stuck: Some(stuck),
        }
    }

    fn test_observer() -> (Arc<ManualClock>, Arc<MemoryStore>, Observer) {
        let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
        let store = Arc::new(MemoryStore::new(
            "test",
            Arc::clone(&clock) as Arc<dyn Clock>,
        ));
        let observer = Observer::new(Arc::clone(&store) as Arc<dyn crate::port::EventLog>)
            .with_clock(Arc::clone(&clock) as Arc<dyn Clock>);
        (clock, store, observer)
    }

    #[test]
    fn a_ticking_timer_is_not_a_new_situation() {
        let mut input = JudgeInput {
            screen_tail: Some("✽ Working… (12s · 1.2k tokens)".into()),
            ..JudgeInput::default()
        };
        let first = fingerprint_of(&input, SessionSeq(1));
        input.screen_tail = Some("✽ Working… (47s · 3.9k tokens)".into());
        assert_eq!(fingerprint_of(&input, SessionSeq(1)), first);
        input.screen_tail = Some("HUMAN: which region?".into());
        assert_ne!(fingerprint_of(&input, SessionSeq(1)), first);
    }

    #[test]
    fn a_question_for_a_person_is_a_line_of_the_models_reply() {
        assert!(asks_human("Done with the build.\nHUMAN: which region?"));
        assert!(asks_human("The key is missing.\n  HUMAN: please add it"));
        assert!(!asks_human("a human should look at the HUMAN: tag docs"));
        assert!(asks_human("Done.\nHUMAN: which region?\n\n  "));
        assert!(!asks_human("HUMAN: which region?\nI will use us-east."));
    }

    #[test]
    fn resolve_verdict_folds_perpetual_completed_and_derives_wait_reason() {
        let mut input = verdict_input();
        input.perpetual = true;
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

    #[test]
    fn resolve_verdict_trailing_human_question_overrides_attention() {
        let mut input = verdict_input();
        input.reply =
            Some("Dry run succeeded.\nHUMAN: Should I apply the destructive column drop?".into());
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

    #[test]
    fn resolve_verdict_quiet_live_unknown_screen_has_no_wait_reason() {
        let input = JudgeInput {
            phase: ExecutionPhase::Running,
            screen: Some(ScreenState::Unknown),
            quiet_ms: Some(185_000),
            progress_ms: Some(185_000),
            ..JudgeInput::default()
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

    #[test]
    fn resolve_verdict_failing_exit_raises_failing_exit_reason() {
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

    #[test]
    fn a_phase_keeps_the_fingerprint_its_loose_fields_had() {
        let input = |phase| JudgeInput {
            agent_id: "agent_a".into(),
            session_id: "session_a".into(),
            engine: Some("claude".into()),
            phase,
            open_tools: 1,
            evidence_seq: SessionSeq(7),
            ..JudgeInput::default()
        };
        for (phase, golden) in [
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
        ] {
            assert_eq!(
                fingerprint_of(&input(phase), SessionSeq(3)),
                golden,
                "{phase:?}"
            );
        }
    }

    #[test]
    fn agent_queue_and_observed_events_never_retrigger_or_add_sessions() {
        let (clock, store, mut observer) = test_observer();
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
                    engine: "claude".into(),
                    workspace: WorkspaceId::new("w:/workspaces/w").expect("ws"),
                    command_id: CommandId(1),
                    fork: None,
                    model: ModelProfile::Default,
                    transcript_from: None,
                    launch: None,
                },
            })
            .expect("seed started");
        assert_eq!(observer.tick().expect("initial tick"), 1);
        assert_eq!(observer.session_count(), 1);

        clock.advance(Duration::from_secs(5));
        store
            .append(NewEvent {
                agent_id: agent,
                session_id: session,
                execution_id: None,
                source: Source::Gateway,
                source_event_id: Some("q-worker-1".into()),
                kind: EventKind::AgentQueueUpdated {
                    terminal_address: "t1".into(),
                    managed_session_id: Some("session_w".into()),
                    queue_id: 1,
                    action: "reordered".into(),
                    mode: "queue".into(),
                    status: "queued".into(),
                    principal: "human".into(),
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
                source_event_id: Some("obs-term-1".into()),
                kind: EventKind::AgentObserved {
                    terminal_address: "t1".into(),
                    managed_session_id: Some("session_w".into()),
                    engine: Some("claude".into()),
                    native_session_id: None,
                    fidelity: "screen_only".into(),
                    origins: vec!["herdr_pty".into()],
                    event_kind: "screen_changed".into(),
                    summary: None,
                    observed_at_ms: Some(6_000),
                    metadata: serde_json::json!({}),
                },
            })
            .expect("append observed event to terminal fallback session");
        assert_eq!(
            observer.tick().expect("second tick"),
            0,
            "queue/observed events must not trigger observation"
        );
        assert_eq!(
            observer.session_count(),
            1,
            "fallback ledger session must not pollute Observer.sessions"
        );
    }

    #[test]
    fn remote_usage_never_triggers_or_adds_sessions() {
        let (_clock, store, mut observer) = test_observer();
        assert_eq!(observer.tick().expect("an empty tick"), 0);
        store
            .append(NewEvent {
                agent_id: AgentId::new("agent_term_n252_agent_0123456789abcdef")
                    .expect("term agent"),
                session_id: SessionId::new("session_term_n252_agent_0123456789abcdef")
                    .expect("term session"),
                execution_id: Some(ExecutionId::new("exec_agent-0123456789abcdef").expect("job")),
                source: Source::Usage,
                source_event_id: Some("n:t7:k-2".into()),
                kind: EventKind::ModelUsage {
                    message_id: "remote:agent-0123456789abcdef:msg_01".into(),
                    model: "claude-opus-5-5".into(),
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

    #[test]
    fn resolve_certain_verdict_matches_observer_certain() {
        let seq = SessionSeq(7);
        let cases = [
            (
                SemanticState::Blocked,
                JudgeInput {
                    phase: ExecutionPhase::EndStalled(EndCause::Stopped),
                    ..JudgeInput::default()
                },
                CertainVerdict {
                    state: SemanticState::Blocked,
                    wait_reason: None,
                    attention: true,
                    attention_reason: Some("end_stalled".into()),
                },
            ),
            (
                SemanticState::Blocked,
                JudgeInput {
                    phase: ExecutionPhase::Running,
                    permission_pending: true,
                    ..JudgeInput::default()
                },
                CertainVerdict {
                    state: SemanticState::Blocked,
                    wait_reason: Some(WaitReason::WaitingForUserPermission),
                    attention: true,
                    attention_reason: Some("permission".into()),
                },
            ),
            (
                SemanticState::Working,
                JudgeInput {
                    phase: ExecutionPhase::Running,
                    open_tools: 1,
                    screen: Some(ScreenState::Busy),
                    ..JudgeInput::default()
                },
                CertainVerdict {
                    state: SemanticState::Working,
                    wait_reason: None,
                    attention: false,
                    attention_reason: None,
                },
            ),
        ];
        for (state, input, expected) in cases {
            let verdict = resolve_certain_verdict(state, &input);
            assert_eq!(verdict, expected);
            let classified = Observer::certain(state, &input, seq);
            assert_eq!(classified.observation.state, verdict.state);
            assert_eq!(classified.observation.reason, verdict.wait_reason);
            assert_eq!(classified.observation.attention, verdict.attention);
            assert_eq!(
                classified.observation.attention_reason,
                verdict.attention_reason
            );
            assert_eq!(classified.observation.judge, "rules");
            assert_eq!(classified.observation.based_on_seq, seq);
        }
    }
}
