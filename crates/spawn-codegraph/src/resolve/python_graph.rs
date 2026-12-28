use std::collections::{BTreeMap, BTreeSet};

use spawn_core::feature_deps::{
    CodeGraph, Diagnostic, DiagnosticCode, EdgeKind, FileEdge, Precision, Unit, UnitKind,
};

use crate::manifest;
use crate::python::{PyFacts, PyImport, PyImported};
use crate::scaffold::push_unique;

use super::MAX_REEXPORT_DEPTH;
use super::graph::{
    Follow, UnitNaming, assign_unique_units, declared_prefixed_units, diagnostic,
    dynamic_unresolved, file_infos, finish as finish_graph, manifest_unread, parse_file,
    too_deep_reexport,
};
use super::paths::{dir_of, join, nearest, normalize};

struct PyUnit {
    id: Option<String>,
    root: String,
    manifest: manifest::PyProjectManifest,
    source_roots: Vec<String>,
    package_dirs: Vec<(String, String)>,
}

struct PythonGraph<'a> {
    inventory: &'a BTreeSet<String>,
    facts: BTreeMap<String, PyFacts>,
    units: BTreeMap<String, PyUnit>,
    by_name: BTreeMap<String, String>,
    pkg_dirs: BTreeSet<String>,
    known_top_modules: BTreeSet<String>,
    edges: BTreeSet<FileEdge>,
    diagnostics: Vec<Diagnostic>,
    external_imports: usize,
}

enum PyModuleTarget {
    File(String),
    OutOfRoot,
    Missing,
}

pub(crate) fn build_python(
    inventory: &BTreeSet<String>,
    sources: &BTreeMap<String, String>,
) -> CodeGraph {
    let pkg_dirs = inventory
        .iter()
        .filter(|p| crate::python::is_package_init(p))
        .map(|p| dir_of(p).to_string())
        .collect();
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
        .filter(|(p, _)| crate::python::is_python_source(p))
    {
        parse_file(&mut graph.facts, &mut graph.diagnostics, path, || {
            crate::python::parse(text)
        });
    }
    graph.resolve_all();
    graph.finish(sources)
}

fn named_edge_kind(
    from_init: bool,
    imp: &PyImport,
    caller_all: &BTreeSet<String>,
    orig: &str,
    alias: &str,
    explicit_alias: bool,
) -> EdgeKind {
    if from_init
        && imp.top_level
        && !imp.type_checking
        && ((explicit_alias && orig == alias) || caller_all.contains(alias))
    {
        EdgeKind::Reexport
    } else {
        imp.kind
    }
}

