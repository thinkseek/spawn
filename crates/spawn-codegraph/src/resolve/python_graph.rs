use std::collections::{BTreeMap, BTreeSet};

use spawn_core::feature_deps::{
    CodeGraph, Diagnostic, DiagnosticCode, EdgeKind, FileEdge, Precision, Unit, UnitKind,
};

use crate::manifest;

use super::MAX_REEXPORT_DEPTH;
use super::ecma_graph::Follow;
use super::graph::{
    diagnostic, dynamic_unresolved, file_infos, finish as finish_graph, manifest_unread, parse_file,
};
use super::paths::{dir_of, join, normalize};

// ---------------------------------------------------------------------
// Python resolution: `pyproject.toml` units (`src/` / setuptools /
// poetry / hatch source roots), relative and absolute imports, standalone
// sibling scripts without `__init__.py`, `__init__.py` barrel re-exports,
// `TYPE_CHECKING`, and constant `importlib.import_module(...)`.

pub(super) struct PyUnit {
    pub(super) id: Option<String>,
    pub(super) root: String,
    pub(super) manifest: manifest::PyProjectManifest,
    pub(super) source_roots: Vec<String>,
    pub(super) package_dirs: Vec<(String, String)>,
}

pub(super) struct PythonGraph<'a> {
    pub(super) inventory: &'a BTreeSet<String>,
    pub(super) facts: BTreeMap<String, crate::python::PyFacts>,
    pub(super) units: BTreeMap<String, PyUnit>,
    pub(super) by_name: BTreeMap<String, String>,
    pub(super) pkg_dirs: BTreeSet<String>,
    pub(super) known_top_modules: BTreeSet<String>,
    pub(super) edges: BTreeSet<FileEdge>,
    pub(super) diagnostics: Vec<Diagnostic>,
    pub(super) external_imports: usize,
}

pub(super) enum PyModuleTarget {
    File(String),
    OutOfRoot,
    Missing,
}

/// Build the code graph of the Python sources (`.py` / `.pyi`) and
/// `pyproject.toml` manifests in `sources`.
pub(crate) fn build_python(
    inventory: &BTreeSet<String>,
    sources: &BTreeMap<String, String>,
) -> CodeGraph {
    let mut pkg_dirs = BTreeSet::new();
    for path in inventory {
        if crate::python::is_package_init(path) {
            pkg_dirs.insert(dir_of(path).to_string());
        }
    }

    let mut graph = PythonGraph {
        inventory,
        facts: BTreeMap::new(),
        units: BTreeMap::new(),
        by_name: BTreeMap::new(),
        pkg_dirs,
        known_top_modules: BTreeSet::new(),
        edges: BTreeSet::new(),
        diagnostics: Vec::new(),
        external_imports: 0,
    };

    graph.read_manifests(sources);
    graph.collect_known_top_modules();

    for (path, text) in sources
        .iter()
        .filter(|(path, _)| crate::python::is_python_source(path))
    {
        parse_file(&mut graph.facts, &mut graph.diagnostics, path, || {
            crate::python::parse(text)
        });
    }

    graph.resolve_all();
    graph.finish(sources)
}

