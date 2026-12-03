//! CLI entrypoint for `spawn-dsl` (`FoldSpec`, `GateSpec`, and Pipeline DSL
//! compiler & zero-drift checker).

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use spawn_dsl::fold::compile_fold_spec;
use spawn_dsl::gate_spec::compile_gate_spec;
use spawn_dsl::pipeline::compile_pipeline;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || matches!(args[0].as_str(), "--help" | "-h") {
        print_usage();
        return ExitCode::SUCCESS;
    }

    match (
        args.first().map(String::as_str),
        args.get(1).map(String::as_str),
    ) {
        (Some("fold"), Some("compile")) => run_fold(&args[2..], false),
        (Some("fold"), Some("check")) => run_fold(&args[2..], true),
        (Some("gate"), Some("compile")) => run_gate(&args[2..], false),
        (Some("gate"), Some("check")) => run_gate(&args[2..], true),
        (Some("pipeline"), Some("compile")) => run_pipeline(&args[2..], false),
        (Some("pipeline"), Some("check")) => run_pipeline(&args[2..], true),
        _ => {
            eprintln!("spawn-dsl: unknown subcommand");
            print_usage();
            ExitCode::from(2)
        }
    }
}

fn print_usage() {
    println!(
        "\
Usage:
  spawn-dsl fold compile <spec.fold> --out-dir <dir>
  spawn-dsl fold check <spec.fold> --out-dir <dir>
  spawn-dsl gate compile <spec.gate> --out-dir <dir>
  spawn-dsl gate check <spec.gate> --out-dir <dir>
  spawn-dsl pipeline compile <spec.pipeline> --out-dir <dir>
  spawn-dsl pipeline check <spec.pipeline> --out-dir <dir>"
    );
}

fn parse_spec_and_outdir(args: &[String]) -> Result<(PathBuf, PathBuf), String> {
    let mut spec_path: Option<PathBuf> = None;
    let mut out_dir: Option<PathBuf> = None;
    let mut idx = 0;
    while idx < args.len() {
        let arg = &args[idx];
        if arg == "--out-dir" {
            let Some(val) = args.get(idx + 1) else {
                return Err("--out-dir requires a directory path".to_string());
            };
            out_dir = Some(PathBuf::from(val));
            idx += 2;
        } else if arg.starts_with('-') {
            return Err(format!("unknown flag `{arg}`"));
        } else if spec_path.is_none() {
            spec_path = Some(PathBuf::from(arg));
            idx += 1;
        } else {
            return Err(format!("unexpected positional argument `{arg}`"));
        }
    }
    let spec = spec_path.ok_or_else(|| "missing spec path".to_string())?;
    let out = out_dir.ok_or_else(|| "missing --out-dir <dir>".to_string())?;
    Ok((spec, out))
}

fn spec_stem(path: &Path) -> Result<String, String> {
    path.file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| format!("cannot determine file stem for `{}`", path.display()))
}

fn read_spec_source(path: &Path) -> Result<String, String> {
    fs::read_to_string(path).map_err(|err| format!("failed to read `{}`: {err}", path.display()))
}

fn write_artifact(path: &Path, content: &str, executable: bool) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| format!("failed to create `{}`: {err}", parent.display()))?;
    }
    fs::write(path, content)
        .map_err(|err| format!("failed to write `{}`: {err}", path.display()))?;
    #[cfg(unix)]
    if executable {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(path)
            .map_err(|err| format!("failed to stat `{}`: {err}", path.display()))?
            .permissions();
        perms.set_mode(0o755);
        fs::set_permissions(path, perms)
            .map_err(|err| format!("failed to chmod `{}`: {err}", path.display()))?;
    }
    #[cfg(not(unix))]
    let _ = executable;
    Ok(())
}

/// Outcome of comparing one committed golden artifact against freshly
/// compiled output. `Drift` is a content/presence mismatch (exit 1, the
/// zero-drift contract); `Io` is a hard environment fault such as the golden
/// path being a directory or unreadable (exit 2, usage/I/O class).
enum ArtifactCheckFailure {
    Drift(String),
    Io(String),
}

