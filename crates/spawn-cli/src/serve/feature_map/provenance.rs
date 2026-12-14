//! Registry `provenance` lists as [`Source`]s and mission objective declarations ([`Declared`]).

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value};

use crate::serve::trimmed;

use super::model::{Native, Source};

const PROVENANCE_FIELDS: &[(&str, &str)] = &[
    ("objectives", "external-objective"),
    ("tasks", "external-task"),
    ("agents", "agent"),
    ("commits", "commit"),
    ("tests", "test"),
    ("deploys", "external-deploy"),
    ("artifacts", "artifact"),
    ("discussions", "discussion"),
];
const MAX_PROVENANCE_ENTRIES: usize = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ObjectiveMissionBinding {
    Any,
    Exact {
        mission_id: i64,
    },
    Rebound {
        source_mission: i64,
        target_mission: i64,
    },
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Hash)]
pub(super) struct Declared {
    by_feature: BTreeMap<String, BTreeMap<u32, Option<String>>>,
    by_objective: BTreeMap<u32, String>,
}

impl Declared {
    pub(super) fn none() -> Self {
        Self::default()
    }

    pub(super) fn of(objectives: &Value) -> Self {
        let mut declared = Self::default();
        for row in objectives.as_array().into_iter().flatten() {
            let Some(number) = row["id"].as_u64().and_then(|id| u32::try_from(id).ok()) else {
                continue;
            };
            let Some(feature) = trimmed(&row["feature"]) else {
                continue;
            };
            let title = trimmed(&row["title"]).map(str::to_string);
            declared
                .by_feature
                .entry(feature.to_string())
                .or_default()
                .insert(number, title);
            declared.by_objective.insert(number, feature.to_string());
        }
        declared
    }

    pub(super) fn is_empty(&self) -> bool {
        self.by_objective.is_empty()
    }

    pub(super) fn objectives_of(&self, feature: &str) -> Vec<(u32, Option<String>)> {
        self.by_feature
            .get(feature)
            .into_iter()
            .flatten()
            .map(|(number, title)| (*number, title.clone()))
            .collect()
    }

    pub(super) fn allows(&self, feature: &str, number: u32) -> bool {
        self.by_objective
            .get(&number)
            .is_none_or(|declared| declared == feature)
    }
}

fn parse_positive_whole(text: &str) -> Option<i64> {
    (!text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()))
        .then(|| text.parse::<i64>().ok().filter(|n| *n >= 1))
        .flatten()
}

fn parse_positive_u32(text: &str) -> Option<u32> {
    parse_positive_whole(text).and_then(|n| u32::try_from(n).ok())
}

fn parse_mission_objective(raw: &str) -> Option<(i64, u32)> {
    let (mission, objective) = raw.split_once('/')?;
    Some((
        parse_positive_whole(mission)?,
        parse_positive_u32(objective)?,
    ))
}

pub(super) fn resolve_objective_binding(
    features: &[Value],
    mission_id: i64,
) -> ObjectiveMissionBinding {
    if mission_id <= 0 {
        return ObjectiveMissionBinding::Any;
    }
    let mut declared_missions: BTreeSet<i64> = BTreeSet::new();
    let mut has_bare_numeric = false;
    for feature in features {
        let Some(objectives) = feature
            .get("provenance")
            .and_then(|p| p.get("objectives"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        for raw in objectives.iter().filter_map(trimmed) {
            if let Some((declared, _)) = parse_mission_objective(raw) {
                declared_missions.insert(declared);
            } else if parse_positive_u32(raw).is_some() {
                has_bare_numeric = true;
            }
        }
    }
    if !has_bare_numeric
        && declared_missions.len() == 1
        && let Some(&source_mission) = declared_missions.iter().next()
        && source_mission != mission_id
    {
        return ObjectiveMissionBinding::Rebound {
            source_mission,
            target_mission: mission_id,
        };
    }
    ObjectiveMissionBinding::Exact { mission_id }
}

pub(super) fn provenance_of(
    object: &Map<String, Value>,
    at: &str,
    binding: ObjectiveMissionBinding,
) -> Result<Vec<Source>, String> {
    let Some(value) = object.get("provenance").filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    let place = format!("{at}.provenance");
    let provenance = value
        .as_object()
        .ok_or_else(|| format!("{place} is an object"))?;
    if let Some(key) = provenance
        .keys()
        .find(|key| !PROVENANCE_FIELDS.iter().any(|(name, _)| name == key))
    {
        return Err(format!("{place} has an unknown field `{key}`"));
    }
    let mut sources: Vec<Source> = Vec::new();
    for (field, external) in PROVENANCE_FIELDS {
        let Some(list) = provenance.get(*field).filter(|v| !v.is_null()) else {
            continue;
        };
        let list = list
            .as_array()
            .ok_or_else(|| format!("{place}.{field} is an array of strings"))?;
        if list.len() > MAX_PROVENANCE_ENTRIES {
            return Err(format!(
                "{place}.{field} has at most {MAX_PROVENANCE_ENTRIES} entries"
            ));
        }
        for (index, entry) in list.iter().enumerate() {
            let at = format!("{place}.{field}[{index}]");
            let raw =
                trimmed(entry).ok_or_else(|| format!("{at} is a non-empty string, not {entry}"))?;
            if raw.chars().count() > 300 || raw.chars().any(char::is_control) {
                return Err(format!(
                    "{at} is at most 300 characters, without control characters"
                ));
            }
            let source = provenance_source(field, external, raw, binding);
            if !sources.iter().any(|s| s.reference == source.reference) {
                sources.push(source);
            }
        }
    }
    Ok(sources)
}

fn provenance_source(
    field: &str,
    external: &str,
    raw: &str,
    binding: ObjectiveMissionBinding,
) -> Source {
    let native = match field {
        "objectives" => {
            if let Some((mission, objective)) = parse_mission_objective(raw) {
                match binding {
                    ObjectiveMissionBinding::Any => Some(Native::Objective { mission, objective }),
                    ObjectiveMissionBinding::Exact { mission_id } if mission == mission_id => {
                        Some(Native::Objective { mission, objective })
                    }
                    ObjectiveMissionBinding::Rebound {
                        source_mission,
                        target_mission,
                    } if mission == source_mission => Some(Native::Objective {
                        mission: target_mission,
                        objective,
                    }),
                    _ => None,
                }
            } else {
                parse_positive_u32(raw).map(|objective| {
                    let mission = match binding {
                        ObjectiveMissionBinding::Any => 0,
                        ObjectiveMissionBinding::Exact { mission_id }
                        | ObjectiveMissionBinding::Rebound {
                            target_mission: mission_id,
                            ..
                        } => mission_id,
                    };
                    Native::Objective { mission, objective }
                })
            }
        }
        "tasks" => parse_positive_whole(raw).map(Native::Task),
        "deploys" => parse_positive_whole(raw).map(Native::Deploy),
        _ => None,
    };
    let (kind, reference) = match &native {
        Some(Native::Objective { mission, objective }) => (
            "objective".to_string(),
            if *mission > 0 {
                format!("objective:{mission}/{objective:03}")
            } else {
                format!("objective:{objective:03}")
            },
        ),
        Some(Native::Task(task)) => ("task".to_string(), format!("task:{task}")),
        Some(Native::Deploy(event)) => ("deploy".to_string(), format!("deploy:{event}")),
        _ => (external.to_string(), format!("{external}:{raw}")),
    };
    Source {
        kind,
        reference,
        url: None,
        title: None,
        native,
    }
}
