//! `integrator_down` and `controller_behind`: reported work waiting with no
//! integrator holding its lock, and a mission's main ahead of its
//! controller while a task waits for it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

use super::state::{Event, Monitor};

/// The integrator-down alert's subject: the unit that runs the integrator.
const INTEGRATOR: &str = "spawn-integrate";

impl Monitor {
    pub(super) fn read_integrator(
        &mut self,
        store: &PostgresStore,
        now: i64,
        out: &mut Vec<Event>,
        lines: &mut Vec<String>,
    ) {
        if self.settings.integrator_down_ms <= 0 {
            return;
        }
        let waits = self.tasks.values().any(|task| {
            task.state.as_deref() == Some("reported")
                && self.missions.get(&task.mission).is_some_and(|mission| {
                    mission.halted.is_none() && matches!(mission.state.as_str(), "open" | "active")
                })
        });
        if !waits && self.open_keys("integrator_down", INTEGRATOR).is_empty() {
            self.unlocked_since = None;
            return;
        }
        match store.alert_integrator() {
            Ok(reading) => self.integrator(now, &reading, out),
            Err(error) => lines.push(format!("alerts: the integrator's lock: {error}")),
        }
    }

    /// One reading of the integrator's lock and the work waiting for it
    /// (the store's `INTEGRATOR`): fire after the bound of readings with
    /// the lock free and work waiting, clear when the lock is held.
    fn integrator(&mut self, now: i64, reading: &Value, out: &mut Vec<Event>) {
        let Some(locked) = reading["locked"].as_bool() else {
            return;
        };
        let at = reading["now_ms"].as_i64().unwrap_or(now);
        let open = self.open_keys("integrator_down", INTEGRATOR);
        if locked {
            self.unlocked_since = None;
            for key in open {
                out.push(Event::Clear {
                    key,
                    evidence: json!({"locked": true, "reading_ms": at}),
                });
            }
            return;
        }
        let waiting = reading["waiting"].as_array().map_or(&[][..], Vec::as_slice);
        if waiting.is_empty() {
            // Nothing waits: no bound runs (an open alert stays open until
            // the integrator runs again).
            self.unlocked_since = None;
            return;
        }
        let since = *self.unlocked_since.get_or_insert(at);
        let down = at.saturating_sub(since);
        if !open.is_empty() || down < self.settings.integrator_down_ms {
            return;
        }
        let tasks: Vec<String> = waiting
            .iter()
            .take(5)
            .map(|entry| {
                format!(
                    "task #{} of mission #{}",
                    entry["task"].as_i64().unwrap_or_default(),
                    entry["mission"].as_i64().unwrap_or_default()
                )
            })
            .collect();
        out.push(Event::Fire {
            key: format!("integrator_down:{since}"),
            kind: "integrator_down",
            subject: INTEGRATOR.to_string(),
            evidence: json!({
                "since_ms": since, "reading_ms": at, "down_ms": down,
                "threshold_ms": self.settings.integrator_down_ms,
                "waiting": waiting.iter().take(20).collect::<Vec<_>>(),
                "waiting_count": waiting.len(),
            }),
            text: format!(
                "spawn-integrate is not running: no integrator has held its lock for {}s while \
                 {} reported task{} wait{} for a gate ({}{})",
                down / 1000,
                waiting.len(),
                if waiting.len() == 1 { "" } else { "s" },
                if waiting.len() == 1 { "s" } else { "" },
                tasks.join(", "),
                if waiting.len() > tasks.len() {
                    ", …"
                } else {
                    ""
                }
            ),
            notice: false,
        });
    }

