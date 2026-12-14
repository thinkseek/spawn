use std::collections::{BTreeMap, BTreeSet};

use spawn_core::feature_deps::{
    CodeGraph, Diagnostic, DiagnosticCode, EdgeKind, FileEdge, Language, Precision, Unit, UnitKind,
};

use crate::manifest::{self, GoModManifest};

use super::graph::{
    UnitNaming, assign_unique_units, diagnostic, entry_file_set, file_infos,
    finish as finish_graph, manifest_unread,
};
use super::paths::{dir_of, is_relative_spec, join, nearest, normalize};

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

struct GoUnit {
    id: Option<String>,
    root: String,
    manifest: GoModManifest,
    local_replaces: Vec<(String, String)>,
}

enum GoImportTarget {
    InRepoDir(String),
    KnownUnresolved,
    External,
}

struct GoGraph<'a> {
    inventory: &'a BTreeSet<String>,
    units: BTreeMap<String, GoUnit>,
    by_module: BTreeMap<String, String>,
    modules_by_len: Vec<(String, String)>,
    pkg_prod_files: BTreeMap<String, Vec<String>>,
    facts: BTreeMap<String, crate::go::GoFileFacts>,
    edges: BTreeSet<FileEdge>,
    diagnostics: Vec<Diagnostic>,
    external_imports: usize,
}

fn match_module_prefix<'a>(import_path: &'a str, prefix: &str) -> Option<&'a str> {
    if import_path == prefix {
        Some("")
    } else {
        import_path
            .strip_prefix(prefix)
            .and_then(|rest| rest.strip_prefix('/'))
    }
}

fn sort_longest_first(entries: &mut [(String, String)]) {
    entries.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then(a.0.cmp(&b.0)));
}

