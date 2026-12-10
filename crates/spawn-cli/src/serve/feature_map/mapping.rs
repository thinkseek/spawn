//! Checking a mapping file ([`parse_mapping`]): a plain `{"features": [...]}`
//! map or a `schema_version: 1` feature registry.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value};
use spawn_core::feature_coverage::{FeatureKind, FeatureVerificationSpec, IntentClause};

use super::fields::{
    files_of, optional_text, relations_of, required_text, tags_of, validate_feature_id,
};
use super::graph::validate_graph;
use super::model::{Native, Source, Spec};
use super::provenance::{
    Declared, ObjectiveMissionBinding, provenance_of, resolve_objective_binding,
};
use super::sources::sources_of;

/// The fields a capability of a plain `{"features": [...]}` mapping takes.
const MAPPING_FEATURE_FIELDS: &[&str] = &[
    "id",
    "title",
    "summary",
    "sources",
    "parent",
    "kind",
    "tags",
    "files",
    "relations",
];

/// The fields a node of a `schema_version: 1` feature registry takes.
const REGISTRY_FEATURE_FIELDS: &[&str] = &[
    "id",
    "title",
    "summary",
    "kind",
    "parent",
    "tags",
    "files",
    "relations",
    "provenance",
    "status_note",
    "verification",
    "derives_from",
];

fn parse_feature_kind(object: &Map<String, Value>, at: &str) -> Result<String, String> {
    let Some(raw) = optional_text(object, "kind", at)?
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
    else {
        return Ok("capability".to_string());
    };
    serde_json::from_value::<FeatureKind>(Value::String(raw.clone()))
        .map_err(|error| format!("{at}.kind is invalid (`{raw}`): {error}"))?;
    Ok(raw)
}

fn parse_verification(
    object: &Map<String, Value>,
    at: &str,
) -> Result<Option<FeatureVerificationSpec>, String> {
    let Some(raw) = object.get("verification") else {
        return Ok(None);
    };
    if raw.is_null() {
        return Ok(None);
    }
    serde_json::from_value::<FeatureVerificationSpec>(raw.clone())
        .map(Some)
        .map_err(|error| format!("{at}.verification: {error}"))
}

/// The root intent clause ids a registry node derives from.
fn derives_from_of(object: &Map<String, Value>, at: &str) -> Result<Vec<String>, String> {
    let Some(raw) = object.get("derives_from") else {
        return Ok(Vec::new());
    };
    if raw.is_null() {
        return Ok(Vec::new());
    }
    let list = raw
        .as_array()
        .ok_or_else(|| format!("{at}.derives_from is an array"))?;
    let mut ids = Vec::with_capacity(list.len());
    for (index, entry) in list.iter().enumerate() {
        let id = entry
            .as_str()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| format!("{at}.derives_from[{index}] is a non-empty string"))?;
        ids.push(id.to_string());
    }
    Ok(ids)
}

/// A registry's root intent clauses (`"intent": [...]`), checked by serde's
/// closed `IntentClause` shape.
fn intent_of(root: &Map<String, Value>) -> Result<Vec<IntentClause>, String> {
    let Some(raw) = root.get("intent") else {
        return Ok(Vec::new());
    };
    if raw.is_null() {
        return Ok(Vec::new());
    }
    serde_json::from_value::<Vec<IntentClause>>(raw.clone())
        .map_err(|error| format!("intent: {error}"))
}