fn check_artifact(path: &Path, expected: &str) -> Result<(), ArtifactCheckFailure> {
    let actual = match fs::read_to_string(path) {
        Ok(contents) => contents,
        // A missing golden is the canonical drift condition (fail closed,
        // exit 1): the committed artifact was never generated or was removed.
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(ArtifactCheckFailure::Drift(format!(
                "drift: missing `{}` ({err})",
                path.display()
            )));
        }
        // Any other read failure (IsADirectory, PermissionDenied, ...) is a
        // hard I/O/environment fault, not a drift verdict -> exit 2.
        Err(err) => {
            return Err(ArtifactCheckFailure::Io(format!(
                "failed to read golden artifact `{}`: {err}",
                path.display()
            )));
        }
    };
    if actual != expected {
        return Err(ArtifactCheckFailure::Drift(format!(
            "drift: `{}` differs from compiled spec output",
            path.display()
        )));
    }
    Ok(())
}

/// Pre-PR zero-drift contract for `fold check` and `gate check`: EVERY
/// failure to read or compare a committed golden artifact — including a
/// golden path that is a directory or unreadable — is a drift-class failure
/// reported as exit `1` (`drift: missing or unreadable ...`). The
/// `NotFound`-vs-hard-I/O exit `1`/`2` split is scoped exclusively to
/// `pipeline check` (Round 4 Codex R4 P1); fold/gate keep their exact
/// historical behavior.
fn check_artifact_legacy_drift(path: &Path, expected: &str) -> Result<(), String> {
    let actual = fs::read_to_string(path)
        .map_err(|err| format!("drift: missing or unreadable `{}` ({err})", path.display()))?;
    if actual != expected {
        return Err(format!(
            "drift: `{}` differs from compiled spec output",
            path.display()
        ));
    }
    Ok(())
}

fn emit_or_check(
    artifacts: &[(PathBuf, String, bool)],
    check_only: bool,
    pipeline_hard_io_exit_2: bool,
) -> ExitCode {
    if check_only {
        for (path, expected, _) in artifacts {
            if pipeline_hard_io_exit_2 {
                match check_artifact(path, expected) {
                    Ok(()) => {}
                    Err(ArtifactCheckFailure::Drift(err)) => {
                        eprintln!("spawn-dsl: {err}");
                        return ExitCode::from(1);
                    }
                    Err(ArtifactCheckFailure::Io(err)) => {
                        eprintln!("spawn-dsl: {err}");
                        return ExitCode::from(2);
                    }
                }
            } else if let Err(err) = check_artifact_legacy_drift(path, expected) {
                eprintln!("spawn-dsl: {err}");
                return ExitCode::from(1);
            }
        }
        return ExitCode::SUCCESS;
    }

    for (path, content, executable) in artifacts {
        if let Err(err) = write_artifact(path, content, *executable) {
            eprintln!("spawn-dsl: {err}");
            return ExitCode::from(2);
        }
    }
    ExitCode::SUCCESS
}

fn run_fold(args: &[String], check_only: bool) -> ExitCode {
    let (spec_path, out_dir) = match parse_spec_and_outdir(args) {
        Ok(parsed) => parsed,
        Err(err) => {
            eprintln!("spawn-dsl fold: {err}");
            return ExitCode::from(2);
        }
    };
    let stem = match spec_stem(&spec_path) {
        Ok(stem) => stem,
        Err(err) => {
            eprintln!("spawn-dsl fold: {err}");
            return ExitCode::from(2);
        }
    };
    let src = match read_spec_source(&spec_path) {
        Ok(src) => src,
        Err(err) => {
            eprintln!("spawn-dsl fold: {err}");
            return ExitCode::from(2);
        }
    };
    let compiled = match compile_fold_spec(&src) {
        Ok(compiled) => compiled,
        Err(err) => {
            eprintln!(
                "spawn-dsl fold: compile error in `{}`: {err}",
                spec_path.display()
            );
            return ExitCode::from(1);
        }
    };
    let artifacts = [
        (out_dir.join(format!("{stem}.sql")), compiled.sql, false),
        (out_dir.join(format!("{stem}.rs")), compiled.rust, false),
        (
            out_dir.join(format!("{stem}.ts")),
            compiled.typescript,
            false,
        ),
    ];
    // FoldSpec check preserves the pre-PR all-read-errors-are-drift exit 1.
    emit_or_check(&artifacts, check_only, false)
}

