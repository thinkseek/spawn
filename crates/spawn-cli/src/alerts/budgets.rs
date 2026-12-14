//! `cost_budget` alerts for budgeted missions exceeding their daily UTC spend.

use std::collections::HashMap;

use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

use super::state::{Event, Monitor};
use super::time::{DAY_MS, utc_day};

impl Monitor {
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

    pub(super) fn budgets(&mut self, now: i64, reading: &Value, out: &mut Vec<Event>) {
        let day = utc_day(now);
        let mut over: HashMap<String, (f64, f64)> = HashMap::new();
        let mut read: HashMap<String, (f64, f64)> = HashMap::new();
        for row in reading.as_array().into_iter().flatten() {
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
                    out.push(Event::fire(
                        key,
                        "cost_budget",
                        subject.clone(),
                        json!({
                            "day": day, "spent_usd": spent, "budget_usd": budget, "reading_ms": now,
                        }),
                        format!(
                            "{subject} spent {} today (UTC), over its {} daily budget",
                            crate::cost::dollars(spent),
                            crate::cost::dollars(budget)
                        ),
                    ));
                }
            }
        }
        let open: Vec<(String, String)> = self
            .known
            .iter()
            .filter(|(_, r)| r.open() && r.kind == "cost_budget")
            .map(|(k, r)| (k.clone(), r.subject.clone()))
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
            out.push(Event::clear(key, evidence));
        }
    }
}
