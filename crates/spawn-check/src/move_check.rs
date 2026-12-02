//! Native Rust token-stream pure-move verifier superseding `scripts/move-check.py`.
//!
//! Verifies that a refactor splitting one Rust source file (`base_source` ->
//! `head_source` + `added_files`) moves items cleanly without altering tokens,
//! allowing only header `use`/`mod` declarations, `#[cfg(test)]` attributes,
//! optional `pub(super)` / `pub(crate)` visibility promotion on moved items,
//! and rustfmt trailing-comma normalization.

use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;

use proc_macro2::{Delimiter, TokenStream, TokenTree};
use serde::{Deserialize, Serialize};
use syn::spanned::Spanned;
use syn::visit::{self, Visit};
use syn::{Expr, ExprClosure, Item, Stmt};

/// Non-fatal review flag emitted by [`verify_pure_move`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MoveFlag {
    /// File or item context.
    pub location: String,
    /// Explanation of the flagged construct.
    pub message: String,
}

/// Hard failure proving a refactor changed code beyond a pure move.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MoveViolation {
    /// File path or comparison phase.
    pub location: String,
    /// Explanation of the discrepancy.
    pub message: String,
}

/// Outcome of verifying a pure-move refactor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MoveCheckReport {
    /// True iff zero violations were found.
    pub ok: bool,
    /// Violations preventing pure-move acceptance.
    pub violations: Vec<MoveViolation>,
    /// Advisory review flags (e.g. `super::` depth shift, glob re-exports).
    pub flags: Vec<MoveFlag>,
    /// Number of items verified as moved verbatim.
    pub moved_items: usize,
}

/// One record from `git diff --raw -z --no-renames <base> <head>`.
///
/// The NUL-terminated wire format is
/// `:<src_mode> <dst_mode> <src_oid> <dst_oid> <status>\0<path>\0`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawDiffRecord {
    /// Git mode of the path on the base side (`000000` when absent).
    pub src_mode: String,
    /// Git mode of the path on the head side (`000000` when absent).
    pub dst_mode: String,
    /// Base blob OID (may be abbreviated by git).
    pub src_oid: String,
    /// Head blob OID (may be abbreviated by git).
    pub dst_oid: String,
    /// Diff status (`A`, `M`, `D`, ...; renames are disabled).
    pub status: String,
    /// Repository-relative path (raw bytes, no quoting with `-z`).
    pub path: String,
}

/// Parse the stdout of `git diff --raw -z --no-renames`.
///
/// Unlike the tab/newline `--raw` format, `-z` separates the header and the
/// path with NUL bytes and emits no C-style quoting.
pub fn parse_raw_diff_z(output: &[u8]) -> Result<Vec<RawDiffRecord>, String> {
    let text = String::from_utf8_lossy(output);
    let mut fields = text.split('\0');
    let mut records = Vec::new();
    while let Some(header) = fields.next() {
        if header.is_empty() {
            continue;
        }
        let path = fields
            .next()
            .ok_or_else(|| format!("raw diff record header without path: {header:?}"))?;
        let header = header.strip_prefix(':').unwrap_or(header);
        let parts: Vec<&str> = header.split_whitespace().collect();
        if parts.len() < 5 {
            return Err(format!("malformed raw diff record header: {header:?}"));
        }
        records.push(RawDiffRecord {
            src_mode: parts[0].to_string(),
            dst_mode: parts[1].to_string(),
            src_oid: parts[2].to_string(),
            dst_oid: parts[3].to_string(),
            status: parts[4].to_string(),
            path: path.to_string(),
        });
    }
    Ok(records)
}

/// Whether a git mode denotes a regular (or absent) path that may be read as
/// Rust source.
///
/// `120000` (symlink) and `160000` (gitlink/submodule) are rejected: a symlink
/// target string must never be fed to the Rust parser as source.
pub fn is_regular_diff_mode(mode: &str) -> bool {
    matches!(mode, "000000" | "100644" | "100755")
}

/// Directory in which a non-root declaring file's child modules live.
///
/// Rust module layout rules:
/// - a crate root named `lib.rs`/`main.rs` resolves `mod foo;` relative to its
///   own parent directory (`src/foo.rs`, `src/foo/mod.rs`);
/// - a `mod.rs` file resolves children relative to its own parent directory
///   (`src/foo/mod.rs` -> `src/foo/bar.rs`);
/// - any other `dir/<stem>.rs` is itself a module named `<stem>`, so its child
///   modules live in `dir/<stem>/` (`src/big.rs` -> `src/big/foo.rs`).
pub fn module_directory(declaring_path: &str) -> String {
    let normalized = declaring_path.replace('\\', "/");
    let (parent, file_name) = match normalized.rsplit_once('/') {
        Some((dir, name)) => (dir, name),
        None => ("", normalized.as_str()),
    };
    let stem = file_name.trim_end_matches(".rs");
    if stem == "lib" || stem == "main" || file_name == "mod.rs" {
        parent.to_string()
    } else if parent.is_empty() {
        stem.to_string()
    } else {
        format!("{parent}/{stem}")
    }
}

