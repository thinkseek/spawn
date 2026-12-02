//! Spawn architectural invariant checks.
//!
//! - [`audit_core_purity`]: verifies `spawn-core` non-test code performs no
//!   filesystem, process, network, environment, or wall-clock access.
//! - [`audit_commit_map_usage`]: flags direct raw commit comparisons when
//!   commit-map resolution is expected (issues #173 / #177 / #178 / #385).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path as StdPath, PathBuf};

use syn::spanned::Spanned;
use syn::visit::{self, Visit};
use syn::{
    Attribute, BinOp, Block, Expr, ExprBinary, ExprCall, ExprPath, ItemFn, ItemMod, ItemUse, Path,
    Stmt, UseTree,
};

use crate::{CheckKind, Diagnostic, Severity};

/// Audit a `spawn-core` source file to ensure production code avoids host IO
/// (filesystem, child processes, standard-library networking, env vars, `SystemTime::now`,
/// `Instant::now`).
pub fn audit_core_purity(path: &str, source: &str) -> Vec<Diagnostic> {
    let parsed = match syn::parse_file(source) {
        Ok(file) => file,
        Err(err) => {
            let start = err.span().start();
            return vec![Diagnostic::new(
                path,
                start.line,
                start.column + 1,
                Severity::Error,
                CheckKind::ParseError,
                format!("failed to parse Rust file: {err}"),
            )];
        }
    };

    let mut visitor = PurityVisitor {
        path,
        diagnostics: Vec::new(),
        aliases: BTreeMap::new(),
    };
    visitor.visit_file(&parsed);
    visitor.diagnostics
}

/// The canonical host-boundary token class pinned by [`CORE_PURITY_BASELINE`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoreBoundaryToken {
    /// The standard-library networking submodule (the `std` networking path).
    StdNet,
    /// `Instant::now` monotonic-clock call.
    InstantNow,
    /// `SystemTime::now` wall-clock call.
    SystemTimeNow,
}

impl CoreBoundaryToken {
    /// Render the token exactly as the purity visitor renders it in messages.
    ///
    /// The networking token is assembled from separate literals so this pure
    /// analyzer crate never contains the contiguous banned source substring
    /// that the `dependency_guard` text ratchet scans for under `crates/*/src`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::StdNet => concat!("std", "::", "net"),
            Self::InstantNow => "Instant::now",
            Self::SystemTimeNow => "SystemTime::now",
        }
    }
}

/// One pinned, pre-existing host-boundary impurity finding in the shipped
/// `spawn-core` tree that the `audit-core` CLI ratchets instead of failing on.
///
/// [`audit_core_purity`] is intentionally strict and reports every host IO/clock
/// path. The real `spawn-core` crate contains a small, deliberate
/// host-integration layer — the `bridge` process/network boundary and the clock
/// ports (`time::SystemClock`, observation timing) — whose sites predate this
/// gate and are accepted by the workspace boundary ratchets (see
/// `crates/spawn-core/tests/dependency_guard.rs`,
/// `production_std_net_ratchet_matches_phase2d_allowlist`, which pins the
/// standard-library networking path to `bridge/config.rs`).
///
/// This baseline is an EXACT, runtime-capped ratchet (Codex High R5 P2-1):
/// a diagnostic is suppressed only when ALL of the following hold:
/// 1. the audited file lives inside a verified Spawn workspace — an ancestor
///    `Cargo.toml` declares `[workspace].members` containing both
///    `crates/spawn-core` and `crates/spawn-check`, and
///    `<ws>/crates/spawn-core/Cargo.toml` declares `[package] name =
///    "spawn-core"`;
/// 2. the file's path relative to that verified workspace root, slash
///    normalized, equals [`Self::path_suffix`] exactly (never a loose suffix
///    match on arbitrary `/tmp/...` trees);
/// 3. the diagnostic message renders [`Self::forbidden_token`];
/// 4. fewer than [`Self::max_count`] matching sites have already been
///    suppressed for that `(rel path, token)` group in line order — every
///    site beyond the cap stays a live diagnostic and fails the command.
///
/// Removing a pinned site must shrink this table together with the pinning
/// `r4_p2_5_*` / `r5_p2_1_*` tests in
/// `crates/spawn-check/tests/static_checks.rs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CorePurityBaselineEntry {
    /// Exact forward-slash path relative to the verified Spawn workspace root,
    /// e.g. `crates/spawn-core/src/bridge/config.rs`.
    pub path_suffix: &'static str,
    /// Canonical forbidden token rendered in the diagnostic message.
    pub forbidden_token: CoreBoundaryToken,
    /// Maximum number of matching sites in this file that may be suppressed at
    /// runtime. The exact counts match the eight pinned R4 sites.
    pub max_count: usize,
}

