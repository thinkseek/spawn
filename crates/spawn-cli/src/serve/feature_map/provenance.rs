//! A registry node's `provenance` lists, as sources ([`provenance_of`]).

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

/// A registry node's `provenance`, as sources. Every list is strings:
///
/// - `objectives`: `"<mission>/<number>"` naming this map's mission (or any
///   mission while it is not known yet, 0) is a native `objective` source,
///   the one that decides the state; anything else (another mission, an
///   initiative id such as `t559u`) is an `external-objective` link;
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
    mission_id: i64,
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
            let source = provenance_source(field, external, raw, mission_id);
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
fn provenance_source(field: &str, external: &str, raw: &str, mission_id: i64) -> Source {
    let whole = |text: &str| -> Option<i64> {
        if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        text.parse::<i64>().ok().filter(|number| *number >= 1)
    };
    let native = match field {
        "objectives" => raw.split_once('/').and_then(|(mission, objective)| {
            let mission = whole(mission)?;
            let objective = u32::try_from(whole(objective)?).ok()?;
            (mission_id <= 0 || mission == mission_id)
                .then_some(Native::Objective { mission, objective })
        }),
        "tasks" => whole(raw).map(Native::Task),
        "deploys" => whole(raw).map(Native::Deploy),
        _ => None,
    };
    let (kind, reference) = match &native {
        Some(Native::Objective { mission, objective }) => (
            "objective".to_string(),
            format!("objective:{mission}/{objective:03}"),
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
