//! Native Rust token-stream pure-move verifier superseding `scripts/move-check.py`.
//!
//! Verifies that a refactor splitting one Rust source file (`base_source` ->
//! `head_source` + `added_files`) moves items cleanly without altering tokens,
//! allowing only header `use`/`mod` declarations, `#[cfg(test)]` attributes,
//! optional `pub(super)` / `pub(crate)` visibility promotion on moved items,
//! and rustfmt trailing-comma normalization.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::str::FromStr;

use proc_macro2::{Delimiter, TokenStream, TokenTree};
use serde::{Deserialize, Serialize};
use syn::__private::quote::ToTokens;
use syn::spanned::Spanned;
use syn::visit::{self, Visit};
use syn::visit_mut::{self as visit_mut, VisitMut};
use syn::{
    AngleBracketedGenericArguments, Attribute, Expr, ExprArray, ExprCall, ExprClosure,
    ExprMethodCall, ExprStruct, ExprTuple, FieldsNamed, FieldsUnnamed, Generics, ImplItemFn, Item,
    ItemEnum, ItemFn, Meta, PatSlice, PatStruct, PatTuple, PatTupleStruct, Stmt, TraitItemFn,
    TypeFnPtr, TypeTuple, UseGroup, WhereClause,
};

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
/// path with NUL bytes and emits no C-style quoting. Paths are required to be
/// valid UTF-8: a non-UTF-8 path is a fail-closed input error rather than a
/// lossy replacement that could alias another path (Codex High R2 P1-3).
pub fn parse_raw_diff_z(output: &[u8]) -> Result<Vec<RawDiffRecord>, String> {
    let text = std::str::from_utf8(output)
        .map_err(|err| format!("raw diff output is not valid UTF-8: {err}"))?;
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

/// One record from `git ls-tree -z <commit> -- <paths>`.
///
/// The NUL-terminated wire format is `<mode> <type> <oid>\t<path>\0`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeModeEntry {
    /// Git object mode (`100644`, `100755`, `120000` symlink, `160000` gitlink).
    pub mode: String,
    /// Repository-relative path.
    pub path: String,
}

/// Parse the stdout of `git ls-tree -z`.
///
/// Every explicitly inspected path is mode-gated at both endpoints through this
/// parser so unchanged symlinks (`120000`) and gitlinks (`160000`) are rejected
/// before `git show` reads blobs (Codex High R2 P1-3). Non-UTF-8 output is a
/// hard parse error.
pub fn parse_ls_tree_modes(output: &[u8]) -> Result<Vec<TreeModeEntry>, String> {
    let text = std::str::from_utf8(output)
        .map_err(|err| format!("ls-tree output is not valid UTF-8: {err}"))?;
    let mut entries = Vec::new();
    for record in text.split('\0') {
        if record.is_empty() {
            continue;
        }
        let (meta, path) = record
            .split_once('\t')
            .ok_or_else(|| format!("malformed ls-tree record (missing TAB): {record:?}"))?;
        let mode = meta
            .split_whitespace()
            .next()
            .ok_or_else(|| format!("ls-tree record missing mode: {record:?}"))?;
        entries.push(TreeModeEntry {
            mode: mode.to_string(),
            path: path.to_string(),
        });
    }
    Ok(entries)
}

/// Role of an explicit path in the endpoint presence/mode gate (Codex High
/// R3 P2-3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExplicitPathRole {
    /// The declared `<source>` file: must be a regular file at both endpoints.
    Source,
    /// A `--allow` path introduced by this diff (raw status `A`): must be
    /// absent at base and a regular file at head.
    AddedAllow,
    /// A `--allow` path not introduced by this diff: must be a regular file at
    /// BOTH endpoints (a nonexistent allow path is never silently ignored).
    ExistingAllow,
}

/// Index [`TreeModeEntry`] records into a `path -> git mode` map.
pub fn tree_mode_map(entries: &[TreeModeEntry]) -> BTreeMap<String, String> {
    entries
        .iter()
        .map(|entry| (entry.path.clone(), entry.mode.clone()))
        .collect()
}

/// Check one explicit path's presence and git mode at the base and head
/// endpoints according to its [`ExplicitPathRole`].
///
/// Returns `Some(message)` with a human-readable violation when the role's
/// endpoint contract is broken, or `None` when the path satisfies it.
pub fn check_explicit_path_endpoint(
    path: &str,
    role: ExplicitPathRole,
    base_modes: &BTreeMap<String, String>,
    head_modes: &BTreeMap<String, String>,
) -> Option<String> {
    let endpoint_violation = |modes: &BTreeMap<String, String>, endpoint: &str| -> Option<String> {
        match modes.get(path) {
            None => Some(format!("`{path}` is missing at the {endpoint} endpoint")),
            Some(mode) if !is_regular_diff_mode(mode) => Some(format!(
                "`{path}` has non-regular git mode `{mode}` at the {endpoint} endpoint"
            )),
            Some(_) => None,
        }
    };
    match role {
        ExplicitPathRole::Source | ExplicitPathRole::ExistingAllow => {
            endpoint_violation(base_modes, "base")
                .or_else(|| endpoint_violation(head_modes, "head"))
        }
        ExplicitPathRole::AddedAllow => {
            if let Some(mode) = base_modes.get(path) {
                return Some(format!(
                    "`{path}` is diff-added but already present at base with git mode `{mode}`"
                ));
            }
            endpoint_violation(head_modes, "head")
        }
    }
}

/// Parse the stdout of `git ls-tree -r -z --name-only <commit>`: NUL-separated
/// repository-relative paths with empty records skipped and strict UTF-8
/// (a non-UTF-8 tree is a fail-closed input error).
pub fn parse_ls_tree_name_only_z(output: &[u8]) -> Result<Vec<String>, String> {
    let text = std::str::from_utf8(output)
        .map_err(|err| format!("ls-tree --name-only output is not valid UTF-8: {err}"))?;
    Ok(text
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(str::to_string)
        .collect())
}