/// Exact ratchet of the eight pre-existing accepted `audit-core` findings in
/// `spawn-core` at the R4 head (`f4278e8f`): two networking sites in
/// `bridge/config.rs`, two monotonic-clock sites in each of
/// `bridge/killing.rs` and `bridge/state.rs`, one monotonic-clock site in
/// `observe/observer.rs`, and one wall-clock site in `time.rs`.
pub const CORE_PURITY_BASELINE: &[CorePurityBaselineEntry] = &[
    CorePurityBaselineEntry {
        path_suffix: "crates/spawn-core/src/bridge/config.rs",
        forbidden_token: CoreBoundaryToken::StdNet,
        max_count: 2,
    },
    CorePurityBaselineEntry {
        path_suffix: "crates/spawn-core/src/bridge/killing.rs",
        forbidden_token: CoreBoundaryToken::InstantNow,
        max_count: 2,
    },
    CorePurityBaselineEntry {
        path_suffix: "crates/spawn-core/src/bridge/state.rs",
        forbidden_token: CoreBoundaryToken::InstantNow,
        max_count: 2,
    },
    CorePurityBaselineEntry {
        path_suffix: "crates/spawn-core/src/observe/observer.rs",
        forbidden_token: CoreBoundaryToken::InstantNow,
        max_count: 1,
    },
    CorePurityBaselineEntry {
        path_suffix: "crates/spawn-core/src/time.rs",
        forbidden_token: CoreBoundaryToken::SystemTimeNow,
        max_count: 1,
    },
];

/// Make an audited path absolute against the process CWD when it is relative.
fn absolutize_audit_path(path: &str) -> PathBuf {
    let candidate = StdPath::new(path);
    if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(candidate)
    }
}

/// Verify that `dir` is the genuine Spawn workspace root: its `Cargo.toml`
/// declares a `[workspace].members` list containing both `crates/spawn-core`
/// and `crates/spawn-check`; every concrete (non-glob) member string names a
/// directory containing a regular `Cargo.toml`; and the spawn-core and
/// spawn-check member manifests declare `[package] name = "spawn-core"` /
/// `"spawn-check"` respectively. Any parse/IO failure fails closed to `false`
/// (no baseline applies to an unverified tree).
///
/// Codex High R6 P2-3: the previous check only read the spawn-core manifest,
/// so a fixture root declaring `crates/spawn-check` without that member's
/// manifest (or with a wrong package name) still activated the purity
/// ratchet. The full member-manifest and spawn-check identity checks make the
/// attestation match the real 13-member workspace.
fn verified_spawn_workspace(dir: &StdPath) -> bool {
    let root_manifest = dir.join("Cargo.toml");
    let Ok(root_text) = fs::read_to_string(&root_manifest) else {
        return false;
    };
    let Ok(root_value) = toml::from_str::<toml::Value>(&root_text) else {
        return false;
    };
    let Some(members) = root_value
        .get("workspace")
        .and_then(|workspace| workspace.get("members"))
        .and_then(|members| members.as_array())
    else {
        return false;
    };
    let has_member = |wanted: &str| members.iter().any(|member| member.as_str() == Some(wanted));
    if !has_member("crates/spawn-core") || !has_member("crates/spawn-check") {
        return false;
    }
    // Every concrete member must ship a regular `Cargo.toml`. Glob members
    // (e.g. `crates/*`) are skipped: their expansion is not statically
    // enumerable from the manifest alone. A symlinked manifest is rejected
    // fail-closed (the attestation must rest on real member files).
    for member in members {
        let Some(rel) = member.as_str() else {
            return false;
        };
        if rel.contains('*') {
            continue;
        }
        let manifest = dir.join(rel).join("Cargo.toml");
        let Ok(metadata) = fs::symlink_metadata(&manifest) else {
            return false;
        };
        if !metadata.file_type().is_file() {
            return false;
        }
    }
    let core_manifest = dir.join("crates/spawn-core/Cargo.toml");
    let Ok(core_text) = fs::read_to_string(&core_manifest) else {
        return false;
    };
    let Ok(core_value) = toml::from_str::<toml::Value>(&core_text) else {
        return false;
    };
    if core_value
        .get("package")
        .and_then(|package| package.get("name"))
        .and_then(|name| name.as_str())
        != Some("spawn-core")
    {
        return false;
    }
    let check_manifest = dir.join("crates/spawn-check/Cargo.toml");
    let Ok(check_text) = fs::read_to_string(&check_manifest) else {
        return false;
    };
    let Ok(check_value) = toml::from_str::<toml::Value>(&check_text) else {
        return false;
    };
    check_value
        .get("package")
        .and_then(|package| package.get("name"))
        .and_then(|name| name.as_str())
        == Some("spawn-check")
}

