//! Gate execution (`scripts/rsi/gate.sh`), verdict parsing, host-room/load checks, and systemd unit runner.

mod decision;
mod room;
mod runner;
#[cfg(test)]
mod tests;

#[cfg(test)]
use self::decision as disagree;
#[cfg(test)]
use self::decision as failing;
#[cfg(test)]
use self::decision as failure;
#[cfg(test)]
use self::decision as shortfall;
#[cfg(test)]
use self::room as cpu;
#[cfg(test)]
use self::room as env;
#[cfg(test)]
use self::room as pg_url;
#[cfg(test)]
use self::room as policy;
#[cfg(test)]
use self::runner as bounded;
#[cfg(test)]
use self::runner as control;
#[cfg(test)]
use self::runner as entry;
#[cfg(test)]
use self::runner as private_dir;
#[cfg(test)]
use self::runner as unit;

#[cfg(test)]
pub(crate) use decision::SandboxTree;
pub(crate) use decision::{
    FACT_VERSION, GateFailure, SANDBOX_NEVER_STARTED, Shortfall, TEST_SERVER_NEVER_STARTED,
    VALIDATOR_DEFECT, Verdict, decide, is_check_name, is_offline_registry_gap_failure,
    is_offline_registry_gap_reason, missing_script, scenario_names, seen_base_check, spoken_ms,
};
pub(crate) use room::{
    Cpu, GATE_ENV, GATE_ENV_FILE, GateRequest, Room, RoomFailure, gate_env, on_shared_server,
    withhold_owners_cluster, write_gate_env,
};
pub(crate) use runner::{
    ABANDONED, Halt, Run, STOPPED, UnitRun, halt_with, judge, stop_unit, stop_with,
    units_available, validate_revision,
};

pub(crate) const NO_ROOM_EXIT: i32 = 5;
pub(crate) const HOST_FAULT_EXIT: i32 = 6;
pub(crate) const BASE_DISAGREES_EXIT: i32 = 4;
