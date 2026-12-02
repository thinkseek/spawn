//! CLI entrypoint for `spawn-check` (`#385`).

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitCode};

use spawn_check::{
    CheckKind, Diagnostic, ExplicitPathRole, LintAuditMode, MoveCheckReport, RawDiffRecord,
    Severity, TreeModeEntry, audit_cargo_manifest, audit_core_purity_ratcheted,
    audit_crate_lint_attrs, audit_rust_lints, audit_rust_tests, audit_rust_tests_in_ranges,
    check_explicit_path_endpoint, extract_cargo_target_roots, is_regular_diff_mode,
    parse_ls_tree_modes, parse_raw_diff_z, tree_mode_map, verify_pure_move_with_context,
};

// Codex High R6 P1-1/P2-1: the trust-boundary git resolver moved out of the
// CLI root into its own module so the env-boundary allowlist names exactly
// the file that performs the raw inherited-PATH trust scan.
mod trusted_git;

const USAGE_TEXT: &str = "Usage:\n  spawn-check audit-tests [--touched <s-e,s-e>] <file.rs>...\n  spawn-check audit-lints [--mode root|submodule] [--allow-submodule] <file.rs>...\n  spawn-check audit-core <spawn-core-src-dir>...\n  spawn-check audit-manifests <Cargo.toml>...\n  spawn-check move-check [-C <repo>] [--allow <path>]... <base> <head> <source>";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("audit-tests") => cmd_audit_tests(&args[1..]),
        Some("audit-lints") => cmd_audit_lints(&args[1..]),
        Some("audit-core") => cmd_audit_core(&args[1..]),
        Some("audit-manifests") => cmd_audit_manifests(&args[1..]),
        Some("move-check") => cmd_move_check(&args[1..]),
        // R4 P2-8: informational flags print to stdout and succeed.
        Some("--help" | "-h") => {
            println!("{USAGE_TEXT}");
            ExitCode::SUCCESS
        }
        Some("--version" | "-V") => {
            println!("spawn-check {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        // R4 P2-8: a missing subcommand or an unknown command is a usage
        // error: diagnostic + usage on stderr and exit code 2 (never success).
        None => {
            eprintln!("spawn-check: missing subcommand");
            eprintln!("{USAGE_TEXT}");
            ExitCode::from(2)
        }
        Some(other) => {
            eprintln!("spawn-check: unknown subcommand `{other}`");
            eprintln!("{USAGE_TEXT}");
            ExitCode::from(2)
        }
    }
}

fn parse_ranges(spec: &str) -> Result<Vec<(usize, usize)>, String> {
    let mut ranges = Vec::new();
    for part in spec.split([',', ' ']).filter(|s| !s.is_empty()) {
        let Some((s_raw, e_raw)) = part.split_once('-') else {
            return Err(format!("invalid range `{part}`, expected <start>-<end>"));
        };
        let start = s_raw
            .parse::<usize>()
            .map_err(|_| format!("invalid start line `{s_raw}`"))?;
        let end = e_raw
            .parse::<usize>()
            .map_err(|_| format!("invalid end line `{e_raw}`"))?;
        ranges.push((start, end));
    }
    Ok(ranges)
}

fn print_diagnostics(diags: &[Diagnostic]) -> bool {
    let mut has_error = false;
    for diag in diags {
        eprintln!(
            "{}:{}:{}: {:?}: {}",
            diag.path, diag.line, diag.column, diag.kind, diag.message
        );
        if diag.severity == Severity::Error {
            has_error = true;
        }
    }
    has_error
}

