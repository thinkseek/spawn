//! A mission's capabilities ([`specs_for_with_fallback`]): its mapping file,
//! the control-plane registry fallback, or one per backlog objective.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use spawn_core::feature_coverage::IntentClause;

use super::ControlPlaneFallback;
use super::mapping::parse_mapping_parts_declared;
use super::model::{Native, Source, Spec};
use super::provenance::Declared;
use super::spawn_repo::is_spawn_repo_mission_with;
use crate::feature_inventory::DEFAULT_REGISTRY_REL;

/// The largest mapping file read. A capability list is identities, not
/// prose: a megabyte is already far more than any mission needs.
const MAX_MAPPING_BYTES: u64 = 1 << 20;

/// Outcome of reading a mission's mapping file from local disk: only
/// `NotFound` is eligible for control-plane `SPAWN_FEATURE_REGISTRY` fallback;
/// corrupt or invalid local files never fall back silently.
enum MappingRead {
    Loaded(Vec<Spec>, Vec<IntentClause>),
    NotFound(String),
    Invalid(String),
}

fn try_spawn_registry_fallback(
    mission: &Value,
    cp: Option<ControlPlaneFallback<'_>>,
    fallback: Vec<Spec>,
    configured_path: Option<String>,
    original_error: &str,
) -> (Vec<Spec>, Vec<IntentClause>, Value) {
    let mission_id = mission["id"].as_i64().unwrap_or_default();
    let declared = Declared::of(&mission["objectives"]);
    if let Some(cp) = cp
        && is_spawn_repo_mission_with(mission, cp.canonical_spawn_repo)
    {
        return match read_mapping_parts_declared(cp.registry, mission_id, &declared) {
            Ok((specs, intent)) => (
                specs,
                intent,
                json!({
                    "kind": "file",
                    "path": cp.registry.display().to_string(),
                    "error": Value::Null,
                    "fallback": true,
                    "configured_path": configured_path,
                }),
            ),
            Err(fb_err) => (
                fallback,
                Vec::new(),
                json!({
                    "kind": "objectives",
                    "path": configured_path.unwrap_or_else(|| cp.registry.display().to_string()),
                    "error": format!("{original_error}; fallback registry {}: {fb_err}", cp.registry.display()),
                }),
            ),
        };
    }
    (
        fallback,
        Vec::new(),
        json!({"kind": "objectives", "path": configured_path, "error": original_error}),
    )
}

/// The mission's capabilities and root intent clauses: a readable mapping
/// file, read-only Spawn control-plane registry fallback when local paths
/// are absent, or one capability per backlog objective.
#[cfg(test)]
pub(super) fn specs_for(mission: &Value) -> (Vec<Spec>, Vec<IntentClause>, Value) {
    specs_for_with_fallback(mission, None)
}

pub(super) fn specs_for_with_fallback(
    mission: &Value,
    cp: Option<ControlPlaneFallback<'_>>,
) -> (Vec<Spec>, Vec<IntentClause>, Value) {
    if let Some(live) = live_specs(mission) {
        return live;
    }
    let fallback = fallback_specs(mission);
    // A mission whose backlog is a directory of its source's main reads
    // its registry from the same mirror: a relative `features` there, or
    // the project's `docs/feature-map/registry.json`; never a file on this
    // host, nor the control plane's registry. An absolute `features` is
    // still the file it names.
    if let Some(mirror) = mission["backlog_mirror"].as_str()
        && !mission["features_file"]
            .as_str()
            .is_some_and(|given| Path::new(given).is_absolute())
    {
        return mirror_specs(
            mission,
            Path::new(mirror),
            mission["features_file"].as_str(),
            fallback,
        );
    }
    let Some(given) = mission["features_file"].as_str() else {
        if fallback.is_empty()
            && let Some(backlog_err) = mission["backlog_error"].as_str()
            && let Some(cp_cfg) = cp
            && is_spawn_repo_mission_with(mission, cp_cfg.canonical_spawn_repo)
        {
            return try_spawn_registry_fallback(
                mission,
                Some(cp_cfg),
                fallback,
                None,
                &format!("backlog unavailable: {backlog_err}"),
            );
        }
        return (
            fallback,
            Vec::new(),
            json!({"kind": "objectives", "path": null, "error": null}),
        );
    };
    let path = match resolve(mission, given) {
        Ok(path) => path,
        Err(error) => {
            return try_spawn_registry_fallback(
                mission,
                cp,
                fallback,
                Some(given.to_string()),
                &error,
            );
        }
    };
    let mission_id = mission["id"].as_i64().unwrap_or_default();
    let declared = Declared::of(&mission["objectives"]);
    match read_mapping_classified(&path, mission_id, &declared) {
        MappingRead::Loaded(specs, intent) => (
            specs,
            intent,
            json!({"kind": "file", "path": path.display().to_string(), "error": null}),
        ),
        MappingRead::Invalid(error) => (
            fallback,
            Vec::new(),
            json!({"kind": "objectives", "path": path.display().to_string(),
                   "error": error}),
        ),
        MappingRead::NotFound(error) => try_spawn_registry_fallback(
            mission,
            cp,
            fallback,
            Some(path.display().to_string()),
            &error,
        ),
    }
}

