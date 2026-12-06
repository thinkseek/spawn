//! The project a truth request names ([`resolve_truth_target`]): the default
//! project, `?project=<name>` or `?mission=<id>`.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::config::FeatureCoverageSource;
use crate::serve::{BAD_REQUEST, objective_missions, open_store};

fn query_param_presence<'a>(query: &'a str, name: &str) -> Option<&'a str> {
    query
        .split('&')
        .find_map(|pair| match pair.split_once('=') {
            Some((key, value)) => (key == name).then_some(value),
            None => (pair == name).then_some(""),
        })
}

fn decode_query_component(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'%' {
            let hi = *bytes.get(idx + 1)?;
            let lo = *bytes.get(idx + 2)?;
            let hex = [hi, lo];
            let hex_str = std::str::from_utf8(&hex).ok()?;
            let byte = u8::from_str_radix(hex_str, 16).ok()?;
            out.push(byte);
            idx += 3;
        } else {
            out.push(bytes[idx]);
            idx += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
std::thread_local! {
    static TEST_DEFAULT_PROJECT: std::cell::RefCell<Option<(PathBuf, PathBuf)>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(in crate::serve) fn with_test_default_project<T>(
    root: &Path,
    registry: &Path,
    f: impl FnOnce() -> T,
) -> T {
    struct Reset(Option<(PathBuf, PathBuf)>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_DEFAULT_PROJECT.with(|slot| *slot.borrow_mut() = self.0.take());
        }
    }
    let prev = TEST_DEFAULT_PROJECT.with(|slot| {
        slot.borrow_mut()
            .replace((root.to_path_buf(), registry.to_path_buf()))
    });
    let _reset = Reset(prev);
    f()
}

fn default_project_paths() -> (PathBuf, PathBuf) {
    #[cfg(test)]
    if let Some(overridden) = TEST_DEFAULT_PROJECT.with(|slot| slot.borrow().clone()) {
        return overridden;
    }
    let root = crate::feature_inventory::default_root();
    let registry = crate::feature_inventory::default_registry_path(&root);
    (root, registry)
}

/// The project root and registry a truth request reads: `?mission=<id>`'s
/// ([`mission_truth_target`]), `?project=<name>`'s, or the default
/// project's. Every path is a read: none goes through the write helper a
/// `POST /api/features/associate` takes.
pub(super) fn resolve_truth_target(query: &str) -> Result<(PathBuf, PathBuf), (u16, Value)> {
    if query_param_presence(query, "mission").is_some() {
        return mission_truth_target(crate::serve::feature_coverage_source_for_query(query)?);
    }
    if let Some(raw_project) = query_param_presence(query, "project") {
        let decoded = decode_query_component(raw_project).unwrap_or_default();
        let trimmed = decoded.trim();
        if trimmed.is_empty() {
            return Err((
                400,
                json!({
                    "error": format!("{BAD_REQUEST}empty project parameter"),
                    "code": "bad_project",
                }),
            ));
        }
        return resolve_named_project(trimmed);
    }
    default_truth_target()
}

/// The coverage source a truth request reads:
///
/// * `?mission=<id>` and the unscoped route resolve through the same
///   read-only coverage-source resolution as `GET /api/features/coverage`
///   ([`crate::serve::feature_coverage_source_for_query`]): a live
///   repository is computed in place; a `PrecomputedSnapshot` is served
///   from its verified sibling `feature-truth.json` (the truth handler's
///   fail-closed snapshot arm), never by crawling the RSI directory;
/// * `?project=<name>` names a mission project whose paths are live
///   checkouts (the named-project resolution below).
pub(super) fn resolve_truth_source(query: &str) -> Result<FeatureCoverageSource, (u16, Value)> {
    if query_param_presence(query, "mission").is_some() {
        return crate::serve::feature_coverage_source_for_query(query);
    }
    if query_param_presence(query, "project").is_some() {
        let (root, registry) = resolve_truth_target(query)?;
        return Ok(FeatureCoverageSource::LiveRepo { root, registry });
    }
    crate::serve::feature_coverage_source_for_query("")
}

/// A mission's truth target, from the coverage source its project has
/// (`feature_coverage_source_for_query`'s read-only resolution): a live
/// repository is read in place; a precomputed snapshot ships no source
/// tree, so the mission reads what the deployment's own project does (the
/// unscoped route's target). A read never answers the registry's
/// read-only refusal: that is the association write's answer.
pub(super) fn mission_truth_target(
    source: FeatureCoverageSource,
) -> Result<(PathBuf, PathBuf), (u16, Value)> {
    match source {
        FeatureCoverageSource::LiveRepo { root, registry } => Ok((root, registry)),
        FeatureCoverageSource::PrecomputedSnapshot { .. } => default_truth_target(),
    }
}

/// The default project's root and registry; 404 when the registry is not
/// there.
fn default_truth_target() -> Result<(PathBuf, PathBuf), (u16, Value)> {
    let (root, registry) = default_project_paths();
    if !registry.exists() {
        return Err((
            404,
            json!({
                "error": format!("feature registry not found at {}", registry.display()),
                "code": "registry_not_found",
            }),
        ));
    }
    Ok((root, registry))
}

fn resolve_named_project(name: &str) -> Result<(PathBuf, PathBuf), (u16, Value)> {
    let (default_root, default_registry) = default_project_paths();
    if default_registry.exists()
        && (name.eq_ignore_ascii_case("default")
            || project_matches_name(name, &default_root, &default_registry))
    {
        return Ok((default_root, default_registry));
    }
    if let Ok(store) = open_store()
        && let Ok(missions) = objective_missions(&store)
    {
        for mission in &missions {
            let Some(id) = mission["id"].as_i64() else {
                continue;
            };
            let Some((root, registry)) = crate::serve::coverage_mission_paths(mission, id) else {
                continue;
            };
            if name == id.to_string() || project_matches_name(name, &root, &registry) {
                return Ok((root, registry));
            }
        }
    }
    Err((
        404,
        json!({
            "error": format!("unknown project {name:?}"),
            "code": "project_not_found",
            "project": name,
        }),
    ))
}

fn project_matches_name(wanted: &str, root: &Path, registry_path: &Path) -> bool {
    if root
        .file_name()
        .and_then(|dir| dir.to_str())
        .is_some_and(|dir| dir.eq_ignore_ascii_case(wanted))
    {
        return true;
    }
    crate::feature_inventory::load_registry(registry_path)
        .is_ok_and(|reg| reg.boundary.project_name.eq_ignore_ascii_case(wanted))
}