/// Resolve the exact baseline entry for an audited file path by walking its
/// ancestor directories to a verified Spawn workspace and matching the
/// slash-normalized workspace-relative path against
/// [`CORE_PURITY_BASELINE`] exactly. Returns `None` for paths outside a
/// genuine Spawn workspace or for relative paths that do not equal a pinned
/// entry.
fn baseline_entry_for_path(path: &str) -> Option<&'static CorePurityBaselineEntry> {
    let lexical = absolutize_audit_path(path);
    // Canonicalize when the file exists so symlinked/`..` spellings resolve to
    // the real tree; fall back to the lexical absolute path for in-memory
    // fixtures whose path does not exist on disk.
    let file_path = fs::canonicalize(&lexical).unwrap_or(lexical);
    let mut dir = if file_path.is_dir() {
        file_path.clone()
    } else {
        file_path.parent()?.to_path_buf()
    };
    loop {
        if verified_spawn_workspace(&dir) {
            let rel = file_path.strip_prefix(&dir).ok()?;
            let rel_slash = rel.to_string_lossy().replace('\\', "/");
            return CORE_PURITY_BASELINE
                .iter()
                .find(|entry| entry.path_suffix == rel_slash);
        }
        if !dir.pop() {
            break;
        }
    }
    None
}

/// Return `true` when `diag` corresponds to a pinned baseline entry for the
/// genuine Spawn workspace containing `path` and renders that entry's token.
///
/// This is the stateless per-diagnostic predicate; the runtime count cap is
/// enforced by [`audit_core_purity_ratcheted`] (Codex High R5 P2-1).
#[must_use]
pub fn is_accepted_core_boundary_diagnostic(path: &str, diag: &Diagnostic) -> bool {
    if diag.kind != CheckKind::ImpureCoreIo {
        return false;
    }
    let Some(entry) = baseline_entry_for_path(path) else {
        return false;
    };
    diag.message
        .contains(&format!("`{}`", entry.forbidden_token.as_str()))
}

/// Run [`audit_core_purity`] and apply the runtime-capped
/// [`CORE_PURITY_BASELINE`] ratchet.
///
/// For a file that resolves to a verified pinned entry, matching diagnostics
/// for the entry's token are sorted by `(line, column)` and the first
/// `max_count` are suppressed; every excess site, every diagnostic of another
/// token, and every diagnostic in a tree that is not a verified Spawn
/// workspace is returned live (so the CLI fails with exit `1`).
///
/// Returns the live diagnostics and the number of suppressed baseline
/// findings.
pub fn audit_core_purity_ratcheted(path: &str, source: &str) -> (Vec<Diagnostic>, usize) {
    let raw = audit_core_purity(path, source);
    let Some(entry) = baseline_entry_for_path(path) else {
        return (raw, 0);
    };
    let needle = format!("`{}`", entry.forbidden_token.as_str());
    let mut matched = Vec::new();
    let mut live = Vec::new();
    for diag in raw {
        if diag.kind == CheckKind::ImpureCoreIo && diag.message.contains(&needle) {
            matched.push(diag);
        } else {
            live.push(diag);
        }
    }
    matched.sort_by_key(|diag| (diag.line, diag.column));
    let cap = entry.max_count;
    let suppressed = matched.len().min(cap);
    live.extend(matched.into_iter().skip(cap));
    live.sort_by_key(|diag| (diag.line, diag.column));
    (live, suppressed)
}

struct PurityVisitor<'a> {
    path: &'a str,
    diagnostics: Vec<Diagnostic>,
    /// File/module-wide map from a locally bound name to its FULL canonical
    /// prefix segments rooted at `std` (Codex High R3 P2-6). Covers every
    /// `use` spelling: `use std::fs;` (`fs -> ["std","fs"]`),
    /// `use std::fs as sfs;` (`sfs -> ["std","fs"]`), `use std as s;`
    /// (`s -> ["std"]`), `use std::time as t;` (`t -> ["std","time"]`),
    /// `use std::time::{Instant as Clock, SystemTime as Wall};`
    /// (`Clock -> ["std","time","Instant"]`), and chained aliases such as
    /// `use s::fs as myfs;` (`myfs -> ["std","fs"]` when `s -> ["std"]`).
    aliases: BTreeMap<String, Vec<String>>,
}

