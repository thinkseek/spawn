//! The gate's runner ([`RUNNER`]): the gate's outcome is files, not pipes.

use super::bounded::{Run, run_bounded};
use super::failure::{GateFailure, failed};
use super::unit::{UnitRun, run_unit, wait_unit};
use std::fmt::Write as _;
use std::path::Path;
use std::process::{Command, ExitStatus};
use std::time::Duration;

/// The gate's runner (gate v2 step 2, design-gate-survives-restart.md D2):
/// it runs the gate with the environment in `<dir>/env` (read, then
/// removed: never on a command line), the gate's stdout and stderr into
/// `<dir>/stdout` and `<dir>/stderr`, and when the gate exits it writes its
/// status to `<dir>/status`, whole or not at all. So a gate's outcome is
/// files, which whoever reaps it reads, not pipes that only the process that
/// started it holds. Written by the integrator into the judging's directory:
/// never candidate code.
const RUNNER: &str = r#"# spawn's gate runner: <dir> <program> [<argument> ...]
# Its own names begin spawn_runner_, which no environment name may (env_file).
spawn_runner_dir=$1
shift
set -a
. "$spawn_runner_dir/env"
set +a
rm -f -- "$spawn_runner_dir/env"
spawn_runner_status=0
"$@" </dev/null >"$spawn_runner_dir/stdout" 2>"$spawn_runner_dir/stderr" || spawn_runner_status=$?
printf '%s\n' "$spawn_runner_status" >"$spawn_runner_dir/status.tmp" &&
    mv -f -- "$spawn_runner_dir/status.tmp" "$spawn_runner_dir/status"
"#;

/// `env` as a file the runner sources: `NAME='value'` a line, a quote in a
/// value as `'\''`. A name that is no shell name is refused, and so is one
/// of the runner's own (`spawn_runner_…`), which the file would overwrite.
fn env_file(env: &[(String, String)]) -> Result<String, String> {
    let mut text = String::new();
    for (name, value) in env {
        let shell_name = name
            .chars()
            .next()
            .is_some_and(|first| first == '_' || first.is_ascii_alphabetic())
            && name.chars().all(|c| c == '_' || c.is_ascii_alphanumeric());
        if !shell_name {
            return Err(format!(
                "the gate's environment names {name:?}, no shell name"
            ));
        }
        if name.starts_with("spawn_runner_") {
            return Err(format!(
                "the gate's environment names {name:?}, one of the runner's own names"
            ));
        }
        let _ = writeln!(text, "{name}='{}'", value.replace('\'', "'\\''"));
    }
    Ok(text)
}

/// The gate's status as the runner wrote it: an exit code, or 128 + N for a
/// gate a signal N ended (the shell's `$?`; the gate itself exits 0 to 7).
pub(super) fn status_from(text: &str) -> Option<ExitStatus> {
    use std::os::unix::process::ExitStatusExt as _;
    let code: i32 = text.trim().parse().ok()?;
    Some(match code {
        0..=128 => ExitStatus::from_raw(code << 8),
        129..=192 => ExitStatus::from_raw(code - 128),
        _ => return None,
    })
}

/// Run the gate (`command`'s program and arguments) through [`RUNNER`] in
/// `directory`, a child of this process in its own group, bounded by
/// `limit` and this thread's stop as [`run_bounded`] is; its outcome is read
/// from the files the runner wrote. A runner that wrote no status (it was
/// killed, or could not run the gate) is the runner's failure: its own
/// status and output, an abort.
pub(super) fn run_gate(
    command: &Command,
    env: &[(String, String)],
    limit: Duration,
    directory: &Path,
) -> Result<Run, GateFailure> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let write = |name: &str, text: &str| -> Result<(), GateFailure> {
        use std::io::Write as _;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(directory.join(name))
            .and_then(|mut file| file.write_all(text.as_bytes()))
            .map_err(|error| failed(&error))
    };
    write(
        "env",
        &env_file(env).map_err(|reason| GateFailure::Aborted {
            reason,
            log: String::new(),
        })?,
    )?;
    write("run.sh", RUNNER)?;
    let own = directory.join("runner");
    std::fs::create_dir(&own).map_err(|error| failed(&error))?;
    let mut runner = Command::new("/bin/sh");
    runner
        .arg(directory.join("run.sh"))
        .arg(directory)
        .arg(command.get_program())
        .args(command.get_args())
        .env_clear();
    // In a unit of its own when the judging runs gates that way (gate v2
    // step 2: a restart of the integrator no longer reaches it), else this
    // process's child as before.
    let ran = if crate::integrate::judging::units() {
        run_unit(&runner, limit, directory)?
    } else {
        run_bounded(runner, limit, &own)?
    };
    Ok(outcome(directory, &ran))
}

/// The gate's run as its runner left it in `directory`: its status, stdout
/// and stderr; with no status, the runner's (`ran`) and a line saying so.
fn outcome(directory: &Path, ran: &Run) -> Run {
    let status = std::fs::read_to_string(directory.join("status"))
        .ok()
        .as_deref()
        .and_then(status_from);
    let read = |name: &str| std::fs::read_to_string(directory.join(name)).unwrap_or_default();
    match status {
        Some(status) => Run {
            status,
            stdout: read("stdout"),
            stderr: read("stderr"),
        },
        None => Run {
            status: ran.status,
            stdout: read("stdout"),
            stderr: format!(
                "{}{}gate runner: the gate's status was not written ({})\n",
                read("stderr"),
                ran.stderr,
                ran.status
            ),
        },
    }
}

/// Take over the gate an earlier integrator started in `directory` (its
/// unit, `runner.json`): wait for it as [`run_unit`] does, then read what
/// it wrote. A gate already done is read at once; a runner gone without a
/// status is abandoned ([`wait_unit`]).
pub(super) fn adopt_gate(directory: &Path) -> Result<Run, GateFailure> {
    use std::os::unix::process::ExitStatusExt as _;
    let run = UnitRun::read(directory).ok_or_else(|| {
        GateFailure::Failed(format!(
            "the adopted gate in {} names no unit",
            directory.display()
        ))
    })?;
    wait_unit(&run, directory)?;
    Ok(outcome(
        directory,
        &Run {
            status: ExitStatus::from_raw(0),
            stdout: String::new(),
            stderr: String::new(),
        },
    ))
}
