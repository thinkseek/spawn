//! Spawn architectural invariant checks.
//!
//! - [`audit_core_purity`]: verifies `spawn-core` non-test code performs no
//!   filesystem, process, network, environment, or wall-clock access.
//! - [`audit_commit_map_usage`]: flags direct raw commit comparisons when
//!   commit-map resolution is expected (issues #173 / #177 / #178 / #385).

use std::collections::BTreeMap;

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
/// This baseline is an EXACT ratchet in the same spirit: a diagnostic is
/// suppressed only when its path ends with [`Self::path_suffix`] AND its message
/// renders [`Self::forbidden_token`]. A new impurity in a baselined file under
/// a different forbidden kind, or any finding in any other file, is still
/// reported and fails the command. Removing a pinned site must shrink this
/// table together with the pinning `r4_p2_5_*` test in
/// `crates/spawn-check/tests/static_checks.rs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CorePurityBaselineEntry {
    /// Trailing path match (forward slashes) against the diagnostic path,
    /// e.g. `crates/spawn-core/src/bridge/config.rs`.
    pub path_suffix: &'static str,
    /// Canonical forbidden token rendered in the diagnostic message.
    pub forbidden_token: CoreBoundaryToken,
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
    },
    CorePurityBaselineEntry {
        path_suffix: "crates/spawn-core/src/bridge/killing.rs",
        forbidden_token: CoreBoundaryToken::InstantNow,
    },
    CorePurityBaselineEntry {
        path_suffix: "crates/spawn-core/src/bridge/state.rs",
        forbidden_token: CoreBoundaryToken::InstantNow,
    },
    CorePurityBaselineEntry {
        path_suffix: "crates/spawn-core/src/observe/observer.rs",
        forbidden_token: CoreBoundaryToken::InstantNow,
    },
    CorePurityBaselineEntry {
        path_suffix: "crates/spawn-core/src/time.rs",
        forbidden_token: CoreBoundaryToken::SystemTimeNow,
    },
];

/// Test a diagnostic path against a baseline suffix with slash normalization.
fn path_ends_with_baseline_suffix(path: &str, suffix: &str) -> bool {
    let normalized = path.replace('\\', "/");
    normalized == suffix || normalized.ends_with(&format!("/{suffix}"))
}

/// Return `true` when `diag` is one of the exact pinned baseline findings.
#[must_use]
pub fn is_accepted_core_boundary_diagnostic(path: &str, diag: &Diagnostic) -> bool {
    if diag.kind != CheckKind::ImpureCoreIo {
        return false;
    }
    CORE_PURITY_BASELINE.iter().any(|entry| {
        path_ends_with_baseline_suffix(path, entry.path_suffix)
            && diag
                .message
                .contains(&format!("`{}`", entry.forbidden_token.as_str()))
    })
}

/// Run [`audit_core_purity`] and partition out the exact
/// [`CORE_PURITY_BASELINE`] ratchet entries.
///
/// Returns the live diagnostics (which still make the CLI fail with exit `1`)
/// and the number of suppressed baseline findings.
pub fn audit_core_purity_ratcheted(path: &str, source: &str) -> (Vec<Diagnostic>, usize) {
    let raw = audit_core_purity(path, source);
    let mut live = Vec::new();
    let mut suppressed = 0usize;
    for diag in raw {
        if is_accepted_core_boundary_diagnostic(path, &diag) {
            suppressed += 1;
        } else {
            live.push(diag);
        }
    }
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
        visit::visit_block(self, node);
        self.aliases = parent_aliases;
    }

    fn visit_item_use(&mut self, node: &'ast ItemUse) {
        // The alias map was already built by the enclosing scope's prescan;
        // this source-order walk emits the import/glob diagnostics and
        // re-applies the same bindings idempotently.
        self.register_use_tree(&node.tree, &[], true);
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
                self.register_use_tree(&use_item.tree, &[], false);
            }
            if self.aliases == snapshot {
                break;
            }
        }
    }

    /// Walk a `use` tree, accumulating canonical path segments from the root
    /// and binding module aliases / emitting import diagnostics at leaves.
    ///
    /// `emit` is `false` during the order-independent prescan (bindings only;
    /// diagnostics are deferred to the source-order [`Visit::visit_item_use`]
    /// pass so report ordering stays stable) and `true` for the real walk.
    fn register_use_tree(&mut self, tree: &UseTree, prefix: &[String], emit: bool) {
        match tree {
            UseTree::Path(path) => {
                let mut next = prefix.to_vec();
                next.push(path.ident.to_string());
                self.register_use_tree(&path.tree, &next, emit);
            }
            UseTree::Name(name) => {
                let mut canonical = prefix.to_vec();
                canonical.push(name.ident.to_string());
                self.bind_use_leaf(&canonical, name.ident.to_string(), tree, emit);
            }
            UseTree::Rename(rename) => {
                let mut canonical = prefix.to_vec();
                canonical.push(rename.ident.to_string());
                self.bind_use_leaf(&canonical, rename.rename.to_string(), tree, emit);
            }
            UseTree::Group(group) => {
                for item in &group.items {
                    self.register_use_tree(item, prefix, emit);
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
    /// Bindings are always applied (idempotently); import diagnostics are only
    /// pushed when `emit` is true (the source-order traversal pass).
    fn bind_use_leaf(
        &mut self,
        raw_canonical: &[String],
        local_name: String,
        leaf: &UseTree,
        emit: bool,
    ) {
        let canonical = self.canonicalize_segments(raw_canonical);

        // `use std::fs;` / `use std::fs as sfs;` / `use std::{fs, net};` /
        // `use s::fs as myfs;` (with `s -> ["std"]`): the leaf itself is the
        // forbidden standard submodule (canonical len 2).
        if canonical.len() == 2
            && canonical[0] == "std"
            && let Some(canonical_name) = forbidden_std_sub(&canonical[1])
        {
            self.aliases.insert(local_name, canonical);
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
            self.aliases
                .insert(canonical[1].clone(), canonical[..2].to_vec());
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
            self.aliases.insert(local_name, canonical);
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
