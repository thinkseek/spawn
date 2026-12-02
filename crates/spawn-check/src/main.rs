//! CLI entrypoint for `spawn-check` (`#385`).

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use spawn_check::{
    Diagnostic, ExplicitPathRole, LintAuditMode, MoveCheckReport, RawDiffRecord, Severity,
    TreeModeEntry, audit_cargo_manifest, audit_core_purity, audit_crate_lint_attrs,
    audit_rust_lints, audit_rust_tests, audit_rust_tests_in_ranges, check_explicit_path_endpoint,
    is_regular_diff_mode, parse_ls_tree_modes, parse_ls_tree_name_only_z, parse_raw_diff_z,
    tree_mode_map, verify_pure_move_with_head_tree,
};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("audit-tests") => cmd_audit_tests(&args[1..]),
        Some("audit-lints") => cmd_audit_lints(&args[1..]),
        Some("audit-core") => cmd_audit_core(&args[1..]),
        Some("audit-manifests") => cmd_audit_manifests(&args[1..]),
        Some("move-check") => cmd_move_check(&args[1..]),
        Some("--version") => {
            println!("spawn-check {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        _ => {
            print_usage();
            ExitCode::SUCCESS
        }
    }
}

fn print_usage() {
    println!(
        "Usage:\n  spawn-check audit-tests [--touched <s-e,s-e>] <file.rs>...\n  spawn-check audit-lints [--mode root|submodule] [--allow-submodule] <file.rs>...\n  spawn-check audit-core <spawn-core-src-dir>...\n  spawn-check audit-manifests <Cargo.toml>...\n  spawn-check move-check [-C <repo>] [--allow <path>]... <base> <head> <source>"
    );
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

fn collect_rust_files(path: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    if path.is_file() {
        if path.extension().is_some_and(|e| e == "rs") {
            out.push(path.to_path_buf());
        }
        return Ok(());
    }
    let entries =
        fs::read_dir(path).map_err(|err| format!("read_dir {}: {err}", path.display()))?;
    for entry in entries.flatten() {
        let p = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if p.is_dir() {
            if name_str != "tests" {
                collect_rust_files(&p, out)?;
            }
        } else if name_str.ends_with(".rs") && name_str != "tests.rs" {
            out.push(p);
        }
    }
    Ok(())
}

fn cmd_audit_core(args: &[String]) -> ExitCode {
    if args.is_empty() {
        eprintln!("missing <spawn-core-src-dir>...");
        return ExitCode::from(2);
    }
    let mut files = Vec::new();
    for raw in args {
        if let Err(err) = collect_rust_files(Path::new(raw), &mut files) {
            eprintln!("spawn-check audit-core: {err}");
            return ExitCode::from(2);
        }
    }
    files.sort();
    let mut failed = false;
    for path in files {
        let path_str = path.to_string_lossy();
        let Ok(src) = fs::read_to_string(&path) else {
            eprintln!("cannot read {path_str}");
            return ExitCode::from(2);
        };
        if print_diagnostics(&audit_core_purity(&path_str, &src)) {
            failed = true;
        }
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
        if print_diagnostics(&audit_cargo_manifest(path, &src, true)) {
            failed = true;
        }
    }
    if failed {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

fn run_git(repo: &str, git_args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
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
fn run_git_bytes(repo: &str, git_args: &[&str]) -> Result<Vec<u8>, String> {
    let out = Command::new("git")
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
fn resolve_commit(repo: &str, rev: &str) -> Result<String, String> {
    let spec = format!("{rev}^{{commit}}");
    let resolved = run_git(repo, &["rev-parse", "--verify", &spec])?;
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
    repo: &str,
    commit: &str,
    paths: &[String],
    endpoint: &str,
) -> Result<BTreeMap<String, String>, String> {
    let mut args: Vec<&str> = vec!["ls-tree", "-z", commit, "--"];
    let path_refs: Vec<&str> = paths.iter().map(String::as_str).collect();
    args.extend(path_refs.iter().copied());
    let out = run_git_bytes(repo, &args)?;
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
    repo: &str,
    base_commit: &str,
    head_commit: &str,
    roles: &BTreeMap<String, ExplicitPathRole>,
) -> Result<Vec<String>, String> {
    let paths: Vec<String> = roles.keys().cloned().collect();
    let base_modes = endpoint_mode_map(repo, base_commit, &paths, "base")?;
    let head_modes = endpoint_mode_map(repo, head_commit, &paths, "head")?;
    Ok(roles
        .iter()
        .filter_map(|(path, role)| {
            check_explicit_path_endpoint(path, *role, &base_modes, &head_modes)
        })
        .collect())
}

/// List every `.rs` path in the head commit's recursive tree via
/// `git ls-tree -r -z --name-only`. The full tree feeds the P1-5 ambiguity
/// check and the P1-8 reachability BFS inside the verifier.
fn head_rust_tree_paths(repo: &str, head_commit: &str) -> Result<Vec<String>, String> {
    let bytes = run_git_bytes(repo, &["ls-tree", "-r", "-z", "--name-only", head_commit])?;
    let paths = parse_ls_tree_name_only_z(&bytes)?;
    Ok(paths
        .into_iter()
        .filter(|path| {
            Path::new(path)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("rs"))
        })
        .collect())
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
    repo: &str,
    base_commit: &str,
    head_commit: &str,
    source: &str,
    added_rs: &[&str],
) -> Result<MoveSources, String> {
    let base_src = run_git(repo, &["show", &format!("{base_commit}:{source}")])?;
    let head_src = run_git(repo, &["show", &format!("{head_commit}:{source}")])?;
    let mut added_contents = Vec::with_capacity(added_rs.len());
    for path in added_rs {
        let body = run_git(repo, &["show", &format!("{head_commit}:{path}")])?;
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

    // P1-2: pin both endpoints to commit OIDs before any diff or blob access.
    let (base_commit, head_commit) = match resolve_pinned_commits(repo, base, head) {
        Ok(commits) => commits,
        Err(err) => {
            eprintln!("move-check: {err}");
            return ExitCode::from(2);
        }
    };

    let records = match fetch_raw_diff_records(repo, &base_commit, &head_commit) {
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
    match explicit_endpoint_violations(repo, &base_commit, &head_commit, &roles) {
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

    let sources = match load_move_sources(repo, &base_commit, &head_commit, source, &added_rs) {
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

    // P1-5/P1-8: the complete head Rust tree drives ambiguity detection and
    // the transitive reachability gate for added files.
    let head_rust_paths = match head_rust_tree_paths(repo, &head_commit) {
        Ok(paths) => paths,
        Err(err) => {
            eprintln!("move-check: {err}");
            return ExitCode::from(2);
        }
    };

    let report = verify_pure_move_with_head_tree(
        source,
        &sources.base_src,
        &sources.head_src,
        &added_refs,
        Some(&head_rust_paths),
    );
    emit_move_report(&report, source, added_refs.len())
}

/// P1-2: resolve both revision endpoints to pinned commit OIDs.
fn resolve_pinned_commits(repo: &str, base: &str, head: &str) -> Result<(String, String), String> {
    let base_commit = resolve_commit(repo, base)
        .map_err(|err| format!("cannot resolve base revision `{base}`: {err}"))?;
    let head_commit = resolve_commit(repo, head)
        .map_err(|err| format!("cannot resolve head revision `{head}`: {err}"))?;
    Ok((base_commit, head_commit))
}

/// Fetch `git diff --raw -z --no-renames` between pinned OIDs and parse the
/// NUL-separated raw records.
fn fetch_raw_diff_records(
    repo: &str,
    base_commit: &str,
    head_commit: &str,
) -> Result<Vec<RawDiffRecord>, String> {
    let raw_out = run_git_bytes(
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