fn run_gate(args: &[String], check_only: bool) -> ExitCode {
    let (spec_path, out_dir) = match parse_spec_and_outdir(args) {
        Ok(parsed) => parsed,
        Err(err) => {
            eprintln!("spawn-dsl gate: {err}");
            return ExitCode::from(2);
        }
    };
    let stem = match spec_stem(&spec_path) {
        Ok(stem) => stem,
        Err(err) => {
            eprintln!("spawn-dsl gate: {err}");
            return ExitCode::from(2);
        }
    };
    let src = match read_spec_source(&spec_path) {
        Ok(src) => src,
        Err(err) => {
            eprintln!("spawn-dsl gate: {err}");
            return ExitCode::from(2);
        }
    };
    let bundle = match compile_gate_spec(&src) {
        Ok(bundle) => bundle,
        Err(err) => {
            eprintln!(
                "spawn-dsl gate: compile error in `{}`: {err}",
                spec_path.display()
            );
            return ExitCode::from(1);
        }
    };
    let mut ir_json = match serde_json::to_string_pretty(&bundle.ir) {
        Ok(rendered) => rendered,
        Err(err) => {
            eprintln!("spawn-dsl gate: serialize IR failed: {err}");
            return ExitCode::from(2);
        }
    };
    ir_json.push('\n');
    let artifacts = [
        (out_dir.join(format!("{stem}.ir.json")), ir_json, false),
        (out_dir.join(format!("{stem}.sh")), bundle.posix_sh, true),
    ];
    // GateSpec check preserves the pre-PR all-read-errors-are-drift exit 1.
    emit_or_check(&artifacts, check_only, false)
}

fn run_pipeline(args: &[String], check_only: bool) -> ExitCode {
    let (spec_path, out_dir) = match parse_spec_and_outdir(args) {
        Ok(parsed) => parsed,
        Err(err) => {
            eprintln!("spawn-dsl pipeline: {err}");
            return ExitCode::from(2);
        }
    };
    let stem = match spec_stem(&spec_path) {
        Ok(stem) => stem,
        Err(err) => {
            eprintln!("spawn-dsl pipeline: {err}");
            return ExitCode::from(2);
        }
    };
    // Source-spec reads use the uniform usage/I/O mapping shared with
    // `fold`/`gate`: ANY read failure on the input `.pipeline` path —
    // NotFound (missing spec), IsADirectory, PermissionDenied, ... — is an
    // exit-2 usage/environment error for both `pipeline compile` and
    // `pipeline check`. A missing *golden output* during `check` is the
    // drift-class exit 1 handled by `check_artifact`.
    let src = match read_spec_source(&spec_path) {
        Ok(src) => src,
        Err(err) => {
            eprintln!("spawn-dsl pipeline: {err}");
            return ExitCode::from(2);
        }
    };
    let bundle = match compile_pipeline(&src) {
        Ok(bundle) => bundle,
        Err(err) => {
            eprintln!(
                "spawn-dsl pipeline: compile error in `{}`: {err}",
                spec_path.display()
            );
            return ExitCode::from(1);
        }
    };
    let artifacts = [(
        out_dir.join(format!("{stem}.ir.json")),
        bundle.ir_json,
        false,
    )];
    // Pipeline check is the only subcommand with the Round 3
    // NotFound(drift,1)-vs-hard-I/O(exit 2) split.
    emit_or_check(&artifacts, check_only, true)
}