fn cmd_audit_tests(args: &[String]) -> ExitCode {
    let mut touched: Option<Vec<(usize, usize)>> = None;
    let mut files = Vec::new();
    let mut idx = 0usize;
    while idx < args.len() {
        if args[idx] == "--touched" {
            let Some(spec) = args.get(idx + 1) else {
                eprintln!("--touched requires <start-end,start-end>");
                return ExitCode::from(2);
            };
            match parse_ranges(spec) {
                Ok(parsed) => touched = Some(parsed),
                Err(msg) => {
                    eprintln!("spawn-check audit-tests: {msg}");
                    return ExitCode::from(2);
                }
            }
            idx += 2;
        } else {
            files.push(&args[idx]);
            idx += 1;
        }
    }
    if files.is_empty() {
        eprintln!("missing <file.rs>...");
        return ExitCode::from(2);
    }

    let mut failed = false;
    for path in files {
        let Ok(src) = fs::read_to_string(path) else {
            eprintln!("cannot read {path}");
            return ExitCode::from(2);
        };
        let diags = match touched.as_deref() {
            Some(ranges) => audit_rust_tests_in_ranges(path, &src, ranges),
            None => audit_rust_tests(path, &src),
        };
        if print_diagnostics(&diags) {
            failed = true;
        }
    }
    if failed {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

fn cmd_audit_lints(args: &[String]) -> ExitCode {
    let mut mode: Option<LintAuditMode> = None;
    let mut files = Vec::new();
    let mut idx = 0usize;
    while idx < args.len() {
        let arg = &args[idx];
        if arg == "--mode" {
            let Some(value) = args.get(idx + 1) else {
                eprintln!("audit-lints: --mode requires `root` or `submodule`");
                return ExitCode::from(2);
            };
            mode = Some(match value.as_str() {
                "root" => LintAuditMode::Root,
                "submodule" => LintAuditMode::Submodule,
                other => {
                    eprintln!("audit-lints: invalid --mode `{other}` (expected root|submodule)");
                    return ExitCode::from(2);
                }
            });
            idx += 2;
        } else if let Some(value) = arg.strip_prefix("--mode=") {
            mode = Some(match value {
                "root" => LintAuditMode::Root,
                "submodule" => LintAuditMode::Submodule,
                other => {
                    eprintln!("audit-lints: invalid --mode `{other}` (expected root|submodule)");
                    return ExitCode::from(2);
                }
            });
            idx += 1;
        } else if arg == "--allow-submodule" {
            // Convenience alias: every listed file is a non-root module.
            mode = Some(LintAuditMode::Submodule);
            idx += 1;
        } else {
            files.push(arg.clone());
            idx += 1;
        }
    }
    if files.is_empty() {
        eprintln!("missing <file.rs>...");
        return ExitCode::from(2);
    }
    let mut failed = false;
    for path in &files {
        let Ok(src) = fs::read_to_string(path) else {
            eprintln!("cannot read {path}");
            return ExitCode::from(2);
        };
        let diags = if let Some(explicit) = mode {
            audit_rust_lints(path, &src, explicit)
        } else {
            // Backwards-compatible path heuristic for direct CLI callers.
            let is_root = path.ends_with("/src/lib.rs")
                || path.ends_with("/src/main.rs")
                || path == "src/lib.rs"
                || path == "src/main.rs";
            audit_crate_lint_attrs(path, &src, is_root)
        };
        if print_diagnostics(&diags) {
            failed = true;
        }
    }
    if failed {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

/// Reject `root` when ANY component prefix is a symlink, not only the final
/// component (Codex High R5 P2-4). `fs::symlink_metadata` is used on each
/// accumulated prefix so the symlink itself is never followed. `Prefix`
/// (Windows drive) and `RootDir` are pushed as bases without being stat'd as
/// components; `.` contributes nothing; `..` is pushed and resolved by the
/// kernel during the lstat of the accumulated prefix.
///
/// On macOS the OS roots `/var` and `/tmp` are themselves symlinks to
/// `/private/...`; callers that pass a raw `std::env::temp_dir()` path will
/// therefore be rejected there. The r5 unit test skips itself when the temp
/// root is a symlink; production audit inputs on the Linux gate host have
/// real `/tmp` and `/data01` roots (verified with `readlink -f`).
fn reject_symlinked_ancestor(root: &Path) -> Result<(), String> {
    let mut prefix = PathBuf::new();
    for component in root.components() {
        match component {
            Component::Prefix(prefix_component) => {
                prefix.push(prefix_component.as_os_str());
            }
            Component::RootDir => {
                prefix.push(Component::RootDir.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                prefix.push("..");
            }
            Component::Normal(name) => {
                prefix.push(name);
                let meta = fs::symlink_metadata(&prefix)
                    .map_err(|err| format!("stat path component {}: {err}", prefix.display()))?;
                if meta.file_type().is_symlink() {
                    return Err(format!(
                        "symlinked path component `{}` is forbidden in audit-core input; \
                         symlinked ancestors are not followed",
                        prefix.display()
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Collect every `.rs` file under `root` without following symlinks (R4 P2-5,
/// R5 P2-4).
///
/// Unlike the old heuristic this recurses into every directory (including
/// `tests/` and any `tests.rs` file) and fails closed with an error (exit 2)
/// when ANY component prefix of the input root or any directory entry is a
/// symlink or a directory entry cannot be read.
fn collect_rust_files_strict(root: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    // R5 P2-4: check the whole ancestor chain of the input (the final
    // `symlink_metadata(root)` below only covers the last component).
    reject_symlinked_ancestor(root)?;
    let meta =
        fs::symlink_metadata(root).map_err(|err| format!("stat {}: {err}", root.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "symlink `{}` is forbidden in audit-core input",
            root.display()
        ));
    }
    if meta.is_file() {
        if root.extension().is_some_and(|ext| ext == "rs") {
            out.push(root.to_path_buf());
        }
        return Ok(());
    }
    if !meta.is_dir() {
        return Err(format!(
            "not a regular file or directory: {}",
            root.display()
        ));
    }
    let entries =
        fs::read_dir(root).map_err(|err| format!("read_dir {}: {err}", root.display()))?;
    for entry in entries {
        let entry =
            entry.map_err(|err| format!("read_dir entry under {}: {err}", root.display()))?;
        let path = entry.path();
        let file_type = entry
            .file_type()
            .map_err(|err| format!("file_type {}: {err}", path.display()))?;
        if file_type.is_symlink() {
            return Err(format!(
                "symlink `{}` is forbidden in audit-core input",
                path.display()
            ));
        }
        if file_type.is_dir() {
            collect_rust_files_strict(&path, out)?;
        } else if file_type.is_file() && path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
    Ok(())
}

/// Extract an explicit `#[path = "..."]` value from a module's attributes.
fn path_attr_value(attrs: &[syn::Attribute]) -> Option<String> {
    for attr in attrs {
        if !attr.path().is_ident("path") {
            continue;
        }
        if let syn::Meta::NameValue(nv) = &attr.meta
            && let syn::Expr::Lit(syn::ExprLit {
                lit: syn::Lit::Str(lit),
                ..
            }) = &nv.value
        {
            return Some(lit.value());
        }
    }
    None
}

/// Parse comma-separated `Meta` arms from a cfg predicate token stream
/// (syn 3 has no direct `Parse` impl for `Punctuated`; mirror
/// `lints::parse_meta_entries`).
fn parse_cfg_meta_entries(tokens: &proc_macro2::TokenStream) -> Result<Vec<syn::Meta>, syn::Error> {
    struct MetaEntries(Vec<syn::Meta>);

    impl syn::parse::Parse for MetaEntries {
        fn parse(input: syn::parse::ParseStream<'_>) -> syn::Result<Self> {
            let mut entries = Vec::new();
            while !input.is_empty() {
                entries.push(input.parse::<syn::Meta>()?);
                if input.peek(syn::token::Comma) {
                    input.parse::<syn::token::Comma>()?;
                }
            }
            Ok(MetaEntries(entries))
        }
    }

    syn::parse2::<MetaEntries>(tokens.clone()).map(|entries| entries.0)
}

/// Codex High R5 P2-2: whether a parsed `#[cfg(...)]` PREDICATE requires the
/// test configuration. Only the predicate inside a `cfg` attribute reaches
/// this function; `cfg_attr` is never interpreted as a test gate.
///
/// Contract:
/// - bare `test` path -> `true`;
/// - `not(_)` -> `false` (conservative: `cfg(not(test))` is a PRODUCTION
///   edge, never a test-only one);
/// - `all(list)` -> any arm requires test;
/// - `any(list)` -> non-empty AND every arm requires test;
/// - anything else (name-values, unknown lists) -> `false`.
fn cfg_requires_test(meta: &syn::Meta) -> bool {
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
                Some("all") => parse_cfg_meta_entries(&list.tokens)
                    .is_ok_and(|arms| arms.iter().any(cfg_requires_test)),
                Some("any") => parse_cfg_meta_entries(&list.tokens)
                    .is_ok_and(|arms| !arms.is_empty() && arms.iter().all(cfg_requires_test)),
                // `not(...)` and unknown combinators are never classified as
                // test-only by the conservative audit walker.
                _ => false,
            }
        }
    }
}

/// Whether ANY `#[cfg(...)]` attribute on `attrs` carries a predicate that
/// requires test. Attributes whose outer path is not `cfg` (including
/// `cfg_attr`) are ignored (R5 P2-2). In syn 3 `attr.meta` for
/// `#[cfg(P)]` is the outer `cfg(...)` list whose tokens are `P`; unwrap one
/// layer before evaluating the predicate.
fn cfg_attrs_require_test(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        if !attr.path().is_ident("cfg") {
            return false;
        }
        match &attr.meta {
            syn::Meta::List(outer)
                if outer
                    .path
                    .segments
                    .last()
                    .is_some_and(|segment| segment.ident == "cfg") =>
            {
                match syn::parse2::<syn::Meta>(outer.tokens.clone()) {
                    Ok(predicate) => cfg_requires_test(&predicate),
                    Err(_) => false,
                }
            }
            other => cfg_requires_test(other),
        }
    })
}

/// True for a file-level inner `#![cfg(test)]` attribute (R5 P2-2 syn-Meta
/// semantics; compound predicates such as `#![cfg(all(test, unix))]` also
/// count, while `#![cfg(not(test))]` does not).
fn file_has_inner_cfg_test(file: &syn::File) -> bool {
    file.attrs.iter().any(|attr| {
        matches!(attr.style, syn::AttrStyle::Inner(_))
            && cfg_attrs_require_test(std::slice::from_ref(attr))
    })
}

/// Lexically normalize a path to an absolute `PathBuf` without filesystem IO.
/// Relative paths are anchored at the process CWD. `.` components are dropped
/// and `..` pops the accumulated prefix. The strict collector has already
/// rejected symlinked ancestors of audited roots, so lexical keys are stable
/// identities for collected files and their resolved candidates (R5 P2-3).
fn audit_abs_path(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    let mut normalized = PathBuf::new();
    for component in abs.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

/// Absolute, forward-slash-normalized identity key for an audit path. Both
/// `audit-core crates/spawn-core/src` and
/// `audit-core /abs/.../crates/spawn-core/src` therefore key the same file
/// identically (R5 P2-3).
fn audit_abs_key(path: &Path) -> String {
    audit_abs_path(path).to_string_lossy().replace('\\', "/")
}

/// Whether a path relative to the audited source directory is a production
/// Cargo target root whose child modules live in its parent directory:
/// `lib.rs`, `main.rs`, `bin/<name>.rs`, or `bin/<tool>/main.rs`.
// The gate's module contract is lowercase `.rs` only (mirrors
// `move_check::has_rs_extension`); `Foo.RS` must not be treated as Rust.
#[allow(clippy::case_sensitive_file_extension_comparisons)]
fn audit_is_src_target_root(rel_slash: &str) -> bool {
    if matches!(rel_slash, "lib.rs" | "main.rs") {
        return true;
    }
    let components: Vec<&str> = rel_slash.split('/').collect();
    matches!(components.as_slice(), ["bin", name] if name.ends_with(".rs") && !name.starts_with('.'))
        || matches!(components.as_slice(), ["bin", _tool, "main.rs"])
}

/// Parent directory of a declaring file, falling back to `.` for a root-level
/// path. Module resolution places a non-`mod.rs` declaring file's pathless
/// children in its parent directory (R5 P1-4).
fn parent_dir_or_dot(path: &Path) -> PathBuf {
    path.parent()
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
}

/// Absolute-aware mirror of `spawn_check::module_directory` for the audit
/// walker: the directory in which pathless child modules of `declaring` live.
/// `root_abs` is the audited source root that contains `declaring`; the
/// standard target-root spelling is tested relative to it.
fn audit_module_directory(declaring: &Path, root_abs: &Path) -> PathBuf {
    let file_name = declaring
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    let parent = parent_dir_or_dot(declaring);
    if file_name == "mod.rs" {
        return parent;
    }
    if let Ok(rel) = declaring.strip_prefix(root_abs) {
        let rel_slash = rel.to_string_lossy().replace('\\', "/");
        if audit_is_src_target_root(&rel_slash) {
            return parent;
        }
    }
    let stem = file_name.strip_suffix(".rs").unwrap_or(file_name);
    parent.join(stem)
}

/// Resolve the absolute candidate file keys for one `mod <name>;` edge in the
/// audit walker, mirroring rustc layout rules and the R5 P1-4 explicit-loaded
/// parent rule. Explicit `#[path]` values reject absolute spellings (an
/// absolute edge could escape every audited root). Relative spellings —
/// including lexical `..` segments that reach a sibling directory of the
/// declaring file inside a workspace collection root, e.g.
/// `src/orphan_a.rs` -> `../custom/loader.rs` (Codex High R12 Finding 4) —
/// are joined and lexically normalized by [`audit_abs_key`]; every caller
/// filters resolved keys against the strictly collected file set / phase-2
/// key set, so an escaping `..` target simply matches no collected file.
/// Returns the two conventional candidates for pathless modules
/// (`<dir>/<name>.rs` and `<dir>/<name>/mod.rs`) or the single explicit
/// path candidate.
fn resolve_audit_mod_candidates(
    declaring: &Path,
    mod_name: &str,
    path_attr: Option<&str>,
    force_parent: bool,
    root_abs: &Path,
) -> Vec<String> {
    if mod_name.is_empty() || mod_name.contains('/') || mod_name.contains("..") {
        return Vec::new();
    }
    if let Some(attr_path) = path_attr {
        let attr_slash = attr_path.replace('\\', "/");
        let attr = Path::new(&attr_slash);
        if attr.is_absolute() {
            return Vec::new();
        }
        let parent = parent_dir_or_dot(declaring);
        return vec![audit_abs_key(&parent.join(attr))];
    }
    let module_dir = if force_parent {
        parent_dir_or_dot(declaring)
    } else {
        audit_module_directory(declaring, root_abs)
    };
    vec![
        audit_abs_key(&module_dir.join(format!("{mod_name}.rs"))),
        audit_abs_key(&module_dir.join(mod_name).join("mod.rs")),
    ]
}

/// Declaring context for one point in the recursive inline-module walk.
struct AuditDeclCtx {
    /// The file against which pathless child `mod` declarations resolve
    /// (the physical file for top-level items; a virtual `.../<name>/mod.rs`
    /// or explicit `#[path]` file for an inline block's body).
    declaring: PathBuf,
    /// R5 P1-4: `declaring` is itself a non-`mod.rs` file loaded through an
    /// explicit `#[path]`, so pathless children resolve against its parent.
    force_parent: bool,
    /// Cumulative `cfg(test)` requirement from enclosing inline blocks.
    test_stack: bool,
    /// Audited source root containing this context.
    root_abs: PathBuf,
}

/// One resolved module edge in the R6 P2-4 `(file_key, force_parent)` state
/// graph. Unlike the old `(target, gated)` pair, the edge carries the force
/// mode under which the TARGET file's own pathless children must resolve:
/// an out-of-line declaration with an explicit `#[path]` names a file loaded
/// via the parent-directory rule (`target_force = true`); a pathless
/// declaration uses the conventional stem/`mod.rs` layout (`false`). This
/// mirrors `move_check`'s route BFS and closes the P2-4 hole where
/// `custom/loader.rs` reached via `#[path = "custom/loader.rs"]` resolved
/// its `mod shared;` against the nonexistent `custom/loader/` directory.
#[derive(Debug, Clone)]
struct AuditEdge {
    /// Absolute slash key of the resolved target file.
    target: String,
    /// Cumulative `cfg(test)` gate along the edge (true => test-tree edge).
    gated: bool,
    /// Force-parent mode for expanding the target file's outgoing edges.
    target_force: bool,
}

/// Recursively enumerate module edges from one `syn::ItemMod`. Out-of-line
/// declarations emit resolved candidate keys with their cumulative test gate
/// and the target's force-parent mode; inline blocks recurse into their body
/// with a virtual declaring file and the accumulated predicate (R5 P2-3).
fn walk_audit_mod(module: &syn::ItemMod, ctx: &AuditDeclCtx, edges: &mut Vec<AuditEdge>) {
    let gate = ctx.test_stack || cfg_attrs_require_test(&module.attrs);
    let name = module.ident.to_string();
    let path_attr = path_attr_value(&module.attrs);
    match &module.content {
        None => {
            let target_force = path_attr.is_some();
            for candidate in resolve_audit_mod_candidates(
                &ctx.declaring,
                &name,
                path_attr.as_deref(),
                ctx.force_parent,
                &ctx.root_abs,
            ) {
                edges.push(AuditEdge {
                    target: candidate,
                    gated: gate,
                    target_force,
                });
            }
        }
        Some((_brace, items)) => {
            // Virtual declaring file for this inline block's children,
            // mirroring `move_check::inline_virtual_declaring`.
            let default_base = if ctx.force_parent {
                parent_dir_or_dot(&ctx.declaring).join(&name)
            } else {
                audit_module_directory(&ctx.declaring, &ctx.root_abs).join(&name)
            };
            let (child_declaring, child_force) = match path_attr {
                Some(attr_path) => {
                    let attr_slash = attr_path.replace('\\', "/");
                    let attr = Path::new(&attr_slash);
                    // Codex High R12 Finding 4: relative explicit paths may
                    // contain lexical `..` segments (e.g.
                    // `#[path = "../custom"] mod inner { ... }`); join them
                    // with the declaring file's parent and lexically normalize
                    // via `audit_abs_path`, exactly as
                    // `resolve_audit_mod_candidates` does for out-of-line
                    // edges. The old ParentDir rejection substituted the
                    // conventional `src/<mod>/mod.rs` directory, so the
                    // inline block's descendants were classified against the
                    // wrong directory (a `src/inner/helper.rs` decoy could be
                    // excluded while the real `custom/helper.rs` was missed).
                    // Only absolute spellings fall back to the conventional
                    // layout (the out-of-line resolver rejects them too).
                    let safe = !attr.is_absolute();
                    if safe {
                        let parent = parent_dir_or_dot(&ctx.declaring);
                        let joined = audit_abs_path(&parent.join(attr));
                        if joined.extension().is_some_and(|ext| ext == "rs") {
                            // Explicit non-`mod.rs` file: its pathless children
                            // use the P1-4 parent rule.
                            (joined, true)
                        } else {
                            (joined.join("mod.rs"), false)
                        }
                    } else {
                        (default_base.join("mod.rs"), false)
                    }
                }
                None => (default_base.join("mod.rs"), false),
            };
            let child_ctx = AuditDeclCtx {
                declaring: child_declaring,
                force_parent: child_force,
                test_stack: gate,
                root_abs: ctx.root_abs.clone(),
            };
            for item in items {
                if let syn::Item::Mod(child) = item {
                    walk_audit_mod(child, &child_ctx, edges);
                }
            }
        }
    }
}

/// Enumerate the outgoing module edges of one physical file under a specific
/// `force_parent` state (R6 P2-4). The state graph is keyed by
/// `(absolute file key, force_parent)` because the same file reached through an
/// explicit `#[path]` (parent-directory resolution) and through a pathless
/// declaration (stem/`mod.rs` resolution) must expand its pathless children
/// differently — e.g. `custom/loader.rs` via `#[path = "custom/loader.rs"]`
/// resolves `mod shared;` to `custom/shared.rs`, not `custom/loader/shared.rs`.
fn collect_audit_state_edges(
    key: &str,
    force_parent: bool,
    parsed: &BTreeMap<String, syn::File>,
    root_for: &BTreeMap<String, PathBuf>,
) -> Vec<AuditEdge> {
    let Some(file) = parsed.get(key) else {
        return Vec::new();
    };
    let declaring = PathBuf::from(key);
    let root_abs = root_for
        .get(key)
        .cloned()
        .unwrap_or_else(|| parent_dir_or_dot(&declaring));
    let ctx = AuditDeclCtx {
        declaring,
        force_parent,
        test_stack: false,
        root_abs,
    };
    let mut edges = Vec::new();
    for item in &file.items {
        if let syn::Item::Mod(module) = item {
            walk_audit_mod(module, &ctx, &mut edges);
        }
    }
    edges
}

/// Insert one test-tree seed state into the tree set and the BFS queue.
fn seed_audit_test_state(
    tree: &mut BTreeSet<String>,
    queued: &mut BTreeSet<(String, bool)>,
    queue: &mut VecDeque<(String, bool)>,
    key: String,
    force: bool,
) {
    tree.insert(key.clone());
    if queued.insert((key.clone(), force)) {
        queue.push_back((key, force));
    }
}

/// Compute the set of ABSOLUTE slash keys of collected file paths that belong
/// to the test tree and must be excluded from the production purity audit
/// (R4 P2-5; R5 P2-2/P2-3 rewrite).
///
/// The walk is AST-driven and absolute-keyed:
/// 1. phase 1a seeds every cumulative-gated out-of-line edge found by scanning
///    PRODUCTION-reached files under only the force mode(s) the production BFS
///    actually reached (including predicates accumulated through nested inline
///    blocks), then drains the test queue over ALL outgoing edges;
/// 2. phase 1b handles files carrying an inner `#![cfg(test)]` marker: a file
///    already in the test tree (e.g. an explicit-`#[path]` loader entered via
///    a gated edge under its correct `target_force`) is skipped so its wrong
///    alternate force state is never scanned; a production-reached marker
///    file is seeded only under its recorded force mode(s); an unreached
///    marker orphan is deferred to phase 2;
/// 3. phase 2 handles true orphans (parsed files absent from both the
///    production reachability set and the phase-1 closure): inner-test orphan
///    KEYS are seeded themselves under exactly one force mode (an incoming
///    explicit-`#[path]` force wins, otherwise the R5 default
///    `force=false` stem/`mod.rs` scan), and gated edges declared by orphan
///    files seed their targets with the edge's own force; the queue is then
///    drained again;
/// 4. production reachability is computed from the audited crate roots
///    (`<root>/lib.rs`/`main.rs` and `bin/...` targets) over non-test edges;
///    a file is excluded ONLY when it is in the test tree and NOT
///    production-reachable, so a file shared by a test edge and a production
///    edge stays audited.
///
/// `cfg_attr` is never treated as a test gate, and `cfg(not(...))` /
/// `any(test, ...)` are classified per the R5 `cfg_requires_test` contract.
/// Files without any test marker — including `tests.rs` and `tests/evil.rs`
/// at the crate root — remain audited.
#[allow(clippy::too_many_lines)]
fn cfg_test_excluded_paths(files: &[PathBuf], roots: &[PathBuf]) -> BTreeSet<String> {
    let root_abs: Vec<PathBuf> = roots.iter().map(|root| audit_abs_path(root)).collect();

    let mut keys: Vec<String> = Vec::with_capacity(files.len());
    let mut parsed: BTreeMap<String, syn::File> = BTreeMap::new();
    for path in files {
        let key = audit_abs_key(path);
        keys.push(key.clone());
        let Ok(src) = fs::read_to_string(path) else {
            continue;
        };
        let Ok(file) = syn::parse_file(&src) else {
            // Unparseable files are left to audit_core_purity's parse
            // diagnostic; never exclude them here.
            continue;
        };
        parsed.insert(key, file);
    }
    let collected: BTreeSet<String> = keys.iter().cloned().collect();

    // R6 P2-4: the module graph is a STATE graph keyed by
    // `(file_key, force_parent)`. A physical file can be reached both through a
    // pathless `mod` (stem/`mod.rs` child resolution, force=false) and through
    // an explicit `#[path = ".../foo.rs"]` edge (parent-directory resolution,
    // force=true); its outgoing pathless edges differ between the two states.
    // Edge emission is lazy via `collect_audit_state_edges`.
    let mut root_for: BTreeMap<String, PathBuf> = BTreeMap::new();
    for key in &keys {
        let declaring = PathBuf::from(key);
        let root = root_abs
            .iter()
            .filter(|root| declaring.starts_with(root))
            .max_by_key(|root| root.components().count())
            .cloned()
            .unwrap_or_else(|| parent_dir_or_dot(&declaring));
        root_for.insert(key.clone(), root);
    }

    // Production reachability from the audited crate roots over non-test edges.
    // Both `<root>/lib.rs` (root is the `src` dir) and
    // `<root>/src/lib.rs` (root is the crate dir) are seeded, plus the
    // `bin/...` target spellings under either base. Queue states carry the
    // target's force-parent mode so explicitly-`#[path]`-loaded files expand
    // their children with the correct resolution rule.
    let mut prod_reachable: BTreeSet<String> = BTreeSet::new();
    let mut prod_queued: BTreeSet<(String, bool)> = BTreeSet::new();
    let mut prod_queue: VecDeque<(String, bool)> = VecDeque::new();
    for root in &root_abs {
        for base in [root.clone(), root.join("src")] {
            for key in &collected {
                let path = Path::new(key);
                if let Ok(rel) = path.strip_prefix(&base) {
                    let rel_slash = rel.to_string_lossy().replace('\\', "/");
                    if audit_is_src_target_root(&rel_slash) {
                        prod_reachable.insert(key.clone());
                        if prod_queued.insert((key.clone(), false)) {
                            prod_queue.push_back((key.clone(), false));
                        }
                    }
                }
            }
        }
    }
    while let Some((from, force)) = prod_queue.pop_front() {
        let edges = collect_audit_state_edges(&from, force, &parsed, &root_for);
        for edge in edges {
            if edge.gated || !collected.contains(&edge.target) {
                continue;
            }
            prod_reachable.insert(edge.target.clone());
            let state = (edge.target.clone(), edge.target_force);
            if prod_queued.insert(state) {
                prod_queue.push_back((edge.target, edge.target_force));
            }
        }
    }

    // R7 P2-2: the force modes under which each parsed file is actually
    // reached by the PRODUCTION BFS. A file loaded only through an explicit
    // `#[path]` edge exists in `prod_queued` solely as `(key, true)`; its
    // pathless child edges must therefore be seeded only under the
    // force-parent state. Scanning the default `force=false` state for every
    // file used to resolve such a file's `#[cfg(test)] mod helper;` against
    // the stem directory (`custom/loader/helper.rs`) and falsely excluded an
    // unrelated production file at that stem path. Files absent from
    // `prod_queued` (orphans / test-only entries) keep the R5 default
    // `force=false` seed scan.
    let mut reached_forces_for_file: BTreeMap<String, BTreeSet<bool>> = BTreeMap::new();
    for (key, force) in &prod_queued {
        reached_forces_for_file
            .entry(key.clone())
            .or_default()
            .insert(*force);
    }

    // Test-tree seeding is split into phase 1a/1b and phase 2 (Codex High
    // R9 P2-2; Codex High R10 P2-1 restructure).
    //
    // Phase 1a seeds CUMULATIVE-GATED EDGE TARGETS only from the exact force
    // mode(s) the PRODUCTION BFS recorded in `reached_forces_for_file`, then
    // drains the queue to completion. A gated explicit-`#[path]` loader such
    // as `#[cfg(test)] #[path = "custom/loader.rs"] mod loader;` enters the
    // tree as `(loader, target_force=true)` and expands its own pathless
    // children under the parent-directory rule ONLY — never via the wrong
    // `force=false` stem scan that would resolve `mod helper;` to an
    // unrelated `custom/loader/helper.rs` decoy.
    let mut test_tree: BTreeSet<String> = BTreeSet::new();
    let mut test_queued: BTreeSet<(String, bool)> = BTreeSet::new();
    let mut test_queue: VecDeque<(String, bool)> = VecDeque::new();
    for (key, modes) in &reached_forces_for_file {
        for force in modes.iter().copied() {
            for edge in collect_audit_state_edges(key, force, &parsed, &root_for) {
                if edge.gated && collected.contains(&edge.target) {
                    seed_audit_test_state(
                        &mut test_tree,
                        &mut test_queued,
                        &mut test_queue,
                        edge.target.clone(),
                        edge.target_force,
                    );
                }
            }
        }
    }
    drain_audit_test_queue(
        &mut test_tree,
        &mut test_queued,
        &mut test_queue,
        &parsed,
        &root_for,
        &collected,
    );

    // Phase 1b handles files that themselves carry a file-level inner
    // `#![cfg(test)]` marker. The R9 code seeded EVERY such file under BOTH
    // force modes before edge expansion; that double seed is the R10 P2-1
    // hole: an inner-test explicit loader already entered the tree through
    // phase 1a as `(loader, true)`, and the extra `(loader, false)` state
    // ran the stem resolution and falsely excluded the
    // `custom/loader/helper.rs` decoy. The corrected rules:
    //   * already in the test tree (e.g. reached via a gated edge under the
    //     correct force) -> skip entirely, never add the alternate mode;
    //   * production-reached under recorded mode(s) -> seed the KEY only
    //     under those exact modes;
    //   * unreached inner-test orphan -> defer to phase 2, which honors an
    //     incoming explicit `#[path]` force before the default `force=false`.
    for (key, file) in &parsed {
        if !file_has_inner_cfg_test(file) {
            continue;
        }
        if test_tree.contains(key) {
            continue;
        }
        if let Some(modes) = reached_forces_for_file.get(key) {
            for force in modes.iter().copied() {
                seed_audit_test_state(
                    &mut test_tree,
                    &mut test_queued,
                    &mut test_queue,
                    key.clone(),
                    force,
                );
            }
        }
    }
    drain_audit_test_queue(
        &mut test_tree,
        &mut test_queued,
        &mut test_queue,
        &parsed,
        &root_for,
        &collected,
    );

    // Phase 2 covers TRUE orphans: parsed files that neither the production
    // BFS nor the phase-1 test closure reached. Two seed kinds are handled:
    //   (a) orphan KEYS carrying a file-level inner `#![cfg(test)]` marker
    //       (deferred from phase 1b) are seeded themselves under EXACTLY ONE
    //       force mode -- an incoming explicit `#[path]` edge forces
    //       parent-directory expansion (`true`); otherwise the R5 default
    //       `force=false` stem/`mod.rs` scan applies. They must never be
    //       seeded under both modes (the R10 P2-1 decoy hole);
    //   (b) gated edges declared by orphan files (e.g. an outer
    //       `#[cfg(test)] mod helper;` on an otherwise unmarked orphan root)
    //       seed their targets under the edge's own `target_force`, preserving
    //       the R9 phase-2 incoming-force behavior.
    let phase2: BTreeSet<String> = parsed
        .keys()
        .filter(|key| !prod_reachable.contains(*key) && !test_tree.contains(*key))
        .cloned()
        .collect();
    // Codex High R11 (Finding 4) / Codex High R12 (Finding 5): discover the
    // incoming force-parent modes of phase-2 orphans with a STATE WORKLIST
    // that propagates upgraded `target_force=true` states across MULTI-HOP
    // explicit-`#[path]` chains. The R10 single-pass scan only evaluated
    // every orphan under `force=false` and recorded direct explicit-true
    // edges; a chain `orphan.rs --#[path=custom/loader.rs]--> loader.rs
    // --inline mod inner { #[path="leaf.rs"] }--> custom/inner/leaf.rs`
    // never re-scanned the loader under `force=true`, so the nested explicit
    // leaf resolved against the wrong stem directory
    // (`custom/loader/inner/leaf.rs`, absent) and the inner-`#![cfg(test)]`
    // leaf was seeded under `force=false`, which expanded its pathless
    // `mod helper;` to the stem decoy `custom/inner/leaf/helper.rs` while
    // missing the real `custom/inner/helper.rs`.
    //
    // Codex High R12 Finding 5: the resolver returns ONE unified map used by
    // BOTH Phase-2 seeding passes below. The old split `incoming` (used for
    // inner-`#![cfg(test)]` key seeding) vs `active_modes` (used for gated
    // edge scans) maps could diverge on an oscillating cyclic graph, so the
    // two passes resolved the same orphan's children against different
    // directories.
    let active_modes = discover_phase2_incoming_forces(&phase2, &parsed, &root_for);
    // (a) Inner-`#![cfg(test)]` orphan keys enter the test tree as their own
    // seed state under the resolved force mode(s) from the SAME unified map
    // that pass (b) scans.
    for key in &phase2 {
        let Some(file) = parsed.get(key) else {
            continue;
        };
        if !file_has_inner_cfg_test(file) {
            continue;
        }
        let seed_modes = active_modes
            .get(key)
            .cloned()
            .unwrap_or_else(|| BTreeSet::from([false]));
        for force in seed_modes {
            seed_audit_test_state(
                &mut test_tree,
                &mut test_queued,
                &mut test_queue,
                key.clone(),
                force,
            );
        }
    }
    // (b) Gated edges from orphan files seed their edge targets. Evaluated
    // over the EXACT SAME converged/resolved `active_modes` map as (a)
    // (Codex High R12 Finding 5); phantom states discarded by the fixed
    // point never scan edges and never seed a stem-relative decoy helper.
    for (key, seed_modes) in &active_modes {
        for force in seed_modes.iter().copied() {
            for edge in collect_audit_state_edges(key, force, &parsed, &root_for) {
                if edge.gated && collected.contains(&edge.target) {
                    seed_audit_test_state(
                        &mut test_tree,
                        &mut test_queued,
                        &mut test_queue,
                        edge.target.clone(),
                        edge.target_force,
                    );
                }
            }
        }
    }
    drain_audit_test_queue(
        &mut test_tree,
        &mut test_queued,
        &mut test_queue,
        &parsed,
        &root_for,
        &collected,
    );

    // Exclude only test-tree files that no production route reaches.
    test_tree
        .into_iter()
        .filter(|key| !prod_reachable.contains(key))
        .collect()
}

/// Resolve the unified force-parent mode map for phase-2 orphan files via a
/// CONVERGENT FIXED-POINT over `(file -> active force modes)` (Codex High R11
/// Finding 4; Codex High R12 Finding 5 unifies the two previously split
/// maps).
///
/// Returns ONE `BTreeMap<String, BTreeSet<bool>>` (`active_modes`) containing
/// EVERY key in `phase2`: each key maps to the force modes under which it is
/// scanned for BOTH Phase-2 seeding passes (inner-`#![cfg(test)]` key
/// seeding and gated-edge emission). A key with no incoming Phase-2 edge
/// keeps the R5 default `{false}` stem/`mod.rs` scan.
///
/// The previous accumulating worklist seeded `(key, false)` for every orphan
/// and recorded incoming modes from EVERY processed state forever. For an
/// explicitly loaded orphan chain this kept a phantom `(loader, false)` edge
/// alive even after the real explicit `(loader, true)` state was discovered:
/// the phantom false edge resolved a pathless child against the stem directory
/// and could pull a stem-relative decoy helper into the test tree. The R11
/// rewrite recomputed `incoming` from scratch over the current active pairs,
/// but returned BOTH the converged `active_modes` and the last `incoming` map;
/// on an oscillating cyclic graph those two maps described different states,
/// and the two Phase-2 passes consumed different maps (R12 Finding 5). This
/// version returns the single complete map that both passes read.
///
/// The solver starts every phase-2 key at `{false}`, then each iteration
/// recomputes incoming edges from scratch over ONLY the current active pairs
/// and derives the next mode map (non-empty incoming target forces, else the
/// default `{false}` root). Iteration stops at the fixed point; a visited-state
/// set gives a clean deterministic termination for contrived cyclic graphs
/// that oscillate: the freshly derived complete `next_modes` (the map
/// justified by the last fully evaluated incoming edges) is returned, and
/// both seeding passes use that exact map.
fn discover_phase2_incoming_forces(
    phase2: &BTreeSet<String>,
    parsed: &BTreeMap<String, syn::File>,
    root_for: &BTreeMap<String, PathBuf>,
) -> BTreeMap<String, BTreeSet<bool>> {
    let mut active_modes: BTreeMap<String, BTreeSet<bool>> = phase2
        .iter()
        .map(|key| (key.clone(), BTreeSet::from([false])))
        .collect();
    let mut visited_states: BTreeSet<BTreeMap<String, BTreeSet<bool>>> = BTreeSet::new();
    visited_states.insert(active_modes.clone());

    loop {
        // Recompute incoming edges from scratch over the current active
        // `(from, force)` pairs. Modes absent from `active_modes` emit no
        // edges here, so stale phantom states cannot survive.
        let mut incoming: BTreeMap<String, BTreeSet<bool>> = BTreeMap::new();
        for (from, modes) in &active_modes {
            for force in modes.iter().copied() {
                for edge in collect_audit_state_edges(from, force, parsed, root_for) {
                    if !phase2.contains(&edge.target) {
                        continue;
                    }
                    incoming
                        .entry(edge.target.clone())
                        .or_default()
                        .insert(edge.target_force);
                }
            }
        }

        // Derive the next COMPLETE map: every phase-2 key gets its incoming
        // target-force set, or the R5 default `{false}` root scan.
        let next_modes: BTreeMap<String, BTreeSet<bool>> = phase2
            .iter()
            .map(|key| {
                let modes = incoming
                    .get(key)
                    .filter(|modes| !modes.is_empty())
                    .cloned()
                    .unwrap_or_else(|| BTreeSet::from([false]));
                (key.clone(), modes)
            })
            .collect();

        if next_modes == active_modes {
            return active_modes; // fixed point
        }
        if !visited_states.insert(next_modes.clone()) {
            // Contrived cyclic graph oscillates between mode maps; terminate
            // with the freshly derived complete map so the caller's two
            // seeding passes share ONE consistent mode map.
            return next_modes;
        }
        active_modes = next_modes;
    }
}

/// Drain a test-tree seed queue to completion over ALL module edges. A
/// test-gated module's entire subtree is test-only, and each edge propagates
/// its target force mode so explicit-`#[path]` loaders expand their pathless
/// children with the parent-directory resolution rule.
fn drain_audit_test_queue(
    test_tree: &mut BTreeSet<String>,
    test_queued: &mut BTreeSet<(String, bool)>,
    test_queue: &mut VecDeque<(String, bool)>,
    parsed: &BTreeMap<String, syn::File>,
    root_for: &BTreeMap<String, PathBuf>,
    collected: &BTreeSet<String>,
) {
    while let Some((from, force)) = test_queue.pop_front() {
        let edges = collect_audit_state_edges(&from, force, parsed, root_for);
        for edge in edges {
            if !collected.contains(&edge.target) {
                continue;
            }
            test_tree.insert(edge.target.clone());
            let state = (edge.target.clone(), edge.target_force);
            if test_queued.insert(state) {
                test_queue.push_back((edge.target, edge.target_force));
            }
        }
    }
}

fn cmd_audit_core(args: &[String]) -> ExitCode {
    if args.is_empty() {
        eprintln!("missing <spawn-core-src-dir>...");
        return ExitCode::from(2);
    }
    let mut files = Vec::new();
    let roots: Vec<PathBuf> = args.iter().map(PathBuf::from).collect();
    for raw in &roots {
        if let Err(err) = collect_rust_files_strict(raw, &mut files) {
            eprintln!("spawn-check audit-core: {err}");
            return ExitCode::from(2);
        }
    }
    files.sort();
    let excluded = cfg_test_excluded_paths(&files, &roots);
    let mut failed = false;
    let mut baselined_total = 0usize;
    for path in &files {
        let path_str = path.to_string_lossy().replace('\\', "/");
        // R5 P2-3: exclusion keys are absolute-normalized; compare against the
        // same key so relative and absolute audit invocations agree.
        if excluded.contains(&audit_abs_key(path)) {
            continue;
        }
        let Ok(src) = fs::read_to_string(path) else {
            eprintln!("cannot read {}", path.display());
            return ExitCode::from(2);
        };
        // R4 P2-5 reconciliation: the strict walker/cfg exclusion is the fix;
        // the eight pre-existing sanctioned host-boundary sites in spawn-core
        // are pinned by the exact CORE_PURITY_BASELINE ratchet (same philosophy
        // as dependency_guard's Phase-2d allowlist). Every other impurity —
        // including any new kind in a baselined file — still fails.
        let (diags, suppressed) = audit_core_purity_ratcheted(&path_str, &src);
        baselined_total += suppressed;
        if print_diagnostics(&diags) {
            failed = true;
        }
    }
    if baselined_total > 0 {
        eprintln!(
            "spawn-check audit-core: {baselined_total} pre-existing accepted core-boundary \
             finding(s) pinned by CORE_PURITY_BASELINE"
        );
    }
    if failed {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

fn cmd_audit_manifests(args: &[String]) -> ExitCode {
    if args.is_empty() {
        eprintln!("missing <Cargo.toml>...");
        return ExitCode::from(2);
    }
    let mut failed = false;
    for path in args {
        let Ok(src) = fs::read_to_string(path) else {
            eprintln!("cannot read {path}");
            return ExitCode::from(2);
        };
        let mut diags = audit_cargo_manifest(path, &src, true);

        // R4 P2-3: a `build.rs` sitting next to the manifest is an implicit
        // custom-build target. Cargo only suppresses it when `package.build`
        // is explicitly `false`; `package.build = true` or a script path is
        // already flagged by `audit_cargo_manifest`/`check_package_build`.
        let manifest_parent = Path::new(path).parent().unwrap_or_else(|| Path::new("."));
        let build_rs = manifest_parent.join("build.rs");
        if fs::symlink_metadata(&build_rs).is_ok() {
            let build_disabled = match toml::from_str::<toml::Value>(&src) {
                Ok(value) => value
                    .get("package")
                    .and_then(|package| package.get("build"))
                    .is_some_and(|build| matches!(build, toml::Value::Boolean(false))),
                // A malformed manifest already produces a parse diagnostic;
                // fail closed on the build-script question too.
                Err(_) => false,
            };
            if !build_disabled {
                diags.push(Diagnostic::new(
                    path,
                    0,
                    0,
                    Severity::Error,
                    CheckKind::BuildTimeConfig,
                    "crate contains implicit `build.rs` without `package.build = false`",
                ));
            }
        }

        if print_diagnostics(&diags) {
            failed = true;
        }
    }
    if failed {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

fn run_git(git_bin: &Path, repo: &str, git_args: &[&str]) -> Result<String, String> {
    let out = Command::new(git_bin)
        .arg("-C")
        .arg(repo)
        .args(git_args)
        .output()
        .map_err(|err| format!("git {}: {err}", git_args.join(" ")))?;
    if !out.status.success() {
        let err_msg = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "git {} exited {}: {}",
            git_args.join(" "),
            out.status,
            err_msg.trim()
        ));
    }
    // Paths and blob contents are Rust source or revision text and must be
    // valid UTF-8. A non-UTF-8 path in a git listing is a fail-closed input
    // error rather than a lossy replacement that could alias another path
    // (Codex High R2 P1-3).
    String::from_utf8(out.stdout).map_err(|err| {
        format!(
            "git {} stdout is not valid UTF-8: {err}",
            git_args.join(" ")
        )
    })
}

/// Run git and return raw stdout bytes (used for NUL-delimited `--raw -z`
/// records whose paths must not be lossily re-encoded).
fn run_git_bytes(git_bin: &Path, repo: &str, git_args: &[&str]) -> Result<Vec<u8>, String> {
    let out = Command::new(git_bin)
        .arg("-C")
        .arg(repo)
        .args(git_args)
        .output()
        .map_err(|err| format!("git {}: {err}", git_args.join(" ")))?;
    if !out.status.success() {
        let err_msg = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "git {} exited {}: {}",
            git_args.join(" "),
            out.status,
            err_msg.trim()
        ));
    }
    Ok(out.stdout)
}

/// Resolve a revision to a full commit OID via `git rev-parse --verify
/// <rev>^{commit}`. Ambiguous or non-commit refs are a startup fault (exit 2).
fn resolve_commit(git_bin: &Path, repo: &str, rev: &str) -> Result<String, String> {
    let spec = format!("{rev}^{{commit}}");
    let resolved = run_git(git_bin, repo, &["rev-parse", "--verify", &spec])?;
    Ok(resolved.trim().to_string())
}

struct MoveCheckArgs {
    repo: String,
    allowed: Vec<String>,
    base: String,
    head: String,
    source: String,
}

fn parse_move_check_args(args: &[String]) -> Result<MoveCheckArgs, String> {
    let mut repo = ".".to_string();
    let mut allowed = Vec::new();
    let mut positional = Vec::new();
    let mut idx = 0usize;
    while idx < args.len() {
        match args[idx].as_str() {
            "-C" => {
                let Some(dir) = args.get(idx + 1) else {
                    return Err("move-check: -C requires <repo>".to_string());
                };
                repo.clone_from(dir);
                idx += 2;
            }
            "--allow" => {
                let Some(path) = args.get(idx + 1) else {
                    return Err("move-check: --allow requires <path>".to_string());
                };
                allowed.push(path.clone());
                idx += 2;
            }
            other => {
                positional.push(other.to_string());
                idx += 1;
            }
        }
    }
    if positional.len() != 3 {
        return Err(
            "usage: spawn-check move-check [-C <repo>] [--allow <path>]... <base> <head> <source>"
                .to_string(),
        );
    }
    let mut pos = positional.into_iter();
    Ok(MoveCheckArgs {
        repo,
        allowed,
        base: pos.next().unwrap_or_default(),
        head: pos.next().unwrap_or_default(),
        source: pos.next().unwrap_or_default(),
    })
}

/// Reject records whose base or head mode is not regular (symlink `120000`,
/// gitlink `160000`, ...). Prints the failure and returns `true` when the
/// command must abort with exit 1.
fn reject_non_regular_modes(records: &[RawDiffRecord]) -> bool {
    for record in records {
        if !is_regular_diff_mode(&record.src_mode) || !is_regular_diff_mode(&record.dst_mode) {
            println!(
                "move-check: FAIL {}: non-regular git mode {} -> {} (status {}); \
                 symlinks and submodules are never read as Rust source",
                record.path, record.src_mode, record.dst_mode, record.status
            );
            return true;
        }
    }
    false
}

/// Repository-relative paths of added (status `A`) `.rs` records.
fn added_rust_paths(records: &[RawDiffRecord]) -> Vec<&str> {
    records
        .iter()
        .filter(|record| {
            record.status == "A"
                && Path::new(&record.path)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("rs"))
        })
        .map(|record| record.path.as_str())
        .collect()
}

/// Change gate: only the declared source, newly added `.rs` files, and
/// explicit `--allow` paths may differ between the endpoints. Returns `true`
/// after printing the first gate violation.
fn change_gate_violation(
    records: &[RawDiffRecord],
    source: &str,
    added_rs: &[&str],
    allowed: &[String],
) -> bool {
    for record in records {
        let changed = record.path.as_str();
        if changed != source
            && !added_rs.contains(&changed)
            && !allowed.iter().any(|path| path == changed)
        {
            println!(
                "move-check: FAIL {changed}: only {source}, new .rs files, and --allow paths may change"
            );
            return true;
        }
    }
    false
}

/// Build a `path -> git mode` map from `git ls-tree -z <commit> -- <paths>`
/// for one endpoint. Paths absent at the endpoint are simply absent from the
/// map; the role gate turns that into the appropriate violation.
fn endpoint_mode_map(
    git_bin: &Path,
    repo: &str,
    commit: &str,
    paths: &[String],
    endpoint: &str,
) -> Result<BTreeMap<String, String>, String> {
    let mut args: Vec<&str> = vec!["ls-tree", "-z", commit, "--"];
    let path_refs: Vec<&str> = paths.iter().map(String::as_str).collect();
    args.extend(path_refs.iter().copied());
    let out = run_git_bytes(git_bin, repo, &args)?;
    let entries: Vec<TreeModeEntry> = parse_ls_tree_modes(&out)
        .map_err(|err| format!("{endpoint} ls-tree output malformed: {err}"))?;
    Ok(tree_mode_map(&entries))
}

/// Assign each explicitly inspected path its endpoint-presence role (Codex
/// High R3 P2-3): the declared source is `Source`; a `--allow` path introduced
/// by this diff (raw status `A`) is `AddedAllow`; every other `--allow`
/// path is `ExistingAllow`; diff-added `.rs` files are `AddedAllow`.
fn explicit_path_roles(
    records: &[RawDiffRecord],
    source: &str,
    added_rs: &[&str],
    allowed: &[String],
) -> BTreeMap<String, ExplicitPathRole> {
    let mut roles: BTreeMap<String, ExplicitPathRole> = BTreeMap::new();
    roles.insert(source.to_string(), ExplicitPathRole::Source);
    for path in allowed {
        let role = if records
            .iter()
            .any(|record| record.path == *path && record.status == "A")
        {
            ExplicitPathRole::AddedAllow
        } else {
            ExplicitPathRole::ExistingAllow
        };
        // A path already registered as the declared source keeps `Source`.
        roles.entry(path.clone()).or_insert(role);
    }
    for path in added_rs {
        roles
            .entry((*path).to_string())
            .or_insert(ExplicitPathRole::AddedAllow);
    }
    roles
}

/// Role-aware endpoint presence/mode gate for every explicitly inspected path
/// (declared source, `--allow` paths, diff-added `.rs` files). Returns
/// human-readable violation messages; an ls-tree/parse failure is returned as
/// `Err` so the caller exits 2 (startup/input fault) rather than verdict 1.
fn explicit_endpoint_violations(
    git_bin: &Path,
    repo: &str,
    base_commit: &str,
    head_commit: &str,
    roles: &BTreeMap<String, ExplicitPathRole>,
) -> Result<Vec<String>, String> {
    let paths: Vec<String> = roles.keys().cloned().collect();
    let base_modes = endpoint_mode_map(git_bin, repo, base_commit, &paths, "base")?;
    let head_modes = endpoint_mode_map(git_bin, repo, head_commit, &paths, "head")?;
    Ok(roles
        .iter()
        .filter_map(|(path, role)| {
            check_explicit_path_endpoint(path, *role, &base_modes, &head_modes)
        })
        .collect())
}

/// Run `git ls-tree -r -z <head>` and keep only regular-file entries
/// (git modes `100644` and `100755`).
///
/// Codex High R6 P2-2: the tree listing must carry modes instead of using
/// `--name-only`, so symlinks (`120000`) and gitlinks (`160000`) are never
/// handed to the path gates or `git show` as if they were regular source or
/// manifest blobs.
fn head_regular_tree_entries(
    git_bin: &Path,
    repo: &str,
    head_commit: &str,
) -> Result<Vec<TreeModeEntry>, String> {
    let bytes = run_git_bytes(git_bin, repo, &["ls-tree", "-r", "-z", head_commit])?;
    let entries = parse_ls_tree_modes(&bytes)?;
    Ok(entries
        .into_iter()
        .filter(|entry| matches!(entry.mode.as_str(), "100644" | "100755"))
        .collect())
}

/// List EVERY regular path in the head commit's recursive tree via
/// `git ls-tree -r -z` with mode filtering (Codex High R5 P1-6 removed the
/// `.rs` extension filter; R6 P2-2 adds the regular-mode filter). The full
/// path set feeds the P1-6/P1-7 tree gate and the reachability BFS inside the
/// verifier, so a new `#[path = "preexisting.inc"] mod x;` activating an
/// unchanged non-`.rs` file is visible. Rust AST parsing remains `.rs`-only
/// inside the verifier.
fn head_tree_all_paths(
    git_bin: &Path,
    repo: &str,
    head_commit: &str,
) -> Result<Vec<String>, String> {
    Ok(head_regular_tree_entries(git_bin, repo, head_commit)?
        .into_iter()
        .map(|entry| entry.path)
        .collect())
}

/// Load every `Cargo.toml` blob in the head commit's recursive tree
/// (repository root manifest plus every workspace member manifest). The blobs
/// feed [`extract_cargo_target_roots`] so explicit `[lib].path` and
/// `[[bin]]`/`[[test]]`/`[[example]]`/`[[bench]]` targets participate in
/// module resolution (R4 P1-3).
///
/// Codex High R6 P2-2: the manifest path test is exact
/// (`Cargo.toml` at the root or a path component suffix `/Cargo.toml`) so a
/// look-alike such as `NotCargo.toml` is not loaded as a manifest, and only
/// regular-mode blobs are read.
fn head_manifest_blobs(
    git_bin: &Path,
    repo: &str,
    head_commit: &str,
) -> Result<Vec<(String, String)>, String> {
    let entries = head_regular_tree_entries(git_bin, repo, head_commit)?;
    let mut blobs = Vec::new();
    for entry in entries {
        let path = entry.path;
        if path != "Cargo.toml" && !path.ends_with("/Cargo.toml") {
            continue;
        }
        let text = run_git(git_bin, repo, &["show", &format!("{head_commit}:{path}")])?;
        blobs.push((path, text));
    }
    Ok(blobs)
}

/// Blob contents loaded for the declared source on both endpoints and for
/// every added Rust file at the head endpoint.
struct MoveSources {
    base_src: String,
    head_src: String,
    added_contents: Vec<(String, String)>,
}

/// Load all source texts the verifier needs via `git show <oid>:<path>`.
fn load_move_sources(
    git_bin: &Path,
    repo: &str,
    base_commit: &str,
    head_commit: &str,
    source: &str,
    added_rs: &[&str],
) -> Result<MoveSources, String> {
    let base_src = run_git(git_bin, repo, &["show", &format!("{base_commit}:{source}")])?;
    let head_src = run_git(git_bin, repo, &["show", &format!("{head_commit}:{source}")])?;
    let mut added_contents = Vec::with_capacity(added_rs.len());
    for path in added_rs {
        let body = run_git(git_bin, repo, &["show", &format!("{head_commit}:{path}")])?;
        added_contents.push(((*path).to_string(), body));
    }
    Ok(MoveSources {
        base_src,
        head_src,
        added_contents,
    })
}

fn cmd_move_check(args: &[String]) -> ExitCode {
    let opts = match parse_move_check_args(args) {
        Ok(opts) => opts,
        Err(msg) => {
            eprintln!("{msg}");
            return ExitCode::from(2);
        }
    };
    let (repo, allowed) = (opts.repo.as_str(), &opts.allowed);
    let (base, head, source) = (opts.base.as_str(), opts.head.as_str(), opts.source.as_str());

    // Codex High R5 P1-1 / R6 P1-1: resolve the git executable through the
    // trust-boundary rules BEFORE any git invocation; a missing/decoy git is
    // exit 2. The resolver returns the canonical trusted binary path.
    let git_bin = match trusted_git::resolve_trusted_git(Path::new(repo)) {
        Ok(bin) => bin,
        Err(err) => {
            eprintln!("move-check: {err}");
            return ExitCode::from(2);
        }
    };

    // P1-2: pin both endpoints to commit OIDs before any diff or blob access.
    let (base_commit, head_commit) = match resolve_pinned_commits(&git_bin, repo, base, head) {
        Ok(commits) => commits,
        Err(err) => {
            eprintln!("move-check: {err}");
            return ExitCode::from(2);
        }
    };

    let records = match fetch_raw_diff_records(&git_bin, repo, &base_commit, &head_commit) {
        Ok(records) => records,
        Err(err) => {
            eprintln!("move-check: {err}");
            return ExitCode::from(2);
        }
    };

    // Reject symlinks/gitlinks before any blob is read as Rust source.
    if reject_non_regular_modes(&records) {
        return ExitCode::from(1);
    }
    let added_rs = added_rust_paths(&records);

    if change_gate_violation(&records, source, &added_rs, allowed) {
        return ExitCode::from(1);
    }

    // P1-3/P2-3: role-aware endpoint presence and mode gate for every
    // explicitly inspected path (declared source, --allow paths, added .rs),
    // including unchanged paths so a missing allow path or an unchanged
    // `120000` symlink / `160000` gitlink is rejected before blob reads.
    let roles = explicit_path_roles(&records, source, &added_rs, allowed);
    match explicit_endpoint_violations(&git_bin, repo, &base_commit, &head_commit, &roles) {
        Ok(messages) => {
            if !messages.is_empty() {
                for message in messages {
                    println!("move-check: FAIL {message}");
                }
                return ExitCode::from(1);
            }
        }
        Err(err) => {
            eprintln!("move-check: {err}");
            return ExitCode::from(2);
        }
    }

    let sources = match load_move_sources(
        &git_bin,
        repo,
        &base_commit,
        &head_commit,
        source,
        &added_rs,
    ) {
        Ok(sources) => sources,
        Err(err) => {
            eprintln!("move-check: {err}");
            return ExitCode::from(2);
        }
    };
    let added_refs: Vec<(&str, &str)> = sources
        .added_contents
        .iter()
        .map(|(path, body)| (path.as_str(), body.as_str()))
        .collect();

    // P1-5/P1-6/P1-7/P1-8: the complete head tree (ALL paths, not only `.rs`)
    // drives ambiguity detection, the tree gate, and the transitive
    // reachability gate for added files.
    let head_tree_paths = match head_tree_all_paths(&git_bin, repo, &head_commit) {
        Ok(paths) => paths,
        Err(err) => {
            eprintln!("move-check: {err}");
            return ExitCode::from(2);
        }
    };

    // P1-3: parse every head manifest to collect explicit/custom Cargo
    // target roots (`[lib].path`, `[[bin]].path`, ...) alongside the standard
    // autodiscovered roots already present in the tree.
    let manifest_blobs = match head_manifest_blobs(&git_bin, repo, &head_commit) {
        Ok(blobs) => blobs,
        Err(err) => {
            eprintln!("move-check: {err}");
            return ExitCode::from(2);
        }
    };
    let manifest_refs: Vec<(&str, &str)> = manifest_blobs
        .iter()
        .map(|(path, text)| (path.as_str(), text.as_str()))
        .collect();
    let target_roots = extract_cargo_target_roots(&manifest_refs, &head_tree_paths);

    let report = verify_pure_move_with_context(
        source,
        &sources.base_src,
        &sources.head_src,
        &added_refs,
        Some(&head_tree_paths),
        Some(&target_roots),
    );
    emit_move_report(&report, source, added_refs.len())
}

/// P1-2: resolve both revision endpoints to pinned commit OIDs.
fn resolve_pinned_commits(
    git_bin: &Path,
    repo: &str,
    base: &str,
    head: &str,
) -> Result<(String, String), String> {
    let base_commit = resolve_commit(git_bin, repo, base)
        .map_err(|err| format!("cannot resolve base revision `{base}`: {err}"))?;
    let head_commit = resolve_commit(git_bin, repo, head)
        .map_err(|err| format!("cannot resolve head revision `{head}`: {err}"))?;
    Ok((base_commit, head_commit))
}

/// Fetch `git diff --raw -z --no-renames` between pinned OIDs and parse the
/// NUL-separated raw records.
fn fetch_raw_diff_records(
    git_bin: &Path,
    repo: &str,
    base_commit: &str,
    head_commit: &str,
) -> Result<Vec<RawDiffRecord>, String> {
    let raw_out = run_git_bytes(
        git_bin,
        repo,
        &[
            "diff",
            "--raw",
            "-z",
            "--no-renames",
            "--ignore-submodules=none",
            base_commit,
            head_commit,
        ],
    )?;
    parse_raw_diff_z(&raw_out).map_err(|err| format!("malformed `git diff --raw -z` output: {err}"))
}

/// Print advisory flags and the pass/fail summary of a move verification
/// report, returning the process exit code (`0` pass, `1` policy violation).
fn emit_move_report(report: &MoveCheckReport, source: &str, added_count: usize) -> ExitCode {
    for flag in &report.flags {
        println!("move-check: look: {}: {}", flag.location, flag.message);
    }
    if report.ok {
        println!(
            "move-check: pass: {} tokens moved from {} into {} new file(s)",
            report.moved_items, source, added_count
        );
        ExitCode::SUCCESS
    } else {
        for violation in &report.violations {
            println!(
                "move-check: FAIL {}: {}",
                violation.location, violation.message
            );
        }
        ExitCode::from(1)
    }
}

#[cfg(test)]
mod r5_main_tests {
    //! Codex High R5 regression tests for the bin-local trust resolver and the
    //! absolute-key cfg-test exclusion walker (P1-1, P1-6, P2-2, P2-3, P2-4).
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static R5_TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    /// Unique scratch directory under the system temp root, removed on drop.
    struct R5TempDir {
        path: PathBuf,
    }

    impl R5TempDir {
        fn new(label: &str) -> Self {
            let seq = R5_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "pr409-r6-main-{label}-{}-{seq}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create r5 scratch dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for R5TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    /// Write a shell-script executable at `path` (parent dirs created).
    fn make_executable(path: &Path) -> PathBuf {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent dirs");
        }
        fs::write(path, "#!/bin/sh\nexit 0\n").expect("write executable");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(path).expect("stat executable").permissions();
            perms.set_mode(0o755);
            fs::set_permissions(path, perms).expect("chmod executable");
        }
        path.to_path_buf()
    }

    #[test]
    fn r5_p1_1_trusted_git_from_skips_decoys_and_contained_bins() {
        let tmp = R5TempDir::new("git-resolve");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).expect("create repo root");

        // Candidate 1: existing but non-executable -> skipped.
        let non_exec = tmp.path().join("decoy-nonexec/git");
        fs::create_dir_all(non_exec.parent().unwrap()).expect("decoy dir");
        fs::write(&non_exec, "not an executable").expect("write decoy");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&non_exec, fs::Permissions::from_mode(0o644)).unwrap();
        }

        // Candidate 2: executable decoy INSIDE the canonical repository ->
        // candidate-controlled content must never be executed.
        let inside_repo = make_executable(&repo.join("planted-git"));

        // Candidate 3: executable outside the repo -> accepted and returned
        // as its canonical path (R6 P1-1: the resolver canonicalizes).
        let outside = make_executable(&tmp.path().join("trusted-bin/git"));

        let resolved = crate::trusted_git::resolve_trusted_git_from(
            &repo,
            vec![non_exec.clone(), inside_repo, outside.clone()].into_iter(),
        )
        .expect("an outside executable git candidate must win");
        assert_eq!(
            resolved,
            fs::canonicalize(&outside).unwrap_or(outside.clone())
        );

        // A symlink candidate pointing at an executable outside the repo is
        // accepted (target exec bit + containment validated via canonicalize)
        // but R6 P1-1 requires the CANONICAL TARGET path to be returned, never
        // the lexical symlink path.
        let real_target = make_executable(&tmp.path().join("real-git"));
        let link = tmp.path().join("link-git");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real_target, &link).expect("symlink git candidate");
        let resolved_link =
            crate::trusted_git::resolve_trusted_git_from(&repo, vec![link.clone()].into_iter())
                .expect("symlink to a trusted executable must be accepted");
        assert_eq!(
            resolved_link,
            fs::canonicalize(&real_target).expect("canonical symlink target"),
            "R6 P1-1: resolver must return the canonical target, not the lexical symlink {link:?}"
        );
        assert_ne!(resolved_link, link);

        // Every candidate invalid (missing, non-exec, directory) -> the fixed
        // startup error that the CLI maps to exit 2.
        let missing = tmp.path().join("nope/git");
        let dir_candidate = tmp.path().join("a-directory");
        fs::create_dir_all(&dir_candidate).expect("dir candidate");
        let err = crate::trusted_git::resolve_trusted_git_from(
            &repo,
            vec![missing, non_exec, dir_candidate].into_iter(),
        )
        .unwrap_err();
        assert!(
            err.contains("no trusted `git` executable found"),
            "unexpected resolver error: {err}"
        );
    }

    #[test]
    #[allow(clippy::case_sensitive_file_extension_comparisons)]
    fn r5_p1_1_resolve_trusted_git_drives_real_repo_and_p1_6_lists_all_paths() {
        // End-to-end through the production resolver + git runner: a real git
        // repository containing both a `.rs` file and a non-`.rs` include
        // target must have BOTH paths listed by head_tree_all_paths (R5 P1-6
        // removed the `.rs` extension filter).
        let tmp = R5TempDir::new("git-tree");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join("src")).expect("create src");
        let repo_str = repo.to_string_lossy().into_owned();

        let git_bin = crate::trusted_git::resolve_trusted_git(&repo)
            .expect("the host provides a trusted git");
        assert!(
            git_bin.is_absolute(),
            "trusted git must be an absolute path"
        );
        let git = |args: &[&str]| {
            run_git(&git_bin, &repo_str, args)
                .unwrap_or_else(|err| panic!("git {args:?} failed: {err}"))
        };
        // The trusted resolver prefers the fixed /usr/bin/git (which may be
        // older than the toolchain git on PATH); use the version-portable
        // symbolic-ref idiom instead of `git init -b`.
        git(&["init", "-q"]);
        git(&["symbolic-ref", "HEAD", "refs/heads/main"]);
        git(&["config", "user.email", "r5@example.com"]);
        git(&["config", "user.name", "r5"]);
        fs::write(repo.join("src/lib.rs"), "fn main() {}\n").expect("lib.rs");
        fs::write(
            repo.join("src/policy.inc"),
            "// source-relative include target\n",
        )
        .expect("policy.inc");
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "base"]);
        let head = resolve_commit(&git_bin, &repo_str, "HEAD").expect("HEAD oid");

        let all_paths = head_tree_all_paths(&git_bin, &repo_str, &head)
            .expect("ls-tree -r --name-only must succeed");
        assert!(
            all_paths.contains(&"src/lib.rs".to_string()),
            "rust path listed: {all_paths:?}"
        );
        assert!(
            all_paths.contains(&"src/policy.inc".to_string()),
            "R5 P1-6: non-.rs regular paths must be passed through: {all_paths:?}"
        );
        assert!(
            all_paths.iter().any(|path| path.ends_with(".inc")),
            "the extension filter must be gone: {all_paths:?}"
        );
    }

    /// Parse the single `#[cfg(...)]` predicate out of a one-attribute fn.
    fn cfg_predicate_of(src: &str) -> syn::Meta {
        let file = syn::parse_file(src).expect("parse cfg fixture");
        let attrs = match &file.items[0] {
            syn::Item::Fn(func) => &func.attrs,
            _ => panic!("expected the first fixture item to be a fn"),
        };
        let attr = &attrs[0];
        match &attr.meta {
            syn::Meta::List(outer) => {
                syn::parse2::<syn::Meta>(outer.tokens.clone()).expect("parse predicate")
            }
            _ => panic!("expected a cfg list meta"),
        }
    }

    #[test]
    fn r5_p2_2_cfg_requires_test_contract_table() {
        // Exact R5 P2-2 contract for the predicate classifier.
        let cases: &[(&str, bool)] = &[
            ("#[cfg(test)]\nfn f() {}\n", true),
            ("#[cfg(not(test))]\nfn f() {}\n", false),
            ("#[cfg(all(test, unix))]\nfn f() {}\n", true),
            ("#[cfg(all(unix, feature = \"x\"))]\nfn f() {}\n", false),
            ("#[cfg(any(test, feature = \"x\"))]\nfn f() {}\n", false),
            ("#[cfg(any(test))]\nfn f() {}\n", true),
            ("#[cfg(feature = \"x\")]\nfn f() {}\n", false),
            ("#[cfg(unix)]\nfn f() {}\n", false),
            ("#[cfg(all())]\nfn f() {}\n", false),
            ("#[cfg(any())]\nfn f() {}\n", false),
            ("#[cfg(not(any(test)))]\nfn f() {}\n", false),
            ("#[cfg(all(not(test), unix))]\nfn f() {}\n", false),
        ];
        for (src, expected) in cases {
            let predicate = cfg_predicate_of(src);
            assert_eq!(
                cfg_requires_test(&predicate),
                *expected,
                "cfg_requires_test mismatch for fixture {src:?}"
            );
        }
    }

    #[test]
    fn r5_p2_2_cfg_attr_and_inner_attrs_follow_contract() {
        let file = syn::parse_file(
            "#[cfg_attr(test, allow(dead_code))]\nfn r5_cfg_attr_fn() {}\n\
             #[cfg(test)]\nfn r5_cfg_fn() {}\n",
        )
        .expect("parse attr fixture");
        let cfg_attr_fn = match &file.items[0] {
            syn::Item::Fn(func) => &func.attrs,
            _ => panic!("first item must be the cfg_attr fn"),
        };
        assert!(
            !cfg_attrs_require_test(cfg_attr_fn),
            "cfg_attr(test, ...) must never be treated as a test gate"
        );
        let cfg_fn = match &file.items[1] {
            syn::Item::Fn(func) => &func.attrs,
            _ => panic!("second item must be the cfg fn"),
        };
        assert!(cfg_attrs_require_test(cfg_fn));

        let inner_test = syn::parse_file("#![cfg(test)]\nfn f() {}\n").unwrap();
        assert!(file_has_inner_cfg_test(&inner_test));
        let inner_not = syn::parse_file("#![cfg(not(test))]\nfn f() {}\n").unwrap();
        assert!(!file_has_inner_cfg_test(&inner_not));
        let inner_all = syn::parse_file("#![cfg(all(test, unix))]\nfn f() {}\n").unwrap();
        assert!(file_has_inner_cfg_test(&inner_all));
    }

    #[test]
    fn r5_p2_3_audit_abs_key_matches_relative_absolute_and_lexical() {
        let cwd = std::env::current_dir().expect("cwd");
        let rel = Path::new("crates/spawn-core/src/lib.rs");
        assert_eq!(audit_abs_key(rel), audit_abs_key(&cwd.join(rel)));
        let dotted = cwd.join("crates/spawn-core/src/./../src/lib.rs");
        assert_eq!(audit_abs_key(rel), audit_abs_key(&dotted));
        assert!(audit_abs_key(rel).starts_with('/'));

        assert!(audit_is_src_target_root("lib.rs"));
        assert!(audit_is_src_target_root("main.rs"));
        assert!(audit_is_src_target_root("bin/foo.rs"));
        assert!(audit_is_src_target_root("bin/foo/main.rs"));
        assert!(!audit_is_src_target_root("bin/foo/bar.rs"));
        assert!(!audit_is_src_target_root("bin/.hidden.rs"));
        assert!(!audit_is_src_target_root("tests/foo.rs"));
        assert!(!audit_is_src_target_root("other.rs"));
    }

    #[cfg(unix)]
    #[test]
    fn r5_p2_4_symlinked_ancestor_prefix_is_rejected() {
        let tmp = R5TempDir::new("symlink");
        // On macOS the system temp root itself is reached through the OS
        // `/var -> /private/var` symlink; skip rather than false-fail there.
        if fs::canonicalize(tmp.path()).unwrap().as_path() != tmp.path() {
            eprintln!("r5_p2_4: skipping because the temp root is a symlink");
            return;
        }
        let real_parent = tmp.path().join("real-parent");
        fs::create_dir_all(real_parent.join("src")).expect("real src");
        fs::write(real_parent.join("src/lib.rs"), "pub fn x() {}\n").expect("lib");

        let link_parent = tmp.path().join("link-parent");
        std::os::unix::fs::symlink(&real_parent, &link_parent).expect("parent symlink");
        let via_link = link_parent.join("src");
        let err = reject_symlinked_ancestor(&via_link).unwrap_err();
        assert!(
            err.contains("symlinked path component"),
            "prefix walk must name the symlink: {err}"
        );
        let mut out = Vec::new();
        assert!(
            collect_rust_files_strict(&via_link, &mut out).is_err(),
            "strict collector must fail through a symlinked ancestor"
        );

        let mut out = Vec::new();
        collect_rust_files_strict(&real_parent.join("src"), &mut out).expect("real tree collects");
        assert_eq!(out.len(), 1, "one .rs file collected: {out:?}");

        let root_link = tmp.path().join("root-link");
        std::os::unix::fs::symlink(real_parent.join("src"), &root_link).expect("root symlink");
        let mut out = Vec::new();
        assert!(
            collect_rust_files_strict(&root_link, &mut out).is_err(),
            "a symlinked final root must be rejected"
        );
    }

    /// Collect every `.rs` file under `root` and compute the R5 exclusion set.
    fn excluded_keys(root: &Path) -> BTreeSet<String> {
        let mut files = Vec::new();
        collect_rust_files_strict(root, &mut files).expect("strict collect");
        let roots = vec![root.to_path_buf()];
        cfg_test_excluded_paths(&files, &roots)
    }

    fn abs_key(path: &Path) -> String {
        audit_abs_key(path)
    }

    #[test]
    fn r5_p2_3_inline_test_subtree_excluded_but_shared_production_route_kept() {
        let tmp = R5TempDir::new("excl-shared");
        let root = tmp.path().join("ws/src");
        fs::create_dir_all(root.join("inner")).expect("inner dir");
        // `#[cfg(test)] mod inner { mod sub; }` must exclude inner/sub.rs via
        // the inline-stack recursion; `#[cfg(test)] mod test_mod;` seeds
        // test_mod.rs, whose explicit `#[path = "shared.rs"]` edge reaches
        // shared.rs — but the ungated top-level `mod shared;` gives shared.rs
        // a production route, so it stays audited (P2-2 descendant rule).
        fs::write(
            root.join("lib.rs"),
            "#[cfg(test)]\nmod inner {\n    mod sub;\n}\n\n\
             #[cfg(test)]\nmod test_mod;\n\nmod shared;\n",
        )
        .expect("lib.rs");
        fs::write(root.join("inner/sub.rs"), "pub fn test_only() {}\n").expect("sub");
        fs::write(
            root.join("test_mod.rs"),
            "#[path = \"shared.rs\"]\nmod shared;\n",
        )
        .expect("test_mod");
        fs::write(root.join("shared.rs"), "pub fn shared() {}\n").expect("shared");

        let excluded = excluded_keys(&root);
        assert!(
            excluded.contains(&abs_key(&root.join("inner/sub.rs"))),
            "inline #[cfg(test)] subtree must exclude inner/sub.rs: {excluded:?}"
        );
        assert!(
            excluded.contains(&abs_key(&root.join("test_mod.rs"))),
            "the test-gated out-of-line module is a test seed: {excluded:?}"
        );
        assert!(
            !excluded.contains(&abs_key(&root.join("shared.rs"))),
            "shared.rs has an ungated production route and must stay audited: {excluded:?}"
        );
        assert!(
            !excluded.contains(&abs_key(&root.join("lib.rs"))),
            "crate root is never excluded: {excluded:?}"
        );
    }

    #[test]
    fn r5_p2_2_conservative_cfg_edges_remain_production_reachable() {
        let tmp = R5TempDir::new("cfg-conservative");
        let root = tmp.path().join("ws/src");
        fs::create_dir_all(&root).expect("src dir");
        fs::write(
            root.join("lib.rs"),
            "#[cfg(not(test))]\nmod real;\n\n\
             #[cfg(any(test, feature = \"x\"))]\nmod maybe;\n\n\
             #[cfg_attr(test, allow(dead_code))]\nmod attr;\n",
        )
        .expect("lib.rs");
        fs::write(root.join("real.rs"), "pub fn real() {}\n").unwrap();
        fs::write(root.join("maybe.rs"), "pub fn maybe() {}\n").unwrap();
        fs::write(root.join("attr.rs"), "pub fn attr() {}\n").unwrap();

        let excluded = excluded_keys(&root);
        assert!(
            excluded.is_empty(),
            "not(test)/any(test,..)/cfg_attr edges are production routes: {excluded:?}"
        );
    }

    #[test]
    fn r5_p2_3_inner_cfg_test_orphan_excluded_plain_tests_dir_kept() {
        let tmp = R5TempDir::new("orphan");
        let root = tmp.path().join("ws/src");
        fs::create_dir_all(root.join("tests")).expect("tests dir");
        fs::write(root.join("lib.rs"), "pub fn prod() {}\n").expect("lib");
        fs::write(
            root.join("test_orphan.rs"),
            "#![cfg(test)]\npub fn t() {}\n",
        )
        .expect("orphan");
        fs::write(root.join("tests/evil.rs"), "pub fn evil() {}\n").expect("evil");

        let excluded = excluded_keys(&root);
        assert!(
            excluded.contains(&abs_key(&root.join("test_orphan.rs"))),
            "inner #![cfg(test)] file is a test-tree seed: {excluded:?}"
        );
        assert!(
            !excluded.contains(&abs_key(&root.join("tests/evil.rs"))),
            "a plain tests/ file without any test marker remains audited: {excluded:?}"
        );
        assert!(
            !excluded.contains(&abs_key(&root.join("lib.rs"))),
            "crate root stays audited: {excluded:?}"
        );
    }
}

#[cfg(test)]
mod r6_main_tests {
    //! Codex High R6 bin-local regression tests (P2-2 ls-tree modes and the
    //! exact Cargo.toml path filter; later R6 audit state-graph cases).
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static R6_MAIN_SEQ: AtomicU64 = AtomicU64::new(0);

    /// Unique scratch directory under the system temp root, removed on drop.
    struct R6MainTempDir {
        path: PathBuf,
    }

    impl R6MainTempDir {
        fn new(label: &str) -> Self {
            let seq = R6_MAIN_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "pr409-r7-main-{label}-{}-{seq}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create r6 main scratch dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for R6MainTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    /// Collect every `.rs` file under `root` and compute the R6 exclusion set
    /// (mirrors the r5 helper so the R6 state-graph cases stay self-contained).
    fn excluded_keys(root: &Path) -> BTreeSet<String> {
        let mut files = Vec::new();
        collect_rust_files_strict(root, &mut files).expect("strict collect");
        let roots = vec![root.to_path_buf()];
        cfg_test_excluded_paths(&files, &roots)
    }

    fn abs_key(path: &Path) -> String {
        audit_abs_key(path)
    }

    #[test]
    fn r6_p2_2_ls_tree_modes_filter_and_exact_manifest_paths() {
        // R6 P2-2: head_tree_all_paths/head_manifest_blobs must parse ls-tree
        // mode records, keep only 100644/100755 regular entries, and select
        // manifests by an exact root-or-`/Cargo.toml` suffix test.
        let tmp = R6MainTempDir::new("ls-tree-modes");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join("crates/foo/src")).expect("foo src");
        fs::create_dir_all(repo.join("crates/linkmember")).expect("linkmember");
        fs::create_dir_all(repo.join("scripts")).expect("scripts");
        let repo_str = repo.to_string_lossy().into_owned();

        let git_bin = crate::trusted_git::resolve_trusted_git(&repo)
            .expect("the host provides a trusted git");
        let git = |args: &[&str]| {
            run_git(&git_bin, &repo_str, args)
                .unwrap_or_else(|err| panic!("git {args:?} failed: {err}"))
        };
        git(&["init", "-q"]);
        git(&["symbolic-ref", "HEAD", "refs/heads/main"]);
        git(&["config", "user.email", "r6@example.com"]);
        git(&["config", "user.name", "r6"]);

        fs::write(
            repo.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/foo\"]\n",
        )
        .expect("root manifest");
        fs::write(
            repo.join("crates/foo/Cargo.toml"),
            "[package]\nname = \"foo\"\nversion = \"0.1.0\"\n",
        )
        .expect("member manifest");
        // Look-alike path that ends with `Cargo.toml` as a substring but is
        // not a manifest path under the exact component rule.
        fs::write(repo.join("crates/NotCargo.toml"), "not a manifest\n").expect("look-alike");
        // A regular executable script keeps mode 100755 and must be listed.
        let script = repo.join("scripts/tool.sh");
        fs::write(&script, "#!/bin/sh\nexit 0\n").expect("tool script");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        }
        // Symlink tree entries (mode 120000) must be excluded.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("../../Cargo.toml", repo.join("planted-link"))
                .expect("planted symlink");
            std::os::unix::fs::symlink(
                "../foo/Cargo.toml",
                repo.join("crates/linkmember/Cargo.toml"),
            )
            .expect("symlink manifest");
        }

        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "base"]);
        let head = resolve_commit(&git_bin, &repo_str, "HEAD").expect("HEAD oid");

        let paths = head_tree_all_paths(&git_bin, &repo_str, &head).expect("all paths");
        assert!(
            paths.contains(&"Cargo.toml".to_string()),
            "root manifest listed: {paths:?}"
        );
        assert!(
            paths.contains(&"crates/foo/Cargo.toml".to_string()),
            "member manifest listed: {paths:?}"
        );
        assert!(
            paths.contains(&"scripts/tool.sh".to_string()),
            "mode-100755 regular file kept: {paths:?}"
        );
        assert!(
            !paths.contains(&"planted-link".to_string()),
            "mode-120000 symlink excluded from regular paths: {paths:?}"
        );
        assert!(
            !paths.iter().any(|p| p.ends_with("linkmember/Cargo.toml")),
            "symlink manifest excluded from tree paths: {paths:?}"
        );

        let manifests = head_manifest_blobs(&git_bin, &repo_str, &head).expect("manifest blobs");
        let mut manifest_paths: Vec<String> =
            manifests.iter().map(|(path, _)| path.clone()).collect();
        manifest_paths.sort();
        assert_eq!(
            manifest_paths,
            vec![
                "Cargo.toml".to_string(),
                "crates/foo/Cargo.toml".to_string()
            ],
            "exact root-or-/Cargo.toml filter plus regular-mode filter: {manifest_paths:?}"
        );
        assert!(
            manifests.iter().all(|(path, _)| !path.contains("NotCargo")),
            "look-alike NotCargo.toml must never be loaded as a manifest"
        );
    }

    /// R6 P2-4 (Codex High): the audit exclusion graph must walk module edges
    /// as a `(file_key, force_parent)` state graph. `lib.rs` loads
    /// `custom/loader.rs` through an explicit `#[path]`, so the loader's
    /// pathless `mod shared;` resolves with parent-directory force to
    /// `custom/shared.rs` (rustc layout), NOT the nonexistent
    /// `custom/loader/shared.rs`. A separate `#[cfg(test)] #[path]` edge to
    /// the same `custom/shared.rs` must therefore NOT exclude it: the
    /// production route marks it reachable and the purity audit still sees
    /// it. A gated pathless child declared inside the force-loaded loader
    /// (`mod helper;` -> `custom/helper.rs`) is still discovered as a test
    /// seed through the `(loader, true)` state and excluded.
    #[test]
    fn r6_p2_4_explicit_path_force_parent_state_graph() {
        let tmp = R6MainTempDir::new("p24-force-state");
        let root = tmp.path().join("ws/src");
        fs::create_dir_all(root.join("custom")).expect("custom dir");
        fs::write(
            root.join("lib.rs"),
            "#[path = \"custom/loader.rs\"]\nmod loader;\n\n\
             #[cfg(test)]\n#[path = \"custom/shared.rs\"]\nmod shared_test;\n",
        )
        .expect("lib.rs");
        fs::write(
            root.join("custom/loader.rs"),
            "mod shared;\n\n#[cfg(test)]\nmod helper;\n",
        )
        .expect("loader.rs");
        fs::write(
            root.join("custom/shared.rs"),
            "pub fn r6_p2_4_shared() -> u32 { 7 }\n",
        )
        .expect("shared.rs");
        fs::write(
            root.join("custom/helper.rs"),
            "pub fn r6_p2_4_helper() {}\n",
        )
        .expect("helper.rs");

        let excluded = excluded_keys(&root);
        let shared_key = abs_key(&root.join("custom/shared.rs"));
        let helper_key = abs_key(&root.join("custom/helper.rs"));
        let loader_key = abs_key(&root.join("custom/loader.rs"));
        let lib_key = abs_key(&root.join("lib.rs"));

        assert!(
            !excluded.contains(&shared_key),
            "P2-4: custom/shared.rs has a production route via the #[path]-loaded \
             loader's force-parent `mod shared;` and must stay audited even \
             though a #[cfg(test)] edge targets the same file: {excluded:?}"
        );
        assert!(
            excluded.contains(&helper_key),
            "a #[cfg(test)] pathless child of a force-parent-loaded file must \
             resolve against the parent dir and be excluded: {excluded:?}"
        );
        assert!(
            !excluded.contains(&loader_key),
            "the explicitly #[path]-loaded production loader stays audited: {excluded:?}"
        );
        assert!(
            !excluded.contains(&lib_key),
            "crate root stays audited: {excluded:?}"
        );
        assert_eq!(
            excluded,
            BTreeSet::from([helper_key]),
            "only the test-only helper twin is excluded in this layout: {excluded:?}"
        );
    }

    /// Control for R6 P2-4: a file reached ONLY by a cumulative-gated
    /// explicit `#[path]` edge is still seeded as a test-tree state (with the
    /// edge's target force mode) and excluded. The state-graph rework must
    /// not weaken the R5 test-tree exclusion contract.
    #[test]
    fn r6_p2_4_gated_explicit_path_twin_without_production_route_excluded() {
        let tmp = R6MainTempDir::new("p24-gated-twin");
        let root = tmp.path().join("ws/src");
        fs::create_dir_all(root.join("custom")).expect("custom dir");
        fs::write(
            root.join("lib.rs"),
            "#[cfg(test)]\n#[path = \"custom/test_only.rs\"]\nmod test_only;\n",
        )
        .expect("lib.rs");
        fs::write(
            root.join("custom/test_only.rs"),
            "pub fn r6_p2_4_test_only() {}\n",
        )
        .expect("test_only.rs");

        let excluded = excluded_keys(&root);
        let twin_key = abs_key(&root.join("custom/test_only.rs"));
        let lib_key = abs_key(&root.join("lib.rs"));
        assert!(
            excluded.contains(&twin_key),
            "the cfg(test) explicit-path target is a test-tree seed: {excluded:?}"
        );
        assert!(
            !excluded.contains(&lib_key),
            "crate root is never excluded: {excluded:?}"
        );
    }
}

