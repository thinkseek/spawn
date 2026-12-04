//! `source_main_red`: a mission source's main is red on a gate scenario in
//! the `mission_source_reds` ledger — the factory is running but no
//! candidate can receive a verdict. The ledger's identity is
//! `(source, scenario)`: the row is written by the integrator's believed
//! `MainRed` path (`integrate.rs`) and deleted scenario-scoped on
//! `source.main_green`; the fold preserves the first red record's `since_ms`
//! and `event` for each episode while later red records for the same
//! scenario move the commit and failures. One alert per red episode, keyed
//! by source, scenario and that stable `since_ms`; the text names the
//! scenario, how long the red has lasted, the exact failing-test count and
//! the first few names only. The source-level probe ledger
//! (`mission_source_red_probes`) is a separate concept keyed by source and
//! is not part of the alert identity.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

use super::state::{Event, Monitor};
use super::time::{idle_words, time_text};

/// Failing-test names shown in the one-line alert text. The store read
/// already bounds the names it returns to five; the line bounds further so
/// a 21-failure row never becomes a wall of messages.
const NAMED_FAILURES: usize = 3;

impl Monitor {
    /// The red-source ledger reading (`source_main_red`): every source whose
    /// main is currently red on a scenario. A read that fails is a line;
    /// the alerts stay as they were.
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

    /// One reading of `mission_source_reds` (`{reds: [...]}`): reconcile
    /// one `source_main_red` alert per red `(source, scenario)` episode. The
    /// first reading after the ledger row fires (within one check pass,
    /// default 30 s); a moved commit/failure set for the same episode updates
    /// the same alert in place (objective 219); an open episode whose exact
    /// stable key is absent from the reading clears (its scenario went green
    /// or the row otherwise gone). Reconciliation is by the full episode key
    /// `source_main_red:<source>:<scenario>:<since_ms>`, not by source alone:
    /// a source can be red on two scenarios at once (each its own alert and
    /// key), and a source can end one episode and start another with a new
    /// `since_ms` while the old open row is still in `known` (a restart after
    /// a missed green pass, or a failed read tick), and key-based clearing
    /// clears the old alert in the same pass the new one fires instead of
    /// stacking critical alerts for one episode. A key the owner already
    /// judged (row non-open) is never re-fired for the same episode.
    pub(super) fn source_reds(&mut self, now: i64, reading: &Value, out: &mut Vec<Event>) {
        const KIND: &str = "source_main_red";
        let reds = reading["reds"].as_array().map_or(&[][..], Vec::as_slice);

        // The live episode keys. The fire key below is exactly this shape,
        // so the clear loop and the fire loop reconcile on the same identity
        // (the idiom `host_fault_streaks` uses with its `qualified` set).
        let mut live_keys: BTreeSet<String> = BTreeSet::new();
        for red in reds {
            if let Some(source) = red["source"].as_str() {
                let scenario = red["scenario"].as_str().unwrap_or("?");
                let since = red["since_ms"].as_i64().unwrap_or(now);
                live_keys.insert(format!("{KIND}:{source}:{scenario}:{since}"));
            }
        }

        // Clear open alerts for episodes the ledger no longer lists under
        // their stable key. A same-source other scenario or a new episode has
        // a different key (scenario and/or `since_ms`), so the stale open
        // row clears here while the live episodes fire below in the same
        // pass.
        for (key, row) in &self.known {
            if !row.open() || row.kind != KIND || live_keys.contains(key) {
                continue;
            }
            out.push(Event::Clear {
                key: key.clone(),
                evidence: json!({"source": row.subject, "red": false, "reading_ms": now}),
            });
        }

        for red in reds {
            let Some(source) = red["source"].as_str() else {
                continue;
            };
            let scenario = red["scenario"].as_str().unwrap_or("?");
            let since = red["since_ms"].as_i64().unwrap_or(now);
            let key = format!("{KIND}:{source}:{scenario}:{since}");
            let evidence = source_red_evidence(now, red);
            let text = source_red_text(now, red);

            if let Some(row) = self.known.get(&key) {
                if !row.open() {
                    // Owner-judged or cleared under this stable episode key:
                    // the store refuses a duplicate fire and the judgement
                    // stands; a later green+red is a new `since` key.
                    continue;
                }
                if red_signature(&row.evidence) == red_signature(&evidence) {
                    continue;
                }
                out.push(Event::Update {
                    key,
                    evidence,
                    text,
                });
                continue;
            }
            out.push(Event::Fire {
                key,
                kind: KIND,
                subject: source.to_string(),
                evidence,
                text,
                notice: false,
            });
        }
    }
}

