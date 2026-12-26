//! Feature mapping parser: plain `{"features": [...]}` or `schema_version: 1` registry.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value};
use spawn_core::feature_coverage::{
    EffectProbe, FeatureKind, FeatureVerificationSpec, IntentClause,
};
use spawn_core::feature_priority::ChainTier;

use super::fields::{
    files_of, optional_text, relations_of, required_text, tags_of, validate_feature_id,
};
use super::graph::validate_graph;
use super::model::{Native, Source, Spec};
use super::provenance::{
    Declared, ObjectiveMissionBinding, provenance_of, resolve_objective_binding,
};
use super::sources::sources_of;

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
    "chain_tier",
    "effect_probe",
];

fn parse_feature_kind(object: &Map<String, Value>, at: &str) -> Result<String, String> {
    let Some(raw) = optional_text(object, "kind", at)?
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
    else {
        return Ok("capability".to_string());
    };
    serde_json::from_value::<FeatureKind>(Value::String(raw.clone()))
        .map_err(|error| format!("{at}.kind is invalid (`{raw}`): {error}"))?;
    Ok(raw)
}

fn parse_optional_json<T: serde::de::DeserializeOwned>(
    object: &Map<String, Value>,
    key: &str,
    label: &str,
) -> Result<Option<T>, String> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(raw) => serde_json::from_value::<T>(raw.clone())
            .map(Some)
            .map_err(|error| format!("{label}: {error}")),
    }
}

fn derives_from_of(object: &Map<String, Value>, at: &str) -> Result<Vec<String>, String> {
    let Some(raw) = object.get("derives_from").filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    let list = raw
        .as_array()
        .ok_or_else(|| format!("{at}.derives_from is an array"))?;
    list.iter()
        .enumerate()
        .map(|(index, entry)| {
            entry
                .as_str()
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_string)
                .ok_or_else(|| format!("{at}.derives_from[{index}] is a non-empty string"))
        })
        .collect()
}

fn binding_of(features: &[Value], mission_id: i64, declared: &Declared) -> ObjectiveMissionBinding {
    if mission_id <= 0 {
        return ObjectiveMissionBinding::Any;
    }
    if !declared.is_empty() {
        return ObjectiveMissionBinding::Exact { mission_id };
    }
    match resolve_objective_binding(features, mission_id) {
        ObjectiveMissionBinding::Rebound { target_mission, .. } => ObjectiveMissionBinding::Exact {
            mission_id: target_mission,
        },
        binding => binding,
    }
}

fn objectives_named(sources: &[Source]) -> Vec<u32> {
    sources
        .iter()
        .filter_map(|source| match &source.native {
            Some(Native::Objective { objective, .. }) => Some(*objective),
            _ => None,
        })
        .collect()
}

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

#[cfg(test)]
pub(super) fn parse_mapping(value: &Value, mission_id: i64) -> Result<Vec<Spec>, String> {
    parse_mapping_declared(value, mission_id, &Declared::none())
}

#[cfg(test)]
pub(super) fn parse_mapping_declared(
    value: &Value,
    mission_id: i64,
    declared: &Declared,
) -> Result<Vec<Spec>, String> {
    parse_mapping_parts_declared(value, mission_id, declared).map(|(specs, _)| specs)
}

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
        parse_optional_json::<Vec<IntentClause>>(root, "intent", "intent")?.unwrap_or_default()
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
    let allowed = if registry {
        REGISTRY_FEATURE_FIELDS
    } else {
        MAPPING_FEATURE_FIELDS
    };
    let mut specs = Vec::with_capacity(features.len());
    let mut ids = BTreeSet::new();
    let mut claims: BTreeMap<u32, String> = BTreeMap::new();
    for (index, feature) in features.iter().enumerate() {
        let at = format!("features[{index}]");
        let object = feature
            .as_object()
            .ok_or_else(|| format!("{at} is an object, not {feature}"))?;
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
        let summary = optional_text(object, "summary", &at)?.filter(|s| !s.trim().is_empty());
        let parent = optional_text(object, "parent", &at)?
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        if let Some(parent_id) = &parent {
            validate_feature_id(parent_id, &format!("{at}.parent"))?;
        }
        let (verification, derives_from, chain_tier, effect_probe) = if registry {
            optional_text(object, "status_note", &at)?;
            (
                parse_optional_json::<FeatureVerificationSpec>(
                    object,
                    "verification",
                    &format!("{at}.verification"),
                )?,
                derives_from_of(object, &at)?,
                parse_optional_json::<ChainTier>(
                    object,
                    "chain_tier",
                    &format!("{at}.chain_tier"),
                )?,
                parse_optional_json::<EffectProbe>(
                    object,
                    "effect_probe",
                    &format!("{at}.effect_probe"),
                )?,
            )
        } else {
            (None, Vec::new(), None, None)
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
            kind: parse_feature_kind(object, &at)?,
            tags: tags_of(object, &at)?,
            files: files_of(object, &at)?,
            relations: relations_of(object, &at)?,
            objectives,
            sources,
            verification,
            derives_from,
            chain_tier,
            effect_probe,
        });
    }
    validate_graph(&specs, &ids)?;
    Ok((specs, intent))
}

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
