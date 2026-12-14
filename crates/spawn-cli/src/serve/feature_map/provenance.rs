//! A registry node's `provenance` lists, as sources ([`provenance_of`]),
//! and what a mission's own objectives declare of them ([`Declared`]).

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value};

use super::model::{Native, Source};

/// A registry node's `provenance` lists, in the order their sources are
/// listed, and the source kind each non-native entry becomes.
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

/// The most entries one `provenance` list holds.
const MAX_PROVENANCE_ENTRIES: usize = 500;

/// How a `schema_version: 1` registry's numeric `provenance.objectives` entries
/// bind to native mission objectives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ObjectiveMissionBinding {
    /// Mission ID not yet known (`mission_id <= 0`, e.g. `mission add`
    /// validation): any `<m>/<n>` or bare `<n>` is accepted as native.
    Any,
    /// Exact match: `<m>/<n>` is native iff `m == mission_id`; bare `<n>` is
    /// native to `mission_id`.
    Exact { mission_id: i64 },
    /// Portable single-mission registry rebinding: all numeric `<m>/<n>` entries
    /// across the registry declare a single historical mission prefix
    /// (`source_mission != target_mission`) and no bare numeric entries exist.
    /// Bind `<source_mission>/<n>` natively to `target_mission`.
    Rebound {
        source_mission: i64,
        target_mission: i64,
    },
}

/// What a mission's **own** backlog objectives declare of the registry
/// (Phase 3): each objective may name the capability it advances
/// (`feature`), so the binding between an objective and a capability is
/// the objective's own, not a guess from the registry's `provenance`.
///
/// While a mission declares any binding, the registry's numeric
/// `provenance.objectives` entries are read strictly: no historical
/// prefix is rebound onto this mission ([`resolve_objective_binding`]'s
/// [`ObjectiveMissionBinding::Rebound`] would claim another mission's
/// objectives as this one's), and a native claim on a capability the
/// declaring objective does not name counts for nothing.
#[derive(Debug, Default, Clone, PartialEq, Eq, Hash)]
pub(super) struct Declared {
    /// Each capability's declaring objectives, with their titles, by
    /// objective number.
    by_feature: BTreeMap<String, BTreeMap<u32, Option<String>>>,
    /// The capability each objective declares.
    by_objective: BTreeMap<u32, String>,
}

impl Declared {
    /// Nothing declared: the registry is read as it always was.
    pub(super) fn none() -> Self {
        Self::default()
    }

    /// What `objectives` (a mission's objective rows, each
    /// `{id, title, feature}`) declare. A row with no `feature`, or with an
    /// id no objective number can be, declares nothing.
    pub(super) fn of(objectives: &Value) -> Self {
        let mut declared = Self::default();
        for row in objectives.as_array().into_iter().flatten() {
            let Some(number) = row["id"].as_u64().and_then(|id| u32::try_from(id).ok()) else {
                continue;
            };
            let Some(feature) = row["feature"]
                .as_str()
                .map(str::trim)
                .filter(|feature| !feature.is_empty())
            else {
                continue;
            };
            let title = row["title"]
                .as_str()
                .map(str::trim)
                .filter(|title| !title.is_empty())
                .map(str::to_string);
            declared
                .by_feature
                .entry(feature.to_string())
                .or_default()
                .insert(number, title);
            declared.by_objective.insert(number, feature.to_string());
        }
        declared
    }

    /// Whether any objective declares a capability.
    pub(super) fn is_empty(&self) -> bool {
        self.by_objective.is_empty()
    }

    /// The objectives that declare capability `feature`, lowest first,
    /// each with its title.
    pub(super) fn objectives_of(&self, feature: &str) -> Vec<(u32, Option<String>)> {
        self.by_feature
            .get(feature)
            .into_iter()
            .flatten()
            .map(|(number, title)| (*number, title.clone()))
            .collect()
    }

    /// Whether objective `number` is `feature`'s, as far as the mission's
    /// objectives say: an objective that declares another capability is
    /// never counted on this one, and one that declares none is left as
    /// the registry has it.
    pub(super) fn allows(&self, feature: &str, number: u32) -> bool {
        self.by_objective
            .get(&number)
            .is_none_or(|declared| declared == feature)
    }
}

fn parse_positive_whole(text: &str) -> Option<i64> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse::<i64>().ok().filter(|number| *number >= 1)
}

fn parse_positive_u32(text: &str) -> Option<u32> {
    parse_positive_whole(text).and_then(|number| u32::try_from(number).ok())
}

fn parse_mission_objective(raw: &str) -> Option<(i64, u32)> {
    let (mission, objective) = raw.split_once('/')?;
    Some((
        parse_positive_whole(mission)?,
        parse_positive_u32(objective)?,
    ))
}

/// Determine how `schema_version: 1` registry `provenance.objectives` entries
/// bind to `mission_id`.
///
/// Only when every numeric entry in the registry shares one single historical
/// `<m>/<n>` prefix (`m != mission_id`) and there are no bare `<n>` entries does
/// the registry rebind that single mission prefix to `mission_id`. Registries
/// referencing multiple numeric missions keep strict exact matching so foreign
/// mission references stay `external-objective` links.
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
            .and_then(Value::as_object)
            .and_then(|provenance| provenance.get("objectives"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        for entry in objectives {
            let Some(raw) = entry.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                continue;
            };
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

/// A registry node's `provenance`, as sources. Every list is strings:
///
/// - `objectives`: `"<number>"` or `"<mission>/<number>"` naming this map's
///   mission (including a portable single-mission prefix rebound by
///   [`resolve_objective_binding`], or any mission while unknown, `0`) is a
///   native `objective` source, the one that decides the state; anything else
///   (a foreign mission in a multi-mission registry, an initiative id such as
///   `t559u`) is an `external-objective` link;
/// - `tasks`: a whole number is a native `task`, any other name an
///   `external-task` link;
/// - `deploys`: a whole number is a native `deploy` event, any other name an
///   `external-deploy` link;
/// - `agents`, `commits`, `tests`, `artifacts` and `discussions` are
///   external `agent`, `commit`, `test`, `artifact` and `discussion` links.
///
/// One reference twice in a node is one source; unknown lists are refused.
pub(super) fn provenance_of(
    object: &Map<String, Value>,
    at: &str,
    binding: ObjectiveMissionBinding,
) -> Result<Vec<Source>, String> {
    let Some(value) = object.get("provenance") else {
        return Ok(Vec::new());
    };
    if value.is_null() {
        return Ok(Vec::new());
    }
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
        let Some(list) = provenance.get(*field) else {
            continue;
        };
        if list.is_null() {
            continue;
        }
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
            let raw = entry
                .as_str()
                .map(str::trim)
                .filter(|raw| !raw.is_empty())
                .ok_or_else(|| format!("{at} is a non-empty string, not {entry}"))?;
            if raw.chars().count() > 300 || raw.chars().any(char::is_control) {
                return Err(format!(
                    "{at} is at most 300 characters, without control characters"
                ));
            }
            let source = provenance_source(field, external, raw, binding);
            if !sources
                .iter()
                .any(|seen| seen.reference == source.reference)
            {
                sources.push(source);
            }
        }
    }
    Ok(sources)
}

/// One `provenance` entry as a source: native when it names a record this
/// map's mission holds, an external link otherwise.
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