/// The mission's live snapshot (`feature_map_live`, its registry at its
/// source's main as `spawn integrate` read it), fail-closed: none unless it
/// parses for a mission using the default registry (or naming no custom file).
fn live_specs(mission: &Value) -> Option<(Vec<Spec>, Vec<IntentClause>, Value)> {
    let live = &mission["feature_map_live"];
    let reg = live["registry_path"].as_str()?;
    let shown = format!("main:{reg}");
    let text = live["registry"].as_str()?;
    let feats = mission["features_file"].as_str();
    let custom = feats.is_some_and(|f| !Path::new(f).ends_with(reg));
    if custom || !u64::try_from(text.len()).is_ok_and(|n| n <= MAX_MAPPING_BYTES) {
        return None;
    }
    let declared = Declared::of(&mission["objectives"]);
    let id = mission["id"].as_i64().unwrap_or_default();
    let (specs, intent) = parse_mapping_text(text, &shown, id, &declared).ok()?;
    let head = &live["head_commit"];
    Some((
        specs,
        intent,
        json!({"kind": "file", "path": shown, "error": null, "live": true, "head": head}),
    ))
}

/// The capabilities of a mission whose backlog is read from `mirror`: the
/// registry at main (`given`, else [`DEFAULT_REGISTRY_REL`]). A registry
/// main does not hold yet is no error unless the mission names one: each
/// objective is then its own capability, as without a mapping.
fn mirror_specs(
    mission: &Value,
    mirror: &Path,
    given: Option<&str>,
    fallback: Vec<Spec>,
) -> (Vec<Spec>, Vec<IntentClause>, Value) {
    let mission_id = mission["id"].as_i64().unwrap_or_default();
    let path = given.unwrap_or(DEFAULT_REGISTRY_REL);
    let shown = format!("main:{path}");
    if !mirror.join("HEAD").is_file() {
        let error = format!(
            "workspace unavailable: {} is not a mirror of its own (no HEAD file)",
            mirror.display()
        );
        return (
            fallback,
            Vec::new(),
            json!({"kind": "objectives", "path": shown, "error": error}),
        );
    }
    let read = crate::objectives::mirror_directory(path)
        .and_then(|path| crate::sources::main_blob(mirror, &path));
    let text = match read {
        Ok(Some(text)) => text,
        Ok(None) if given.is_none() => {
            return (
                fallback,
                Vec::new(),
                json!({"kind": "objectives", "path": null, "error": null}),
            );
        }
        Ok(None) => {
            return (
                fallback,
                Vec::new(),
                json!({"kind": "objectives", "path": shown,
                       "error": format!("{shown} is not in the source's main")}),
            );
        }
        Err(error) => {
            return (
                fallback,
                Vec::new(),
                json!({"kind": "objectives", "path": shown, "error": error}),
            );
        }
    };
    if u64::try_from(text.len()).unwrap_or(u64::MAX) > MAX_MAPPING_BYTES {
        let error = format!(
            "{shown} is {} bytes; a feature map is at most {MAX_MAPPING_BYTES}",
            text.len()
        );
        return (
            fallback,
            Vec::new(),
            json!({"kind": "objectives", "path": shown, "error": error}),
        );
    }
    match parse_mapping_text(
        &text,
        &shown,
        mission_id,
        &Declared::of(&mission["objectives"]),
    ) {
        Ok((specs, intent)) => (
            specs,
            intent,
            json!({"kind": "file", "path": shown, "error": null, "mirror": true}),
        ),
        Err(error) => (
            fallback,
            Vec::new(),
            json!({"kind": "objectives", "path": shown, "error": error}),
        ),
    }
}

const MAPPING_CACHE_CAP: usize = 32;

#[derive(Hash, PartialEq, Eq)]
struct MappingCacheKey {
    mission_id: i64,
    text_sha256: [u8; 32],
    declared: Declared,
}

type MappingCacheValue = (Vec<Spec>, Vec<IntentClause>);

fn mapping_cache() -> &'static Mutex<HashMap<MappingCacheKey, MappingCacheValue>> {
    static CACHE: OnceLock<Mutex<HashMap<MappingCacheKey, MappingCacheValue>>> = OnceLock::new();
    CACHE.get_or_init(Mutex::default)
}

