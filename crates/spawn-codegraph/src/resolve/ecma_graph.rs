use std::cell::{OnceCell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::sync::Arc;

use spawn_core::feature_deps::{
    CodeGraph, Diagnostic, DiagnosticCode, EdgeKind, FileEdge, Precision, Unit, UnitKind,
};

use crate::manifest;

use super::MAX_REEXPORT_DEPTH;
use super::graph::{
    diagnostic, dynamic_unresolved, file_infos, finish as finish_graph, parse_file,
};
use super::paths::{dir_of, join, normalize};

// ---------------------------------------------------------------------
// JavaScript / TypeScript resolution: npm units from `package.json`,
// `tsconfig.json` / `jsconfig.json` paths, and every import, re-export,
// `import(...)` and `require(...)` resolved to a file of the in-scope
// inventory, the way TypeScript's `bundler` resolution and Node's package
// `exports` / `imports` would, without a `node_modules` (external packages
// are counted, never followed).

/// The suffixes tried after a specifier without one, in order.
pub(super) const ECMA_SUFFIXES: [&str; 10] = [
    ".ts", ".tsx", ".d.ts", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs", ".json",
];

/// `extends` chains of `tsconfig.json` files are followed at most this deep.
pub(super) const MAX_TSCONFIG_DEPTH: usize = 16;

/// Conditions of a package's `exports` / `imports` tried first, in order.
pub(super) const EXPORT_CONDITIONS: [&str; 4] = ["import", "default", "require", "types"];

/// Nested condition objects are read at most this deep.
pub(super) const MAX_CONDITION_DEPTH: usize = 16;

/// Maximum distinct export/import targets collected per key.
pub(super) const MAX_EXPORT_TARGETS: usize = 64;

/// The TypeScript files a `.js`-family specifier may stand for.
pub(super) fn ts_counterparts(path: &str) -> Vec<String> {
    let pairs: [(&str, &[&str]); 4] = [
        (".js", &[".ts", ".tsx", ".d.ts"]),
        (".jsx", &[".tsx"]),
        (".mjs", &[".mts", ".d.mts"]),
        (".cjs", &[".cts", ".d.cts"]),
    ];
    for (ext, targets) in pairs {
        if let Some(stem) = path.strip_suffix(ext) {
            return targets.iter().map(|t| format!("{stem}{t}")).collect();
        }
    }
    Vec::new()
}

/// The part of `text` a single-`*` pattern matches, if it does.
pub(super) fn pattern_match<'t>(pattern: &str, text: &'t str) -> Option<&'t str> {
    let (prefix, suffix) = pattern.split_once('*')?;
    if suffix.contains('*') || text.len() < prefix.len() + suffix.len() {
        return None;
    }
    text.strip_prefix(prefix)?.strip_suffix(suffix)
}

/// Per-package pre-indexed `exports` / `imports` lookup table.
pub(super) enum ExportIndex {
    /// Non-subpath map (`"./src/index.js"`, `[...]`, or condition object without `.`/`#` keys).
    RootOnly(Rc<[String]>),
    /// Subpath map with O(log N) exact key lookup and isolated wildcard rules.
    Subpaths {
        exact: BTreeMap<String, usize>,
        wildcards: Vec<(usize, usize, Rc<[String]>)>,
    },
}

impl ExportIndex {
    pub(super) fn build(map: &manifest::Json) -> Self {
        use manifest::Json;
        let Json::Obj(entries) = map else {
            let mut out = Vec::new();
            conditions(map, 0, &mut out);
            return Self::RootOnly(Rc::from(out));
        };
        let is_subpaths = entries
            .iter()
            .any(|(k, _)| k.starts_with('.') || k.starts_with('#'));
        if !is_subpaths {
            let mut out = Vec::new();
            conditions(map, 0, &mut out);
            return Self::RootOnly(Rc::from(out));
        }
        let mut exact = BTreeMap::new();
        let mut wildcards = Vec::new();
        for (idx, (pattern, value)) in entries.iter().enumerate() {
            // `manifest::Json::get` scans in reverse so the last written key wins.
            exact.insert(pattern.clone(), idx);
            if let Some((prefix, suffix)) = pattern.split_once('*')
                && !suffix.contains('*')
            {
                let mut template = Vec::new();
                conditions(value, 0, &mut template);
                wildcards.push((prefix.len(), idx, Rc::from(template)));
            }
        }
        Self::Subpaths { exact, wildcards }
    }

