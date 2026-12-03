use std::collections::{BTreeMap, BTreeSet};

use spawn_core::feature_deps::{
    CodeGraph, Diagnostic, DiagnosticCode, EdgeKind, FileEdge, Language, Precision, Unit, UnitKind,
};

use crate::manifest::{self, GoModManifest};

use super::graph::{diagnostic, file_infos, finish as finish_graph, manifest_unread};
use super::paths::{dir_of, join, normalize};

/// Build the code graph of the Go sources and `go.mod` manifests in
/// `sources`.
pub(crate) fn build_go(
    inventory: &BTreeSet<String>,
    sources: &BTreeMap<String, String>,
) -> CodeGraph {
    let mut graph = GoGraph {
        inventory,
        units: BTreeMap::new(),
        by_module: BTreeMap::new(),
        modules_by_len: Vec::new(),
        pkg_prod_files: BTreeMap::new(),
        facts: BTreeMap::new(),
        edges: BTreeSet::new(),
        diagnostics: Vec::new(),
        external_imports: 0,
    };
    graph.read_manifests(sources);
    graph.index_packages();
    graph.parse_sources(sources);
    graph.resolve_all();
    graph.finish(sources)
}

#[derive(Debug, Clone)]
pub(super) struct GoUnit {
    pub(super) id: Option<String>,
    pub(super) root: String,
    pub(super) manifest: GoModManifest,
    /// `(old_module_prefix, resolved_repo_dir)` sorted longest prefix first.
    pub(super) local_replaces: Vec<(String, String)>,
}

pub(super) enum GoImportTarget {
    InRepoDir(String),
    KnownUnresolved,
    External,
}

pub(super) struct GoGraph<'a> {
    pub(super) inventory: &'a BTreeSet<String>,
    pub(super) units: BTreeMap<String, GoUnit>,
    pub(super) by_module: BTreeMap<String, String>,
    pub(super) modules_by_len: Vec<(String, String)>,
    pub(super) pkg_prod_files: BTreeMap<String, Vec<String>>,
    pub(super) facts: BTreeMap<String, crate::go::GoFileFacts>,
    pub(super) edges: BTreeSet<FileEdge>,
    pub(super) diagnostics: Vec<Diagnostic>,
    pub(super) external_imports: usize,
}

pub(super) fn match_go_module_prefix<'a>(import_path: &'a str, prefix: &str) -> Option<&'a str> {
    if import_path == prefix {
        return Some("");
    }
    import_path
        .strip_prefix(prefix)
        .and_then(|rest| rest.strip_prefix('/'))
}

pub(super) fn is_relative_go_import(spec: &str) -> bool {
    spec == "." || spec == ".." || spec.starts_with("./") || spec.starts_with("../")
}

