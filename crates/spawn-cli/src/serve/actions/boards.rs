//! The alerts, the fleet and the approvals queue as the page normalized
//! them (web/src/api.ts `normalizeAlerts`, fleet.ts `normalizeFleet`,
//! approvals.ts `normalizeApprovals`), cut to the fields the action list
//! uses. A field of the wrong type reads as the page read it: missing.

use serde_json::{Map, Value};

use super::js::{list, num, opt_text, text};
use super::read::owned;

/// One alert of `/api/alerts?active=1`.
pub(super) struct Alert {
    pub(super) key: String,
    pub(super) kind: String,
    pub(super) subject: String,
    pub(super) open: bool,
    pub(super) fired_at_ms: f64,
    pub(super) evidence: Value,
    pub(super) text: String,
}

/// `/api/fleet`: its agents and the host's disks and memory.
pub(super) struct Fleet {
    pub(super) agents: Vec<Agent>,
    pub(super) disk: Vec<Disk>,
    pub(super) memory: Option<Memory>,
}

pub(super) struct Agent {
    pub(super) session_id: String,
    /// The agent's own id (`agent_id` in the board's answer), as against its
    /// session's.
    pub(super) id: String,
    pub(super) supervisor: bool,
    pub(super) live: bool,
    pub(super) judged_at_ms: Option<f64>,
    pub(super) judgement: Option<Judgement>,
}

pub(super) struct Judgement {
    pub(super) stuck: Option<f64>,
    pub(super) reason: Option<String>,
}

pub(super) struct Disk {
    pub(super) label: String,
    pub(super) free_bytes: Option<f64>,
    pub(super) warn_bytes: f64,
    pub(super) floor_bytes: f64,
}

pub(super) struct Memory {
    pub(super) available_bytes: Option<f64>,
    pub(super) warn_bytes: f64,
}

/// One item of `/api/approvals`, as it came (the page renders it), with
/// what the fold reads of it.
pub(super) struct Approval {
    pub(super) id: String,
    pub(super) session_id: Option<String>,
    pub(super) halted: bool,
    pub(super) options: usize,
    /// A halted mission's resume: the mission it names.
    pub(super) resume: Option<f64>,
    pub(super) raw: Value,
}

/// web/src/resources.ts `MEMORY_WARN_BYTES`.
const MEMORY_WARN_BYTES: f64 = 4.0 * 1024.0 * 1024.0 * 1024.0;

const APPROVAL_KINDS: [&str; 6] = [
    "choice",
    "permission",
    "yes_no",
    "confirm",
    "attention",
    "mission_halted",
];
const APPROVAL_ACTIONS: [&str; 5] = ["allow", "allow_always", "deny", "keys", "resume"];

impl Alert {
    /// Every entry is an alert, as the page reads it: one that is not an
    /// object has every field missing.
    pub(super) fn list(value: &Value) -> Vec<Self> {
        let empty = Map::new();
        list(Some(value))
            .iter()
            .map(|entry| {
                let raw = entry.as_object().unwrap_or(&empty);
                let state = text(raw.get("state")).map(str::to_lowercase);
                Self {
                    key: text(raw.get("key")).unwrap_or_default().to_string(),
                    kind: text(raw.get("kind")).unwrap_or("alert").to_string(),
                    subject: text(raw.get("subject")).unwrap_or_default().to_string(),
                    open: !matches!(state.as_deref(), Some("notice" | "cleared")),
                    fired_at_ms: num(raw.get("fired_at_ms")).unwrap_or(0.0),
                    evidence: raw.get("evidence").cloned().unwrap_or(Value::Null),
                    text: text(raw.get("text")).unwrap_or_default().to_string(),
                }
            })
            .collect()
    }
}

impl Fleet {
    pub(super) fn read(value: &Value) -> Self {
        let empty = Map::new();
        let raw = value.as_object().unwrap_or(&empty);
        let agents = list(raw.get("agents"))
            .iter()
            .filter_map(|entry| {
                let agent = entry.as_object()?;
                let session_id = text(agent.get("session_id")).filter(|id| !id.is_empty())?;
                let judgement = agent.get("judgement").and_then(Value::as_object);
                Some(Agent {
                    session_id: session_id.to_string(),
                    id: text(agent.get("agent_id")).unwrap_or_default().to_string(),
                    supervisor: text(agent.get("role")) == Some("supervisor"),
                    live: agent.get("live") == Some(&Value::Bool(true)),
                    judged_at_ms: num(agent.get("judged_at_ms")),
                    judgement: judgement.map(|judgement| Judgement {
                        stuck: num(judgement.get("stuck")),
                        reason: owned(opt_text(judgement.get("reason"))),
                    }),
                })
            })
            .collect();
        let health = raw
            .get("health")
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let disk = list(health.get("disk"))
            .iter()
            .map(|entry| {
                let place = entry.as_object().unwrap_or(&empty);
                Disk {
                    label: text(place.get("label")).unwrap_or_default().to_string(),
                    free_bytes: num(place.get("free_bytes")),
                    warn_bytes: num(place.get("warn_bytes")).unwrap_or(0.0),
                    floor_bytes: num(place.get("floor_bytes")).unwrap_or(0.0),
                }
            })
            .collect();
        let memory = health
            .get("memory")
            .and_then(Value::as_object)
            .map(|memory| Memory {
                available_bytes: num(memory.get("available_bytes")),
                warn_bytes: num(memory.get("warn_bytes"))
                    .filter(|warn| *warn > 0.0)
                    .unwrap_or(MEMORY_WARN_BYTES),
            });
        Self {
            agents,
            disk,
            memory,
        }
    }
}

impl Approval {
    /// None when the answer is not `{items: [...]}`: the page's read
    /// failed then. An item without an id or a known kind is left out; an
    /// option without a known action is not counted.
    pub(super) fn list(value: &Value) -> Option<Vec<Self>> {
        let items = value.as_object()?.get("items")?.as_array()?;
        Some(items.iter().filter_map(Self::read).collect())
    }

    fn read(value: &Value) -> Option<Self> {
        let raw = value.as_object()?;
        let id = opt_text(raw.get("id"))?;
        let kind = text(raw.get("kind")).filter(|kind| APPROVAL_KINDS.contains(kind))?;
        let options = list(raw.get("options"))
            .iter()
            .filter_map(Value::as_object)
            .filter(|option| {
                opt_text(option.get("id")).is_some()
                    && text(option.get("label")).is_some()
                    && text(option.get("action"))
                        .is_some_and(|action| APPROVAL_ACTIONS.contains(&action))
            })
            .count();
        let halted = kind == "mission_halted";
        let resume = raw
            .get("resume")
            .and_then(Value::as_object)
            .filter(|_| halted)
            .and_then(|resume| {
                let mission = text(resume.get("endpoint"))?
                    .strip_prefix("/api/missions/")?
                    .strip_suffix("/resume")?;
                if num(resume.get("halt")).is_none()
                    || mission.is_empty()
                    || !mission.bytes().all(|byte| byte.is_ascii_digit())
                {
                    return None;
                }
                mission.parse::<f64>().ok()
            });
        Some(Self {
            id: id.to_string(),
            session_id: owned(text(raw.get("session_id"))),
            halted,
            options,
            resume,
            raw: value.clone(),
        })
    }
}
