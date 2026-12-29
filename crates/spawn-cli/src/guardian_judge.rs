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
const URGENT_REJUDGE_MS: i64 = 4 * 60_000;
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
    due_cursor: usize,
}

struct Sample {
    engine: Option<String>,
    last_error: Option<String>,
    screen_tail: String,
    has_preview: bool,
    fingerprint: u64,
}

enum NodeSample {
    Judge(Sample),
    Recovered,
    Skip,
}

impl GuardianJudge {
    pub(crate) fn hydrate_states(&mut self, states: &[SessionState]) {
        for st in states {
            let sid = st.session_id.as_str();
            if sid.starts_with("session_guardian_") {
                let fp = st
                    .observation
                    .fingerprint
                    .as_deref()
                    .and_then(|s| u64::from_str_radix(s, 16).ok());
                let (state, judged_ms) = (st.observation.state, st.recorded_at.0);
                self.cache.insert(
                    sid.into(),
                    CachedState {
                        state,
                        fp,
                        judged_ms,
                    },
                );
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
            self.hydrate_states(&store.states().map_err(|e| e.to_string())?);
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
        self.tick_nodes_with_budget(
            nodes,
            log,
            judge,
            now_ms,
            Duration::from_millis(MAX_TICK_BUDGET_MS),
        )
    }

    pub(crate) fn tick_nodes_with_budget(
        &mut self,
        nodes: &[NodeV1],
        log: &dyn EventLog,
        judge: &dyn StateJudge,
        now_ms: i64,
        budget: Duration,
    ) -> Result<usize, String> {
        self.last_run_ms = now_ms;
        if nodes.is_empty() {
            return Ok(0);
        }
        let started = Instant::now();
        let (mut emitted, mut calls, mut errs) = (0usize, 0usize, Vec::new());
        let mut record = |name: &str, r: Result<bool, String>| match r {
            Ok(true) => emitted += 1,
            Ok(false) => {}
            Err(e) => errs.push(format!("{name}: {e}")),
        };
        let (mut due, mut changed) = (Vec::new(), Vec::new());
        for (idx, node) in nodes.iter().enumerate() {
            match classify_node(node, now_ms) {
                NodeSample::Skip => {}
                NodeSample::Recovered => {
                    let r = self.clear_recovered(node, log);
                    record(&node.name, r);
                }
                NodeSample::Judge(s) => {
                    let c = self.cache.get(&canonical_ids(&node.name).1);
                    let same = c.and_then(|x| x.fp) == Some(s.fingerprint);
                    let age = c.map_or(0, |x| now_ms.saturating_sub(x.judged_ms));
                    let blk = matches!(c, Some(x) if x.state == SemanticState::Blocked);
                    if blk && same && age >= URGENT_REJUDGE_MS {
                        due.push((idx, node, s));
                    } else if !same || (blk && age >= BLOCKED_REJUDGE_MS) {
                        changed.push((idx, node, s));
                    }
                }
            }
        }
        let rotate = |v: &mut Vec<(usize, &NodeV1, Sample)>, cur: usize| {
            let start = cur % nodes.len();
            if let Some(pos) = v.iter().position(|(i, _, _)| *i >= start) {
                v.rotate_left(pos);
            }
        };
        rotate(&mut due, self.due_cursor);
        rotate(&mut changed, self.cursor);
        let (due_cap, due_budget) = if changed.is_empty() {
            (MAX_JUDGES_PER_TICK, budget)
        } else {
            (MAX_JUDGES_PER_TICK - 1, budget / 2)
        };
        let (mut next_due, mut next_chg) = (None, None);
        for (is_due, q, cap, limit) in [
            (true, due, due_cap, due_budget),
            (false, changed, MAX_JUDGES_PER_TICK, budget),
        ] {
            let (mut ran, mut def, mut next) = (0usize, None, None);
            for (idx, node, s) in q {
                let rem = limit.saturating_sub(started.elapsed());
                if ran >= cap || calls >= MAX_JUDGES_PER_TICK || rem.is_zero() {
                    def.get_or_insert(idx);
                    continue;
                }
                ran += 1;
                calls += 1;
                next = Some((idx + 1) % nodes.len());
                let r = self.judge_sample(&node.name, s, log, judge, rem, now_ms);
                record(&node.name, r);
            }
            let target = if is_due { &mut next_due } else { &mut next_chg };
            *target = def.or(next);
        }
        if let Some(n) = next_due {
            self.due_cursor = n;
        }
        if let Some(n) = next_chg {
            self.cursor = n;
        }
        if errs.is_empty() {
            Ok(emitted)
        } else {
            Err(errs.join("; "))
        }
    }

    fn judge_sample(
        &mut self,
        node: &str,
        s: Sample,
        log: &dyn EventLog,
        judge: &dyn StateJudge,
        timeout: Duration,
        now_ms: i64,
    ) -> Result<bool, String> {
        let (aid, sid) = canonical_ids(node);
        let (ambiguity, guess) = if s.last_error.is_some() || has_error_cue(&s.screen_tail) {
            (Ambiguity::EngineError, SemanticState::Blocked)
        } else {
            (Ambiguity::TurnStoppedIdle, SemanticState::Waiting)
        };
        let input = JudgeInput {
            agent_id: aid.clone(),
            session_id: sid.clone(),
            engine: s.engine,
            phase: ExecutionPhase::Running,
            last_error: s.last_error.clone(),
            ambiguity: Some(ambiguity),
            task: Some(format!(
                "Node guardian on {node}: stand by; advisory closing notes or optional suggestions above an idle ready prompt are WAITING, only BLOCKED on API/quota/auth error, interactive CLI modal, or live permission dialog"
            )),
            screen_tail: Some(s.screen_tail),
            perpetual: true,
            ..Default::default()
        };
        let started = Instant::now();
        let Ok(raw) = judge.judge_within(&input, timeout) else {
            return Ok(false);
        };
        let v = resolve_model_verdict(&input, ambiguity, guess, &raw);
        let was_blk = matches!(self.cache.get(&sid), Some(c) if c.state == SemanticState::Blocked);
        if !s.has_preview && s.last_error.is_none() && v.state != SemanticState::Blocked && was_blk
        {
            return Ok(false);
        }
        let conf = if v.confidence.value().is_finite() {
            v.confidence
        } else {
            Confidence::ZERO
        };
        let mut obs = Observation::basic(v.state, v.wait_reason, SessionSeq(0), conf, judge.name());
        obs.ambiguity = Some(ambiguity);
        obs.rules_state = Some(guess);
        obs.latency_ms = Some(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX));
        obs.needs_human = v.needs_human;
        obs.attention = v.attention;
        obs.attention_reason = v.attention_reason;
        obs.human_question = v.human_question;
        obs.fingerprint = Some(format!("{:016x}", s.fingerprint));
        append_obs(log, &aid, &sid, obs)?;
        self.cache.insert(
            sid,
            CachedState {
                state: v.state,
                fp: Some(s.fingerprint),
                judged_ms: now_ms,
            },
        );
        Ok(true)
    }

    fn clear_recovered(&mut self, node: &NodeV1, log: &dyn EventLog) -> Result<bool, String> {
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

fn append_obs(log: &dyn EventLog, aid: &str, sid: &str, obs: Observation) -> Result<(), String> {
    let (Ok(agent_id), Ok(session_id)) = (AgentId::new(aid), SessionId::new(sid)) else {
        return Err("invalid guardian identity".into());
    };
    let kind = EventKind::ObservationRecorded { observation: obs };
    log.append(NewEvent {
        agent_id,
        session_id,
        execution_id: None,
        source: Source::Observer,
        source_event_id: None,
        kind,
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
    let (aid, sid) = canonical_ids(&node.name);
    let field = |k: &str| g[k].as_str().map(str::trim).filter(|s| !s.is_empty());
    if field("agent_id").is_some_and(|s| s != aid) || field("session_id").is_some_and(|s| s != sid)
    {
        return NodeSample::Skip;
    }
    let st = g["state"].as_str().unwrap_or("");
    if g["enabled"].as_bool() != Some(true) || matches!(st, "standby" | "disabled" | "stopped") {
        return NodeSample::Recovered;
    }
    if !matches!(
        st,
        "live" | "running" | "working" | "idle" | "degraded" | "blocked"
    ) {
        return NodeSample::Skip;
    }
    let prev: Vec<&str> = g["screen_preview"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()))
        .collect();
    let err = field("last_error");
    let act = field("activity")
        .filter(|s| !matches!(s.to_ascii_lowercase().as_str(), "待命" | "standby" | "idle"));
    let raw = if !prev.is_empty() {
        prev.join("\n")
    } else if let Some(e) = err {
        e.into()
    } else if let Some(a) = act {
        a.into()
    } else {
        let empty = g["screen_preview"].as_array().is_some_and(Vec::is_empty);
        return if matches!(st, "live" | "idle") && empty {
            NodeSample::Recovered
        } else {
            NodeSample::Skip
        };
    };
    let tail: String = raw
        .chars()
        .skip(raw.chars().count().saturating_sub(MAX_SCREEN_CHARS))
        .collect();
    let mut h = DefaultHasher::new();
    [
        node.name.as_str(),
        &sid,
        st,
        act.unwrap_or(""),
        err.unwrap_or(""),
        &tail,
    ]
    .hash(&mut h);
    NodeSample::Judge(Sample {
        engine: g["engine"].as_str().map(str::to_string),
        last_error: err.map(str::to_string),
        screen_tail: tail,
        has_preview: !prev.is_empty(),
        fingerprint: h.finish(),
    })
}

fn has_token(s: &str, pat: &str) -> bool {
    let (b, is_w) = (s.as_bytes(), |c: u8| c.is_ascii_alphanumeric() || c == b'_');
    s.match_indices(pat).any(|(i, _)| {
        let j = i + pat.len();
        (pat.starts_with('(') || i == 0 || !is_w(b[i - 1]))
            && (pat.ends_with(')') || j == b.len() || !is_w(b[j]))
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

#[cfg(test)]
#[path = "guardian_judge_tests.rs"]
mod tests;