/// Lexically normalize a repo-relative path, rejecting any `..` component that
/// would escape the repository root.
fn normalize_repo_relative(path: &str) -> Result<String, String> {
    let mut stack: Vec<&str> = Vec::new();
    for component in path.split('/') {
        if component.is_empty() || component == "." {
            continue;
        }
        if component == ".." {
            if stack.pop().is_none() {
                return Err(format!(
                    "path `{path}` escapes the repository root via `..`"
                ));
            }
        } else {
            stack.push(component);
        }
    }
    Ok(stack.join("/"))
}

/// Resolve the EXACT repository-relative candidate paths for a `mod <name>;`
/// declaration.
///
/// With an explicit `#[path = "..."]`, the path is normalized relative to the
/// declaring file's parent directory (rustc semantics). Without one, the default
/// layout uses [`module_directory`] and yields `<module_dir>/<name>.rs` and
/// `<module_dir>/<name>/mod.rs`.
///
/// The caller must require the added file path to equal one of these candidates
/// exactly; loose suffix matching (which would accept `notfoo.rs` for `foo`) is
/// forbidden.
pub fn resolve_mod_candidates(
    declaring_path: &str,
    mod_name: &str,
    path_attr: Option<&str>,
) -> Result<Vec<String>, String> {
    if mod_name.is_empty() || mod_name.contains('/') || mod_name.contains("..") {
        return Err(format!("invalid module name `{mod_name}`"));
    }
    if let Some(attr_path) = path_attr {
        let attr_path = attr_path.trim();
        if attr_path.is_empty() {
            return Err("`#[path = \"\"]` is empty".to_string());
        }
        let file_parent = declaring_path
            .replace('\\', "/")
            .rsplit_once('/')
            .map_or_else(String::new, |(dir, _)| dir.to_string());
        let joined = if attr_path.starts_with('/') {
            attr_path.trim_start_matches('/').to_string()
        } else if file_parent.is_empty() {
            attr_path.to_string()
        } else {
            format!("{file_parent}/{attr_path}")
        };
        let normalized = normalize_repo_relative(&joined)?;
        return Ok(vec![normalized]);
    }
    let module_dir = module_directory(declaring_path);
    Ok(vec![
        if module_dir.is_empty() {
            format!("{mod_name}.rs")
        } else {
            format!("{module_dir}/{mod_name}.rs")
        },
        if module_dir.is_empty() {
            format!("{mod_name}/mod.rs")
        } else {
            format!("{module_dir}/{mod_name}/mod.rs")
        },
    ])
}

/// Render a file's non-doc inner attributes (`#![...]`) as a comparable
/// signature. Doc comments (`#![doc = "..."]`, `//!`) are ignored so comment-only
/// updates do not count as policy changes.
pub fn file_inner_attr_signature(source: &str) -> Result<Vec<String>, MoveViolation> {
    let file = syn::parse_file(source).map_err(|err| MoveViolation {
        location: "<source>".to_string(),
        message: format!("parse error: {err}"),
    })?;
    let mut signature = Vec::new();
    for attr in &file.attrs {
        if attr.path().is_ident("doc") {
            continue;
        }
        // Render the exact source span of the inner attribute (including
        // `#!` and brackets), whitespace-normalized for stable comparison.
        let rendered = crate::slice_span(source, attr.span())
            .unwrap_or_default()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        signature.push(rendered);
    }
    Ok(signature)
}

/// Head-side `mod <name>;` declaration information used for exact matching.
#[derive(Debug, Clone)]
struct HeadModDecl {
    /// Whitespace-normalized full item token vector (attrs + `mod name;`).
    raw_tokens: Vec<String>,
    /// Explicit `#[path = "..."]` value, if any.
    path_attr: Option<String>,
}

#[derive(Debug, Clone)]
enum ItemKind {
    HeaderUse,
    HeaderModDecl {
        name: String,
        /// Explicit `#[path = "..."]` value on the declaration, if any.
        path_attr: Option<String>,
    },
    InlineMod {
        name: String,
        body_tokens: Vec<String>,
    },
    MovedBody {
        tokens: Vec<String>,
        visibility_stripped: Vec<String>,
    },
}

#[derive(Debug, Clone)]
struct ParsedItem {
    label: String,
    kind: ItemKind,
    raw_tokens: Vec<String>,
    is_glob_use: bool,
    non_test_attrs: Vec<String>,
}

