//! Periodic Jev judgement for live node guardians reported via heartbeat.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::time::Instant;

use serde_json::Value;
use spawn_core::event::{EventKind, NewEvent, SessionSeq, Source};
use spawn_core::id::{AgentId, SessionId};
use spawn_core::observation::{Ambiguity, Confidence, Observation, SemanticState};
use spawn_core::observe::{ExecutionPhase, JudgeInput, StateJudge, resolve_model_verdict};
use spawn_core::port::EventLog;
use spawn_postgres::{NodeV1, PostgresStore, SessionState};

const GUARDIAN_JUDGE_INTERVAL_MS: i64 = 60_000;
const GUARDIAN_BEAT_STALE_MS: i64 = 5 * 60_000;
const MAX_SCREEN_CHARS: usize = 2000;
const MAX_JUDGES_PER_TICK: usize = 2;
const MAX_TICK_BUDGET_MS: u128 = 12_000;

/// Fingerprinted, rate-bounded scheduler that asks `StateJudge` about changed
/// node guardian screens at most once per interval.
#[derive(Debug, Default)]
pub(crate) struct GuardianJudge {
    last_run_ms: i64,
    fingerprints: HashMap<String, u64>,
    last_states: HashMap<String, SemanticState>,
    hydrated: bool,
    cursor: usize,
}

struct GuardianSample {
    agent_id: String,
    session_id: String,
    engine: Option<String>,
    last_error: Option<String>,
    screen_tail: String,
    fingerprint: u64,
}

enum NodeSample {
    Judge(GuardianSample),
    Recovered,
    Skip,
}

impl GuardianJudge {
    pub(crate) fn hydrate_states(&mut self, states: &[SessionState]) {
        for st in states {
            let sid = st.session_id.as_str();
            if !sid.starts_with("session_guardian_") {
                continue;
            }
            self.last_states
                .insert(sid.to_string(), st.observation.state);
            if let Some(fp) = st
                .observation
                .fingerprint
                .as_deref()
                .and_then(|s| u64::from_str_radix(s, 16).ok())
            {
                self.fingerprints.insert(sid.to_string(), fp);
            }
        }
        self.hydrated = true;
    }

    pub(crate) fn tick(
        &mut self,
        store: &PostgresStore,
        judge: &dyn StateJudge,
        now_ms: i64,
    ) -> Result<usize, String> {
        if self.last_run_ms != 0
            && now_ms.saturating_sub(self.last_run_ms) < GUARDIAN_JUDGE_INTERVAL_MS
        {
            return Ok(0);
        }
        if !self.hydrated {
            let states = store.states().map_err(|e| e.to_string())?;
            self.hydrate_states(&states);
        }
        let nodes = store.nodes_v1().map_err(|e| e.to_string())?;
        self.tick_nodes(&nodes, store, judge, now_ms)
    }

    pub(crate) fn tick_nodes(
        &mut self,
        nodes: &[NodeV1],
        log: &dyn EventLog,
        judge: &dyn StateJudge,
        now_ms: i64,
    ) -> Result<usize, String> {
        self.last_run_ms = now_ms;
        if nodes.is_empty() {
            return Ok(0);
        }
        let started = Instant::now();
        let start = self.cursor % nodes.len();
        let (mut emitted, mut judge_calls, mut errs) = (0usize, 0usize, Vec::new());
        for offset in 0..nodes.len() {
            let idx = (start + offset) % nodes.len();
            self.cursor = (idx + 1) % nodes.len();
            let node = &nodes[idx];
            let res = match classify_node(node, now_ms) {
                NodeSample::Skip => Ok(false),
                NodeSample::Recovered => self.clear_recovered_node(node, log),
                NodeSample::Judge(sample) => {
                    if self.fingerprints.get(&sample.session_id).copied()
                        == Some(sample.fingerprint)
                        || judge_calls >= MAX_JUDGES_PER_TICK
                        || started.elapsed().as_millis() >= MAX_TICK_BUDGET_MS
                    {
                        Ok(false)
                    } else {
                        judge_calls += 1;
                        self.judge_sample(&node.name, sample, log, judge)
                    }
                }
            };
            match res {
                Ok(true) => emitted += 1,
                Ok(false) => {}
                Err(e) => errs.push(format!("{}: {e}", node.name)),
            }
        }
        if errs.is_empty() {
            Ok(emitted)
        } else {
            Err(errs.join("; "))
        }
    }

