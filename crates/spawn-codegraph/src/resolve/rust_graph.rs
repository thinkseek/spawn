use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use spawn_core::feature_deps::{
    CodeGraph, Diagnostic, DiagnosticCode, EdgeKind, FileClass, FileEdge, FileInfo, Language,
    Precision, Scope, Unit, UnitKind,
};

use crate::manifest::{self, CargoManifest};
use crate::rust::{self, FileFacts, ModuleFacts, UseEntry};

use super::MAX_REEXPORT_DEPTH;
use super::graph::{diagnostic, finish as finish_graph, manifest_unread};
use super::paths::{dir_of, join, normalize};

const PARSE_STACK_BYTES: usize = 64 * 1024 * 1024;
const MAX_RUST_PARSE_CACHE: usize = 2048;
const MAX_RUST_PARSE_CACHE_BYTES: usize = 32 * 1024 * 1024;

type ParseResult = Result<FileFacts, String>;

fn is_rust_test_file_name(path: &str) -> bool {
    let name = crate::file_name(path);
    name == "tests.rs"
        || name.ends_with("_test.rs")
        || name.ends_with("_tests.rs")
        || path
            .split('/')
            .any(|seg| matches!(seg, "tests" | "benches" | "examples"))
}

struct Krate {
    unit: usize,
    root: String,
    scope: Scope,
    is_lib: bool,
    externs: BTreeMap<String, usize>,
    test_externs: BTreeMap<String, usize>,
    root_module: usize,
}