    pub(super) fn resolve(&self, map: &manifest::Json, key: &str) -> Rc<[String]> {
        match self {
            Self::RootOnly(targets) => {
                if key == "." {
                    Rc::clone(targets)
                } else {
                    Rc::from([])
                }
            }
            Self::Subpaths { exact, wildcards } => {
                let manifest::Json::Obj(entries) = map else {
                    return Rc::from([]);
                };
                if let Some(&idx) = exact.get(key) {
                    let mut out = Vec::new();
                    conditions(&entries[idx].1, 0, &mut out);
                    return Rc::from(out);
                }
                let Some((_, template, star)) = wildcards
                    .iter()
                    .filter_map(|(rank, idx, template)| {
                        let (pattern, _) = &entries[*idx];
                        pattern_match(pattern, key).map(|star| (*rank, template, star))
                    })
                    .max_by_key(|(rank, _, _)| *rank)
                else {
                    return Rc::from([]);
                };
                Rc::from(
                    template
                        .iter()
                        .map(|target| target.replace('*', star))
                        .collect::<Vec<_>>(),
                )
            }
        }
    }
}

/// Lazily indexed + per-subpath memoized `exports` / `imports` resolver.
#[derive(Default)]
pub(super) struct ExportLookup {
    pub(super) index: OnceCell<ExportIndex>,
    pub(super) cache: RefCell<BTreeMap<String, Rc<[String]>>>,
}

impl ExportLookup {
    pub(super) fn targets(&self, map: &manifest::Json, key: &str) -> Rc<[String]> {
        if let Some(cached) = self.cache.borrow().get(key) {
            return Rc::clone(cached);
        }
        let index = self.index.get_or_init(|| ExportIndex::build(map));
        let resolved = index.resolve(map, key);
        self.cache
            .borrow_mut()
            .insert(key.to_string(), Rc::clone(&resolved));
        resolved
    }
}

/// A named `package.json` (an npm unit) or a nameless one (its `imports`
/// and directory entry still count).
pub(super) struct NpmManifest {
    pub(super) manifest: manifest::PackageJson,
    /// The unit id when the package has a name no other package has.
    pub(super) unit: Option<String>,
    /// Lazy index + `(subpath -> targets)` cache for `manifest.exports`.
    pub(super) exports_lookup: ExportLookup,
    /// Lazy index + `(#import -> targets)` cache for `manifest.imports`.
    pub(super) imports_lookup: ExportLookup,
}

/// The `paths` and `baseUrl` a `tsconfig.json` ends with after its
/// `extends` chain, as repository-relative directories.
#[derive(Debug, Clone, Default)]
pub(super) struct TsPaths {
    pub(super) base_url: Option<String>,
    pub(super) paths: Option<Arc<manifest::TsPathMap>>,
    /// The directory `paths` targets are relative to without a `baseUrl`.
    pub(super) paths_dir: String,
}

impl TsPaths {
    pub(super) fn paths_base(&self) -> &str {
        self.base_url.as_deref().unwrap_or(&self.paths_dir)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Target {
    File(String, Precision),
    External,
    Unresolved,
}

pub(super) enum Follow {
    /// The file that declares the name (`true`), or the file a named
    /// re-export points at without declaring it (`false`).
    Found(String, bool),
    NotFound,
    TooDeep,
}

pub(super) struct EcmaGraph<'a> {
    pub(super) inventory: &'a BTreeSet<String>,
    pub(super) facts: BTreeMap<String, crate::ecma::EcmaFacts>,
    /// Package directory to its manifest.
    pub(super) packages: BTreeMap<String, NpmManifest>,
    /// Package name to its directory (unique names only).
    pub(super) by_name: BTreeMap<String, String>,
    /// Directory of each `tsconfig.json` / `jsconfig.json` to its merged
    /// paths.
    pub(super) tsconfigs: BTreeMap<String, Arc<TsPaths>>,
    pub(super) edges: BTreeSet<FileEdge>,
    pub(super) diagnostics: Vec<Diagnostic>,
    pub(super) external_imports: usize,
}

/// Build the code graph of the JavaScript and TypeScript sources and their
/// manifests in `sources`; `.vue` and `.svelte` files of `inventory` are
/// listed `unsupported`.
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
        .filter(|path| crate::ecma::is_unsupported_component(path))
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
        .filter(|(path, _)| crate::ecma::is_ecma_source(path))
    {
        parse_file(&mut graph.facts, &mut graph.diagnostics, path, || {
            crate::ecma::parse_at(path, text)
        });
    }
    graph.resolve_all();
    graph.finish(sources)
}