/// How a registry's numeric `provenance.objectives` entries bind for
/// `mission_id`.
///
/// Live-truth scoping rule (the clean-slate `34/51 Planned` regression): a
/// mission-qualified token `"<m>/<n>"` names Mission `m`'s objective and
/// populates `Spec.objectives` ONLY when `mission_id == m`. The
/// [`ObjectiveMissionBinding::Rebound`] rewrite used to rebind a registry's
/// single historical prefix onto the active mission id for portability; after
/// a clean-slate database reset the same id is a fresh mission holding
/// different objective records, so archived `4/<n>` tokens bound onto
/// Mission #1's objectives and dragged already-shipped capabilities back to
/// `planned`. The archived tokens remain `external-objective` provenance
/// links (traceability preserved); those capabilities then land through
/// `feature-landings.json` and the new mission's own declarations.
///
/// `mission_id <= 0` (`spawn mission add` validation before the mission has
/// an id) keeps [`ObjectiveMissionBinding::Any`]: every prefix is accepted as
/// native, exactly as the configure-time validator needs. While the mission's
/// own objectives declare capabilities ([`Declared`], Phase 3), binding is
/// strictly exact too.
fn binding_of(features: &[Value], mission_id: i64, declared: &Declared) -> ObjectiveMissionBinding {
    if mission_id <= 0 {
        return ObjectiveMissionBinding::Any;
    }
    if !declared.is_empty() {
        return ObjectiveMissionBinding::Exact { mission_id };
    }
    match resolve_objective_binding(features, mission_id) {
        // A single historical prefix would be rewritten onto the active
        // mission; live truth scopes qualified tokens strictly instead.
        ObjectiveMissionBinding::Rebound { target_mission, .. } => ObjectiveMissionBinding::Exact {
            mission_id: target_mission,
        },
        binding => binding,
    }
}

/// The objectives `sources` names, in their own order, duplicates and all:
/// a registry may claim one objective on a parent and a child both.
fn objectives_named(sources: &[Source]) -> Vec<u32> {
    sources
        .iter()
        .filter_map(|source| match &source.native {
            Some(Native::Objective { objective, .. }) => Some(*objective),
            _ => None,
        })
        .collect()
}

/// `sources` with what the mission's own objectives declare of capability
/// `id` ([`Declared`]), and the objectives the result names.
///
/// A native claim on an objective that names another capability is dropped
/// (whether the registry wrote it bare, `<n>`, or with this mission's
/// prefix), and an objective that names this capability is bound as a
/// native `objective` source, with its title. Since that mixes two orders,
/// the declarations' and the mapping's, the result is then sorted and made
/// distinct; a mapping nothing is declared over keeps its own order
/// ([`objectives_named`]) untouched.
fn declared_objectives(
    sources: &mut Vec<Source>,
    id: &str,
    mission_id: i64,
    declared: &Declared,
) -> Vec<u32> {
    if declared.is_empty() {
        return objectives_named(sources);
    }
    sources.retain(|source| match &source.native {
        Some(Native::Objective { objective, .. }) => declared.allows(id, *objective),
        _ => true,
    });
    for (objective, title) in declared.objectives_of(id) {
        let reference = format!("objective:{mission_id}/{objective:03}");
        if sources.iter().any(|seen| seen.reference == reference) {
            continue;
        }
        sources.push(Source {
            kind: "objective".to_string(),
            reference,
            url: None,
            title,
            native: Some(Native::Objective {
                mission: mission_id,
                objective,
            }),
        });
    }
    let mut objectives = objectives_named(sources);
    objectives.sort_unstable();
    objectives.dedup();
    objectives
}

/// As [`parse_mapping_parts_declared`], with nothing declared and the
/// registry's intent dropped: the mapping alone decides which objectives a
/// capability names.
#[cfg(test)]
pub(super) fn parse_mapping(value: &Value, mission_id: i64) -> Result<Vec<Spec>, String> {
    parse_mapping_declared(value, mission_id, &Declared::none())
}

/// The capabilities of a feature map, for callers that need nothing of its
/// root intent.
#[cfg(test)]
pub(super) fn parse_mapping_declared(
    value: &Value,
    mission_id: i64,
    declared: &Declared,
) -> Result<Vec<Spec>, String> {
    parse_mapping_parts_declared(value, mission_id, declared).map(|(specs, _)| specs)
}