    /// The controller-behind reading (`controller_behind`): read only while
    /// the fold has a reported task of a mission open and not halted, or the
    /// alert is open. Each listed mission's owner's latest landing is
    /// compared with its controller in its source, the controller's commit
    /// read through the commit map (objective 178).
    pub(super) fn read_controllers(
        &mut self,
        store: &PostgresStore,
        now: i64,
        out: &mut Vec<Event>,
        lines: &mut Vec<String>,
    ) {
        if self.settings.controller_behind_ms <= 0 {
            return;
        }
        let waits = self.tasks.values().any(|task| {
            task.state.as_deref() == Some("reported")
                && self.missions.get(&task.mission).is_some_and(|mission| {
                    mission.halted.is_none() && matches!(mission.state.as_str(), "open" | "active")
                })
        });
        if !waits
            && !self
                .known
                .values()
                .any(|row| row.open() && row.kind == "controller_behind")
        {
            self.behind_since.clear();
            return;
        }
        let reading = match store.alert_controllers() {
            Ok(reading) => reading,
            Err(error) => {
                lines.push(format!("alerts: the missions' controllers: {error}"));
                return;
            }
        };
        let at = reading["now_ms"].as_i64().unwrap_or(now);
        let mut behind = BTreeMap::new();
        for entry in reading["missions"].as_array().into_iter().flatten() {
            let (Some(mission), Some(gate), Some(source), Some(landed)) = (
                entry["mission"].as_i64(),
                entry["gate"].as_str(),
                entry["source"].as_str(),
                entry["landed"].as_str(),
            ) else {
                continue;
            };
            if !Path::new(source).is_absolute() {
                continue;
            }
            // The controller's commit read through the commit map
            // (objective 178): one dropped by a history rewrite, or unknown,
            // is never behind.
            let lag = crate::integrate::controller_behind(
                Path::new(source),
                Path::new(gate),
                landed,
                |commit| {
                    crate::commit_now::commit_now(store, Path::new(source), commit)
                        .map_err(|error| error.to_string())
                },
            );
            match lag {
                Ok(crate::integrate::ControllerLag::Behind(controller)) => {
                    behind.insert(mission, (controller, landed.to_string()));
                }
                Ok(_) => {}
                // Said like the reading's other errors: nothing is decided
                // from a reading the store could not finish.
                Err(error) => {
                    lines.push(format!("alerts: the missions' controllers: {error}"));
                    return;
                }
            }
        }
        out.extend(self.controller_events(&behind, at));
    }

    /// What a reading decides, given each waiting mission whose owner's
    /// latest landing is newer than its controller (`behind`: mission to
    /// controller and landing):
    /// fire for each behind for the bound with none open, clear each open
    /// one whose mission is no longer behind.
    pub(super) fn controller_events(
        &mut self,
        behind: &BTreeMap<i64, (String, String)>,
        now: i64,
    ) -> Vec<Event> {
        let mut out = Vec::new();
        let mut open = BTreeSet::new();
        for (key, row) in &self.known {
            if !row.open() || row.kind != "controller_behind" {
                continue;
            }
            let Some(mission) = row
                .subject
                .strip_prefix("mission #")
                .and_then(|id| id.parse::<i64>().ok())
            else {
                continue;
            };
            if behind.contains_key(&mission) {
                open.insert(mission);
            } else {
                out.push(Event::Clear {
                    key: key.clone(),
                    evidence: json!({"behind": false, "reading_ms": now}),
                });
            }
        }
        self.behind_since
            .retain(|mission, _| behind.contains_key(mission));
        for (mission, (controller, landed)) in behind {
            let since = *self.behind_since.entry(*mission).or_insert(now);
            let behind_ms = now.saturating_sub(since);
            if open.contains(mission) || behind_ms < self.settings.controller_behind_ms {
                continue;
            }
            out.push(Event::Fire {
                key: format!("controller_behind:{mission}:{since}"),
                kind: "controller_behind",
                subject: format!("mission #{mission}"),
                evidence: json!({
                    "controller": controller, "landed": landed, "since_ms": since,
                    "reading_ms": now, "behind_ms": behind_ms,
                    "threshold_ms": self.settings.controller_behind_ms,
                }),
                text: format!(
                    "mission #{mission}'s controller {} has not had the owner's landing {} \
                     for {}s: its gates wait for the deploy that switches the controller (a \
                     landing not deployed?)",
                    &controller[..controller.len().min(8)],
                    &landed[..landed.len().min(8)],
                    behind_ms / 1000
                ),
                notice: false,
            });
        }
        out
    }
}