/// The fields whose movement changes what the alert says; the reading time
/// and derived span are intentionally excluded so a same-state pass is a
/// no-op (the store's update path would otherwise write every 30 s).
fn red_signature(evidence: &Value) -> Value {
    json!({
        "source": evidence["source"],
        "main": evidence["main"],
        "scenario": evidence["scenario"],
        "since_ms": evidence["since_ms"],
        "failure_count": evidence["failure_count"],
        "failure_names": evidence["failure_names"],
        "failure_classes": evidence["failure_classes"],
        "missions": evidence["missions"],
    })
}

fn source_red_evidence(now: i64, red: &Value) -> Value {
    let since = red["since_ms"].as_i64().unwrap_or(now);
    json!({
        "source": red["source"],
        "event": red["event"],
        "main": red["main"],
        "scenario": red["scenario"],
        "since_ms": since,
        "red_ms": red["red_ms"],
        "probed_ms": red["probed_ms"],
        "red_for_ms": now.saturating_sub(since),
        "since_text_utc": time_text(since),
        "failure_count": red["failure_count"],
        // Up to five names from the store; the text shows three.
        "failure_names": red["failure_names"],
        "failure_classes": red["failure_classes"],
        "tasks": red["tasks"],
        "missions": red["missions"],
        "reading_ms": now,
    })
}

/// The one-line alert text: scenario, duration, exact count and a bounded
/// first-name list with the remainder counted. Never includes failure
/// messages (the ledger stores one-line messages but this surface names
/// tests only; details stay in the ledger and the gate logs).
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
        .filter_map(|name| name.as_str())
        .take(NAMED_FAILURES)
        .collect();
    let duration = idle_words(now.saturating_sub(since));
    let main_short = short_commit(main);

    let mut text = format!(
        "source {source} main {main_short} is red on {scenario} for {duration}: \
         {count} failing test{}",
        if count == 1 { "" } else { "s" },
    );
    if !names.is_empty() {
        let shown = names.len();
        // The opening paren is closed by the single `text.push(')')` below,
        // AFTER the `; N more` clause: a trailing `)` in this literal used to
        // close the list early and leave a second `)` at the end (a literal
        // `))` when every name was shown).
        let _ = write!(text, " (first {shown}: {}", names.join(", "));
        if count > shown {
            let more = count - shown;
            let _ = write!(text, "; {more} more");
        }
        text.push(')');
    }
    text.push_str(
        "; no candidate can get a verdict until main is green or moves to a non-red commit",
    );
    text
}

/// The first 8 hex characters of a commit id, as the other gate alerts say
/// it; a short or non-hex value is returned whole (ASCII boundary safe).
fn short_commit(commit: &str) -> &str {
    commit.get(..commit.len().min(8)).unwrap_or(commit)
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
        // Exact parenthesized list: the remainder clause is INSIDE the one
        // pair of parens and there is exactly one closing paren at the end
        // of the list (the double-paren nit: the format literal used to
        // close early and `push(')')` added a second).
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
        // The full rendered line up to the trailing guidance sentence is
        // pinned exactly (the guidance follows after "; ").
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
        // Every name shown: the single parenthesized list closes once, with
        // no remainder clause and no doubled paren (the original nit rendered
        // `(first 2: one_test, two_test))`).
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
