//! Running the gate (`scripts/rsi/gate.sh`, docs/fleet-architecture.md
//! §10.2): one black-box judge for every landing, with a wall clock.
//!
//! The verdict is the file the gate writes at `SPAWN_GATE_VERDICT`, in a
//! private directory this process creates and the gate's sandbox hides, and
//! it counts only when the gate exits 0. Stdout is the record, not the
//! verdict: candidate code once wrote an accepted line to the gate's stdout
//! through /proc and killed the gate. A gate that exits non-zero, or dies
//! of a signal, is an abort whatever it printed, with one exception: exit
//! [`NO_ROOM_EXIT`] *and* a no-room fact in the verdict file means the host
//! was short of room ([`GateFailure::NoRoom`]): TMPDIR under the floor
//! (`{"no_room":true,"free_kb":n,"min_gb":n,"tmpdir":"…"}`, written before
//! any candidate code runs, scripts/disk.sh `gate_room`), or a scenario run
//! that gave up waiting for one of the host's scenario slots
//! (`{"no_room":true,"check":"host scenario slot","waited_ms":n,"budget":n}`,
//! scripts/rsi/gate.sh "Host scenario slots"). `Shortfall` names the check,
//! its measure and its threshold for either.
//!
//! A TMPDIR with no room at all may leave no fact in the file: the gate
//! cannot write it, or this process cannot create its private directory.
//! The gate prints the fact as well, so the last JSON line of stdout is read
//! first (a slot wait keeps its own shape); failing that, this process
//! measures the free space itself ([`judge`]'s `free_kb`, `df` in
//! production): of the directory it could not create in, or of the gate's
//! TMPDIR after an exit [`NO_ROOM_EXIT`] with no readable fact. It records
//! [`GateFailure::NoRoom`] with its own measurement only when that is under
//! the floor (SPAWN_GATE_MIN_FREE_GB, default 10). Otherwise the run is an
//! abort, as is a fact with any other exit status.
//!
//! **A host fault is no verdict either.** Exit [`HOST_FAULT_EXIT`] *and* a
//! host-fault fact in the verdict file (`{"host_fault":true,"scenario",
//! "on","runs","reason"}`) means the gate found a scenario failing where the
//! candidate is not to blame ([`GateFailure::HostFault`]): a scenario's
//! harness error on the base, before any candidate code ran (`on` `base`),
//! or a check that failed twice on the candidate and once on the base (`on`
//! `candidate and base`). The integrator records `host_fault`, retried after
//! a backoff and counted toward no halt. The fact counts only from the
//! verdict file the sandbox never sees, and only with that exit; exit 6
//! without it is an abort.
//!
//! **A scenario the host cannot judge is no verdict either.** A scenario may
//! need something the sandbox never has (029 needs a systemd user manager),
//! and says so by exiting [`HOST_FAULT_EXIT`] with its own fact
//! (`{"cannot_judge":true,"scenario","runs"}`): the same exit, and the fact's
//! key says which it is ([`GateFailure::CannotJudge`]). The integrator
//! records `host_fault` with the evidence `cannot_judge`: never a rejection,
//! never an abort, counted toward no halt, and the objective is judged
//! outside the gate, by the owner. Exit 6 with neither fact is an abort.
//!
//! **The host's room is measured before a gate, not learned from its
//! crash.** Before it starts a gate, the integrator checks the host
//! ([`Room::check`]), in this order, stopping at the first that falls short:
//! free disk in the gate's TMPDIR against SPAWN_GATE_MIN_FREE_GB (the
//! floor `scripts/disk.sh` reads too), `MemAvailable` against
//! SPAWN_GATE_MIN_FREE_MEMORY_MB (default 2048 MiB), and, when
//! SPAWN_TEST_DATABASE_URL is set (and the mission's gate gets it: not one
//! marked `no-test-database`), the test database: a connection, then a
//! forced parallel query, each within 10 s, so a server without the shared
//! memory a parallel query needs (/dev/shm in a container) is found before
//! the workspace tests are. A check that falls short ([`Shortfall`]) means
//! the gate does not run; the integrator records `no_room` with the check,
//! its measure and its threshold, which is no verdict on the work. A gate
//! that ran 25 minutes into a crashed test database is never needed to
//! learn the host had no room. A threshold of 0 disables its check. The
//! gate's own exit 5 above stays: a TMPDIR that fills between the check and
//! the gate's start is still found.
//!
//! **A base that disagrees with itself is the host's, not a verdict.** The
//! gate judges every objective scenario on the base before any candidate
//! code runs, and an unsolved result needs two runs that agree. A first run
//! that exits 1 and a second that exits 0 is no verdict on the candidate: no
//! candidate code has run yet, and the base is code that already landed. The
//! gate says so itself, and exits [`BASE_DISAGREES_EXIT`] with its own pair
//! of lines at the end of stdout (`| <name> exited 1, then 0 on the base: a
//! harness error, not a verdict; the gate aborts`, then `| stage gate aborted
//! <ms>ms base: <name> again (unsolved needs two runs that agree)`), its own
//! trailing lines last when it printed them (its `| base runs:` phase line
//! and its `| gate time:` line) and nothing else. That pair, with exit
//! 4, is [`GateFailure::BaseDisagrees`]: the integrator records it
//! `host_fault` (objective 020's verdict) with the evidence `base_disagrees`,
//! never a count toward a halt. Every other harness error on the base (a
//! first run that exits 2, `1, then 2`, `1, then 3`, a missing line, the
//! pair with any other exit) stays an abort.
//!
//! The gate runs with a cleared environment: [`GATE_ENV`] and nothing else.
//! The integrator's own database URL never reaches candidate code.