#[cfg(test)]
mod r7_main_tests {
    //! Codex High R7 bin-local regression tests (finding P2-2: the test-tree
    //! seed scan must use only the force-parent modes actually reached by the
    //! production BFS for each file).
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static R7_MAIN_SEQ: AtomicU64 = AtomicU64::new(0);

    struct R7MainTempDir {
        path: PathBuf,
    }

    impl R7MainTempDir {
        fn new(label: &str) -> Self {
            let seq = R7_MAIN_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "pr409-r8-main-{label}-{}-{seq}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create r7 main scratch dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for R7MainTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn excluded_keys(root: &Path) -> BTreeSet<String> {
        let mut files = Vec::new();
        collect_rust_files_strict(root, &mut files).expect("strict collect");
        let roots = vec![root.to_path_buf()];
        cfg_test_excluded_paths(&files, &roots)
    }

    fn abs_key(path: &Path) -> String {
        audit_abs_key(path)
    }

    /// R7 P2-2 (the exact Codex layout proof): the crate root loads a file
    /// ONLY through an explicit `#[path = "custom/loader.rs"]` edge, so
    /// `loader.rs` is reached by the production BFS solely in the
    /// force-parent state (`(loader, true)`). Its `#[cfg(test)] mod helper;`
    /// must resolve pathless children against the declaring file's PARENT
    /// directory (`custom/helper.rs`) and exclude that twin. The unrelated
    /// stem-directory look-alike `custom/loader/helper.rs` (which carries real
    /// host IO and must stay audited) must NOT be excluded. The pre-R7 code
    /// additionally scanned every file under the default `force=false` state,
    /// which resolved the test child to the stem dir and falsely excluded the
    /// decoy.
    #[test]
    fn r7_p2_2_explicit_path_only_loader_seeds_force_parent_test_child() {
        let tmp = R7MainTempDir::new("p22-force-only");
        let root = tmp.path().join("ws/src");
        fs::create_dir_all(root.join("custom/loader")).expect("custom/loader dir");

        // The ONLY module edge from the crate root is the explicit #[path].
        fs::write(
            root.join("lib.rs"),
            "#[path = \"custom/loader.rs\"]\nmod loader;\n",
        )
        .expect("lib.rs");
        fs::write(
            root.join("custom/loader.rs"),
            "// Explicitly #[path]-loaded: pathless children resolve against\n\
             // custom/ (the declaring file's parent), not custom/loader/.\n\
             #[cfg(test)]\nmod helper;\n",
        )
        .expect("loader.rs");
        // Correct force-parent resolution target: test-only twin, excluded.
        fs::write(
            root.join("custom/helper.rs"),
            "pub fn r7_p2_2_force_parent_helper() {}\n",
        )
        .expect("custom/helper.rs");
        // Stem-directory decoy: an ordinary production file that happens to
        // live at the force=false resolution path. It contains host clock IO
        // so the end-to-end audit must name it (covered by the R8 probe).
        fs::write(
            root.join("custom/loader/helper.rs"),
            "use std::time::SystemTime;\n\
             pub fn r7_p2_2_stem_decoy_now() -> u64 {\n\
                 SystemTime::now()\n\
                     .duration_since(std::time::UNIX_EPOCH)\n\
                     .map(|d| d.as_secs())\n\
                     .unwrap_or(0)\n\
             }\n",
        )
        .expect("custom/loader/helper.rs");

        let excluded = excluded_keys(&root);
        let force_parent_helper = abs_key(&root.join("custom/helper.rs"));
        let stem_decoy = abs_key(&root.join("custom/loader/helper.rs"));
        let loader_key = abs_key(&root.join("custom/loader.rs"));
        let lib_key = abs_key(&root.join("lib.rs"));

        assert!(
            excluded.contains(&force_parent_helper),
            "the #[cfg(test)] child of a force-parent-only file resolves to \
             custom/helper.rs and is excluded: {excluded:?}"
        );
        assert!(
            !excluded.contains(&stem_decoy),
            "the unrelated stem-dir file custom/loader/helper.rs has no test \
             route and must stay audited (R7 P2-2 regression): {excluded:?}"
        );
        assert!(
            !excluded.contains(&loader_key),
            "the explicitly path-loaded production loader stays audited: {excluded:?}"
        );
        assert!(
            !excluded.contains(&lib_key),
            "crate root stays audited: {excluded:?}"
        );
        assert_eq!(
            excluded,
            BTreeSet::from([force_parent_helper]),
            "exactly the force-parent test twin is excluded: {excluded:?}"
        );
    }