/// Directory in which a declaring file's child modules live, following rustc
/// module resolution for every Cargo target kind (Codex High R3 P1-5).
///
/// Only the exact Cargo target-root spellings resolve `mod foo;` relative to
/// the declaring file's OWN parent directory:
/// - `"lib.rs"` / `"main.rs"` at the repository root -> `""`;
/// - `"src/lib.rs"` / `"src/main.rs"` -> `"src"`;
/// - `"src/bin/<stem>.rs"` -> `"src/bin"`;
/// - `"tests/<stem>.rs"`, `"examples/<stem>.rs"`, `"benches/<stem>.rs"` ->
///   their containing target directory;
/// - any `mod.rs` -> its own parent (`"src/foo/mod.rs"` -> `"src/foo"`).
///
/// Every other `dir/<stem>.rs` is an ordinary module file NAMED `<stem>`, so
/// its child modules live in `dir/<stem>/`. In particular a nested
/// `"src/sub/main.rs"` or `"src/sub/lib.rs"` is NOT a crate target root: it
/// maps to `"src/sub/main"` / `"src/sub/lib"` (the R3 correction of the
/// earlier "any `main.rs`/`lib.rs` is a root" heuristic).
pub fn module_directory(declaring_path: &str) -> String {
    let normalized = declaring_path.replace('\\', "/");
    let (parent, file_name) = match normalized.rsplit_once('/') {
        Some((dir, name)) => (dir, name),
        None => ("", normalized.as_str()),
    };
    if file_name == "mod.rs" {
        return parent.to_string();
    }
    let stem = file_name.strip_suffix(".rs").unwrap_or(file_name);
    let is_cargo_target_root = matches!(
        (parent, file_name),
        ("" | "src", "lib.rs" | "main.rs") | ("src/bin" | "tests" | "examples" | "benches", _)
    );
    if is_cargo_target_root {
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

/// Validate an explicit `#[path = "..."]` value for the gate's security
/// policy. The path must be a safe relative module path: no leading `/` or
/// `\` (absolute filesystem path), no Windows drive prefix (`C:`), no NUL
/// byte, and no empty or `..` path segments (Codex High R2 P1-4 / R3 P1-5).
///
/// The raw attribute value is used WITHOUT trimming: `" foo.rs "` is accepted
/// verbatim as a filename containing spaces (the same spelling rustc would
/// resolve), so it can never be silently canonicalized into `foo.rs`.
/// Backslashes are accepted as separators and normalized to `/` by the caller.
fn validate_explicit_path(attr_path: &str) -> Result<String, String> {
    let normalized = attr_path.replace('\\', "/");
    if normalized.is_empty() {
        return Err("`#[path = \"\"]` is empty".to_string());
    }
    if normalized.contains('\0') {
        return Err(format!(
            "`#[path = \"{attr_path}\"]` contains a NUL byte; module paths must be plain text"
        ));
    }
    if normalized.starts_with('/') {
        return Err(format!(
            "`#[path = \"{attr_path}\"]` is absolute; module paths must be relative"
        ));
    }
    let bytes = normalized.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(format!(
            "`#[path = \"{attr_path}\"]` uses a Windows drive prefix; module paths must be relative"
        ));
    }
    for component in normalized.split('/') {
        if component.is_empty() {
            return Err(format!(
                "`#[path = \"{attr_path}\"]` contains an empty path segment"
            ));
        }
        if component == ".." {
            return Err(format!(
                "`#[path = \"{attr_path}\"]` contains a `..` segment; module paths must stay inside the module tree"
            ));
        }
    }
    Ok(normalized)
}

/// Resolve the EXACT repository-relative candidate paths for a `mod <name>;`
/// declaration.
///
/// With an explicit `#[path = "..."]`, the path is validated as a safe
/// relative path and normalized relative to the declaring file's parent
/// directory (rustc semantics). Without one, the default layout uses
/// [`module_directory`] and yields `<module_dir>/<name>.rs` and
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
        let attr_path = validate_explicit_path(attr_path)?;
        let file_parent = declaring_path
            .replace('\\', "/")
            .rsplit_once('/')
            .map_or_else(String::new, |(dir, _)| dir.to_string());
        let joined = if file_parent.is_empty() {
            attr_path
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

/// Render a token stream with whitespace normalized ONLY between token trees.
///
/// Token trees are joined with single spaces and groups keep their delimiters;
/// [`TokenTree::Literal`] rendering is the literal's exact source text, so
/// whitespace INSIDE string/char/raw literals is never collapsed. This makes
/// `#[cfg(foo = "a b")]` and `#[cfg(foo = "a  b")]` compare as different
/// signatures (Codex High R2 P1-6), unlike `str::split_whitespace` which
/// would erase the distinction.
pub(crate) fn render_tokens_normalized(stream: &TokenStream) -> String {
    let trees: Vec<TokenTree> = stream.clone().into_iter().collect();
    let rendered: Vec<String> = trees.iter().map(render_token_tree).collect();
    rendered.join(" ")
}

/// Render one token tree without inserting whitespace inside it.
fn render_token_tree(tree: &TokenTree) -> String {
    match tree {
        TokenTree::Group(group) => {
            let inner = render_tokens_normalized(&group.stream());
            let (open, close) = match group.delimiter() {
                Delimiter::Parenthesis => ("(", ")"),
                Delimiter::Brace => ("{", "}"),
                Delimiter::Bracket => ("[", "]"),
                Delimiter::None => ("", ""),
            };
            format!("{open}{inner}{close}")
        }
        TokenTree::Punct(punct) => punct.as_char().to_string(),
        TokenTree::Ident(ident) => ident.to_string(),
        TokenTree::Literal(literal) => literal.to_string(),
    }
}

/// Render a source slice as a normalized token string, falling back to
/// whitespace collapsing if the slice cannot be tokenized (defensive; the
/// enclosing file was already parsed by `syn`).
fn render_source_tokens(raw: &str) -> String {
    match TokenStream::from_str(raw) {
        Ok(stream) => render_tokens_normalized(&stream),
        Err(_) => raw.split_whitespace().collect::<Vec<_>>().join(" "),
    }
}

/// Render one attribute's exact source span with inter-token whitespace
/// normalized but literal internals preserved.
fn render_attr_normalized(source: &str, attr: &Attribute) -> String {
    let raw = crate::slice_span(source, attr.span()).unwrap_or_default();
    render_source_tokens(raw)
}

/// Render a module declaration's outer header signature: every non-doc outer
/// attribute except the `#[path = "..."]` location directive (which is the
/// mechanism that locates the externalized file and is validated separately by
/// [`validate_explicit_path`] / [`resolve_mod_candidates`]), the visibility
/// spelling, and the `mod <name>` tail. Used to prove an inline module's
/// semantic outer header (`#[cfg(test)]`, `#[allow(...)]`, visibility) survives
/// externalization unchanged (Codex High R2 P1-6).
fn mod_outer_header_signature(
    source: &str,
    attrs: &[Attribute],
    vis: &syn::Visibility,
    name: &syn::Ident,
) -> Vec<String> {
    let mut signature = Vec::new();
    for attr in attrs {
        if attr.path().is_ident("doc") || attr.path().is_ident("path") {
            continue;
        }
        if matches!(attr.style, syn::AttrStyle::Outer) {
            signature.push(render_attr_normalized(source, attr));
        }
    }
    let vis_raw = crate::slice_span(source, vis.span()).unwrap_or_default();
    signature.push(render_source_tokens(vis_raw));
    signature.push(format!("mod {name}"));
    signature
}

/// Render a module's INNER attributes (`#![...]`) that are not doc comments.
fn mod_inner_attr_signature(source: &str, attrs: &[Attribute]) -> Vec<String> {
    attrs
        .iter()
        .filter(|attr| {
            matches!(attr.style, syn::AttrStyle::Inner(_)) && !attr.path().is_ident("doc")
        })
        .map(|attr| render_attr_normalized(source, attr))
        .collect()
}

/// Render a file's non-doc inner attributes (`#![...]`) as a comparable
/// signature. Doc comments (`#![doc = "..."]`, `//!`) are ignored so comment-only
/// updates do not count as policy changes. Whitespace is normalized between
/// tokens only; literal contents are preserved verbatim.
pub fn file_inner_attr_signature(source: &str) -> Result<Vec<String>, MoveViolation> {
    let file = syn::parse_file(source).map_err(|err| MoveViolation {
        location: "<source>".to_string(),
        message: format!("parse error: {err}"),
    })?;
    Ok(file
        .attrs
        .iter()
        .filter(|attr| !attr.path().is_ident("doc"))
        .map(|attr| render_attr_normalized(source, attr))
        .collect())
}

/// Scan every `mod` declaration in a parsed source (top-level and nested
/// inline modules) for a conditional `#[cfg_attr(..., path = "...")]`.
///
/// A conditional `path` attribute can redirect module resolution depending on
/// cfg predicates and is rejected outright on extracted/added module
/// declarations (Codex High R2 P1-4). Parse failures are left to the regular
/// extraction path to report.
fn cfg_attr_path_violations(location: &str, source: &str) -> Vec<MoveViolation> {
    let Ok(file) = syn::parse_file(source) else {
        return Vec::new();
    };
    let mut violations = Vec::new();
    collect_cfg_attr_path_violations(location, &file.items, &mut violations);
    violations
}

fn collect_cfg_attr_path_violations(
    location: &str,
    items: &[Item],
    violations: &mut Vec<MoveViolation>,
) {
    for item in items {
        let Item::Mod(module) = item else {
            continue;
        };
        if module_attrs_contain_cfg_attr_path(&module.attrs) {
            violations.push(MoveViolation {
                location: location.to_string(),
                message: format!(
                    "mod `{}` declares a conditional `#[cfg_attr(..., path = ...)]`; \
                     conditional module-path hijacks are rejected",
                    module.ident
                ),
            });
        }
        if let Some((_, content)) = &module.content {
            collect_cfg_attr_path_violations(location, content, violations);
        }
    }
}

/// True when any attribute is `#[cfg_attr(cond, ...path...)]` with a `path`
/// meta anywhere in its (possibly nested) payload.
fn module_attrs_contain_cfg_attr_path(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| {
        if !attr.path().is_ident("cfg_attr") {
            return false;
        }
        let Meta::List(list) = &attr.meta else {
            return false;
        };
        crate::lints::parse_meta_entries(&list.tokens)
            .is_ok_and(|metas| metas.iter().any(meta_contains_path))
    })
}

/// Recursively test whether a parsed `Meta` is or contains a `path` entry.
fn meta_contains_path(meta: &Meta) -> bool {
    match meta {
        Meta::Path(_) => false,
        Meta::NameValue(nv) => nv.path.is_ident("path"),
        Meta::List(list) => {
            if list.path.is_ident("path") {
                return true;
            }
            // Nested `cfg_attr(...)` payloads.
            crate::lints::parse_meta_entries(&list.tokens)
                .is_ok_and(|metas| metas.iter().any(meta_contains_path))
        }
    }
}

/// Head-side `mod <name>;` declaration information used for exact matching.
///
/// Declarations are kept in insertion order as a list (not a name-keyed map)
/// so two declarations with the same name under mutually exclusive
/// `#[cfg(...)]` predicates (`#[cfg(unix)] mod existing;` /
/// `#[cfg(not(unix))] mod existing;`) are both preserved and matched as a
/// multiset (Codex High R2 P2-1).
#[derive(Debug, Clone)]
struct HeadModDecl {
    /// Module name.
    name: String,
    /// Whitespace-normalized full item token vector (attrs + `mod name;`).
    raw_tokens: Vec<String>,
    /// Explicit `#[path = "..."]` value, if any.
    path_attr: Option<String>,
    /// Canonical outer header signature (non-doc attrs + visibility + mod name).
    header_sig: Vec<String>,
}

/// An out-of-line `mod child;` declaration contained in an inline module body.
#[derive(Debug, Clone)]
struct ChildModDecl {
    /// Module label (`mod child;`).
    label: String,
    /// Module name (`child`).
    name: String,
    /// Explicit `#[path = "..."]` value on the child declaration, if any.
    path_attr: Option<String>,
    /// Whitespace-normalized full item token vector (attrs + declaration).
    raw_tokens: Vec<String>,
}

#[derive(Debug, Clone)]
enum ItemKind {
    HeaderUse,
    HeaderModDecl {
        name: String,
        /// Explicit `#[path = "..."]` value on the declaration, if any.
        path_attr: Option<String>,
        /// Canonical outer header signature for inline-module externalization.
        header_sig: Vec<String>,
    },
    InlineMod {
        name: String,
        body_tokens: Vec<String>,
        /// Canonical outer header signature of the inline module
        /// (`#[cfg(test)]`, `#[allow(...)]`, visibility, `mod name`).
        outer_header: Vec<String>,
        /// Canonical non-doc inner attribute signatures (`#![...]`).
        inner_attrs: Vec<String>,
        /// Out-of-line child `mod child;` declarations contained in the block.
        child_mods: Vec<ChildModDecl>,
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
///
/// This is the library entry point used by unit tests; the CLI additionally
/// supplies the full head tree via [`verify_pure_move_with_head_tree`].
pub fn verify_pure_move(
    source_path: &str,
    base_source: &str,
    head_source: &str,
    added_files: &[(&str, &str)],
) -> MoveCheckReport {
    verify_pure_move_with_head_tree(source_path, base_source, head_source, added_files, None)
}

/// Verify a pure move with the head commit's complete Rust file tree.
///
/// When `head_rust_paths` is `Some`, the verifier additionally enforces the
/// Codex High R3 P1-5 ambiguity check (both `<dir>/<name>.rs` and
/// `<dir>/<name>/mod.rs` present in head) and the P1-8 reachability gate
/// (every matched/claimed added file must be reachable from the head source's
/// `mod` declarations through [`resolve_mod_candidates`], recursing into
/// reachable added files). `None` skips the tree gates for focused unit tests.
pub fn verify_pure_move_with_head_tree(
    source_path: &str,
    base_source: &str,
    head_source: &str,
    added_files: &[(&str, &str)],
    head_rust_paths: Option<&[String]>,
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

    // P1-4: conditional `#[cfg_attr(..., path = ...)]` module redirects are
    // rejected on the source endpoints and every added file.
    violations.extend(cfg_attr_path_violations("base", base_source));
    violations.extend(cfg_attr_path_violations("head", head_source));
    for (path, text) in added_files {
        violations.extend(cfg_attr_path_violations(path, text));
    }

    // P1-7: kept items must not cross `macro_rules!` textual-scoping boundaries.
    violations.extend(macro_boundary_order_violations(base_source, head_source));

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
    let mut claimed_targets: BTreeSet<String> = BTreeSet::new();
    let outcome = {
        let mut accum = MatchAccum {
            claimed_targets: &mut claimed_targets,
            flags: &mut flags,
            violations: &mut violations,
        };
        match_removed_base_items(
            &source_path,
            &base_remaining,
            &head.mod_decls,
            &added_map,
            &added_body_items,
            &mut accum,
        )
    };
    let moved_items = outcome.moved_items;

    violations.extend(added_inner_attr_violations(&added_map, &claimed_targets));

    // Codex High R3 P1-5/P1-8: with the head tree available, reject ambiguous
    // module layouts and require every consumed added file to be reachable
    // from the head source's module declarations.
    if let Some(head_rust_paths) = head_rust_paths {
        violations.extend(head_tree_gate_violations(
            &source_path,
            &head.mod_decls,
            &added_map,
            &added_body_items,
            &outcome.matched_added,
            &claimed_targets,
            head_rust_paths,
        ));
    }

    MoveCheckReport {
        ok: violations.is_empty(),
        violations,
        flags,
        moved_items,
    }
}

/// P1-6 policy: a non-doc file-level inner attribute on an added file is
/// allowed ONLY when that file is the exact extraction target of an
/// externalized inline module whose own inner attributes match. Any other
/// added file carrying `#![...]` is attribute smuggling.
fn added_inner_attr_violations(
    added_map: &[AddedFile<'_>],
    claimed_targets: &BTreeSet<String>,
) -> Vec<MoveViolation> {
    let mut violations = Vec::new();
    for added in added_map {
        if !claimed_targets.contains(added.path) && !added.inner_attrs.is_empty() {
            violations.push(MoveViolation {
                location: added.path.to_string(),
                message: format!(
                    "added file carries file-level inner attribute(s) {:?}; non-doc `#![...]` \
                     in a moved file is only allowed when it exactly preserves an externalized \
                     inline module's inner attributes",
                    added.inner_attrs
                ),
            });
        }
    }
    violations
}

/// Codex High R3 P1-5/P1-8 tree gates: reject ambiguous module layouts and
/// require every consumed (matched or claimed) added file to be reachable
/// from the head source's `mod` declarations through the exact layout
/// candidates.
fn head_tree_gate_violations(
    source_path: &str,
    head_mod_decls: &[HeadModDecl],
    added_map: &[AddedFile<'_>],
    added_body_items: &[(&str, &ParsedItem)],
    matched_added: &[bool],
    claimed_targets: &BTreeSet<String>,
    head_rust_paths: &[String],
) -> Vec<MoveViolation> {
    let mut violations = ambiguous_layout_violations(head_rust_paths);
    let tree_set: BTreeSet<String> = head_rust_paths.iter().cloned().collect();
    let reachable = compute_reachable_rust_files(source_path, head_mod_decls, added_map, &tree_set);
    let mut consumed_paths: BTreeSet<&str> = BTreeSet::new();
    for (idx, used) in matched_added.iter().enumerate() {
        if *used {
            consumed_paths.insert(added_body_items[idx].0);
        }
    }
    for path in claimed_targets {
        consumed_paths.insert(path.as_str());
    }
    for path in consumed_paths {
        if !reachable.contains(path) {
            violations.push(MoveViolation {
                location: path.to_string(),
                message: format!(
                    "added Rust file `{path}` is not reachable from the head module tree: \
                     no `mod` declaration in `{source_path}` or a reachable added file resolves \
                     to it via the exact module-layout candidates; an orphaned added file cannot \
                     be a pure move target"
                ),
            });
        }
    }
    violations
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

/// One newly added file: its repository-relative path, classified items, and
/// canonical non-doc file-level inner attribute signatures.
struct AddedFile<'a> {
    /// Repository-relative path of the added file.
    path: &'a str,
    /// Classified top-level items.
    items: Vec<ParsedItem>,
    /// Canonical non-doc inner attributes (`#![...]`) of the file root.
    inner_attrs: Vec<String>,
}

/// Audit each newly added file and classify its items, returning
/// [`AddedFile`] records in input order. Parse errors are pushed; inner
/// attributes are collected for the post-match inline-module policy rather
/// than banned up front (an inline module extraction may legitimately carry
/// matching inner attributes).
fn load_added_files<'a>(
    added_files: &'a [(&'a str, &'a str)],
    violations: &mut Vec<MoveViolation>,
) -> Vec<AddedFile<'a>> {
    let mut added_map = Vec::with_capacity(added_files.len());
    for (path, text) in added_files {
        let inner_attrs = file_inner_attr_signature(text).unwrap_or_default();
        match extract_items(path, text) {
            Ok(items) => added_map.push(AddedFile {
                path,
                items,
                inner_attrs,
            }),
            Err(v) => violations.push(v),
        }
    }
    added_map
}

/// Head-side item collections produced by [`collect_head_items`].
struct HeadCollection {
    /// Raw token vectors of unchanged inline modules / moved bodies kept in head.
    kept_items: Vec<Vec<String>>,
    /// Out-of-line `mod name;` declarations in source order (multiset; duplicate
    /// names under mutually exclusive cfg predicates are retained).
    mod_decls: Vec<HeadModDecl>,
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
    let mut head_mod_decls: Vec<HeadModDecl> = Vec::new();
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
            ItemKind::HeaderModDecl {
                name,
                path_attr,
                header_sig,
            } => {
                head_mod_decls.push(HeadModDecl {
                    name: name.clone(),
                    raw_tokens: item.raw_tokens.clone(),
                    path_attr: path_attr.clone(),
                    header_sig: header_sig.clone(),
                });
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
    head_mod_decls: &[HeadModDecl],
    flags: &mut Vec<MoveFlag>,
    violations: &mut Vec<MoveViolation>,
) -> Vec<&'a ParsedItem> {
    let mut base_remaining = Vec::new();
    let mut used_head = vec![false; head_kept.len()];
    // Codex High R3 P2-4: each head `mod` declaration slot is consumed at most
    // once, so two identical base declarations against one head declaration
    // report the disappearance instead of both matching the same slot.
    let mut used_head_mod_decls = vec![false; head_mod_decls.len()];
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
                // P2-1/P2-4: match unchanged out-of-line `mod name;`
                // declarations as a strict 1-to-1 multiset of raw token
                // vectors, so duplicate names under mutually exclusive
                // `#[cfg(...)]` predicates all survive and a multiplicity
                // drop is reported.
                let matched_slot = head_mod_decls.iter().enumerate().find_map(|(idx, decl)| {
                    (!used_head_mod_decls[idx] && decl.raw_tokens == b_item.raw_tokens)
                        .then_some(idx)
                });
                if let Some(idx) = matched_slot {
                    used_head_mod_decls[idx] = true;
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
    added_map: &'a [AddedFile<'a>],
    flags: &mut Vec<MoveFlag>,
) -> Vec<(&'a str, &'a ParsedItem)> {
    let mut added_body_items = Vec::new();
    for added in added_map {
        let path = added.path;
        for item in &added.items {
            match &item.kind {
                ItemKind::HeaderUse | ItemKind::HeaderModDecl { .. } => {
                    if item.is_glob_use {
                        flags.push(MoveFlag {
                            location: path.to_string(),
                            message: format!("glob import added in moved file: `{}`", item.label),
                        });
                    }
                    for attr in &item.non_test_attrs {
                        flags.push(MoveFlag {
                            location: path.to_string(),
                            message: format!("attribute other than #[cfg(test)] added: {attr}"),
                        });
                    }
                }
                ItemKind::InlineMod { .. } | ItemKind::MovedBody { .. } => {
                    added_body_items.push((path, item));
                }
            }
        }
    }
    added_body_items
}

/// Mutable per-run accumulators shared by the base-item matchers.
struct MatchAccum<'a> {
    /// Added-file paths claimed as exact inline-module extraction targets.
    claimed_targets: &'a mut BTreeSet<String>,
    /// Advisory review flags.
    flags: &'a mut Vec<MoveFlag>,
    /// Hard violations.
    violations: &'a mut Vec<MoveViolation>,
}

/// Result of the two-phase base-removal matching.
struct MatchOutcome {
    /// Number of base items matched as moved (inline modules + moved bodies).
    moved_items: usize,
    /// Bitmap over `added_body_items` consumed by a base item.
    matched_added: Vec<bool>,
}

fn match_removed_base_items(
    source_path: &str,
    base_remaining: &[&ParsedItem],
    head_mod_decls: &[HeadModDecl],
    added_map: &[AddedFile<'_>],
    added_body_items: &[(&str, &ParsedItem)],
    accum: &mut MatchAccum<'_>,
) -> MatchOutcome {
    let mut matched_added = vec![false; added_body_items.len()];
    let mut moved_items = 0usize;

    // Codex High R3 P1-7 strict phase 1: match ALL inline-module extractions
    // first. `match_inline_mod` refuses a target path already claimed or with
    // any consumed body item, so one added file can never be double-consumed.
    for base_item in base_remaining
        .iter()
        .filter(|item| matches!(item.kind, ItemKind::InlineMod { .. }))
    {
        let mut ctx = InlineModCtx {
            source_path,
            head_mod_decls,
            added_map,
            added_body_items,
            matched_added: &mut matched_added,
            claimed_targets: &mut *accum.claimed_targets,
        };
        if match_inline_mod(&mut ctx, base_item, &mut *accum.violations) {
            moved_items += 1;
        }
    }

    // Phase 2: ordinary moved bodies match only unconsumed entries whose path
    // is not an already-claimed inline extraction target.
    for base_item in base_remaining
        .iter()
        .filter(|item| matches!(item.kind, ItemKind::MovedBody { .. }))
    {
        if match_moved_body(
            base_item,
            added_body_items,
            &mut matched_added,
            &*accum.claimed_targets,
            &mut *accum.flags,
            &mut *accum.violations,
        ) {
            moved_items += 1;
        }
    }

    for (idx, used) in matched_added.iter().enumerate() {
        if !used {
            let (path, item) = added_body_items[idx];
            accum.violations.push(MoveViolation {
                location: path.to_string(),
                message: format!("added item `{}` not moved from source", item.label),
            });
        }
    }
    MatchOutcome {
        moved_items,
        matched_added,
    }
}

/// Immutable resolution context plus the per-run matched-item bitmap and the
/// set of added-file paths claimed as inline-module extraction targets.
struct InlineModCtx<'a> {
    /// Repository-relative path of the declaring source file.
    source_path: &'a str,
    /// Head-side `mod name;` declarations in source order.
    head_mod_decls: &'a [HeadModDecl],
    /// All added files with their classified items and inner attrs.
    added_map: &'a [AddedFile<'a>],
    /// Flattened added body items with their source path.
    added_body_items: &'a [(&'a str, &'a ParsedItem)],
    /// Bitmap of `added_body_items` already claimed by another base item.
    matched_added: &'a mut [bool],
    /// Added-file paths claimed as exact inline-module targets.
    claimed_targets: &'a mut BTreeSet<String>,
}

fn match_inline_mod(
    ctx: &mut InlineModCtx<'_>,
    base: &ParsedItem,
    violations: &mut Vec<MoveViolation>,
) -> bool {
    let ItemKind::InlineMod {
        name,
        body_tokens,
        outer_header,
        inner_attrs,
        child_mods,
    } = &base.kind
    else {
        return false;
    };
    let Some(head_decl) =
        find_matching_head_mod(name, outer_header, ctx.head_mod_decls, violations)
    else {
        return false;
    };

    // P1-3/P1-4: resolve the EXACT repo-relative file path(s) rustc would use
    // for this declaration, honoring validated `#[path]` and layout roots.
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
    let Some(target) = ctx
        .added_map
        .iter()
        .find(|added| candidates.iter().any(|candidate| candidate == added.path))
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
    let target_path = target.path.to_string();

    // P1-7 strict single-consumption: before any preservation check or claim,
    // refuse if this target path is already claimed by another inline match or
    // any of its flattened body items already has `matched_added == true`.
    let already_consumed = ctx.claimed_targets.contains(&target_path)
        || ctx
            .added_body_items
            .iter()
            .enumerate()
            .any(|(idx, (path, _))| *path == target_path.as_str() && ctx.matched_added[idx]);
    if already_consumed {
        violations.push(MoveViolation {
            location: target_path.clone(),
            message: format!(
                "added module file `{target_path}` is consumed by more than one base item; \
                 strict two-phase matching forbids double-consumption of one added file"
            ),
        });
        return false;
    }

    // Every preservation layer is checked independently so all drift classes
    // are reported in one pass.
    let inner_ok = check_inline_inner_attrs(name, target, inner_attrs, violations);
    let children_ok =
        check_inline_child_mods(ctx.source_path, name, target, child_mods, violations);
    let body_ok = check_inline_body_tokens(name, target, body_tokens, violations);
    let ok = inner_ok && children_ok && body_ok;

    if ok {
        for (idx, (path, _)) in ctx.added_body_items.iter().enumerate() {
            if *path == target_path.as_str() {
                ctx.matched_added[idx] = true;
            }
        }
        ctx.claimed_targets.insert(target_path);
    }
    ok
}

/// Select the head-side `mod <name>;` declaration whose outer header signature
/// exactly matches the base inline module. Same-named declarations under
/// mutually exclusive cfg predicates are considered in source order (P2-1).
fn find_matching_head_mod<'a>(
    name: &str,
    outer_header: &[String],
    head_mod_decls: &'a [HeadModDecl],
    violations: &mut Vec<MoveViolation>,
) -> Option<&'a HeadModDecl> {
    let same_name: Vec<&'a HeadModDecl> = head_mod_decls
        .iter()
        .filter(|decl| decl.name.as_str() == name)
        .collect();
    if same_name.is_empty() {
        violations.push(MoveViolation {
            location: "head".to_string(),
            message: format!("inline `mod {name}` removed without adding `mod {name};` to source"),
        });
        return None;
    }
    let Some(head_decl) = same_name
        .iter()
        .copied()
        .find(|decl| decl.header_sig.as_slice() == outer_header)
    else {
        violations.push(MoveViolation {
            location: "head".to_string(),
            message: format!(
                "externalized inline `mod {name}` outer header changed: base {outer_header:?} \
                 but head `mod {name};` declaration(s) have {:?}; dropped or changed \
                 `#[cfg(test)]`/allow/visibility attributes are not a pure move",
                same_name.iter().map(|d| &d.header_sig).collect::<Vec<_>>()
            ),
        });
        return None;
    };
    Some(head_decl)
}

