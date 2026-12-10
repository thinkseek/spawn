#![cfg(test)]
#![allow(clippy::disallowed_methods)]

use super::bounded::{Run, run_bounded};
use super::control::{Halt, STOPPED, halt_with, stop_with};
use super::cpu::{
    Cpu, host_cores, load_domain_cores, on_shared_server, parse_loadavg, parse_online_cpus,
};
use super::decision::decide;
use super::disagree::{BaseDisagrees, base_disagrees};
use super::entry::{judge, judge_in, judge_with_load};
use super::env::{gate_env, withhold_owners_cluster, write_gate_env};
use super::failing::extract_failing_tests;
use super::failure::{GateFailure, RedFailure, SandboxTree, Verdict};
use super::pg_url::{server_of, without_password};
use super::policy::{GateHost, GateRequest, LoadPolicy};
use super::private_dir::PrivateDirectory;
use super::room::{Room, available_mb};
use super::runner::status_from;
use super::shortfall::{RoomFailure, Shortfall};
use super::unit::{UnitRun, now_ms, stop_unit, unit_name, units_available, wait_unit};
use std::path::{Path, PathBuf};
use std::time::Duration;

mod bounded;
mod cpu;
mod disagree;
mod env;
mod host_fault;
mod load;
mod no_room;
mod room;
mod runner;
mod scripts;
mod verdicts;

/// A stand-in gate: `body` runs as the gate script, with the usual
/// arguments.
struct FakeGate {
    directory: PrivateDirectory,
}

impl FakeGate {
    fn new(body: &str) -> Self {
        let directory = PrivateDirectory::create().expect("directory");
        std::fs::write(directory.path().join("gate.sh"), body).expect("gate");
        Self { directory }
    }

    fn script(&self) -> PathBuf {
        self.directory.path().join("gate.sh")
    }

    fn judge(&self, env: &[(String, String)]) -> Result<super::Verdict, GateFailure> {
        let path = |name: &str| -> PathBuf { self.directory.path().join(name) };
        judge(
            &path("gate.sh"),
            Path::new("/nonexistent/repo.git"),
            "base",
            "candidate",
            &path("scenarios"),
            None,
            env,
            Duration::from_secs(20),
            &crate::config::GateLoadEnv::default(),
        )
    }

    fn judge_revisions(&self, base: &str, candidate: &str) -> Result<super::Verdict, GateFailure> {
        let path = |name: &str| -> PathBuf { self.directory.path().join(name) };
        judge(
            &path("gate.sh"),
            Path::new("/nonexistent/repo.git"),
            base,
            candidate,
            &path("scenarios"),
            None,
            &path_only(),
            Duration::from_secs(20),
            &crate::config::GateLoadEnv::default(),
        )
    }

    /// [`FakeGate::judge`], and the base check it saw
    /// ([`super::judge_seeing_base_check`]).
    fn judge_seeing(
        &self,
        env: &[(String, String)],
    ) -> (Result<super::Verdict, GateFailure>, Option<String>) {
        self.judge_seeing_within(env, Duration::from_secs(20))
    }

    /// [`FakeGate::judge_seeing`] with the gate's wall clock `limit`.
    fn judge_seeing_within(
        &self,
        env: &[(String, String)],
        limit: Duration,
    ) -> (Result<super::Verdict, GateFailure>, Option<String>) {
        let path = |name: &str| -> PathBuf { self.directory.path().join(name) };
        super::judge_seeing_base_check(
            &path("gate.sh"),
            Path::new("/nonexistent/repo.git"),
            "base",
            "candidate",
            &path("scenarios"),
            None,
            env,
            limit,
            &crate::config::GateLoadEnv::default(),
        )
    }
}

impl FakeGate {
    /// [`FakeGate::judge`] with the private directory under `parent` and
    /// free space measured as `free_kb` says, wherever.
    fn judge_room(
        &self,
        env: &[(String, String)],
        parent: &Path,
        free_kb: Option<u64>,
    ) -> Result<super::Verdict, GateFailure> {
        let path = |name: &str| -> PathBuf { self.directory.path().join(name) };
        let default_load = crate::config::GateLoadEnv::default();
        judge_in(
            parent,
            &|_| free_kb,
            &path("gate.sh"),
            Path::new("/nonexistent/repo.git"),
            "base",
            "candidate",
            &path("scenarios"),
            None,
            env,
            Duration::from_secs(20),
            &default_load,
            &mut None,
        )
    }
}

fn path_only() -> Vec<(String, String)> {
    vec![("PATH".to_string(), "/usr/bin:/bin".to_string())]
}

/// The gate's fact of a scenario the host cannot judge (scripts/rsi/
/// gate.sh `cannot_judge`): the same exit 6, the other key.
const CANNOT_JUDGE_FACT: &str = "{\"cannot_judge\":true,\"scenario\":\"029.sh\",\"runs\":\"6\"}";
