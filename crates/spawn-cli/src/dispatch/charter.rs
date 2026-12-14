//! Retype a deployed supervisor charter when the running native session holds an earlier one.

use serde::Deserialize;

use super::{DIGEST_OPENING, Escalation, Facts, Order, Plan, Why, digest, worker};
use crate::supervise::{Charter, SUPERVISOR_SESSION};

const TAG: &str = "charter ";
const KEY_PREFIX: &str = "dispatch-charter-";
pub(super) const ATTEMPTS: usize = 3;

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub(crate) struct Records {
    #[serde(default)]
    pub(crate) start: Option<i64>,
    #[serde(default)]
    pub(crate) given: Option<String>,
    #[serde(default)]
    pub(crate) inputs: Vec<Input>,
    #[serde(default)]
    pub(crate) compacted: Option<i64>,
    #[serde(default)]
    pub(crate) contexts: Vec<Input>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub(crate) struct Input {
    pub(crate) id: i64,
    pub(crate) key: String,
    pub(crate) hash: String,
    #[serde(default)]
    pub(crate) finished_at_ms: Option<i64>,
    #[serde(default)]
    pub(crate) succeeded: Option<bool>,
    #[serde(default)]
    pub(crate) error: Option<String>,
}

struct Held<'a> {
    basis: i64,
    hash: Option<&'a str>,
    unreached: Vec<&'a Input>,
}

impl Records {
    fn held(&self) -> Held<'_> {
        let mut held = Held {
            basis: self.start.unwrap_or(0),
            hash: self.given.as_deref(),
            unreached: Vec::new(),
        };
        for input in &self.inputs {
            if worker::reached_with(input.succeeded, input.error.as_deref()) {
                held = Held {
                    basis: input.id,
                    hash: Some(&input.hash),
                    unreached: Vec::new(),
                };
            } else {
                held.unreached.push(input);
            }
        }
        held
    }
}

