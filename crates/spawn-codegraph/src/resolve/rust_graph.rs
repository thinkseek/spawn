use std::collections::{BTreeMap, BTreeSet, VecDeque};

use spawn_core::feature_deps::{
    CodeGraph, Diagnostic, DiagnosticCode, EdgeKind, FileClass, FileEdge, FileInfo, Language,
    Precision, Scope, Unit, UnitKind,
};

use crate::manifest::{self, CargoManifest};
use crate::rust::{self, FileFacts, ModuleFacts, UseEntry};

use super::MAX_REEXPORT_DEPTH;
use super::graph::{diagnostic, finish as finish_graph};
use super::paths::{dir_of, join, normalize};

/// Whether `path` follows Rust test-only directory or filename conventions
/// (`tests/`, `benches/`, `examples/`, `tests.rs`, `*_test.rs`, `*_tests.rs`).
pub(super) fn is_rust_test_file_name(path: &str) -> bool {
    let name = crate::file_name(path);
    name == "tests.rs"
        || name.ends_with("_test.rs")
        || name.ends_with("_tests.rs")
        || path
            .split('/')
            .any(|seg| matches!(seg, "tests" | "benches" | "examples"))
}

#[derive(Debug, Clone)]
pub(super) struct Krate {
    pub(super) unit: usize,
    pub(super) root: String,
    pub(super) scope: Scope,
    pub(super) is_lib: bool,
    /// Crate names this target may use: in-repo dependencies (by alias) and
    /// its own package's library.
    pub(super) externs: BTreeMap<String, usize>,
    pub(super) root_module: usize,
}

#[derive(Debug, Clone)]
pub(super) struct Module {
    pub(super) krate: usize,
    pub(super) file: String,
    pub(super) inline: Vec<String>,
    pub(super) parent: Option<usize>,
    pub(super) children: BTreeMap<String, usize>,
    /// Where `mod name;` inside this module looks for `name.rs`.
    pub(super) child_dir: String,
    pub(super) test: bool,
}

/// How a path resolution stopped in [`Hit`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HitKind {
    /// Resolved to the module itself (precision `module`).
    Module,
    /// Stopped at a module with unresolved trailing segments (missing item;
    /// precision `module` plus `UnresolvedItem` diagnostic on non-glob uses).
    Leftover,
    /// Resolved to an item declared by or re-exported through the module.
    Item,
    /// No explicit item matched, but an item-level macro call of the module
    /// mentions the name (precision `macro`).
    MacroGuess,
}

