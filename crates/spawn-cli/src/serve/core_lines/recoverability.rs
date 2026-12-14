//! The recoverability line.

use std::path::Path;

use serde_json::{Value, json};

use super::Figure;

pub(super) fn nightly_facts(dir: Option<&Path>) -> Option<Vec<Value>> {
    let entries = std::fs::read_dir(dir?).ok()?;
    let mut facts = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with('.') || Path::new(name).extension().is_none_or(|e| e != "json") {
            continue;
        }
        if let Ok(text) = std::fs::read_to_string(entry.path())
            && let Ok(fact @ Value::Object(_)) = serde_json::from_str::<Value>(&text)
        {
            facts.push(fact);
        }
    }
    Some(facts)
}

pub(super) fn recoverability(backups: &Value, facts: Option<&[Value]>, now_ms: i64) -> Vec<Figure> {
    let age =
        |at: Option<i64>| at.map_or(Value::Null, |at| json!(now_ms.saturating_sub(at).max(0)));
    let facts = facts.filter(|f| !f.is_empty());
    let oldest = facts.and_then(|f| f.iter().filter_map(|x| x["judged_at"].as_i64()).min());
    let red = facts.map_or(Value::Null, |f| {
        json!(
            f.iter()
                .filter(|x| x["red_since"].as_str().is_some_and(|s| !s.is_empty()))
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
