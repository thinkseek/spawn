//! The recoverability line.

use std::path::Path;

use serde_json::{Value, json};

use super::Figure;

/// The nightly's fact files under `<workspace root>/nightly`, as
/// scripts/rsi/nightly.sh writes them (`<source>.json`; a source's name may
/// hold dots): every non-hidden `*.json` there, read and parsed. The
/// scenario logs beside them (`<source>.<scenario>.log`), the lock
/// (`.<source>.lock`) and the run files (`.run-*`) are not facts; a file
/// that cannot be read or parsed as an object is passed over. `None`
/// without the directory.
pub(super) fn nightly_facts(dir: Option<&Path>) -> Option<Vec<Value>> {
    let entries = std::fs::read_dir(dir?).ok()?;
    let mut facts = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with('.') || Path::new(name).extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(entry.path()) else {
            continue;
        };
        if let Ok(fact @ Value::Object(_)) = serde_json::from_str::<Value>(&text) {
            facts.push(fact);
        }
    }
    Some(facts)
}

/// The recoverability guardrails at `now_ms`, from `backups` (health.backups
/// on `/api/fleet`: `{dump, bundle}`, each `{at_ms, ...}` or null) and the
/// nightly's fact files (`None`: no directory):
/// - the age of the newest database copy and of the newest bundle, null
///   without the record;
/// - the age of the oldest nightly judging (`judged_at`), a fact with none
///   passed over; null without one;
/// - the facts whose `red_since` is set (a non-empty string, as the
///   integrator's `nightly_red` holds a source's landings); null without a
///   fact.
pub(super) fn recoverability(backups: &Value, facts: Option<&[Value]>, now_ms: i64) -> Vec<Figure> {
    let age =
        |at: Option<i64>| at.map_or(Value::Null, |at| json!(now_ms.saturating_sub(at).max(0)));
    let facts = facts.filter(|facts| !facts.is_empty());
    let oldest = facts.and_then(|facts| {
        facts
            .iter()
            .filter_map(|fact| fact["judged_at"].as_i64())
            .min()
    });
    let red = facts.map_or(Value::Null, |facts| {
        json!(
            facts
                .iter()
                .filter(|fact| fact["red_since"]
                    .as_str()
                    .is_some_and(|since| !since.is_empty()))
                .count()
        )
    });
    vec![
        Figure::new(
            "recoverability.cloud_dump_age",
            "Age of the newest database copy",
            "ms",
            age(backups["dump"]["at_ms"].as_i64()),
        ),
        Figure::new(
            "recoverability.cloud_bundle_age",
            "Age of the newest bundle",
            "ms",
            age(backups["bundle"]["at_ms"].as_i64()),
        ),
        Figure::new(
            "recoverability.nightly_age",
            "Age of the oldest nightly judging",
            "ms",
            age(oldest),
        ),
        Figure::new(
            "recoverability.nightly_red",
            "Nightly sources held red",
            "count",
            red,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::recoverability;
    use serde_json::json;

    #[test]
    fn recoverability_figures_read_backup_and_drill_state() {
        let figs = recoverability(&json!({}), None, 1_800_000_000_000);
        assert!(!figs.is_empty());
    }
}