impl HitKind {
    pub(super) const fn is_item(self) -> bool {
        matches!(self, Self::Item | Self::MacroGuess)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Hit {
    pub(super) module: usize,
    pub(super) kind: HitKind,
    pub(super) via: Option<String>,
}

impl Hit {
    pub(super) fn item(module: usize, via: Option<String>) -> Self {
        Self {
            module,
            kind: HitKind::Item,
            via,
        }
    }

    pub(super) fn macro_guess(module: usize, via: Option<String>) -> Self {
        Self {
            module,
            kind: HitKind::MacroGuess,
            via,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Lookup {
    Found(Hit),
    External,
    Unresolved,
    /// A re-export chain longer than [`MAX_REEXPORT_DEPTH`]: nothing is
    /// claimed.
    TooDeep,
}

/// The stack of the thread that parses: [`rust::MAX_SYN_TOKENS`] bounds
/// what any one `syn` call reads, and the costliest shapes at that budget
/// take about half of it in a debug build, so the bound holds whatever
/// stack the caller's thread has (a test or HTTP worker: 2 MiB).
pub(super) const PARSE_STACK_BYTES: usize = 64 * 1024 * 1024;

const MAX_RUST_PARSE_CACHE: usize = 2048;

type ParseResult = Result<rust::FileFacts, String>;
type ParseCacheBucket = Vec<(std::sync::Arc<str>, ParseResult)>;

struct RustParseCache {
    buckets: std::collections::HashMap<u64, ParseCacheBucket>,
    entries: usize,
}

impl RustParseCache {
    fn get(&self, hash: u64, text: &str) -> Option<ParseResult> {
        self.buckets.get(&hash).and_then(|bucket| {
            bucket
                .iter()
                .find(|(cached, _)| cached.as_ref() == text)
                .map(|(_, facts)| facts.clone())
        })
    }

    fn insert(&mut self, hash: u64, text: &str, facts: &ParseResult) {
        if let Some(bucket) = self.buckets.get(&hash)
            && bucket.iter().any(|(cached, _)| cached.as_ref() == text)
        {
            return;
        }
        if self.entries >= MAX_RUST_PARSE_CACHE {
            self.buckets.clear();
            self.entries = 0;
        }
        let owned: std::sync::Arc<str> = std::sync::Arc::from(text);
        self.buckets
            .entry(hash)
            .or_default()
            .push((owned, facts.clone()));
        self.entries += 1;
    }
}

fn rust_parse_cache() -> &'static std::sync::Mutex<RustParseCache> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<RustParseCache>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| {
        std::sync::Mutex::new(RustParseCache {
            buckets: std::collections::HashMap::new(),
            entries: 0,
        })
    })
}

fn source_text_hash(text: &str) -> u64 {
    use std::hash::{Hash as _, Hasher as _};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

fn parse_misses_in_parallel(
    items: &[(&String, &String)],
    misses: &[(usize, u64, &String)],
    out: &mut [Option<(String, ParseResult)>],
) {
    type WorkerBucket = Vec<(usize, ParseResult)>;

    let miss_count = misses.len();
    let worker_count = std::thread::available_parallelism()
        .map_or(4, std::num::NonZeroUsize::get)
        .clamp(1, 8)
        .min(miss_count);
    let next_idx = std::sync::atomic::AtomicUsize::new(0);
    let per_worker: Vec<Option<WorkerBucket>> = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(worker_count);
        for worker_id in 0..worker_count {
            if let Ok(handle) = std::thread::Builder::new()
                .name(format!("codegraph-parse-{worker_id}"))
                .stack_size(PARSE_STACK_BYTES)
                .spawn_scoped(scope, || {
                    let mut local = Vec::new();
                    loop {
                        let m_idx = next_idx.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(&(orig_idx, _, text)) = misses.get(m_idx) else {
                            break;
                        };
                        let facts =
                            std::panic::catch_unwind(|| rust::parse(text)).unwrap_or_else(|_| {
                                Err("the parser panicked on this file".to_string())
                            });
                        local.push((orig_idx, facts));
                    }
                    local
                })
            {
                handles.push(handle);
            }
        }
        if handles.is_empty() {
            return Vec::new();
        }
        handles.into_iter().map(|h| h.join().ok()).collect()
    });
    if per_worker.is_empty() {
        for &(idx, _, _) in misses {
            out[idx] = Some((
                items[idx].0.clone(),
                Err("the parser's thread could not be started".to_string()),
            ));
        }
        return;
    }

    let hash_by_orig: std::collections::HashMap<usize, u64> =
        misses.iter().map(|&(idx, hash, _)| (idx, hash)).collect();
    let mut parsed_misses: Vec<(usize, u64, &String, ParseResult)> = Vec::with_capacity(miss_count);
    for bucket in per_worker.into_iter().flatten() {
        for (orig_idx, facts) in bucket {
            let text = items[orig_idx].1;
            let hash = hash_by_orig.get(&orig_idx).copied().unwrap_or(0);
            parsed_misses.push((orig_idx, hash, text, facts));
        }
    }
    {
        let mut cache = rust_parse_cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (_, hash, text, facts) in &parsed_misses {
            cache.insert(*hash, text, facts);
        }
    }
    for (orig_idx, _, _, facts) in parsed_misses {
        out[orig_idx] = Some((items[orig_idx].0.clone(), facts));
    }
}

/// Parse every Rust source across a bounded pool of threads with
/// [`PARSE_STACK_BYTES`] of stack, reusing cached facts for identical texts.
/// A panic while parsing one file lists only that file unparsed; when a
/// thread cannot be started, every unparsed file is listed unparsed rather
/// than parsed on the caller's smaller stack.
pub(super) fn parse_all(sources: &BTreeMap<String, String>) -> Vec<(String, ParseResult)> {
    let items: Vec<(&String, &String)> = sources
        .iter()
        .filter(|(path, _)| crate::is_rust_source(path))
        .collect();
    if items.is_empty() {
        return Vec::new();
    }
    let mut out: Vec<Option<(String, ParseResult)>> = vec![None; items.len()];
    let mut misses: Vec<(usize, u64, &String)> = Vec::new();
    {
        let cache = rust_parse_cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (idx, (path, text)) in items.iter().enumerate() {
            let hash = source_text_hash(text);
            if let Some(hit) = cache.get(hash, text) {
                out[idx] = Some(((*path).clone(), hit));
            } else {
                misses.push((idx, hash, *text));
            }
        }
    }
    if !misses.is_empty() {
        parse_misses_in_parallel(&items, &misses, &mut out);
    }
    out.into_iter()
        .enumerate()
        .map(|(idx, slot)| {
            slot.unwrap_or_else(|| (items[idx].0.clone(), Err("the parser panicked".to_string())))
        })
        .collect()
}

pub(super) struct PackageUnit {
    pub(super) unit: Unit,
    pub(super) manifest: CargoManifest,
    pub(super) package: String,
}

pub(super) struct Graph<'a> {
    pub(super) inventory: &'a BTreeSet<String>,
    pub(super) facts: BTreeMap<String, FileFacts>,
    pub(super) units: Vec<PackageUnit>,
    pub(super) crates: Vec<Krate>,
    pub(super) modules: Vec<Module>,
    pub(super) edges: BTreeSet<FileEdge>,
    pub(super) diagnostics: Vec<Diagnostic>,
    pub(super) external_imports: usize,
}