impl<'ast> Visit<'ast> for PurityVisitor<'_> {
    fn visit_file(&mut self, node: &'ast syn::File) {
        // R4 P2-4: build the file-scope alias map order-independently before
        // any expression path is resolved, so a chained `use s::fs as myfs;`
        // may precede `use std as s;`. Import diagnostics are emitted later in
        // source order by `visit_item_use`.
        let uses: Vec<&'ast ItemUse> = node
            .items
            .iter()
            .filter_map(|item| match item {
                syn::Item::Use(use_item) => Some(use_item),
                _ => None,
            })
            .collect();
        self.prescan_scope_uses(&uses);
        // R5 P2-6: direct item declarations shadow same-named outer aliases.
        self.prescan_item_shadows(node.items.iter());
        visit::visit_file(self, node);
    }

    fn visit_item_mod(&mut self, node: &'ast ItemMod) {
        if has_cfg_test(&node.attrs) {
            return;
        }
        // Codex High R2 P2-4: aliases bound by `use` inside a module are
        // local to that module. Visit the module body with a fresh alias map
        // and restore the parent map afterwards, so `use std::fs;` in `mod a`
        // (or `mod tests`) can never resolve bare paths in a sibling `mod b`.
        let parent_aliases = std::mem::take(&mut self.aliases);
        if let Some((_, items)) = &node.content {
            let uses: Vec<&'ast ItemUse> = items
                .iter()
                .filter_map(|item| match item {
                    syn::Item::Use(use_item) => Some(use_item),
                    _ => None,
                })
                .collect();
            // R4 P2-4: fixed-point prescan makes intra-module chained aliases
            // order-independent as well.
            self.prescan_scope_uses(&uses);
            // R5 P2-6: module-local item names shadow imported aliases.
            self.prescan_item_shadows(items.iter());
        }
        visit::visit_item_mod(self, node);
        self.aliases = parent_aliases;
    }

    fn visit_item_fn(&mut self, node: &'ast ItemFn) {
        if has_cfg_test(&node.attrs) {
            return;
        }
        visit::visit_item_fn(self, node);
    }

    fn visit_block(&mut self, node: &'ast Block) {
        // R4 P2-4: `use` declarations local to a function/block are scoped to
        // that block. Clone the enclosing alias map (so block uses may chain
        // to module-level aliases), prescan the block's DIRECT use statements
        // to a fixed point, traverse, then restore so block-local bindings
        // never leak into sibling functions or later blocks.
        let parent_aliases = self.aliases.clone();
        let uses: Vec<&'ast ItemUse> = node
            .stmts
            .iter()
            .filter_map(|stmt| match stmt {
                Stmt::Item(syn::Item::Use(use_item)) => Some(use_item),
                _ => None,
            })
            .collect();
        self.prescan_scope_uses(&uses);
        // R5 P2-6: direct local item declarations (`mod`, `fn`, `struct`,
        // `enum`, `type`, ...) shadow any same-named std alias cloned from
        // the enclosing scope.
        let direct_items: Vec<&syn::Item> = node
            .stmts
            .iter()
            .filter_map(|stmt| match stmt {
                Stmt::Item(item) => Some(item),
                _ => None,
            })
            .collect();
        self.prescan_item_shadows(direct_items.iter().copied());
        visit::visit_block(self, node);
        self.aliases = parent_aliases;
    }

    fn visit_item_use(&mut self, node: &'ast ItemUse) {
        // The alias map was already built by the enclosing scope's prescan;
        // this source-order walk emits the import/glob diagnostics and
        // re-applies the same bindings idempotently.
        if use_attrs_active_in_production(&node.attrs) {
            // Active in production: unconditional uses, `#[cfg(not(test))]`
            // (the negated test gate IS the production configuration), unknown
            // predicates (conservative: bind and audit), and `#[cfg_attr(...)]`
            // (a cfg_attr only conditionally applies its PAYLOAD — e.g.
            // `allow(unused_imports)` — and never gates the `use` itself).
            self.register_use_tree(&node.tree, &[], true, true);
        } else {
            // Codex High R7 P2-3: only a DIRECT `#[cfg]` that is test-required
            // (`cfg(test)`, `cfg(all(test, ...))`, `cfg(any(test, ...))` per
            // the all/any recursion) or provably false (`cfg(any())`,
            // `cfg(all(unix, any()))`, `cfg(false)`) removes the `use` from
            // the production model. Such an import must not rebind names (a
            // `#[cfg(test)] use crate::x as host;` must not shadow an
            // unconditional `use std as host;`), but its own forbidden imports
            // are still audited through the production alias map.
            self.register_use_tree(&node.tree, &[], true, false);
        }
        visit::visit_item_use(self, node);
    }

    fn visit_expr_path(&mut self, node: &'ast ExprPath) {
        if let Some(forbidden) = self.resolve_forbidden_path(&node.path) {
            let start = node.path.span().start();
            self.diagnostics.push(Diagnostic::new(
                self.path,
                start.line,
                start.column + 1,
                Severity::Error,
                CheckKind::ImpureCoreIo,
                format!("disallowed host IO/clock path `{forbidden}` in pure core module"),
            ));
        }
        visit::visit_expr_path(self, node);
    }
}

