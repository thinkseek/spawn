//! `unverified_landings` alerts for objectives landed past their verification bound.

use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

use super::state::{Event, Monitor};
use super::time::{DAY_MS, idle_words};

impl Monitor {
    pub(super) fn read_unverified(
        &mut self,
        store: &PostgresStore,
        now: i64,
        out: &mut Vec<Event>,
        lines: &mut Vec<String>,
    ) {
        let Some(old_at) = self.unverified_old_at(now) else {
            return;
        };
        match store.unverified_landings(crate::verify::LISTED_SINCE_MS, old_at) {
            Ok(reading) => self.unverified(now, &reading, out),
            Err(error) => lines.push(format!("alerts: the unverified landings: {error}")),
        }
    }

    pub(super) fn unverified_old_at(&self, now: i64) -> Option<i64> {
        (self.settings.unverified_ms != 0).then(|| now.saturating_sub(self.settings.unverified_ms))
    }

    pub(super) fn unverified(&mut self, now: i64, reading: &Value, out: &mut Vec<Event>) {
        const KIND: &str = "unverified_landings";
        const SUBJECT: &str = "objectives";
        let old = reading["old"].as_i64().unwrap_or_default();
        let unverified = reading["unverified"].as_i64().unwrap_or_default();
        let open = self.open_keys(KIND, SUBJECT);
        if old == 0 {
            Self::clear_keys(
                open,
                &json!({"old": 0, "unverified": unverified, "reading_ms": now}),
                out,
            );
            return;
        }
        let newest = reading["newest_old_ms"].as_i64().unwrap_or_default();
        let bound = self.settings.unverified_ms;
        let span = if bound == DAY_MS {
            "a day".to_string()
        } else {
            idle_words(bound)
        };
        let (objectives, them) = if old == 1 {
            ("objective", "it")
        } else {
            ("objectives", "them")
        };
        let text = format!(
            "{old} landed {objectives} unverified for over {span}: spawn verify list names {them}"
        );
        let evidence = json!({
            "old": old, "unverified": unverified, "unverified_ms": bound,
            "newest_landed_ms": newest, "listed_since_ms": crate::verify::LISTED_SINCE_MS,
            "reading_ms": now,
        });
        if !open.is_empty() {
            for key in open {
                let Some(row) = self.known.get(&key) else {
                    continue;
                };
                if row.evidence["old"].as_i64() == Some(old)
                    && row.evidence["newest_landed_ms"].as_i64() == Some(newest)
                {
                    continue;
                }
                let mut updated = evidence.clone();
                updated["fired_old"] = json!(
                    row.evidence["fired_old"]
                        .as_i64()
                        .or_else(|| row.evidence["old"].as_i64())
                );
                out.push(Event::update(key, updated, text.clone()));
            }
            return;
        }
        out.push(Event::fire(
            format!("{KIND}:{newest}:{now}"),
            KIND,
            SUBJECT,
            evidence,
            text,
        ));
    }
}