    /// Control: a file with NO production route (an orphan test entry) keeps
    /// the R5 default `force=false` seed scan, so a `#[cfg(test)] mod helper;`
    /// inside it resolves against its stem directory and excludes that twin.
    /// The R7 map-driven seed must not drop the default for unreached files.
    #[test]
    fn r7_p2_2_orphan_file_keeps_default_force_false_seed() {
        let tmp = R7MainTempDir::new("p22-orphan-default");
        let root = tmp.path().join("ws/src");
        fs::create_dir_all(root.join("orphan_entry")).expect("orphan stem dir");
        // Crate root with no edge to orphan_entry at all.
        fs::write(root.join("lib.rs"), "pub fn r7_p2_2_lib() {}\n").expect("lib.rs");
        fs::write(root.join("orphan_entry.rs"), "#[cfg(test)]\nmod helper;\n")
            .expect("orphan_entry.rs");
        // force=false pathless resolution uses the stem directory.
        fs::write(
            root.join("orphan_entry/helper.rs"),
            "pub fn r7_p2_2_orphan_helper() {}\n",
        )
        .expect("orphan_entry/helper.rs");

        let excluded = excluded_keys(&root);
        let orphan_helper = abs_key(&root.join("orphan_entry/helper.rs"));
        assert!(
            excluded.contains(&orphan_helper),
            "an unreached file keeps the force=false stem-dir seed and its \
             cfg(test) child is excluded: {excluded:?}"
        );
    }
}

#[cfg(test)]
mod r9_main_tests {
    //! Codex High R9 P2-2 bin-local regression: a `#[cfg(test)]`-gated
    //! explicit-`#[path]` loader is absent from the production BFS, so the
    //! two-phase seeding must still expand it under its incoming
    //! force-parent mode via the phase-1 gated-edge seed and queue drain, and
    //! must never run the wrong `force=false` stem scan that excludes an
    //! unrelated production decoy at `custom/loader/helper.rs`.
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static R9_MAIN_SEQ: AtomicU64 = AtomicU64::new(0);