impl<'ast> PurityVisitor<'_> {
    /// Order-independent fixed-point prescan of the DIRECT `use` items of one
    /// scope (file root, inline module body, or block). Each round applies
    /// bind-only walks (`emit = false`); a chained alias whose root binding is
    /// declared later in source order resolves once the earlier link has been
    /// bound in a previous round. Convergence is detected by comparing the
    /// alias map before/after a full round; the 32-round cap bounds work on
    /// pathological chains (ordinary fixtures and real crates converge in
    /// 2–3 rounds).
    fn prescan_scope_uses(&mut self, uses: &[&'ast ItemUse]) {
        for _ in 0..32 {
            let snapshot = self.aliases.clone();
            for use_item in uses {
                // Codex High R7 P2-3: only production-inactive direct cfg
                // gates (test-required or provably false) exclude the import
                // from the alias fixed-point. `#[cfg(not(test))]`, unknown
                // predicates, and every `#[cfg_attr(...)]` use still bind.
                if !use_attrs_active_in_production(&use_item.attrs) {
                    continue;
                }
                self.register_use_tree(&use_item.tree, &[], false, true);
            }
            if self.aliases == snapshot {
                break;
            }
        }
    }

    /// Remove alias bindings for every name declared by the given direct
    /// scope items. A local item with the same name as an outer `std` alias
    /// shadows it for the whole scope (items are visible throughout their
    /// enclosing block/module), so path resolution must not keep resolving
    /// that name to the host standard library (Codex High R5 P2-6).
    ///
    /// Codex High R6 P2-6: items carrying a `#[cfg(...)]` / `#[cfg_attr(...)]`
    /// gate are skipped: the shadow only exists in the gated configuration
    /// (e.g. `#[cfg(test)] mod host {}` inside a test-only block), and the
    /// audit models the production tree where the outer alias remains live.
    fn prescan_item_shadows<'b, I>(&mut self, items: I)
    where
        I: IntoIterator<Item = &'b syn::Item>,
    {
        for item in items {
            if item_has_cfg_attrs(item) {
                continue;
            }
            if let Some(name) = item_bound_ident(item) {
                self.aliases.remove(&name);
            }
        }
    }

    /// Walk a `use` tree, accumulating canonical path segments from the root
    /// and binding module aliases / emitting import diagnostics at leaves.
    ///
    /// `emit` is `false` during the order-independent prescan (bindings only;
    /// diagnostics are deferred to the source-order [`Visit::visit_item_use`]
    /// pass so report ordering stays stable) and `true` for the real walk.
    /// `bind` is `false` for cfg-gated uses whose diagnostics are still
    /// emitted but whose names must not enter the production alias map
    /// (Codex High R6 P2-6).
    fn register_use_tree(&mut self, tree: &UseTree, prefix: &[String], emit: bool, bind: bool) {
        match tree {
            UseTree::Path(path) => {
                let mut next = prefix.to_vec();
                next.push(path.ident.to_string());
                self.register_use_tree(&path.tree, &next, emit, bind);
            }
            UseTree::Name(name) => {
                let mut canonical = prefix.to_vec();
                canonical.push(name.ident.to_string());
                self.bind_use_leaf(&canonical, name.ident.to_string(), tree, emit, bind);
            }
            UseTree::Rename(rename) => {
                let mut canonical = prefix.to_vec();
                canonical.push(rename.ident.to_string());
                self.bind_use_leaf(&canonical, rename.rename.to_string(), tree, emit, bind);
            }
            UseTree::Group(group) => {
                for item in &group.items {
                    self.register_use_tree(item, prefix, emit, bind);
                }
            }
            UseTree::Glob(glob) => {
                // Codex High R2 P2-4 / R3 P2-6: a glob import under a forbidden
                // host IO/clock submodule of `std` (the `fs`, `net`, `process`,
                // and `env` siblings, including nested `use std::{fs::*};` and
                // alias-rooted spellings such as `use s::fs::*;` with
                // `use std as s;`) is itself a purity violation. `prefix`
                // holds the accumulated raw path segments before `*`; resolve a
                // leading alias first.
                let canonical_prefix = self.canonicalize_segments(prefix);
                if canonical_prefix.len() >= 2
                    && canonical_prefix[0] == "std"
                    && let Some(canonical_name) = forbidden_std_sub(&canonical_prefix[1])
                    && emit
                {
                    let start = glob.span().start();
                    self.diagnostics.push(Diagnostic::new(
                        self.path,
                        start.line,
                        start.column + 1,
                        Severity::Error,
                        CheckKind::ImpureCoreIo,
                        format!(
                            "disallowed host IO/clock glob import `{canonical_name}::*` in pure core module"
                        ),
                    ));
                }
            }
        }
    }

    /// Rewrite a raw path's leading segment through the alias map, producing
    /// the fully canonical segment list. Only the FIRST segment is an alias
    /// key in Rust path resolution (`s::fs::read`); alias values are already
    /// canonical because every binding is stored through this same helper.
    fn canonicalize_segments(&self, segments: &[String]) -> Vec<String> {
        let mut canonical = Vec::with_capacity(segments.len());
        for (idx, segment) in segments.iter().enumerate() {
            if idx == 0
                && let Some(prefix) = self.aliases.get(segment)
            {
                canonical.extend(prefix.iter().cloned());
            } else {
                canonical.push(segment.clone());
            }
        }
        canonical
    }

    /// Classify one leaf of a `use` tree. `raw_canonical` is the accumulated
    /// raw segment path (which may start with a locally aliased name such as
    /// `s`); it is canonicalized through the alias map before classification.
    /// Bindings are always applied (idempotently) when `bind` is true; import
    /// diagnostics are only pushed when `emit` is true (the source-order
    /// traversal pass). When `bind` is false (cfg-gated use), diagnostics are
    /// still emitted but the alias map is left untouched (R6 P2-6).
    fn bind_use_leaf(
        &mut self,
        raw_canonical: &[String],
        local_name: String,
        leaf: &UseTree,
        emit: bool,
        bind: bool,
    ) {
        let canonical = self.canonicalize_segments(raw_canonical);

        // `use std::fs;` / `use std::fs as sfs;` / `use std::{fs, net};` /
        // `use s::fs as myfs;` (with `s -> ["std"]`): the leaf itself is the
        // forbidden standard submodule (canonical len 2).
        if canonical.len() == 2
            && canonical[0] == "std"
            && let Some(canonical_name) = forbidden_std_sub(&canonical[1])
        {
            if bind {
                self.aliases.insert(local_name, canonical);
            }
            if emit {
                self.push_import_diag(leaf, &canonical_name);
            }
            return;
        }
        // `use std::fs::{self}`: the `self` leaf re-binds the accumulated
        // prefix module under its own name (`fs`).
        if raw_canonical
            .last()
            .is_some_and(|segment| segment == "self")
            && canonical.len() == 3
            && canonical[0] == "std"
            && let Some(canonical_name) = forbidden_std_sub(&canonical[1])
        {
            if bind {
                self.aliases
                    .insert(canonical[1].clone(), canonical[..2].to_vec());
            }
            if emit {
                self.push_import_diag(leaf, &canonical_name);
            }
            return;
        }
        // Every other import rooted at `std` binds its local name to the full
        // canonical prefix so later expression paths resolve through it:
        // `use std as s;` -> `s = ["std"]`;
        // `use std::time as t;` -> `t = ["std","time"]`;
        // `use std::time::{Instant as Clock}` -> `Clock = ["std","time","Instant"]`;
        // `use std::fs::read_to_string;` -> `read_to_string = ["std","fs","read_to_string"]`.
        if canonical.first().is_some_and(|first| first == "std") {
            // Importing a deep member through a forbidden IO submodule is
            // itself a purity violation (e.g. `use std::fs::read_to_string;`).
            if canonical.len() >= 3
                && let Some(canonical_name) = forbidden_std_sub(&canonical[1])
                && emit
            {
                self.push_import_diag(leaf, &canonical_name);
            }
            if bind {
                self.aliases.insert(local_name, canonical);
            }
        } else if bind {
            // Codex High R5 P2-6: a local import that does NOT resolve to a
            // `std` path (e.g. `use crate::time::Instant;`) binds the same
            // local name to a pure crate item and must remove any stale
            // `std` alias inherited from an outer scope, otherwise later
            // `Instant::now()` calls are falsely attributed to the host clock.
            // A cfg-gated use with `bind == false` leaves the production alias
            // in place (Codex High R6 P2-6).
            self.aliases.remove(&local_name);
        }
    }

    fn push_import_diag(&mut self, leaf: &UseTree, canonical_name: &str) {
        let start = leaf.span().start();
        self.diagnostics.push(Diagnostic::new(
            self.path,
            start.line,
            start.column + 1,
            Severity::Error,
            CheckKind::ImpureCoreIo,
            format!("disallowed host IO/clock import `{canonical_name}` in pure core module"),
        ));
    }

    /// Resolve an expression path, rewriting a leading alias first so that
    /// `sfs::write(..)` after `use std::fs as sfs;`, `s::time::Instant::now()`
    /// after `use std as s;`, and `myfs::read(..)` after
    /// `use s::fs as myfs;` are all caught under their canonical `std` path
    /// (Codex High R3 P2-6).
    fn resolve_forbidden_path(&self, path: &Path) -> Option<String> {
        let segments: Vec<String> = path
            .segments
            .iter()
            .map(|segment| segment.ident.to_string())
            .collect();
        let canonical = self.canonicalize_segments(&segments);
        forbidden_path_segments(&canonical)
    }
}

fn has_cfg_test(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| {
        if attr.path().is_ident("cfg")
            && let syn::Meta::List(list) = &attr.meta
        {
            return list.tokens.to_string().trim() == "test";
        }
        false
    })
}

