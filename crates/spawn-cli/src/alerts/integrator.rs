//! `integrator_down` and `controller_behind` alerts for reported tasks awaiting gates.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

use super::state::{Event, Monitor};

const INTEGRATOR: &str = "spawn-integrate";

fn short(text: &str, chars: usize) -> &str {
    text.char_indices()
        .nth(chars)
        .map_or(text, |(end, _)| &text[..end])
}

impl Monitor {
    fn has_waiting_reported(&self) -> bool {
        self.tasks.values().any(|t| {
            t.state.as_deref() == Some("reported")
                && self
                    .missions
                    .get(&t.mission)
                    .is_some_and(|m| m.halted.is_none() && !m.closed())
        })
    }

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
        if !self.has_waiting_reported() && self.open_keys("integrator_down", INTEGRATOR).is_empty()
        {
            self.unlocked_since = None;
            return;
        }
        match store.alert_integrator() {
            Ok(reading) => self.integrator(now, &reading, out),
            Err(error) => lines.push(format!("alerts: the integrator's lock: {error}")),
        }
    }

    fn integrator(&mut self, now: i64, reading: &Value, out: &mut Vec<Event>) {
        let Some(locked) = reading["locked"].as_bool() else {
            return;
        };
        let at = reading["now_ms"].as_i64().unwrap_or(now);
        let open = self.open_keys("integrator_down", INTEGRATOR);
        if locked {
            self.unlocked_since = None;
            Self::clear_keys(open, &json!({"locked": true, "reading_ms": at}), out);
            return;
        }
        let waiting = reading["waiting"].as_array().map_or(&[][..], Vec::as_slice);
        if waiting.is_empty() {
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
            .map(|e| {
                format!(
                    "task #{} of mission #{}",
                    e["task"].as_i64().unwrap_or_default(),
                    e["mission"].as_i64().unwrap_or_default()
                )
            })
            .collect();
        out.push(Event::fire(
            format!("integrator_down:{since}"),
            "integrator_down",
            INTEGRATOR,
            json!({
                "since_ms": since, "reading_ms": at, "down_ms": down,
                "threshold_ms": self.settings.integrator_down_ms,
                "waiting": waiting.iter().take(20).collect::<Vec<_>>(),
                "waiting_count": waiting.len(),
            }),
            format!(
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
        ));
    }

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
        if !self.has_waiting_reported()
            && !self
                .known
                .values()
                .any(|r| r.open() && r.kind == "controller_behind")
        {
            self.behind_since.clear();
            return;
        }
        let reading = match store.alert_controllers() {
            Ok(r) => r,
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
            match crate::integrate::controller_behind(
                Path::new(source),
                Path::new(gate),
                landed,
                |commit| {
                    crate::commit_now::commit_now(store, Path::new(source), commit)
                        .map_err(|e| e.to_string())
                },
            ) {
                Ok(crate::integrate::ControllerLag::Behind(controller)) => {
                    behind.insert(mission, (controller, landed.to_string()));
                }
                Ok(_) => {}
                Err(error) => {
                    lines.push(format!("alerts: the missions' controllers: {error}"));
                    return;
                }
            }
        }
        out.extend(self.controller_events(&behind, at));
    }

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
                out.push(Event::clear(
                    key.clone(),
                    json!({"behind": false, "reading_ms": now}),
                ));
            }
        }
        self.behind_since.retain(|m, _| behind.contains_key(m));
        for (mission, (controller, landed)) in behind {
            let since = *self.behind_since.entry(*mission).or_insert(now);
            let behind_ms = now.saturating_sub(since);
            if open.contains(mission) || behind_ms < self.settings.controller_behind_ms {
                continue;
            }
            out.push(Event::fire(
                format!("controller_behind:{mission}:{since}"),
                "controller_behind",
                format!("mission #{mission}"),
                json!({
                    "controller": controller, "landed": landed, "since_ms": since,
                    "reading_ms": now, "behind_ms": behind_ms,
                    "threshold_ms": self.settings.controller_behind_ms,
                }),
                format!(
                    "mission #{mission}'s controller {} has not had the owner's landing {} \
                     for {}s: its gates wait for the deploy that switches the controller (a \
                     landing not deployed?)",
                    short(controller, 8),
                    short(landed, 8),
                    behind_ms / 1000
                ),
            ));
        }
        out
    }
}