impl GoGraph<'_> {
    fn read_manifests(&mut self, sources: &BTreeMap<String, String>) {
        let mut module_roots: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (path, text) in sources.iter().filter(|(p, _)| crate::is_go_mod(p)) {
            let root = dir_of(path).to_string();
            match manifest::read_go_mod(text) {
                Ok(parsed) => {
                    let mod_path = parsed.module_path.clone().unwrap_or_default();
                    let mut local_replaces: Vec<(String, String)> = parsed
                        .local_replaces
                        .iter()
                        .filter_map(|(old, new_local)| {
                            normalize(&join(&root, new_local)).map(|t| (old.clone(), t))
                        })
                        .collect();
                    sort_longest_first(&mut local_replaces);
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
        assign_unique_units(
            module_roots,
            UnitNaming {
                manifest: "go.mod",
                label: "module path",
                prefix: "go:",
            },
            &mut self.units,
            &mut self.by_module,
            &mut self.diagnostics,
            |u, id| u.id = Some(id),
        );
        self.modules_by_len = self
            .by_module
            .iter()
            .map(|(m, r)| (m.clone(), r.clone()))
            .collect();
        sort_longest_first(&mut self.modules_by_len);
    }

    fn index_packages(&mut self) {
        for path in self
            .inventory
            .iter()
            .filter(|p| crate::go::is_go_source(p) && !crate::go::is_test_path(p))
        {
            self.pkg_prod_files
                .entry(dir_of(path).to_string())
                .or_default()
                .push(path.clone());
        }
    }

    fn parse_sources(&mut self, sources: &BTreeMap<String, String>) {
        for (path, text) in sources.iter().filter(|(p, _)| crate::go::is_go_source(p)) {
            let facts = crate::go::parse(text);
            if let Some(reason) = facts.unparsed {
                self.diagnostics
                    .push(diagnostic(DiagnosticCode::Unparsed, path, None, reason));
            } else {
                self.facts.insert(path.clone(), facts);
            }
        }
    }

    fn match_prefix_list(
        &self,
        import_path: &str,
        entries: &[(String, String)],
    ) -> Option<GoImportTarget> {
        entries.iter().find_map(|(prefix, target_root)| {
            let suffix = match_module_prefix(import_path, prefix)?;
            Some(
                normalize(&join(target_root, suffix))
                    .filter(|norm| self.pkg_prod_files.contains_key(norm))
                    .map_or(GoImportTarget::KnownUnresolved, GoImportTarget::InRepoDir),
            )
        })
    }

    fn resolve_target(&self, from: &str, import_path: &str) -> GoImportTarget {
        if is_relative_spec(import_path) {
            return normalize(&join(dir_of(from), import_path))
                .filter(|dir| self.pkg_prod_files.contains_key(dir))
                .map_or(GoImportTarget::KnownUnresolved, GoImportTarget::InRepoDir);
        }
        if let Some((_, unit)) = nearest(&self.units, dir_of(from))
            && let Some(hit) = self.match_prefix_list(import_path, &unit.local_replaces)
        {
            return hit;
        }
        self.match_prefix_list(import_path, &self.modules_by_len)
            .unwrap_or(GoImportTarget::External)
    }

    fn resolve_all(&mut self) {
        let sources: Vec<(String, Vec<crate::go::GoImport>)> = self
            .facts
            .iter()
            .map(|(p, f)| (p.clone(), f.imports.clone()))
            .collect();
        for (from, imports) in sources {
            let (scope, mut emitted) = (crate::go::scope_of(&from), BTreeSet::new());
            for imp in imports {
                match self.resolve_target(&from, &imp.path) {
                    GoImportTarget::InRepoDir(dir) => {
                        for to in self.pkg_prod_files.get(&dir).into_iter().flatten() {
                            if to != &from && emitted.insert(to.clone()) {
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
                    }
                    GoImportTarget::KnownUnresolved => self.diagnostics.push(diagnostic(
                        DiagnosticCode::Unresolved,
                        &from,
                        Some(imp.line),
                        format!("{} names no in-scope Go package", imp.path),
                    )),
                    GoImportTarget::External => self.external_imports += 1,
                }
            }
        }
    }

    fn collect_unit_entries(&self, unit_root: &str) -> Vec<String> {
        let mut by_dir: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (path, facts) in &self.facts {
            if !crate::go::is_test_path(path)
                && facts.package_name.as_deref() == Some("main")
                && nearest(&self.units, dir_of(path))
                    .is_some_and(|(_, owner)| owner.root == unit_root && owner.id.is_some())
            {
                by_dir
                    .entry(dir_of(path).to_string())
                    .or_default()
                    .push(path.clone());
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

    fn collect_declared_units(&self, go_unit: &GoUnit) -> Vec<String> {
        let mut declared = BTreeSet::new();
        for req in &go_unit.manifest.requires {
            if self.by_module.get(req).is_some_and(|r| r != &go_unit.root) {
                declared.insert(format!("go:{req}"));
            }
        }
        for (_, target_root) in &go_unit.local_replaces {
            if let Some((_, target_unit)) = nearest(&self.units, target_root)
                && target_unit.root != go_unit.root
                && let Some(dep_id) = &target_unit.id
            {
                declared.insert(dep_id.clone());
            }
        }
        declared.into_iter().collect()
    }

    fn finish(self, sources: &BTreeMap<String, String>) -> CodeGraph {
        let units: Vec<Unit> = self
            .units
            .values()
            .filter_map(|u| {
                Some(Unit {
                    id: u.id.clone()?,
                    kind: UnitKind::GoModule,
                    root: u.root.clone(),
                    entry_files: self.collect_unit_entries(&u.root),
                    declared_units: self.collect_declared_units(u),
                })
            })
            .collect();
        let entries = entry_file_set(&units);
        let files = file_infos(
            sources,
            crate::go::is_go_source,
            crate::go::is_test_path,
            |_| Language::Go,
            |path| nearest(&self.units, dir_of(path)).and_then(|(_, u)| u.id.clone()),
            |path| entries.contains(path),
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