mod bounded;
mod control;
mod cpu;
mod decision;
mod disagree;
mod entry;
mod env;
mod facts;
mod failing;
mod failure;
mod load;
mod names;
mod once;
mod pg_url;
mod policy;
mod private_dir;
mod room;
mod runner;
mod shortfall;
mod unit;

#[cfg(test)]
mod tests;

pub(crate) use bounded::Run;
pub(crate) use control::{Halt, STOPPED, halt_with, stop_with};
pub(crate) use cpu::{Cpu, on_shared_server};
pub(crate) use decision::{FACT_VERSION, decide};
pub(crate) use entry::{judge, judge_seeing_base_check, validate_revision};
pub(crate) use env::{
    GATE_ENV, GATE_ENV_FILE, GateModeGuard, gate_env, withhold_owners_cluster, write_gate_env,
    write_gate_mode,
};
pub(crate) use facts::{
    SANDBOX_NEVER_STARTED, TEST_SERVER_NEVER_STARTED, VALIDATOR_DEFECT, seen_base_check,
};
#[cfg(test)]
pub(crate) use failure::SandboxTree;
pub(crate) use failure::{GateFailure, Verdict};
pub(crate) use names::scenario_names;
pub(crate) use room::Room;
pub(crate) use shortfall::{RoomFailure, Shortfall, spoken_ms};
pub(crate) use unit::{ABANDONED, UnitRun, stop_unit, units_available};

/// The gate's exit status when TMPDIR has no room to judge now
/// (scripts/rsi/gate.sh). It counts only with the no-room fact in the
/// verdict file.
pub(crate) const NO_ROOM_EXIT: i32 = 5;

/// The gate's exit status when it found a host or harness fault instead of
/// a verdict (scripts/rsi/gate.sh `host_fault`). It counts only with the
/// host-fault fact in the verdict file.
pub(crate) const HOST_FAULT_EXIT: i32 = 6;

/// The gate's exit status when a scenario's two base runs disagreed
/// (scripts/rsi/gate.sh: the first exited 1, the second did not exit 1). It
/// counts only with the gate's own pair of lines at the end of its stdout
/// ([`base_disagrees`](disagree::base_disagrees)); with any other output it is an abort.
pub(crate) const BASE_DISAGREES_EXIT: i32 = 4;
