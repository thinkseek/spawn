//! CLI entrypoint for `spawn-check` (`#385`).

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use spawn_check::{
    Diagnostic, Severity, audit_cargo_manifest, audit_core_purity, audit_crate_lint_attrs,
    audit_rust_tests, audit_rust_tests_in_ranges, verify_pure_move,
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
        "Usage:\n  spawn-check audit-tests [--touched <s-e,s-e>] <file.rs>...\n  spawn-check audit-lints <file.rs>...\n  spawn-check audit-core <spawn-core-src-dir>...\n  spawn-check audit-manifests <Cargo.toml>...\n  spawn-check move-check [-C <repo>] [--allow <path>]... <base> <head> <source>"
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
    if args.is_empty() {
        eprintln!("missing <file.rs>...");
        return ExitCode::from(2);
    }
    let mut failed = false;
    for path in args {
        let Ok(src) = fs::read_to_string(path) else {
            eprintln!("cannot read {path}");
            return ExitCode::from(2);
        };
        let is_root = path.ends_with("/src/lib.rs")
            || path.ends_with("/src/main.rs")
            || path == "src/lib.rs"
            || path == "src/main.rs";
        if print_diagnostics(&audit_crate_lint_attrs(path, &src, is_root)) {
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
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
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

    let Ok(changed_out) = run_git(repo, &["diff", "--name-only", "-z", base, head]) else {
        return ExitCode::from(2);
    };
    let Ok(added_out) = run_git(
        repo,
        &["diff", "--name-only", "--diff-filter=A", "-z", base, head],
    ) else {
        return ExitCode::from(2);
    };
    let added_set: Vec<&str> = added_out
        .split('\0')
        .filter(|s| {
            !s.is_empty()
                && Path::new(s)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("rs"))
        })
        .collect();
    for changed in changed_out.split('\0').filter(|s| !s.is_empty()) {
        if changed != source
            && !added_set.contains(&changed)
            && !allowed.iter().any(|a| a == changed)
        {
            println!(
                "move-check: FAIL {changed}: only {source}, new .rs files, and --allow paths may change"
            );
            return ExitCode::from(1);
        }
    }

    let base_ref = format!("{base}:{source}");
    let head_ref = format!("{head}:{source}");
    let Ok(base_src) = run_git(repo, &["show", &base_ref]) else {
        return ExitCode::from(2);
    };
    let Ok(head_src) = run_git(repo, &["show", &head_ref]) else {
        return ExitCode::from(2);
    };
    let mut added_contents = Vec::new();
    for path in &added_set {
        let obj = format!("{head}:{path}");
        let Ok(body) = run_git(repo, &["show", &obj]) else {
            return ExitCode::from(2);
        };
        added_contents.push((*path, body));
    }
    let added_refs: Vec<(&str, &str)> = added_contents
        .iter()
        .map(|(p, b)| (*p, b.as_str()))
        .collect();

    let report = verify_pure_move(&base_src, &head_src, &added_refs);
    for flag in &report.flags {
        println!("move-check: look: {}: {}", flag.location, flag.message);
    }
    if report.ok {
        println!(
            "move-check: pass: {} tokens moved from {} into {} new file(s)",
            report.moved_items,
            source,
            added_refs.len()
        );
        ExitCode::SUCCESS
    } else {
        for v in &report.violations {
            println!("move-check: FAIL {}: {}", v.location, v.message);
        }
        ExitCode::from(1)
    }
}
