//! Re-ground a compacted supervisor at its next idle prompt with the coordinator view.

use super::charter::{ATTEMPTS, series};
use super::{DIGEST_OPENING, Facts, Plan, digest, worker};
use crate::coord_view::CoordinatorView;
use crate::supervise::SUPERVISOR_SESSION;

const KEY_PREFIX: &str = "dispatch-context-after-";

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
        .filter(|i| series(&i.key) == key)
        .collect();
    if tries
        .iter()
        .any(|i| worker::reached_with(i.succeeded, i.error.as_deref()))
    {
        return None;
    }
    match tries.len() {
        0 => Some(key),
        n if n < ATTEMPTS => Some(format!("{key}-retry-{n}")),
        _ => None,
    }
}

pub(crate) fn text(view: &CoordinatorView) -> String {
    format!(
        "{DIGEST_OPENING} your session's context was compacted. Re-ground on this coordinator \
         view ({}), rebuilt from the log: it replaces what you held of the fleet's state.\n\n{}",
        view.tag(),
        view.text
    )
}

pub(super) fn give(
    plan: &mut Plan,
    rows: &[Facts],
    view: impl FnOnce() -> Result<CoordinatorView, String>,
) -> Option<String> {
    let supervisor = rows.iter().find(|f| f.session_id == SUPERVISOR_SESSION)?;
    if plan
        .orders
        .iter()
        .any(|o| o.session_id == SUPERVISOR_SESSION && o.key.starts_with("dispatch-charter-"))
    {
        return None;
    }
    let key = due(supervisor)?;
    let view = match view() {
        Ok(v) => v,
        Err(error) => return Some(format!("dispatch: {key}: {error}; tried again next pass")),
    };
    plan.orders
        .retain(|other| other.session_id != SUPERVISOR_SESSION);
    plan.orders
        .push(digest::supervisor_order(key, text(&view), vec![view.tag()]));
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
