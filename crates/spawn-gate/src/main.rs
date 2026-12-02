//! CLI entrypoint for `spawn-gate` (`#386`).

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use spawn_check::{Severity, audit_crate_lint_attrs, audit_rust_tests, audit_rust_tests_in_ranges};
use spawn_gate::{
    BaseCacheKey, ProtectedRules, StaticCheckInput, StaticCheckStage, check_protected_and_build,
    run_static_checks,
};
use spawn_sandbox::{BwrapBackend, SandboxBackend, SandboxProfile};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("static-check") => cmd_static_check(&args[1..]),
        Some("check-protected") => cmd_check_protected(&args[1..]),
        Some("check-protected-stdin") => cmd_check_protected_stdin(&args[1..]),
        Some("audit-rust") => cmd_audit_rust(&args[1..]),
        Some("audit-touched") => cmd_audit_touched(&args[1..]),
        Some("cache-key") => cmd_cache_key(&args[1..]),
        Some("plan-sandbox") => cmd_plan_sandbox(&args[1..]),
        Some("--version") => {
            println!("spawn-gate {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        _ => {
            println!(
                "Usage:\n  spawn-gate static-check [--stage all|paths|build-keys|lints-and-tests] [--changed-nul <file>] [--protected <file>] [--base-dir <dir>] [--candidate-dir <dir>] [--touched-rust <tsv>] [--reason-file <path>]\n  spawn-gate check-protected <protected-file> <changed-path>...\n  spawn-gate check-protected-stdin <protected-file>\n  spawn-gate audit-rust <file.rs>...\n  spawn-gate audit-touched <touched-tsv-file> <candidate-dir>\n  spawn-gate cache-key <base> <scenario-name> <scenario-file> [build-hook]\n  spawn-gate plan-sandbox <gate-build|gate-scenario> <workdir> <host-home> [approved-toolchain-path...]"
            );
            ExitCode::SUCCESS
        }
    }
}

struct StaticCheckCliOpts {
    stage: StaticCheckStage,
    changed_nul: Option<PathBuf>,
    protected: Option<PathBuf>,
    base_dir: Option<PathBuf>,
    candidate_dir: Option<PathBuf>,
    touched_rust: Option<PathBuf>,
    reason_file: Option<PathBuf>,
}

fn parse_static_check_args(args: &[String]) -> Result<StaticCheckCliOpts, String> {
    let mut stage = StaticCheckStage::All;
    let mut changed_nul = None;
    let mut protected = None;
    let mut base_dir = None;
    let mut candidate_dir = None;
    let mut touched_rust = None;
    let mut reason_file = None;
    let mut idx = 0usize;
    while idx < args.len() {
        let flag = args[idx].as_str();
        let val = args
            .get(idx + 1)
            .ok_or_else(|| format!("{flag} requires a value"))?;
        match flag {
            "--stage" => stage = StaticCheckStage::parse(val)?,
            "--changed-nul" => changed_nul = Some(PathBuf::from(val)),
            "--protected" => protected = Some(PathBuf::from(val)),
            "--base-dir" => base_dir = Some(PathBuf::from(val)),
            "--candidate-dir" => candidate_dir = Some(PathBuf::from(val)),
            "--touched-rust" => touched_rust = Some(PathBuf::from(val)),
            "--reason-file" => reason_file = Some(PathBuf::from(val)),
            other => return Err(format!("unknown static-check flag `{other}`")),
        }
        idx += 2;
    }
    Ok(StaticCheckCliOpts {
        stage,
        changed_nul,
        protected,
        base_dir,
        candidate_dir,
        touched_rust,
        reason_file,
    })
}