impl GoGraph<'_> {
    pub(super) fn read_manifests(&mut self, sources: &BTreeMap<String, String>) {
        let mut module_roots: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (path, text) in sources {
            if !crate::is_go_mod(path) {
                continue;
            }
            let root = dir_of(path).to_string();
            match manifest::read_go_mod(text) {
                Ok(parsed) => {
                    let mod_path = parsed.module_path.clone().unwrap_or_default();
                    let mut local_replaces: Vec<(String, String)> = parsed
                        .local_replaces
                        .iter()
                        .filter_map(|rep| {
                            normalize(&join(&root, &rep.new_local_path))
                                .map(|target| (rep.old_path.clone(), target))
                        })
                        .collect();
                    local_replaces.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then(a.0.cmp(&b.0)));
                    module_roots.entry(mod_path).or_default().push(root.clone());
                    self.units.insert(
                        root.clone(),
                        GoUnit {
                            id: None,
                            root,
                            manifest: parsed,
                            local_replaces,
                        },
                    );
                }
                Err(error) => self.diagnostics.push(manifest_unread(path, &error)),
            }
        }

        for (mod_path, roots) in module_roots {
            if let [root] = roots.as_slice() {
                if let Some(unit) = self.units.get_mut(root) {
                    unit.id = Some(format!("go:{mod_path}"));
                }
                self.by_module.insert(mod_path, root.clone());
            } else {
                for root in roots {
                    self.diagnostics.push(diagnostic(
                        DiagnosticCode::ManifestUnsupported,
                        &join(&root, "go.mod"),
                        None,
                        format!(
                            "module path {mod_path} is not unique in the repository: no unit made"
                        ),
                    ));
                }
            }
        }
        self.modules_by_len = self
            .by_module
            .iter()
            .map(|(mod_path, root)| (mod_path.clone(), root.clone()))
            .collect();
        self.modules_by_len
            .sort_by(|a, b| b.0.len().cmp(&a.0.len()).then(a.0.cmp(&b.0)));
    }

    pub(super) fn index_packages(&mut self) {
        for path in self.inventory {
            if crate::go::is_go_source(path) && !crate::go::is_test_path(path) {
                self.pkg_prod_files
                    .entry(dir_of(path).to_string())
                    .or_default()
                    .push(path.clone());
            }
        }
    }

    pub(super) fn parse_sources(&mut self, sources: &BTreeMap<String, String>) {
        for (path, text) in sources {
            if !crate::go::is_go_source(path) {
                continue;
            }
            let facts = crate::go::parse(text);
            if let Some(reason) = facts.unparsed {
                self.diagnostics
                    .push(diagnostic(DiagnosticCode::Unparsed, path, None, reason));
            } else {
                self.facts.insert(path.clone(), facts);
            }
        }
    }

    pub(super) fn nearest_unit(&self, dir: &str) -> Option<&GoUnit> {
        let mut cur = dir;
        loop {
            if let Some(unit) = self.units.get(cur) {
                return Some(unit);
            }
            if cur.is_empty() {
                return None;
            }
            cur = dir_of(cur);
        }
    }

    pub(super) fn resolve_target(&self, from: &str, import_path: &str) -> GoImportTarget {
        if is_relative_go_import(import_path) {
            return match normalize(&join(dir_of(from), import_path)) {
                Some(dir) if self.pkg_prod_files.contains_key(&dir) => {
                    GoImportTarget::InRepoDir(dir)
                }
                _ => GoImportTarget::KnownUnresolved,
            };
        }

        if let Some(unit) = self.nearest_unit(dir_of(from)) {
            for (old_prefix, target_root) in &unit.local_replaces {
                if let Some(suffix) = match_go_module_prefix(import_path, old_prefix) {
                    let candidate = join(target_root, suffix);
                    if let Some(norm) = normalize(&candidate)
                        && self.pkg_prod_files.contains_key(&norm)
                    {
                        return GoImportTarget::InRepoDir(norm);
                    }
                    return GoImportTarget::KnownUnresolved;
                }
            }
        }

        for (mod_path, unit_root) in &self.modules_by_len {
            if let Some(suffix) = match_go_module_prefix(import_path, mod_path) {
                let candidate = join(unit_root, suffix);
                if let Some(norm) = normalize(&candidate)
                    && self.pkg_prod_files.contains_key(&norm)
                {
                    return GoImportTarget::InRepoDir(norm);
                }
                return GoImportTarget::KnownUnresolved;
            }
        }

        GoImportTarget::External
    }

    pub(super) fn resolve_all(&mut self) {
        let sources: Vec<(String, Vec<crate::go::GoImport>)> = self
            .facts
            .iter()
            .map(|(path, facts)| (path.clone(), facts.imports.clone()))
            .collect();

        for (from, imports) in sources {
            let scope = crate::go::scope_of(&from);
            let mut emitted_targets = BTreeSet::new();
            for imp in imports {
                match self.resolve_target(&from, &imp.path) {
                    GoImportTarget::InRepoDir(dir) => {
                        let Some(targets) = self.pkg_prod_files.get(&dir) else {
                            continue;
                        };
                        for to in targets {
                            if to == &from || !emitted_targets.insert(to.clone()) {
                                continue;
                            }
                            self.edges.insert(FileEdge {
                                from: from.clone(),
                                to: to.clone(),
                                kind: EdgeKind::GoImport,
                                scope,
                                line: imp.line,
                                via: None,
                                precision: Precision::Package,
                            });
                        }
                    }
                    GoImportTarget::KnownUnresolved => {
                        self.diagnostics.push(diagnostic(
                            DiagnosticCode::Unresolved,
                            &from,
                            Some(imp.line),
                            format!("{} names no in-scope Go package", imp.path),
                        ));
                    }
                    GoImportTarget::External => {
                        self.external_imports += 1;
                    }
                }
            }
        }
    }

    pub(super) fn collect_unit_entries(&self, unit_root: &str) -> Vec<String> {
        let mut by_dir: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (path, facts) in &self.facts {
            if crate::go::is_test_path(path) || facts.package_name.as_deref() != Some("main") {
                continue;
            }
            let dir = dir_of(path).to_string();
            let owned = self
                .nearest_unit(&dir)
                .is_some_and(|owner| owner.root == unit_root && owner.id.is_some());
            if owned {
                by_dir.entry(dir).or_default().push(path.clone());
            }
        }
        let mut entries = Vec::new();
        for (dir, mut files) in by_dir {
            files.sort();
            let main_go = join(&dir, "main.go");
            if files.contains(&main_go) {
                entries.push(main_go);
            } else {
                entries.extend(files);
            }
        }
        entries.sort();
        entries.dedup();
        entries
    }

    pub(super) fn collect_declared_units(&self, go_unit: &GoUnit) -> Vec<String> {
        let mut declared = BTreeSet::new();
        for req in &go_unit.manifest.requires {
            if let Some(target_root) = self.by_module.get(req)
                && target_root != &go_unit.root
            {
                declared.insert(format!("go:{req}"));
            }
        }
        for (_, target_root) in &go_unit.local_replaces {
            if let Some(target_unit) = self.nearest_unit(target_root)
                && target_unit.root != go_unit.root
                && let Some(dep_id) = &target_unit.id
            {
                declared.insert(dep_id.clone());
            }
        }
        declared.into_iter().collect()
    }

    pub(super) fn finish(self, sources: &BTreeMap<String, String>) -> CodeGraph {
        let mut units = Vec::new();
        for go_unit in self.units.values() {
            let Some(id) = &go_unit.id else {
                continue;
            };
            units.push(Unit {
                id: id.clone(),
                kind: UnitKind::GoModule,
                root: go_unit.root.clone(),
                entry_files: self.collect_unit_entries(&go_unit.root),
                declared_units: self.collect_declared_units(go_unit),
            });
        }
        let entry_files: BTreeSet<&str> = units
            .iter()
            .flat_map(|u| u.entry_files.iter().map(String::as_str))
            .collect();
        let files = file_infos(
            sources,
            crate::go::is_go_source,
            crate::go::is_test_path,
            |_| Language::Go,
            |path| {
                self.nearest_unit(dir_of(path))
                    .and_then(|owner| owner.id.clone())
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