    fn judge_sample(
        &mut self,
        node_name: &str,
        sample: GuardianSample,
        log: &dyn EventLog,
        judge: &dyn StateJudge,
    ) -> Result<bool, String> {
        let ambiguity = if sample.last_error.is_some() || has_error_cue(&sample.screen_tail) {
            Ambiguity::EngineError
        } else {
            Ambiguity::TurnStoppedIdle
        };
        let guess = if ambiguity == Ambiguity::EngineError {
            SemanticState::Blocked
        } else {
            SemanticState::Waiting
        };
        let input = JudgeInput {
            agent_id: sample.agent_id.clone(),
            session_id: sample.session_id.clone(),
            engine: sample.engine,
            phase: ExecutionPhase::Running,
            last_error: sample.last_error,
            ambiguity: Some(ambiguity),
            task: Some(format!(
                "Node guardian on {node_name}: stand by at ready prompt; BLOCKED if showing API/quota error, CLI update/onboarding prompt, or approval dialog"
            )),
            screen_tail: Some(sample.screen_tail),
            perpetual: true,
            ..Default::default()
        };
        let started = Instant::now();
        let Ok(raw) = judge.judge(&input) else {
            return Ok(false);
        };
        let verdict = resolve_model_verdict(&input, ambiguity, guess, &raw);
        let conf = if verdict.confidence.value().is_finite() {
            verdict.confidence
        } else {
            Confidence::ZERO
        };
        let mut obs = Observation::basic(
            verdict.state,
            verdict.wait_reason,
            SessionSeq(0),
            conf,
            judge.name(),
        );
        obs.ambiguity = Some(ambiguity);
        obs.rules_state = Some(guess);
        obs.latency_ms = Some(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX));
        obs.needs_human = verdict.needs_human;
        obs.attention = verdict.attention;
        obs.attention_reason = verdict.attention_reason;
        obs.human_question = verdict.human_question;
        obs.fingerprint = Some(format!("{:016x}", sample.fingerprint));
        append_obs(log, &sample.agent_id, &sample.session_id, obs)?;
        self.fingerprints
            .insert(sample.session_id.clone(), sample.fingerprint);
        self.last_states.insert(sample.session_id, verdict.state);
        Ok(true)
    }

    fn clear_recovered_node(&mut self, node: &NodeV1, log: &dyn EventLog) -> Result<bool, String> {
        let (aid, sid) = canonical_ids(&node.name);
        if self.last_states.get(&sid) != Some(&SemanticState::Blocked) {
            return Ok(false);
        }
        let mut obs = Observation::basic(
            SemanticState::Waiting,
            None,
            SessionSeq(0),
            Confidence::new(1.0).unwrap_or(Confidence::ZERO),
            "rules",
        );
        obs.attention = false;
        obs.needs_human = None;
        append_obs(log, &aid, &sid, obs)?;
        self.fingerprints.remove(&sid);
        self.last_states.insert(sid, SemanticState::Waiting);
        Ok(true)
    }
}

fn append_obs(
    log: &dyn EventLog,
    aid: &str,
    sid: &str,
    observation: Observation,
) -> Result<(), String> {
    let (Ok(agent_id), Ok(session_id)) = (AgentId::new(aid), SessionId::new(sid)) else {
        return Err("invalid guardian identity".into());
    };
    log.append(NewEvent {
        agent_id,
        session_id,
        execution_id: None,
        source: Source::Observer,
        source_event_id: None,
        kind: EventKind::ObservationRecorded { observation },
    })
    .map(|_| ())
    .map_err(|e| e.to_string())
}

fn canonical_ids(node: &str) -> (String, String) {
    (
        format!("agent_guardian_{node}"),
        format!("session_guardian_{node}"),
    )
}

fn classify_node(node: &NodeV1, now_ms: i64) -> NodeSample {
    if node
        .last_beat_ms
        .is_none_or(|ms| now_ms.saturating_sub(ms) > GUARDIAN_BEAT_STALE_MS)
    {
        return NodeSample::Skip;
    }
    let Some(g) = node.guardian.as_ref().filter(|v| v.is_object()) else {
        return NodeSample::Skip;
    };
    let (agent_id, session_id) = canonical_ids(&node.name);
    let mismatch = |key: &str, canon: &str| {
        g[key]
            .as_str()
            .map(str::trim)
            .is_some_and(|s| !s.is_empty() && s != canon)
    };
    if mismatch("agent_id", &agent_id) || mismatch("session_id", &session_id) {
        return NodeSample::Skip;
    }
    let state = g["state"].as_str().unwrap_or("");
    if g["enabled"].as_bool() != Some(true) || matches!(state, "standby" | "disabled" | "stopped") {
        return NodeSample::Recovered;
    }
    if matches!(state, "restarting" | "starting")
        || !matches!(
            state,
            "live" | "running" | "working" | "idle" | "degraded" | "blocked"
        )
    {
        return NodeSample::Skip;
    }
    let preview: Vec<&str> = g["screen_preview"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()))
        .collect();
    let last_error = g["last_error"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let activity = g["activity"].as_str().map(str::trim).filter(|s| {
        !s.is_empty() && !matches!(s.to_ascii_lowercase().as_str(), "待命" | "standby" | "idle")
    });
    let screen_tail = if !preview.is_empty() {
        preview.join("\n")
    } else if let Some(err) = last_error {
        err.to_string()
    } else if let Some(act) = activity {
        act.to_string()
    } else {
        let explicit_empty = g
            .get("screen_preview")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty);
        return if matches!(state, "live" | "idle") && explicit_empty {
            NodeSample::Recovered
        } else {
            NodeSample::Skip
        };
    };
    let screen_tail = tail_chars(&screen_tail, MAX_SCREEN_CHARS);
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (
        &node.name,
        &session_id,
        state,
        activity.unwrap_or(""),
        last_error.unwrap_or(""),
        &screen_tail,
    )
        .hash(&mut h);
    NodeSample::Judge(GuardianSample {
        agent_id,
        session_id,
        engine: g["engine"].as_str().map(str::to_string),
        last_error: last_error.map(str::to_string),
        screen_tail,
        fingerprint: h.finish(),
    })
}

fn has_error_cue(s: &str) -> bool {
    let lo = s.to_ascii_lowercase();
    [
        "api error",
        "request rejected (429)",
        "429",
        "503",
        "502",
        "quota usage limit",
        "quota_exhausted",
        "upstream account quota",
        "rate limit",
        "no eligible upstream account",
        "authentication_error",
    ]
    .iter()
    .any(|cue| lo.contains(cue))
}

fn tail_chars(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        text.to_string()
    } else {
        text.chars().skip(count - max_chars).collect()
    }
}

#[cfg(test)]
#[path = "guardian_judge_tests.rs"]
mod tests;
