//! Shared graph builder primitives: diagnostics, `catch_unwind` parsing, unit deduplication, finish.

use std::collections::{BTreeMap, BTreeSet};

use spawn_core::feature_deps::{
    CodeGraph, Diagnostic, DiagnosticCode, FileClass, FileEdge, FileInfo, Language, Unit,
};

use super::MAX_REEXPORT_DEPTH;
use super::paths::join;

pub(super) enum Follow {
    Found(String, bool),
    NotFound,
    TooDeep,
}

pub(super) fn diagnostic(
    code: DiagnosticCode,
    path: &str,
    line: Option<u32>,
    message: String,
) -> Diagnostic {
    Diagnostic {
        code,
        path: path.to_string(),
        line,
        message,
    }
}

pub(super) fn manifest_unread(path: &str, error: &crate::manifest::TomlError) -> Diagnostic {
    diagnostic(
        DiagnosticCode::ManifestUnsupported,
        path,
        (error.line > 0).then_some(error.line),
        format!("not read, no unit made: {}", error.message),
    )
}

pub(super) fn too_deep_reexport(path: &str, line: u32, name: &str, source: &str) -> Diagnostic {
    diagnostic(
        DiagnosticCode::ReexportTooDeep,
        path,
        Some(line),
        format!("{name} from {source}: re-exports past {MAX_REEXPORT_DEPTH} hops, no edge claimed"),
    )
}

pub(super) fn dynamic_unresolved(
    diagnostics: &mut Vec<Diagnostic>,
    path: &str,
    lines: &[u32],
    message: &str,
) {
    for &line in lines {
        diagnostics.push(diagnostic(
            DiagnosticCode::DynamicUnresolved,
            path,
            Some(line),
            message.to_string(),
        ));
    }
}

pub(super) fn parse_file<T>(
    facts: &mut BTreeMap<String, T>,
    diagnostics: &mut Vec<Diagnostic>,
    path: &str,
    parse: impl FnOnce() -> Result<T, String>,
) {
    let parsed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(parse))
        .unwrap_or_else(|_| Err("the lexer panicked on this file".to_string()));
    match parsed {
        Ok(f) => {
            facts.insert(path.to_string(), f);
        }
        Err(e) => diagnostics.push(diagnostic(DiagnosticCode::Unparsed, path, None, e)),
    }
}

#[derive(Clone, Copy)]
pub(super) struct UnitNaming {
    pub manifest: &'static str,
    pub label: &'static str,
    pub prefix: &'static str,
}

pub(super) fn assign_unique_units<U>(
    names: BTreeMap<String, Vec<String>>,
    naming: UnitNaming,
    units: &mut BTreeMap<String, U>,
    by_name: &mut BTreeMap<String, String>,
    diagnostics: &mut Vec<Diagnostic>,
    set_id: impl Fn(&mut U, String),
) {
    for (name, roots) in names {
        if let [root] = roots.as_slice() {
            if let Some(unit) = units.get_mut(root) {
                set_id(unit, format!("{}{name}", naming.prefix));
            }
            by_name.insert(name, root.clone());
        } else {
            for root in roots {
                diagnostics.push(diagnostic(
                    DiagnosticCode::ManifestUnsupported,
                    &join(&root, naming.manifest),
                    None,
                    format!(
                        "{} {name} is not unique in the repository: no unit made",
                        naming.label
                    ),
                ));
            }
        }
    }
}

pub(super) fn declared_prefixed_units(
    deps: &[String],
    known_names: &BTreeSet<&str>,
    prefix: &str,
    self_id: Option<&str>,
) -> Vec<String> {
    deps.iter()
        .filter(|d| known_names.contains(d.as_str()))
        .map(|d| format!("{prefix}{d}"))
        .filter(|id| Some(id.as_str()) != self_id)
        .collect()
}

pub(super) fn entry_file_set(units: &[Unit]) -> BTreeSet<&str> {
    units
        .iter()
        .flat_map(|u| u.entry_files.iter().map(String::as_str))
        .collect()
}

pub(super) fn file_infos(
    sources: &BTreeMap<String, String>,
    is_source: impl Fn(&str) -> bool,
    is_test: impl Fn(&str) -> bool,
    language: impl Fn(&str) -> Language,
    unit_of: impl Fn(&str) -> Option<String>,
    is_entry: impl Fn(&str) -> bool,
    parsed: impl Fn(&str) -> bool,
) -> BTreeMap<String, FileInfo> {
    sources
        .keys()
        .filter(|path| is_source(path))
        .map(|path| {
            (
                path.clone(),
                FileInfo {
                    language: language(path),
                    unit: unit_of(path),
                    class: if is_test(path) {
                        FileClass::Test
                    } else {
                        FileClass::Source
                    },
                    is_entry: is_entry(path),
                    in_module_tree: false,
                    parsed: parsed(path),
                },
            )
        })
        .collect()
}

pub(super) fn finish(
    mut units: Vec<Unit>,
    edges: BTreeSet<FileEdge>,
    files: BTreeMap<String, FileInfo>,
    mut diagnostics: Vec<Diagnostic>,
    external_imports: usize,
) -> CodeGraph {
    units.sort_by(|a, b| (&a.id, &a.root).cmp(&(&b.id, &b.root)));
    diagnostics.sort();
    diagnostics.dedup();
    CodeGraph {
        units,
        edges: edges.into_iter().collect(),
        files,
        diagnostics,
        external_imports,
    }
}
