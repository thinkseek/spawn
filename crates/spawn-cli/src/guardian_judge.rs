//! Periodic Jev judgement for live node guardians reported via heartbeat.

use std::collections::{HashMap, hash_map::DefaultHasher};
use std::hash::{Hash, Hasher};
use std::time::{Duration, Instant};

use spawn_core::{
    event::{EventKind, NewEvent, SessionSeq, Source},
    id::{AgentId, SessionId},
    observation::{Ambiguity, Confidence, Observation, SemanticState},
    observe::{ExecutionPhase, JudgeInput, StateJudge, resolve_model_verdict},
    port::EventLog,
};
use spawn_postgres::{NodeV1, PostgresStore, SessionState};

const GUARDIAN_JUDGE_INTERVAL_MS: i64 = 60_000;
const GUARDIAN_BEAT_STALE_MS: i64 = 5 * 60_000;
const BLOCKED_REJUDGE_MS: i64 = 2 * 60_000;
const MAX_SCREEN_CHARS: usize = 2000;
const MAX_JUDGES_PER_TICK: usize = 4;
const MAX_TICK_BUDGET_MS: u64 = 12_000;

#[derive(Debug, Clone, Copy)]
struct CachedState {
    state: SemanticState,
    fp: Option<u64>,
    judged_ms: i64,
}

/// Fingerprinted, rate-bounded scheduler that asks `StateJudge` about changed
/// node guardian screens at most once per interval.
#[derive(Debug, Default)]
pub(crate) struct GuardianJudge {
    last_run_ms: i64,
    cache: HashMap<String, CachedState>,
    hydrated: bool,
    cursor: usize,
}

