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
    use crate::dispatch::{Facts, Order, Plan};

    /// The supervisor idle at its prompt; its native session compacted at
    /// event `compacted`, with `contexts` (`[id, key, succeeded, error]`).
    fn supervisor(
        compacted: Option<i64>,
        contexts: &[(i64, &str, Option<bool>, Option<&str>)],
    ) -> Facts {
        let contexts: Vec<_> = contexts
            .iter()
            .map(|(id, key, succeeded, error)| {
                json!({"id": id, "key": key, "hash": "sha256:00", "succeeded": succeeded,
                       "error": error})
            })
            .collect();
        let mut facts: Facts = serde_json::from_value(json!({
            "session_id": "session_supervisor", "agent_id": "agent_supervisor", "live": true,
            "execution_id": "exec_9", "evidence_seq": 9, "observation_event_id": 50,
            "observation_at_ms": 1,
            "charter": {"start": 40, "given": null, "inputs": [], "compacted": compacted,
                        "contexts": contexts}
        }))
        .expect("facts");
        facts.observation = Some(Observation {
            ambiguity: Some(Ambiguity::TurnStoppedIdle),
            ..Observation::basic(
                SemanticState::Waiting,
                None,
                SessionSeq(9),
                Confidence::new(0.9).expect("confidence"),
                "jev",
            )
        });
        facts.check().expect("facts a row could have");
        facts
    }

    fn view() -> CoordinatorView {
        CoordinatorView::of(&ViewInputs::default())
    }

    #[test]
    fn no_compaction_types_nothing() {
        assert_eq!(due(&supervisor(None, &[])), None);
    }

    #[test]
    fn a_compaction_types_the_view_once_tagged_with_its_digest() {
        let facts = supervisor(Some(77), &[]);
        assert_eq!(due(&facts).as_deref(), Some("dispatch-context-after-77"));
        let mut plan = Plan::default();
        assert_eq!(give(&mut plan, &[facts], || Ok(view())), None);
        let [order] = plan.orders.as_slice() else {
            panic!("one order: {:?}", plan.orders);
        };
        assert_eq!(order.key, "dispatch-context-after-77");
        let CommandAction::Input { text, tags } = &order.action else {
            panic!("an input");
        };
        assert_eq!(tags, &vec![view().tag()]);
        assert!(text.starts_with("Spawn dispatcher: your session's context was compacted."));
        assert!(text.ends_with(&view().text));
        // Once it reached the session (or may have), nothing more for it.
        let held = supervisor(
            Some(77),
            &[(9, "dispatch-context-after-77", Some(true), None)],
        );
        assert_eq!(due(&held), None);
        let in_flight = supervisor(Some(77), &[(9, "dispatch-context-after-77", None, None)]);
        assert_eq!(due(&in_flight), None);
        // A later compaction is another key.
        let again = supervisor(
            Some(91),
            &[(9, "dispatch-context-after-77", Some(true), None)],
        );
        assert_eq!(due(&again).as_deref(), Some("dispatch-context-after-91"));
    }

    #[test]
    fn attempts_that_typed_nothing_are_retried_then_left() {
        let refused = Some("pane not ready");
        let once = supervisor(
            Some(5),
            &[(1, "dispatch-context-after-5", Some(false), refused)],
        );
        assert_eq!(
            due(&once).as_deref(),
            Some("dispatch-context-after-5-retry-1")
        );
        let spent = supervisor(
            Some(5),
            &[
                (1, "dispatch-context-after-5", Some(false), refused),
                (2, "dispatch-context-after-5-retry-1", Some(false), refused),
                (3, "dispatch-context-after-5-retry-2", Some(false), refused),
            ],
        );
        assert_eq!(due(&spent), None);
    }

    #[test]
    fn a_charter_input_keeps_the_turn_and_a_busy_supervisor_waits() {
        let facts = supervisor(Some(77), &[]);
        let charter = Order {
            agent_id: "agent_supervisor".into(),
            session_id: "session_supervisor".into(),
            key: "dispatch-charter-abc-over-40".into(),
            action: CommandAction::Input {
                text: "c".into(),
                tags: Vec::new(),
            },
            task: None,
        };
        let mut plan = Plan {
            orders: vec![charter.clone()],
            ..Plan::default()
        };
        assert_eq!(give(&mut plan, &[facts], || Ok(view())), None);
        assert_eq!(plan.orders, vec![charter]);
        let mut busy = supervisor(Some(77), &[]);
        busy.command_state = crate::dispatch::DispatchCommandState::Open;
        assert_eq!(due(&busy), None);
        let mut plan = Plan::default();
        let line = give(&mut plan, &[supervisor(Some(77), &[])], || {
            Err("down".into())
        });
        assert!(line.is_some_and(|line| line.contains("down")) && plan.orders.is_empty());
    }
}
