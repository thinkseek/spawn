//! What every language graph does the same way: naming a diagnostic, reading
//! one source under `catch_unwind`, describing every source file, and the
//! deterministic finish that orders and dedupes what the builder collected.

use std::collections::{BTreeMap, BTreeSet};

use spawn_core::feature_deps::{
    CodeGraph, Diagnostic, DiagnosticCode, FileClass, FileEdge, FileInfo, Language, Unit,
};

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

/// The diagnostic for a TOML manifest that could not be read: listed with its
/// line when it has one, and no unit guessed from it.
pub(super) fn manifest_unread(path: &str, error: &crate::manifest::TomlError) -> Diagnostic {
    diagnostic(
        DiagnosticCode::ManifestUnsupported,
        path,
        (error.line > 0).then_some(error.line),
        format!("not read, no unit made: {}", error.message),
    )
}

/// One diagnostic per non-literal dynamic import in one file: the import is
/// counted as external, never guessed at.
pub(super) fn dynamic_unresolved(
    diagnostics: &mut Vec<Diagnostic>,
    path: &str,
    lines: &[u32],
    message: &str,
) {
    for line in lines {
        diagnostics.push(diagnostic(
            DiagnosticCode::DynamicUnresolved,
            path,
            Some(*line),
            message.to_string(),
        ));
    }
}

/// Read one source with its language's parser under `catch_unwind`, record the
/// facts it gives, and list the file as `Unparsed` when the parser refused it
/// or panicked on it: one hostile file never stops the graph.
pub(super) fn parse_file<T>(
    facts: &mut BTreeMap<String, T>,
    diagnostics: &mut Vec<Diagnostic>,
    path: &str,
    parse: impl FnOnce() -> Result<T, String>,
) {
    let parsed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(parse))
        .unwrap_or_else(|_| Err("the lexer panicked on this file".to_string()));
    match parsed {
        Ok(parsed_facts) => {
            facts.insert(path.to_string(), parsed_facts);
        }
        Err(error) => diagnostics.push(diagnostic(DiagnosticCode::Unparsed, path, None, error)),
    }
}

/// The [`FileInfo`] of every source file: the unit that owns it, its class and
/// whether it was parsed. Shared by the graphs that classify a file by path
/// alone, rather than by the module tree.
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
            let info = FileInfo {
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
            };
            (path.clone(), info)
        })
        .collect()
}

/// Finish a graph: units in id order, edges in set order, diagnostics sorted
/// and deduped, so the same inputs always give byte-identical output.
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