/// Verify that `(head_source, added_files)` is a pure token-preserving split of `base_source`.
///
/// `source_path` is the repository-relative path of the declaring source file
/// (the `move-check` `<source>` positional), used for exact Rust module
/// resolution (`mod foo;` -> `<module_dir>/foo.rs`).
pub fn verify_pure_move(
    source_path: &str,
    base_source: &str,
    head_source: &str,
    added_files: &[(&str, &str)],
) -> MoveCheckReport {
    let mut violations = Vec::new();
    let mut flags = Vec::new();

    // Normalize the declaring path once so `./src/big.rs` and `src/big.rs`
    // resolve to the same repo-relative module candidates.
    let source_path = match normalize_repo_relative(source_path.replace('\\', "/").as_str()) {
        Ok(normalized) => normalized,
        Err(message) => {
            violations.push(MoveViolation {
                location: source_path.to_string(),
                message,
            });
            return failure_report(violations, flags);
        }
    };

    // P1-5: file-level inner attributes of the declared source must be
    // identical on both sides (doc-only inner attributes are ignored).
    match (
        file_inner_attr_signature(base_source),
        file_inner_attr_signature(head_source),
    ) {
        (Ok(base_attrs), Ok(head_attrs)) => {
            if base_attrs != head_attrs {
                violations.push(MoveViolation {
                    location: source_path.clone(),
                    message: format!(
                        "file-level inner attributes changed between base and head \
                         (base={base_attrs:?}, head={head_attrs:?}); move `#![...]` \
                         attributes only together with the item they belong to"
                    ),
                });
            }
        }
        (Err(v), _) | (_, Err(v)) => violations.push(v),
    }

    let Ok(base_items) = extract_items("base", base_source).map_err(|v| violations.push(v)) else {
        return failure_report(violations, flags);
    };
    let Ok(head_items) = extract_items("head", head_source).map_err(|v| violations.push(v)) else {
        return failure_report(violations, flags);
    };

    let added_map = load_added_files(added_files, &mut violations);
    if !violations.is_empty() {
        return failure_report(violations, flags);
    }

    let head = collect_head_items(&base_items, &head_items, &mut flags);
    let base_remaining = match_head_against_base(
        &base_items,
        &head.kept_items,
        &head.use_tokens,
        &head.mod_decls,
        &mut flags,
        &mut violations,
    );
    let added_body_items = flatten_added_items(&added_map, &mut flags);
    let moved_items = match_removed_base_items(
        &source_path,
        &base_remaining,
        &head.mod_decls,
        &added_map,
        &added_body_items,
        &mut flags,
        &mut violations,
    );

    MoveCheckReport {
        ok: violations.is_empty(),
        violations,
        flags,
        moved_items,
    }
}

/// Build a failed report carrying the collected diagnostics and zero moves.
fn failure_report(violations: Vec<MoveViolation>, flags: Vec<MoveFlag>) -> MoveCheckReport {
    MoveCheckReport {
        ok: false,
        violations,
        flags,
        moved_items: 0,
    }
}

/// Audit each newly added file (P1-5 inner-attribute policy) and classify its
/// items, returning `(path, items)` pairs in input order.
fn load_added_files<'a>(
    added_files: &'a [(&'a str, &'a str)],
    violations: &mut Vec<MoveViolation>,
) -> Vec<(&'a str, Vec<ParsedItem>)> {
    let mut added_map = Vec::with_capacity(added_files.len());
    for (path, text) in added_files {
        // A newly added file may not introduce non-doc file-level inner
        // attributes (`#![cfg(any())]`, `#![allow(...)]`, ...). Such policy
        // attributes must stay on the declaring source or be reviewed.
        match file_inner_attr_signature(text) {
            Ok(inner_attrs) if !inner_attrs.is_empty() => {
                violations.push(MoveViolation {
                    location: (*path).to_string(),
                    message: format!(
                        "added file carries file-level inner attribute(s) {inner_attrs:?}; \
                         non-doc `#![...]` attributes in moved files are rejected"
                    ),
                });
            }
            Err(v) => violations.push(v),
            Ok(_) => {}
        }
        match extract_items(path, text) {
            Ok(items) => added_map.push((*path, items)),
            Err(v) => violations.push(v),
        }
    }
    added_map
}

/// Head-side item collections produced by [`collect_head_items`].
struct HeadCollection {
    /// Raw token vectors of unchanged inline modules / moved bodies kept in head.
    kept_items: Vec<Vec<String>>,
    /// Out-of-line `mod name;` declarations keyed by module name.
    mod_decls: BTreeMap<String, HeadModDecl>,
    /// Raw token vectors of head `use` declarations.
    use_tokens: BTreeSet<Vec<String>>,
}

fn collect_head_items(
    base_items: &[ParsedItem],
    head_items: &[ParsedItem],
    flags: &mut Vec<MoveFlag>,
) -> HeadCollection {
    let base_headers: BTreeSet<&Vec<String>> = base_items
        .iter()
        .filter(|item| {
            matches!(
                item.kind,
                ItemKind::HeaderUse | ItemKind::HeaderModDecl { .. }
            )
        })
        .map(|item| &item.raw_tokens)
        .collect();
    let mut head_kept = Vec::new();
    let mut head_mod_decls: BTreeMap<String, HeadModDecl> = BTreeMap::new();
    let mut head_use_tokens = BTreeSet::new();
    for item in head_items {
        let is_new_header = !base_headers.contains(&item.raw_tokens);
        match &item.kind {
            ItemKind::HeaderUse => {
                head_use_tokens.insert(item.raw_tokens.clone());
                if is_new_header && item.is_glob_use {
                    flags.push(MoveFlag {
                        location: "head".to_string(),
                        message: format!("glob import added: `{}`", item.label),
                    });
                }
                if is_new_header {
                    for attr in &item.non_test_attrs {
                        flags.push(MoveFlag {
                            location: "head".to_string(),
                            message: format!("attribute other than #[cfg(test)] added: {attr}"),
                        });
                    }
                }
            }
            ItemKind::HeaderModDecl { name, path_attr } => {
                head_mod_decls.insert(
                    name.clone(),
                    HeadModDecl {
                        raw_tokens: item.raw_tokens.clone(),
                        path_attr: path_attr.clone(),
                    },
                );
                if is_new_header {
                    for attr in &item.non_test_attrs {
                        flags.push(MoveFlag {
                            location: "head".to_string(),
                            message: format!("attribute other than #[cfg(test)] added: {attr}"),
                        });
                    }
                }
            }
            ItemKind::InlineMod { .. } | ItemKind::MovedBody { .. } => {
                head_kept.push(item.raw_tokens.clone());
            }
        }
    }
    HeadCollection {
        kept_items: head_kept,
        mod_decls: head_mod_decls,
        use_tokens: head_use_tokens,
    }
}