pub(super) fn series(key: &str) -> &str {
    key.rsplit_once("-retry-")
        .filter(|(_, n)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        .map_or(key, |(s, _)| s)
}

pub(crate) fn text(deployed: &Charter) -> String {
    format!(
        "{DIGEST_OPENING} your charter changed (charter {}). The text below replaces, in full, \
         the charter you were given earlier in this session; follow it from now on.\n\n{}",
        deployed.hash, deployed.text
    )
}

fn order(supervisor: &Facts, deployed: &Charter) -> Option<Order> {
    let records = supervisor.charter.as_ref()?;
    if !digest::supervisor_idle(supervisor) {
        return None;
    }
    let held = records.held();
    if held.hash == Some(deployed.hash.as_str()) {
        return None;
    }
    let base_key = format!("{KEY_PREFIX}{}-over-{}", deployed.hash, held.basis);
    let attempts = held
        .unreached
        .iter()
        .filter(|i| series(&i.key) == base_key)
        .count();
    if attempts >= ATTEMPTS {
        return None;
    }
    let key = if attempts == 0 {
        base_key
    } else {
        format!("{base_key}-retry-{attempts}")
    };
    Some(digest::supervisor_order(
        key,
        text(deployed),
        vec![format!("{TAG}{}", deployed.hash)],
    ))
}

pub(super) fn give(plan: &mut Plan, rows: &[Facts], deployed: &Charter) {
    let Some(order) = rows
        .iter()
        .find(|f| f.session_id == SUPERVISOR_SESSION)
        .and_then(|sup| order(sup, deployed))
    else {
        return;
    };
    plan.orders
        .retain(|other| other.session_id != SUPERVISOR_SESSION);
    plan.orders.push(order);
}

pub(super) fn escalation(supervisor: &Facts) -> Option<Escalation> {
    let held = supervisor.charter.as_ref()?.held();
    let last = held.unreached.last()?;
    let key = series(&last.key);
    let attempts = held
        .unreached
        .iter()
        .filter(|i| series(&i.key) == key)
        .count();
    if attempts < ATTEMPTS {
        return None;
    }
    let holds = held.hash.map_or_else(
        || "the charter its start gave, which Spawn did not record".to_string(),
        |h| format!("charter {h}"),
    );
    Some(Escalation::new(
        supervisor.session_id.clone(),
        key.trim_start_matches("dispatch-").to_string(),
        Why::Charter,
        format!(
            "the deployed charter {} was never typed into this pane: {attempts} attempts were \
             refused before typing (the last: {}). It is not sent again; this native session \
             still holds {holds}. A handoff gives the new charter, or the owner types it in.",
            last.hash,
            crate::deliver::one_line(last.error.as_deref().unwrap_or("no error"), 200),
        ),
        last.finished_at_ms,
    ))
}

#[cfg(test)]
mod tests {
    use super::{ATTEMPTS, Input, Records, escalation, give, order, series, text};
    use crate::deliver::Work;
    use crate::dispatch::{Facts, decide_with};
    use crate::supervise::Charter;
    use spawn_core::bridge::{MAY_HAVE_TYPED, PANE_NOT_READY};
    use spawn_core::command::CommandAction;
    use spawn_core::event::{ModelProfile, SessionSeq};
    use spawn_core::observation::{Ambiguity, Confidence, Observation, SemanticState};

    const NOW: i64 = 1_793_957_840_000;

    fn idle_sup(charter: Option<Records>) -> Facts {
        let mut obs = Observation::basic(
            SemanticState::Waiting,
            None,
            SessionSeq(1),
            Confidence::new(0.9).unwrap(),
            "jev",
        );
        obs.ambiguity = Some(Ambiguity::TurnStoppedIdle);
        Facts {
            session_id: "session_supervisor".into(),
            agent_id: "agent_supervisor".into(),
            live: true,
            execution_id: Some("exec_1".into()),
            watch: crate::dispatch::BridgeWatch::Watched,
            end_cause: None,
            observation: Some(obs),
            observation_event_id: Some(10),
            observation_at_ms: Some(NOW - 1_000),
            evidence_seq: Some(1),
            episode: None,
            stops: Vec::new(),
            command_state: crate::dispatch::DispatchCommandState::Idle,
            dispatched: Vec::new(),
            told: std::collections::BTreeSet::new(),
            last_delivery: None,
            model: ModelProfile::Default,
            resumed_young: 0,
            failed_resume: None,
            turn_ended: true,
            turn_seq: None,
            checkpoint: None,
            charter,
            jobs: Vec::new(),
            recovered: None,
            engine: None,
            model_label: None,
            last_liveness_recovery_ms: None,
        }
    }

    #[test]
    fn charter_rollout_retry_may_have_typed_and_escalation_contract() {
        let deployed = Charter::of("You are the Spawn supervisor (new).".into());
        let earlier = Charter::of("You are the Spawn supervisor (old).".into());
        assert!(text(&deployed).contains("supervisor (new)"));

        let matching = Records {
            start: Some(1),
            given: Some(deployed.hash.clone()),
            inputs: Vec::new(),
            compacted: None,
            contexts: Vec::new(),
        };
        assert!(order(&idle_sup(Some(matching)), &deployed).is_none());

        let old = Records {
            start: Some(1),
            given: Some(earlier.hash.clone()),
            inputs: Vec::new(),
            compacted: None,
            contexts: Vec::new(),
        };
        let ord = order(&idle_sup(Some(old.clone())), &deployed).unwrap();
        assert!(matches!(ord.action, CommandAction::Input { .. }));

        let may_typed = Records {
            start: Some(1),
            given: Some(earlier.hash.clone()),
            inputs: vec![Input {
                id: 2,
                key: ord.key.clone(),
                hash: deployed.hash.clone(),
                finished_at_ms: Some(NOW),
                succeeded: Some(false),
                error: Some(MAY_HAVE_TYPED.into()),
            }],
            compacted: None,
            contexts: Vec::new(),
        };
        assert!(order(&idle_sup(Some(may_typed)), &deployed).is_none());

        let base_key = series(&ord.key).to_string();
        let exhausted = Records {
            start: Some(1),
            given: Some(earlier.hash),
            inputs: (0..ATTEMPTS)
                .map(|i| Input {
                    id: i64::try_from(i).unwrap() + 1,
                    key: format!("{base_key}-retry-{i}"),
                    hash: deployed.hash.clone(),
                    finished_at_ms: Some(NOW),
                    succeeded: Some(false),
                    error: Some(PANE_NOT_READY.into()),
                })
                .collect(),
            compacted: None,
            contexts: Vec::new(),
        };
        assert!(escalation(&idle_sup(Some(exhausted))).is_some());

        let mut plan = decide_with(
            &[idle_sup(Some(old))],
            &Work::default(),
            &[],
            true,
            NOW,
            "spawn",
        );
        give(
            &mut plan,
            &[idle_sup(Some(Records {
                start: Some(1),
                given: None,
                inputs: Vec::new(),
                compacted: None,
                contexts: Vec::new(),
            }))],
            &deployed,
        );
        assert!(!plan.orders.is_empty());
    }
}