/// Check a feature map file for `mission_id`, a mission's own: the
/// capabilities' ids and titles, and each capability's provenance sources.
/// Unknown fields are refused (a typo must not silently drop a source), as
/// are two capabilities with one id and one objective claimed by two
/// capabilities (its records would count twice).
///
/// A root with `"schema_version": 1` is the project's curated
/// `FeatureRegistry` (`docs/feature-map/registry.json`): its nodes carry
/// `provenance` instead of `sources` (see `provenance_of`), and one
/// objective may sit on a parent and its children, since the hierarchy
/// shows the same work at two depths rather than claiming it twice. Its
/// root `intent` clauses are returned beside the capabilities, and each
/// node's `derives_from` ids with them.
///
/// `declared` is what the mission's own objectives say of the registry
/// (Phase 3, [`Declared`]): an objective that names its capability binds
/// to that one and no other, whatever the registry's `provenance` claims.
pub(super) fn parse_mapping_parts_declared(
    value: &Value,
    mission_id: i64,
    declared: &Declared,
) -> Result<(Vec<Spec>, Vec<IntentClause>), String> {
    let root = value
        .as_object()
        .ok_or("a feature map is a JSON object with a `features` array")?;
    let registry = registry_format(root)?;
    let intent = if registry {
        intent_of(root)?
    } else {
        Vec::new()
    };
    let features = root
        .get("features")
        .and_then(Value::as_array)
        .ok_or("a feature map has a `features` array")?;
    if features.len() > 10_000 {
        return Err(format!(
            "a feature map has at most 10000 features, not {}",
            features.len()
        ));
    }
    let objective_binding = registry.then(|| binding_of(features, mission_id, declared));
    let mut specs = Vec::with_capacity(features.len());
    let mut ids = BTreeSet::new();
    let mut claims: BTreeMap<u32, String> = BTreeMap::new();
    for (index, feature) in features.iter().enumerate() {
        let at = format!("features[{index}]");
        let object = feature
            .as_object()
            .ok_or_else(|| format!("{at} is an object, not {feature}"))?;
        let allowed: &[&str] = if registry {
            REGISTRY_FEATURE_FIELDS
        } else {
            MAPPING_FEATURE_FIELDS
        };
        if let Some(key) = object.keys().find(|key| !allowed.contains(&key.as_str())) {
            return Err(format!("{at} has an unknown field `{key}`"));
        }
        let id = required_text(object, "id", &at)?;
        validate_feature_id(&id, &format!("{at}.id"))?;
        if !ids.insert(id.clone()) {
            return Err(format!("two features have the id `{id}`"));
        }
        let title = required_text(object, "title", &at)?;
        if title.chars().count() > 200 {
            return Err(format!("{at}.title is at most 200 characters"));
        }
        let summary =
            optional_text(object, "summary", &at)?.filter(|summary| !summary.trim().is_empty());
        let parent = optional_text(object, "parent", &at)?
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        if let Some(parent_id) = &parent {
            validate_feature_id(parent_id, &format!("{at}.parent"))?;
        }
        let kind = parse_feature_kind(object, &at)?;
        let tags = tags_of(object, &at)?;
        let files = files_of(object, &at)?;
        let relations = relations_of(object, &at)?;
        let (verification, derives_from) = if registry {
            optional_text(object, "status_note", &at)?;
            (
                parse_verification(object, &at)?,
                derives_from_of(object, &at)?,
            )
        } else {
            (None, Vec::new())
        };
        let mut sources = if let Some(binding) = objective_binding {
            provenance_of(object, &at, binding)?
        } else {
            sources_of(object, &at, mission_id, &id, &mut claims)?
        };
        let objectives = declared_objectives(&mut sources, &id, mission_id, declared);
        specs.push(Spec {
            id,
            title,
            summary,
            parent,
            kind,
            tags,
            files,
            relations,
            objectives,
            sources,
            verification,
            derives_from,
        });
    }
    validate_graph(&specs, &ids)?;
    Ok((specs, intent))
}

/// Whether `root` is a `schema_version: 1` feature registry (else a plain
/// `{"features": [...]}` map), with only the top-level keys its format takes.
fn registry_format(root: &Map<String, Value>) -> Result<bool, String> {
    let registry = match root.get("schema_version") {
        None => false,
        Some(version) if version.as_u64() == Some(1) => true,
        Some(other) => {
            return Err(format!(
                "a feature registry's `schema_version` is 1, not {other}"
            ));
        }
    };
    if registry {
        if let Some(key) = root.keys().find(|key| {
            !matches!(
                key.as_str(),
                "schema_version" | "initiative_id" | "boundary" | "features" | "intent"
            )
        }) {
            return Err(format!(
                "a feature registry has only `schema_version`, `initiative_id`, \
                 `boundary`, `features` and `intent`, not `{key}`"
            ));
        }
    } else if let Some(key) = root.keys().find(|key| key.as_str() != "features") {
        return Err(format!("a feature map has only `features`, not `{key}`"));
    }
    Ok(registry)
}