fn match_head_against_base<'a>(
    base_items: &'a [ParsedItem],
    head_kept: &[Vec<String>],
    head_use_tokens: &BTreeSet<Vec<String>>,
    head_mod_decls: &BTreeMap<String, HeadModDecl>,
    flags: &mut Vec<MoveFlag>,
    violations: &mut Vec<MoveViolation>,
) -> Vec<&'a ParsedItem> {
    let mut base_remaining = Vec::new();
    let mut used_head = vec![false; head_kept.len()];
    for b_item in base_items {
        if let Some(pos) = head_kept
            .iter()
            .enumerate()
            .position(|(i, tok)| !used_head[i] && tok == &b_item.raw_tokens)
        {
            used_head[pos] = true;
            continue;
        }
        match &b_item.kind {
            ItemKind::HeaderUse => {
                if !head_use_tokens.contains(&b_item.raw_tokens) {
                    flags.push(MoveFlag {
                        location: "head".to_string(),
                        message: format!("import removed: {}", b_item.label),
                    });
                }
            }
            ItemKind::HeaderModDecl { name, .. } => {
                // P1-6: an unchanged out-of-line `mod name;` (identical normalized
                // tokens including attrs/visibility) is still present in head.
                // Match it against the head declaration set BEFORE declaring it
                // missing; splitting another item must not break the build.
                let unchanged = head_mod_decls
                    .values()
                    .any(|decl| decl.raw_tokens == b_item.raw_tokens);
                if unchanged {
                    continue;
                }
                violations.push(MoveViolation {
                    location: "head".to_string(),
                    message: format!("existing `mod {name};` declaration disappeared from source"),
                });
            }
            ItemKind::InlineMod { .. } | ItemKind::MovedBody { .. } => {
                base_remaining.push(b_item);
            }
        }
    }
    for (i, used) in used_head.iter().enumerate() {
        if !used {
            let preview = head_kept[i]
                .iter()
                .take(6)
                .cloned()
                .collect::<Vec<_>>()
                .join(" ");
            violations.push(MoveViolation {
                location: "head".to_string(),
                message: format!("head added what is not mod/use: `{preview}`"),
            });
        }
    }
    base_remaining
}

fn flatten_added_items<'a>(
    added_map: &'a [(&'a str, Vec<ParsedItem>)],
    flags: &mut Vec<MoveFlag>,
) -> Vec<(&'a str, &'a ParsedItem)> {
    let mut added_body_items = Vec::new();
    for (path, items) in added_map {
        for item in items {
            match &item.kind {
                ItemKind::HeaderUse | ItemKind::HeaderModDecl { .. } => {
                    if item.is_glob_use {
                        flags.push(MoveFlag {
                            location: (*path).to_string(),
                            message: format!("glob import added in moved file: `{}`", item.label),
                        });
                    }
                    for attr in &item.non_test_attrs {
                        flags.push(MoveFlag {
                            location: (*path).to_string(),
                            message: format!("attribute other than #[cfg(test)] added: {attr}"),
                        });
                    }
                }
                ItemKind::InlineMod { .. } | ItemKind::MovedBody { .. } => {
                    added_body_items.push((*path, item));
                }
            }
        }
    }
    added_body_items
}

fn match_removed_base_items(
    source_path: &str,
    base_remaining: &[&ParsedItem],
    head_mod_decls: &BTreeMap<String, HeadModDecl>,
    added_map: &[(&str, Vec<ParsedItem>)],
    added_body_items: &[(&str, &ParsedItem)],
    flags: &mut Vec<MoveFlag>,
    violations: &mut Vec<MoveViolation>,
) -> usize {
    let mut matched_added = vec![false; added_body_items.len()];
    let mut moved_items = 0usize;

    for base_item in base_remaining {
        match &base_item.kind {
            ItemKind::InlineMod { name, body_tokens } => {
                let mut ctx = InlineModCtx {
                    source_path,
                    head_mod_decls,
                    added_map,
                    added_body_items,
                    matched_added: &mut matched_added,
                };
                if match_inline_mod(&mut ctx, name, body_tokens, violations) {
                    moved_items += 1;
                }
            }
            ItemKind::MovedBody {
                tokens,
                visibility_stripped,
            } => {
                if match_moved_body(
                    &base_item.label,
                    tokens,
                    visibility_stripped,
                    added_body_items,
                    &mut matched_added,
                    flags,
                    violations,
                ) {
                    moved_items += 1;
                }
            }
            ItemKind::HeaderUse | ItemKind::HeaderModDecl { .. } => {}
        }
    }

    for (idx, used) in matched_added.iter().enumerate() {
        if !used {
            let (path, item) = added_body_items[idx];
            violations.push(MoveViolation {
                location: path.to_string(),
                message: format!("added item `{}` not moved from source", item.label),
            });
        }
    }
    moved_items
}

