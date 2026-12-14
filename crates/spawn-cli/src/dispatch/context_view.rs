//! A compacted supervisor is re-grounded at its next idle prompt
//! (docs/fleet-architecture.md §3, the supervisor).
//!
//! When the engine compacts the supervisor's context (Claude Code's
//! `compact_boundary`, recorded `session.compacted`), what it held of the
//! fleet is now a summary of a summary. Mirroring the charter retype rule
//! ([`super::charter`]), the dispatcher types the bounded coordinator view
//! ([`crate::coord_view`]) in at the supervisor's next idle prompt, once per
//! compaction: one input keyed `dispatch-context-after-<event>`, `<event>`
//! the compaction's record, tagged `context <digest>` with the view it
//! types, so a restarted loop submits the same key and the session's
//! records say which view it holds.
//!
//! An attempt refused before anything was typed told it nothing: it is sent
//! again under `<key>-retry-<n>` at a later idle prompt, [`ATTEMPTS`] times
//! in all, then left (the next handoff gives the view anyway). A charter
//! input due in the same pass goes first: the view waits for the pass after.

use spawn_core::command::CommandAction;

use super::charter::{ATTEMPTS, series};
use super::{DIGEST_OPENING, Facts, Order, Plan, digest, worker};
use crate::coord_view::CoordinatorView;
use crate::supervise::{SUPERVISOR_AGENT, SUPERVISOR_SESSION};

/// Idempotency-key prefix of every coordinator-view input.
const KEY_PREFIX: &str = "dispatch-context-after-";

/// The key under which the supervisor is next given the view, when its
/// native session compacted since the last view that reached it (or may
/// have) and it sits idle; none otherwise, or once [`ATTEMPTS`] attempts
/// at this compaction typed nothing.
pub(super) fn due(supervisor: &Facts) -> Option<String> {
    let records = supervisor.charter.as_ref()?;
    let compacted = records.compacted?;
    if !digest::supervisor_idle(supervisor) {
        return None;
    }
    let key = format!("{KEY_PREFIX}{compacted}");
    let tries: Vec<_> = records
        .contexts
        .iter()
        .filter(|input| series(&input.key) == key)
        .collect();
    if tries
        .iter()
        .any(|input| worker::reached_with(input.succeeded, input.error.as_deref()))
    {
        return None;
    }
    match tries.len() {
        0 => Some(key),
        attempts if attempts < ATTEMPTS => Some(format!("{key}-retry-{attempts}")),
        _ => None,
    }
}

/// The text typed in: a line that says the context was compacted and what
/// replaces it, then the view. It opens like a digest, so nothing reads it
/// as a person's answer.
pub(crate) fn text(view: &CoordinatorView) -> String {
    format!(
        "{DIGEST_OPENING} your session's context was compacted. Re-ground on this coordinator \
view ({}), rebuilt from the log: it replaces what you held of the fleet's state.\n\n{}",
        view.tag(),
        view.text
    )
}

/// Give the idle supervisor the coordinator view `view` reads, when its
/// native session compacted since the last one it holds ([`due`]): the
/// input takes this pass's turn at its prompt, and a digest due now waits.
/// A charter input already planned keeps the turn. Returns a log line when
/// the view could not be read (nothing is typed then).
pub(super) fn give(
    plan: &mut Plan,
    rows: &[Facts],
    view: impl FnOnce() -> Result<CoordinatorView, String>,
) -> Option<String> {
    let supervisor = rows
        .iter()
        .find(|facts| facts.session_id == SUPERVISOR_SESSION)?;
    if plan.orders.iter().any(|order| {
        order.session_id == SUPERVISOR_SESSION && order.key.starts_with("dispatch-charter-")
    }) {
        return None;
    }
    let key = due(supervisor)?;
    let view = match view() {
        Ok(view) => view,
        Err(error) => return Some(format!("dispatch: {key}: {error}; tried again next pass")),
    };
    plan.orders
        .retain(|other| other.session_id != SUPERVISOR_SESSION);
    plan.orders.push(Order {
        agent_id: SUPERVISOR_AGENT.to_string(),
        session_id: SUPERVISOR_SESSION.to_string(),
        key,
        action: CommandAction::Input {
            text: text(&view),
            tags: vec![view.tag()],
        },
        task: None,
    });
    None
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use spawn_core::command::CommandAction;
    use spawn_core::event::SessionSeq;
    use spawn_core::observation::{Ambiguity, Confidence, Observation, SemanticState};

    use super::{due, give};
    use crate::coord_view::{CoordinatorView, ViewInputs};
    use crate::dispatch::{Facts, Plan};

    fn sup(compacted: Option<i64>, contexts: &[(i64, &str, Option<bool>, Option<&str>)]) -> Facts {
        let ctxs: Vec<_> = contexts
            .iter()
            .map(|(id, key, ok, err)| json!({"id": id, "key": key, "hash": "sha256:00", "succeeded": ok, "error": err}))
            .collect();
        let mut f: Facts = serde_json::from_value(json!({
            "session_id": "session_supervisor", "agent_id": "agent_supervisor", "live": true,
            "execution_id": "exec_9", "evidence_seq": 9, "observation_event_id": 50, "observation_at_ms": 1,
            "charter": {"start": 40, "given": null, "inputs": [], "compacted": compacted, "contexts": ctxs}
        })).unwrap();
        let mut obs = Observation::basic(
            SemanticState::Waiting,
            None,
            SessionSeq(9),
            Confidence::new(0.9).unwrap(),
            "jev",
        );
        obs.ambiguity = Some(Ambiguity::TurnStoppedIdle);
        f.observation = Some(obs);
        f.turn_ended = true;
        f
    }

    #[test]
    fn context_view_compaction_and_retry_contract() {
        assert!(due(&sup(None, &[])).is_none());
        let key = due(&sup(Some(45), &[])).unwrap();
        let mut plan = Plan::default();
        give(&mut plan, &[sup(Some(45), &[])], || {
            Ok(CoordinatorView::of(&ViewInputs::default()))
        });
        assert_eq!(plan.orders.len(), 1);
        assert!(matches!(plan.orders[0].action, CommandAction::Input { .. }));

        let mut plan2 = Plan::default();
        give(
            &mut plan2,
            &[sup(Some(45), &[(51, &key, Some(true), None)])],
            || Ok(CoordinatorView::of(&ViewInputs::default())),
        );
        assert!(plan2.orders.is_empty());
    }
}