/// P1-6: the inline module's non-doc inner attributes must equal the target
/// file's file-level inner attributes (literal spaces preserved).
fn check_inline_inner_attrs(
    name: &str,
    target: &AddedFile<'_>,
    inner_attrs: &[String],
    violations: &mut Vec<MoveViolation>,
) -> bool {
    if target.inner_attrs.as_slice() == inner_attrs {
        return true;
    }
    violations.push(MoveViolation {
        location: target.path.to_string(),
        message: format!(
            "inner attributes of externalized `mod {name}` do not match target file {}: \
             inline module has {inner_attrs:?}, target file has {:?}",
            target.path, target.inner_attrs
        ),
    });
    false
}

/// P1-6: the base inline module's out-of-line child `mod child;` declarations
/// must form a strict 1-to-1 multiset with the target file's top-level
/// out-of-line `mod` declarations (same normalized tokens, attrs included; no
/// missing AND no extra children). Additionally each matched child's resolved
/// repository candidate paths must be identical on the base virtual layout
/// (`<module_dir(source_path)>/<inline_name>.rs` as the declaring file) and
/// the target layout (`target.path`), so moving `mod foo { mod bar; }` to an
/// unrelated directory cannot silently change where `bar` is loaded from.
fn check_inline_child_mods(
    source_path: &str,
    inline_name: &str,
    target: &AddedFile<'_>,
    child_mods: &[ChildModDecl],
    violations: &mut Vec<MoveViolation>,
) -> bool {
    let target_child_decls: Vec<&ParsedItem> = target
        .items
        .iter()
        .filter(|item| matches!(item.kind, ItemKind::HeaderModDecl { .. }))
        .collect();
    let mut child_used = vec![false; target_child_decls.len()];
    let mut all_match = true;

    // The inline block `mod inline_name { ... }` in `source_path` occupies the
    // virtual declaring file `<module_directory(source_path)>/<inline_name>.rs`
    // (or `<inline_name>.rs` at a root layout).
    let base_module_dir = module_directory(source_path);
    let base_virtual_declaring = if base_module_dir.is_empty() {
        format!("{inline_name}.rs")
    } else {
        format!("{base_module_dir}/{inline_name}.rs")
    };

    for child in child_mods {
        let found = target_child_decls
            .iter()
            .enumerate()
            .find_map(|(idx, decl)| {
                (!child_used[idx] && decl.raw_tokens == child.raw_tokens).then_some(idx)
            });
        let Some(idx) = found else {
            all_match = false;
            violations.push(MoveViolation {
                location: target.path.to_string(),
                message: format!(
                    "out-of-line child module declaration `{}` from inline `mod {inline_name}` is \
                     missing or changed in target file {}",
                    child.label, target.path
                ),
            });
            continue;
        };
        child_used[idx] = true;
        let target_path_attr = match &target_child_decls[idx].kind {
            ItemKind::HeaderModDecl { path_attr, .. } => path_attr.clone(),
            _ => None,
        };

        let base_candidates = resolve_mod_candidates(
            &base_virtual_declaring,
            &child.name,
            child.path_attr.as_deref(),
        );
        let target_candidates =
            resolve_mod_candidates(target.path, &child.name, target_path_attr.as_deref());
        match (base_candidates, target_candidates) {
            (Ok(base_c), Ok(target_c)) if base_c == target_c => {}
            (Ok(base_c), Ok(target_c)) => {
                all_match = false;
                violations.push(MoveViolation {
                    location: target.path.to_string(),
                    message: format!(
                        "child module `{}` resolution changed when inline `mod {inline_name}` \
                         moved: base candidates {base_c:?} (declared inside \
                         `{base_virtual_declaring}`) vs target candidates {target_c:?} \
                         (from `{}`); the child file must resolve to the same repository path",
                        child.name, target.path
                    ),
                });
            }
            (Err(err), _) | (_, Err(err)) => {
                all_match = false;
                violations.push(MoveViolation {
                    location: target.path.to_string(),
                    message: err,
                });
            }
        }
    }

    // P1-6: no EXTRA child declarations may appear in the target.
    for (idx, decl) in target_child_decls.iter().enumerate() {
        if !child_used[idx] {
            all_match = false;
            violations.push(MoveViolation {
                location: target.path.to_string(),
                message: format!(
                    "extra out-of-line child module declaration `{}` in target file {} has no \
                     matching child in the base inline `mod {inline_name}`; the child-mod \
                     multiset must be exactly 1-to-1",
                    decl.label, target.path
                ),
            });
        }
    }
    all_match
}