    struct R9MainTempDir {
        path: PathBuf,
    }

    impl R9MainTempDir {
        fn new(label: &str) -> Self {
            let seq = R9_MAIN_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "pr409-r9-main-{label}-{}-{seq}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create r9 main scratch dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for R9MainTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn excluded_keys(root: &Path) -> BTreeSet<String> {
        let mut files = Vec::new();
        collect_rust_files_strict(root, &mut files).expect("strict collect");
        let roots = vec![root.to_path_buf()];
        cfg_test_excluded_paths(&files, &roots)
    }

    fn abs_key(path: &Path) -> String {
        audit_abs_key(path)
    }

    /// R9 P2-2 exact Codex scenario: the crate root's only loader edge is
    /// both `#[cfg(test)]`-gated and explicit-`#[path]`. The loader is not
    /// production-reached, but phase 1 seeds it under `target_force=true`
    /// from the root's reached `force=false` state and drains its subtree:
    /// `mod helper;` resolves to `custom/helper.rs` (parent rule). The
    /// stem-path look-alike `custom/loader/helper.rs` (host-IO decoy) has no
    /// test route and must remain audited.
    #[test]
    fn r9_p2_2_cfg_test_gated_explicit_loader_keeps_stem_decoy_audited() {
        let tmp = R9MainTempDir::new("gated-explicit-loader");
        let root = tmp.path().join("ws/src");
        fs::create_dir_all(root.join("custom/loader")).expect("custom/loader dir");

        fs::write(
            root.join("lib.rs"),
            "#[cfg(test)]\n#[path = \"custom/loader.rs\"]\nmod loader;\n",
        )
        .expect("lib.rs");
        fs::write(root.join("custom/loader.rs"), "#[cfg(test)]\nmod helper;\n").expect("loader.rs");
        fs::write(
            root.join("custom/helper.rs"),
            "pub fn r9_p2_2_helper() {}\n",
        )
        .expect("custom/helper.rs");
        // Unrelated production file at the force=false stem resolution path,
        // carrying host IO so an end-to-end audit would flag it.
        fs::write(
            root.join("custom/loader/helper.rs"),
            "pub fn r9_p2_2_production_decoy() -> u32 {\n\
             let _ = std::fs::metadata(\"x\");\n\
             9\n\
             }\n",
        )
        .expect("custom/loader/helper.rs decoy");

        let excluded = excluded_keys(&root);
        let real_helper = abs_key(&root.join("custom/helper.rs"));
        let stem_decoy = abs_key(&root.join("custom/loader/helper.rs"));
        let loader_key = abs_key(&root.join("custom/loader.rs"));
        let lib_key = abs_key(&root.join("lib.rs"));

        assert!(
            excluded.contains(&real_helper),
            "the force-parent test twin custom/helper.rs is excluded: {excluded:?}"
        );
        assert!(
            excluded.contains(&loader_key),
            "the cfg(test)-only explicit loader itself is test-tree and excluded: {excluded:?}"
        );
        assert!(
            !excluded.contains(&stem_decoy),
            "the stem-dir decoy custom/loader/helper.rs must NOT be excluded \
             (R9 P2-2): {excluded:?}"
        );
        assert!(
            !excluded.contains(&lib_key),
            "the crate root stays audited: {excluded:?}"
        );
        assert_eq!(
            excluded,
            BTreeSet::from([loader_key, real_helper]),
            "exactly the gated loader and its force-parent test twin are excluded: {excluded:?}"
        );
    }

