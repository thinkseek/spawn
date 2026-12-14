//! `source_main_red` alerts reconciled against the `mission_source_reds` ledger.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

use super::state::{Event, Monitor};
use super::time::{idle_words, time_text};

const NAMED_FAILURES: usize = 3;

impl Monitor {
    pub(super) fn read_source_reds(
        &mut self,
        store: &PostgresStore,
        now: i64,
        out: &mut Vec<Event>,
        lines: &mut Vec<String>,
    ) {
        match store.alert_source_reds() {
            Ok(reading) => self.source_reds(now, &reading, out),
            Err(error) => lines.push(format!("alerts: the red source mains: {error}")),
        }
    }

    pub(super) fn source_reds(&mut self, now: i64, reading: &Value, out: &mut Vec<Event>) {
        const KIND: &str = "source_main_red";
        let reds = reading["reds"].as_array().map_or(&[][..], Vec::as_slice);
        let live_keys: BTreeSet<String> = reds
            .iter()
            .filter_map(|red| {
                let source = red["source"].as_str()?;
                let scenario = red["scenario"].as_str().unwrap_or("?");
                let since = red["since_ms"].as_i64().unwrap_or(now);
                Some(format!("{KIND}:{source}:{scenario}:{since}"))
            })
            .collect();
        for (key, row) in &self.known {
            if row.open() && row.kind == KIND && !live_keys.contains(key) {
                out.push(Event::clear(
                    key.clone(),
                    json!({"source": row.subject, "red": false, "reading_ms": now}),
                ));
            }
        }
        for red in reds {
            let Some(source) = red["source"].as_str() else {
                continue;
            };
            let scenario = red["scenario"].as_str().unwrap_or("?");
            let since = red["since_ms"].as_i64().unwrap_or(now);
            self.push_fire_or_update(
                Event::fire(
                    format!("{KIND}:{source}:{scenario}:{since}"),
                    KIND,
                    source,
                    source_red_evidence(now, red),
                    source_red_text(now, red),
                ),
                |a, b| red_signature(a) == red_signature(b),
                out,
            );
        }
    }
}

fn red_signature(ev: &Value) -> Value {
    json!({
        "source": ev["source"], "main": ev["main"], "scenario": ev["scenario"],
        "since_ms": ev["since_ms"], "failure_count": ev["failure_count"],
        "failure_names": ev["failure_names"], "failure_classes": ev["failure_classes"],
        "missions": ev["missions"],
    })
}

fn source_red_evidence(now: i64, red: &Value) -> Value {
    let since = red["since_ms"].as_i64().unwrap_or(now);
    json!({
        "source": red["source"], "event": red["event"], "main": red["main"],
        "scenario": red["scenario"], "since_ms": since, "red_ms": red["red_ms"],
        "probed_ms": red["probed_ms"], "red_for_ms": now.saturating_sub(since),
        "since_text_utc": time_text(since), "failure_count": red["failure_count"],
        "failure_names": red["failure_names"], "failure_classes": red["failure_classes"],
        "tasks": red["tasks"], "missions": red["missions"], "reading_ms": now,
    })
}

fn source_red_text(now: i64, red: &Value) -> String {
    let source = red["source"].as_str().unwrap_or("?");
    let main = red["main"].as_str().unwrap_or("");
    let scenario = red["scenario"].as_str().unwrap_or("?");
    let since = red["since_ms"].as_i64().unwrap_or(now);
    let count =
        usize::try_from(red["failure_count"].as_i64().unwrap_or_default().max(0)).unwrap_or(0);
    let names: Vec<&str> = red["failure_names"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .take(NAMED_FAILURES)
        .collect();
    let main_short = main.get(..main.len().min(8)).unwrap_or(main);
    let mut text = format!(
        "source {source} main {main_short} is red on {scenario} for {}: {count} failing test{}",
        idle_words(now.saturating_sub(since)),
        if count == 1 { "" } else { "s" },
    );
    if !names.is_empty() {
        let _ = write!(text, " (first {}: {}", names.len(), names.join(", "));
        if count > names.len() {
            let _ = write!(text, "; {} more", count - names.len());
        }
        text.push(')');
    }
    text.push_str(
        "; no candidate can get a verdict until main is green or moves to a non-red commit",
    );
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_text_bounds_the_name_list_and_keeps_the_exact_count() {
        let red = json!({
            "source": "/data01/spawn",
            "main": "6d8e10cbc0000000000000000000000000000000",
            "scenario": "check-tests.sh",
            "since_ms": 1_000_000_000_000_i64,
            "failure_count": 21,
            "failure_names": ["alpha_test", "beta_test", "gamma_test", "delta_test", "epsilon_test"],
            "failure_classes": ["ClassA", "ClassB"],
        });
        let text = source_red_text(1_000_000_000_000 + 3_600_000, &red);
        assert!(text.contains("check-tests.sh"), "{text}");
        assert!(text.contains("for 1 h"), "{text}");
        assert!(text.contains("21 failing tests"), "{text}");
        assert!(
            text.contains("(first 3: alpha_test, beta_test, gamma_test; 18 more)"),
            "{text}"
        );
        assert!(text.contains("18 more"), "{text}");
        assert!(!text.contains("))"), "no doubled closing paren: {text}");
        assert!(
            !text.contains("gamma_test);"),
            "the list must not close before the remainder clause: {text}"
        );
        assert!(
            !text.contains("delta_test"),
            "the fourth name must stay out: {text}"
        );
        assert!(!text.contains("epsilon_test"), "{text}");
        assert!(text.contains("6d8e10cb"), "{text}");
        assert!(
            text.starts_with(
                "source /data01/spawn main 6d8e10cb is red on check-tests.sh for 1 h: \
                 21 failing tests (first 3: alpha_test, beta_test, gamma_test; 18 more)"
            ),
            "exact bounded line: {text}"
        );
    }

    #[test]
    fn the_text_shows_every_name_when_the_count_is_small() {
        let red = json!({
            "source": "/s", "main": "abc", "scenario": "gate.sh",
            "since_ms": 0, "failure_count": 2,
            "failure_names": ["one_test", "two_test"],
        });
        let text = source_red_text(60_000, &red);
        assert!(
            text.starts_with(
                "source /s main abc is red on gate.sh for 1 min: \
                 2 failing tests (first 2: one_test, two_test)"
            ),
            "exact small line: {text}"
        );
        assert!(
            text.contains("2 failing tests (first 2: one_test, two_test)"),
            "{text}"
        );
        assert!(!text.contains("))"), "no doubled closing paren: {text}");
        assert!(!text.contains("more"), "{text}");
    }
}