impl PythonGraph<'_> {
    pub(super) fn read_manifests(&mut self, sources: &BTreeMap<String, String>) {
        let mut names: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (path, text) in sources
            .iter()
            .filter(|(path, _)| crate::is_pyproject_toml(path))
        {
            match manifest::read_pyproject(text) {
                Ok(manifest) => {
                    let root = dir_of(path).to_string();
                    if let Some(name) = &manifest.name {
                        names.entry(name.clone()).or_default().push(root.clone());
                    }
                    let mut source_roots = Vec::new();
                    let push_root = |roots: &mut Vec<String>, rel: String| {
                        if !roots.contains(&rel) {
                            roots.push(rel);
                        }
                    };
                    for explicit_root in &manifest.source_roots {
                        if let Some(norm) = normalize(&join(&root, explicit_root)) {
                            push_root(&mut source_roots, norm);
                        }
                    }
                    if let Some(src_root) = normalize(&join(&root, "src")) {
                        push_root(&mut source_roots, src_root);
                    }
                    push_root(&mut source_roots, root.clone());

                    let package_dirs = manifest
                        .package_dirs
                        .iter()
                        .filter_map(|(pkg, rel_dir)| {
                            normalize(&join(&root, rel_dir)).map(|norm| (pkg.clone(), norm))
                        })
                        .collect();

                    self.units.insert(
                        root.clone(),
                        PyUnit {
                            id: None,
                            root,
                            manifest,
                            source_roots,
                            package_dirs,
                        },
                    );
                }
                Err(error) => self.diagnostics.push(manifest_unread(path, &error)),
            }
        }

        for (name, roots) in names {
            if let [root] = roots.as_slice() {
                if let Some(unit) = self.units.get_mut(root) {
                    unit.id = Some(format!("py:{name}"));
                }
                self.by_name.insert(name, root.clone());
            } else {
                for root in roots {
                    self.diagnostics.push(diagnostic(
                        DiagnosticCode::ManifestUnsupported,
                        &join(&root, "pyproject.toml"),
                        None,
                        format!(
                            "package name {name} is not unique in the repository: no unit made"
                        ),
                    ));
                }
            }
        }
    }

    pub(super) fn collect_known_top_modules(&mut self) {
        let mut roots: BTreeSet<&str> = BTreeSet::from([""]);
        for unit in self.units.values() {
            for root in &unit.source_roots {
                roots.insert(root.as_str());
            }
            for (pkg, _) in &unit.package_dirs {
                if let Some(first) = pkg.split('.').next()
                    && !first.is_empty()
                {
                    self.known_top_modules.insert(first.to_string());
                }
            }
        }

        for path in self.inventory {
            if !crate::python::is_python_source(path) {
                continue;
            }
            for root in &roots {
                let rel = if root.is_empty() {
                    Some(path.as_str())
                } else {
                    path.strip_prefix(&format!("{root}/"))
                };
                let Some(rel) = rel else {
                    continue;
                };
                if let Some((first, _)) = rel.split_once('/') {
                    // Only count repo-root subdirs if they are packages (`__init__`) or belong
                    // to a non-empty `pyproject` source root (avoiding false positives on arbitrary dirs).
                    if !root.is_empty() || self.pkg_dirs.contains(first) {
                        self.known_top_modules.insert(first.to_string());
                    }
                } else if !root.is_empty() || crate::python::is_package_init(rel) {
                    let stem = rel
                        .strip_suffix(".py")
                        .or_else(|| rel.strip_suffix(".pyi"))
                        .unwrap_or(rel);
                    if !stem.is_empty() && stem != "__init__" {
                        self.known_top_modules.insert(stem.to_string());
                    }
                }
            }
        }
    }

    pub(super) fn nearest_unit(&self, dir: &str) -> Option<(&str, &PyUnit)> {
        let mut dir = dir;
        loop {
            if let Some((key, value)) = self.units.get_key_value(dir) {
                return Some((key.as_str(), value));
            }
            if dir.is_empty() {
                return None;
            }
            dir = dir_of(dir);
        }
    }

    pub(super) fn lookup_in_dir(&self, base: &str, segments: &[&str]) -> Option<String> {
        if segments.is_empty() || segments.iter().any(|s| s.is_empty()) {
            return None;
        }
        let path_base = join(base, &segments.join("/"));
        [
            format!("{path_base}.py"),
            format!("{path_base}.pyi"),
            format!("{path_base}/__init__.py"),
            format!("{path_base}/__init__.pyi"),
        ]
        .into_iter()
        .find(|candidate| self.inventory.contains(candidate))
    }

    pub(super) fn lookup_in_unit(&self, unit: &PyUnit, segments: &[&str]) -> Option<String> {
        for (pkg_name, dir_path) in &unit.package_dirs {
            let pkg_parts: Vec<&str> = pkg_name.split('.').collect();
            if segments.starts_with(&pkg_parts) {
                let rem = &segments[pkg_parts.len()..];
                let hit = if rem.is_empty() {
                    [
                        format!("{dir_path}/__init__.py"),
                        format!("{dir_path}/__init__.pyi"),
                        format!("{dir_path}.py"),
                        format!("{dir_path}.pyi"),
                    ]
                    .into_iter()
                    .find(|candidate| self.inventory.contains(candidate))
                } else {
                    self.lookup_in_dir(dir_path, rem)
                };
                if hit.is_some() {
                    return hit;
                }
            }
        }
        unit.source_roots
            .iter()
            .find_map(|root| self.lookup_in_dir(root, segments))
    }

    pub(super) fn lookup_absolute(&self, from: &str, segments: &[&str]) -> Option<String> {
        let from_dir = dir_of(from);
        let owner = self.nearest_unit(from_dir);
        if let Some((_, unit)) = owner
            && let Some(hit) = self.lookup_in_unit(unit, segments)
        {
            return Some(hit);
        }
        // Standalone scripts (directory without `__init__.py` / `__init__.pyi`)
        // commonly import sibling scripts on `sys.path[0]`.
        if !self.pkg_dirs.contains(from_dir)
            && let Some(hit) = self.lookup_in_dir(from_dir, segments)
        {
            return Some(hit);
        }
        for (root, unit) in &self.units {
            if owner.is_some_and(|(owner_root, _)| owner_root == root) {
                continue;
            }
            if let Some(hit) = self.lookup_in_unit(unit, segments) {
                return Some(hit);
            }
        }
        self.lookup_in_dir("", segments)
    }

    pub(super) fn resolve_relative_base(
        &self,
        from: &str,
        imp: &crate::python::PyImport,
    ) -> Option<String> {
        let from_dir = dir_of(from);
        let start_dir = if let Some(pkg) = &imp.package_arg {
            let segs: Vec<&str> = pkg.split('.').collect();
            let resolved = self.lookup_absolute(from, &segs)?;
            if crate::python::is_package_init(&resolved) {
                dir_of(&resolved).to_string()
            } else {
                // Non-__init__ file cannot act as a package for relative import.
                return None;
            }
        } else {
            from_dir.to_string()
        };

        let unit_root = self.nearest_unit(from_dir).map_or("", |(root, _)| root);
        let mut dir = start_dir;
        for _ in 1..imp.level {
            if dir.is_empty() || dir == unit_root {
                return None;
            }
            dir = dir_of(&dir).to_string();
        }
        Some(dir)
    }

    pub(super) fn resolve_module_for_import(
        &self,
        from: &str,
        imp: &crate::python::PyImport,
    ) -> PyModuleTarget {
        if imp.level == 0 {
            let segs: Vec<&str> = imp.module.split('.').collect();
            return match self.lookup_absolute(from, &segs) {
                Some(file) => PyModuleTarget::File(file),
                None => PyModuleTarget::Missing,
            };
        }
        let Some(base) = self.resolve_relative_base(from, imp) else {
            return PyModuleTarget::OutOfRoot;
        };
        if imp.module.is_empty() {
            return match [join(&base, "__init__.py"), join(&base, "__init__.pyi")]
                .into_iter()
                .find(|candidate| self.inventory.contains(candidate))
            {
                Some(init_file) => PyModuleTarget::File(init_file),
                None => PyModuleTarget::Missing,
            };
        }
        let segs: Vec<&str> = imp.module.split('.').collect();
        match self.lookup_in_dir(&base, &segs) {
            Some(file) => PyModuleTarget::File(file),
            None => PyModuleTarget::Missing,
        }
    }

    pub(super) fn follow_py_named(
        &self,
        file: &str,
        imp: &crate::python::PyImport,
        explicit_all: &BTreeSet<String>,
        item: &crate::python::PyImported,
        depth: u8,
        seen: &mut BTreeSet<(String, String)>,
    ) -> Option<Follow> {
        let crate::python::PyImported::Named {
            orig,
            alias,
            explicit_alias,
        } = item
        else {
            return None;
        };
        let is_init = crate::python::is_package_init(file);
        let allowed_reexport = (*explicit_alias && orig == alias)
            || explicit_all.contains(alias)
            || (is_init && (explicit_all.is_empty() || explicit_all.contains(alias)));
        if !allowed_reexport {
            return None;
        }
        if depth >= MAX_REEXPORT_DEPTH {
            return Some(Follow::TooDeep);
        }
        // Handle `from . import sub` when target directory has no `__init__.py`
        // or directly names a sibling submodule in the same package directory.
        if imp.level > 0
            && imp.module.is_empty()
            && let Some(base) = self.resolve_relative_base(file, imp)
        {
            let pkg_init = [join(&base, "__init__.py"), join(&base, "__init__.pyi")]
                .into_iter()
                .find(|c| self.inventory.contains(c));
            if let Some(ref init_file) = pkg_init
                && init_file != file
            {
                match self.follow_py(init_file, orig, depth + 1, seen) {
                    found @ Follow::Found(..) => return Some(found),
                    Follow::TooDeep => return Some(Follow::TooDeep),
                    Follow::NotFound => {}
                }
            }
            if let Some(sub_file) = self.lookup_in_dir(&base, &[orig]) {
                return Some(Follow::Found(sub_file, true));
            }
            if let Some(init_file) = pkg_init
                && init_file != file
            {
                return Some(Follow::Found(init_file, false));
            }
            return None;
        }
        let PyModuleTarget::File(next_file) = self.resolve_module_for_import(file, imp) else {
            return Some(Follow::NotFound);
        };
        match self.follow_py(&next_file, orig, depth + 1, seen) {
            found @ Follow::Found(_, true) => Some(found),
            Follow::TooDeep => Some(Follow::TooDeep),
            Follow::NotFound | Follow::Found(_, false) => {
                if crate::python::is_package_init(&next_file)
                    && let Some(sub_file) = self.lookup_in_dir(dir_of(&next_file), &[orig])
                {
                    return Some(Follow::Found(sub_file, true));
                }
                Some(Follow::Found(next_file, false))
            }
        }
    }

    pub(super) fn follow_py(
        &self,
        file: &str,
        name: &str,
        depth: u8,
        seen: &mut BTreeSet<(String, String)>,
    ) -> Follow {
        let Some(facts) = self.facts.get(file) else {
            return Follow::NotFound;
        };
        if !seen.insert((file.to_string(), name.to_string())) {
            return Follow::NotFound;
        }
        let is_init = crate::python::is_package_init(file);
        let mut too_deep = false;

        for imp in &facts.imports {
            if !imp.top_level || imp.type_checking {
                continue;
            }
            for item in &imp.names {
                match item {
                    crate::python::PyImported::Named { alias, .. } if alias == name => {
                        if let Some(res) =
                            self.follow_py_named(file, imp, &facts.explicit_all, item, depth, seen)
                        {
                            return res;
                        }
                    }
                    crate::python::PyImported::Star => {
                        let allowed_star = is_init
                            && (facts.explicit_all.is_empty() || facts.explicit_all.contains(name))
                            || facts.explicit_all.contains(name);
                        if !allowed_star {
                            continue;
                        }
                        if depth >= MAX_REEXPORT_DEPTH {
                            too_deep = true;
                            continue;
                        }
                        let PyModuleTarget::File(next_file) =
                            self.resolve_module_for_import(file, imp)
                        else {
                            continue;
                        };
                        match self.follow_py(&next_file, name, depth + 1, seen) {
                            found @ Follow::Found(_, true) => return found,
                            Follow::TooDeep => too_deep = true,
                            _ => {}
                        }
                    }
                    crate::python::PyImported::Named { .. } => {}
                }
            }
        }

        if facts.exports.contains(name) {
            return Follow::Found(file.to_string(), true);
        }
        if too_deep {
            Follow::TooDeep
        } else {
            Follow::NotFound
        }
    }

    pub(super) fn edge(
        &mut self,
        from: &str,
        to: String,
        kind: EdgeKind,
        line: u32,
        via: Option<String>,
        precision: Precision,
    ) {
        if to == from {
            return;
        }
        self.edges.insert(FileEdge {
            from: from.to_string(),
            to,
            kind,
            scope: crate::python::scope_of(from),
            line,
            via,
            precision,
        });
    }

    pub(super) fn resolve_missing_import(
        &mut self,
        from: &str,
        caller_all: &BTreeSet<String>,
        imp: &crate::python::PyImport,
    ) {
        // Relative `from . import a, b` in a directory without `__init__.py`,
        // or `from ns import sub` into a namespace package without `__init__.py`.
        if matches!(imp.kind, EdgeKind::PyFrom | EdgeKind::ImportType)
            && self.try_resolve_namespace_from(from, caller_all, imp) == Some(true)
        {
            return;
        }
        if imp.level > 0 {
            self.diagnostics.push(diagnostic(
                DiagnosticCode::Unresolved,
                from,
                Some(imp.line),
                format!(
                    "relative import '.{}' names no in-scope file",
                    ".".repeat(imp.level - 1) + &imp.module
                ),
            ));
        } else {
            let first_seg = imp.module.split('.').next().unwrap_or("");
            let first_in_repo = !first_seg.is_empty() && self.known_top_modules.contains(first_seg);
            if first_in_repo {
                self.diagnostics.push(diagnostic(
                    DiagnosticCode::Unresolved,
                    from,
                    Some(imp.line),
                    format!("{} names no in-scope file", imp.module),
                ));
            } else {
                self.external_imports += 1;
            }
        }
    }

    pub(super) fn resolve_from_names(
        &mut self,
        from: &str,
        caller_all: &BTreeSet<String>,
        target: &str,
        imp: &crate::python::PyImport,
    ) {
        let from_init = crate::python::is_package_init(from);
        let is_structural_star = from_init && imp.top_level && !imp.type_checking;
        for item in &imp.names {
            match item {
                crate::python::PyImported::Star => {
                    let kind = if is_structural_star {
                        EdgeKind::Reexport
                    } else {
                        imp.kind
                    };
                    self.edge(
                        from,
                        target.to_string(),
                        kind,
                        imp.line,
                        None,
                        Precision::Module,
                    );
                }
                crate::python::PyImported::Named {
                    orig,
                    alias,
                    explicit_alias,
                } => {
                    let kind = if from_init
                        && imp.top_level
                        && !imp.type_checking
                        && ((*explicit_alias && orig == alias) || caller_all.contains(alias))
                    {
                        EdgeKind::Reexport
                    } else {
                        imp.kind
                    };
                    match self.follow_py(target, orig, 0, &mut BTreeSet::new()) {
                        Follow::Found(file, is_item) => {
                            let via = (file != target).then(|| target.to_string());
                            let precision = if is_item {
                                Precision::Item
                            } else {
                                Precision::Module
                            };
                            self.edge(from, file, kind, imp.line, via, precision);
                        }
                        Follow::TooDeep => self.diagnostics.push(diagnostic(
                            DiagnosticCode::ReexportTooDeep,
                            from,
                            Some(imp.line),
                            format!(
                                "{orig} from {}: re-exports past {MAX_REEXPORT_DEPTH} hops, no edge claimed",
                                imp.module
                            ),
                        )),
                        Follow::NotFound => {
                            if crate::python::is_package_init(target)
                                && let Some(sub_file) = self.lookup_in_dir(dir_of(target), &[orig])
                            {
                                self.edge(from, sub_file, kind, imp.line, None, Precision::Module);
                            } else {
                                self.edge(
                                    from,
                                    target.to_string(),
                                    kind,
                                    imp.line,
                                    None,
                                    Precision::Module,
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    pub(super) fn resolve_all(&mut self) {
        let facts = std::mem::take(&mut self.facts);
        for (from, file_facts) in &facts {
            dynamic_unresolved(
                &mut self.diagnostics,
                from,
                &file_facts.dynamic_unresolved,
                "importlib.import_module of a non-literal or unanchored relative name: \
                 counted, not guessed",
            );
        }
        self.facts = facts;

        let pending: Vec<(String, BTreeSet<String>, crate::python::PyImport)> =
            self.facts
                .iter()
                .flat_map(|(from, file_facts)| {
                    file_facts.imports.iter().map(move |imp| {
                        (from.clone(), file_facts.explicit_all.clone(), imp.clone())
                    })
                })
                .collect();

        for (from, caller_all, imp) in pending {
            let target = match self.resolve_module_for_import(&from, &imp) {
                PyModuleTarget::File(to) => to,
                PyModuleTarget::OutOfRoot => {
                    self.diagnostics.push(diagnostic(
                        DiagnosticCode::Unresolved,
                        &from,
                        Some(imp.line),
                        format!(
                            "relative import (level {}) climbs past package root",
                            imp.level
                        ),
                    ));
                    continue;
                }
                PyModuleTarget::Missing => {
                    self.resolve_missing_import(&from, &caller_all, &imp);
                    continue;
                }
            };

            if imp.names.is_empty() {
                self.edge(&from, target, imp.kind, imp.line, None, Precision::Module);
            } else {
                self.resolve_from_names(&from, &caller_all, &target, &imp);
            }
        }
    }

    pub(super) fn try_resolve_namespace_from(
        &mut self,
        from: &str,
        caller_all: &BTreeSet<String>,
        imp: &crate::python::PyImport,
    ) -> Option<bool> {
        if imp.names.is_empty() {
            return None;
        }
        let from_init = crate::python::is_package_init(from);
        let base_dir = if imp.level > 0 {
            Some(self.resolve_relative_base(from, imp)?)
        } else {
            None
        };
        let mod_segs: Vec<&str> = if imp.module.is_empty() {
            Vec::new()
        } else {
            imp.module.split('.').collect()
        };

        let mut any_resolved = false;
        let mut unresolved_any = false;
        for item in &imp.names {
            let crate::python::PyImported::Named {
                orig,
                alias,
                explicit_alias,
            } = item
            else {
                unresolved_any = true;
                continue;
            };
            let mut full_segs = mod_segs.clone();
            full_segs.push(orig.as_str());
            let hit = if let Some(ref base) = base_dir {
                self.lookup_in_dir(base, &full_segs)
            } else {
                self.lookup_absolute(from, &full_segs)
            };
            if let Some(file) = hit {
                any_resolved = true;
                let kind = if from_init
                    && imp.top_level
                    && !imp.type_checking
                    && ((*explicit_alias && orig == alias) || caller_all.contains(alias))
                {
                    EdgeKind::Reexport
                } else {
                    imp.kind
                };
                self.edge(from, file, kind, imp.line, None, Precision::Module);
            } else {
                unresolved_any = true;
            }
        }
        if any_resolved {
            if unresolved_any {
                self.diagnostics.push(diagnostic(
                    DiagnosticCode::Unresolved,
                    from,
                    Some(imp.line),
                    format!("{} names missing in-scope submodules", imp.module),
                ));
            }
            Some(true)
        } else {
            Some(false)
        }
    }

    pub(super) fn finish(self, sources: &BTreeMap<String, String>) -> CodeGraph {
        let mut units = Vec::new();
        let names: BTreeSet<&str> = self.by_name.keys().map(String::as_str).collect();
        for py_unit in self.units.values() {
            let Some(id) = &py_unit.id else {
                continue;
            };
            let mut entries = BTreeSet::new();
            for script_mod in &py_unit.manifest.script_modules {
                let segs: Vec<&str> = script_mod.split('.').collect();
                if let Some(file) = self.lookup_in_unit(py_unit, &segs) {
                    entries.insert(file);
                }
            }
            for path in self.inventory {
                if !crate::python::is_python_source(path) {
                    continue;
                }
                if path.rsplit('/').next() == Some("__main__.py") {
                    let in_unit = self
                        .nearest_unit(dir_of(path))
                        .is_some_and(|(owner_root, _)| owner_root == py_unit.root);
                    if in_unit {
                        entries.insert(path.clone());
                    }
                }
            }
            let declared_units = py_unit
                .manifest
                .prod_dependencies
                .iter()
                .filter(|dep| {
                    names.contains(dep.as_str()) && Some(format!("py:{dep}")) != py_unit.id
                })
                .map(|dep| format!("py:{dep}"))
                .collect();
            units.push(Unit {
                id: id.clone(),
                kind: UnitKind::PythonPackage,
                root: py_unit.root.clone(),
                entry_files: entries.into_iter().collect(),
                declared_units,
            });
        }
        let entry_files: BTreeSet<&str> = units
            .iter()
            .flat_map(|u| u.entry_files.iter().map(String::as_str))
            .collect();
        let files = file_infos(
            sources,
            crate::python::is_python_source,
            crate::python::is_test_path,
            |_| crate::python::language(),
            |path| {
                self.nearest_unit(dir_of(path))
                    .and_then(|(_, py_unit)| py_unit.id.clone())
            },
            |path| entry_files.contains(path),
            |path| self.facts.contains_key(path),
        );
        finish_graph(
            units,
            self.edges,
            files,
            self.diagnostics,
            self.external_imports,
        )
    }
}