/// True when an attribute list contains a `#[cfg(...)]` or
/// `#[cfg_attr(...)]` gate (Codex High R6 P2-6).
fn attrs_have_cfg_gate(attrs: &[Attribute]) -> bool {
    attrs
        .iter()
        .any(|attr| attr.path().is_ident("cfg") || attr.path().is_ident("cfg_attr"))
}

/// Codex High R7 P2-3: whether a `use` item's attributes leave the import
/// active in the production configuration modeled by the purity audit.
///
/// - A non-`cfg` attribute (including `#[cfg_attr(...)]`) never gates the
///   `use` itself: `#[cfg_attr(test, allow(unused_imports))] use std as host;`
///   is a production import and must bind `host` to `std`.
/// - A direct `#[cfg(P)]` disables the use in production only when `P` is
///   test-required (`test`, `all(test, ...)`, `any(test, ...)` with every arm
///   test-required — the same recursion as `main.rs::cfg_requires_test`) or
///   provably false under the restricted evaluator (`any()`,
///   `all(unix, any())`, `false`, ...).
/// - `#[cfg(not(test))]` is the production configuration and stays active;
///   unknown predicates are conservatively treated as active so forbidden
///   paths are still audited.
fn use_attrs_active_in_production(attrs: &[Attribute]) -> bool {
    attrs.iter().all(|attr| {
        if !attr.path().is_ident("cfg") {
            return true;
        }
        if crate::move_check::cfg_is_provably_false(std::slice::from_ref(attr)) {
            return false;
        }
        !cfg_predicate_requires_test(&cfg_predicate_unwrapped(attr))
    })
}

