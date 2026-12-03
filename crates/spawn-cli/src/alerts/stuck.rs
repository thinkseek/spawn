//! `agent_stuck`: the Observer's judgements of each session, the task a
//! worker holds, and what the supervisor has to dispatch.

use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

use crate::remote_redispatch::watchdog::WatchdogSnapshot;

use super::state::{Dispatch, Event, Mission, Monitor};
use super::tasks::{HELD, PART_DONE, ephemeral, restart_command};

/// The Observer's own attention threshold: a `stuck` judgement at or above
/// it says the agent loops or makes no progress.
pub(crate) const LIKELY: f64 = 0.5;

/// What a stuck `observation` adds to its alert (issue #80): the
/// execution it is of (`execution_event`, which a judgement of the alert
/// holds the session for), and why the model was asked: its `ambiguity`
/// and how long before it the engine last moved (its evidence's
/// `progress_ms`, as `progress_secs`), in the `evidence` and the `text`
/// when the observation records them.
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
        (Some(ambiguity), Some(secs)) => {
            format!("{text} ({ambiguity}, last progress {secs} s before)")
        }
        (Some(ambiguity), None) => format!("{text} ({ambiguity})"),
        (None, Some(secs)) => format!("{text} (last progress {secs} s before)"),
        (None, None) => text,
    }
}

fn supervisor_idle_is_healthy(dispatch: Option<&[String]>) -> bool {
    let Some(work) = dispatch else {
        // An unread plan is unknown, not evidence that the supervisor has no
        // runnable work. It keeps the old judgement-driven behavior.
        return false;
    };
    // For the supervisor's own queue, the pending dispatch items are the
    // runnable work and it has no active task slot of its own. An empty plan
    // therefore takes the watchdog's zero-work precedence path and can
    // never be classified as stuck merely because an Observer said so.
    let snapshot = WatchdogSnapshot::new(work.len(), 0);
    snapshot.is_zero_work()
        && matches!(
            snapshot.verdict(),
            crate::remote_redispatch::watchdog::WatchdogVerdict::HealthyIdle
        )
}

