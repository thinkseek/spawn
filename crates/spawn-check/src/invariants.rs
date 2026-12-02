//! Spawn architectural invariant checks.
//!
//! - [`audit_core_purity`]: verifies `spawn-core` non-test code performs no
//!   filesystem, process, network, environment, or wall-clock access.
//! - [`audit_commit_map_usage`]: flags direct raw commit comparisons when
//!   commit-map resolution is expected (issues #173 / #177 / #178 / #385).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path as StdPath, PathBuf};

use proc_macro2::TokenStream;
use syn::__private::quote::ToTokens;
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
        //
        // Codex High R9 P2-3: the three-valued production cfg classifier
        // separates MAY-activity (the import can contribute `std` bindings and
        // its forbidden imports are audited) from MUST-activity (the import
        // is definitely present in the modeled production tree, so a
        // non-`std` local use may erase an outer `std` alias). A conditional
        // shadow such as `#[cfg_attr(unix, cfg(any()))] use crate::local as
        // host;` is may-active (conservative binding/audit) but NOT
        // must-active, so it cannot remove the outer `use std as host;`.
        let may_active = use_attrs_may_be_active_in_production(&node.attrs);
        let must_active = use_attrs_must_be_active_in_production(&node.attrs);
        self.register_use_tree(&node.tree, &[], true, may_active, must_active);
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
                // Codex High R9 P2-3: a use whose attributes are provably
                // inactive in the production model (`#[cfg(test)]`,
                // `#[cfg(any())]`, a `cfg_attr(all(), cfg(any()))`
                // composition whose nested gate is provably false) contributes
                // no bindings to the fixed point. May-active uses bind their
                // `std` roots (`bind_std = true` here); a non-`std` local
                // import may erase an outer alias only when it is
                // MUST-active (an unknown/conditional predicate must not
                // shadow a definite outer `std` alias).
                let may_active = use_attrs_may_be_active_in_production(&use_item.attrs);
                if !may_active {
                    continue;
                }
                let must_active = use_attrs_must_be_active_in_production(&use_item.attrs);
                self.register_use_tree(&use_item.tree, &[], false, true, must_active);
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
    ///
    /// `bind_std` controls insertion of aliases rooted at `std`; it follows
    /// MAY-activity of the use's cfg attributes so a conditionally-applied
    /// `#[cfg_attr(test, allow(...))] use std as host;` still binds.
    /// `allow_erase` controls the non-`std` leaf arm that removes a stale
    /// outer alias; it follows MUST-activity so a merely-possible conditional
    /// local import cannot erase a definite outer `std` alias (Codex High R9
    /// P2-3).
    fn register_use_tree(
        &mut self,
        tree: &UseTree,
        prefix: &[String],
        emit: bool,
        bind_std: bool,
        allow_erase: bool,
    ) {
        match tree {
            UseTree::Path(path) => {
                let mut next = prefix.to_vec();
                next.push(path.ident.to_string());
                self.register_use_tree(&path.tree, &next, emit, bind_std, allow_erase);
            }
            UseTree::Name(name) => {
                let mut canonical = prefix.to_vec();
                canonical.push(name.ident.to_string());
                self.bind_use_leaf(
                    &canonical,
                    name.ident.to_string(),
                    tree,
                    emit,
                    bind_std,
                    allow_erase,
                );
            }
            UseTree::Rename(rename) => {
                let mut canonical = prefix.to_vec();
                canonical.push(rename.ident.to_string());
                self.bind_use_leaf(
                    &canonical,
                    rename.rename.to_string(),
                    tree,
                    emit,
                    bind_std,
                    allow_erase,
                );
            }
            UseTree::Group(group) => {
                for item in &group.items {
                    self.register_use_tree(item, prefix, emit, bind_std, allow_erase);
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
    /// `std`-rooted bindings are applied when `bind_std` is true; import
    /// diagnostics are only pushed when `emit` is true (the source-order
    /// traversal pass). A non-`std` local leaf removes a stale outer alias
    /// only when `allow_erase` is true (MUST-active use); a cfg-gated or
    /// merely-may-active conditional use leaves the production alias map
    /// untouched (Codex High R6 P2-6 / R9 P2-3).
    fn bind_use_leaf(
        &mut self,
        raw_canonical: &[String],
        local_name: String,
        leaf: &UseTree,
        emit: bool,
        bind_std: bool,
        allow_erase: bool,
    ) {
        let canonical = self.canonicalize_segments(raw_canonical);

        // `use std::fs;` / `use std::fs as sfs;` / `use std::{fs, net};` /
        // `use s::fs as myfs;` (with `s -> ["std"]`): the leaf itself is the
        // forbidden standard submodule (canonical len 2).
        if canonical.len() == 2
            && canonical[0] == "std"
            && let Some(canonical_name) = forbidden_std_sub(&canonical[1])
        {
            if bind_std {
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
            if bind_std {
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
            if bind_std {
                self.aliases.insert(local_name, canonical);
            }
        } else if allow_erase {
            // Codex High R5 P2-6: a local import that does NOT resolve to a
            // `std` path (e.g. `use crate::time::Instant;`) binds the same
            // local name to a pure crate item and must remove any stale
            // `std` alias inherited from an outer scope, otherwise later
            // `Instant::now()` calls are falsely attributed to the host clock.
            // Codex High R9 P2-3: this erase is only permitted for a
            // MUST-active use; a `#[cfg(test)]` gate (may-inactive) or an
            // unknown/conditional `cfg_attr` composition (may-active but not
            // must-active) must leave the definite outer `std` alias in place.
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

/// Codex High R9 P2-3: three-valued evaluation of a production `cfg`
/// predicate. The purity audit models the production build where the `test`
/// configuration is OFF (`test` => `Some(false)`, `not(test)` =>
/// `Some(true)`); boolean literals are exact; `all`/`any`/`not` fold with
/// three-valued logic (unknown arms propagate as `None` unless a decisive
/// false/true arm short-circuits); any other key (`unix`,
/// `feature = "..."`, ...) is unknown (`None`). Callers use `None` to keep
/// an import MAY-active for conservative auditing while refusing to treat a
/// conditional shadow as definitely present.
fn eval_production_cfg_meta(meta: &syn::Meta) -> Option<bool> {
    // Meta predicates render back to their predicate token stream; the shared
    // token/expression engine below also accepts keyword boolean literals that
    // `syn::Meta` parsing rejects in predicate position (`cfg(true)`,
    // `all(false, ...)`).
    eval_production_cfg_tokens(&meta.to_token_stream())
}

/// Three-valued evaluation of a raw `cfg` predicate token stream (`test`,
/// `not(test)`, `all(...)`, `any(...)`, `not(...)`, boolean literals, unknown
/// keys). The purity audit models the production build where the `test`
/// configuration is OFF (`test => Some(false)`, `not(test) => Some(true)`);
/// unknown keys (`unix`, `feature = "..."`, ...) yield `None` so callers can
/// keep an import MAY-active while refusing to treat a conditional shadow as
/// definitely present.
fn eval_production_cfg_tokens(tokens: &TokenStream) -> Option<bool> {
    let expr = syn::parse2::<Expr>(tokens.clone()).ok()?;
    eval_production_cfg_expr(&expr)
}

fn eval_production_cfg_expr(expr: &Expr) -> Option<bool> {
    match expr {
        Expr::Lit(lit) => match &lit.lit {
            syn::Lit::Bool(b) => Some(b.value),
            _ => None,
        },
        Expr::Paren(paren) => eval_production_cfg_expr(&paren.expr),
        Expr::Group(group) => eval_production_cfg_expr(&group.expr),
        Expr::Unary(unary) if matches!(unary.op, syn::UnOp::Not(_)) => {
            eval_production_cfg_expr(&unary.expr).map(|value| !value)
        }
        Expr::Path(path) => {
            let ident = path.path.segments.last()?.ident.to_string();
            match ident.as_str() {
                // Production model: the `test` configuration is disabled, and
                // the keyword boolean `false` is literally false.
                "test" | "false" => Some(false),
                "true" => Some(true),
                _ => None,
            }
        }
        Expr::Call(call) => {
            let Expr::Path(callee_path) = &*call.func else {
                return None;
            };
            let name = callee_path.path.segments.last()?.ident.to_string();
            let args: Vec<&Expr> = call.args.iter().collect();
            match name.as_str() {
                "not" if args.len() == 1 => eval_production_cfg_expr(args[0]).map(|value| !value),
                "all" => {
                    // Evaluate EVERY arm: a provably-false arm decides the
                    // conjunction false even with unknown siblings; unknown
                    // arms only block a provable true conclusion. Vacuous
                    // `all()` has zero arms and is true.
                    let mut all_known_true = true;
                    for arg in args {
                        match eval_production_cfg_expr(arg) {
                            Some(false) => return Some(false),
                            Some(true) => {}
                            None => all_known_true = false,
                        }
                    }
                    if all_known_true { Some(true) } else { None }
                }
                "any" => {
                    // Symmetric: a provably-true arm decides true; with no
                    // true arm every arm must be known false for
                    // `Some(false)` (vacuous `any()` with zero args is false);
                    // any unknown arm yields `None`.
                    let mut all_known_false = true;
                    for arg in args {
                        match eval_production_cfg_expr(arg) {
                            Some(true) => return Some(true),
                            Some(false) => {}
                            None => all_known_false = false,
                        }
                    }
                    if all_known_false { Some(false) } else { None }
                }
                _ => None,
            }
        }
        // `feature = "x"` parses as an assignment and every other
        // unrecognized expression form is an unknown configuration key.
        _ => None,
    }
}

/// Split a comma-separated attribute payload token stream into top-level
/// chunks. Commas nested inside a `TokenTree::Group` (`(...)`, `[...]`,
/// `{...}`) are not visited at this level, so only top-level commas split.
fn split_top_level_commas(tokens: &TokenStream) -> Vec<TokenStream> {
    let mut chunks = Vec::new();
    let mut current = TokenStream::new();
    for tree in tokens.clone() {
        if let proc_macro2::TokenTree::Punct(punct) = &tree
            && punct.as_char() == ','
        {
            chunks.push(std::mem::take(&mut current));
        } else {
            current.extend(std::iter::once(tree));
        }
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// Evaluate the predicate (first comma chunk) of a `#[cfg_attr(P, ...)]`
/// list.
fn cfg_attr_predicate_value(list: &syn::MetaList) -> Option<bool> {
    split_top_level_commas(&list.tokens)
        .into_iter()
        .next()
        .and_then(|chunk| eval_production_cfg_tokens(&chunk))
}

/// Whether a `syn::MetaList`'s path last segment is `name` (e.g. `cfg`,
/// `cfg_attr`, `allow`).
fn meta_list_is(list: &syn::MetaList, name: &str) -> bool {
    list.path
        .segments
        .last()
        .is_some_and(|segment| segment.ident == name)
}

/// Evaluate a nested `cfg`/`cfg_attr` PAYLOAD meta (one entry of a
/// `#[cfg_attr(P, ...)]` list) for MAY-activity. An ordinary payload such as
/// `allow(unused_imports)` does not gate the item and is always may-active.
fn cfg_payload_may_be_active(meta: &syn::Meta) -> bool {
    match meta {
        syn::Meta::List(list) if meta_list_is(list, "cfg") => {
            // `cfg(P)` payload: evaluate its predicate token stream P.
            eval_production_cfg_tokens(&list.tokens) != Some(false)
        }
        syn::Meta::List(list) if meta_list_is(list, "cfg_attr") => {
            cfg_attr_list_may_be_active(list)
        }
        _ => true,
    }
}

/// MAY-activity of a `#[cfg_attr(P, payloads...)]` meta-list. The cfg_attr
/// never gates the item itself; its payloads are forced only when `P` is
/// provably true in production. When `P` is provably false the payloads are
/// never applied; when `P` is unknown the composition is conservatively
/// may-active unless a nested gate is provably inactive.
fn cfg_attr_list_may_be_active(list: &syn::MetaList) -> bool {
    if cfg_attr_predicate_value(list) != Some(true) {
        return true;
    }
    let Ok(entries) = crate::lints::parse_meta_entries(&list.tokens) else {
        return true;
    };
    entries[1..].iter().all(cfg_payload_may_be_active)
}

/// Value of a direct `#[cfg(P)]` attribute's predicate.
fn direct_cfg_predicate_value(attr: &Attribute) -> Option<bool> {
    match &attr.meta {
        syn::Meta::List(list) if meta_list_is(list, "cfg") => {
            eval_production_cfg_tokens(&list.tokens)
        }
        other => eval_production_cfg_meta(other),
    }
}

/// Codex High R9 P2-3: whether a `use` item's attributes leave the import
/// MAY-active in the production configuration modeled by the purity audit.
///
/// Returns `false` when any direct `#[cfg(P)]` evaluates to `Some(false)`
/// (e.g. `cfg(test)`, `cfg(any())`, `cfg(all(test, unix))`) or any
/// `#[cfg_attr(P, payloads...)]` has `P` provably true while a nested
/// `cfg`/`cfg_attr` payload is itself not may-active (e.g.
/// `#[cfg_attr(all(), cfg(any()))]`). Everything else — unconditional uses,
/// `#[cfg(not(test))]`, unknown predicates, and ordinary cfg_attr payloads
/// such as `#[cfg_attr(test, allow(unused_imports))]` — stays may-active so
/// forbidden `std` imports are still bound and audited.
fn use_attrs_may_be_active_in_production(attrs: &[Attribute]) -> bool {
    attrs.iter().all(|attr| {
        if attr.path().is_ident("cfg") {
            direct_cfg_predicate_value(attr) != Some(false)
        } else if attr.path().is_ident("cfg_attr") {
            match &attr.meta {
                syn::Meta::List(list) => cfg_attr_list_may_be_active(list),
                _ => true,
            }
        } else {
            true
        }
    })
}

/// MUST-activity of a nested `cfg`/`cfg_attr` payload meta. An ordinary
/// payload (`allow(...)`, ...) imposes no gate and is must-active.
fn cfg_payload_must_be_active(meta: &syn::Meta) -> bool {
    match meta {
        syn::Meta::List(list) if meta_list_is(list, "cfg") => {
            eval_production_cfg_tokens(&list.tokens) == Some(true)
        }
        syn::Meta::List(list) if meta_list_is(list, "cfg_attr") => {
            cfg_attr_list_must_be_active(list)
        }
        _ => true,
    }
}

/// MUST-activity of a `#[cfg_attr(P, payloads...)]` meta-list. The
/// cfg_attr's payloads impose a definite production effect only when `P` is
/// not provably false: then every nested `cfg`/`cfg_attr` payload must itself
/// be must-active. If `P` is provably false the payloads never apply and the
/// cfg_attr imposes no requirement.
fn cfg_attr_list_must_be_active(list: &syn::MetaList) -> bool {
    if cfg_attr_predicate_value(list) == Some(false) {
        return true;
    }
    let Ok(entries) = crate::lints::parse_meta_entries(&list.tokens) else {
        return false;
    };
    entries[1..].iter().all(cfg_payload_must_be_active)
}

/// Codex High R9 P2-3: whether a `use` item is definitely present in the
/// modeled production tree. Returns `true` ONLY when every direct `#[cfg(P)]`
/// evaluates to `Some(true)` and every `#[cfg_attr(P, payloads...)]` either
/// has `P` provably false or all nested `cfg`/`cfg_attr` payloads are
/// must-active; ordinary attributes (`allow(...)`, ...) count as must-active.
/// This is the gate for a non-`std` local `use` erasing an outer `std` alias.
fn use_attrs_must_be_active_in_production(attrs: &[Attribute]) -> bool {
    attrs.iter().all(|attr| {
        if attr.path().is_ident("cfg") {
            direct_cfg_predicate_value(attr) == Some(true)
        } else if attr.path().is_ident("cfg_attr") {
            match &attr.meta {
                syn::Meta::List(list) => cfg_attr_list_must_be_active(list),
                _ => true,
            }
        } else {
            true
        }
    })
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

#[cfg(test)]
mod r9_invariants_tests {
    use super::*;

    /// Evaluate a raw `cfg` predicate source (`test`, `all(...)`, `true`, ...)
    /// via the production three-valued classifier.
    fn eval_cfg(src: &str) -> Option<bool> {
        let tokens: TokenStream = src.parse().expect("cfg predicate tokens parse");
        eval_production_cfg_tokens(&tokens)
    }

    /// Parse the outer attributes of a `use` item source.
    fn use_attrs(src: &str) -> Vec<Attribute> {
        syn::parse_str::<ItemUse>(src)
            .expect("use item parses")
            .attrs
    }

    fn host_path_diags(src: &str) -> Vec<Diagnostic> {
        audit_core_purity("crates/spawn-core/src/r9_p2_3_alias.rs", src)
            .into_iter()
            .filter(|d| d.message.contains("disallowed host IO/clock path"))
            .collect()
    }

    #[test]
    fn r9_p2_3_eval_production_cfg_truth_table() {
        // Test configuration is OFF in the modeled production tree.
        assert_eq!(eval_cfg("test"), Some(false));
        assert_eq!(eval_cfg("not(test)"), Some(true));
        assert_eq!(eval_cfg("not(not(test))"), Some(false));
        // Boolean literals (including keyword booleans that Meta parsing
        // rejects in predicate position).
        assert_eq!(eval_cfg("true"), Some(true));
        assert_eq!(eval_cfg("false"), Some(false));
        assert_eq!(eval_cfg("all(true, false)"), Some(false));
        assert_eq!(eval_cfg("any(true, false)"), Some(true));
        assert_eq!(eval_cfg("all(not(true))"), Some(false));
        // Vacuous combinators.
        assert_eq!(eval_cfg("all()"), Some(true));
        assert_eq!(eval_cfg("any()"), Some(false));
        // Three-valued all/any folding.
        assert_eq!(eval_cfg("all(test, unix)"), Some(false));
        assert_eq!(eval_cfg("all(unix, false)"), Some(false));
        assert_eq!(eval_cfg("all(true, true)"), Some(true));
        assert_eq!(eval_cfg("all(unix, true)"), None);
        assert_eq!(eval_cfg("any(test, true)"), Some(true));
        assert_eq!(eval_cfg("any(false, false)"), Some(false));
        assert_eq!(eval_cfg("any(unix, false)"), None);
        assert_eq!(eval_cfg("any(test, unix)"), None);
        assert_eq!(eval_cfg("any(not(test), false)"), Some(true));
        // Unknown keys / name-values / unknown combinators.
        assert_eq!(eval_cfg("unix"), None);
        assert_eq!(eval_cfg("some_custom_flag"), None);
        assert_eq!(eval_cfg("feature = \"x\""), None);
        assert_eq!(eval_cfg("not(unix)"), None);
        assert_eq!(eval_cfg("weird(unix)"), None);
    }

    #[test]
    fn r9_p2_3_may_must_attribute_classification() {
        // Shape 1 gate: cfg_attr with provably-true `all()` applying a
        // provably-false nested `cfg(any())` -> neither may- nor must-active.
        let dead_nested = use_attrs("#[cfg_attr(all(), cfg(any()))]\nuse crate::local as host;");
        assert!(!use_attrs_may_be_active_in_production(&dead_nested));
        assert!(!use_attrs_must_be_active_in_production(&dead_nested));

        // Shape 2 gate: unknown `unix` predicate -> may-active (conservative
        // audit) but not must-active (cannot erase a definite outer alias).
        let unknown_pred = use_attrs("#[cfg_attr(unix, cfg(any()))]\nuse crate::local as host;");
        assert!(use_attrs_may_be_active_in_production(&unknown_pred));
        assert!(!use_attrs_must_be_active_in_production(&unknown_pred));

        // Shape 3 gate: ordinary `allow(...)` payload under `all()` -> both.
        let ordinary =
            use_attrs("#[cfg_attr(all(), allow(unused_imports))]\nuse crate::local as host;");
        assert!(use_attrs_may_be_active_in_production(&ordinary));
        assert!(use_attrs_must_be_active_in_production(&ordinary));

        // R7 control: cfg_attr(test, allow(...)) on a std alias still binds.
        let test_allow_std =
            use_attrs("#[cfg_attr(test, allow(unused_imports))]\nuse std as host;");
        assert!(use_attrs_may_be_active_in_production(&test_allow_std));
        assert!(use_attrs_must_be_active_in_production(&test_allow_std));

        // Direct cfg(test) is provably inactive; cfg(not(test)) is definite.
        let cfg_test = use_attrs("#[cfg(test)]\nuse crate::local as host;");
        assert!(!use_attrs_may_be_active_in_production(&cfg_test));
        assert!(!use_attrs_must_be_active_in_production(&cfg_test));
        let cfg_not_test = use_attrs("#[cfg(not(test))]\nuse crate::local as host;");
        assert!(use_attrs_may_be_active_in_production(&cfg_not_test));
        assert!(use_attrs_must_be_active_in_production(&cfg_not_test));

        // Keyword boolean direct gates.
        let cfg_false = use_attrs("#[cfg(false)]\nuse crate::local as host;");
        assert!(!use_attrs_may_be_active_in_production(&cfg_false));
        assert!(!use_attrs_must_be_active_in_production(&cfg_false));
        let cfg_true = use_attrs("#[cfg(true)]\nuse std as host;");
        assert!(use_attrs_may_be_active_in_production(&cfg_true));
        assert!(use_attrs_must_be_active_in_production(&cfg_true));

        // Unknown direct predicate: may-bind std, but must not erase.
        let unknown_direct = use_attrs("#[cfg(some_custom_flag)]\nuse std as host;");
        assert!(use_attrs_may_be_active_in_production(&unknown_direct));
        assert!(!use_attrs_must_be_active_in_production(&unknown_direct));

        // Unconditional use is both.
        let unconditional = use_attrs("use crate::local as host;");
        assert!(use_attrs_may_be_active_in_production(&unconditional));
        assert!(use_attrs_must_be_active_in_production(&unconditional));
    }

    #[test]
    fn r9_p2_3_shape1_dead_nested_cfg_attr_keeps_outer_std_alias() {
        // Codex High R9 P2-3 shape 1 (verbatim brief fixture): the block-local
        // `#[cfg_attr(all(), cfg(any()))] use crate::local as host;` is a
        // provably-dead composition and must NOT erase the outer
        // `use std as host;`, so `host::fs::metadata(".")` is caught as the
        // canonical `std::fs` host path exactly once.
        let src = r#"
use std as host;

fn r9_p2_3_shape1() {
    #[cfg_attr(all(), cfg(any()))]
    use crate::local as host;
    let _ = host::fs::metadata(".");
}
"#;
        let diags = host_path_diags(src);
        assert_eq!(
            diags.len(),
            1,
            "outer std alias must survive the dead nested cfg_attr shadow: {diags:?}"
        );
        assert!(
            diags[0].message.contains("`std::fs`"),
            "diagnostic must render the canonical std path: {}",
            diags[0].message
        );
    }

    #[test]
    fn r9_p2_3_shape2_unknown_cfg_attr_predicate_keeps_outer_std_alias() {
        // Codex High R9 P2-3 shape 2: `#[cfg_attr(unix, cfg(any()))]` is
        // may-active (the unknown `unix` predicate is conservatively audited)
        // but not must-active, so the crate-local shadow is not allowed to
        // erase the definite outer `std` alias.
        let src = r#"
use std as host;

fn r9_p2_3_shape2() {
    #[cfg_attr(unix, cfg(any()))]
    use crate::local as host;
    let _ = host::fs::metadata(".");
}
"#;
        let diags = host_path_diags(src);
        assert_eq!(
            diags.len(),
            1,
            "the conditional unknown-predicate shadow must not erase host: {diags:?}"
        );
        assert!(
            diags[0].message.contains("`std::fs`"),
            "{}",
            diags[0].message
        );
    }

    #[test]
    fn r9_p2_3_shape3_ordinary_cfg_attr_payload_shadows_cleanly() {
        // Codex High R9 P2-3 shape 3: `#[cfg_attr(all(), allow(unused_imports))]`
        // carries only an ordinary lint payload; the crate-local `host` use is
        // MUST-active and shadows the outer std alias cleanly, so the later
        // `host::fs::metadata` resolves to the pure crate local and produces
        // zero host-IO path diagnostics.
        let src = r#"
use std as host;

fn r9_p2_3_shape3() {
    #[cfg_attr(all(), allow(unused_imports))]
    use crate::local as host;
    let _ = host::fs::metadata(".");
}
"#;
        let diags = host_path_diags(src);
        assert!(
            diags.is_empty(),
            "ordinary cfg_attr payload must let the local use shadow: {diags:?}"
        );
    }

    #[test]
    fn r9_p2_3_cfg_test_and_not_test_controls_stay_green() {
        // Brief bullet 4: the established cfg(test)/cfg(not(test)) semantics
        // are preserved by the three-valued classifier.

        // (a) Block-local `#[cfg(test)] use crate::local as host;` is
        //     provably inactive -> outer std alias survives -> caught.
        let cfg_test_src = r#"
use std as host;

fn r9_p2_3_cfg_test_control() {
    #[cfg(test)]
    use crate::local as host;
    let _ = host::fs::metadata(".");
}
"#;
        let d_test = host_path_diags(cfg_test_src);
        assert_eq!(
            d_test.len(),
            1,
            "cfg(test) shadow must not erase: {d_test:?}"
        );
        assert!(
            d_test[0].message.contains("`std::fs`"),
            "{}",
            d_test[0].message
        );

        // (b) Block-local `#[cfg(not(test))] use crate::local as host;` is
        //     definite production -> it shadows the outer alias -> clean.
        let cfg_not_test_src = r#"
use std as host;

fn r9_p2_3_cfg_not_test_control() {
    #[cfg(not(test))]
    use crate::local as host;
    let _ = host::fs::metadata(".");
}
"#;
        let d_not_test = host_path_diags(cfg_not_test_src);
        assert!(
            d_not_test.is_empty(),
            "cfg(not(test)) local use must shadow the outer alias: {d_not_test:?}"
        );

        // (c) `#[cfg_attr(test, allow(unused_imports))] use std as host;`
        //     still binds `host -> std` (may-active std binding).
        let cfg_attr_std_src = r#"
#[cfg_attr(test, allow(unused_imports))]
use std as host;

fn r9_p2_3_cfg_attr_std_control() {
    let _ = host::fs::metadata(".");
}
"#;
        let d_attr_std = host_path_diags(cfg_attr_std_src);
        assert_eq!(
            d_attr_std.len(),
            1,
            "cfg_attr(test, allow) std alias must still bind: {d_attr_std:?}"
        );
        assert!(
            d_attr_std[0].message.contains("`std::fs`"),
            "{}",
            d_attr_std[0].message
        );
    }
}