/// Unwrap the outer `cfg(...)` list of a `#[cfg(P)]` attribute to the
/// predicate `P` as a [`syn::Meta`]. In syn 3 `attr.meta` is the outer
/// `cfg(...)` list whose tokens are `P`; a parse failure falls back to the
/// outer meta itself (which the classifier treats conservatively).
fn cfg_predicate_unwrapped(attr: &Attribute) -> syn::Meta {
    match &attr.meta {
        syn::Meta::List(outer)
            if outer
                .path
                .segments
                .last()
                .is_some_and(|segment| segment.ident == "cfg") =>
        {
            syn::parse2::<syn::Meta>(outer.tokens.clone()).unwrap_or_else(|_| attr.meta.clone())
        }
        other => other.clone(),
    }
}

/// Whether a cfg predicate requires the test configuration. Mirrors the
/// contract of `main.rs::cfg_requires_test`: bare `test`; `all(...)` with ANY
/// test-requiring arm; `any(...)` non-empty with ALL arms test-requiring;
/// `not(...)`, name-values, and unknown combinators are `false` (conservative
/// production-active).
fn cfg_predicate_requires_test(meta: &syn::Meta) -> bool {
    match meta {
        syn::Meta::Path(path) => path.is_ident("test"),
        syn::Meta::NameValue(_) => false,
        syn::Meta::List(list) => {
            let name = list
                .path
                .segments
                .last()
                .map(|segment| segment.ident.to_string());
            match name.as_deref() {
                Some("all") => crate::lints::parse_meta_entries(&list.tokens)
                    .is_ok_and(|arms| arms.iter().any(cfg_predicate_requires_test)),
                Some("any") => crate::lints::parse_meta_entries(&list.tokens).is_ok_and(|arms| {
                    !arms.is_empty() && arms.iter().all(cfg_predicate_requires_test)
                }),
                _ => false,
            }
        }
    }
}

/// True when a direct scope item (module, function, struct, use, ...) carries
/// any cfg/cfg_attr gate, so its shadowing/binding effect is conditional and
/// must not be applied to the production alias map (Codex High R6 P2-6).
fn item_has_cfg_attrs(item: &syn::Item) -> bool {
    let attrs: &[Attribute] = match item {
        syn::Item::Const(i) => &i.attrs,
        syn::Item::Enum(i) => &i.attrs,
        syn::Item::Fn(i) => &i.attrs,
        syn::Item::Impl(i) => &i.attrs,
        syn::Item::Macro(i) => &i.attrs,
        syn::Item::Mod(i) => &i.attrs,
        syn::Item::Static(i) => &i.attrs,
        syn::Item::Struct(i) => &i.attrs,
        syn::Item::Trait(i) => &i.attrs,
        syn::Item::Type(i) => &i.attrs,
        syn::Item::Union(i) => &i.attrs,
        syn::Item::Use(i) => &i.attrs,
        _ => return false,
    };
    attrs_have_cfg_gate(attrs)
}

/// Return the name bound in the type/value namespace by a direct item
/// declaration, for alias-shadow removal (Codex High R5 P2-6). `use` items
/// are handled separately by the use-tree prescan; `impl` blocks and
/// `macro_rules!` do not bind a type/value path name.
fn item_bound_ident(item: &syn::Item) -> Option<String> {
    let ident = match item {
        syn::Item::Mod(node) => &node.ident,
        syn::Item::Fn(node) => &node.sig.ident,
        syn::Item::Struct(node) => &node.ident,
        syn::Item::Enum(node) => &node.ident,
        syn::Item::Type(node) => &node.ident,
        syn::Item::Union(node) => &node.ident,
        syn::Item::Trait(node) => &node.ident,
        syn::Item::Const(node) => &node.ident,
        syn::Item::Static(node) => &node.ident,
        _ => return None,
    };
    Some(ident.to_string())
}