impl Monitor {
    /// Every session's latest judgement: a stuck one fires once, a calm one
    /// clears, and so does the end of the session's current execution,
    /// whatever its cause. An ended session fires nothing: the Observer
    /// judges once more after every end, so a judgement can be newer than
    /// the end it follows, and a restart that reads an old stuck judgement
    /// of a session that has ended must not open it again.
    ///
    /// A stuck judgement is a claim that someone must act (objective 057),
    /// so it fires nothing for an agent that waits because nothing is its
    /// to do: an ephemeral worker ([`ephemeral`]) whose task is past its part ([`PART_DONE`]: it waits
    /// for the gate, a reviewer, its landing or the owner's hold; its open
    /// alert cleared at the task record that moved it, [`Self::task_record`])
    /// and the supervisor with nothing to dispatch ([`Self::supervisor_work`];
    /// its open alert clears then). A worker's alert names its task and the
    /// one command that acts on it, `spawn task restart --id <task>` (a
    /// delivered task: the only one a restart takes).
    ///
    /// A session whose `agent_stuck` the owner judged `false`, `stale` or
    /// `duplicate` fires none until its stuck stretch ends (issue #80: each
    /// judgement opened the same claim again under the next observation's
    /// key within seconds): a latest judgement under 0.5, a rules one with
    /// no `stuck`, the end of its execution, or a current execution other
    /// than the judged alert's. A judge that gave no score ends nothing.
    /// The alert says which ambiguity sent the session to the model judge
    /// and how long before that judgement the engine last moved, as the
    /// observation records them (`ambiguity`, its evidence's
    /// `progress_ms`).
    fn push_clears(open: Vec<String>, evidence: &Value, out: &mut Vec<Event>) {
        for key in open {
            out.push(Event::Clear {
                key,
                evidence: evidence.clone(),
            });
        }
    }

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
            "state": judgement["state"], "judge": judgement["judge"],
            "event_id": event_id,
        });
        let mut text = format!(
            "{session} is stuck ({stuck:.2}): {}",
            judgement["state"].as_str().unwrap_or("unknown")
        );
        text = stuck_context(observation, &mut evidence, text);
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
        out.push(Event::Fire {
            key: format!("agent_stuck:{session}:{event_id}"),
            kind: "agent_stuck",
            subject: session.to_string(),
            evidence,
            text,
            notice: false,
        });
    }

    pub(super) fn observe(&mut self, observations: &Value, out: &mut Vec<Event>) {
        for observation in observations.as_array().into_iter().flatten() {
            let session = observation["session_id"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let event_id = observation["event_id"].as_i64().unwrap_or_default();
            let judgement = &observation["observation"];
            let stuck = judgement["stuck"].as_f64();
            let open = self.open_keys("agent_stuck", &session);
            let ended = observation["ended_event"].as_i64();
            let judged = self.stuck_held(&session, observation);
            let is_supervisor = session == crate::supervise::SUPERVISOR_SESSION;
            let held = (!is_supervisor)
                .then(|| {
                    observation["agent_id"]
                        .as_str()
                        .and_then(|agent| self.held_task(agent))
                })
                .flatten();
            let done = held.as_ref().is_some_and(|(_, state)| {
                PART_DONE.contains(&state.as_str())
                    && observation["agent_id"].as_str().is_some_and(ephemeral)
            });
            // A resident's task past its part is history, not what it is
            // stuck on: its alert names a task in work only.
            let held = held.filter(|(_, state)| done || !PART_DONE.contains(&state.as_str()));
            let dispatch = is_supervisor.then(|| self.supervisor_work()).flatten();
            let idle_supervisor = supervisor_idle_is_healthy(dispatch.as_deref());
            if let Some(ended) = ended {
                Self::push_clears(
                    open,
                    &json!({"event_id": ended, "cause": observation["ended_cause"]}),
                    out,
                );
            } else if stuck.is_some_and(|stuck| stuck < LIKELY) {
                Self::push_clears(open, &json!({"stuck": stuck, "event_id": event_id}), out);
            } else if stuck.is_none()
                && judgement["judge"] == "rules"
                && judgement["state"] == "WORKING"
            {
                Self::push_clears(
                    open,
                    &json!({"event_id": event_id, "judge": "rules", "state": judgement["state"]}),
                    out,
                );
            } else if let Some(progress_event) = observation["progress_event"].as_i64() {
                Self::push_clears(
                    open,
                    &json!({
                        "event_id": progress_event,
                        "observation_event_id": event_id,
                        "progress_event": progress_event,
                    }),
                    out,
                );
            } else if done {
                // Its task's record cleared it; one still open (a record
                // read before a restart) clears at a later judgement.
                let (task, state) = held.clone().unwrap_or_default();
                Self::push_clears(
                    open,
                    &json!({"event_id": event_id, "task": task, "task_state": state}),
                    out,
                );
            } else if idle_supervisor {
                Self::push_clears(
                    open,
                    &json!({"event_id": self.watermark, "nothing_to_dispatch": true}),
                    out,
                );
            } else if open.is_empty()
                && !judged
                && !self.stuck_dwell_blocked(judgement)
                && let Some(stuck) = stuck.filter(|s| *s >= LIKELY)
            {
                Self::fire_stuck(
                    &session,
                    event_id,
                    stuck,
                    observation,
                    held.as_ref(),
                    dispatch.as_deref(),
                    out,
                );
            }
        }
    }

    /// Whether `session`'s judged stuck stretch (issue #80) still holds at
    /// its latest `observation`: ended by a judgement under 0.5, a rules
    /// judgement with no `stuck`, the end of its execution, or a current
    /// execution other than the judged alert's; a judge that gave no score
    /// ends nothing.
    fn stuck_held(&mut self, session: &str, observation: &Value) -> bool {
        let judgement = &observation["observation"];
        let stuck = judgement["stuck"].as_f64();
        let execution = observation["execution_event"].as_i64();
        let over = observation["ended_event"].is_i64()
            || stuck.is_some_and(|stuck| stuck < LIKELY)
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

    /// The task `agent` holds: its latest delivered or later ([`HELD`]),
    /// with its state. A task only assigned is not with the worker yet.
    fn held_task(&self, agent: &str) -> Option<(i64, String)> {
        self.tasks
            .iter()
            .filter(|(_, task)| task.agent == agent)
            .filter_map(|(id, task)| {
                task.state
                    .as_deref()
                    .filter(|state| HELD.contains(state))
                    .map(|state| (*id, state.to_string()))
            })
            .max_by_key(|(id, _)| *id)
    }

    /// What the supervisor has to dispatch, from the last read of its plan
    /// ([`Self::read_supervisor`]) and the step's own fold: a question to
    /// the owner, a pending or told escalation (a worker's own judgement
    /// excepted while that worker holds a task: its work, which its own
    /// alert names), and a mission waiting for it to assign its first task
    /// (open or active, not halted, not the integrator's gate, no task
    /// yet). Empty: nothing to dispatch. `None` when its plan was not read.
    fn supervisor_work(&self) -> Option<Vec<String>> {
        let read = self.supervisor.as_ref()?;
        let mut work = Vec::new();
        if read.question {
            work.push("a question to the owner".to_string());
        }
        for item in &read.items {
            let workers = item.judgement
                && item.agent.as_deref().is_some_and(|agent| {
                    self.held_task(agent).is_some_and(|(_, state)| {
                        ephemeral(agent) || !PART_DONE.contains(&state.as_str())
                    })
                });
            if !workers {
                work.push(format!("escalation {}", item.tag));
            }
        }
        let mut missions: Vec<(&i64, &Mission)> = self.missions.iter().collect();
        missions.sort_by_key(|(id, _)| **id);
        for (id, mission) in missions {
            let waiting = matches!(mission.state.as_str(), "open" | "active")
                && mission.halted.is_none()
                && mission.accept.as_deref() != Some("gate")
                && !self.tasks.values().any(|task| task.mission == *id);
            if waiting {
                work.push(format!("mission #{id} waits for its first task"));
            }
        }
        Some(work)
    }

    /// Read what the supervisor has to dispatch, when its `agent_stuck`
    /// depends on it: its latest judgement (in `observations`) is stuck and
    /// its execution has not ended, or its alert is open. At most once per
    /// `SPAWN_ALERT_CHECK_SECS`; a read that fails is said, and its
    /// judgement alone decides until the next.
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
            .filter(|observation| observation["session_id"] == session)
            .any(|observation| {
                observation["ended_event"].is_null()
                    && observation["observation"]["stuck"]
                        .as_f64()
                        .is_some_and(|stuck| stuck >= LIKELY)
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
                // An order no task can meet is said once in this process,
                // by the first read of the plan: this one, at times.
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