/// A mapping's text, `at` naming where it was read: parsed and checked,
/// with what the mission's own objectives declare of it ([`Declared`]).
/// Successful parses are cached by `(mission_id, sha256(text), declared)` so
/// multi-mission `/api/features` reads do not re-parse the same registry JSON
/// on every request.
fn parse_mapping_text(
    text: &str,
    at: &str,
    mission_id: i64,
    declared: &Declared,
) -> Result<(Vec<Spec>, Vec<IntentClause>), String> {
    let key = MappingCacheKey {
        mission_id,
        text_sha256: Sha256::digest(text.as_bytes()).into(),
        declared: declared.clone(),
    };
    if let Some(hit) = mapping_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&key)
        .cloned()
    {
        return Ok(hit);
    }
    let value: Value =
        serde_json::from_str(text).map_err(|error| format!("parse {at}: {error}"))?;
    let parsed = parse_mapping_parts_declared(&value, mission_id, declared)?;
    let mut cache = mapping_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if cache.len() >= MAPPING_CACHE_CAP && !cache.contains_key(&key) {
        cache.clear();
    }
    cache.insert(key, parsed.clone());
    Ok(parsed)
}

/// `given` against the mission's backlog: an absolute path as it is, a
/// relative one beside the backlog the mission names.
pub(in crate::serve) fn resolve(mission: &Value, given: &str) -> Result<PathBuf, String> {
    let path = Path::new(given);
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    let backlog = mission["backlog"]
        .as_str()
        .ok_or_else(|| format!("`{given}` is relative and the mission names no backlog"))?;
    Ok(Path::new(backlog).join(path))
}

/// Check a mapping file at configure time (`spawn mission configure
/// --features`), before the mission stores its path. `mission_id` is the
/// mission being configured when the caller knows it, else 0: an
/// `objective` source that names another mission is refused here too.
pub(crate) fn validate_file(path: &Path, mission_id: i64) -> Result<(), String> {
    read_mapping(path, mission_id).map(|_| ())
}

/// The mapping at `path`, checked, with nothing declared of it: the file
/// alone decides which objectives a capability names. `mission_id` is the
/// mission the file belongs to: an objective source may leave its mission
/// out, and may not name another.
pub(super) fn read_mapping(path: &Path, mission_id: i64) -> Result<Vec<Spec>, String> {
    read_mapping_parts_declared(path, mission_id, &Declared::none()).map(|(specs, _)| specs)
}

/// As [`read_mapping`], with what the mission's objectives declare of the
/// mapping ([`Declared`]), and its registry's root intent clauses.
fn read_mapping_parts_declared(
    path: &Path,
    mission_id: i64,
    declared: &Declared,
) -> Result<(Vec<Spec>, Vec<IntentClause>), String> {
    match read_mapping_classified(path, mission_id, declared) {
        MappingRead::Loaded(specs, intent) => Ok((specs, intent)),
        MappingRead::NotFound(err) | MappingRead::Invalid(err) => Err(err),
    }
}

fn read_mapping_classified(path: &Path, mission_id: i64, declared: &Declared) -> MappingRead {
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return MappingRead::NotFound(format!("read {}: {error}", path.display()));
        }
        Err(error) => {
            return MappingRead::Invalid(format!("read {}: {error}", path.display()));
        }
    };
    if !meta.is_file() {
        return MappingRead::Invalid(format!("{} is not a file", path.display()));
    }
    if meta.len() > MAX_MAPPING_BYTES {
        return MappingRead::Invalid(format!(
            "{} is {} bytes; a feature map is at most {MAX_MAPPING_BYTES}",
            path.display(),
            meta.len()
        ));
    }
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) => {
            return MappingRead::Invalid(format!("read {}: {error}", path.display()));
        }
    };
    match parse_mapping_text(&text, &path.display().to_string(), mission_id, declared) {
        Ok((specs, intent)) => MappingRead::Loaded(specs, intent),
        Err(error) => MappingRead::Invalid(error),
    }
}

/// The capability of every objective when the mission names no mapping:
/// each backlog objective is its own capability, with its native source.
pub(super) fn fallback_specs(mission: &Value) -> Vec<Spec> {
    let mission_id = mission["id"].as_i64().unwrap_or_default();
    mission["objectives"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|objective| {
            let number = u32::try_from(objective["id"].as_u64()?).ok()?;
            let title = objective["title"]
                .as_str()
                .filter(|title| !title.trim().is_empty())
                .map_or_else(|| format!("Objective {number}"), str::to_string);
            Some(Spec {
                id: format!("objective-{number:03}"),
                title: title.clone(),
                summary: None,
                parent: None,
                kind: "capability".to_string(),
                tags: Vec::new(),
                files: Vec::new(),
                relations: Vec::new(),
                objectives: vec![number],
                sources: vec![Source {
                    kind: "objective".to_string(),
                    reference: format!("objective:{mission_id}/{number:03}"),
                    url: None,
                    title: Some(title),
                    native: Some(Native::Objective {
                        mission: mission_id,
                        objective: number,
                    }),
                }],
                verification: None,
                derives_from: Vec::new(),
            })
        })
        .collect()
}
