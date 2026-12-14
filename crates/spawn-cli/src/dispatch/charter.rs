//! A changed charter reaches the running supervisor
//! (docs/fleet-architecture.md §3, the supervisor).
//!
//! The supervisor's charter is the prompt of a new native session. A resume
//! (after an engine exit, a crash or a reboot), a restarted `spawn loop` and
//! a compaction all keep the native session, and with it the charter it
//! holds: a deployed change to `supervise::charter` would wait for the next
//! handoff. So the charter a native session holds is a record, and the
//! dispatcher compares it with the one this build writes
//! ([`Charter::deployed`]):
//!
//! - the start that began the session recorded the hash of the charter it
//!   gave (`CommandAction::Start`'s `charter`); a start that recorded none (a
//!   person's, or one from before the record) gave no known charter;
//! - a charter input the dispatcher typed into that session since (an input
//!   tagged `charter <hash>` that succeeded, or failed after typing may have
//!   begun) replaced it: the newest one is what the session holds.
//!
//! When that differs from the deployed charter, the dispatcher types the
//! deployed one in at the supervisor's next idle prompt, through the same
//! path as a digest, which waits for the pass after: one input, keyed
//! `dispatch-charter-<hash>-over-<command>` where `<command>` is the record it
//! replaces (the start, or the charter input before it), so a restarted loop
//! submits the same key and a charter that comes back after a revert is
//! typed again over the one that replaced it. Once typed, the record says
//! the session holds it, and nothing is sent again for it, whatever
//! restarts; a new native session started with it holds it from its start.
//!
//! An attempt refused before anything was typed (a pane not ready, an
//! execution gone) told the supervisor nothing: it is sent again under
//! `<key>-retry-<n>` at an idle prompt judged on a fact after it (its
//! `command.finished` is one), [`ATTEMPTS`] times in all, then escalated as
//! never typed. One that may have typed is not typed again.
//!
//! Every decision rests on those records and on the supervisor's current
//! judgement, never on the time or the pane's text (docs/design.md §14).

use serde::Deserialize;
use spawn_core::command::CommandAction;

use super::{DIGEST_OPENING, Escalation, Facts, Order, Plan, Why, digest, worker};
use crate::supervise::{Charter, SUPERVISOR_AGENT, SUPERVISOR_SESSION};

/// What a charter input files with its command: `charter <hash>`.
const TAG: &str = "charter ";

/// Idempotency-key prefix of every charter input.
const KEY_PREFIX: &str = "dispatch-charter-";

/// Attempts at typing one charter that typed nothing, before it is
/// escalated instead.
pub(super) const ATTEMPTS: usize = 3;

/// The records of the charter the supervisor's current native session
/// holds, as `dispatch_facts` returns them (its `charter`).
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub(crate) struct Records {
    /// The start that began the current native session: the command of the
    /// execution that first named it.
    #[serde(default)]
    pub(crate) start: Option<i64>,
    /// The hash of the charter that start gave; `None` when it recorded
    /// none.
    #[serde(default)]
    pub(crate) given: Option<String>,
    /// The dispatcher's charter inputs into the session since that start,
    /// oldest first.
    #[serde(default)]
    pub(crate) inputs: Vec<Input>,
    /// The latest compaction of the native session (`session.compacted`'s
    /// event id), if any (crate::dispatch's `context_view`).
    #[serde(default)]
    pub(crate) compacted: Option<i64>,
    /// The dispatcher's coordinator-view inputs into the session since that
    /// start (`context <digest>` tags, the digest in `hash`), oldest first.
    #[serde(default)]
    pub(crate) contexts: Vec<Input>,
}

/// One charter input the dispatcher sent, with its outcome.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub(crate) struct Input {
    pub(crate) id: i64,
    pub(crate) key: String,
    /// The hash its `charter <hash>` tag names.
    pub(crate) hash: String,
    #[serde(default)]
    pub(crate) finished_at_ms: Option<i64>,
    /// `None` while in flight.
    #[serde(default)]
    pub(crate) succeeded: Option<bool>,
    #[serde(default)]
    pub(crate) error: Option<String>,
}

