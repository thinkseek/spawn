use std::cell::{OnceCell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::sync::Arc;

use spawn_core::feature_deps::{
    CodeGraph, Diagnostic, DiagnosticCode, EdgeKind, FileEdge, Precision, Unit, UnitKind,
};

use crate::manifest::{self, Json, pattern_match};

use super::MAX_REEXPORT_DEPTH;
use super::graph::{
    Follow, UnitNaming, assign_unique_units, declared_prefixed_units, diagnostic,
    dynamic_unresolved, entry_file_set, file_infos, finish as finish_graph, parse_file,
    too_deep_reexport,
};
use super::paths::{dir_of, is_relative_spec, join, nearest, normalize};

const ECMA_SUFFIXES: [&str; 10] = [
    ".ts", ".tsx", ".d.ts", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs", ".json",
];
const MAX_TSCONFIG_DEPTH: usize = 16;
const EXPORT_CONDITIONS: [&str; 4] = ["import", "default", "require", "types"];
const MAX_CONDITION_DEPTH: usize = 16;
const MAX_EXPORT_TARGETS: usize = 64;

fn ts_counterparts(path: &str) -> Vec<String> {
    [
        (".js", &[".ts", ".tsx", ".d.ts"][..]),
        (".jsx", &[".tsx"]),
        (".mjs", &[".mts", ".d.mts"]),
        (".cjs", &[".cts", ".d.cts"]),
    ]
    .into_iter()
    .find_map(|(ext, targets)| {
        path.strip_suffix(ext)
            .map(|stem| targets.iter().map(|t| format!("{stem}{t}")).collect())
    })
    .unwrap_or_default()
}

enum ExportIndex {
    RootOnly(Rc<[String]>),
    Subpaths {
        exact: BTreeMap<String, usize>,
        wildcards: Vec<(usize, usize, Rc<[String]>)>,
    },
}

impl ExportIndex {
    fn build(map: &Json) -> Self {
        let Json::Obj(entries) = map else {
            return Self::RootOnly(collect_conditions(map));
        };
        if !entries
            .iter()
            .any(|(k, _)| k.starts_with('.') || k.starts_with('#'))
        {
            return Self::RootOnly(collect_conditions(map));
        }
        let (mut exact, mut wildcards) = (BTreeMap::new(), Vec::new());
        for (idx, (pattern, value)) in entries.iter().enumerate() {
            exact.insert(pattern.clone(), idx);
            if let Some((prefix, suffix)) = pattern.split_once('*')
                && !suffix.contains('*')
            {
                wildcards.push((prefix.len(), idx, collect_conditions(value)));
            }
        }
        Self::Subpaths { exact, wildcards }
    }

    fn resolve(&self, map: &Json, key: &str) -> Rc<[String]> {
        match self {
            Self::RootOnly(targets) if key == "." => Rc::clone(targets),
            Self::RootOnly(_) => Rc::from([]),
            Self::Subpaths { exact, wildcards } => {
                let Json::Obj(entries) = map else {
                    return Rc::from([]);
                };
                if let Some(&idx) = exact.get(key) {
                    return collect_conditions(&entries[idx].1);
                }
                wildcards
                    .iter()
                    .filter_map(|(rank, idx, tpl)| {
                        pattern_match(&entries[*idx].0, key).map(|star| (*rank, tpl, star))
                    })
                    .max_by_key(|(rank, _, _)| *rank)
                    .map_or_else(
                        || Rc::from([]),
                        |(_, tpl, star)| {
                            Rc::from(tpl.iter().map(|t| t.replace('*', star)).collect::<Vec<_>>())
                        },
                    )
            }
        }
    }
}

#[derive(Default)]
struct ExportLookup {
    index: OnceCell<ExportIndex>,
    cache: RefCell<BTreeMap<String, Rc<[String]>>>,
}

impl ExportLookup {
    fn targets(&self, map: &Json, key: &str) -> Rc<[String]> {
        if let Some(cached) = self.cache.borrow().get(key) {
            return Rc::clone(cached);
        }
        let resolved = self
            .index
            .get_or_init(|| ExportIndex::build(map))
            .resolve(map, key);
        self.cache
            .borrow_mut()
            .insert(key.to_string(), Rc::clone(&resolved));
        resolved
    }
}

struct NpmManifest {
    manifest: manifest::PackageJson,
    unit: Option<String>,
    exports_lookup: ExportLookup,
    imports_lookup: ExportLookup,
}

#[derive(Default)]
struct TsPaths {
    base_url: Option<String>,
    paths: Option<Arc<manifest::TsPathMap>>,
    paths_dir: String,
}

enum Target {
    File(String, Precision),
    External,
    Unresolved,
}

struct EcmaGraph<'a> {
    inventory: &'a BTreeSet<String>,
    facts: BTreeMap<String, crate::ecma::EcmaFacts>,
    packages: BTreeMap<String, NpmManifest>,
    by_name: BTreeMap<String, String>,
    tsconfigs: BTreeMap<String, Arc<TsPaths>>,
    edges: BTreeSet<FileEdge>,
    diagnostics: Vec<Diagnostic>,
    external_imports: usize,
}