fn cmd_static_check(args: &[String]) -> ExitCode {
    let opts = match parse_static_check_args(args) {
        Ok(opts) => opts,
        Err(err) => {
            eprintln!("static-check: {err}");
            return ExitCode::from(2);
        }
    };
    let input = StaticCheckInput {
        changed_nul_path: opts.changed_nul.as_deref(),
        protected_path: opts.protected.as_deref(),
        base_dir: opts.base_dir.as_deref(),
        candidate_dir: opts.candidate_dir.as_deref(),
        touched_rust_path: opts.touched_rust.as_deref(),
    };
    match run_static_checks(opts.stage, &input) {
        Ok(None) => ExitCode::SUCCESS,
        Ok(Some(rej)) => {
            for line in &rej.stdout_lines {
                println!("{line}");
            }
            if let Some(rf) = &opts.reason_file {
                if let Err(err) = fs::write(rf, &rej.reason) {
                    eprintln!("static-check: cannot write reason file: {err}");
                    return ExitCode::from(2);
                }
            } else {
                eprintln!("{}", rej.reason);
            }
            ExitCode::from(1)
        }
        Err(err) => {
            eprintln!("static-check: {err}");
            ExitCode::from(2)
        }
    }
}

fn cmd_check_protected(args: &[String]) -> ExitCode {
    let Some((rules_path, changed)) = args.split_first() else {
        eprintln!("missing <protected-file>");
        return ExitCode::from(2);
    };
    let Ok(rules_text) = fs::read_to_string(rules_path) else {
        eprintln!("cannot read protected rules: {rules_path}");
        return ExitCode::from(1);
    };
    let rules = ProtectedRules::parse(&rules_text);
    let refs: Vec<&str> = changed.iter().map(String::as_str).collect();
    match check_protected_and_build(&rules, &refs) {
        Ok(None) => ExitCode::SUCCESS,
        Ok(Some(violation)) => {
            eprintln!("{}: {}", violation.reason, violation.paths.join(" "));
            ExitCode::from(1)
        }
        Err(err) => {
            eprintln!("{err}");
            ExitCode::from(1)
        }
    }
}

fn cmd_audit_rust(args: &[String]) -> ExitCode {
    if args.is_empty() {
        eprintln!("missing <file.rs>...");
        return ExitCode::from(2);
    }
    let mut any_error = false;
    for path in args {
        let Ok(src) = fs::read_to_string(path) else {
            eprintln!("cannot read {path}");
            return ExitCode::from(2);
        };
        // A crate root is exactly `src/lib.rs` or `src/main.rs`; match the
        // path components rather than a suffix so `foo/src/lib.rs.bak` or
        // `not-src/lib.rs` cannot be mistaken for a root.
        let root_path = Path::new(path);
        let is_root = root_path
            .file_name()
            .is_some_and(|name| name == "lib.rs" || name == "main.rs")
            && root_path
                .parent()
                .is_some_and(|parent| parent.file_name().is_some_and(|dir| dir == "src"));
        for diag in audit_rust_tests(path, &src)
            .into_iter()
            .chain(audit_crate_lint_attrs(path, &src, is_root))
        {
            eprintln!(
                "{path}:{}:{}: {:?}: {}",
                diag.line, diag.column, diag.kind, diag.message
            );
            if diag.severity == Severity::Error {
                any_error = true;
            }
        }
    }
    if any_error {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

fn cmd_cache_key(args: &[String]) -> ExitCode {
    if args.len() < 3 {
        eprintln!(
            "usage: spawn-gate cache-key <base> <scenario-name> <scenario-file> [build-hook]"
        );
        return ExitCode::from(2);
    }
    let scenario_bytes = match fs::read(&args[2]) {
        Ok(bytes) => bytes,
        Err(err) => {
            eprintln!("read {}: {err}", args[2]);
            return ExitCode::from(2);
        }
    };
    let hook_bytes = match args.get(3) {
        Some(path) => fs::read(path).unwrap_or_default(),
        None => Vec::new(),
    };
    let key = BaseCacheKey::compute(
        &args[0],
        &args[1],
        &scenario_bytes,
        &hook_bytes,
        env!("CARGO_PKG_VERSION"),
    );
    println!("{}", key.as_str());
    ExitCode::SUCCESS
}

fn cmd_plan_sandbox(args: &[String]) -> ExitCode {
    if args.len() < 3 {
        eprintln!(
            "usage: spawn-gate plan-sandbox <gate-build|gate-scenario> <workdir> <host-home> [approved-toolchain-path...]"
        );
        return ExitCode::from(2);
    }
    let workdir = PathBuf::from(&args[1]);
    let host_home = PathBuf::from(&args[2]);
    let approved_toolchain_paths: Vec<PathBuf> = args[3..].iter().map(PathBuf::from).collect();
    let profile = match args[0].as_str() {
        "gate-build" => SandboxProfile::gate_build(
            &workdir,
            &host_home,
            &approved_toolchain_paths,
            Path::new("/tmp/cargo-registry"),
            Path::new("/tmp/rustup"),
            vec![
                "cargo".to_string(),
                "test".to_string(),
                "--workspace".to_string(),
            ],
        ),
        "gate-scenario" => SandboxProfile::gate_scenario(
            &workdir,
            &host_home,
            &approved_toolchain_paths,
            None,
            None,
            vec!["sh".to_string(), "rsi/scenarios/001.sh".to_string()],
        ),
        other => {
            eprintln!("unknown profile `{other}`");
            return ExitCode::from(2);
        }
    };
    let profile = match profile {
        Ok(profile) => profile,
        Err(err) => {
            eprintln!("sandbox profile error: {err}");
            return ExitCode::from(1);
        }
    };
    match BwrapBackend::default().plan(&profile) {
        Ok(plan) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&plan).unwrap_or_default()
            );
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("sandbox plan error: {err}");
            ExitCode::from(1)
        }
    }
}

