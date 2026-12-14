//! `source_away` alerts for local mission sources unreadable by git across two readings.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

use super::state::{Event, Monitor};

pub(super) fn host_sources(listed: &Value) -> BTreeSet<(i64, String)> {
    let mut out = BTreeSet::new();
    for entry in listed.as_array().into_iter().flatten() {
        let Some(mission) = entry["mission"].as_i64() else {
            continue;
        };
        for source in entry["sources"].as_array().into_iter().flatten() {
            if let Some(s) = source.as_str().filter(|s| Path::new(s).is_absolute()) {
                out.insert((mission, s.to_string()));
            }
        }
    }
    out
}

impl Monitor {
    pub(super) fn read_sources(
        &mut self,
        store: &PostgresStore,
        now: i64,
        out: &mut Vec<Event>,
        lines: &mut Vec<String>,
    ) {
        match store.alert_mission_sources() {
            Ok(listed) => {
                let watched = host_sources(&listed);
                out.extend(self.source_events(&watched, crate::sources::source_readable, now));
            }
            Err(error) => lines.push(format!("alerts: mission sources: {error}")),
        }
    }

    pub(super) fn source_events(
        &mut self,
        watched: &BTreeSet<(i64, String)>,
        present: impl Fn(&str) -> bool,
        now: i64,
    ) -> Vec<Event> {
        let mut out = Vec::new();
        let mut open = BTreeSet::new();
        for (key, row) in &self.known {
            if !row.open() || row.kind != "source_away" {
                continue;
            }
            let (Some(mission), Some(source)) = (
                row.subject
                    .strip_prefix("mission #")
                    .and_then(|id| id.parse::<i64>().ok()),
                row.evidence["source"].as_str().map(str::to_string),
            ) else {
                continue;
            };
            let entry = (mission, source);
            if !watched.contains(&entry) {
                out.push(Event::clear(
                    key.clone(),
                    json!({"source": entry.1, "reason": "no longer watched", "reading_ms": now}),
                ));
            } else if present(&entry.1) {
                out.push(Event::clear(
                    key.clone(),
                    json!({"source": entry.1, "present": true, "reading_ms": now}),
                ));
            } else {
                open.insert(entry);
            }
        }
        let mut away = BTreeMap::new();
        for (mission, source) in watched {
            let entry = (*mission, source.clone());
            if open.contains(&entry) || present(source) {
                continue;
            }
            let Some(since) = self.away_once.get(&entry).copied() else {
                away.insert(entry, now);
                continue;
            };
            out.push(Event::fire(
                format!("source_away:{mission}:{now}"),
                "source_away",
                format!("mission #{mission}"),
                json!({
                    "source": source, "present": false, "away_since_ms": since, "reading_ms": now,
                }),
                format!(
                    "{source} is not a directory on this host, or not one git can read: \
                     mission #{mission}'s branches are not published to it until it is back"
                ),
            ));
        }
        self.away_once = away;
        out
    }
}