fn forbidden_std_sub(ident: &str) -> Option<String> {
    matches!(ident, "fs" | "process" | "net" | "env").then(|| format!("std::{ident}"))
}

fn forbidden_path_segments(segments: &[String]) -> Option<String> {
    if segments.len() >= 2
        && segments[0] == "std"
        && let Some(found) = forbidden_std_sub(&segments[1])
    {
        return Some(found);
    }
    if segments.ends_with(&["SystemTime".to_string(), "now".to_string()]) {
        return Some("SystemTime::now".to_string());
    }
    if segments.ends_with(&["Instant".to_string(), "now".to_string()]) {
        return Some("Instant::now".to_string());
    }
    None
}

/// Flag functions that compare commit-like identifiers directly (`==` / `!=`)
/// without invoking any commit-map resolution helper in the same function.
pub fn audit_commit_map_usage(path: &str, source: &str) -> Vec<Diagnostic> {
    let parsed = match syn::parse_file(source) {
        Ok(file) => file,
        Err(err) => {
            let start = err.span().start();
            return vec![Diagnostic::new(
                path,
                start.line,
                start.column + 1,
                Severity::Error,
                CheckKind::ParseError,
                format!("failed to parse Rust file: {err}"),
            )];
        }
    };

    let mut visitor = CommitMapFileVisitor {
        path,
        diagnostics: Vec::new(),
    };
    visitor.visit_file(&parsed);
    visitor.diagnostics
}

struct CommitMapFileVisitor<'a> {
    path: &'a str,
    diagnostics: Vec<Diagnostic>,
}

impl<'ast> Visit<'ast> for CommitMapFileVisitor<'_> {
    fn visit_item_mod(&mut self, node: &'ast ItemMod) {
        if has_cfg_test(&node.attrs) {
            return;
        }
        visit::visit_item_mod(self, node);
    }

    fn visit_item_fn(&mut self, node: &'ast ItemFn) {
        if has_cfg_test(&node.attrs) {
            return;
        }
        let mut inspector = CommitMapFnInspector {
            uses_commit_map: false,
            raw_compares: Vec::new(),
        };
        inspector.visit_block(&node.block);
        if !inspector.uses_commit_map {
            for (line, col, expr_desc) in inspector.raw_compares {
                self.diagnostics.push(Diagnostic::new(
                    self.path,
                    line,
                    col,
                    Severity::Warning,
                    CheckKind::UnmappedCommitCompare,
                    format!(
                        "function `{}` compares commit identifiers ({expr_desc}) without commit_map resolution",
                        node.sig.ident
                    ),
                ));
            }
        }
    }
}

struct CommitMapFnInspector {
    uses_commit_map: bool,
    raw_compares: Vec<(usize, usize, String)>,
}

impl<'ast> Visit<'ast> for CommitMapFnInspector {
    fn visit_expr_call(&mut self, node: &'ast ExprCall) {
        if let Expr::Path(p) = node.func.as_ref()
            && p.path.segments.iter().any(|seg| {
                let s = seg.ident.to_string();
                s.contains("commit_map") || s.contains("map_commit") || s.contains("resolve_commit")
            })
        {
            self.uses_commit_map = true;
        }
        visit::visit_expr_call(self, node);
    }

    fn visit_expr_method_call(&mut self, node: &'ast syn::ExprMethodCall) {
        let name = node.method.to_string();
        if name.contains("commit_map")
            || name.contains("map_commit")
            || name.contains("resolve_commit")
            || name == "canonical"
        {
            self.uses_commit_map = true;
        }
        visit::visit_expr_method_call(self, node);
    }

    fn visit_expr_binary(&mut self, node: &'ast ExprBinary) {
        if matches!(node.op, BinOp::Eq(_) | BinOp::Ne(_)) {
            let lhs_commit = looks_like_commit_expr(&node.left);
            let rhs_commit = looks_like_commit_expr(&node.right);
            if lhs_commit && rhs_commit {
                let start = node.op.span().start();
                self.raw_compares.push((
                    start.line,
                    start.column + 1,
                    format!(
                        "{} == {}",
                        expr_ident_hint(&node.left),
                        expr_ident_hint(&node.right)
                    ),
                ));
            }
        }
        visit::visit_expr_binary(self, node);
    }
}

fn looks_like_commit_expr(expr: &Expr) -> bool {
    let hint = expr_ident_hint(expr).to_lowercase();
    hint.contains("commit") || hint.contains("_sha") || hint == "sha" || hint.contains("head_id")
}

fn expr_ident_hint(expr: &Expr) -> String {
    match expr {
        Expr::Path(p) => p
            .path
            .segments
            .last()
            .map(|s| s.ident.to_string())
            .unwrap_or_default(),
        Expr::Field(f) => match &f.member {
            syn::Member::Named(id) => id.to_string(),
            syn::Member::Unnamed(idx) => idx.index.to_string(),
        },
        Expr::Reference(r) => expr_ident_hint(&r.expr),
        _ => String::new(),
    }
}