/// The charter a native session holds, from its records.
struct Held<'a> {
    /// The record it came from: the charter input that typed it, or the
    /// start (0 when the log names none).
    basis: i64,
    /// Its hash; `None`: a start that recorded none.
    hash: Option<&'a str>,
    /// Charter inputs after `basis`, every one refused before typing.
    unreached: Vec<&'a Input>,
}

impl Records {
    /// What the session holds: the newest charter input that reached it
    /// (or may have), else what its start gave.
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

/// The key a charter input's attempts share: its own, without
/// `-retry-<n>`.
pub(super) fn series(key: &str) -> &str {
    key.rsplit_once("-retry-")
        .filter(|(_, n)| !n.is_empty() && n.bytes().all(|byte| byte.is_ascii_digit()))
        .map_or(key, |(series, _)| series)
}

/// The text typed in: a line that says the charter changed and replaces the
/// earlier one, then the charter. It opens like a digest, so nothing reads
/// it as a person's answer.
pub(crate) fn text(deployed: &Charter) -> String {
    format!(
        "{DIGEST_OPENING} your charter changed (charter {}). The text below replaces, in full, \
the charter you were given earlier in this session; follow it from now on.\n\n{}",
        deployed.hash, deployed.text
    )
}

/// The input that gives the idle supervisor the `deployed` charter, when its
/// native session holds another and no attempt at it is spent.
fn order(supervisor: &Facts, deployed: &Charter) -> Option<Order> {
    let records = supervisor.charter.as_ref()?;
    // Live, nothing in flight, at its prompt on a judgement that covers its
    // latest fact: an attempt that failed finished before that fact.
    if !digest::supervisor_idle(supervisor) {
        return None;
    }
    let held = records.held();
    if held.hash == Some(deployed.hash.as_str()) {
        return None;
    }
    let key = format!("{KEY_PREFIX}{}-over-{}", deployed.hash, held.basis);
    let attempts = held
        .unreached
        .iter()
        .filter(|input| series(&input.key) == key)
        .count();
    if attempts >= ATTEMPTS {
        return None;
    }
    let key = if attempts == 0 {
        key
    } else {
        format!("{key}-retry-{attempts}")
    };
    Some(Order {
        agent_id: SUPERVISOR_AGENT.to_string(),
        session_id: SUPERVISOR_SESSION.to_string(),
        key,
        action: CommandAction::Input {
            text: text(deployed),
            tags: vec![format!("{TAG}{}", deployed.hash)],
        },
        task: None,
    })
}

/// Give the supervisor the `deployed` charter if its native session holds
/// another ([`order`]): the input takes this pass's turn at its prompt, and
/// a digest due now waits, its items still pending, for the next.
pub(super) fn give(plan: &mut Plan, rows: &[Facts], deployed: &Charter) {
    let Some(order) = rows
        .iter()
        .find(|facts| facts.session_id == SUPERVISOR_SESSION)
        .and_then(|supervisor| order(supervisor, deployed))
    else {
        return;
    };
    plan.orders
        .retain(|other| other.session_id != SUPERVISOR_SESSION);
    plan.orders.push(order);
}

/// The escalation for a charter never typed in: the latest charter input's
/// attempts since what the session holds were all refused before typing,
/// [`ATTEMPTS`] of them. From the records alone, so the attention view,
/// which does not know the deployed charter, shows the same item.
pub(super) fn escalation(supervisor: &Facts) -> Option<Escalation> {
    let records = supervisor.charter.as_ref()?;
    let held = records.held();
    let last = held.unreached.last()?;
    let key = series(&last.key);
    let attempts = held
        .unreached
        .iter()
        .filter(|input| series(&input.key) == key)
        .count();
    if attempts < ATTEMPTS {
        return None;
    }
    let holds = held.hash.map_or_else(
        || "the charter its start gave, which Spawn did not record".to_string(),
        |hash| format!("charter {hash}"),
    );
    Some(Escalation {
        session_id: supervisor.session_id.clone(),
        id: key.trim_start_matches("dispatch-").to_string(),
        why: Why::Charter,
        line: format!(
            "the deployed charter {} was never typed into this pane: {attempts} attempts were \
             refused before typing (the last: {}). It is not sent again; this native session \
             still holds {holds}. A handoff gives the new charter, or the owner types it in.",
            last.hash,
            crate::deliver::one_line(last.error.as_deref().unwrap_or("no error"), 200),
        ),
        since_ms: last.finished_at_ms,
    })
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
