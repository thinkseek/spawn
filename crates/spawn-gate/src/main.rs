//! CLI entrypoint for `spawn-gate` (`#386`).

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::fs;
use std::path::Path;
use std::process::ExitCode;

use spawn_check::{Severity, audit_crate_lint_attrs, audit_rust_tests};
use spawn_gate::{BaseCacheKey, ProtectedRules, check_protected_and_build};
use spawn_sandbox::{BwrapBackend, SandboxBackend, SandboxProfile};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("check-protected") => cmd_check_protected(&args[1..]),
        Some("audit-rust") => cmd_audit_rust(&args[1..]),
        Some("cache-key") => cmd_cache_key(&args[1..]),
        Some("plan-sandbox") => cmd_plan_sandbox(&args[1..]),
        Some("--version") => {
            println!("spawn-gate {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        _ => {
            println!(
                "Usage:\n  spawn-gate check-protected <protected-file> <changed-path>...\n  spawn-gate audit-rust <file.rs>...\n  spawn-gate cache-key <base> <scenario-name> <scenario-file> [build-hook]\n  spawn-gate plan-sandbox <gate-build|gate-scenario> <workdir>"
            );
            ExitCode::SUCCESS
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
        let is_root = path.ends_with("/src/lib.rs") || path.ends_with("/src/main.rs");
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
    if args.len() < 2 {
        eprintln!("usage: spawn-gate plan-sandbox <gate-build|gate-scenario> <workdir>");
        return ExitCode::from(2);
    }
    let workdir = Path::new(&args[1]);
    let profile = match args[0].as_str() {
        "gate-build" => SandboxProfile::gate_build(
            workdir,
            Path::new("/tmp/cargo-registry"),
            Path::new("/tmp/rustup"),
            vec!["cargo".into(), "test".into(), "--workspace".into()],
        ),
        "gate-scenario" => SandboxProfile::gate_scenario(
            workdir,
            None,
            None,
            vec!["sh".into(), "rsi/scenarios/001.sh".into()],
        ),
        other => {
            eprintln!("unknown profile `{other}`");
            return ExitCode::from(2);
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
