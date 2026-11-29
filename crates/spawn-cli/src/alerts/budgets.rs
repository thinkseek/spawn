//! `cost_budget`: a budgeted mission's spend over its daily budget.

use std::collections::HashMap;

use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

use super::state::{Event, Monitor};
use super::time::{DAY_MS, utc_day};

impl Monitor {
    /// The daily budgets' reading (`cost_budget`): each budgeted mission's
    /// spend of the UTC day so far, on the database's clock.
    pub(super) fn read_budgets(
        &mut self,
        store: &PostgresStore,
        now: i64,
        out: &mut Vec<Event>,
        lines: &mut Vec<String>,
    ) {
        let day_start = now - now.rem_euclid(DAY_MS);
        match store.cost_budgets(day_start, now.saturating_add(1)) {
            Ok(reading) => self.budgets(now, &reading, out),
            Err(error) => lines.push(format!("alerts: the daily budgets: {error}")),
        }
    }

    /// One reading of the daily budgets (`[{mission, budget_usd,
    /// spent_usd}]`): fire for a mission whose day's spend reached its
    /// budget, once a day; clear an open one of another day, of a mission
    /// with no budget now, or of one back under it.
    pub(super) fn budgets(&mut self, now: i64, reading: &Value, out: &mut Vec<Event>) {
        let day = utc_day(now);
        let rows = reading.as_array().map_or(&[][..], Vec::as_slice);
        let mut over: HashMap<String, (f64, f64)> = HashMap::new();
        let mut read: HashMap<String, (f64, f64)> = HashMap::new();
        for row in rows {
            let (Some(mission), Some(budget)) =
                (row["mission"].as_i64(), row["budget_usd"].as_f64())
            else {
                continue;
            };
            let spent = row["spent_usd"].as_f64().unwrap_or_default();
            let subject = format!("mission #{mission}");
            read.insert(subject.clone(), (spent, budget));
            if budget > 0.0 && spent >= budget {
                over.insert(subject.clone(), (spent, budget));
                let key = format!("cost_budget:{mission}:{day}");
                if !self.known.contains_key(&key) {
                    out.push(Event::Fire {
                        key,
                        kind: "cost_budget",
                        subject: subject.clone(),
                        evidence: json!({
                            "day": day, "spent_usd": spent, "budget_usd": budget,
                            "reading_ms": now,
                        }),
                        text: format!(
                            "{subject} spent {} today (UTC), over its {} daily budget",
                            crate::cost::dollars(spent),
                            crate::cost::dollars(budget)
                        ),
                        notice: false,
                    });
                }
            }
        }
        let open: Vec<(String, String)> = self
            .known
            .iter()
            .filter(|(_, row)| row.open() && row.kind == "cost_budget")
            .map(|(key, row)| (key.clone(), row.subject.clone()))
            .collect();
        for (key, subject) in open {
            let today = key.ends_with(&format!(":{day}"));
            if today && over.contains_key(&subject) {
                continue;
            }
            let evidence = match read.get(&subject) {
                _ if !today => json!({"day": day, "reading_ms": now, "why": "the day ended"}),
                Some((spent, budget)) => json!({
                    "day": day, "spent_usd": spent, "budget_usd": budget, "reading_ms": now,
                    "why": "under the daily budget",
                }),
                None => json!({"day": day, "reading_ms": now, "why": "no daily budget"}),
            };
            out.push(Event::Clear { key, evidence });
        }
    }
}
