//! `source_away`: an open or active mission's source on this host that git
//! can no longer read.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

use super::state::{Event, Monitor};

/// The (mission, source) pairs of the store's `alert_mission_sources` whose
/// source is a path on this host: absolute (a URL or `host:path` never is,
/// and is another host's to check).
pub(super) fn host_sources(listed: &Value) -> BTreeSet<(i64, String)> {
    let mut out = BTreeSet::new();
    for entry in listed.as_array().into_iter().flatten() {
        let Some(mission) = entry["mission"].as_i64() else {
            continue;
        };
        for source in entry["sources"].as_array().into_iter().flatten() {
            if let Some(source) = source.as_str()
                && Path::new(source).is_absolute()
            {
                out.insert((mission, source.to_string()));
            }
        }
    }
    out
}

impl Monitor {
    /// The integrator-down reading (`integrator_down`): read only while
    /// the fold has a reported task of a mission open and not halted, or the
    /// alert is open.
    /// The open and active missions' sources that are paths on this host,
    /// and whether each is there now: a directory git can read, from which
    /// no take-back of a gone branch failed lately
    /// ([`crate::sources::source_readable`], `source_away`).
    pub(super) fn read_sources(
        &mut self,
        store: &PostgresStore,
        now: i64,
        out: &mut Vec<Event>,
        lines: &mut Vec<String>,
    ) {
        let listed = match store.alert_mission_sources() {
            Ok(listed) => listed,
            Err(error) => {
                lines.push(format!("alerts: mission sources: {error}"));
                return;
            }
        };
        let watched = host_sources(&listed);
        // There only when git can read it, and no take-back from it failed
        // lately (objective 205 R5): one ls-remote per watched source.
        out.extend(self.source_events(&watched, crate::sources::source_readable, now));
    }

    /// What a reading of `watched` (mission, source) decides, given what is
    /// a directory: fire for each source away at this reading and the one
    /// before with none open, clear each open one whose source is back or
    /// no longer watched.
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
            let mission = row
                .subject
                .strip_prefix("mission #")
                .and_then(|id| id.parse::<i64>().ok());
            let source = row.evidence["source"].as_str().map(str::to_string);
            let (Some(mission), Some(source)) = (mission, source) else {
                continue;
            };
            let entry = (mission, source);
            if !watched.contains(&entry) {
                out.push(Event::Clear {
                    key: key.clone(),
                    evidence: json!({
                        "source": entry.1, "reason": "no longer watched", "reading_ms": now,
                    }),
                });
            } else if present(&entry.1) {
                out.push(Event::Clear {
                    key: key.clone(),
                    evidence: json!({"source": entry.1, "present": true, "reading_ms": now}),
                });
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
            // The first reading that finds it away only notes it.
            let Some(since) = self.away_once.get(&entry).copied() else {
                away.insert(entry, now);
                continue;
            };
            out.push(Event::Fire {
                key: format!("source_away:{mission}:{now}"),
                kind: "source_away",
                subject: format!("mission #{mission}"),
                evidence: json!({
                    "source": source, "present": false, "away_since_ms": since,
                    "reading_ms": now,
                }),
                text: format!(
                    "{source} is not a directory on this host, or not one git can read: \
                     mission #{mission}'s branches are not published to it until it is back"
                ),
                notice: false,
            });
        }
        self.away_once = away;
        out
    }
}