impl PythonGraph<'_> {
    fn find_init(&self, dir: &str) -> Option<String> {
        [join(dir, "__init__.py"), join(dir, "__init__.pyi")]
            .into_iter()
            .find(|c| self.inventory.contains(c))
    }

    fn read_manifests(&mut self, sources: &BTreeMap<String, String>) {
        let mut names: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (path, text) in sources.iter().filter(|(p, _)| crate::is_pyproject_toml(p)) {
            match manifest::read_pyproject(text) {
                Ok(manifest) => {
                    let root = dir_of(path).to_string();
                    if let Some(name) = &manifest.name {
                        names.entry(name.clone()).or_default().push(root.clone());
                    }
                    let mut source_roots = Vec::new();
                    for explicit in manifest
                        .source_roots
                        .iter()
                        .map(String::as_str)
                        .chain(["src"])
                    {
                        if let Some(norm) = normalize(&join(&root, explicit)) {
                            push_unique(&mut source_roots, norm);
                        }
                    }
                    push_unique(&mut source_roots, root.clone());
                    let package_dirs = manifest
                        .package_dirs
                        .iter()
                        .filter_map(|(pkg, rel)| {
                            normalize(&join(&root, rel)).map(|n| (pkg.clone(), n))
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
        assign_unique_units(
            names,
            UnitNaming {
                manifest: "pyproject.toml",
                label: "package name",
                prefix: "py:",
            },
            &mut self.units,
            &mut self.by_name,
            &mut self.diagnostics,
            |u, id| u.id = Some(id),
        );
    }

    fn collect_known_top_modules(&mut self) {
        let mut roots: BTreeSet<&str> = BTreeSet::from([""]);
        for unit in self.units.values() {
            roots.extend(unit.source_roots.iter().map(String::as_str));
            for (pkg, _) in &unit.package_dirs {
                if let Some(first) = pkg.split('.').next().filter(|s| !s.is_empty()) {
                    self.known_top_modules.insert(first.to_string());
                }
            }
        }
        for path in self
            .inventory
            .iter()
            .filter(|p| crate::python::is_python_source(p))
        {
            for root in &roots {
                let Some(rel) = (if root.is_empty() {
                    Some(path.as_str())
                } else {
                    path.strip_prefix(&format!("{root}/"))
                }) else {
                    continue;
                };
                if let Some((first, _)) = rel.split_once('/') {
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

    fn lookup_in_dir(&self, base: &str, segments: &[&str]) -> Option<String> {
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
        .find(|c| self.inventory.contains(c))
    }

    fn lookup_in_unit(&self, unit: &PyUnit, segments: &[&str]) -> Option<String> {
        for (pkg_name, dir_path) in &unit.package_dirs {
            let pkg_parts: Vec<&str> = pkg_name.split('.').collect();
            if let Some(rem) = segments.strip_prefix(pkg_parts.as_slice()) {
                let hit = if rem.is_empty() {
                    self.find_init(dir_path).or_else(|| {
                        [format!("{dir_path}.py"), format!("{dir_path}.pyi")]
                            .into_iter()
                            .find(|c| self.inventory.contains(c))
                    })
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

    fn lookup_absolute(&self, from: &str, segments: &[&str]) -> Option<String> {
        let from_dir = dir_of(from);
        let owner = nearest(&self.units, from_dir);
        if let Some((_, unit)) = owner
            && let Some(hit) = self.lookup_in_unit(unit, segments)
        {
            return Some(hit);
        }
        if !self.pkg_dirs.contains(from_dir)
            && let Some(hit) = self.lookup_in_dir(from_dir, segments)
        {
            return Some(hit);
        }
        self.units
            .iter()
            .filter(|(root, _)| owner.is_none_or(|(o, _)| o != root.as_str()))
            .find_map(|(_, unit)| self.lookup_in_unit(unit, segments))
            .or_else(|| self.lookup_in_dir("", segments))
    }

    fn top_level_package(&self, dir: &str) -> String {
        let mut boundary = dir.to_string();
        let mut found = self.find_init(dir).is_some();
        let mut at = dir;
        while let Some((parent, _)) = at.rsplit_once('/') {
            at = parent;
            if self.find_init(at).is_some() {
                boundary = at.to_string();
                found = true;
            }
        }
        if self.find_init("").is_some() {
            boundary.clear();
            found = true;
        }
        if found { boundary } else { dir.to_string() }
    }

    fn resolve_relative_base(&self, from: &str, imp: &PyImport) -> Option<String> {
        let from_dir = dir_of(from);
        let mut dir = if let Some(pkg) = &imp.package_arg {
            let segs: Vec<&str> = pkg.split('.').collect();
            let resolved = self.lookup_absolute(from, &segs)?;
            crate::python::is_package_init(&resolved).then(|| dir_of(&resolved).to_string())?
        } else {
            from_dir.to_string()
        };
        let unit_root = nearest(&self.units, from_dir).map_or("", |(r, _)| r);
        let package_root = self.top_level_package(&dir);
        for _ in 1..imp.level {
            if dir.is_empty() || dir == unit_root || dir == package_root {
                return None;
            }
            dir = dir_of(&dir).to_string();
        }
        Some(dir)
    }

    fn resolve_module(&self, from: &str, imp: &PyImport) -> PyModuleTarget {
        let segs: Vec<&str> = imp.module.split('.').collect();
        if imp.level == 0 {
            return self
                .lookup_absolute(from, &segs)
                .map_or(PyModuleTarget::Missing, PyModuleTarget::File);
        }
        let Some(base) = self.resolve_relative_base(from, imp) else {
            return PyModuleTarget::OutOfRoot;
        };
        if imp.module.is_empty() {
            self.find_init(&base)
        } else {
            self.lookup_in_dir(&base, &segs)
        }
        .map_or(PyModuleTarget::Missing, PyModuleTarget::File)
    }

    fn follow_named(
        &self,
        file: &str,
        imp: &PyImport,
        explicit_all: &BTreeSet<String>,
        item: &PyImported,
        depth: u8,
        seen: &mut BTreeSet<(String, String)>,
    ) -> Option<Follow> {
        let PyImported::Named {
            orig,
            alias,
            explicit_alias,
        } = item
        else {
            return None;
        };
        if !((*explicit_alias && orig == alias)
            || explicit_all.contains(alias)
            || (crate::python::is_package_init(file) && explicit_all.is_empty()))
        {
            return None;
        }
        if depth >= MAX_REEXPORT_DEPTH {
            return Some(Follow::TooDeep);
        }
        if imp.level > 0
            && imp.module.is_empty()
            && let Some(base) = self.resolve_relative_base(file, imp)
        {
            let pkg_init = self.find_init(&base).filter(|p| p != file);
            if let Some(ref init_file) = pkg_init {
                match self.follow_py(init_file, orig, depth + 1, seen) {
                    Follow::NotFound => {}
                    other => return Some(other),
                }
            }
            return self
                .lookup_in_dir(&base, &[orig])
                .map(|sub| Follow::Found(sub, true))
                .or_else(|| pkg_init.map(|init| Follow::Found(init, false)));
        }
        let PyModuleTarget::File(next_file) = self.resolve_module(file, imp) else {
            return Some(Follow::NotFound);
        };
        match self.follow_py(&next_file, orig, depth + 1, seen) {
            found @ (Follow::Found(_, true) | Follow::TooDeep) => Some(found),
            Follow::NotFound | Follow::Found(_, false) => {
                if crate::python::is_package_init(&next_file)
                    && let Some(sub) = self.lookup_in_dir(dir_of(&next_file), &[orig])
                {
                    return Some(Follow::Found(sub, true));
                }
                Some(Follow::Found(next_file, false))
            }
        }
    }

    fn follow_py(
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
        for imp in facts
            .imports
            .iter()
            .filter(|i| i.top_level && !i.type_checking)
        {
            for item in &imp.names {
                match item {
                    PyImported::Named { alias, .. } if alias == name => {
                        if let Some(res) =
                            self.follow_named(file, imp, &facts.explicit_all, item, depth, seen)
                        {
                            return res;
                        }
                    }
                    PyImported::Star
                        if facts.explicit_all.contains(name)
                            || (is_init && facts.explicit_all.is_empty()) =>
                    {
                        if depth >= MAX_REEXPORT_DEPTH {
                            too_deep = true;
                        } else if let PyModuleTarget::File(next_file) =
                            self.resolve_module(file, imp)
                        {
                            match self.follow_py(&next_file, name, depth + 1, seen) {
                                found @ Follow::Found(_, true) => return found,
                                Follow::TooDeep => too_deep = true,
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        if facts.exports.contains(name) {
            Follow::Found(file.to_string(), true)
        } else if too_deep {
            Follow::TooDeep
        } else {
            Follow::NotFound
        }
    }

    fn edge(
        &mut self,
        from: &str,
        to: String,
        kind: EdgeKind,
        line: u32,
        via: Option<String>,
        precision: Precision,
    ) {
        if to != from {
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
    }

    fn resolve_missing(&mut self, from: &str, caller_all: &BTreeSet<String>, imp: &PyImport) {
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
        } else if let Some(first) = imp
            .module
            .split('.')
            .next()
            .filter(|s| !s.is_empty() && self.known_top_modules.contains(*s))
        {
            let _ = first;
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

    fn resolve_from_names(
        &mut self,
        from: &str,
        caller_all: &BTreeSet<String>,
        target: &str,
        imp: &PyImport,
    ) {
        let from_init = crate::python::is_package_init(from);
        for item in &imp.names {
            match item {
                PyImported::Star => {
                    let kind = if from_init && imp.top_level && !imp.type_checking {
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
                PyImported::Named {
                    orig,
                    alias,
                    explicit_alias,
                } => {
                    let kind =
                        named_edge_kind(from_init, imp, caller_all, orig, alias, *explicit_alias);
                    match self.follow_py(target, orig, 0, &mut BTreeSet::new()) {
                        Follow::Found(file, is_item) => {
                            let via = (file != target).then(|| target.to_string());
                            let prec = if is_item {
                                Precision::Item
                            } else {
                                Precision::Module
                            };
                            self.edge(from, file, kind, imp.line, via, prec);
                        }
                        Follow::TooDeep => self.diagnostics.push(too_deep_reexport(
                            from,
                            imp.line,
                            orig,
                            &imp.module,
                        )),
                        Follow::NotFound => {
                            let dest = crate::python::is_package_init(target)
                                .then(|| self.lookup_in_dir(dir_of(target), &[orig]))
                                .flatten()
                                .unwrap_or_else(|| target.to_string());
                            self.edge(from, dest, kind, imp.line, None, Precision::Module);
                        }
                    }
                }
            }
        }
    }

    fn resolve_all(&mut self) {
        let mut pending = Vec::new();
        for (from, facts) in &self.facts {
            dynamic_unresolved(
                &mut self.diagnostics,
                from,
                &facts.dynamic_unresolved,
                "importlib.import_module of a non-literal or unanchored relative name: \
                 counted, not guessed",
            );
            for imp in &facts.imports {
                pending.push((from.clone(), facts.explicit_all.clone(), imp.clone()));
            }
        }
        for (from, caller_all, imp) in pending {
            match self.resolve_module(&from, &imp) {
                PyModuleTarget::File(target) => {
                    if imp.names.is_empty() {
                        self.edge(&from, target, imp.kind, imp.line, None, Precision::Module);
                    } else {
                        self.resolve_from_names(&from, &caller_all, &target, &imp);
                    }
                }
                PyModuleTarget::OutOfRoot => self.diagnostics.push(diagnostic(
                    DiagnosticCode::Unresolved,
                    &from,
                    Some(imp.line),
                    format!(
                        "relative import (level {}) climbs past package root",
                        imp.level
                    ),
                )),
                PyModuleTarget::Missing => self.resolve_missing(&from, &caller_all, &imp),
            }
        }
    }

    fn try_resolve_namespace_from(
        &mut self,
        from: &str,
        caller_all: &BTreeSet<String>,
        imp: &PyImport,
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
        let (mut any_resolved, mut unresolved_any) = (false, false);
        for item in &imp.names {
            let PyImported::Named {
                orig,
                alias,
                explicit_alias,
            } = item
            else {
                unresolved_any = true;
                continue;
            };
            let mut full = mod_segs.clone();
            full.push(orig.as_str());
            let hit = match &base_dir {
                Some(base) => self.lookup_in_dir(base, &full),
                None => self.lookup_absolute(from, &full),
            };
            if let Some(file) = hit {
                any_resolved = true;
                let kind =
                    named_edge_kind(from_init, imp, caller_all, orig, alias, *explicit_alias);
                self.edge(from, file, kind, imp.line, None, Precision::Module);
            } else {
                unresolved_any = true;
            }
        }
        if any_resolved && unresolved_any {
            self.diagnostics.push(diagnostic(
                DiagnosticCode::Unresolved,
                from,
                Some(imp.line),
                format!("{} names missing in-scope submodules", imp.module),
            ));
        }
        Some(any_resolved)
    }

    fn finish(self, sources: &BTreeMap<String, String>) -> CodeGraph {
        let names: BTreeSet<&str> = self.by_name.keys().map(String::as_str).collect();
        let units: Vec<Unit> = self
            .units
            .values()
            .filter_map(|py_unit| {
                let id = py_unit.id.as_ref()?;
                let mut entries: BTreeSet<String> = py_unit
                    .manifest
                    .script_modules
                    .iter()
                    .filter_map(|m| self.lookup_in_unit(py_unit, &m.split('.').collect::<Vec<_>>()))
                    .collect();
                entries.extend(
                    self.inventory
                        .iter()
                        .filter(|p| {
                            crate::python::is_python_source(p)
                                && crate::file_name(p) == "__main__.py"
                                && nearest(&self.units, dir_of(p))
                                    .is_some_and(|(o, _)| o == py_unit.root)
                        })
                        .cloned(),
                );
                Some(Unit {
                    id: id.clone(),
                    kind: UnitKind::PythonPackage,
                    root: py_unit.root.clone(),
                    entry_files: entries.into_iter().collect(),
                    declared_units: declared_prefixed_units(
                        &py_unit.manifest.prod_dependencies,
                        &names,
                        "py:",
                        py_unit.id.as_deref(),
                    ),
                })
            })
            .collect();
        let files = file_infos(
            sources,
            crate::python::is_python_source,
            crate::python::is_test_path,
            |_| crate::python::language(),
            |path| nearest(&self.units, dir_of(path)).and_then(|(_, u)| u.id.clone()),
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