/// Immutable resolution context plus the per-run matched-item bitmap for
/// matching one moved inline module.
struct InlineModCtx<'a> {
    /// Repository-relative path of the declaring source file.
    source_path: &'a str,
    /// Head-side `mod name;` declarations.
    head_mod_decls: &'a BTreeMap<String, HeadModDecl>,
    /// All added files with their classified items.
    added_map: &'a [(&'a str, Vec<ParsedItem>)],
    /// Flattened added body items with their source path.
    added_body_items: &'a [(&'a str, &'a ParsedItem)],
    /// Bitmap of `added_body_items` already claimed by another base item.
    matched_added: &'a mut [bool],
}

fn match_inline_mod(
    ctx: &mut InlineModCtx<'_>,
    name: &str,
    body_tokens: &[String],
    violations: &mut Vec<MoveViolation>,
) -> bool {
    let Some(head_decl) = ctx.head_mod_decls.get(name) else {
        violations.push(MoveViolation {
            location: "head".to_string(),
            message: format!("inline `mod {name}` removed without adding `mod {name};` to source"),
        });
        return false;
    };
    // P1-3: resolve the EXACT repo-relative file path(s) rustc would use for
    // this declaration, honoring `#[path]` and the declaring file's layout.
    let candidates =
        match resolve_mod_candidates(ctx.source_path, name, head_decl.path_attr.as_deref()) {
            Ok(candidates) => candidates,
            Err(message) => {
                violations.push(MoveViolation {
                    location: "head".to_string(),
                    message,
                });
                return false;
            }
        };
    let Some((target_path, target_items)) = ctx
        .added_map
        .iter()
        .find(|(path, _)| candidates.iter().any(|candidate| candidate == path))
    else {
        let path_note = head_decl
            .path_attr
            .as_deref()
            .map_or_else(String::new, |p| format!(" with #[path = \"{p}\"]"));
        violations.push(MoveViolation {
            location: format!("{name}.rs"),
            message: format!(
                "missing added module file for moved `mod {name}`; expected exactly one of \
                 {candidates:?} (resolved from `{}`{path_note})",
                ctx.source_path
            ),
        });
        return false;
    };
    let mut combined_target_tokens = Vec::new();
    for t_item in target_items {
        if !matches!(
            t_item.kind,
            ItemKind::HeaderUse | ItemKind::HeaderModDecl { .. }
        ) {
            combined_target_tokens.extend(t_item.raw_tokens.iter().cloned());
        }
    }
    if combined_target_tokens == body_tokens {
        for (idx, (path, _)) in ctx.added_body_items.iter().enumerate() {
            if path == target_path {
                ctx.matched_added[idx] = true;
            }
        }
        true
    } else {
        violations.push(MoveViolation {
            location: (*target_path).to_string(),
            message: format!("tokens of moved `mod {name}` do not match original inline module"),
        });
        false
    }
}

fn match_moved_body(
    label: &str,
    tokens: &[String],
    visibility_stripped: &[String],
    added_body_items: &[(&str, &ParsedItem)],
    matched_added: &mut [bool],
    flags: &mut Vec<MoveFlag>,
    violations: &mut Vec<MoveViolation>,
) -> bool {
    let found = added_body_items
        .iter()
        .enumerate()
        .position(|(idx, (_, cand))| {
            if matched_added[idx] {
                return false;
            }
            if cand.raw_tokens == tokens {
                return true;
            }
            matches!(
                &cand.kind,
                ItemKind::MovedBody {
                    visibility_stripped: cand_stripped,
                    ..
                } if cand_stripped == visibility_stripped
            )
        });
    if let Some(idx) = found {
        matched_added[idx] = true;
        if tokens.iter().any(|t| t == "super" || t == "self") {
            flags.push(MoveFlag {
                location: added_body_items[idx].0.to_string(),
                message: format!(
                    "moved item `{label}` contains `super::` or `self::`; verify module depth"
                ),
            });
        }
        true
    } else {
        violations.push(MoveViolation {
            location: "base".to_string(),
            message: format!("removed item `{label}` not found verbatim in any added file"),
        });
        false
    }
}

fn extract_items(location: &str, source: &str) -> Result<Vec<ParsedItem>, MoveViolation> {
    let file = syn::parse_file(source).map_err(|err| MoveViolation {
        location: location.to_string(),
        message: format!("parse error: {err}"),
    })?;
    let mut items = Vec::with_capacity(file.items.len());
    for item in file.items {
        items.push(classify_item(source, item));
    }
    Ok(items)
}

