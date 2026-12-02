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
    parse_ls_tree_modes, parse_ls_tree_name_only_z, parse_raw_diff_z, tree_mode_map,
    verify_pure_move_with_context,
};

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
/// parent rule. Explicit `#[path]` values are restricted to safe relative
/// spellings (absolute/`..` paths cannot be among the strictly collected
/// tree). Returns the two conventional candidates for pathless modules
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
        if attr.is_absolute()
            || attr
                .components()
                .any(|component| matches!(component, Component::ParentDir))
        {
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

/// Recursively enumerate module edges from one `syn::ItemMod`. Out-of-line
/// declarations emit resolved candidate keys with their cumulative test gate;
/// inline blocks recurse into their body with a virtual declaring file and the
/// accumulated predicate (R5 P2-3).
fn walk_audit_mod(module: &syn::ItemMod, ctx: &AuditDeclCtx, edges: &mut Vec<(String, bool)>) {
    let gate = ctx.test_stack || cfg_attrs_require_test(&module.attrs);
    let name = module.ident.to_string();
    let path_attr = path_attr_value(&module.attrs);
    match &module.content {
        None => {
            for candidate in resolve_audit_mod_candidates(
                &ctx.declaring,
                &name,
                path_attr.as_deref(),
                ctx.force_parent,
                &ctx.root_abs,
            ) {
                edges.push((candidate, gate));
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
                    let safe = !attr.is_absolute()
                        && !attr.components().any(|c| matches!(c, Component::ParentDir));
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

/// Compute the set of ABSOLUTE slash keys of collected file paths that belong
/// to the test tree and must be excluded from the production purity audit
/// (R4 P2-5; R5 P2-2/P2-3 rewrite).
///
/// The walk is AST-driven and absolute-keyed:
/// 1. files carrying inner `#![cfg(test)]` are test-tree seeds;
/// 2. every out-of-line `mod` edge whose cumulative `cfg` predicate requires
///    test (including predicates accumulated through nested inline blocks)
///    seeds its resolved targets;
/// 3. the test tree is closed over ALL outgoing edges of seeded files (the
///    whole subtree of a test-gated module);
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

    // Edge graph: physical file key -> (resolved candidate key, cumulative
    // test gate). Inline-stack recursion is baked into the emitted gates and
    // candidates.
    let mut edges: BTreeMap<String, Vec<(String, bool)>> = BTreeMap::new();
    let mut test_seeds: BTreeSet<String> = BTreeSet::new();
    for (key, file) in &parsed {
        if file_has_inner_cfg_test(file) {
            test_seeds.insert(key.clone());
        }
        let declaring = PathBuf::from(key);
        let root_for_file = root_abs
            .iter()
            .filter(|root| declaring.starts_with(root))
            .max_by_key(|root| root.components().count())
            .cloned()
            .unwrap_or_else(|| parent_dir_or_dot(&declaring));
        let ctx = AuditDeclCtx {
            declaring,
            force_parent: false,
            test_stack: false,
            root_abs: root_for_file,
        };
        let mut file_edges = Vec::new();
        for item in &file.items {
            if let syn::Item::Mod(module) = item {
                walk_audit_mod(module, &ctx, &mut file_edges);
            }
        }
        for (target, gated) in &file_edges {
            if collected.contains(target) && *gated {
                test_seeds.insert(target.clone());
            }
        }
        edges.insert(key.clone(), file_edges);
    }

    // Production reachability from the audited crate roots over non-test
    // edges. Both `<root>/lib.rs` (root is the `src` dir) and
    // `<root>/src/lib.rs` (root is the crate dir) are seeded, plus the
    // `bin/...` target spellings under either base.
    let mut prod_reachable: BTreeSet<String> = BTreeSet::new();
    let mut prod_queue: VecDeque<String> = VecDeque::new();
    for root in &root_abs {
        for base in [root.clone(), root.join("src")] {
            for key in &collected {
                let path = Path::new(key);
                if let Ok(rel) = path.strip_prefix(&base) {
                    let rel_slash = rel.to_string_lossy().replace('\\', "/");
                    if audit_is_src_target_root(&rel_slash) && prod_reachable.insert(key.clone()) {
                        prod_queue.push_back(key.clone());
                    }
                }
            }
        }
    }
    while let Some(from) = prod_queue.pop_front() {
        for (target, gated) in edges.get(&from).into_iter().flatten() {
            if !*gated && collected.contains(target) && prod_reachable.insert(target.clone()) {
                prod_queue.push_back(target.clone());
            }
        }
    }

    // Test-tree closure from every test seed over ALL edges (a test-gated
    // module's entire subtree is test-only).
    let mut test_tree: BTreeSet<String> = BTreeSet::new();
    let mut test_queue: VecDeque<String> = VecDeque::new();
    for seed in &test_seeds {
        if test_tree.insert(seed.clone()) {
            test_queue.push_back(seed.clone());
        }
    }
    while let Some(from) = test_queue.pop_front() {
        for (target, _gated) in edges.get(&from).into_iter().flatten() {
            if collected.contains(target) && test_tree.insert(target.clone()) {
                test_queue.push_back(target.clone());
            }
        }
    }

    // Exclude only test-tree files that no production route reaches.
    test_tree
        .into_iter()
        .filter(|key| !prod_reachable.contains(key))
        .collect()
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

/// Codex High R5 P1-1: resolve a trusted absolute `git` executable.
///
/// The move-checker drives git on attacker-influenced repository trees while
/// inheriting `PATH`; a candidate-controlled `PATH` entry (or a repository
/// directory prepended to `PATH`) could supply a decoy `git`. We therefore
/// accept only absolute candidate directories, validate that the final
/// component is an executable regular file (or a symlink to one), and reject
/// any binary whose canonical path lies inside the canonicalized repository
/// root. The fixed system locations `/usr/bin/git` and `/bin/git` are tried
/// first. Failure is a startup fault (exit 2), never a silent `PATH` lookup.
// The repository-wide `disallowed-methods` policy routes environment reads
// through the top-level service config boundary; this standalone gate is that
// boundary for move-check and R5 P1-1 explicitly requires inspecting the
// raw inherited `PATH` (as `OsString`) to enforce the trust lookup.
#[allow(clippy::disallowed_methods)]
fn resolve_trusted_git(repo_root: &Path) -> Result<PathBuf, String> {
    let mut candidates: Vec<PathBuf> =
        vec![PathBuf::from("/usr/bin/git"), PathBuf::from("/bin/git")];
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            // Only absolute PATH entries are trusted as lookup bases; a
            // relative entry such as `bin` or `.` resolves against the
            // process CWD and can be planted inside the candidate repo.
            if dir.is_absolute() {
                candidates.push(dir.join("git"));
            }
        }
    }
    resolve_trusted_git_from(repo_root, candidates.into_iter())
}

/// Testable core of [`resolve_trusted_git`]: evaluate an explicit candidate
/// iterator in order with the same trust rules.
fn resolve_trusted_git_from(
    repo_root: &Path,
    candidates: impl Iterator<Item = PathBuf>,
) -> Result<PathBuf, String> {
    let canonical_repo = fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    for candidate in candidates {
        let Ok(meta) = fs::symlink_metadata(&candidate) else {
            continue;
        };
        let executable = if meta.file_type().is_symlink() {
            match fs::canonicalize(&candidate) {
                Ok(target) => fs::symlink_metadata(&target)
                    .is_ok_and(|target_meta| is_executable_regular_file(&target_meta)),
                Err(_) => false,
            }
        } else {
            is_executable_regular_file(&meta)
        };
        if !executable {
            continue;
        }
        let canonical_bin = fs::canonicalize(&candidate).unwrap_or_else(|_| candidate.clone());
        // A git binary living inside the audited repository is itself
        // candidate-controlled content and must never be executed.
        if canonical_bin.starts_with(&canonical_repo) {
            continue;
        }
        return Ok(candidate);
    }
    Err(
        "no trusted `git` executable found: checked /usr/bin/git, /bin/git and absolute \
         PATH entries, but none is an executable regular file outside the repository root"
            .to_string(),
    )
}

/// Whether a metadata record denotes a regular file with at least one execute
/// bit set (Unix). On non-Unix platforms any regular file is accepted.
fn is_executable_regular_file(meta: &fs::Metadata) -> bool {
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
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

/// List EVERY path in the head commit's recursive tree via
/// `git ls-tree -r -z --name-only` (Codex High R5 P1-6: the `.rs` filter was
/// removed). The full path set feeds the P1-6/P1-7 tree gate and the
/// reachability BFS inside the verifier, so a new `#[path = "preexisting.inc"]
/// mod x;` activating an unchanged non-`.rs` file is visible. Rust AST parsing
/// remains `.rs`-only inside the verifier.
fn head_tree_all_paths(
    git_bin: &Path,
    repo: &str,
    head_commit: &str,
) -> Result<Vec<String>, String> {
    let bytes = run_git_bytes(
        git_bin,
        repo,
        &["ls-tree", "-r", "-z", "--name-only", head_commit],
    )?;
    parse_ls_tree_name_only_z(&bytes)
}

/// Load every `Cargo.toml` blob in the head commit's recursive tree
/// (repository root manifest plus every workspace member manifest). The blobs
/// feed [`extract_cargo_target_roots`] so explicit `[lib].path` and
/// `[[bin]]`/`[[test]]`/`[[example]]`/`[[bench]]` targets participate in
/// module resolution (R4 P1-3).
fn head_manifest_blobs(
    git_bin: &Path,
    repo: &str,
    head_commit: &str,
) -> Result<Vec<(String, String)>, String> {
    let bytes = run_git_bytes(
        git_bin,
        repo,
        &["ls-tree", "-r", "-z", "--name-only", head_commit],
    )?;
    let paths = parse_ls_tree_name_only_z(&bytes)?;
    let mut blobs = Vec::new();
    for path in paths {
        if !path.ends_with("Cargo.toml") {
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

    // Codex High R5 P1-1: resolve the git executable through the trust-boundary
    // rules BEFORE any git invocation; a missing/decoy git is exit 2.
    let git_bin = match resolve_trusted_git(Path::new(repo)) {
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

        // Candidate 3: executable outside the repo -> accepted as the
        // LEXICAL candidate path.
        let outside = make_executable(&tmp.path().join("trusted-bin/git"));

        let resolved = resolve_trusted_git_from(
            &repo,
            vec![non_exec.clone(), inside_repo, outside.clone()].into_iter(),
        )
        .expect("an outside executable git candidate must win");
        assert_eq!(resolved, outside);

        // A symlink candidate pointing at an executable outside the repo is
        // accepted (target exec bit + containment validated via canonicalize)
        // and the lexical symlink path is returned.
        let real_target = make_executable(&tmp.path().join("real-git"));
        let link = tmp.path().join("link-git");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real_target, &link).expect("symlink git candidate");
        let resolved_link = resolve_trusted_git_from(&repo, vec![link.clone()].into_iter())
            .expect("symlink to a trusted executable must be accepted");
        assert_eq!(resolved_link, link);

        // Every candidate invalid (missing, non-exec, directory) -> the fixed
        // startup error that the CLI maps to exit 2.
        let missing = tmp.path().join("nope/git");
        let dir_candidate = tmp.path().join("a-directory");
        fs::create_dir_all(&dir_candidate).expect("dir candidate");
        let err =
            resolve_trusted_git_from(&repo, vec![missing, non_exec, dir_candidate].into_iter())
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

        let git_bin = resolve_trusted_git(&repo).expect("the host provides a trusted git");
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