#[derive(Clone)]
struct Module {
    krate: usize,
    file: String,
    inline: Vec<String>,
    parent: Option<usize>,
    children: BTreeMap<String, usize>,
    child_dir: String,
    test: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HitKind {
    Module,
    Leftover,
    Item,
    MacroGuess,
}

impl HitKind {
    const fn is_item(self) -> bool {
        matches!(self, Self::Item | Self::MacroGuess)
    }
}

struct Hit {
    module: usize,
    kind: HitKind,
    via: Option<String>,
}

enum Lookup {
    Found(Hit),
    External,
    Unresolved,
    TooDeep,
}

#[derive(Default)]
struct RustParseCache {
    buckets: HashMap<u64, Vec<(Arc<str>, ParseResult)>>,
    entries: usize,
    bytes: usize,
}

fn rust_parse_cache() -> &'static Mutex<RustParseCache> {
    static CACHE: OnceLock<Mutex<RustParseCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(RustParseCache::default()))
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
    let workers = std::thread::available_parallelism()
        .map_or(4, std::num::NonZeroUsize::get)
        .clamp(1, 8)
        .min(misses.len());
    let next_idx = std::sync::atomic::AtomicUsize::new(0);
    let per_worker: Vec<Vec<(usize, u64, ParseResult)>> = std::thread::scope(|scope| {
        (0..workers)
            .filter_map(|id| {
                std::thread::Builder::new()
                    .name(format!("codegraph-parse-{id}"))
                    .stack_size(PARSE_STACK_BYTES)
                    .spawn_scoped(scope, || {
                        let mut local = Vec::new();
                        while let Some(&(orig_idx, hash, text)) =
                            misses.get(next_idx.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
                        {
                            let facts = std::panic::catch_unwind(|| rust::parse(text))
                                .unwrap_or_else(|_| {
                                    Err("the parser panicked on this file".to_string())
                                });
                            local.push((orig_idx, hash, facts));
                        }
                        local
                    })
                    .ok()
            })
            .collect::<Vec<_>>()
            .into_iter()
            .filter_map(|h| h.join().ok())
            .collect()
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
    let parsed: Vec<_> = per_worker.into_iter().flatten().collect();
    {
        let mut cache = rust_parse_cache()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for (orig_idx, hash, facts) in &parsed {
            if facts.is_err() {
                continue;
            }
            let text = items[*orig_idx].1.as_str();
            if cache
                .buckets
                .get(hash)
                .is_some_and(|b| b.iter().any(|(c, _)| c.as_ref() == text))
            {
                continue;
            }
            if cache.entries >= MAX_RUST_PARSE_CACHE
                || cache.bytes + text.len() > MAX_RUST_PARSE_CACHE_BYTES
            {
                cache.buckets.clear();
                cache.entries = 0;
                cache.bytes = 0;
            }
            cache
                .buckets
                .entry(*hash)
                .or_default()
                .push((Arc::from(text), facts.clone()));
            cache.entries += 1;
            cache.bytes += text.len();
        }
    }
    for (orig_idx, _, facts) in parsed {
        out[orig_idx] = Some((items[orig_idx].0.clone(), facts));
    }
}

fn parse_all(sources: &BTreeMap<String, String>) -> Vec<(String, ParseResult)> {
    let items: Vec<(&String, &String)> = sources
        .iter()
        .filter(|(p, _)| crate::is_rust_source(p))
        .collect();
    if items.is_empty() {
        return Vec::new();
    }
    let (mut out, mut misses) = (vec![None; items.len()], Vec::new());
    {
        let cache = rust_parse_cache()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for (idx, (path, text)) in items.iter().enumerate() {
            let hash = source_text_hash(text);
            if let Some(hit) = cache
                .buckets
                .get(&hash)
                .and_then(|b| b.iter().find(|(c, _)| c.as_ref() == text.as_str()))
            {
                out[idx] = Some(((*path).clone(), hit.1.clone()));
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
        .map(|(i, slot)| {
            slot.unwrap_or_else(|| (items[i].0.clone(), Err("the parser panicked".to_string())))
        })
        .collect()
}

struct PackageUnit {
    unit: Unit,
    manifest: CargoManifest,
    package: String,
}

struct Graph<'a> {
    inventory: &'a BTreeSet<String>,
    facts: BTreeMap<String, FileFacts>,
    units: Vec<PackageUnit>,
    crates: Vec<Krate>,
    modules: Vec<Module>,
    edges: BTreeSet<FileEdge>,
    diagnostics: Vec<Diagnostic>,
    external_imports: usize,
}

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
    fn read_sources(&mut self, sources: &BTreeMap<String, String>) {
        let mut workspace_packages: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
        for (path, text) in sources.iter().filter(|(p, _)| crate::is_cargo_manifest(p)) {
            match manifest::read_cargo(text) {
                Ok(manifest) => {
                    if !manifest.workspace_dependencies.is_empty() {
                        let root = dir_of(path).to_string();
                        let deps = workspace_packages.entry(root).or_default();
                        for dep in &manifest.workspace_dependencies {
                            deps.insert(dep.alias.clone(), dep.package.clone());
                        }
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
                Err(error) => self.diagnostics.push(manifest_unread(path, &error)),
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
        for unit in &mut self.units {
            let mut at = unit.unit.root.as_str();
            let workspace = loop {
                if let Some(deps) = workspace_packages.get(at) {
                    break Some(deps);
                }
                if at.is_empty() {
                    break None;
                }
                at = dir_of(at);
            };
            let Some(workspace) = workspace else {
                continue;
            };
            for dep in &mut unit.manifest.dependencies {
                if dep.from_workspace
                    && let Some(package) = workspace.get(&dep.alias)
                {
                    dep.package.clone_from(package);
                }
            }
        }
    }

    fn auto_targets(&self, root: &str, dir: &str) -> Vec<String> {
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

    fn collect_unit_targets(
        &mut self,
        unit_index: usize,
        lib_of: &mut BTreeMap<usize, usize>,
        lib_ident: &mut BTreeMap<usize, String>,
    ) {
        let unit = &self.units[unit_index];
        let (root, manifest) = (unit.unit.root.clone(), unit.manifest.clone());
        let explicit = |d: &manifest::TargetDecl| d.path.as_ref().map(|p| join(&root, p));
        let mut roots = Vec::new();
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
                    .and_then(|l| l.name.clone())
                    .unwrap_or_else(|| unit.package.replace('-', "_")),
            );
        }
        let mut bins: Vec<String> = manifest.bins.iter().filter_map(explicit).collect();
        for bin in manifest.bins.iter().filter(|b| b.path.is_none()) {
            if let Some(name) = &bin.name {
                bins.push(join(&root, &format!("src/bin/{name}.rs")));
                bins.push(join(&root, &format!("src/bin/{name}/main.rs")));
            }
        }
        bins.push(join(&root, "src/main.rs"));
        bins.extend(self.auto_targets(&root, "src/bin"));
        roots.extend(bins.into_iter().map(|p| (p, Scope::Prod, false)));
        for (decls, dir) in [
            (&manifest.tests, "tests"),
            (&manifest.examples, "examples"),
            (&manifest.benches, "benches"),
        ] {
            roots.extend(
                decls
                    .iter()
                    .filter_map(explicit)
                    .chain(self.auto_targets(&root, dir))
                    .map(|p| (p, Scope::Test, false)),
            );
        }
        match &manifest.build {
            Some(Some(path)) => roots.push((join(&root, path), Scope::Build, false)),
            Some(None) => {}
            None => roots.push((join(&root, "build.rs"), Scope::Build, false)),
        }
        let mut seen = BTreeSet::new();
        for (path, scope, is_lib) in roots {
            if self.facts.contains_key(&path) && seen.insert(path.clone()) {
                if is_lib {
                    lib_of.insert(unit_index, self.crates.len());
                }
                self.crates.push(Krate {
                    unit: unit_index,
                    root: path,
                    scope,
                    is_lib,
                    externs: BTreeMap::new(),
                    test_externs: BTreeMap::new(),
                    root_module: 0,
                });
            }
        }
    }

    fn find_targets(&mut self) {
        let by_package: BTreeMap<String, usize> = self
            .units
            .iter()
            .enumerate()
            .map(|(i, u)| (u.package.clone(), i))
            .collect();
        let (mut lib_of, mut lib_ident) = (BTreeMap::new(), BTreeMap::new());
        for unit_index in 0..self.units.len() {
            self.collect_unit_targets(unit_index, &mut lib_of, &mut lib_ident);
        }
        let mut declared: BTreeMap<usize, BTreeSet<String>> = BTreeMap::new();
        for krate in &mut self.crates {
            for dep in &self.units[krate.unit].manifest.dependencies {
                let Some(&target_unit) = by_package.get(&dep.package).filter(|&&t| t != krate.unit)
                else {
                    continue;
                };
                if dep.kind == manifest::DepKind::Normal {
                    declared
                        .entry(krate.unit)
                        .or_default()
                        .insert(self.units[target_unit].unit.id.clone());
                }
                let allowed = match krate.scope {
                    Scope::Prod => dep.kind == manifest::DepKind::Normal,
                    Scope::Test => {
                        matches!(dep.kind, manifest::DepKind::Normal | manifest::DepKind::Dev)
                    }
                    Scope::Build => matches!(
                        dep.kind,
                        manifest::DepKind::Normal | manifest::DepKind::Build
                    ),
                };
                if allowed && let Some(&lib) = lib_of.get(&target_unit) {
                    krate.externs.insert(dep.alias.replace('-', "_"), lib);
                }
                let test_allowed = match krate.scope {
                    Scope::Prod => {
                        matches!(dep.kind, manifest::DepKind::Normal | manifest::DepKind::Dev)
                    }
                    _ => allowed,
                };
                if test_allowed && let Some(&lib) = lib_of.get(&target_unit) {
                    krate.test_externs.insert(dep.alias.replace('-', "_"), lib);
                }
            }
            if !krate.is_lib
                && let (Some(&lib), Some(ident)) =
                    (lib_of.get(&krate.unit), lib_ident.get(&krate.unit))
            {
                krate.externs.insert(ident.clone(), lib);
                krate.test_externs.insert(ident.clone(), lib);
            }
        }
        for (i, unit) in self.units.iter_mut().enumerate() {
            unit.unit.declared_units = declared
                .remove(&i)
                .unwrap_or_default()
                .into_iter()
                .collect();
        }
    }

    fn build_module_trees(&mut self) {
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
            let (mut seen, mut queue) = (BTreeSet::new(), VecDeque::from([root_module]));
            while let Some(at) = queue.pop_front() {
                let module = self.modules[at].clone();
                if !seen.insert((module.file.clone(), module.inline.clone())) {
                    continue;
                }
                let decls = self
                    .module_facts(at)
                    .map(|f| f.mods.clone())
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
                        let scope = self.scope_of(at, decl.test || is_rust_test_file_name(&file));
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
                    let child = self.modules.len();
                    let child_is_test = module.test || decl.test || is_rust_test_file_name(&file);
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

    fn mod_file(&self, module: &Module, decl: &rust::ModDecl) -> Option<String> {
        if let Some(path) = &decl.path_attr {
            let base = if module.inline.is_empty() {
                dir_of(&module.file)
            } else {
                module.child_dir.as_str()
            };
            return normalize(&join(base, path)).filter(|f| self.inventory.contains(f));
        }
        [
            join(&module.child_dir, &format!("{}.rs", decl.name)),
            join(&module.child_dir, &format!("{}/mod.rs", decl.name)),
        ]
        .into_iter()
        .find(|f| self.inventory.contains(f))
    }

    fn module_facts(&self, module: usize) -> Option<&ModuleFacts> {
        let m = &self.modules[module];
        self.facts
            .get(&m.file)
            .and_then(|f| f.root.nested(&m.inline))
    }

    fn scope_of(&self, module: usize, test: bool) -> Scope {
        let m = &self.modules[module];
        match self.crates[m.krate].scope {
            Scope::Prod if test || m.test => Scope::Test,
            scope => scope,
        }
    }

    fn uses_of(&self, module: usize) -> &[UseEntry] {
        self.module_facts(module).map_or(&[], |f| f.uses.as_slice())
    }

    fn externs_for(&self, at: usize) -> &BTreeMap<String, usize> {
        let krate = &self.crates[self.modules[at].krate];
        if self.modules[at].test && krate.scope == Scope::Prod {
            &krate.test_externs
        } else {
            &krate.externs
        }
    }

    fn resolve(
        &self,
        at: usize,
        segments: &[String],
        leading_colon: bool,
        depth: u8,
        skip: Option<&str>,
    ) -> Lookup {
        self.resolve_in(at, segments, leading_colon, depth, skip, true)
    }

    fn resolve_glob_or_macro(
        &self,
        at: usize,
        name: &str,
        tail: &[String],
        depth: u8,
        self_via: Option<String>,
        glob_via: impl FnOnce() -> Option<String>,
    ) -> Option<Lookup> {
        let (globs, too_deep) = self.glob_modules(at, depth);
        if let Some(&g) = globs
            .iter()
            .find(|&&g| self.glob_reach(g, depth, |m| self.declares(m, name)))
        {
            return Some(self.walk(g, tail, depth + 1, glob_via()));
        }
        if too_deep {
            return Some(Lookup::TooDeep);
        }
        if self.mentions(at, name) {
            return Some(Lookup::Found(Hit {
                module: at,
                kind: HitKind::MacroGuess,
                via: self_via,
            }));
        }
        globs
            .iter()
            .find(|&&g| self.glob_reach(g, depth, |m| self.mentions(m, name)))
            .map(|&g| self.walk(g, tail, depth + 1, glob_via()))
    }

    fn resolve_in(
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
        let externs = self.externs_for(at);
        if leading_colon {
            return externs.get(first).map_or(Lookup::External, |&lib| {
                self.walk(self.crates[lib].root_module, &segments[1..], depth, None)
            });
        }
        match first.as_str() {
            "crate" | "$crate" => self.walk(krate.root_module, &segments[1..], depth, None),
            "self" => self.walk(at, &segments[1..], depth, None),
            "super" => self.walk(at, segments, depth, None),
            name => {
                if let Some(entry) = self
                    .uses_of(at)
                    .iter()
                    .find(|e| e.named() == Some(name) && skip != Some(name))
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
                if let Some(&lib) = externs.get(name) {
                    return self.walk(self.crates[lib].root_module, &segments[1..], depth, None);
                }
                if self
                    .module_facts(at)
                    .is_some_and(|f| f.items.contains(name))
                {
                    return Lookup::Found(Hit {
                        module: at,
                        kind: HitKind::Item,
                        via: None,
                    });
                }
                if !globs {
                    return Lookup::External;
                }
                self.resolve_glob_or_macro(at, name, segments, depth, None, || None)
                    .unwrap_or(Lookup::External)
            }
        }
    }

    fn declares(&self, module: usize, name: &str) -> bool {
        self.modules[module].children.contains_key(name)
            || self.module_facts(module).is_some_and(|f| {
                f.items.contains(name) || f.uses.iter().any(|e| e.named() == Some(name))
            })
    }

    fn mentions(&self, module: usize, name: &str) -> bool {
        self.module_facts(module)
            .is_some_and(|f| f.macro_items.contains(name))
    }

    fn glob_modules(&self, module: usize, depth: u8) -> (Vec<usize>, bool) {
        let (mut found, mut too_deep) = (Vec::new(), false);
        for entry in self.uses_of(module).iter().filter(|e| e.is_glob()) {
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

    fn glob_reach(&self, module: usize, depth: u8, test: impl Fn(usize) -> bool) -> bool {
        let (mut seen, mut queue) = (BTreeSet::from([module]), vec![module]);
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

    fn walk(&self, start: usize, rest: &[String], depth: u8, via: Option<String>) -> Lookup {
        let (mut at, mut leftover) = (start, false);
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
                return Lookup::Found(Hit {
                    module: at,
                    kind: HitKind::Item,
                    via,
                });
            }
            let first_via = || via.clone().or_else(|| Some(self.modules[at].file.clone()));
            if let Some(entry) = facts
                .uses
                .iter()
                .find(|e| e.named() == Some(segment.as_str()))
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
                    Lookup::External | Lookup::Unresolved => Lookup::Found(Hit {
                        module: at,
                        kind: HitKind::Item,
                        via,
                    }),
                };
            }
            if let Some(found) = self.resolve_glob_or_macro(
                at,
                segment,
                &rest[index..],
                depth,
                via.clone(),
                first_via,
            ) {
                return found;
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

    fn add_edge(&mut self, from: &str, hit: &Hit, kind: EdgeKind, scope: Scope, line: u32) {
        let to = &self.modules[hit.module].file;
        if to != from {
            self.edges.insert(FileEdge {
                from: from.to_string(),
                to: to.clone(),
                kind,
                scope,
                line,
                via: hit.via.clone().filter(|v| v != to),
                precision: match hit.kind {
                    HitKind::MacroGuess => Precision::Macro,
                    HitKind::Item => Precision::Item,
                    HitKind::Module | HitKind::Leftover => Precision::Module,
                },
            });
        }
    }

    fn too_deep(&mut self, file: &str, line: u32, written: &str) {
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

    fn resolve_all(&mut self) {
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
                        if let (true, Some(name)) = (entry.is_public(), entry.named())
                            && let Some(&(line, test)) = facts.local_refs.get(name)
                        {
                            let s = self.scope_of(at, test);
                            self.add_edge(&file, &hit, EdgeKind::Use, s, line);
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
                        .as_str()
                } else {
                    dir_of(&file)
                };
                match normalize(&join(base, &include.path)) {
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

    fn unit_of(&self, path: &str) -> Option<usize> {
        self.units
            .iter()
            .enumerate()
            .filter(|(_, u)| {
                u.unit.root.is_empty() || path.starts_with(&format!("{}/", u.unit.root))
            })
            .max_by_key(|(_, u)| u.unit.root.len())
            .map(|(i, _)| i)
    }

    fn finish(mut self, sources: &BTreeMap<String, String>) -> CodeGraph {
        let mut contexts: BTreeMap<&str, Vec<Scope>> = BTreeMap::new();
        for at in 0..self.modules.len() {
            let scope = self.scope_of(at, false);
            contexts
                .entry(self.modules[at].file.as_str())
                .or_default()
                .push(scope);
        }
        let (mut files, mut orphans) = (BTreeMap::new(), Vec::new());
        for path in sources.keys().filter(|p| crate::is_rust_source(p)) {
            let unit = self.unit_of(path);
            let unit_root = unit.map_or("", |u| self.units[u].unit.root.as_str());
            let relative = path.strip_prefix(&format!("{unit_root}/")).unwrap_or(path);
            let scopes = contexts.get(path.as_str());
            let test_dir = ["tests/", "benches/", "examples/"]
                .iter()
                .any(|d| relative.starts_with(d));
            let only_test = scopes.is_some_and(|s| s.iter().all(|&sc| sc == Scope::Test));
            if unit.is_some() && scopes.is_none() && self.facts.contains_key(path) {
                orphans.push(path.clone());
            }
            files.insert(
                path.clone(),
                FileInfo {
                    language: Language::Rust,
                    unit: unit.map(|u| self.units[u].unit.id.clone()),
                    class: if test_dir || only_test || is_rust_test_file_name(path) {
                        FileClass::Test
                    } else {
                        FileClass::Source
                    },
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
            .map(|mut u| {
                u.unit.entry_files.sort();
                u.unit.entry_files.dedup();
                u.unit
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