fn classify_item(source: &str, item: Item) -> ParsedItem {
    let raw_tokens = normalize_item_tokens(source, &item);
    match item {
        Item::Use(item_use) => {
            let is_glob = item_use_has_glob(&item_use.tree);
            let non_test_attrs = collect_non_test_attrs(source, &item_use.attrs);
            let label = item_use_summary(source, &item_use);
            ParsedItem {
                label,
                kind: ItemKind::HeaderUse,
                raw_tokens,
                is_glob_use: is_glob,
                non_test_attrs,
            }
        }
        Item::Mod(item_mod) => {
            let name = item_mod.ident.to_string();
            let non_test_attrs = collect_non_test_attrs(source, &item_mod.attrs);
            if let Some((_, content)) = item_mod.content {
                let mut body_tokens = Vec::new();
                for sub in content {
                    if !matches!(sub, Item::Use(_) | Item::Mod(_)) {
                        body_tokens.extend(normalize_item_tokens(source, &sub));
                    } else if let Item::Mod(ref sub_mod) = sub
                        && sub_mod.content.is_some()
                    {
                        body_tokens.extend(normalize_item_tokens(source, &sub));
                    }
                }
                ParsedItem {
                    label: format!("mod {name}"),
                    kind: ItemKind::InlineMod { name, body_tokens },
                    raw_tokens,
                    is_glob_use: false,
                    non_test_attrs,
                }
            } else {
                let path_attr = extract_path_attr(&item_mod.attrs);
                ParsedItem {
                    label: format!("mod {name};"),
                    kind: ItemKind::HeaderModDecl { name, path_attr },
                    raw_tokens,
                    is_glob_use: false,
                    non_test_attrs,
                }
            }
        }
        other => {
            let label = item_label(&other);
            let stripped = strip_promoted_visibility_tokens(&raw_tokens);
            ParsedItem {
                label,
                kind: ItemKind::MovedBody {
                    tokens: raw_tokens.clone(),
                    visibility_stripped: stripped,
                },
                raw_tokens,
                is_glob_use: false,
                non_test_attrs: Vec::new(),
            }
        }
    }
}

fn strip_promoted_visibility_tokens(tokens: &[String]) -> Vec<String> {
    // Skip any leading outer attributes `# [ ... ]` before checking for `pub(super)` / `pub(crate)`.
    let mut idx = 0usize;
    while idx + 1 < tokens.len() && tokens[idx] == "#" && tokens[idx + 1] == "[" {
        idx += 2;
        let mut depth = 1usize;
        while idx < tokens.len() && depth > 0 {
            if tokens[idx] == "[" {
                depth += 1;
            } else if tokens[idx] == "]" {
                depth -= 1;
            }
            idx += 1;
        }
    }
    if idx + 3 < tokens.len()
        && tokens[idx] == "pub"
        && tokens[idx + 1] == "("
        && (tokens[idx + 2] == "super" || tokens[idx + 2] == "crate")
        && tokens[idx + 3] == ")"
    {
        let mut out = Vec::with_capacity(tokens.len() - 4);
        out.extend_from_slice(&tokens[..idx]);
        out.extend_from_slice(&tokens[idx + 4..]);
        return out;
    }
    tokens.to_vec()
}

fn item_use_has_glob(tree: &syn::UseTree) -> bool {
    match tree {
        syn::UseTree::Glob(_) => true,
        syn::UseTree::Path(p) => item_use_has_glob(&p.tree),
        syn::UseTree::Group(g) => g.items.iter().any(item_use_has_glob),
        _ => false,
    }
}

fn collect_non_test_attrs(source: &str, attrs: &[syn::Attribute]) -> Vec<String> {
    let mut out = Vec::new();
    for attr in attrs {
        if attr.path().is_ident("doc") {
            continue;
        }
        let is_cfg_test = attr.path().is_ident("cfg")
            && matches!(&attr.meta, syn::Meta::List(list) if list.tokens.to_string().trim() == "test");
        if !is_cfg_test {
            let rendered = crate::slice_span(source, attr.span()).map_or_else(
                || "#[...]".to_string(),
                |s| s.split_whitespace().collect::<Vec<_>>().join(" "),
            );
            out.push(rendered);
        }
    }
    out
}

fn item_use_summary(source: &str, item: &syn::ItemUse) -> String {
    crate::slice_span(source, item.span()).map_or_else(
        || "use ...".to_string(),
        |s| s.split_whitespace().collect::<Vec<_>>().join(" "),
    )
}

/// Extract the string value of an explicit `#[path = "..."]` attribute on a
/// `mod` declaration. Both `#[path = "x.rs"]` and `#[path("x.rs")]` forms are
/// accepted; non-string or malformed payloads yield `None` (the parser already
/// accepted the file, and path resolution falls back to default layout only
/// when no explicit path is present).
fn extract_path_attr(attrs: &[syn::Attribute]) -> Option<String> {
    for attr in attrs {
        if !attr.path().is_ident("path") {
            continue;
        }
        match &attr.meta {
            syn::Meta::NameValue(nv) => {
                if let Expr::Lit(lit) = &nv.value
                    && let syn::Lit::Str(s) = &lit.lit
                {
                    return Some(s.value());
                }
            }
            syn::Meta::List(list) => {
                if let Ok(lit) = syn::parse2::<syn::LitStr>(list.tokens.clone()) {
                    return Some(lit.value());
                }
            }
            syn::Meta::Path(_) => {}
        }
    }
    None
}

fn item_label(item: &Item) -> String {
    match item {
        Item::Const(i) => format!("const {}", i.ident),
        Item::Enum(i) => format!("enum {}", i.ident),
        Item::Fn(i) => format!("fn {}", i.sig.ident),
        Item::Impl(_) => "impl".to_string(),
        Item::Macro(i) => i
            .ident
            .as_ref()
            .map_or_else(|| "macro!".to_string(), |id| format!("macro {id}")),
        Item::Static(i) => format!("static {}", i.ident),
        Item::Struct(i) => format!("struct {}", i.ident),
        Item::Trait(i) => format!("trait {}", i.ident),
        Item::Type(i) => format!("type {}", i.ident),
        _ => "item".to_string(),
    }
}