    /// Phase-2 orphan cluster: an unreferenced orphan root loads an explicit
    /// `#[path]` loader through a `#[cfg(test)]` edge. The phase-2 incoming
    /// force map must scan the orphan loader under force-parent mode so its
    /// child resolves to `sub/helper.rs`, while the `sub/loader/helper.rs`
    /// stem decoy stays audited.
    #[test]
    fn r9_p2_2_phase2_orphan_explicit_loader_uses_incoming_force() {
        let tmp = R9MainTempDir::new("phase2-orphan-explicit");
        let root = tmp.path().join("ws/src");
        fs::create_dir_all(root.join("sub/loader")).expect("sub/loader dir");

        // Crate root has no edge to the orphan cluster at all.
        fs::write(root.join("lib.rs"), "pub fn r9_p2_2_lib() {}\n").expect("lib.rs");
        fs::write(
            root.join("orphan_root.rs"),
            "#[cfg(test)]\n#[path = \"sub/loader.rs\"]\nmod loader;\n",
        )
        .expect("orphan_root.rs");
        fs::write(root.join("sub/loader.rs"), "#[cfg(test)]\nmod helper;\n")
            .expect("sub/loader.rs");
        fs::write(
            root.join("sub/helper.rs"),
            "pub fn r9_p2_2_orphan_helper() {}\n",
        )
        .expect("sub/helper.rs");
        fs::write(
            root.join("sub/loader/helper.rs"),
            "pub fn r9_p2_2_orphan_stem_decoy() -> u32 { 1 }\n",
        )
        .expect("sub/loader/helper.rs decoy");

        let excluded = excluded_keys(&root);
        let real_helper = abs_key(&root.join("sub/helper.rs"));
        let stem_decoy = abs_key(&root.join("sub/loader/helper.rs"));
        let loader_key = abs_key(&root.join("sub/loader.rs"));
        let orphan_root_key = abs_key(&root.join("orphan_root.rs"));

        assert!(
            excluded.contains(&real_helper),
            "phase-2 explicit loader's force-parent twin is excluded: {excluded:?}"
        );
        assert!(
            excluded.contains(&loader_key),
            "the orphan explicit loader is test-tree: {excluded:?}"
        );
        assert!(
            !excluded.contains(&stem_decoy),
            "the phase-2 stem decoy must not be excluded: {excluded:?}"
        );
        assert!(
            !excluded.contains(&orphan_root_key),
            "the orphan root file itself is not a test seed (only its gated \
             edge targets are): {excluded:?}"
        );
    }
}

#[cfg(test)]
mod r10_main_tests {
    //! Codex High R10 P2-1 bin-local regression: a loader file that carries a
    //! FILE-LEVEL inner `#![cfg(test)]` marker AND is reached through a
    //! `#[cfg(test)] #[path = "custom/loader.rs"] mod loader;` edge must enter
    //! the test tree only as `(loader, force_parent=true)` (phase 1a gated
    //! edge seed + drain). The phase-1b double seed under `force=false` used
    //! to also expand the loader's pathless `mod helper;` via the stem
    //! directory `custom/loader/`, falsely excluding the unrelated host-IO
    //! decoy `custom/loader/helper.rs`. A standalone inner-test orphan must
    //! still be seeded (phase 2 key seed under the default force mode) and
    //! excluded.
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static R10_MAIN_SEQ: AtomicU64 = AtomicU64::new(0);

