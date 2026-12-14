//! `agent_stuck` alerts from Observer judgements, worker task state, and supervisor dispatch plans.

use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

use crate::remote_redispatch::watchdog::{WatchdogSnapshot, WatchdogVerdict};

use super::state::{Dispatch, Event, Mission, Monitor};
use super::tasks::{HELD, PART_DONE, ephemeral, restart_command};

pub(crate) const LIKELY: f64 = 0.5;

fn stuck_context(observation: &Value, evidence: &mut Value, text: String) -> String {
    if let Some(execution) = observation["execution_event"].as_i64() {
        evidence["execution_event"] = json!(execution);
    }
    let judgement = &observation["observation"];
    let ambiguity = judgement["ambiguity"].as_str();
    let progress_secs = judgement["evidence"]["progress_ms"]
        .as_u64()
        .map(|ms| ms / 1000);
    if let Some(ambiguity) = ambiguity {
        evidence["ambiguity"] = json!(ambiguity);
    }
    if let Some(secs) = progress_secs {
        evidence["progress_secs"] = json!(secs);
    }
    match (ambiguity, progress_secs) {
        (Some(a), Some(s)) => format!("{text} ({a}, last progress {s} s before)"),
        (Some(a), None) => format!("{text} ({a})"),
        (None, Some(s)) => format!("{text} (last progress {s} s before)"),
        (None, None) => text,
    }
}

fn supervisor_idle_is_healthy(dispatch: Option<&[String]>) -> bool {
    dispatch.is_some_and(|work| {
        let snapshot = WatchdogSnapshot::new(work.len(), 0);
        snapshot.is_zero_work() && matches!(snapshot.verdict(), WatchdogVerdict::HealthyIdle)
    })
}

impl Monitor {
    fn stuck_dwell_blocked(&self, judgement: &Value) -> bool {
        let min_ms = match judgement["ambiguity"].as_str() {
            Some("turn_stopped_idle") => self.settings.stuck_idle_dwell_ms,
            Some("quiet_live") => self.settings.stuck_quiet_dwell_ms,
            _ => return false,
        };
        judgement["evidence"]["quiet_ms"]
            .as_i64()
            .or_else(|| judgement["evidence"]["progress_ms"].as_i64())
            .is_some_and(|ms| ms < min_ms)
    }

    fn fire_stuck(
        session: &str,
        event_id: i64,
        stuck: f64,
        observation: &Value,
        held: Option<&(i64, String)>,
        dispatch: Option<&[String]>,
        out: &mut Vec<Event>,
    ) {
        let judgement = &observation["observation"];
        let mut evidence = json!({
            "agent_id": observation["agent_id"], "stuck": stuck,
            "state": judgement["state"], "judge": judgement["judge"], "event_id": event_id,
        });
        let mut text = stuck_context(
            observation,
            &mut evidence,
            format!(
                "{session} is stuck ({stuck:.2}): {}",
                judgement["state"].as_str().unwrap_or("unknown")
            ),
        );
        if let Some((task, state)) = held {
            let command = (state == "delivered").then(|| restart_command(*task));
            evidence["task"] = json!(task);
            evidence["task_state"] = json!(state);
            evidence["command"] = json!(command);
            text = format!("{text} on task #{task} ({state})");
            if let Some(command) = &command {
                text = format!("{text}; `{command}` gives it a fresh execution");
            }
        }
        if let Some(dispatch) = dispatch {
            evidence["dispatch"] = json!(dispatch);
            text = format!("{text}; it has to dispatch: {}", dispatch.join(", "));
        }
        out.push(Event::fire(
            format!("agent_stuck:{session}:{event_id}"),
            "agent_stuck",
            session,
            evidence,
            text,
        ));
    }

    pub(super) fn observe(&mut self, observations: &Value, out: &mut Vec<Event>) {
        for obs in observations.as_array().into_iter().flatten() {
            let session = obs["session_id"].as_str().unwrap_or_default().to_string();
            let event_id = obs["event_id"].as_i64().unwrap_or_default();
            let judgement = &obs["observation"];
            let stuck = judgement["stuck"].as_f64();
            let open = self.open_keys("agent_stuck", &session);
            let judged = self.stuck_held(&session, obs);
            let is_supervisor = session == crate::supervise::SUPERVISOR_SESSION;
            let held = (!is_supervisor)
                .then(|| obs["agent_id"].as_str().and_then(|a| self.held_task(a)))
                .flatten();
            let done = held.as_ref().is_some_and(|(_, st)| {
                PART_DONE.contains(&st.as_str()) && obs["agent_id"].as_str().is_some_and(ephemeral)
            });
            let held = held.filter(|(_, st)| done || !PART_DONE.contains(&st.as_str()));
            let dispatch = is_supervisor.then(|| self.supervisor_work()).flatten();
            let clear_ev = if let Some(ended) = obs["ended_event"].as_i64() {
                Some(json!({"event_id": ended, "cause": obs["ended_cause"]}))
            } else if stuck.is_some_and(|s| s < LIKELY) {
                Some(json!({"stuck": stuck, "event_id": event_id}))
            } else if stuck.is_none()
                && judgement["judge"] == "rules"
                && judgement["state"] == "WORKING"
            {
                Some(json!({"event_id": event_id, "judge": "rules", "state": judgement["state"]}))
            } else if let Some(pe) = obs["progress_event"].as_i64() {
                Some(
                    json!({"event_id": pe, "observation_event_id": event_id, "progress_event": pe}),
                )
            } else if done {
                let (task, state) = held.clone().unwrap_or_default();
                Some(json!({"event_id": event_id, "task": task, "task_state": state}))
            } else if supervisor_idle_is_healthy(dispatch.as_deref()) {
                Some(json!({"event_id": self.watermark, "nothing_to_dispatch": true}))
            } else {
                None
            };
            if let Some(ev) = clear_ev {
                Self::clear_keys(open, &ev, out);
            } else if open.is_empty()
                && !judged
                && !self.stuck_dwell_blocked(judgement)
                && let Some(stuck) = stuck.filter(|s| *s >= LIKELY)
            {
                Self::fire_stuck(
                    &session,
                    event_id,
                    stuck,
                    obs,
                    held.as_ref(),
                    dispatch.as_deref(),
                    out,
                );
            }
        }
    }