struct GuardianSample {
    engine: Option<String>,
    last_error: Option<String>,
    screen_tail: String,
    has_preview: bool,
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
            let fp = st
                .observation
                .fingerprint
                .as_deref()
                .and_then(|s| u64::from_str_radix(s, 16).ok());
            let (state, judged_ms) = (st.observation.state, st.recorded_at.0);
            self.cache.insert(
                sid.to_string(),
                CachedState {
                    state,
                    fp,
                    judged_ms,
                },
            );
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
            self.hydrate_states(&store.states().map_err(|e| e.to_string())?);
        }
        self.tick_nodes(
            &store.nodes_v1().map_err(|e| e.to_string())?,
            store,
            judge,
            now_ms,
        )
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
        let mut record = |name: &str, res: Result<bool, String>| match res {
            Ok(true) => emitted += 1,
            Ok(false) => {}
            Err(e) => errs.push(format!("{name}: {e}")),
        };
        let (mut due, mut changed) = (Vec::new(), Vec::new());
        for offset in 0..nodes.len() {
            let idx = (start + offset) % nodes.len();
            let node = &nodes[idx];
            match classify_node(node, now_ms) {
                NodeSample::Skip => {}
                NodeSample::Recovered => {
                    let r = self.clear_recovered_node(node, log);
                    record(&node.name, r);
                }
                NodeSample::Judge(sample) => {
                    let (_, sid) = canonical_ids(&node.name);
                    let cached = self.cache.get(&sid);
                    let same_fp = cached.and_then(|c| c.fp) == Some(sample.fingerprint);
                    let age = cached.map_or(0, |c| now_ms.saturating_sub(c.judged_ms));
                    let is_blk = matches!(cached, Some(c) if c.state == SemanticState::Blocked);
                    if is_blk && same_fp && age >= 4 * 60_000 {
                        due.push((idx, node, sample));
                    } else if !same_fp || (is_blk && age >= BLOCKED_REJUDGE_MS) {
                        changed.push((idx, node, sample));
                    }
                }
            }
        }
        let (mut deferred, mut next_cursor) = (None, None);
        for (idx, node, sample) in due.into_iter().chain(changed) {
            let rem = Duration::from_millis(MAX_TICK_BUDGET_MS).saturating_sub(started.elapsed());
            if judge_calls >= MAX_JUDGES_PER_TICK || rem.is_zero() {
                deferred.get_or_insert(idx);
                continue;
            }
            judge_calls += 1;
            next_cursor = Some((idx + 1) % nodes.len());
            let r = self.judge_sample(&node.name, sample, log, judge, rem, now_ms);
            record(&node.name, r);
        }
        if let Some(next) = deferred.or(next_cursor) {
            self.cursor = next;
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
        timeout: Duration,
        now_ms: i64,
    ) -> Result<bool, String> {
        let (aid, sid) = canonical_ids(node_name);
        let (ambiguity, guess) =
            if sample.last_error.is_some() || has_error_cue(&sample.screen_tail) {
                (Ambiguity::EngineError, SemanticState::Blocked)
            } else {
                (Ambiguity::TurnStoppedIdle, SemanticState::Waiting)
            };
        let input = JudgeInput {
            agent_id: aid.clone(),
            session_id: sid.clone(),
            engine: sample.engine,
            phase: ExecutionPhase::Running,
            last_error: sample.last_error.clone(),
            ambiguity: Some(ambiguity),
            task: Some(format!(
                "Node guardian on {node_name}: stand by at ready prompt; BLOCKED if showing API/quota error, CLI update/onboarding prompt, or approval dialog"
            )),
            screen_tail: Some(sample.screen_tail),
            perpetual: true,
            ..Default::default()
        };
        let started = Instant::now();
        let Ok(raw) = judge.judge_within(&input, timeout) else {
            return Ok(false);
        };
        let verdict = resolve_model_verdict(&input, ambiguity, guess, &raw);
        let was_blocked =
            matches!(self.cache.get(&sid), Some(c) if c.state == SemanticState::Blocked);
        if !sample.has_preview
            && sample.last_error.is_none()
            && verdict.state != SemanticState::Blocked
            && was_blocked
        {
            return Ok(false);
        }
        let mut conf = verdict.confidence;
        if !conf.value().is_finite() {
            conf = Confidence::ZERO;
        }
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
        append_obs(log, &aid, &sid, obs)?;
        let (state, fp) = (verdict.state, Some(sample.fingerprint));
        self.cache.insert(
            sid,
            CachedState {
                state,
                fp,
                judged_ms: now_ms,
            },
        );
        Ok(true)
    }

    fn clear_recovered_node(&mut self, node: &NodeV1, log: &dyn EventLog) -> Result<bool, String> {
        let (aid, sid) = canonical_ids(&node.name);
        if !matches!(self.cache.get(&sid), Some(c) if c.state == SemanticState::Blocked) {
            return Ok(false);
        }
        let conf = Confidence::new(1.0).unwrap_or(Confidence::ZERO);
        let mut obs =
            Observation::basic(SemanticState::Waiting, None, SessionSeq(0), conf, "rules");
        obs.attention = false;
        obs.needs_human = None;
        append_obs(log, &aid, &sid, obs)?;
        self.cache.remove(&sid);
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
    let field = |k: &str| g[k].as_str().map(str::trim).filter(|s| !s.is_empty());
    if field("agent_id").is_some_and(|s| s != agent_id)
        || field("session_id").is_some_and(|s| s != session_id)
    {
        return NodeSample::Skip;
    }
    let state = g["state"].as_str().unwrap_or("");
    if g["enabled"].as_bool() != Some(true) || matches!(state, "standby" | "disabled" | "stopped") {
        return NodeSample::Recovered;
    }
    if !matches!(
        state,
        "live" | "running" | "working" | "idle" | "degraded" | "blocked"
    ) {
        return NodeSample::Skip;
    }
    let preview: Vec<&str> = g["screen_preview"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()))
        .collect();
    let last_error = field("last_error");
    let activity = field("activity")
        .filter(|s| !matches!(s.to_ascii_lowercase().as_str(), "待命" | "standby" | "idle"));
    let screen_tail = if !preview.is_empty() {
        preview.join("\n")
    } else if let Some(err) = last_error {
        err.to_string()
    } else if let Some(act) = activity {
        act.to_string()
    } else {
        let explicit_empty = g["screen_preview"].as_array().is_some_and(Vec::is_empty);
        return if matches!(state, "live" | "idle") && explicit_empty {
            NodeSample::Recovered
        } else {
            NodeSample::Skip
        };
    };
    let screen_tail = tail_chars(&screen_tail, MAX_SCREEN_CHARS);
    let mut h = DefaultHasher::new();
    [
        node.name.as_str(),
        &session_id,
        state,
        activity.unwrap_or(""),
        last_error.unwrap_or(""),
        &screen_tail,
    ]
    .hash(&mut h);
    NodeSample::Judge(GuardianSample {
        engine: g["engine"].as_str().map(str::to_string),
        last_error: last_error.map(str::to_string),
        screen_tail,
        has_preview: !preview.is_empty(),
        fingerprint: h.finish(),
    })
}

fn has_token(s: &str, pat: &str) -> bool {
    let b = s.as_bytes();
    s.match_indices(pat).any(|(i, _)| {
        let j = i + pat.len();
        (pat.starts_with('(') || i == 0 || !b[i - 1].is_ascii_alphanumeric())
            && (pat.ends_with(')') || j == b.len() || !b[j].is_ascii_alphanumeric())
    })
}

fn has_error_cue(s: &str) -> bool {
    let lo = s.to_ascii_lowercase();
    let direct = "api error|request rejected (429)|quota_exhausted|rate limit exceeded|no eligible upstream account|authentication_error";
    if direct.split('|').any(|p| has_token(&lo, p)) {
        return true;
    }
    let ctx = "request rejected|http 429|status 429|(429)|429 too many|rate_limit";
    lo.lines().any(|ln| {
        ctx.split('|').any(|c| has_token(ln, c))
            && (ln.contains("upstream account quota") || ln.contains("quota usage limit"))
    })
}

fn tail_chars(text: &str, max_chars: usize) -> String {
    let skip = text.chars().count().saturating_sub(max_chars);
    text.chars().skip(skip).collect()
}

#[cfg(test)]
#[path = "guardian_judge_tests.rs"]
mod tests;