/// P1-6: the moved module's body items must token-match the target file's
/// items. Out-of-line child `mod` declarations are excluded (they are checked
/// 1-to-1 by [`check_inline_child_mods`]); everything else — including
/// top-level `use` declarations such as `use super::*;` — is included so an
/// inline-use mutation is a hard mismatch.
fn check_inline_body_tokens(
    name: &str,
    target: &AddedFile<'_>,
    body_tokens: &[String],
    violations: &mut Vec<MoveViolation>,
) -> bool {
    let mut combined_target_tokens = Vec::new();
    for t_item in &target.items {
        if !matches!(t_item.kind, ItemKind::HeaderModDecl { .. }) {
            combined_target_tokens.extend(t_item.raw_tokens.iter().cloned());
        }
    }
    if combined_target_tokens == body_tokens {
        return true;
    }
    violations.push(MoveViolation {
        location: target.path.to_string(),
        message: format!("tokens of moved `mod {name}` do not match original inline module"),
    });
    false
}

fn match_moved_body(
    base_item: &ParsedItem,
    added_body_items: &[(&str, &ParsedItem)],
    matched_added: &mut [bool],
    claimed_targets: &BTreeSet<String>,
    flags: &mut Vec<MoveFlag>,
    violations: &mut Vec<MoveViolation>,
) -> bool {
    let ItemKind::MovedBody {
        tokens,
        visibility_stripped,
    } = &base_item.kind
    else {
        return false;
    };
    let label = &base_item.label;
    let found = added_body_items
        .iter()
        .enumerate()
        .position(|(idx, (path, cand))| {
            if matched_added[idx] || claimed_targets.contains(*path) {
                return false;
            }
            if cand.raw_tokens == *tokens {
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

/// Module identity carried by a boundary sequence entry for pairing base
/// inline modules with head out-of-line `mod name;` declarations.
struct BoundaryModInfo {
    /// Module name.
    name: String,
    /// Canonical outer header signature (non-doc attrs + visibility + mod name).
    header_sig: Vec<String>,
    /// True for an out-of-line `mod name;` declaration, false for an inline
    /// `mod name { ... }` block.
    is_out_of_line: bool,
}

/// One top-level item's position relative to `macro_rules!` boundaries.
struct BoundaryEntry {
    /// Normalized item token vector (identity for shared-item matching).
    tokens: Vec<String>,
    /// Human-readable item label.
    label: String,
    /// Number of `macro_rules!` definitions preceding this item.
    rank: usize,
    /// Whether this entry is itself a `macro_rules!` definition.
    is_macro_rules: bool,
    /// Module pairing info when this entry is a `mod` item.
    mod_info: Option<BoundaryModInfo>,
}

/// Build the boundary-rank sequence for a parsed source's top-level items.
fn macro_boundary_sequence(source: &str, items: &[Item]) -> Vec<BoundaryEntry> {
    let mut boundary_count = 0usize;
    let mut sequence = Vec::with_capacity(items.len());
    for item in items {
        // `ItemMacro.ident` is `Some(rule_name)` for `macro_rules! name { ... }`
        // and `None` for ordinary macro invocations at item position.
        let is_macro_rules = matches!(item, Item::Macro(macro_item) if macro_item.ident.is_some());
        let rank = boundary_count;
        if is_macro_rules {
            boundary_count += 1;
        }
        let mod_info = match item {
            Item::Mod(module) => Some(BoundaryModInfo {
                name: module.ident.to_string(),
                header_sig: mod_outer_header_signature(
                    source,
                    &module.attrs,
                    &module.vis,
                    &module.ident,
                ),
                is_out_of_line: module.content.is_none(),
            }),
            _ => None,
        };
        sequence.push(BoundaryEntry {
            tokens: normalize_item_tokens(source, item),
            label: item_label(item),
            rank,
            is_macro_rules,
            mod_info,
        });
    }
    sequence
}

/// P1-7/P1-9: reject kept items and extracted inline modules that cross a
/// `macro_rules!` textual-scoping boundary between the base and head versions
/// of the modified source file.
///
/// Matching is strict 1-to-1 with consumed-slot bitmaps so duplicate identical
/// items each consume a distinct head slot and every pair's rank is checked.
/// Base inline `mod foo { ... }` blocks are additionally paired with head
/// out-of-line `mod foo;` declarations by exact name + outer header signature.
/// When neither endpoint defines any `macro_rules!` item this is a no-op, so
/// ordering-independent moves in the legacy fixtures stay green.
fn macro_boundary_order_violations(base_source: &str, head_source: &str) -> Vec<MoveViolation> {
    let Ok(base_file) = syn::parse_file(base_source) else {
        return Vec::new();
    };
    let Ok(head_file) = syn::parse_file(head_source) else {
        return Vec::new();
    };
    let base_sequence = macro_boundary_sequence(base_source, &base_file.items);
    let head_sequence = macro_boundary_sequence(head_source, &head_file.items);
    let base_has_rules = base_sequence.iter().any(|entry| entry.is_macro_rules);
    let head_has_rules = head_sequence.iter().any(|entry| entry.is_macro_rules);
    if !base_has_rules && !head_has_rules {
        return Vec::new();
    }
    let mut violations = Vec::new();

    // Phase 1: kept top-level items, strict 1-to-1 over identical token vectors.
    let mut used_head = vec![false; head_sequence.len()];
    for base_entry in &base_sequence {
        // Items moved into added files have no identical counterpart in the
        // head source and are handled by the body matcher; only kept items are
        // subject to the boundary-order rule.
        let Some(head_pos) = head_sequence
            .iter()
            .enumerate()
            .find_map(|(idx, head_entry)| {
                (!used_head[idx] && head_entry.tokens == base_entry.tokens).then_some(idx)
            })
        else {
            continue;
        };
        used_head[head_pos] = true;
        let head_entry = &head_sequence[head_pos];
        if head_entry.rank != base_entry.rank {
            violations.push(MoveViolation {
                location: "head".to_string(),
                message: format!(
                    "item `{}` crossed a `macro_rules!` boundary (base rank {}, head rank {}); \
                     macro_rules textual scoping makes reordering across a shadowing definition unsafe",
                    base_entry.label, base_entry.rank, head_entry.rank
                ),
            });
        }
    }

    // Phase 2: extracted inline modules paired with head out-of-line stubs by
    // exact name and outer header signature, also 1-to-1.
    let mut used_head_mod = vec![false; head_sequence.len()];
    for base_entry in base_sequence.iter().filter(|entry| {
        entry
            .mod_info
            .as_ref()
            .is_some_and(|info| !info.is_out_of_line)
    }) {
        let Some(base_mod) = &base_entry.mod_info else {
            continue;
        };
        let Some(head_pos) = head_sequence
            .iter()
            .enumerate()
            .find_map(|(idx, head_entry)| {
                let head_mod = head_entry.mod_info.as_ref()?;
                if used_head_mod[idx] || !head_mod.is_out_of_line {
                    return None;
                }
                (head_mod.name == base_mod.name && head_mod.header_sig == base_mod.header_sig)
                    .then_some(idx)
            })
        else {
            continue;
        };
        used_head_mod[head_pos] = true;
        let head_rank = head_sequence[head_pos].rank;
        if head_rank != base_entry.rank {
            violations.push(MoveViolation {
                location: "head".to_string(),
                message: format!(
                    "inline module `{}` crossed a `macro_rules!` boundary (base rank {}, head rank {}); \
                     moving an extracted module across a macro definition changes textual macro scoping",
                    base_mod.name, base_entry.rank, head_rank
                ),
            });
        }
    }
    violations
}

/// Codex High R3 P1-5: reject head trees containing an ambiguous module
/// layout where both `<dir>/<name>.rs` and `<dir>/<name>/mod.rs` exist.
///
/// Every non-`mod.rs` tree path `dir/name.rs` is checked for the sibling
/// `dir/name/mod.rs`; the `mod.rs` side of a pair is detected when its
/// `dir/name.rs` sibling is iterated.
fn ambiguous_layout_violations(head_rust_paths: &[String]) -> Vec<MoveViolation> {
    let tree: BTreeSet<&str> = head_rust_paths.iter().map(String::as_str).collect();
    let mut violations = Vec::new();
    for path in head_rust_paths {
        let Some(stem) = path.strip_suffix(".rs") else {
            continue;
        };
        if stem == "mod" || stem.ends_with("/mod") {
            continue;
        }
        let mod_rs_path = format!("{stem}/mod.rs");
        if tree.contains(mod_rs_path.as_str()) {
            violations.push(MoveViolation {
                location: path.clone(),
                message: format!(
                    "ambiguous module layout in head: both `{path}` and `{mod_rs_path}` exist; \
                     rustc cannot uniquely resolve `mod {stem_name};` for this directory",
                    stem_name = stem.rsplit('/').next().unwrap_or(stem)
                ),
            });
        }
    }
    violations
}

/// Codex High R3 P1-8: compute the transitive set of repository-relative Rust
/// paths reachable from the head source's `mod` declarations.
///
/// Seeds come from [`resolve_mod_candidates`] for every head `mod` declaration
/// intersected with the actual head tree. BFS recurses through `mod`
/// declarations inside reachable ADDED files (the only file contents the pure
/// verifier receives); pre-existing tree files are already represented by the
/// tree intersection at seed time.
fn compute_reachable_rust_files(
    source_path: &str,
    head_mod_decls: &[HeadModDecl],
    added_map: &[AddedFile<'_>],
    head_rust_paths: &BTreeSet<String>,
) -> BTreeSet<String> {
    let mut reachable: BTreeSet<String> = BTreeSet::new();
    let mut queue: VecDeque<String> = VecDeque::new();
    for decl in head_mod_decls {
        push_reachable_candidates(
            source_path,
            &decl.name,
            decl.path_attr.as_deref(),
            head_rust_paths,
            &mut reachable,
            &mut queue,
        );
    }
    while let Some(path) = queue.pop_front() {
        let Some(added) = added_map.iter().find(|added| added.path == path) else {
            continue;
        };
        for item in &added.items {
            if let ItemKind::HeaderModDecl {
                name, path_attr, ..
            } = &item.kind
            {
                push_reachable_candidates(
                    &path,
                    name,
                    path_attr.as_deref(),
                    head_rust_paths,
                    &mut reachable,
                    &mut queue,
                );
            }
        }
    }
    reachable
}

/// Resolve one `mod` declaration's candidates and enqueue those present in the
/// head tree, recording them in the reachable set.
fn push_reachable_candidates(
    declaring: &str,
    name: &str,
    path_attr: Option<&str>,
    head_rust_paths: &BTreeSet<String>,
    reachable: &mut BTreeSet<String>,
    queue: &mut VecDeque<String>,
) {
    let Ok(candidates) = resolve_mod_candidates(declaring, name, path_attr) else {
        return;
    };
    for candidate in candidates {
        if head_rust_paths.contains(&candidate) && reachable.insert(candidate.clone()) {
            queue.push_back(candidate);
        }
    }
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
            let header_sig =
                mod_outer_header_signature(source, &item_mod.attrs, &item_mod.vis, &item_mod.ident);
            if let Some((_, content)) = item_mod.content {
                let mut body_tokens = Vec::new();
                let mut child_mods = Vec::new();
                for sub in content {
                    // P1-6: an out-of-line `mod child;` is a child module
                    // declaration matched 1-to-1 against the extraction target
                    // (with resolved-candidate equality); it is not part of the
                    // inline body token stream. Every other item — including
                    // `use` declarations and nested inline modules — is
                    // preserved verbatim in `body_tokens`, so mutating an
                    // inline `use super::*;` can no longer slip through.
                    if let Item::Mod(ref sub_mod) = sub
                        && sub_mod.content.is_none()
                    {
                        child_mods.push(ChildModDecl {
                            label: format!("mod {};", sub_mod.ident),
                            name: sub_mod.ident.to_string(),
                            path_attr: extract_path_attr(&sub_mod.attrs),
                            raw_tokens: normalize_item_tokens(source, &sub),
                        });
                        continue;
                    }
                    body_tokens.extend(normalize_item_tokens(source, &sub));
                }
                let inner_attrs = mod_inner_attr_signature(source, &item_mod.attrs);
                ParsedItem {
                    label: format!("mod {name}"),
                    kind: ItemKind::InlineMod {
                        name,
                        body_tokens,
                        outer_header: header_sig,
                        inner_attrs,
                        child_mods,
                    },
                    raw_tokens,
                    is_glob_use: false,
                    non_test_attrs,
                }
            } else {
                let path_attr = extract_path_attr(&item_mod.attrs);
                ParsedItem {
                    label: format!("mod {name};"),
                    kind: ItemKind::HeaderModDecl {
                        name,
                        path_attr,
                        header_sig,
                    },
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
    // Codex High R3 P1-3/P1-4: normalization is driven by the parsed AST, not
    // token-level heuristics. First record the source offset of every opaque
    // macro delimiter open so the rendered token stream can route those groups
    // back to the injective raw-macro encoder (this catches both `foo!(...)`
    // and `macro_rules! name { ... }`, where the rule name sits between `!`
    // and the brace). Then a VisitMut pass removes only OPTIONAL trailing
    // commas at parsed punctuated positions and elides single-expr closure
    // block braces. Rendered AST groups retain their original spans, so
    // `flatten_rendered` maps macro groups back to their source offsets.
    let mut macro_collector = MacroOffsetCollector {
        source,
        opens: BTreeSet::new(),
    };
    macro_collector.visit_item(item);

    let mut mutated = item.clone();
    CommaClosureNormalizer.visit_item_mut(&mut mutated);

    let rendered = mutated.to_token_stream();
    let mut out = Vec::new();
    flatten_rendered(&rendered, source, &macro_collector.opens, &mut out);
    out.extend(extract_non_doc_comments(slice));
    out
}

/// Visitor recording the byte offset of the opening delimiter of every
/// `Macro` node (including `macro_rules!` definitions). Macro token streams
/// are opaque to AST traversal, so the delimiter span is the routing key.
struct MacroOffsetCollector<'a> {
    source: &'a str,
    opens: BTreeSet<usize>,
}

impl<'ast> Visit<'ast> for MacroOffsetCollector<'_> {
    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        if let Some((open, _)) = crate::span_byte_range(self.source, mac.delimiter.span().open()) {
            self.opens.insert(open);
        }
        visit::visit_macro(self, mac);
    }
}

/// AST pass normalizing optional trailing commas and single-bare-expression
/// closure block braces (Codex High R3 P1-3/P1-4).
///
/// The 1-element tuple/pattern/type guards are deliberate: `return (x,)` is
/// an `ExprTuple` with one element and a trailing comma that MUST survive so
/// it stays distinct from `return (x)` (an `Expr::Paren`).
struct CommaClosureNormalizer;

impl VisitMut for CommaClosureNormalizer {
    fn visit_expr_call_mut(&mut self, node: &mut ExprCall) {
        let _ = node.args.pop_punct();
        visit_mut::visit_expr_call_mut(self, node);
    }

    fn visit_expr_method_call_mut(&mut self, node: &mut ExprMethodCall) {
        let _ = node.args.pop_punct();
        visit_mut::visit_expr_method_call_mut(self, node);
    }

    fn visit_expr_array_mut(&mut self, node: &mut ExprArray) {
        let _ = node.elems.pop_punct();
        visit_mut::visit_expr_array_mut(self, node);
    }

    fn visit_expr_struct_mut(&mut self, node: &mut ExprStruct) {
        let _ = node.fields.pop_punct();
        visit_mut::visit_expr_struct_mut(self, node);
    }

    fn visit_expr_tuple_mut(&mut self, node: &mut ExprTuple) {
        if node.elems.len() > 1 {
            let _ = node.elems.pop_punct();
        }
        visit_mut::visit_expr_tuple_mut(self, node);
    }

    fn visit_expr_closure_mut(&mut self, node: &mut ExprClosure) {
        // `|| { expr }` (one bare expression statement) normalizes to
        // `|| expr` by replacing the block body with its inner expression;
        // the block braces then disappear from the rendered stream.
        if let Expr::Block(block_expr) = &*node.body
            && block_expr.block.stmts.len() == 1
            && matches!(&block_expr.block.stmts[0], Stmt::Expr(_, None))
            && let Stmt::Expr(inner, None) = &block_expr.block.stmts[0]
        {
            *node.body = inner.clone();
        }
        visit_mut::visit_expr_closure_mut(self, node);
    }

    fn visit_fields_named_mut(&mut self, node: &mut FieldsNamed) {
        let _ = node.named.pop_punct();
        visit_mut::visit_fields_named_mut(self, node);
    }

    fn visit_fields_unnamed_mut(&mut self, node: &mut FieldsUnnamed) {
        let _ = node.unnamed.pop_punct();
        visit_mut::visit_fields_unnamed_mut(self, node);
    }

    fn visit_generics_mut(&mut self, node: &mut Generics) {
        let _ = node.params.pop_punct();
        visit_mut::visit_generics_mut(self, node);
    }

    fn visit_impl_item_fn_mut(&mut self, node: &mut ImplItemFn) {
        let _ = node.sig.inputs.pop_punct();
        visit_mut::visit_impl_item_fn_mut(self, node);
    }

    fn visit_item_enum_mut(&mut self, node: &mut ItemEnum) {
        let _ = node.variants.pop_punct();
        visit_mut::visit_item_enum_mut(self, node);
    }

    fn visit_item_fn_mut(&mut self, node: &mut ItemFn) {
        let _ = node.sig.inputs.pop_punct();
        visit_mut::visit_item_fn_mut(self, node);
    }

    fn visit_pat_slice_mut(&mut self, node: &mut PatSlice) {
        let _ = node.elems.pop_punct();
        visit_mut::visit_pat_slice_mut(self, node);
    }

    fn visit_pat_struct_mut(&mut self, node: &mut PatStruct) {
        let _ = node.fields.pop_punct();
        visit_mut::visit_pat_struct_mut(self, node);
    }

    fn visit_pat_tuple_mut(&mut self, node: &mut PatTuple) {
        if node.elems.len() > 1 {
            let _ = node.elems.pop_punct();
        }
        visit_mut::visit_pat_tuple_mut(self, node);
    }

    fn visit_pat_tuple_struct_mut(&mut self, node: &mut PatTupleStruct) {
        let _ = node.elems.pop_punct();
        visit_mut::visit_pat_tuple_struct_mut(self, node);
    }

    fn visit_trait_item_fn_mut(&mut self, node: &mut TraitItemFn) {
        let _ = node.sig.inputs.pop_punct();
        visit_mut::visit_trait_item_fn_mut(self, node);
    }

    fn visit_type_fn_ptr_mut(&mut self, node: &mut TypeFnPtr) {
        let _ = node.inputs.pop_punct();
        visit_mut::visit_type_fn_ptr_mut(self, node);
    }

    fn visit_type_tuple_mut(&mut self, node: &mut TypeTuple) {
        if node.elems.len() > 1 {
            let _ = node.elems.pop_punct();
        }
        visit_mut::visit_type_tuple_mut(self, node);
    }

    fn visit_use_group_mut(&mut self, node: &mut UseGroup) {
        let _ = node.items.pop_punct();
        visit_mut::visit_use_group_mut(self, node);
    }

    fn visit_where_clause_mut(&mut self, node: &mut WhereClause) {
        let _ = node.predicates.pop_punct();
        visit_mut::visit_where_clause_mut(self, node);
    }

    fn visit_angle_bracketed_generic_arguments_mut(
        &mut self,
        node: &mut AngleBracketedGenericArguments,
    ) {
        let _ = node.args.pop_punct();
        visit_mut::visit_angle_bracketed_generic_arguments_mut(self, node);
    }
}

/// Faithfully flatten a rendered AST token stream into comparable token
/// strings. Ordinary groups recurse with every comma/punct preserved (comma
/// normalization already happened in the AST pass); groups whose open span
/// matches a recorded macro delimiter are encoded injectively via
/// [`flatten_macro_raw`] so macro matchers keep every comma and spacing detail.
fn flatten_rendered(
    stream: &TokenStream,
    source: &str,
    macro_opens: &BTreeSet<usize>,
    out: &mut Vec<String>,
) {
    for tt in stream.clone() {
        match tt {
            TokenTree::Group(group) => {
                let open_byte =
                    crate::span_byte_range(source, group.span_open()).map(|(start, _)| start);
                let is_macro_group = open_byte.is_some_and(|byte| macro_opens.contains(&byte));
                let (open, close) = match group.delimiter() {
                    Delimiter::Parenthesis => ("(", ")"),
                    Delimiter::Brace => ("{", "}"),
                    Delimiter::Bracket => ("[", "]"),
                    Delimiter::None => ("", ""),
                };
                if !open.is_empty() {
                    out.push(open.to_string());
                }
                if is_macro_group {
                    flatten_macro_raw(&group.stream(), out);
                } else {
                    flatten_rendered(&group.stream(), source, macro_opens, out);
                }
                if !close.is_empty() {
                    out.push(close.to_string());
                }
            }
            TokenTree::Punct(punct) => out.push(punct.as_char().to_string()),
            TokenTree::Ident(ident) => out.push(ident.to_string()),
            TokenTree::Literal(literal) => out.push(literal.to_string()),
        }
    }
}

/// Flatten an opaque macro argument stream with an injective, spacing-aware
/// encoding. Puncts carry their `Joint`/`Alone` spacing (`MP:+J` vs `MP:+A`),
/// idents and literals are prefixed to avoid collisions with ordinary token
/// strings, and nested groups are recursed raw so no comma or delimiter is
/// dropped or normalized away (Codex High R2 P1-5).
fn flatten_macro_raw(stream: &TokenStream, out: &mut Vec<String>) {
    for tt in stream.clone() {
        match tt {
            TokenTree::Group(group) => {
                let (open, close) = match group.delimiter() {
                    Delimiter::Parenthesis => ("(", ")"),
                    Delimiter::Brace => ("{", "}"),
                    Delimiter::Bracket => ("[", "]"),
                    Delimiter::None => ("", ""),
                };
                if !open.is_empty() {
                    out.push(format!("MDELIM:{open}"));
                }
                flatten_macro_raw(&group.stream(), out);
                if !close.is_empty() {
                    out.push(format!("MDELIM:{close}"));
                }
            }
            TokenTree::Punct(punct) => {
                let spacing = if punct.spacing() == proc_macro2::Spacing::Joint {
                    "J"
                } else {
                    "A"
                };
                out.push(format!("MP:{}{spacing}", punct.as_char()));
            }
            TokenTree::Ident(ident) => {
                out.push(format!("MI:{ident}"));
            }
            TokenTree::Literal(literal) => {
                out.push(format!("ML:{literal}"));
            }
        }
    }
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