    fn stuck_held(&mut self, session: &str, observation: &Value) -> bool {
        let judgement = &observation["observation"];
        let stuck = judgement["stuck"].as_f64();
        let execution = observation["execution_event"].as_i64();
        let over = observation["ended_event"].is_i64()
            || stuck.is_some_and(|s| s < LIKELY)
            || (stuck.is_none() && judgement["judge"] == "rules")
            || observation["progress_event"].is_i64()
            || self.stuck_judged.get(session).is_some_and(|held| {
                held.zip(execution)
                    .is_some_and(|(held, current)| held != current)
            });
        if over {
            self.stuck_judged.remove(session);
        }
        self.stuck_judged.contains_key(session)
    }

    fn held_task(&self, agent: &str) -> Option<(i64, String)> {
        self.tasks
            .iter()
            .filter(|(_, t)| t.agent == agent)
            .filter_map(|(id, t)| {
                t.state
                    .as_deref()
                    .filter(|s| HELD.contains(s))
                    .map(|s| (*id, s.to_string()))
            })
            .max_by_key(|(id, _)| *id)
    }

    fn supervisor_work(&self) -> Option<Vec<String>> {
        let read = self.supervisor.as_ref()?;
        let mut work = Vec::new();
        if read.question {
            work.push("a question to the owner".to_string());
        }
        for item in &read.items {
            let workers = item.judgement
                && item.agent.as_deref().is_some_and(|agent| {
                    self.held_task(agent).is_some_and(|(_, st)| {
                        ephemeral(agent) || !PART_DONE.contains(&st.as_str())
                    })
                });
            if !workers {
                work.push(format!("escalation {}", item.tag));
            }
        }
        let mut missions: Vec<(&i64, &Mission)> = self.missions.iter().collect();
        missions.sort_by_key(|(id, _)| **id);
        for (id, m) in missions {
            if matches!(m.state.as_str(), "open" | "active")
                && m.halted.is_none()
                && m.accept.as_deref() != Some("gate")
                && !self.tasks.values().any(|t| t.mission == *id)
            {
                work.push(format!("mission #{id} waits for its first task"));
            }
        }
        Some(work)
    }

    pub(super) fn read_supervisor(
        &mut self,
        store: &PostgresStore,
        now: i64,
        observations: &Value,
        lines: &mut Vec<String>,
    ) {
        let session = crate::supervise::SUPERVISOR_SESSION;
        let stuck = observations
            .as_array()
            .into_iter()
            .flatten()
            .filter(|o| o["session_id"] == session)
            .any(|o| {
                o["ended_event"].is_null()
                    && o["observation"]["stuck"]
                        .as_f64()
                        .is_some_and(|s| s >= LIKELY)
            });
        if !stuck && self.open_keys("agent_stuck", session).is_empty() {
            self.supervisor_due_ms = 0;
            return;
        }
        if now < self.supervisor_due_ms {
            return;
        }
        self.supervisor_due_ms = now.saturating_add(self.settings.check_ms);
        match crate::serve::attention::supervisor_dispatch(store) {
            Ok(value) => {
                lines.extend(
                    value["lines"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .filter(|line| !line.starts_with("dispatch: stalls:"))
                        .map(str::to_string),
                );
                self.supervisor = Some(Dispatch::from_value(&value));
            }
            Err(error) => {
                self.supervisor = None;
                lines.push(format!("alerts: the supervisor's dispatch: {error}"));
            }
        }
    }
}

#[cfg(test)]
mod watchdog_compatibility_tests {
    use super::supervisor_idle_is_healthy;

    #[test]
    fn empty_supervisor_plan_clears_stuck_but_unread_or_nonempty_does_not() {
        assert!(!supervisor_idle_is_healthy(None));
        assert!(supervisor_idle_is_healthy(Some(&[])));
        assert!(!supervisor_idle_is_healthy(Some(&[
            "mission #7 waits for its first task".to_string()
        ])));
    }
}