/// Build the code graph of the Rust sources and `Cargo.toml` manifests in
/// `sources`.
pub(crate) fn build_rust(
    inventory: &BTreeSet<String>,
    sources: &BTreeMap<String, String>,
) -> CodeGraph {
    let mut graph = Graph {
        inventory,
        facts: BTreeMap::new(),
        units: Vec::new(),
        crates: Vec::new(),
        modules: Vec::new(),
        edges: BTreeSet::new(),
        diagnostics: Vec::new(),
        external_imports: 0,
    };
    graph.read_sources(sources);
    graph.find_targets();
    graph.build_module_trees();
    graph.resolve_all();
    graph.finish(sources)
}

impl Graph<'_> {
    pub(super) fn read_sources(&mut self, sources: &BTreeMap<String, String>) {
        let mut workspace_packages: BTreeMap<String, String> = BTreeMap::new();
        for (path, text) in sources {
            if crate::is_cargo_manifest(path) {
                match manifest::read_cargo(text) {
                    Ok(manifest) => {
                        for dep in &manifest.workspace_dependencies {
                            workspace_packages.insert(dep.alias.clone(), dep.package.clone());
                        }
                        if let Some(package) = manifest.package.clone() {
                            self.units.push(PackageUnit {
                                unit: Unit {
                                    id: format!("cargo:{package}"),
                                    kind: UnitKind::CargoPackage,
                                    root: dir_of(path).to_string(),
                                    entry_files: Vec::new(),
                                    declared_units: Vec::new(),
                                },
                                manifest,
                                package,
                            });
                        }
                    }
                    Err(error) => self.diagnostics.push(diagnostic(
                        DiagnosticCode::ManifestUnsupported,
                        path,
                        (error.line > 0).then_some(error.line),
                        format!("not read, no unit made: {}", error.message),
                    )),
                }
            }
        }
        for (path, parsed) in parse_all(sources) {
            match parsed {
                Ok(facts) => {
                    if facts.token_fallback {
                        self.diagnostics.push(diagnostic(
                            DiagnosticCode::TokenFallback,
                            &path,
                            None,
                            "part of the file was read with a token walk (syn refused it, or it \
                             could not be cut to the token budget): only its a::b paths"
                                .to_string(),
                        ));
                    }
                    self.facts.insert(path, facts);
                }
                Err(error) => {
                    self.diagnostics
                        .push(diagnostic(DiagnosticCode::Unparsed, &path, None, error));
                }
            }
        }
        // Dependencies inherited from the workspace name its package.
        for unit in &mut self.units {
            for dep in &mut unit.manifest.dependencies {
                if dep.from_workspace
                    && let Some(package) = workspace_packages.get(&dep.alias)
                {
                    dep.package.clone_from(package);
                }
            }
        }
    }

    /// The Rust files directly in `<root>/<dir>/` (`x.rs`) and their
    /// `<root>/<dir>/<x>/main.rs`.
    pub(super) fn auto_targets(&self, root: &str, dir: &str) -> Vec<String> {
        let prefix = join(root, dir) + "/";
        self.facts
            .keys()
            .filter(|path| {
                path.strip_prefix(&prefix).is_some_and(|rest| {
                    (!rest.contains('/') && crate::is_rust_source(rest))
                        || rest
                            .strip_suffix("/main.rs")
                            .is_some_and(|name| !name.contains('/'))
                })
            })
            .cloned()
            .collect()
    }

    #[allow(clippy::too_many_lines)]
    pub(super) fn find_targets(&mut self) {
        let by_package: BTreeMap<String, usize> = self
            .units
            .iter()
            .enumerate()
            .map(|(index, unit)| (unit.package.clone(), index))
            .collect();
        let mut lib_of: BTreeMap<usize, usize> = BTreeMap::new();
        let mut lib_ident: BTreeMap<usize, String> = BTreeMap::new();
        for unit_index in 0..self.units.len() {
            let unit = &self.units[unit_index];
            let root = unit.unit.root.clone();
            let manifest = unit.manifest.clone();
            let mut roots: Vec<(String, Scope, bool)> = Vec::new();
            let explicit = |decl: &manifest::TargetDecl| decl.path.as_ref().map(|p| join(&root, p));

            let lib_path = manifest
                .lib
                .as_ref()
                .and_then(explicit)
                .unwrap_or_else(|| join(&root, "src/lib.rs"));
            if self.facts.contains_key(&lib_path) {
                roots.push((lib_path, Scope::Prod, true));
                lib_ident.insert(
                    unit_index,
                    manifest
                        .lib
                        .as_ref()
                        .and_then(|lib| lib.name.clone())
                        .unwrap_or_else(|| unit.package.replace('-', "_")),
                );
            }
            let mut bins: Vec<String> = manifest.bins.iter().filter_map(explicit).collect();
            for bin in manifest.bins.iter().filter(|bin| bin.path.is_none()) {
                if let Some(name) = &bin.name {
                    bins.push(join(&root, &format!("src/bin/{name}.rs")));
                    bins.push(join(&root, &format!("src/bin/{name}/main.rs")));
                }
            }
            bins.push(join(&root, "src/main.rs"));
            bins.extend(self.auto_targets(&root, "src/bin"));
            roots.extend(bins.into_iter().map(|path| (path, Scope::Prod, false)));
            for (decls, dir) in [
                (&manifest.tests, "tests"),
                (&manifest.examples, "examples"),
                (&manifest.benches, "benches"),
            ] {
                let mut paths: Vec<String> = decls.iter().filter_map(explicit).collect();
                paths.extend(self.auto_targets(&root, dir));
                roots.extend(paths.into_iter().map(|path| (path, Scope::Test, false)));
            }
            match &manifest.build {
                Some(Some(path)) => roots.push((join(&root, path), Scope::Build, false)),
                Some(None) => {}
                None => roots.push((join(&root, "build.rs"), Scope::Build, false)),
            }

            let mut seen = BTreeSet::new();
            for (path, scope, is_lib) in roots {
                if !self.facts.contains_key(&path) || !seen.insert(path.clone()) {
                    continue;
                }
                if is_lib {
                    lib_of.insert(unit_index, self.crates.len());
                }
                self.crates.push(Krate {
                    unit: unit_index,
                    root: path,
                    scope,
                    is_lib,
                    externs: BTreeMap::new(),
                    root_module: 0,
                });
            }
        }

        // Crate names: in-repo dependencies and the package's own library.
        // Only normal dependencies contribute to `Unit::declared_units` and
        // `Scope::Prod` crate externs; dev/build dependencies stay scoped to
        // test and build targets respectively.
        let mut declared: BTreeMap<usize, BTreeSet<String>> = BTreeMap::new();
        for krate in &mut self.crates {
            let unit = &self.units[krate.unit];
            for dep in &unit.manifest.dependencies {
                let Some(&target_unit) = by_package.get(&dep.package) else {
                    continue;
                };
                if target_unit == krate.unit {
                    continue;
                }
                if dep.kind == manifest::DepKind::Normal {
                    declared
                        .entry(krate.unit)
                        .or_default()
                        .insert(self.units[target_unit].unit.id.clone());
                }
                let dep_allowed = match krate.scope {
                    Scope::Prod => dep.kind == manifest::DepKind::Normal,
                    Scope::Test => {
                        matches!(dep.kind, manifest::DepKind::Normal | manifest::DepKind::Dev)
                    }
                    Scope::Build => {
                        matches!(
                            dep.kind,
                            manifest::DepKind::Normal | manifest::DepKind::Build
                        )
                    }
                };
                if dep_allowed && let Some(&lib) = lib_of.get(&target_unit) {
                    krate.externs.insert(dep.alias.replace('-', "_"), lib);
                }
            }
            if !krate.is_lib
                && let (Some(&lib), Some(ident)) =
                    (lib_of.get(&krate.unit), lib_ident.get(&krate.unit))
            {
                krate.externs.insert(ident.clone(), lib);
            }
        }
        for (index, unit) in self.units.iter_mut().enumerate() {
            unit.unit.declared_units = declared
                .remove(&index)
                .unwrap_or_default()
                .into_iter()
                .collect();
        }
    }

    pub(super) fn build_module_trees(&mut self) {
        for krate_index in 0..self.crates.len() {
            let root = self.crates[krate_index].root.clone();
            let root_module = self.modules.len();
            self.crates[krate_index].root_module = root_module;
            self.modules.push(Module {
                krate: krate_index,
                child_dir: dir_of(&root).to_string(),
                file: root,
                inline: Vec::new(),
                parent: None,
                children: BTreeMap::new(),
                test: false,
            });
            let mut seen: BTreeSet<(String, Vec<String>)> = BTreeSet::new();
            let mut queue = VecDeque::from([root_module]);
            while let Some(at) = queue.pop_front() {
                let module = self.modules[at].clone();
                if !seen.insert((module.file.clone(), module.inline.clone())) {
                    continue;
                }
                let decls = self
                    .module_facts(at)
                    .map(|facts| facts.mods.clone())
                    .unwrap_or_default();
                for decl in decls {
                    let (file, inline, child_dir) = if decl.inline.is_some() {
                        let mut inline = module.inline.clone();
                        inline.push(decl.name.clone());
                        (
                            module.file.clone(),
                            inline,
                            join(&module.child_dir, &decl.name),
                        )
                    } else if let Some(file) = self.mod_file(&module, &decl) {
                        let child_dir = if decl.path_attr.is_some() {
                            dir_of(&file).to_string()
                        } else {
                            join(&module.child_dir, &decl.name)
                        };
                        let target_is_test = decl.test || is_rust_test_file_name(&file);
                        let scope = self.scope_of(at, target_is_test);
                        if file != module.file {
                            self.edges.insert(FileEdge {
                                from: module.file.clone(),
                                to: file.clone(),
                                kind: EdgeKind::Mod,
                                scope,
                                line: decl.line,
                                via: None,
                                precision: Precision::Module,
                            });
                        }
                        (file, Vec::new(), child_dir)
                    } else {
                        self.diagnostics.push(diagnostic(
                            DiagnosticCode::Unresolved,
                            &module.file,
                            Some(decl.line),
                            format!("mod {}; names no file of the in-scope inventory", decl.name),
                        ));
                        continue;
                    };
                    let child_is_test = module.test || decl.test || is_rust_test_file_name(&file);
                    let child = self.modules.len();
                    self.modules.push(Module {
                        krate: krate_index,
                        file,
                        inline,
                        parent: Some(at),
                        children: BTreeMap::new(),
                        child_dir,
                        test: child_is_test,
                    });
                    self.modules[at].children.insert(decl.name.clone(), child);
                    queue.push_back(child);
                }
            }
        }
    }

    /// The file `mod name;` in `module` loads, if the inventory holds it.
    pub(super) fn mod_file(&self, module: &Module, decl: &rust::ModDecl) -> Option<String> {
        if let Some(path) = &decl.path_attr {
            let base = if module.inline.is_empty() {
                dir_of(&module.file)
            } else {
                module.child_dir.as_str()
            };
            return normalize(&join(base, path)).filter(|file| self.inventory.contains(file));
        }
        [
            join(&module.child_dir, &format!("{}.rs", decl.name)),
            join(&module.child_dir, &format!("{}/mod.rs", decl.name)),
        ]
        .into_iter()
        .find(|file| self.inventory.contains(file))
    }

    pub(super) fn module_facts(&self, module: usize) -> Option<&ModuleFacts> {
        let module = &self.modules[module];
        self.facts
            .get(&module.file)
            .and_then(|facts| facts.root.nested(&module.inline))
    }

    pub(super) fn scope_of(&self, module: usize, test: bool) -> Scope {
        let module = &self.modules[module];
        match self.crates[module.krate].scope {
            Scope::Prod if test || module.test => Scope::Test,
            scope => scope,
        }
    }

    pub(super) fn uses_of(&self, module: usize) -> &[UseEntry] {
        self.module_facts(module)
            .map_or(&[][..], |facts| facts.uses.as_slice())
    }

    /// Resolve `segments` as written in `at`. `skip` is the alias the
    /// reference itself introduces (`use serde;` does not name itself).
    pub(super) fn resolve(
        &self,
        at: usize,
        segments: &[String],
        leading_colon: bool,
        depth: u8,
        skip: Option<&str>,
    ) -> Lookup {
        self.resolve_in(at, segments, leading_colon, depth, skip, true)
    }

    /// [`Self::resolve`]; with `globs` false a first segment is not looked
    /// up through glob imports, which resolving a glob's own path needs
    /// (`use std::io::*;` would otherwise look `std` up through itself).
    pub(super) fn resolve_in(
        &self,
        at: usize,
        segments: &[String],
        leading_colon: bool,
        depth: u8,
        skip: Option<&str>,
        globs: bool,
    ) -> Lookup {
        let Some(first) = segments.first() else {
            return Lookup::External;
        };
        if depth > MAX_REEXPORT_DEPTH {
            return Lookup::TooDeep;
        }
        let krate = &self.crates[self.modules[at].krate];
        let root = |krate: usize| self.crates[krate].root_module;
        if leading_colon {
            return match krate.externs.get(first) {
                Some(&lib) => self.walk(root(lib), &segments[1..], depth, None),
                None => Lookup::External,
            };
        }
        match first.as_str() {
            "crate" | "$crate" => self.walk(krate.root_module, &segments[1..], depth, None),
            "self" => self.walk(at, &segments[1..], depth, None),
            "super" => self.walk(at, segments, depth, None),
            name => {
                if let Some(entry) = self
                    .uses_of(at)
                    .iter()
                    .find(|entry| entry.named() == Some(name) && skip != Some(name))
                {
                    let mut full = entry.segments.clone();
                    full.extend_from_slice(&segments[1..]);
                    return self.resolve_in(
                        at,
                        &full,
                        entry.leading_colon,
                        depth + 1,
                        Some(name),
                        globs,
                    );
                }
                if let Some(&child) = self.modules[at].children.get(name) {
                    return self.walk(child, &segments[1..], depth, None);
                }
                if let Some(&lib) = krate.externs.get(name) {
                    return self.walk(root(lib), &segments[1..], depth, None);
                }
                if self
                    .module_facts(at)
                    .is_some_and(|facts| facts.items.contains(name))
                {
                    // A local item: explicit names shadow glob imports.
                    return Lookup::Found(Hit::item(at, None));
                }
                if !globs {
                    return Lookup::External;
                }
                // A name a glob import of this module brings in
                // (`use super::*;`): a real declaration behind any glob
                // first, a macro mention only after none has one.
                let (globs, too_deep) = self.glob_modules(at, depth);
                if let Some(&glob) = globs.iter().find(|glob| self.provides(**glob, name, depth)) {
                    return self.walk(glob, segments, depth + 1, None);
                }
                if too_deep {
                    return Lookup::TooDeep;
                }
                if self.mentions(at, name) {
                    return Lookup::Found(Hit::macro_guess(at, None));
                }
                if let Some(&glob) = globs
                    .iter()
                    .find(|glob| self.reaches_mention(**glob, name, depth))
                {
                    return self.walk(glob, segments, depth + 1, None);
                }
                Lookup::External
            }
        }
    }

    /// Whether module `module` declares `name`: a child module, an item,
    /// or a named `use`. Macro mentions do not count.
    pub(super) fn declares(&self, module: usize, name: &str) -> bool {
        self.modules[module].children.contains_key(name)
            || self.module_facts(module).is_some_and(|facts| {
                facts.items.contains(name)
                    || facts.uses.iter().any(|entry| entry.named() == Some(name))
            })
    }

    /// Whether an item-level macro call of `module` mentions `name`.
    pub(super) fn mentions(&self, module: usize, name: &str) -> bool {
        self.module_facts(module)
            .is_some_and(|facts| facts.macro_items.contains(name))
    }

    /// The modules the glob imports of `module` bring in, in source order,
    /// and whether resolving one of them passed the re-export depth cap.
    pub(super) fn glob_modules(&self, module: usize, depth: u8) -> (Vec<usize>, bool) {
        let mut found = Vec::new();
        let mut too_deep = false;
        for entry in self.uses_of(module).iter().filter(|entry| entry.is_glob()) {
            match self.resolve_in(
                module,
                &entry.segments,
                entry.leading_colon,
                depth + 1,
                None,
                false,
            ) {
                Lookup::TooDeep => too_deep = true,
                Lookup::Found(hit) if !hit.kind.is_item() && hit.module != module => {
                    found.push(hit.module);
                }
                _ => {}
            }
        }
        (found, too_deep)
    }

    /// Whether `test` holds for `module` or for a module its glob imports
    /// reach, transitively (`pub use inner::*;` chains). Each module is
    /// visited once.
    pub(super) fn glob_reach(
        &self,
        module: usize,
        depth: u8,
        test: impl Fn(usize) -> bool,
    ) -> bool {
        let mut seen = BTreeSet::from([module]);
        let mut queue = vec![module];
        while let Some(next) = queue.pop() {
            if test(next) {
                return true;
            }
            for glob in self.glob_modules(next, depth).0 {
                if seen.insert(glob) {
                    queue.push(glob);
                }
            }
        }
        false
    }

    /// Whether `module`, or a module its globs reach, declares `name`.
    pub(super) fn provides(&self, module: usize, name: &str, depth: u8) -> bool {
        self.glob_reach(module, depth, |next| self.declares(next, name))
    }

    /// Whether `module`, or a module its globs reach, has a macro call that
    /// mentions `name`.
    pub(super) fn reaches_mention(&self, module: usize, name: &str, depth: u8) -> bool {
        self.glob_reach(module, depth, |next| self.mentions(next, name))
    }

    /// Follow `rest` from `start` down the module tree, through named and
    /// glob imports, to the file that declares the item (precision `item`)
    /// or the last module reached (precision `module`). Real declarations
    /// win everywhere: a module whose item-level macro call mentions the
    /// name (precision `macro`) is consulted only after this module's items,
    /// named imports and every glob import's declarations have none. Imports of any
    /// visibility are followed: code that compiles names a private import
    /// only from the importing module's descendants (`super::Flags`).
    pub(super) fn walk(
        &self,
        start: usize,
        rest: &[String],
        depth: u8,
        via: Option<String>,
    ) -> Lookup {
        let mut at = start;
        let mut leftover = false;
        for (index, segment) in rest.iter().enumerate() {
            match segment.as_str() {
                "self" => continue,
                "super" => {
                    let Some(parent) = self.modules[at].parent else {
                        return Lookup::Unresolved;
                    };
                    at = parent;
                    continue;
                }
                _ => {}
            }
            if let Some(&child) = self.modules[at].children.get(segment) {
                at = child;
                continue;
            }
            leftover = true;
            let Some(facts) = self.module_facts(at) else {
                break;
            };
            if facts.items.contains(segment) {
                return Lookup::Found(Hit::item(at, via));
            }
            let first_via = || via.clone().or_else(|| Some(self.modules[at].file.clone()));
            if let Some(entry) = facts
                .uses
                .iter()
                .find(|entry| entry.named() == Some(segment.as_str()))
            {
                return match self.resolve(
                    at,
                    &entry.segments,
                    entry.leading_colon,
                    depth + 1,
                    Some(segment),
                ) {
                    Lookup::Found(hit) if hit.kind.is_item() || index + 1 == rest.len() => {
                        Lookup::Found(Hit {
                            via: first_via(),
                            ..hit
                        })
                    }
                    Lookup::Found(hit) => {
                        self.walk(hit.module, &rest[index + 1..], depth + 1, first_via())
                    }
                    Lookup::TooDeep => Lookup::TooDeep,
                    // Imported from outside the repository: this file.
                    Lookup::External | Lookup::Unresolved => Lookup::Found(Hit::item(at, via)),
                };
            }
            let (globs, too_deep) = self.glob_modules(at, depth);
            if let Some(&glob) = globs
                .iter()
                .find(|glob| self.provides(**glob, segment, depth))
            {
                return self.walk(glob, &rest[index..], depth + 1, first_via());
            }
            if too_deep {
                return Lookup::TooDeep;
            }
            if facts.macro_items.contains(segment) {
                return Lookup::Found(Hit::macro_guess(at, via));
            }
            if let Some(&glob) = globs
                .iter()
                .find(|glob| self.reaches_mention(**glob, segment, depth))
            {
                return self.walk(glob, &rest[index..], depth + 1, first_via());
            }
            break;
        }
        Lookup::Found(Hit {
            module: at,
            kind: if leftover {
                HitKind::Leftover
            } else {
                HitKind::Module
            },
            via,
        })
    }

    pub(super) fn add_edge(
        &mut self,
        from: &str,
        hit: &Hit,
        kind: EdgeKind,
        scope: Scope,
        line: u32,
    ) {
        let to = &self.modules[hit.module].file;
        if to == from {
            return;
        }
        self.edges.insert(FileEdge {
            from: from.to_string(),
            to: to.clone(),
            kind,
            scope,
            line,
            via: hit.via.clone().filter(|via| via != to),
            precision: match hit.kind {
                HitKind::MacroGuess => Precision::Macro,
                HitKind::Item => Precision::Item,
                HitKind::Module | HitKind::Leftover => Precision::Module,
            },
        });
    }

    pub(super) fn too_deep(&mut self, file: &str, line: u32, written: &str) {
        self.diagnostics.push(diagnostic(
            DiagnosticCode::ReexportTooDeep,
            file,
            Some(line),
            format!(
                "{written} passes through more than {MAX_REEXPORT_DEPTH} re-exports; no edge is \
                 claimed"
            ),
        ));
    }

    pub(super) fn resolve_all(&mut self) {
        for at in 0..self.modules.len() {
            let Some(facts) = self.module_facts(at).cloned() else {
                continue;
            };
            let file = self.modules[at].file.clone();
            for entry in &facts.uses {
                let kind = if entry.is_public() {
                    EdgeKind::Reexport
                } else {
                    EdgeKind::Use
                };
                let scope = self.scope_of(at, entry.test);
                let written = entry.segments.join("::");
                match self.resolve(at, &entry.segments, entry.leading_colon, 0, entry.named()) {
                    Lookup::Found(hit) => {
                        if hit.kind == HitKind::Leftover && !entry.is_glob() {
                            self.diagnostics.push(diagnostic(
                                DiagnosticCode::UnresolvedItem,
                                &file,
                                Some(entry.line),
                                format!(
                                    "use {written}: {} declares no such item, not even through an \
                                     item-level macro call; the edge stops at that module",
                                    self.modules[hit.module].file
                                ),
                            ));
                        }
                        self.add_edge(&file, &hit, kind, scope, entry.line);
                        // A re-exported name the module also uses itself is
                        // a real dependency besides the structural re-export.
                        if let (true, Some(name)) = (entry.is_public(), entry.named())
                            && let Some(&(line, test)) = facts.local_refs.get(name)
                        {
                            let scope = self.scope_of(at, test);
                            self.add_edge(&file, &hit, EdgeKind::Use, scope, line);
                        }
                    }
                    Lookup::External => self.external_imports += 1,
                    Lookup::Unresolved => self.diagnostics.push(diagnostic(
                        DiagnosticCode::Unresolved,
                        &file,
                        Some(entry.line),
                        format!("use {written} resolves to nothing"),
                    )),
                    Lookup::TooDeep => self.too_deep(&file, entry.line, &written),
                }
            }
            for path in &facts.paths {
                let scope = self.scope_of(at, path.test);
                match self.resolve(at, &path.segments, path.leading_colon, 0, None) {
                    Lookup::Found(hit) => {
                        self.add_edge(&file, &hit, EdgeKind::Path, scope, path.line);
                    }
                    Lookup::TooDeep => self.too_deep(&file, path.line, &path.segments.join("::")),
                    Lookup::External | Lookup::Unresolved => {}
                }
            }
            for include in &facts.includes {
                let scope = self.scope_of(at, include.test);
                let base = if include.from_manifest_dir {
                    self.units[self.crates[self.modules[at].krate].unit]
                        .unit
                        .root
                        .clone()
                } else {
                    dir_of(&file).to_string()
                };
                match normalize(&join(&base, &include.path)) {
                    Some(target) if self.inventory.contains(&target) => {
                        if target != file {
                            self.edges.insert(FileEdge {
                                from: file.clone(),
                                to: target,
                                kind: EdgeKind::Include,
                                scope,
                                line: include.line,
                                via: None,
                                precision: Precision::Item,
                            });
                        }
                    }
                    _ => self.diagnostics.push(diagnostic(
                        DiagnosticCode::Unresolved,
                        &file,
                        Some(include.line),
                        format!(
                            "include of {} names no file of the in-scope inventory",
                            include.path
                        ),
                    )),
                }
            }
        }
    }

    pub(super) fn unit_of(&self, path: &str) -> Option<usize> {
        self.units
            .iter()
            .enumerate()
            .filter(|(_, unit)| {
                unit.unit.root.is_empty() || path.starts_with(&format!("{}/", unit.unit.root))
            })
            .max_by_key(|(_, unit)| unit.unit.root.len())
            .map(|(index, _)| index)
    }

    pub(super) fn finish(mut self, sources: &BTreeMap<String, String>) -> CodeGraph {
        let mut contexts: BTreeMap<&str, Vec<Scope>> = BTreeMap::new();
        for at in 0..self.modules.len() {
            let scope = self.scope_of(at, false);
            contexts
                .entry(self.modules[at].file.as_str())
                .or_default()
                .push(scope);
        }
        let entries: BTreeSet<&str> = self.crates.iter().map(|k| k.root.as_str()).collect();
        let mut files = BTreeMap::new();
        let mut orphans = Vec::new();
        for path in sources.keys().filter(|path| crate::is_rust_source(path)) {
            let unit = self.unit_of(path);
            let unit_root = unit.map_or("", |unit| self.units[unit].unit.root.as_str());
            let relative = path.strip_prefix(&format!("{unit_root}/")).unwrap_or(path);
            let scopes = contexts.get(path.as_str());
            let test_dir = ["tests/", "benches/", "examples/"]
                .iter()
                .any(|dir| relative.starts_with(dir));
            let only_test = scopes.is_some_and(|scopes| scopes.iter().all(|s| *s == Scope::Test));
            // An unparsed file is already listed as such, not as an orphan.
            if unit.is_some() && scopes.is_none() && self.facts.contains_key(path) {
                orphans.push(path.clone());
            }
            files.insert(
                path.clone(),
                FileInfo {
                    language: Language::Rust,
                    unit: unit.map(|unit| self.units[unit].unit.id.clone()),
                    class: if test_dir || only_test || is_rust_test_file_name(path) {
                        FileClass::Test
                    } else {
                        FileClass::Source
                    },
                    is_entry: entries.contains(path.as_str()),
                    in_module_tree: scopes.is_some(),
                    parsed: self.facts.contains_key(path),
                },
            );
        }
        for path in orphans {
            self.diagnostics.push(diagnostic(
                DiagnosticCode::OrphanSource,
                &path,
                None,
                "no module tree of its unit reaches it: the compiler never sees it".to_string(),
            ));
        }
        for krate in &self.crates {
            if krate.scope == Scope::Prod {
                self.units[krate.unit]
                    .unit
                    .entry_files
                    .push(krate.root.clone());
            }
        }
        let units: Vec<Unit> = self
            .units
            .into_iter()
            .map(|mut unit| {
                unit.unit.entry_files.sort();
                unit.unit.entry_files.dedup();
                unit.unit
            })
            .collect();
        finish_graph(
            units,
            self.edges,
            files,
            self.diagnostics,
            self.external_imports,
        )
    }
}