    struct R10MainTempDir {
        path: PathBuf,
    }

    impl R10MainTempDir {
        fn new(label: &str) -> Self {
            let seq = R10_MAIN_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "pr409-r10-main-{label}-{}-{seq}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create r10 main scratch dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for R10MainTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn excluded_keys(root: &Path) -> BTreeSet<String> {
        let mut files = Vec::new();
        collect_rust_files_strict(root, &mut files).expect("strict collect");
        let roots = vec![root.to_path_buf()];
        cfg_test_excluded_paths(&files, &roots)
    }

    fn abs_key(path: &Path) -> String {
        audit_abs_key(path)
    }

    #[test]
    fn r10_p2_1_inner_cfg_test_loader_single_force_keeps_stem_decoy_and_excludes_orphan() {
        let tmp = R10MainTempDir::new("inner-loader-single-force");
        let root = tmp.path().join("ws/src");
        fs::create_dir_all(root.join("custom/loader")).expect("custom/loader dir");

        // Crate root: the only loader edge is both test-gated and explicit
        // #[path] (outer attributes on the child mod).
        fs::write(
            root.join("lib.rs"),
            "#[cfg(test)]\n#[path = \"custom/loader.rs\"]\nmod loader;\n",
        )
        .expect("lib.rs");
        // The loader itself carries a FILE-LEVEL inner #![cfg(test)] (the R10
        // shape that triggered the old both-modes double seed) and declares a
        // pathless child `mod helper;`.
        fs::write(
            root.join("custom/loader.rs"),
            "#![cfg(test)]\n\nmod helper;\n",
        )
        .expect("loader.rs");
        // Correct force-parent resolution target: custom/helper.rs is the
        // loader's parent-directory twin and belongs to the test tree.
        fs::write(
            root.join("custom/helper.rs"),
            "pub fn r10_p2_1_real_helper() {}\n",
        )
        .expect("custom/helper.rs");
        // Unrelated production file at the force=false STEM resolution path;
        // it carries host IO so an end-to-end audit would flag it if wrongly
        // excluded from the audit set.
        fs::write(
            root.join("custom/loader/helper.rs"),
            "pub fn r10_p2_1_stem_decoy() -> u32 {\n\
             let _ = std::fs::metadata(\"x\");\n\
             9\n\
             }\n",
        )
        .expect("custom/loader/helper.rs decoy");
        // Standalone inner-test orphan with no incoming edge: phase 2 must
        // seed the key itself under force=false and exclude it.
        fs::write(
            root.join("test_orphan.rs"),
            "#![cfg(test)]\n\nfn r10_p2_1_orphan_test() {\n    assert!(true);\n}\n",
        )
        .expect("test_orphan.rs");

        let excluded = excluded_keys(&root);
        let loader_key = abs_key(&root.join("custom/loader.rs"));
        let real_helper = abs_key(&root.join("custom/helper.rs"));
        let stem_decoy = abs_key(&root.join("custom/loader/helper.rs"));
        let orphan_key = abs_key(&root.join("test_orphan.rs"));
        let lib_key = abs_key(&root.join("lib.rs"));

        assert!(
            excluded.contains(&loader_key),
            "the inner-cfg-test explicit loader is test-tree and excluded: {excluded:?}"
        );
        assert!(
            excluded.contains(&real_helper),
            "the force-parent twin custom/helper.rs is excluded: {excluded:?}"
        );
        assert!(
            excluded.contains(&orphan_key),
            "the standalone inner #![cfg(test)] orphan must still be excluded \
             via phase-2 key seeding: {excluded:?}"
        );
        assert!(
            !excluded.contains(&stem_decoy),
            "the stem-dir decoy custom/loader/helper.rs must NOT be excluded \
             (R10 P2-1 single-force fix): {excluded:?}"
        );
        assert!(
            !excluded.contains(&lib_key),
            "the crate root stays audited: {excluded:?}"
        );
        assert_eq!(
            excluded,
            BTreeSet::from([loader_key, real_helper, orphan_key]),
            "exactly the loader, its force-parent test twin, and the \
             standalone orphan are excluded: {excluded:?}"
        );
    }
}

#[cfg(test)]
mod r11_main_tests {
    //! Codex High R11 Finding 4 bin-local regressions: phase-2 orphan force
    //! propagation must cross MULTI-HOP explicit `#[path]` chains. The R10
    //! single-pass scan evaluated every phase-2 orphan under `force=false`,
    //! so a nested explicit leaf reached through an inline module block
    //! resolved against the wrong stem directory; the inner-`#![cfg(test)]`
    //! leaf then expanded its pathless `mod helper;` to the stem decoy
    //! (`custom/inner/leaf/helper.rs`) instead of the real parent-twin
    //! (`custom/inner/helper.rs`). The R11 worklist propagates upgraded
    //! `target_force=true` states across the whole chain.
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static R11_MAIN_SEQ: AtomicU64 = AtomicU64::new(0);

    struct R11MainTempDir {
        path: PathBuf,
    }

    impl R11MainTempDir {
        fn new(label: &str) -> Self {
            let seq = R11_MAIN_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "pr409-r11-main-{label}-{}-{seq}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create r11 main scratch dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for R11MainTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn excluded_keys(root: &Path) -> BTreeSet<String> {
        let mut files = Vec::new();
        collect_rust_files_strict(root, &mut files).expect("strict collect");
        let roots = vec![root.to_path_buf()];
        cfg_test_excluded_paths(&files, &roots)
    }

    fn abs_key(path: &Path) -> String {
        audit_abs_key(path)
    }

    /// The unrelated stem-resolution decoy must remain in the audited set and
    /// its host-IO call must still produce the canonical `std::fs` path
    /// diagnostic through the real purity checker.
    fn decoy_still_audited(decoy: &Path) {
        let src = fs::read_to_string(decoy).expect("read decoy source");
        let diags = spawn_check::invariants::audit_core_purity(
            "crates/spawn-core/src/r11_f4_decoy.rs",
            &src,
        );
        assert!(
            diags
                .iter()
                .any(|d| d.message.contains("disallowed host IO/clock path")
                    && d.message.contains("`std::fs`")),
            "the stem decoy keeps its std::fs host-IO diagnostic: {diags:?}"
        );
    }

    #[test]
    fn r11_f4_exact_orphan_nested_inline_path_chain_excludes_real_helper() {
        let tmp = R11MainTempDir::new("exact-orphan-nested-chain");
        let root = tmp.path().join("ws/src");
        fs::create_dir_all(root.join("custom/inner/leaf")).expect("create chain dirs");

        // Crate root stays a plain production root and does NOT reference the
        // orphan chain, so every chain file is a phase-2 true orphan.
        fs::write(root.join("lib.rs"), "pub fn r11_f4_lib_root() {}\n").expect("lib.rs");

        // Phase-2 orphan: explicit #[path] to the loader.
        fs::write(
            root.join("orphan.rs"),
            r#"#[path = "custom/loader.rs"]
mod loader;
"#,
        )
        .expect("orphan.rs");

        // Loader reaches the leaf through an INLINE module block whose
        // #[path] is relative to the virtual `custom/inner/mod.rs` parent.
        fs::write(
            root.join("custom/loader.rs"),
            r#"mod inner {
    #[path = "leaf.rs"]
    mod leaf;
}
"#,
        )
        .expect("custom/loader.rs");

        // The leaf carries the file-level inner test marker and a pathless
        // child `mod helper;`.
        fs::write(
            root.join("custom/inner/leaf.rs"),
            "#![cfg(test)]\n\nmod helper;\n",
        )
        .expect("custom/inner/leaf.rs");

        // Correct force-parent resolution target: custom/inner/helper.rs.
        fs::write(
            root.join("custom/inner/helper.rs"),
            "pub fn r11_f4_real_helper() {}\n",
        )
        .expect("custom/inner/helper.rs");

        // Wrong force=false STEM resolution: custom/inner/leaf/helper.rs,
        // carrying host IO that must remain audited.
        fs::write(
            root.join("custom/inner/leaf/helper.rs"),
            "pub fn r11_f4_stem_decoy() -> u32 {\n\
             let _ = std::fs::metadata(\"x\");\n\
             9\n\
             }\n",
        )
        .expect("custom/inner/leaf/helper.rs decoy");

        let excluded = excluded_keys(&root);
        let leaf_key = abs_key(&root.join("custom/inner/leaf.rs"));
        let real_helper = abs_key(&root.join("custom/inner/helper.rs"));
        let decoy_key = abs_key(&root.join("custom/inner/leaf/helper.rs"));
        let loader_key = abs_key(&root.join("custom/loader.rs"));
        let orphan_key = abs_key(&root.join("orphan.rs"));
        let lib_key = abs_key(&root.join("lib.rs"));

        assert_eq!(
            excluded,
            BTreeSet::from([leaf_key.clone(), real_helper.clone()]),
            "R11 F4 exact chain must exclude only the inner-test leaf and its \
             force-parent helper: {excluded:?}"
        );
        assert!(
            !excluded.contains(&decoy_key),
            "the stem decoy custom/inner/leaf/helper.rs must stay audited: {excluded:?}"
        );
        assert!(
            !excluded.contains(&loader_key),
            "the loader itself is not inner-test marked and stays audited: {excluded:?}"
        );
        assert!(
            !excluded.contains(&orphan_key),
            "the orphan root is not inner-test marked and stays audited: {excluded:?}"
        );
        assert!(
            !excluded.contains(&lib_key),
            "the crate root stays audited: {excluded:?}"
        );
        decoy_still_audited(&root.join("custom/inner/leaf/helper.rs"));
    }

    #[test]
    fn r11_f4_arbitrary_depth_four_hop_chain_propagates_force() {
        let tmp = R11MainTempDir::new("deep-four-hop-chain");
        let root = tmp.path().join("ws/src");
        fs::create_dir_all(root.join("deep/inner/leaf")).expect("create deep chain dirs");

        fs::write(root.join("lib.rs"), "pub fn r11_f4_deep_lib_root() {}\n").expect("lib.rs");

        // Hop 0: orphan -> explicit #[path] loader1.
        fs::write(
            root.join("deep_orphan.rs"),
            r#"#[path = "deep/loader1.rs"]
mod loader1;
"#,
        )
        .expect("deep_orphan.rs");

        // Hop 1: loader1 contains an inline `mod inner` with an explicit
        // #[path] loader2 resolved via the virtual deep/inner/mod.rs parent.
        fs::write(
            root.join("deep/loader1.rs"),
            r#"mod inner {
    #[path = "loader2.rs"]
    mod loader2;
}
"#,
        )
        .expect("deep/loader1.rs");

        // Hop 2: loader2 explicitly loads leaf.
        fs::write(
            root.join("deep/inner/loader2.rs"),
            r#"#[path = "leaf.rs"]
mod leaf;
"#,
        )
        .expect("deep/inner/loader2.rs");

        // Hop 3: inner-test leaf with a pathless helper.
        fs::write(
            root.join("deep/inner/leaf.rs"),
            "#![cfg(test)]\n\nmod helper;\n",
        )
        .expect("deep/inner/leaf.rs");

        // Real force-parent helper.
        fs::write(
            root.join("deep/inner/helper.rs"),
            "pub fn r11_f4_deep_real_helper() {}\n",
        )
        .expect("deep/inner/helper.rs");

        // Stem decoy with host IO.
        fs::write(
            root.join("deep/inner/leaf/helper.rs"),
            "pub fn r11_f4_deep_stem_decoy() -> u32 {\n\
             let _ = std::fs::metadata(\"x\");\n\
             9\n\
             }\n",
        )
        .expect("deep/inner/leaf/helper.rs decoy");

        let excluded = excluded_keys(&root);
        let leaf_key = abs_key(&root.join("deep/inner/leaf.rs"));
        let real_helper = abs_key(&root.join("deep/inner/helper.rs"));
        let decoy_key = abs_key(&root.join("deep/inner/leaf/helper.rs"));
        let loader1_key = abs_key(&root.join("deep/loader1.rs"));
        let loader2_key = abs_key(&root.join("deep/inner/loader2.rs"));
        let orphan_key = abs_key(&root.join("deep_orphan.rs"));

        assert_eq!(
            excluded,
            BTreeSet::from([leaf_key.clone(), real_helper.clone()]),
            "R11 F4 arbitrary-depth chain must propagate force through every \
             hop and exclude only leaf + real helper: {excluded:?}"
        );
        assert!(
            !excluded.contains(&decoy_key),
            "the deep stem decoy must stay audited: {excluded:?}"
        );
        assert!(
            !excluded.contains(&loader1_key),
            "loader1 stays audited: {excluded:?}"
        );
        assert!(
            !excluded.contains(&loader2_key),
            "loader2 stays audited: {excluded:?}"
        );
        assert!(
            !excluded.contains(&orphan_key),
            "the deep orphan stays audited: {excluded:?}"
        );
        decoy_still_audited(&root.join("deep/inner/leaf/helper.rs"));
    }
}

#[cfg(test)]
mod r12_main_tests {
    //! Codex High R12 (PR #409, R11 review) Finding 4 regression: the exact
    //! workspace-sibling `#[path = "../custom/..."]` orphan fixture. The
    //! convergent phase-2 fixed point plus lexical normalization of relative
    //! `..` explicit paths must exclude exactly the inner-test leaf and its
    //! PARENT-relative helper, while the stem-relative host-IO decoy stays
    //! audited and still reports `ImpureCoreIo` / `` `std::fs` ``.
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static R12_MAIN_SEQ: AtomicU64 = AtomicU64::new(0);

    struct R12MainTempDir {
        path: PathBuf,
    }