fn cmd_check_protected_stdin(args: &[String]) -> ExitCode {
    let Some(rules_path) = args.first() else {
        eprintln!("missing <protected-file>");
        return ExitCode::from(2);
    };
    let Ok(rules_text) = fs::read_to_string(rules_path) else {
        eprintln!("cannot read protected rules: {rules_path}");
        return ExitCode::from(1);
    };
    let mut stdin_buf = String::new();
    if let Err(err) = std::io::stdin().read_to_string(&mut stdin_buf) {
        eprintln!("stdin read failed: {err}");
        return ExitCode::from(2);
    }
    let rules = ProtectedRules::parse(&rules_text);
    let paths: Vec<&str> = stdin_buf.lines().filter(|l| !l.is_empty()).collect();
    match check_protected_and_build(&rules, &paths) {
        Ok(None) => ExitCode::SUCCESS,
        Ok(Some(violation)) => {
            eprintln!("{}: {}", violation.reason, violation.paths.join(" "));
            ExitCode::from(1)
        }
        Err(err) => {
            eprintln!("{err}");
            ExitCode::from(1)
        }
    }
}

fn cmd_audit_touched(args: &[String]) -> ExitCode {
    if args.len() < 2 {
        eprintln!("usage: spawn-gate audit-touched <touched-tsv-file> <candidate-dir>");
        return ExitCode::from(2);
    }
    let Ok(tsv) = fs::read_to_string(&args[0]) else {
        eprintln!("cannot read touched-rust TSV: {}", args[0]);
        return ExitCode::from(2);
    };
    let candidate_root = Path::new(&args[1]);
    let mut any_error = false;
    for raw_line in tsv.lines().filter(|l| !l.trim().is_empty()) {
        let Some((rel_path, ranges_str)) = raw_line.split_once('\t') else {
            continue;
        };
        let full_path = candidate_root.join(rel_path);
        let Ok(source) = fs::read_to_string(&full_path) else {
            continue;
        };
        let mut ranges = Vec::new();
        for tok in ranges_str.split_whitespace() {
            if let Some((s, e)) = tok.split_once('-')
                && let (Ok(start), Ok(end)) = (s.parse::<usize>(), e.parse::<usize>())
            {
                ranges.push((start, end));
            }
        }
        for diag in audit_rust_tests_in_ranges(rel_path, &source, &ranges) {
            eprintln!("{}:{}: {}", diag.path, diag.line, diag.message);
            if diag.severity == Severity::Error {
                any_error = true;
            }
        }
    }
    if any_error {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}