impl EcmaGraph<'_> {
    pub(super) fn read_manifests(&mut self, sources: &BTreeMap<String, String>) {
        let mut names: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (path, text) in sources
            .iter()
            .filter(|(path, _)| crate::is_package_json(path))
        {
            match manifest::read_package_json(text) {
                Ok(manifest) => {
                    if let Some(name) = &manifest.name {
                        names
                            .entry(name.clone())
                            .or_default()
                            .push(dir_of(path).to_string());
                    }
                    self.packages.insert(
                        dir_of(path).to_string(),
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
        for (name, dirs) in names {
            if let [dir] = dirs.as_slice() {
                if let Some(package) = self.packages.get_mut(dir) {
                    package.unit = Some(format!("npm:{name}"));
                }
                self.by_name.insert(name, dir.clone());
            } else {
                for dir in dirs {
                    self.diagnostics.push(diagnostic(
                        DiagnosticCode::ManifestUnsupported,
                        &join(&dir, "package.json"),
                        None,
                        format!(
                            "package name {name} is not unique in the repository: no unit made"
                        ),
                    ));
                }
            }
        }
        let mut configs: BTreeMap<String, manifest::TsConfig> = BTreeMap::new();
        for (path, text) in sources.iter().filter(|(path, _)| crate::is_tsconfig(path)) {
            match manifest::read_tsconfig(text) {
                Ok(config) => {
                    configs.insert(path.clone(), config);
                }
                Err(error) => self.diagnostics.push(diagnostic(
                    DiagnosticCode::ManifestUnsupported,
                    path,
                    None,
                    format!("not read, its paths are not used: {error}"),
                )),
            }
        }
        let mut merged = BTreeMap::new();
        let mut memo = BTreeMap::new();
        for path in configs.keys() {
            let name = path.rsplit('/').next().unwrap_or(path);
            if name == "tsconfig.json" || name == "jsconfig.json" {
                let dir = dir_of(path).to_string();
                // `tsconfig.json` wins over `jsconfig.json` in one directory.
                if name == "jsconfig.json" && merged.contains_key(&dir) {
                    continue;
                }
                let paths = self.merge_tsconfig(&configs, path, 0, &mut Vec::new(), &mut memo);
                merged.insert(dir, paths);
            }
        }
        self.tsconfigs = merged;
    }

    /// The paths `path` ends with after its `extends` chain. Each config
    /// is merged once (`memo`) and each `extends` entry read once, so a
    /// diamond of configs extending the same parents stays linear.
    pub(super) fn merge_tsconfig(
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
        let mut seen = BTreeSet::new();
        let mut resolved_parents = 0usize;
        let mut last_parent: Option<Arc<TsPaths>> = None;
        for extends in config
            .extends
            .iter()
            .filter(|extends| seen.insert(extends.as_str()))
        {
            if !(extends.starts_with("./") || extends.starts_with("../")) {
                self.diagnostics.push(diagnostic(
                    DiagnosticCode::Unsupported,
                    path,
                    None,
                    format!("extends {extends}, a package config: skipped"),
                ));
                continue;
            }
            let Some(target) = normalize(&join(dir_of(path), extends)) else {
                continue;
            };
            let target = if configs.contains_key(&target)
                || std::path::Path::new(&target)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
            {
                target
            } else {
                format!("{target}.json")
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
                    format!("extends {extends}: a cycle or a chain past {MAX_TSCONFIG_DEPTH} configs, not followed"),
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

    /// The nearest directory at or above `dir` that has an entry in `map`.
    pub(super) fn nearest<'m, T>(
        map: &'m BTreeMap<String, T>,
        dir: &str,
    ) -> Option<(&'m str, &'m T)> {
        let mut dir = dir;
        loop {
            if let Some((key, value)) = map.get_key_value(dir) {
                return Some((key.as_str(), value));
            }
            if dir.is_empty() {
                return None;
            }
            dir = dir_of(dir);
        }
    }

    /// The in-scope file `base` names, the way a bundler resolves a path
    /// without a `node_modules` step: exact, the TypeScript file a `.js`
    /// name stands for, each suffix, then the directory's `package.json`
    /// or `index`. Whatever the specifier's spelling (`./app.component`,
    /// `./v1.2`), it is tried as code once the exact path is not in scope.
    pub(super) fn file(&self, base: &str) -> Option<(String, Precision)> {
        if self.inventory.contains(base) {
            return Some((base.to_string(), Precision::Module));
        }
        let candidates = ts_counterparts(base)
            .into_iter()
            .chain(ECMA_SUFFIXES.iter().map(|suffix| format!("{base}{suffix}")));
        for candidate in candidates {
            if !base.is_empty() && self.inventory.contains(&candidate) {
                return Some((candidate, Precision::Module));
            }
        }
        if self.packages.contains_key(base) {
            return self.package_target(base, None);
        }
        self.index(base).map(|index| (index, Precision::Module))
    }

    /// `<dir>/index.*`.
    pub(super) fn index(&self, dir: &str) -> Option<String> {
        ECMA_SUFFIXES
            .iter()
            .map(|suffix| join(dir, &format!("index{suffix}")))
            .find(|candidate| self.inventory.contains(candidate))
    }

    /// A target written in a package's manifest (`./dist/index.js`),
    /// resolved from its directory.
    pub(super) fn in_package(&self, root: &str, target: &str) -> Option<String> {
        let path = normalize(&join(root, target))?;
        if path == root {
            return None;
        }
        if self.inventory.contains(&path) {
            return Some(path);
        }
        ts_counterparts(&path)
            .into_iter()
            .chain(ECMA_SUFFIXES.iter().map(|suffix| format!("{path}{suffix}")))
            .find(|candidate| self.inventory.contains(candidate))
            .or_else(|| self.index(&path))
    }

    /// The file package `root` gives for `subpath` (`None`: the package
    /// itself). A target that is not in scope (a `dist/` build) falls back
    /// to `<root>/src/index.*`, then to the package's `package.json`, both
    /// at `package` precision.
    pub(super) fn package_target(
        &self,
        root: &str,
        subpath: Option<&str>,
    ) -> Option<(String, Precision)> {
        let entry = self.packages.get(root)?;
        let package = &entry.manifest;
        let found = if let Some(exports) = &package.exports {
            let key = subpath.map_or_else(|| ".".to_string(), |sub| format!("./{sub}"));
            // Every condition's target in order: the first in scope wins.
            entry
                .exports_lookup
                .targets(exports, &key)
                .iter()
                .find_map(|target| self.in_package(root, target))
                .or_else(|| subpath.and_then(|sub| self.in_package(root, sub)))
        } else if let Some(sub) = subpath {
            self.in_package(root, sub)
        } else {
            [&package.module, &package.main, &package.types]
                .into_iter()
                .flatten()
                .find_map(|target| self.in_package(root, target))
                .or_else(|| self.index(root))
        };
        if let Some(file) = found {
            return Some((file, Precision::Module));
        }
        if let Some(index) = self.index(&join(root, "src")) {
            return Some((index, Precision::Package));
        }
        Some((join(root, "package.json"), Precision::Package))
            .filter(|(manifest, _)| self.inventory.contains(manifest))
    }

    /// Where `specifier`, written in `from`, leads.
    pub(super) fn resolve(&self, from: &str, specifier: &str) -> Target {
        let spec = crate::ecma::strip_query(specifier);
        let dir = dir_of(from);
        let found = |hit: Option<(String, Precision)>| {
            hit.map_or(Target::Unresolved, |(file, precision)| {
                Target::File(file, precision)
            })
        };
        if spec == "." || spec == ".." || spec.starts_with("./") || spec.starts_with("../") {
            return found(normalize(&join(dir, spec)).and_then(|base| self.file(&base)));
        }
        if spec.starts_with('#') {
            let Some((root, package)) = Self::nearest(&self.packages, dir) else {
                return Target::Unresolved;
            };
            let targets = package
                .manifest
                .imports
                .as_ref()
                .map(|imports| package.imports_lookup.targets(imports, spec))
                .unwrap_or_default();
            // The first target that is in scope, in condition order.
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

    /// A bare specifier: `paths`, then `baseUrl`, then an in-repo package;
    /// anything else is external.
    pub(super) fn bare(&self, dir: &str, spec: &str) -> Target {
        let mut matched = false;
        if let Some((_, config)) = Self::nearest(&self.tsconfigs, dir) {
            if let Some(paths) = &config.paths
                && let Some((rank, targets, star)) = paths.match_specifier(spec)
            {
                // A lone `*` maps every bare name: a miss there is a package.
                matched = rank > 0;
                for target in targets {
                    let target = target.replace('*', star);
                    if let Some(hit) = normalize(&join(config.paths_base(), &target))
                        .and_then(|base| self.file(&base))
                    {
                        return Target::File(hit.0, hit.1);
                    }
                }
            }
            if let Some(base_url) = &config.base_url
                && let Some(hit) =
                    normalize(&join(base_url, spec)).and_then(|base| self.file(&base))
            {
                return Target::File(hit.0, hit.1);
            }
        }
        let package = self
            .by_name
            .iter()
            .filter(|(name, _)| spec == name.as_str() || spec.starts_with(&format!("{name}/")))
            .max_by_key(|(name, _)| name.len());
        if let Some((name, root)) = package {
            let subpath = spec[name.len()..].strip_prefix('/');
            return self
                .package_target(root, subpath)
                .map_or(Target::Unresolved, |(file, precision)| {
                    Target::File(file, precision)
                });
        }
        if matched {
            Target::Unresolved
        } else {
            Target::External
        }
    }

    /// Where the name `name`, exported by `file`, is declared, following
    /// named and star re-exports at most [`MAX_REEXPORT_DEPTH`] hops.
    pub(super) fn follow(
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
                        continue;
                    }
                    let Target::File(target, _) = self.resolve(file, specifier) else {
                        continue;
                    };
                    match self.follow(&target, name, depth + 1, seen) {
                        found @ Follow::Found(_, true) => return found,
                        Follow::TooDeep => too_deep = true,
                        _ => {}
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

    pub(super) fn edge(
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

    pub(super) fn resolve_all(&mut self) {
        let facts = std::mem::take(&mut self.facts);
        for (from, file_facts) in &facts {
            dynamic_unresolved(
                &mut self.diagnostics,
                from,
                &file_facts.dynamic_unresolved,
                "import() of a non-literal: counted, not guessed",
            );
        }
        self.facts = facts;
        let mut pending: Vec<(String, crate::ecma::ModuleRef)> = Vec::new();
        for (from, file_facts) in &self.facts {
            pending.extend(file_facts.refs.iter().map(|r| (from.clone(), r.clone())));
        }
        for (from, reference) in pending {
            let (to, precision) = match self.resolve(&from, &reference.specifier) {
                Target::External => {
                    self.external_imports += 1;
                    continue;
                }
                Target::Unresolved => {
                    self.diagnostics.push(diagnostic(
                        DiagnosticCode::Unresolved,
                        &from,
                        Some(reference.line),
                        format!("{} names no in-scope file", reference.specifier),
                    ));
                    continue;
                }
                Target::File(to, precision) => (to, precision),
            };
            // An asset is what the specifier reaches, not how it is spelled:
            // `./app.component` is code, `./data` reaching `data.json` is
            // not. A package fallback to its manifest is no asset import.
            let kind = if precision != Precision::Package && !crate::ecma::is_code_file(&to) {
                EdgeKind::Asset
            } else {
                reference.kind
            };
            let named: Vec<&str> = reference
                .imported
                .iter()
                .filter_map(|imported| match imported {
                    crate::ecma::Imported::Named(name) => Some(name.as_str()),
                    _ => None,
                })
                .collect();
            // A side-effect, default or namespace import stops at the file.
            let stops = named.len() < reference.imported.len() || named.is_empty();
            for name in named {
                match self.follow(&to, name, 0, &mut BTreeSet::new()) {
                    Follow::Found(file, item) => {
                        let via = (file != to).then(|| to.clone());
                        // A package fallback stays a guess, whatever it declares.
                        let precision = if item && precision == Precision::Module {
                            Precision::Item
                        } else {
                            precision
                        };
                        self.edge(&from, file, kind, reference.line, via, precision);
                    }
                    Follow::NotFound => self.edge(&from, to.clone(), kind, reference.line, None, precision),
                    Follow::TooDeep => self.diagnostics.push(diagnostic(
                        DiagnosticCode::ReexportTooDeep,
                        &from,
                        Some(reference.line),
                        format!("{name} from {}: re-exports past {MAX_REEXPORT_DEPTH} hops, no edge claimed", reference.specifier),
                    )),
                }
            }
            if stops {
                self.edge(&from, to, kind, reference.line, None, precision);
            }
        }
    }

    pub(super) fn finish(self, sources: &BTreeMap<String, String>) -> CodeGraph {
        let mut units = Vec::new();
        let names: BTreeSet<&str> = self.by_name.keys().map(String::as_str).collect();
        for (root, package) in &self.packages {
            let Some(id) = &package.unit else {
                continue;
            };
            let manifest = &package.manifest;
            let mut entries: BTreeSet<String> = BTreeSet::new();
            let mut targets: Vec<String> = [&manifest.main, &manifest.module, &manifest.types]
                .into_iter()
                .flatten()
                .cloned()
                .chain(manifest.bin.iter().cloned())
                .collect();
            if let Some(exports) = &manifest.exports {
                export_leaves(exports, 0, &mut targets);
            }
            for target in targets.iter().filter(|target| !target.contains('*')) {
                if let Some(file) = self.in_package(root, target)
                    && crate::ecma::is_ecma_source(&file)
                {
                    entries.insert(file);
                }
            }
            if entries.is_empty()
                && let Some((file, _)) = self.package_target(root, None)
                && file != join(root, "package.json")
            {
                entries.insert(file);
            }
            units.push(Unit {
                id: id.clone(),
                kind: UnitKind::NpmPackage,
                root: root.clone(),
                entry_files: entries.into_iter().collect(),
                declared_units: manifest
                    .prod_dependencies
                    .iter()
                    .filter(|dep| {
                        names.contains(dep.as_str()) && Some(format!("npm:{dep}")) != package.unit
                    })
                    .map(|dep| format!("npm:{dep}"))
                    .collect(),
            });
        }
        let entry_files: BTreeSet<&str> = units
            .iter()
            .flat_map(|unit| unit.entry_files.iter().map(String::as_str))
            .collect();
        let files = file_infos(
            sources,
            crate::ecma::is_ecma_source,
            crate::ecma::is_test_path,
            crate::ecma::language_of,
            |path| {
                Self::nearest(&self.packages, dir_of(path))
                    .and_then(|(_, package)| package.unit.clone())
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

/// Uncached reference implementation of `export_targets`, kept under
/// `cfg(test)` to verify exact equivalence with [`ExportLookup`].
#[cfg(test)]
pub(super) fn export_targets(map: &manifest::Json, key: &str) -> Vec<String> {
    use manifest::Json;
    let mut out = Vec::new();
    let Json::Obj(entries) = map else {
        if key == "." {
            conditions(map, 0, &mut out);
        }
        return out;
    };
    let is_subpaths = entries
        .iter()
        .any(|(k, _)| k.starts_with('.') || k.starts_with('#'));
    if !is_subpaths {
        if key == "." {
            conditions(map, 0, &mut out);
        }
        return out;
    }
    if let Some(value) = map.get(key) {
        conditions(value, 0, &mut out);
        return out;
    }
    let Some((_, value, star)) = entries
        .iter()
        .filter_map(|(pattern, value)| {
            pattern_match(pattern, key).map(|star| (pattern.find('*').unwrap_or(0), value, star))
        })
        .max_by_key(|(rank, _, _)| *rank)
    else {
        return out;
    };
    conditions(value, 0, &mut out);
    out.iter().map(|target| target.replace('*', star)).collect()
}

/// Every target a condition value gives, in the order to try them; each
/// value is visited once.
pub(super) fn conditions(value: &manifest::Json, depth: usize, out: &mut Vec<String>) {
    use manifest::Json;
    if depth > MAX_CONDITION_DEPTH || out.len() >= MAX_EXPORT_TARGETS {
        return;
    }
    match value {
        Json::Str(target) if !out.contains(target) => out.push(target.clone()),
        Json::Arr(items) => {
            for item in items {
                if out.len() >= MAX_EXPORT_TARGETS {
                    break;
                }
                conditions(item, depth + 1, out);
            }
        }
        Json::Obj(entries) => {
            for condition in EXPORT_CONDITIONS {
                if out.len() >= MAX_EXPORT_TARGETS {
                    break;
                }
                if let Some(v) = value.get(condition) {
                    conditions(v, depth + 1, out);
                }
            }
            for (key, v) in entries {
                if out.len() >= MAX_EXPORT_TARGETS {
                    break;
                }
                if !EXPORT_CONDITIONS.contains(&key.as_str()) {
                    conditions(v, depth + 1, out);
                }
            }
        }
        _ => {}
    }
}

/// Every string target in an `exports` value.
pub(super) fn export_leaves(value: &manifest::Json, depth: usize, out: &mut Vec<String>) {
    use manifest::Json;
    if depth > MAX_CONDITION_DEPTH {
        return;
    }
    match value {
        Json::Str(target) => out.push(target.clone()),
        Json::Arr(items) => items
            .iter()
            .for_each(|item| export_leaves(item, depth + 1, out)),
        Json::Obj(entries) => entries
            .iter()
            .for_each(|(_, v)| export_leaves(v, depth + 1, out)),
        _ => {}
    }
}