fn normalize_item_tokens(source: &str, item: &Item) -> Vec<String> {
    let Some((item_start, item_end)) = crate::span_byte_range(source, item.span()) else {
        return Vec::new();
    };
    let Some(slice) = source.get(item_start..item_end) else {
        return Vec::new();
    };
    // P1-4: closure-brace normalization is driven by parsed `Expr::Closure`
    // nodes only. Exact brace byte spans of single-bare-expr closure blocks are
    // elided from the item slice BEFORE tokenizing, so `|| { expr }` and
    // `|| expr` normalize to the same token vector. No heuristic over opaque
    // macro/TokenStream arguments (where `| { 1 }` vs `| 1` can select
    // distinct matcher arms) is used.
    let brace_ranges = closure_brace_elisions(source, item, item_start);
    let normalized_slice = elide_byte_ranges(slice, &brace_ranges);
    let ts = TokenStream::from_str(&normalized_slice).unwrap_or_default();
    let mut out = Vec::new();
    flatten_normalized(&ts, false, &mut out);
    out.extend(extract_non_doc_comments(slice));
    out
}

/// Collect relative byte ranges (within the item slice) of the individual
/// brace characters of eligible closure blocks. Only the `{` and `}` bytes are
/// recorded (as two one-character ranges), never the span covering the block
/// body, so elision removes just the braces. Ranges are sorted and merged by
/// the elider when they overlap.
fn closure_brace_elisions(source: &str, item: &Item, item_start: usize) -> Vec<(usize, usize)> {
    let mut collector = ClosureBraceCollector {
        source,
        ranges: Vec::new(),
    };
    collector.visit_item(item);
    let mut relative: Vec<(usize, usize)> = collector
        .ranges
        .into_iter()
        .filter_map(|(start, end)| {
            Some((start.checked_sub(item_start)?, end.checked_sub(item_start)?))
        })
        .filter(|(start, end)| start < end)
        .collect();
    relative.sort_unstable();
    relative
}

/// AST visitor recording exact byte ranges of the `{`/`}` brace pair of
/// closures whose body is a block containing exactly one bare expression
/// statement (`{ expr }`).
struct ClosureBraceCollector<'a> {
    source: &'a str,
    ranges: Vec<(usize, usize)>,
}

impl<'ast> Visit<'ast> for ClosureBraceCollector<'_> {
    fn visit_expr_closure(&mut self, node: &'ast ExprClosure) {
        if let Expr::Block(block_expr) = &*node.body
            && block_expr.block.stmts.len() == 1
            && matches!(&block_expr.block.stmts[0], Stmt::Expr(_, None))
        {
            let open_span = block_expr.block.brace_token.span.open();
            let close_span = block_expr.block.brace_token.span.close();
            if let (Some(open_range), Some(close_range)) = (
                crate::span_byte_range(self.source, open_span),
                crate::span_byte_range(self.source, close_span),
            ) {
                // Record each brace as its own range so the block body is kept.
                self.ranges.push(open_range);
                self.ranges.push(close_range);
            }
        }
        visit::visit_expr_closure(self, node);
    }
}

/// Remove the given `[start, end)` byte ranges from `slice`, merging
/// overlapping ranges (nested closure braces).
fn elide_byte_ranges(slice: &str, ranges: &[(usize, usize)]) -> String {
    if ranges.is_empty() {
        return slice.to_string();
    }
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for &(start, end) in ranges {
        if let Some(last) = merged.last_mut()
            && start <= last.1
        {
            last.1 = last.1.max(end);
            continue;
        }
        merged.push((start, end));
    }
    let mut out = String::with_capacity(slice.len());
    let mut cursor = 0usize;
    for (start, end) in merged {
        let start = start.min(slice.len());
        let end = end.min(slice.len());
        if start > cursor {
            out.push_str(&slice[cursor..start]);
        }
        cursor = cursor.max(end);
    }
    if cursor < slice.len() {
        out.push_str(&slice[cursor..]);
    }
    out
}

fn flatten_normalized(stream: &TokenStream, preceding_is_call_head: bool, out: &mut Vec<String>) {
    let trees: Vec<TokenTree> = stream.clone().into_iter().collect();
    let mut prev_call_head = preceding_is_call_head;
    for tt in &trees {
        match tt {
            TokenTree::Group(group) => {
                let inner: Vec<TokenTree> = group.stream().into_iter().collect();
                let (open, close) = match group.delimiter() {
                    Delimiter::Parenthesis => ("(", ")"),
                    Delimiter::Brace => ("{", "}"),
                    Delimiter::Bracket => ("[", "]"),
                    Delimiter::None => ("", ""),
                };
                if !open.is_empty() {
                    out.push(open.to_string());
                }
                let drop_trailing_comma = match group.delimiter() {
                    Delimiter::Brace | Delimiter::Bracket => true,
                    Delimiter::Parenthesis => prev_call_head || top_level_commas(&inner) >= 2,
                    Delimiter::None => false,
                };
                let mut inner_out = Vec::new();
                flatten_normalized(&group.stream(), false, &mut inner_out);
                if drop_trailing_comma && inner_out.last().is_some_and(|tok| tok == ",") {
                    inner_out.pop();
                }
                out.extend(inner_out);
                if !close.is_empty() {
                    out.push(close.to_string());
                }
                prev_call_head = false;
            }
            TokenTree::Punct(p) => {
                out.push(p.as_char().to_string());
                prev_call_head = p.as_char() == '!';
            }
            TokenTree::Ident(id) => {
                out.push(id.to_string());
                prev_call_head = true;
            }
            TokenTree::Literal(lit) => {
                out.push(lit.to_string());
                prev_call_head = false;
            }
        }
    }
}

