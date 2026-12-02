//! Spawn architectural invariant checks.
//!
//! - [`audit_core_purity`]: verifies `spawn-core` non-test code performs no
//!   filesystem, process, network, environment, or wall-clock access.
//! - [`audit_commit_map_usage`]: flags direct raw commit comparisons when
//!   commit-map resolution is expected (issues #173 / #177 / #178 / #385).

use std::collections::BTreeMap;

use syn::spanned::Spanned;
use syn::visit::{self, Visit};
use syn::{Attribute, BinOp, Expr, ExprBinary, ExprCall, ExprPath, ItemFn, ItemMod, Path, UseTree};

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
    fn visit_item_mod(&mut self, node: &'ast ItemMod) {
        if has_cfg_test(&node.attrs) {
            return;
        }
        // Codex High R2 P2-4: aliases bound by `use` inside a module are
        // local to that module. Visit the module body with a fresh alias map
        // and restore the parent map afterwards, so `use std::fs;` in `mod a`
        // (or `mod tests`) can never resolve bare paths in a sibling `mod b`.
        let parent_aliases = std::mem::take(&mut self.aliases);
        visit::visit_item_mod(self, node);
        self.aliases = parent_aliases;
    }

    fn visit_item_fn(&mut self, node: &'ast ItemFn) {
        if has_cfg_test(&node.attrs) {
            return;
        }
        visit::visit_item_fn(self, node);
    }

    fn visit_item_use(&mut self, node: &'ast syn::ItemUse) {
        self.register_use_tree(&node.tree, &[]);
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

impl PurityVisitor<'_> {
    /// Walk a `use` tree, accumulating canonical path segments from the root
    /// and binding module aliases / emitting import diagnostics at leaves.
    fn register_use_tree(&mut self, tree: &UseTree, prefix: &[String]) {
        match tree {
            UseTree::Path(path) => {
                let mut next = prefix.to_vec();
                next.push(path.ident.to_string());
                self.register_use_tree(&path.tree, &next);
            }
            UseTree::Name(name) => {
                let mut canonical = prefix.to_vec();
                canonical.push(name.ident.to_string());
                self.bind_use_leaf(&canonical, name.ident.to_string(), tree);
            }
            UseTree::Rename(rename) => {
                let mut canonical = prefix.to_vec();
                canonical.push(rename.ident.to_string());
                self.bind_use_leaf(&canonical, rename.rename.to_string(), tree);
            }
            UseTree::Group(group) => {
                for item in &group.items {
                    self.register_use_tree(item, prefix);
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
    fn bind_use_leaf(&mut self, raw_canonical: &[String], local_name: String, leaf: &UseTree) {
        let canonical = self.canonicalize_segments(raw_canonical);

        // `use std::fs;` / `use std::fs as sfs;` / `use std::{fs, net};` /
        // `use s::fs as myfs;` (with `s -> ["std"]`): the leaf itself is the
        // forbidden standard submodule (canonical len 2).
        if canonical.len() == 2
            && canonical[0] == "std"
            && let Some(canonical_name) = forbidden_std_sub(&canonical[1])
        {
            self.aliases.insert(local_name, canonical);
            self.push_import_diag(leaf, &canonical_name);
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
            self.push_import_diag(leaf, &canonical_name);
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
