//! One gate run in its private directory ([`run_once`]).

use super::NO_ROOM_EXIT;
use super::decision::decide;
use super::env::env_value;
use super::facts::{no_room, seen_base_check};
use super::failure::{GateFailure, Verdict, failed};
use super::policy::{GateHost, GateRequest};
use super::private_dir::PrivateDirectory;
use super::room::DEFAULT_MIN_FREE_GB;
use super::runner::{adopt_gate, run_gate};
use super::shortfall::Shortfall;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub(super) fn run_once(
    host: &GateHost<'_>,
    req: &GateRequest<'_>,
    env: &[(String, String)],
    limit: Duration,
    adopted: Option<PathBuf>,
    seen: &mut Option<String>,
) -> Result<Verdict, GateFailure> {
    let floor = env_value(env, "SPAWN_GATE_MIN_FREE_GB")
        .map_or(Some(DEFAULT_MIN_FREE_GB), |text| text.parse::<u64>().ok());
    // The gate's own TMPDIR, as gate.sh reads it.
    let tmpdir = PathBuf::from(env_value(env, "TMPDIR").unwrap_or("/tmp"));
    let short = |path: &Path, log: &str, why: &str| -> Option<GateFailure> {
        let min_gb = floor?;
        let free = (host.free_kb)(path)?;
        (free < min_gb.saturating_mul(1_048_576)).then(|| GateFailure::NoRoom {
            short: Shortfall::Disk {
                free_kb: free,
                min_gb,
                tmpdir: path.display().to_string(),
            },
            log: format!(
                "{log}! integrate: {why}; measured {free} KiB free in {}, under \
                 SPAWN_GATE_MIN_FREE_GB={min_gb}\n",
                path.display()
            ),
        })
    };
    let adopting = adopted.is_some();
    let directory = match adopted.map_or_else(
        || PrivateDirectory::create_in(host.parent),
        |path| Ok(PrivateDirectory::adopt(path)),
    ) {
        Ok(directory) => directory,
        Err(error) => {
            return Err(short(
                host.parent,
                "",
                &format!("cannot create the gate's private directory: {error}"),
            )
            .unwrap_or_else(|| failed(&error)));
        }
    };
    let verdict_path = directory.path().join("verdict");
    let mut command = Command::new("sh");
    command
        .arg(req.gate)
        .arg(req.repo)
        .arg(req.base)
        .arg(req.candidate)
        .arg(req.scenarios);
    if let Some(scenario) = req.scenario {
        command.arg(scenario);
    }
    let mut gate_env = env.to_vec();
    gate_env.push((
        "SPAWN_GATE_VERDICT".to_string(),
        verdict_path.to_string_lossy().into_owned(),
    ));
    let run = if adopting {
        adopt_gate(directory.path())
    } else {
        run_gate(&command, &gate_env, limit, directory.path())
    };
    // The base check is read before anything else of the run, so a gate the
    // wall clock killed (a timeout) still says main passed it.
    let base_check = std::fs::read_to_string(&verdict_path)
        .ok()
        .as_deref()
        .and_then(seen_base_check);
    if base_check.is_some() {
        *seen = base_check;
    }
    let run = match run {
        Ok(run) => run,
        Err(GateFailure::Failed(error)) => {
            return Err(short(
                host.parent,
                "",
                &format!("cannot run the gate in its private directory: {error}"),
            )
            .unwrap_or(GateFailure::Failed(error)));
        }
        Err(other) => return Err(other),
    };
    let verdict = std::fs::read_to_string(&verdict_path).ok();
    match decide(&run, verdict.as_deref()) {
        // Exit 5 with no readable fact: the gate said "no room" but could
        // not write it down. It also prints the fact, so read that before
        // measuring: a slot wait keeps its own shape instead of passing for
        // a disk shortfall, and one no disk measure could confirm.
        Err(GateFailure::Aborted { reason, log }) if run.status.code() == Some(NO_ROOM_EXIT) => {
            if let Some(fact) = run
                .stdout
                .lines()
                .rev()
                .find(|line| !line.trim().is_empty())
                .and_then(no_room)
            {
                return Err(GateFailure::NoRoom { short: fact, log });
            }
            Err(short(
                &tmpdir,
                &log,
                "the gate exited 5 with no readable no-room fact",
            )
            .unwrap_or(GateFailure::Aborted { reason, log }))
        }
        other => other,
    }
}