    impl R12MainTempDir {
        fn new(label: &str) -> Self {
            let seq = R12_MAIN_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "pr409-r12-main-{label}-{}-{seq}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create r12 main scratch dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for R12MainTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn r12_excluded_keys(root: &Path) -> BTreeSet<String> {
        let mut files = Vec::new();
        collect_rust_files_strict(root, &mut files).expect("strict collect");
        let roots = vec![root.to_path_buf()];
        cfg_test_excluded_paths(&files, &roots)
    }

    fn r12_abs_key(path: &Path) -> String {
        audit_abs_key(path)
    }

    #[test]
    fn r12_f4_exact_workspace_sibling_custom_path_fixture() {
        let tmp = R12MainTempDir::new("exact-workspace-sibling-custom");
        // The audited root is `ws` itself: `src/` and `custom/` are siblings,
        // so the orphan `#[path]` spellings climb one `..` component.
        let ws = tmp.path().join("ws");
        fs::create_dir_all(ws.join("src")).expect("create ws/src");
        fs::create_dir_all(ws.join("custom/loader/leaf")).expect("create custom tree");

        // Phase-2 orphan A: explicit relative path climbing into custom/.
        fs::write(
            ws.join("src/orphan_a.rs"),
            "#[path = \"../custom/loader.rs\"]\nmod loader;\n",
        )
        .expect("orphan_a.rs");

        // Phase-2 orphan B: explicit path directly at the inner-test leaf.
        fs::write(
            ws.join("src/orphan_b.rs"),
            "#[path = \"../custom/loader/leaf.rs\"]\nmod leaf;\n",
        )
        .expect("orphan_b.rs");

        // Loader reached from A; its pathless `mod leaf;` resolves (under the
        // converged force=true explicit-loaded state) against custom/ ... but
        // the real leaf lives at custom/loader/leaf.rs, so the decisive edge
        // is B's explicit one directly at the leaf.
        fs::write(ws.join("custom/loader.rs"), "mod leaf;\n").expect("custom/loader.rs");

        // The inner-`#![cfg(test)]` leaf with a pathless child helper.
        fs::write(
            ws.join("custom/loader/leaf.rs"),
            "#![cfg(test)]\n\nmod helper;\n",
        )
        .expect("custom/loader/leaf.rs");

        // Correct parent-relative helper: custom/loader/helper.rs — this is
        // the file the test-tree drain must exclude.
        fs::write(
            ws.join("custom/loader/helper.rs"),
            "pub fn r12_f4_real_parent_helper() {}\n",
        )
        .expect("custom/loader/helper.rs");

        // Stem-relative decoy: custom/loader/leaf/helper.rs. Under the old
        // phantom (leaf, false) stem resolution this was pulled into the
        // test tree and skipped; the fixed point seeds leaf under {true}
        // only, so the drain resolves the parent-relative helper and the
        // decoy remains audited with its std::fs host-IO diagnostic.
        let decoy_path = ws.join("custom/loader/leaf/helper.rs");
        fs::write(
            &decoy_path,
            "pub fn r12_f4_stem_decoy() -> u32 {\n\
             let _ = std::fs::read_to_string(\"x\");\n\
             9\n\
             }\n",
        )
        .expect("custom/loader/leaf/helper.rs decoy");

        let excluded = r12_excluded_keys(&ws);
        let leaf_key = r12_abs_key(&ws.join("custom/loader/leaf.rs"));
        let real_helper_key = r12_abs_key(&ws.join("custom/loader/helper.rs"));
        let decoy_key = r12_abs_key(&decoy_path);
        let loader_key = r12_abs_key(&ws.join("custom/loader.rs"));
        let orphan_keys = [
            r12_abs_key(&ws.join("src/orphan_a.rs")),
            r12_abs_key(&ws.join("src/orphan_b.rs")),
        ];

        assert_eq!(
            excluded,
            BTreeSet::from([leaf_key.clone(), real_helper_key.clone()]),
            "the exact R12 F4 fixture must exclude ONLY the inner-test leaf and \
             its parent-relative helper: {excluded:?}"
        );
        assert!(
            !excluded.contains(&decoy_key),
            "the stem-relative decoy must remain audited: {excluded:?}"
        );
        assert!(
            !excluded.contains(&loader_key),
            "custom/loader.rs is not inner-test marked and stays audited: {excluded:?}"
        );
        assert!(
            orphan_keys.iter().all(|key| !excluded.contains(key)),
            "the orphan roots stay audited: {excluded:?}"
        );

        // The decoy's host-IO call is still diagnosed through the real
        // purity checker with the canonical `std::fs` route and the
        // ImpureCoreIo kind.
        let src = fs::read_to_string(&decoy_path).expect("read decoy source");
        let diags = spawn_check::invariants::audit_core_purity(
            "crates/spawn-core/src/r12_f4_stem_decoy.rs",
            &src,
        );
        assert!(
            diags.iter().any(|d| d.kind == CheckKind::ImpureCoreIo
                && d.message.contains("disallowed host IO/clock path")
                && d.message.contains("`std::fs`")),
            "the stem decoy must still report ImpureCoreIo / `std::fs`: {diags:?}"
        );
    }
}

#[cfg(test)]
mod r13_main_tests {
    //! Codex High R13 (PR #409, R12 review) regression tests for the two
    //! `main.rs`-side R12 findings:
    //! - F4: an inline `#[path = "../custom"] mod inner { ... }` block (path
    //!   attribute on an INLINE block) must join `..` spellings with the
    //!   declaring parent and lexically normalize, so its gated child resolves
    //!   to the real `custom/helper.rs` rather than a conventional
    //!   `src/inner/helper.rs` decoy;
    //! - F5: the phase-2 incoming-force solver returns ONE complete unified
    //!   `BTreeMap<String, BTreeSet<bool>>`; a self-oscillating cyclic graph
    //!   terminates on the freshly derived consistent map (all `{false}` for
    //!   the minimal gadget), and an explicit edge converges to `{true}`.
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static R13_MAIN_SEQ: AtomicU64 = AtomicU64::new(0);

    struct R13MainTempDir {
        path: PathBuf,
    }

    impl R13MainTempDir {
        fn new(label: &str) -> Self {
            let seq = R13_MAIN_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "pr409-r13-main-{label}-{}-{seq}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create r13 main scratch dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for R13MainTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn r13_collected_files(root: &Path) -> Vec<PathBuf> {
        let mut files = Vec::new();
        collect_rust_files_strict(root, &mut files).expect("strict collect");
        files
    }

    // ------------------------------------------------------------------
    // Finding 4: inline `#[path = "../custom"]` with lexical `..` climb.
    // ------------------------------------------------------------------

    #[test]
    fn r13_f4_inline_parent_path_climbs_to_custom_helper() {
        let tmp = R13MainTempDir::new("inline-parent-path");
        let ws = tmp.path().join("ws");
        fs::create_dir_all(ws.join("src/inner")).expect("create ws/src/inner");
        fs::create_dir_all(ws.join("custom")).expect("create ws/custom");

        // The path attribute sits on the INLINE block `mod inner { ... }`
        // (not on an out-of-line `mod inner;`). Its `../custom` spelling must
        // be joined against `src/` and normalized to `ws/custom`.
        fs::write(
            ws.join("src/lib.rs"),
            "#[path = \"../custom\"]\n\
             mod inner {\n\
             #[cfg(test)]\n\
             mod helper;\n\
             }\n",
        )
        .expect("ws/src/lib.rs");

        // The REAL helper reached through the normalized inline path
        // (`ws/custom/mod.rs` virtual declaring -> pathless `mod helper;`
        // resolves to `ws/custom/helper.rs` because `mod.rs`'s directory is
        // the parent).
        let real_helper = ws.join("custom/helper.rs");
        fs::write(&real_helper, "pub fn r13_f4_real_custom_helper() {}\n")
            .expect("ws/custom/helper.rs");

        // The DECOY at the conventional `src/inner/helper.rs` location. The
        // pre-fix code rejected the inline `..` path and substituted
        // `src/inner/mod.rs` as the virtual declaring file, so the gated
        // `mod helper;` resolved to THIS decoy and excluded it while the real
        // custom helper was missed. The decoy carries a host-IO call so the
        // purity checker can prove it stays audited.
        let decoy_helper = ws.join("src/inner/helper.rs");
        fs::write(
            &decoy_helper,
            "pub fn r13_f4_src_inner_decoy() -> u32 {\n\
             let _ = std::fs::read_to_string(\"x\");\n\
             9\n\
             }\n",
        )
        .expect("ws/src/inner/helper.rs decoy");

        let files = r13_collected_files(&ws);
        let real_key = audit_abs_key(&real_helper);
        let decoy_key = audit_abs_key(&decoy_helper);
        let lib_key = audit_abs_key(&ws.join("src/lib.rs"));

        // Both audited-root spellings must yield the SAME exact singleton
        // exclusion: the real custom helper only.
        for roots in [vec![ws.join("src")], vec![ws.clone()]] {
            let excluded = cfg_test_excluded_paths(&files, &roots);
            assert_eq!(
                excluded,
                BTreeSet::from([real_key.clone()]),
                "inline `#[path=\"../custom\"]` must resolve the gated helper \
                 to ws/custom/helper.rs for roots={roots:?}: {excluded:?}"
            );
            assert!(
                !excluded.contains(&decoy_key),
                "the conventional src/inner/helper.rs decoy must stay audited \
                 for roots={roots:?}: {excluded:?}"
            );
            assert!(
                !excluded.contains(&lib_key),
                "the production lib.rs stays production-reachable: {excluded:?}"
            );
        }

        // The decoy remains subject to the production purity audit and still
        // emits the canonical host-IO diagnostic.
        let decoy_src = fs::read_to_string(&decoy_helper).expect("read decoy");
        let diags = spawn_check::invariants::audit_core_purity(
            "crates/spawn-core/src/r13_f4_src_inner_decoy.rs",
            &decoy_src,
        );
        assert!(
            diags.iter().any(|d| d.kind == CheckKind::ImpureCoreIo
                && d.message.contains("disallowed host IO/clock path")
                && d.message.contains("`std::fs`")),
            "the src/inner decoy must still report ImpureCoreIo / `std::fs`: {diags:?}"
        );
    }

    // ------------------------------------------------------------------
    // Finding 5: unified phase-2 force map and oscillation termination.
    // ------------------------------------------------------------------

    /// Minimal self-oscillating gadget (verified against the Python oracle
    /// before encoding):
    ///
    /// ```text
    /// A = /r13_f5_osc/a.rs   root = /r13_f5_osc
    ///   mod g { #[path = "../../a.rs"] mod e; }   // g is pathless inline
    /// B = /r13_f5_osc/b.rs   root = /r13_f5_osc   // plain file, no edges
    /// ```
    ///
    /// Scanning A under force=false gives the inline block the virtual
    /// declaring `/r13_f5_osc/a/g/mod.rs`; the nested explicit
    /// `../../a.rs` normalizes to A itself with `target_force=true`, so the
    /// next map promotes A to `{true}`. Scanning A under force=true moves the
    /// virtual declaring to `/r13_f5_osc/g/mod.rs`; the same `../../a.rs`
    /// normalizes to `/a.rs`, which is outside the phase-2 key set, so the
    /// next map collapses back to `{false}`. The maps alternate S0<->S1 and
    /// the solver returns the freshly derived repeated S0 map.
    #[test]
    fn r13_f5_oscillating_two_node_graph_returns_unified_map() {
        let a_key = "/r13_f5_osc/a.rs".to_string();
        let b_key = "/r13_f5_osc/b.rs".to_string();
        let root = PathBuf::from("/r13_f5_osc");

        let mut parsed: BTreeMap<String, syn::File> = BTreeMap::new();
        parsed.insert(
            a_key.clone(),
            syn::parse_file("mod g {\n    #[path = \"../../a.rs\"]\n    mod e;\n}\n")
                .expect("oscillation gadget A parses"),
        );
        parsed.insert(
            b_key.clone(),
            syn::parse_file("pub fn r13_f5_b() {}\n").expect("oscillation gadget B parses"),
        );
        let root_for: BTreeMap<String, PathBuf> =
            BTreeMap::from([(a_key.clone(), root.clone()), (b_key.clone(), root)]);
        let phase2: BTreeSet<String> = BTreeSet::from([a_key.clone(), b_key.clone()]);

        // The two scan states of A are the documented oscillation edges.
        let a_false = collect_audit_state_edges(&a_key, false, &parsed, &root_for);
        assert_eq!(
            a_false.len(),
            1,
            "A/false emits exactly the nested edge: {a_false:?}"
        );
        assert_eq!(
            a_false[0].target, a_key,
            "A/false nested path normalizes to A"
        );
        assert!(
            a_false[0].target_force,
            "the explicit nested edge carries force=true"
        );
        assert!(!a_false[0].gated, "the gadget edge is not test-gated");

        let a_true = collect_audit_state_edges(&a_key, true, &parsed, &root_for);
        assert!(
            a_true.iter().any(|e| e.target == "/a.rs"),
            "A/true nested path climbs past the root to the phantom /a.rs: {a_true:?}"
        );
        assert!(
            !a_true.iter().any(|e| e.target == a_key),
            "A/true must not self-reference A: {a_true:?}"
        );

        // The solver must return ONE complete map equal to the repeated S0
        // state: every key scanned only under {false}.
        let modes = discover_phase2_incoming_forces(&phase2, &parsed, &root_for);
        assert_eq!(modes.len(), 2, "the unified map covers every phase-2 key");
        assert_eq!(
            modes.get(&a_key),
            Some(&BTreeSet::from([false])),
            "oscillation termination returns the consistent S0 map for A: {modes:?}"
        );
        assert_eq!(
            modes.get(&b_key),
            Some(&BTreeSet::from([false])),
            "B has no incoming edges and keeps the default {{false}}: {modes:?}"
        );

        // Replay BOTH Phase-2 consumption passes over the returned unified
        // map exactly as `cfg_test_excluded_paths` does: no scan of A under
        // the phantom `true` state may occur, and the A/false self-edge is
        // the only A edge replayed.
        let mut replay_forces: Vec<(String, bool)> = Vec::new();
        let mut replay_edges: Vec<(String, bool, String, bool)> = Vec::new();
        for (key, seed_modes) in &modes {
            for force in seed_modes.iter().copied() {
                replay_forces.push((key.clone(), force));
                for edge in collect_audit_state_edges(key, force, &parsed, &root_for) {
                    replay_edges.push((key.clone(), force, edge.target, edge.target_force));
                }
            }
        }
        assert!(
            replay_forces
                .iter()
                .any(|(k, f)| k.as_str() == a_key && !*f),
            "the unified map scans A under false: {replay_forces:?}"
        );
        assert!(
            !replay_forces.iter().any(|(k, f)| k.as_str() == a_key && *f),
            "the phantom A/true state must never be consumed by either pass: {replay_forces:?}"
        );
        assert!(
            replay_edges
                .iter()
                .any(|(from, force, target, target_force)| {
                    from.as_str() == a_key && !*force && target.as_str() == a_key && *target_force
                }),
            "the replayed A/false pass carries the unified self-edge: {replay_edges:?}"
        );
        assert!(
            !replay_edges.iter().any(|(from, force, target, _)| {
                from.as_str() == a_key && *force && target == "/a.rs"
            }),
            "the phantom /a.rs edge must not be replayed from the unified map: {replay_edges:?}"
        );
    }

    #[test]
    fn r13_f5_explicit_edge_converges_to_true_mode() {
        // Fixed-point guard: a top-level explicit `#[path = "b.rs"] mod b;`
        // edge is force-independent in its target_force=true, so the solver
        // converges (not oscillates) to B={true} while A stays {false}.
        let a_key = "/r13_f5_fix/a.rs".to_string();
        let b_key = "/r13_f5_fix/b.rs".to_string();
        let root = PathBuf::from("/r13_f5_fix");

        let mut parsed: BTreeMap<String, syn::File> = BTreeMap::new();
        parsed.insert(
            a_key.clone(),
            syn::parse_file("#[path = \"b.rs\"]\nmod b;\n").expect("fixed-point gadget A parses"),
        );
        parsed.insert(
            b_key.clone(),
            syn::parse_file("pub fn r13_f5_fix_b() {}\n").expect("fixed-point gadget B parses"),
        );
        let root_for: BTreeMap<String, PathBuf> =
            BTreeMap::from([(a_key.clone(), root.clone()), (b_key.clone(), root)]);
        let phase2: BTreeSet<String> = BTreeSet::from([a_key.clone(), b_key.clone()]);

        let modes = discover_phase2_incoming_forces(&phase2, &parsed, &root_for);
        assert_eq!(
            modes.get(&a_key),
            Some(&BTreeSet::from([false])),
            "the explicit-edge source keeps its default scan mode: {modes:?}"
        );
        assert_eq!(
            modes.get(&b_key),
            Some(&BTreeSet::from([true])),
            "the explicit #[path] target converges to force=true: {modes:?}"
        );
    }
}