fn top_level_commas(trees: &[TokenTree]) -> usize {
    trees
        .iter()
        .filter(|tt| matches!(tt, TokenTree::Punct(p) if p.as_char() == ','))
        .count()
}

fn extract_non_doc_comments(source: &str) -> Vec<String> {
    let bytes = source.as_bytes();
    let mut out = Vec::new();
    let mut idx = 0usize;
    while idx < bytes.len() {
        if let Some(next_idx) = skip_string_or_char(source, bytes, idx) {
            idx = next_idx;
            continue;
        }
        if bytes[idx] == b'/' && idx + 1 < bytes.len() && bytes[idx + 1] == b'/' {
            let end = bytes[idx + 2..]
                .iter()
                .position(|&b| b == b'\n')
                .map_or(bytes.len(), |off| idx + 2 + off);
            let comment = source[idx..end].trim_end();
            if !comment.starts_with("///") && !comment.starts_with("//!") {
                out.push(format!("COMMENT:{comment}"));
            }
            idx = end;
        } else if bytes[idx] == b'/' && idx + 1 < bytes.len() && bytes[idx + 1] == b'*' {
            let end = find_block_comment_end(bytes, idx + 2);
            let inner = source[idx..end]
                .lines()
                .map(str::trim_start)
                .collect::<Vec<_>>()
                .join("\n");
            if !inner.starts_with("/**") && !inner.starts_with("/*!") {
                out.push(format!("COMMENT:{inner}"));
            }
            idx = end;
        } else {
            idx += 1;
        }
    }
    out
}

fn skip_string_or_char(source: &str, bytes: &[u8], idx: usize) -> Option<usize> {
    if (bytes[idx] == b'r' || (bytes[idx] == b'b' && bytes.get(idx + 1) == Some(&b'r')))
        && let Some(end) = skip_raw_string(bytes, idx)
    {
        return Some(end);
    }
    if bytes[idx] == b'"' {
        return Some(skip_quoted(bytes, idx + 1, b'"'));
    }
    if bytes[idx] == b'\'' {
        // Distinguish char literal from lifetime (`'a` / `'static`).
        let mut cursor = idx + 1;
        if cursor < bytes.len() && bytes[cursor] == b'\\' {
            cursor += 2;
            while cursor < bytes.len() && bytes[cursor] != b'\'' && bytes[cursor] != b'\n' {
                cursor += 1;
            }
            if bytes.get(cursor) == Some(&b'\'') {
                return Some(cursor + 1);
            }
        } else if let Some(ch) = source[cursor..].chars().next()
            && ch != '\n'
        {
            let after_ch = cursor + ch.len_utf8();
            if bytes.get(after_ch) == Some(&b'\'') {
                return Some(after_ch + 1);
            }
        }
    }
    None
}

fn skip_raw_string(bytes: &[u8], start: usize) -> Option<usize> {
    let mut cursor = if bytes[start] == b'b' {
        start + 1
    } else {
        start
    };
    if bytes.get(cursor) != Some(&b'r') {
        return None;
    }
    cursor += 1;
    let mut hashes = 0usize;
    while bytes.get(cursor) == Some(&b'#') {
        hashes += 1;
        cursor += 1;
    }
    if bytes.get(cursor) != Some(&b'"') {
        return None;
    }
    cursor += 1;
    while cursor < bytes.len() {
        if bytes[cursor] == b'"' {
            let rest = &bytes[cursor + 1..];
            if rest.len() >= hashes && rest[..hashes].iter().all(|&b| b == b'#') {
                return Some(cursor + 1 + hashes);
            }
        }
        cursor += 1;
    }
    Some(bytes.len())
}

fn skip_quoted(bytes: &[u8], mut cursor: usize, quote: u8) -> usize {
    while cursor < bytes.len() {
        if bytes[cursor] == b'\\' {
            cursor = (cursor + 2).min(bytes.len());
        } else if bytes[cursor] == quote {
            return cursor + 1;
        } else {
            cursor += 1;
        }
    }
    bytes.len()
}

fn find_block_comment_end(bytes: &[u8], mut cursor: usize) -> usize {
    let mut depth = 1usize;
    while cursor + 1 < bytes.len() && depth > 0 {
        if bytes[cursor] == b'/' && bytes[cursor + 1] == b'*' {
            depth += 1;
            cursor += 2;
        } else if bytes[cursor] == b'*' && bytes[cursor + 1] == b'/' {
            depth -= 1;
            cursor += 2;
        } else {
            cursor += 1;
        }
    }
    if depth > 0 { bytes.len() } else { cursor }
}