pub(crate) fn build_ecma(
    inventory: &BTreeSet<String>,
    sources: &BTreeMap<String, String>,
) -> CodeGraph {
    let mut graph = EcmaGraph {
        inventory,
        facts: BTreeMap::new(),
        packages: BTreeMap::new(),
        by_name: BTreeMap::new(),
        tsconfigs: BTreeMap::new(),
        edges: BTreeSet::new(),
        diagnostics: Vec::new(),
        external_imports: 0,
    };
    for path in inventory
        .iter()
        .filter(|p| crate::ecma::is_unsupported_component(p))
    {
        graph.diagnostics.push(diagnostic(
            DiagnosticCode::Unsupported,
            path,
            None,
            "a single-file component: no extractor reads it, its imports miss an edge".to_string(),
        ));
    }
    graph.read_manifests(sources);
    for (path, text) in sources
        .iter()
        .filter(|(p, _)| crate::ecma::is_ecma_source(p))
    {
        parse_file(&mut graph.facts, &mut graph.diagnostics, path, || {
            crate::ecma::parse_at(path, text)
        });
    }
    graph.resolve_all();
    graph.finish(sources)
}

impl EcmaGraph<'_> {
    fn read_manifests(&mut self, sources: &BTreeMap<String, String>) {
        let mut names: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (path, text) in sources.iter().filter(|(p, _)| crate::is_package_json(p)) {
            match manifest::read_package_json(text) {
                Ok(manifest) => {
                    let dir = dir_of(path).to_string();
                    if let Some(name) = &manifest.name {
                        names.entry(name.clone()).or_default().push(dir.clone());
                    }
                    self.packages.insert(
                        dir,
                        NpmManifest {
                            manifest,
                            unit: None,
                            exports_lookup: ExportLookup::default(),
                            imports_lookup: ExportLookup::default(),
                        },
                    );
                }
                Err(error) => self.diagnostics.push(diagnostic(
                    DiagnosticCode::ManifestUnsupported,
                    path,
                    None,
                    format!("not read, no unit made: {error}"),
                )),
            }
        }
        assign_unique_units(
            names,
            UnitNaming {
                manifest: "package.json",
                label: "package name",
                prefix: "npm:",
            },
            &mut self.packages,
            &mut self.by_name,
            &mut self.diagnostics,
            |p, id| p.unit = Some(id),
        );
        let mut configs = BTreeMap::new();
        for (path, text) in sources.iter().filter(|(p, _)| crate::is_tsconfig(p)) {
            match manifest::read_tsconfig(text) {
                Ok(cfg) => {
                    configs.insert(path.clone(), cfg);
                }
                Err(error) => self.diagnostics.push(diagnostic(
                    DiagnosticCode::ManifestUnsupported,
                    path,
                    None,
                    format!("not read, its paths are not used: {error}"),
                )),
            }
        }
        let (mut merged, mut memo) = (BTreeMap::new(), BTreeMap::new());
        for path in configs.keys() {
            let name = crate::file_name(path);
            let dir = dir_of(path).to_string();
            if name == "tsconfig.json" || (name == "jsconfig.json" && !merged.contains_key(&dir)) {
                let paths = self.merge_tsconfig(&configs, path, 0, &mut Vec::new(), &mut memo);
                merged.insert(dir, paths);
            }
        }
        self.tsconfigs = merged;
    }

    fn merge_tsconfig(
        &mut self,
        configs: &BTreeMap<String, manifest::TsConfig>,
        path: &str,
        depth: usize,
        chain: &mut Vec<String>,
        memo: &mut BTreeMap<String, Arc<TsPaths>>,
    ) -> Arc<TsPaths> {
        if let Some(done) = memo.get(path) {
            return Arc::clone(done);
        }
        let mut merged = TsPaths {
            paths_dir: dir_of(path).to_string(),
            ..TsPaths::default()
        };
        let Some(config) = configs.get(path) else {
            return Arc::new(merged);
        };
        chain.push(path.to_string());
        let (mut seen, mut resolved_parents, mut last_parent) = (BTreeSet::new(), 0usize, None);
        for extends in config.extends.iter().filter(|e| seen.insert(e.as_str())) {
            if !(extends.starts_with("./") || extends.starts_with("../")) {
                self.diagnostics.push(diagnostic(
                    DiagnosticCode::Unsupported,
                    path,
                    None,
                    format!("extends {extends}, a package config: skipped"),
                ));
                continue;
            }
            let Some(raw) = normalize(&join(dir_of(path), extends)) else {
                continue;
            };
            let target = if configs.contains_key(&raw)
                || crate::scaffold::extension(&raw).is_some_and(|e| e.eq_ignore_ascii_case("json"))
            {
                raw
            } else {
                format!("{raw}.json")
            };
            if !configs.contains_key(&target) {
                self.diagnostics.push(diagnostic(
                    DiagnosticCode::Unresolved,
                    path,
                    None,
                    format!("extends {extends}: no in-scope config there"),
                ));
                continue;
            }
            if chain.contains(&target) || depth >= MAX_TSCONFIG_DEPTH {
                self.diagnostics.push(diagnostic(
                    DiagnosticCode::Unsupported,
                    path,
                    None,
                    format!(
                        "extends {extends}: a cycle or a chain past {MAX_TSCONFIG_DEPTH} configs, not followed"
                    ),
                ));
                continue;
            }
            let parent = self.merge_tsconfig(configs, &target, depth + 1, chain, memo);
            resolved_parents += 1;
            if parent.base_url.is_some() {
                merged.base_url.clone_from(&parent.base_url);
            }
            if let Some(paths) = &parent.paths
                && !paths.is_empty()
            {
                merged.paths = Some(Arc::clone(paths));
                merged.paths_dir.clone_from(&parent.paths_dir);
            }
            last_parent = Some(parent);
        }
        chain.pop();
        if resolved_parents == 1
            && config.base_url.is_none()
            && config.paths.is_none()
            && let Some(parent) = last_parent
        {
            memo.insert(path.to_string(), Arc::clone(&parent));
            return parent;
        }
        if let Some(base_url) = &config.base_url {
            merged.base_url = normalize(&join(dir_of(path), base_url));
        }
        if let Some(paths) = &config.paths {
            merged.paths = Some(Arc::clone(paths));
            merged.paths_dir = dir_of(path).to_string();
        }
        let shared = Arc::new(merged);
        memo.insert(path.to_string(), Arc::clone(&shared));
        shared
    }

    fn resolve_direct_file(&self, base: &str) -> Option<String> {
        if self.inventory.contains(base) {
            return Some(base.to_string());
        }
        (!base.is_empty()).then(|| {
            ts_counterparts(base)
                .into_iter()
                .chain(ECMA_SUFFIXES.iter().map(|s| format!("{base}{s}")))
                .find(|c| self.inventory.contains(c))
        })?
    }

    fn index(&self, dir: &str) -> Option<String> {
        ECMA_SUFFIXES
            .iter()
            .map(|s| join(dir, &format!("index{s}")))
            .find(|c| self.inventory.contains(c))
    }

    fn file(&self, base: &str) -> Option<(String, Precision)> {
        if let Some(hit) = self.resolve_direct_file(base) {
            return Some((hit, Precision::Module));
        }
        if self.packages.contains_key(base) {
            return self.package_target(base, None);
        }
        self.index(base).map(|i| (i, Precision::Module))
    }

    fn in_package(&self, root: &str, target: &str) -> Option<String> {
        let path = normalize(&join(root, target)).filter(|p| p != root)?;
        self.resolve_direct_file(&path)
            .or_else(|| self.index(&path))
    }

    fn package_target(&self, root: &str, subpath: Option<&str>) -> Option<(String, Precision)> {
        let entry = self.packages.get(root)?;
        let pkg = &entry.manifest;
        let found = if let Some(exports) = &pkg.exports {
            let key = subpath.map_or_else(|| ".".to_string(), |s| format!("./{s}"));
            entry
                .exports_lookup
                .targets(exports, &key)
                .iter()
                .find_map(|t| self.in_package(root, t))
                .or_else(|| subpath.and_then(|s| self.in_package(root, s)))
        } else if let Some(sub) = subpath {
            self.in_package(root, sub)
        } else {
            [&pkg.module, &pkg.main, &pkg.types]
                .into_iter()
                .flatten()
                .find_map(|t| self.in_package(root, t))
                .or_else(|| self.index(root))
        };
        if let Some(file) = found {
            return Some((file, Precision::Module));
        }
        self.index(&join(root, "src"))
            .map(|i| (i, Precision::Package))
            .or_else(|| {
                let m = join(root, "package.json");
                self.inventory
                    .contains(&m)
                    .then_some((m, Precision::Package))
            })
    }

    fn resolve(&self, from: &str, specifier: &str) -> Target {
        let spec = crate::ecma::strip_query(specifier);
        let dir = dir_of(from);
        if is_relative_spec(spec) {
            return normalize(&join(dir, spec))
                .and_then(|base| self.file(&base))
                .map_or(Target::Unresolved, |(f, p)| Target::File(f, p));
        }
        if spec.starts_with('#') {
            let Some((root, pkg)) = nearest(&self.packages, dir) else {
                return Target::Unresolved;
            };
            let targets = pkg
                .manifest
                .imports
                .as_ref()
                .map(|m| pkg.imports_lookup.targets(m, spec))
                .unwrap_or_default();
            for target in targets.iter() {
                if target.starts_with("./") {
                    if let Some(file) = self.in_package(root, target) {
                        return Target::File(file, Precision::Module);
                    }
                } else if let hit @ (Target::File(..) | Target::External) = self.bare(dir, target) {
                    return hit;
                }
            }
            return Target::Unresolved;
        }
        if spec.starts_with('/') || spec.contains(':') || spec.is_empty() {
            return Target::External;
        }
        self.bare(dir, spec)
    }

    fn bare(&self, dir: &str, spec: &str) -> Target {
        let mut matched = false;
        if let Some((_, config)) = nearest(&self.tsconfigs, dir) {
            if let Some(paths) = &config.paths
                && let Some((rank, targets, star)) = paths.match_specifier(spec)
            {
                matched = rank > 0;
                let base = config.base_url.as_deref().unwrap_or(&config.paths_dir);
                for target in targets {
                    if let Some((f, p)) = normalize(&join(base, &target.replace('*', star)))
                        .and_then(|b| self.file(&b))
                    {
                        return Target::File(f, p);
                    }
                }
            }
            if let Some(base_url) = &config.base_url
                && let Some((f, p)) = normalize(&join(base_url, spec)).and_then(|b| self.file(&b))
            {
                return Target::File(f, p);
            }
        }
        if let Some((name, root)) = self
            .by_name
            .iter()
            .filter(|(n, _)| spec == n.as_str() || spec.starts_with(&format!("{n}/")))
            .max_by_key(|(n, _)| n.len())
        {
            return self
                .package_target(root, spec[name.len()..].strip_prefix('/'))
                .map_or(Target::Unresolved, |(f, p)| Target::File(f, p));
        }
        if matched {
            Target::Unresolved
        } else {
            Target::External
        }
    }

    fn follow(
        &self,
        file: &str,
        name: &str,
        depth: u8,
        seen: &mut BTreeSet<(String, String)>,
    ) -> Follow {
        let Some(facts) = self.facts.get(file) else {
            return Follow::NotFound;
        };
        if facts.exports.contains(name) {
            return Follow::Found(file.to_string(), true);
        }
        if !seen.insert((file.to_string(), name.to_string())) {
            return Follow::NotFound;
        }
        let mut too_deep = false;
        for reexport in &facts.reexports {
            match reexport {
                crate::ecma::Reexport::Named {
                    name: exported,
                    orig,
                    specifier,
                } if exported == name => {
                    if depth >= MAX_REEXPORT_DEPTH {
                        return Follow::TooDeep;
                    }
                    let Target::File(target, _) = self.resolve(file, specifier) else {
                        return Follow::NotFound;
                    };
                    return match self.follow(&target, orig, depth + 1, seen) {
                        Follow::NotFound => Follow::Found(target, false),
                        other => other,
                    };
                }
                crate::ecma::Reexport::Star { specifier } => {
                    if depth >= MAX_REEXPORT_DEPTH {
                        too_deep = true;
                    } else if let Target::File(target, _) = self.resolve(file, specifier) {
                        match self.follow(&target, name, depth + 1, seen) {
                            found @ Follow::Found(_, true) => return found,
                            Follow::TooDeep => too_deep = true,
                            _ => {}
                        }
                    }
                }
                crate::ecma::Reexport::Named { .. } => {}
            }
        }
        if too_deep {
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
        self.edges.insert(FileEdge {
            from: from.to_string(),
            to,
            kind,
            scope: crate::ecma::scope_of(from),
            line,
            via,
            precision,
        });
    }

    fn resolve_all(&mut self) {
        let mut pending = Vec::new();
        for (from, facts) in &self.facts {
            dynamic_unresolved(
                &mut self.diagnostics,
                from,
                &facts.dynamic_unresolved,
                "import() of a non-literal: counted, not guessed",
            );
            pending.extend(facts.refs.iter().map(|r| (from.clone(), r.clone())));
        }
        for (from, r) in pending {
            let (to, precision) = match self.resolve(&from, &r.specifier) {
                Target::External => {
                    self.external_imports += 1;
                    continue;
                }
                Target::Unresolved => {
                    self.diagnostics.push(diagnostic(
                        DiagnosticCode::Unresolved,
                        &from,
                        Some(r.line),
                        format!("{} names no in-scope file", r.specifier),
                    ));
                    continue;
                }
                Target::File(to, p) => (to, p),
            };
            let kind = if precision != Precision::Package && !crate::ecma::is_code_file(&to) {
                EdgeKind::Asset
            } else {
                r.kind
            };
            let named: Vec<&str> = r
                .imported
                .iter()
                .filter_map(|i| match i {
                    crate::ecma::Imported::Named(name) => Some(name.as_str()),
                    _ => None,
                })
                .collect();
            let stops = named.len() < r.imported.len() || named.is_empty();
            for name in named {
                match self.follow(&to, name, 0, &mut BTreeSet::new()) {
                    Follow::Found(file, item) => {
                        let via = (file != to).then(|| to.clone());
                        let prec = if item && precision == Precision::Module {
                            Precision::Item
                        } else {
                            precision
                        };
                        self.edge(&from, file, kind, r.line, via, prec);
                    }
                    Follow::NotFound => self.edge(&from, to.clone(), kind, r.line, None, precision),
                    Follow::TooDeep => {
                        self.diagnostics
                            .push(too_deep_reexport(&from, r.line, name, &r.specifier));
                    }
                }
            }
            if stops {
                self.edge(&from, to, kind, r.line, None, precision);
            }
        }
    }

    fn finish(self, sources: &BTreeMap<String, String>) -> CodeGraph {
        let names: BTreeSet<&str> = self.by_name.keys().map(String::as_str).collect();
        let units: Vec<Unit> = self
            .packages
            .iter()
            .filter_map(|(root, pkg)| {
                let id = pkg.unit.as_ref()?;
                let m = &pkg.manifest;
                let mut targets: Vec<String> = [&m.main, &m.module, &m.types]
                    .into_iter()
                    .flatten()
                    .chain(&m.bin)
                    .cloned()
                    .collect();
                if let Some(exports) = &m.exports {
                    collect_json_strings(exports, 0, usize::MAX, false, &mut targets);
                }
                let mut entries: BTreeSet<String> = targets
                    .iter()
                    .filter(|t| !t.contains('*'))
                    .filter_map(|t| self.in_package(root, t))
                    .filter(|f| crate::ecma::is_ecma_source(f))
                    .collect();
                if entries.is_empty()
                    && let Some((file, _)) = self.package_target(root, None)
                    && file != join(root, "package.json")
                {
                    entries.insert(file);
                }
                Some(Unit {
                    id: id.clone(),
                    kind: UnitKind::NpmPackage,
                    root: root.clone(),
                    entry_files: entries.into_iter().collect(),
                    declared_units: declared_prefixed_units(
                        &m.prod_dependencies,
                        &names,
                        "npm:",
                        pkg.unit.as_deref(),
                    ),
                })
            })
            .collect();
        let entries = entry_file_set(&units);
        let files = file_infos(
            sources,
            crate::ecma::is_ecma_source,
            crate::ecma::is_test_path,
            crate::ecma::language_of,
            |path| nearest(&self.packages, dir_of(path)).and_then(|(_, p)| p.unit.clone()),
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

fn collect_conditions(value: &Json) -> Rc<[String]> {
    let mut out = Vec::new();
    collect_json_strings(value, 0, MAX_EXPORT_TARGETS, true, &mut out);
    Rc::from(out)
}

fn collect_json_strings(
    value: &Json,
    depth: usize,
    limit: usize,
    prioritize_conditions: bool,
    out: &mut Vec<String>,
) {
    if depth > MAX_CONDITION_DEPTH || out.len() >= limit {
        return;
    }
    match value {
        Json::Str(t) if !prioritize_conditions || !out.contains(t) => out.push(t.clone()),
        Json::Arr(items) => {
            for item in items {
                collect_json_strings(item, depth + 1, limit, prioritize_conditions, out);
            }
        }
        Json::Obj(entries) => {
            if prioritize_conditions {
                for cond in EXPORT_CONDITIONS {
                    if let Some(v) = value.get(cond) {
                        collect_json_strings(v, depth + 1, limit, true, out);
                    }
                }
                for (k, v) in entries {
                    if !EXPORT_CONDITIONS.contains(&k.as_str()) {
                        collect_json_strings(v, depth + 1, limit, true, out);
                    }
                }
            } else {
                for (_, v) in entries {
                    collect_json_strings(v, depth + 1, limit, false, out);
                }
            }
        }
        _ => {}
    }
}
