//! A command run with a wall clock, its output in files ([`run_bounded`]).

use super::control::{STOPPED, halt_child, kill_group, park_for_good, stopped, this_halt};
use super::failure::{GateFailure, failed};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// A finished command.
#[derive(Debug)]
pub(crate) struct Run {
    pub(crate) status: ExitStatus,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
}

/// Run a command with a wall clock and no stdin, its stdout and stderr in
/// files in `directory`.
///
/// The child writes to files, not to pipes: a pipe that fills up would block
/// the child while this loop waits for it to exit. The child leads its own
/// process group, and the whole group is killed when the gate ends or times
/// out, so nothing the candidate started outlives the verdict (the gate's
/// sandbox also dies with its parent).
pub(crate) fn run_bounded(
    mut command: Command,
    limit: Duration,
    directory: &Path,
) -> Result<Run, GateFailure> {
    use std::os::unix::process::CommandExt as _;

    let halt = this_halt();
    if halt.as_ref().is_some_and(|halt| halt.halted()) {
        park_for_good();
    }
    if stopped() {
        return Err(GateFailure::Aborted {
            reason: STOPPED.to_string(),
            log: String::new(),
        });
    }
    let out_path = directory.join("stdout");
    let err_path = directory.join("stderr");
    let stdout = std::fs::File::create(&out_path).map_err(|error| failed(&error))?;
    let stderr = std::fs::File::create(&err_path).map_err(|error| failed(&error))?;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr)
        .process_group(0)
        .spawn()
        .map_err(|error| failed(&error))?;
    let group = child.id();
    let kill_group = || kill_group(group);
    // A halt that came before the group was noted kills it here; one that
    // comes after kills it itself ([`Halt::halt`]).
    if halt.as_ref().is_some_and(|halt| halt.note(Some(group))) {
        halt_child(&mut child, group);
    }
    let deadline = Instant::now() + limit;
    let status = loop {
        match child.try_wait() {
            // Halted: whether the gate still ran or the kill just ended
            // it, nothing of it is returned.
            Ok(_) if halt.as_ref().is_some_and(|halt| halt.halted()) => {
                halt_child(&mut child, group);
            }
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => {
                kill_group();
                let _ = child.kill();
                let _ = child.wait();
                if let Some(halt) = &halt {
                    halt.note(None);
                }
                return Err(GateFailure::Timeout);
            }
            Ok(None) if stopped() => {
                kill_group();
                let _ = child.kill();
                let _ = child.wait();
                if let Some(halt) = &halt {
                    halt.note(None);
                }
                return Err(GateFailure::Aborted {
                    reason: STOPPED.to_string(),
                    log: std::fs::read_to_string(&out_path).unwrap_or_default(),
                });
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(200)),
            Err(error) => {
                kill_group();
                if let Some(halt) = &halt {
                    halt.note(None);
                }
                return Err(failed(&error));
            }
        }
    };
    kill_group();
    if let Some(halt) = &halt
        && halt.note(None)
    {
        park_for_good();
    }
    Ok(Run {
        status,
        stdout: std::fs::read_to_string(&out_path).unwrap_or_default(),
        stderr: std::fs::read_to_string(&err_path).unwrap_or_default(),
    })
}
