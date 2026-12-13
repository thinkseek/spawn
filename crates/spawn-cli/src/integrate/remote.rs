//! Remote execution on spawn-node v1 (PR S4; design "spawn-node v1 and
//! host-adaptive storage" §3.4, §3.5, §6): what the integrator does for a
//! gate a node runs.
//!
//! - **Artifacts** ([`Artifacts`]): at enqueue the integrator writes, each
//!   named by its digest under `SPAWN_NODE_ARTIFACTS/<algo>/<2 hex>/<hex>`
//!   (the gateway serves that directory), the `delta_bundle` (`git bundle
//!   create` of the candidate with the base as its prerequisite), the
//!   `baseline_bundle` (a whole bundle of the base, cached per base), the
//!   `controller_pack` (a deterministic pax tar archive of the controller's
//!   `scripts/`, its scenarios directory and the controller web lockfile
//!   `web/package-lock.json` (precedence) or `web/pnpm-lock.yaml`,
//!   detected in the same order as `spawn-node/mirror/controller.go`
//!   `detectWebLock`; cached per controller and set) and the registry pack with its
//!   `registry-manifest.json` (`tree_sha256_v1` of `$CARGO_HOME/registry` and
//!   `$CARGO_HOME/git`, cargo's lock files skipped).
//! - **The grant's environment** ([`grant_env`]): [`gate::GATE_ENV`] and
//!   the judging's own flags ([`GATE_FLAGS`]: a red main's base check, an
//!   owner's candidate) minus what the node sets itself ([`NODE_OWNED_ENV`]:
//!   `PATH`, `HOME`, `TMPDIR`, `CARGO_HOME`, `RUSTUP_HOME`,
//!   `SPAWN_TEST_DATABASE_URL`, `SPAWN_GATE_PG_IMAGE`, `SPAWN_GATE_PG_BIN`)
//!   and what it sizes itself ([`NODE_SIZED_ENV`]). A node never receives a
//!   database URL: a value that names one is dropped too.
//! - **Queue and fallback** ([`look`], [`Primary::follow`]): a job is
//!   queued with `spawn_remote_job_enqueue`; a job no node leased within
//!   `SPAWN_REMOTE_QUEUE_WAIT_SECS` (30 s; 1800 s under `node-required`,
//!   [`REQUIRED_QUEUE_WAIT`]) is taken back with
//!   `spawn_remote_job_take_local`, the fenced compare-and-set a node's
//!   result also goes through: exactly one of the two wins. What happens to
//!   a gate no node gave a verdict on is the [`Fallback`]: judged on this
//!   host (`SPAWN_GATE_REMOTE=node`, fallback_local), or never
//!   (`node-required`, [`Fallback::RemoteRequired`]: a thin control plane
//!   compiles nothing, so the judging is refused and the task waits).
//! - **A stored result** ([`read_stored`], [`judge_stored`]): the gateway's
//!   `SPAWN_NODE_RESULTS/<job>.<epoch>/{meta.json,log}` is read back into a
//!   [`gate::Run`] (the log split at `stdout_bytes`, so stderr's lines are
//!   marked `! ` as for a local run) and the verdict file's bytes, and
//!   judged by the very [`gate::decide`] a local gate's run is. Its outcome
//!   is the row of §6.2 ([`Judged`]): a verdict, or the node's fault with
//!   or without a strike, and where the job goes next
//!   (`spawn_remote_job_fault`, [`settle`]). Nothing measures this host for
//!   a remote run: a node's exit 5 without its fact is an abort, never a
//!   `no_room` from the primary's own disk (NB9).
//! - **The sweep** ([`sweep`]): `spawn_node_sweep`, from the integrator's
//!   pass (never from `spawn loop`).
//! - **Where the gateway's files are** ([`Spool`]): directories this host
//!   shares with the gateway (`SPAWN_NODE_ARTIFACTS`, `SPAWN_NODE_RESULTS`),
//!   or, when the gateway runs on another host, its loopback admin bridge
//!   (`SPAWN_NODE_GATEWAY_ADMIN_URL`, `SPAWN_NODE_GATEWAY_ADMIN_TOKEN_FILE`;
//!   [`AdminBridge`]): an artifact is made here, hashed, and uploaded only
//!   when the gateway does not hold it yet; the registry manifest is put
//!   there; a node's result is read back over it and its spool reclaimed
//!   once judged.
//!
//! A remote run never records an abort, a `host_fault` or a `no_room` for a
//! task: those count toward halts and back-offs, and a node's trouble must
//! not spend a mission's budget. Only a local gate's outcome does. What a
//! remote run leaves on the record is the ledger's own `remote_job.*`
//! records; a remote job names the judging it serves `judging_id`, never
//! `judging` (the unique index `spawn_events_control_judging_outcome` keys
//! on `record.judging`, F11).

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::net::{SocketAddr, TcpStream};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use spawn_cas::{Digest, GitOid, TREE_SKIP_REGISTRY};
use spawn_core::node_proto::artifact_path;
use spawn_core::node_proto::grant::{ArtifactRole, ArtifactUrl, NODE_OWNED_ENV};
use spawn_core::node_proto::result::{
    AUTH_FAILURE, AUTH_REVOKED, QUOTA_EXHAUSTED, RATE_LIMITED, ResultMeta, SCRATCH_BUDGET_EXCEEDED,
    Signal, TMPFS_BUDGET_EXCEEDED, WrapperErrorKind,
};
use spawn_host::git_border::{BorderRefTarget, GitBorderAdapter};
use spawn_host::workspace::DynRefLedger;
use spawn_host::{CasMerkleStore, RefLedger};
use spawn_postgres::{
    FaultNext, FaultOutcome, GateTmpfsSample, MAX_NODE_FAILOVER_MS, MIN_NODE_GRACE_MS,
    MIN_NODE_LEASE_TTL_MS, MIN_NODE_LOST_MS, NodeFailoverPolicy, PostgresStore, RemoteJob,
    RemoteJobKind, RemoteJobSpec, RemoteJobState, SweepOutcome,
};

use crate::gate::{self, GateFailure, Shortfall};

/// Environment override for `spawn_node_failover_policy.lost_ms` (in whole seconds, `10..=300`).
/// The SSH node watcher and its `SPAWN_NODE_LOST_SECS` variable were removed
/// by the purge chain (#308); this setting stands on its own and the retired
/// variable is documented only as retired in `docs/fleet-architecture.md`.
pub(super) const NODE_V1_LOST_SECS_ENV: &str = "SPAWN_NODE_V1_LOST_SECS";

/// Environment override for `spawn_node_failover_policy.lease_ttl_ms` (in whole seconds).
pub(super) const NODE_LEASE_TTL_SECS_ENV: &str = "SPAWN_NODE_LEASE_TTL_SECS";

/// Environment override for `spawn_node_failover_policy.grace_ms` (in whole seconds).
pub(super) const NODE_LEASE_GRACE_SECS_ENV: &str = "SPAWN_NODE_LEASE_GRACE_SECS";

/// How long a queued job waits for a lease before the primary takes it
/// back, in whole seconds (default [`DEFAULT_QUEUE_WAIT`]).
pub(super) const QUEUE_WAIT_ENV: &str = "SPAWN_REMOTE_QUEUE_WAIT_SECS";

/// The default of [`QUEUE_WAIT_ENV`] (design §6.1, `remote_queue_wait_s`).
pub(super) const DEFAULT_QUEUE_WAIT: Duration = Duration::from_secs(30);

/// The default of [`QUEUE_WAIT_ENV`] under [`Fallback::RemoteRequired`]
/// (AR-5C §3.3 item 10): a thin control plane has nowhere else to judge, so
/// a busy fleet's queue is waited on instead of refused and queued again.
/// An explicit [`QUEUE_WAIT_ENV`] still wins.
pub(super) const REQUIRED_QUEUE_WAIT: Duration = Duration::from_mins(30);

/// The judging's own flags a grant carries beside [`gate::GATE_ENV`]
/// (AR-5C §3.1): a red row's check run on the base first for a main that
/// moved, the red-unsolved diff semantics for an owner's push and for a
/// ready task's probe on a still-red matching main (issue #373), and an
/// owner's own candidate. The integrator sets them per judging; a node's
/// gate reads them as a local one does. The head's re-judging never carries
/// either red flag (the base check or red-unsolved).
pub(super) const GATE_FLAGS: [&str; 4] = [
    "SPAWN_GATE_BASE_CHECK",
    "SPAWN_GATE_RED_UNSOLVED",
    "SPAWN_GATE_OWNER_CANDIDATE",
    "SPAWN_GATE_IMPACTED_CRATES",
];

/// What a node sizes for itself and a grant never carries (AR-5C §3.2 item
/// 7): the control plane's own scenario and build shares would throttle a
/// node many times its size.
pub(super) const NODE_SIZED_ENV: [&str; 3] = [
    "SPAWN_GATE_JOBS",
    "SPAWN_GATE_HOST_JOBS",
    "SPAWN_GATE_BUILD_JOBS",
];

/// Gate variables that name a path local to the controller host's own gate
/// invocation and must never reach a remote node grant. `SPAWN_GATE_BIN` is
/// the outer gate.sh's invocation-private pin (`/tmp/spawn-gate-pin/
/// spawn-gate`, bind-mounted inside the controller's bwrap with a masked
/// `$HOME`); that path exists only in that local sandbox. A remote node runs
/// its own unpacked controller pack with the per-arch `bin/spawn-gate*`
/// slots and resolves the host-arch slot itself. Forwarding the controller's
/// pin path would make the node's nested gate fail with a missing binary.
pub(super) const LOCAL_ONLY_GATE_ENV: [&str; 1] = ["SPAWN_GATE_BIN"];

/// The priority of an owner's landing gate on the queue (AR-5C §3.1 item
/// 2): ahead of the tasks' gates (0), as the owner's requests take their
/// source's slot first here.
pub(super) const OWNER_PRIORITY: i32 = 10;

/// The artifact directory the gateway serves (shared with it).
pub(super) const ARTIFACTS_ENV: &str = "SPAWN_NODE_ARTIFACTS";

/// The results directory the gateway writes (shared with it).
pub(super) const RESULTS_ENV: &str = "SPAWN_NODE_RESULTS";

/// The gateway's loopback admin bridge, `http://<loopback ip>:<port>`
/// (`spawn_node_gateway::admin`): instead of [`ARTIFACTS_ENV`] and
/// [`RESULTS_ENV`] when the gateway runs on another host (reached through
/// a tunnel ending on this host's loopback).
pub(super) const ADMIN_URL_ENV: &str = "SPAWN_NODE_GATEWAY_ADMIN_URL";

/// The file of the admin bridge's bearer token (0400 or 0600).
pub(super) const ADMIN_TOKEN_FILE_ENV: &str = "SPAWN_NODE_GATEWAY_ADMIN_TOKEN_FILE";

/// A remote gate's wall clock (the daemon enforces it and reports
/// `timed_out`).
pub(super) const GATE_TIMEOUT_S: u64 = 7200;

/// What a gate takes of a node: one gate sandbox and its tmpfs, reserved at
/// 80 GiB (`81_920` MiB). Cold-base double-run builds (building both base
/// and candidate test targets alongside the gate's private PostgreSQL)
/// reach ~53-60 GiB, exceeding the prior 52 GiB (`53_248` MiB) reservation
/// and triggering rustc ENOSPC (`os error 28`) or linker `Bus error`
/// (`signal 7`). Active gate nodes (`n252` 960 GiB, `n199` 128 GiB) both
/// advertise `tmpfs_budget_mb >= 81_920`.
pub(super) const GATE_TMPFS_MB: i64 = 81_920;

/// Minimum adaptive gate tmpfs reservation (24 GiB).
pub(super) const ADAPTIVE_TMPFS_FLOOR_MB: i64 = 24_576;

/// Cold-start fallback when no historical peak or overflow signal exists (80 GiB).
pub(super) const ADAPTIVE_TMPFS_DEFAULT_MB: i64 = GATE_TMPFS_MB;

/// Maximum adaptive gate tmpfs reservation (256 GiB).
pub(super) const ADAPTIVE_TMPFS_CEILING_MB: i64 = 262_144;

/// Fixed headroom added above 1.35x peak: 8 GiB `min_free_gb` floor + 4 GiB node margin.
pub(super) const ADAPTIVE_TMPFS_HEADROOM_MB: i64 = 12_288;

/// Rounding granularity for adaptive reservations (4 GiB steps).
pub(super) const ADAPTIVE_TMPFS_STEP_MB: i64 = 4_096;

/// Number of recent finished gate runs sampled per repo at enqueue time.
const ADAPTIVE_TMPFS_SAMPLE_LIMIT: i64 = 10;

/// The free-space floor a node's gate checks in its tmpfs (F4: the gate cap
/// is 48 GiB, nothing seeded, a floor of 8).
pub(super) const NODE_MIN_FREE_GB: &str = "8";

/// The major version of the gate's private PostgreSQL a node must hold.
pub(super) const PG_MAJOR: &str = "16";

/// The name of the registry manifest in the artifact directory, the file
/// the gateway answers `GET /node/v1/registry-manifest` with (S3's
/// `artifacts.rs`, `docs/node-protocol-v1.md`).
pub(super) const REGISTRY_MANIFEST: &str = "registry-manifest.json";

/// [`QUEUE_WAIT_ENV`]'s text as a wait: whole seconds from 1; anything
/// else is the default (the tests' reading: the settings read it with the
/// route's own default, [`queue_wait_or`]).
#[cfg(test)]
pub(super) fn queue_wait(text: Option<&str>) -> Duration {
    queue_wait_or(text, DEFAULT_QUEUE_WAIT)
}

/// [`QUEUE_WAIT_ENV`]'s text as a wait: whole seconds from 1; anything
/// else is `default`.
fn queue_wait_or(text: Option<&str>, default: Duration) -> Duration {
    text.and_then(|text| text.trim().parse::<u64>().ok())
        .filter(|secs| *secs >= 1)
        .map_or(default, Duration::from_secs)
}

/// Whether `value` names a database (a URL a node must never receive).
fn names_a_database(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    lower.contains("postgres://") || lower.contains("postgresql://")
}

/// The environment a grant carries: the gate's own ([`gate::GATE_ENV`],
/// read into `gate_env` by [`gate::gate_env`]) and the judging's flags
/// ([`GATE_FLAGS`]), minus every variable the node sets itself
/// ([`NODE_OWNED_ENV`]; a grant naming one is refused by the node) or sizes
/// itself ([`NODE_SIZED_ENV`]), minus the controller-host-local pin path
/// ([`LOCAL_ONLY_GATE_ENV`]), minus anything that names a database; with
/// the node's floor ([`NODE_MIN_FREE_GB`]) and a `LANG`.
pub(super) fn grant_env(gate_env: &[(String, String)]) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = gate_env
        .iter()
        .filter(|(name, _)| {
            gate::GATE_ENV.contains(&name.as_str()) || GATE_FLAGS.contains(&name.as_str())
        })
        .filter(|(name, _)| !NODE_OWNED_ENV.contains(&name.as_str()))
        .filter(|(name, _)| !NODE_SIZED_ENV.contains(&name.as_str()))
        .filter(|(name, _)| !LOCAL_ONLY_GATE_ENV.contains(&name.as_str()))
        .filter(|(_, value)| !names_a_database(value))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    env.insert(
        "SPAWN_GATE_MIN_FREE_GB".to_string(),
        NODE_MIN_FREE_GB.to_string(),
    );
    env.entry("LANG".to_string())
        .or_insert_with(|| "C.UTF-8".to_string());
    env
}

/// Gate environment variables that only spawn-node builds carrying the
/// matching Go `AllowedGrantEnv` entry accept. An older node (v0.1.11 and
/// earlier) fails the WHOLE grant with `grant: env names <VAR>, which is not
/// in GATE_ENV`; the job is then refused and re-offered every heartbeat
/// forever (production gate `gate-9426b29fe6fa-vgu76sdo` on n252, 2026-12-05).
/// The node-side allowlist lands with the sibling spawn-node PR; until the
/// fleet rolls that build, the spawn side keeps these hints out of grants by
/// default. The variables are optional performance hints (gate.sh only uses
/// `SPAWN_GATE_IMPACTED_CRATES` to narrow the candidate-tree test selection;
/// absent it runs the full, correct gate), so stripping them is safe.
const NEW_NODE_ONLY_GATE_ENV: [&str; 1] = ["SPAWN_GATE_IMPACTED_CRATES"];

/// Rollout switch for [`NEW_NODE_ONLY_GATE_ENV`]: set
/// `SPAWN_REMOTE_GATE_NEW_ENV=1` after the node fleet runs the allowlist
/// build to forward the hints again. Anything else (including unset) keeps
/// the backward-compatible stripping.
pub(super) const NEW_NODE_GATE_ENV_SWITCH: &str = "SPAWN_REMOTE_GATE_NEW_ENV";

/// [`grant_env`] plus the backward-compatibility filter for env vars old
/// nodes reject. `forward_new_node_env` is the parsed rollout switch.
pub(super) fn grant_env_compat(
    gate_env: &[(String, String)],
    forward_new_node_env: bool,
) -> BTreeMap<String, String> {
    let mut env = grant_env(gate_env);
    if !forward_new_node_env {
        for name in NEW_NODE_ONLY_GATE_ENV {
            env.remove(name);
        }
    }
    env
}

/// Whether the rollout switch [`NEW_NODE_GATE_ENV_SWITCH`] is enabled
/// (`1`, trimmed).
pub(super) fn new_node_gate_env_enabled(lookup: impl Fn(&str) -> Option<String>) -> bool {
    lookup(NEW_NODE_GATE_ENV_SWITCH).is_some_and(|value| value.trim() == "1")
}

/// An artifact written into the artifact directory: its digest and size.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Published {
    pub(super) digest: Digest,
    pub(super) size: u64,
}

impl Published {
    /// The grant's entry for this artifact in `role` (a gateway path).
    pub(super) fn url(&self, role: ArtifactRole) -> ArtifactUrl {
        ArtifactUrl {
            role,
            digest: self.digest.to_string(),
            size: self.size,
            url: artifact_path(&self.digest),
        }
    }
}

/// The registry's manifest: its `tree_sha256_v1` and the pack a node
/// unpacks into `cargo-homes/<registry>/`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct RegistryManifest {
    pub(super) registry: String,
    pub(super) pack: Published,
}

/// Outcome of a controller pack: the cached or freshly built artifact plus
/// the gate placement requirements validated from the SAME open-once
/// snapshot the pack was built from. `gate_requires` is `None` only when the
/// controller carries no gate slot; a cache hit returns the snapshot's map
/// as well, so `publish` never re-reads `controller/bin/*`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ControllerPack {
    pub(super) published: Published,
    pub(super) gate_requires: Option<BTreeMap<String, String>>,
}

impl RegistryManifest {
    /// `GET /node/v1/registry-manifest`'s body.
    pub(super) fn to_json(&self) -> Value {
        json!({"registry": self.registry,
               "pack": {"digest": self.pack.digest.to_string(), "size": self.pack.size}})
    }
}

/// Where the gateway's files are reached from this host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Spool {
    /// [`ARTIFACTS_ENV`] and [`RESULTS_ENV`]: directories shared with the
    /// gateway. A result is left in place once judged (`spawn gc` sweeps
    /// it, as before).
    Shared {
        artifacts: PathBuf,
        results: PathBuf,
    },
    /// [`ADMIN_URL_ENV`]: the gateway's loopback admin bridge.
    Bridge(AdminBridge),
}

/// Why a node's stored result was not read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Unread {
    /// Evidence against the result itself: a file of it missing (`404`), or
    /// its metadata or log not the whole result it says it is. The node's
    /// fault (`unreadable_result`).
    Unreadable(String),
    /// The bridge, not the result: its transport or deadline, a refusal
    /// (`401`, an unexpected status, `5xx` past the deadline) or a
    /// malformed answer. Nobody's fault: nothing settled, the node not
    /// struck.
    Unreached(String),
    /// The judging was stopped while the result was read.
    Stopped,
}

impl Spool {
    /// A node's stored result for `job_id` at `lease_epoch`
    /// ([`read_stored`]); through the bridge, transient trouble is tried
    /// again until `deadline`, and a stop ends it at once
    /// ([`AdminBridge::read_stored`]).
    pub(super) fn read_stored(
        &self,
        job_id: &str,
        lease_epoch: i64,
        deadline: Instant,
        stopped: Stopped<'_>,
    ) -> Result<Stored, Unread> {
        match self {
            Self::Shared { results, .. } => {
                read_stored(results, job_id, lease_epoch).map_err(Unread::Unreadable)
            }
            Self::Bridge(bridge) => bridge.read_stored(job_id, lease_epoch, deadline, stopped),
        }
    }

    /// A result whose judging the ledger has settled: through the bridge
    /// its directory on the gateway is removed (nothing else there reclaims
    /// it); a shared one is left to `spawn gc`. Best effort and bounded:
    /// each try has [`ADMIN_RECLAIM_IO`], a transient failure is tried
    /// again a few times after a short pause, and a stop ends it at once.
    /// A failure is said, never the judging's. Whether the result is gone
    /// from the gateway (a shared one: left to `spawn gc`, said gone).
    pub(super) fn reclaim(&self, job_id: &str, lease_epoch: i64, stopped: Stopped<'_>) -> bool {
        let Self::Bridge(bridge) = self else {
            return true;
        };
        let mut pause = ADMIN_RETRY_FIRST;
        for attempt in 1..=ADMIN_RECLAIM_TRIES {
            if stopped() {
                eprintln!(
                    "integrate: stopped; {job_id}.{lease_epoch}'s result is left on the gateway"
                );
                return false;
            }
            let deadline = Instant::now() + ADMIN_RECLAIM_IO;
            match bridge.delete_result(job_id, lease_epoch, deadline, stopped) {
                Ok(()) => return true,
                Err(BridgeFault::Transient(why)) if attempt < ADMIN_RECLAIM_TRIES => {
                    eprintln!("integrate: {why}; tried again");
                    let until = Instant::now() + pause;
                    while Instant::now() < until && !stopped() {
                        std::thread::sleep(
                            ADMIN_SLICE.min(until.saturating_duration_since(Instant::now())),
                        );
                    }
                    pause *= 2;
                }
                Err(fault) => {
                    eprintln!("integrate: {fault}; the result is left on the gateway");
                    return false;
                }
            }
        }
        false
    }
}

/// The lock file a gateway keeps in the root of the results spool it
/// serves, for its whole life (`spawn_node_gateway::results::SPOOL_LOCK`;
/// this crate does not depend on the gateway's). A shared results directory
/// without it is no spool the gateway wrote: a mount gone leaves its empty
/// mount point behind.
pub(super) const SPOOL_LOCK: &str = ".spool.lock";

/// Whether the shared results directory `results` is the gateway's spool,
/// mounted: its [`SPOOL_LOCK`] a regular file there. Anything else (the
/// directory missing, a mount point left empty, an I/O error) is the
/// spool's trouble, never a result's: an error naming it.
fn shared_spool_live(results: &Path) -> Result<(), String> {
    let lock = results.join(SPOOL_LOCK);
    match std::fs::symlink_metadata(&lock) {
        Ok(meta) if meta.is_file() => Ok(()),
        Ok(_) => Err(format!("{} is no regular file", lock.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err(format!(
            "{} holds no {SPOOL_LOCK}: the gateway's spool is not mounted there",
            results.display()
        )),
        Err(error) => Err(format!("{}: {error}", lock.display())),
    }
}

impl Spool {
    /// Whether the spool's stored results can be believed absent: shared,
    /// the gateway's spool mounted ([`SPOOL_LOCK`] there); bridged, always
    /// (a result read is a copy here, and the bridge says `404` itself).
    pub(super) fn live(&self) -> Result<(), String> {
        match self {
            Self::Shared { results, .. } => shared_spool_live(results),
            Self::Bridge(_) => Ok(()),
        }
    }

    /// Where a completed agent job's stored result is read (AR-5C
    /// collection): shared, the gateway's own directory; bridged, a copy
    /// made in `staging` ([`AdminBridge::agent_result`]). The gateway
    /// writes a result's files before the ledger completes its job, so a
    /// completed job whose metadata is missing from a spool that is there
    /// (mounted: its [`SPOOL_LOCK`] present) has lost its result: that is
    /// [`Unread::Unreadable`], the node's, never a result still to come. A
    /// spool that cannot be read at all, or is not mounted (an empty mount
    /// point), is [`Unread::Unreached`], as the bridge's `503` is.
    pub(super) fn agent_result(
        &self,
        job_id: &str,
        lease_epoch: i64,
        staging: &Path,
    ) -> Result<PathBuf, Unread> {
        match self {
            Self::Shared { results, .. } => {
                // The spool itself not there (a mount gone, its empty mount
                // point left, a directory missing) is the spool's trouble:
                // read again later.
                shared_spool_live(results).map_err(Unread::Unreached)?;
                let dir = results.join(format!("{job_id}.{lease_epoch}"));
                match std::fs::symlink_metadata(dir.join("meta.json")) {
                    Ok(meta) if meta.is_file() => Ok(dir),
                    Ok(_) => Err(Unread::Unreadable(format!(
                        "{}/meta.json is no file",
                        dir.display()
                    ))),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        Err(Unread::Unreadable(format!(
                            "{} holds no stored result of a completed job",
                            dir.display()
                        )))
                    }
                    Err(error) => Err(Unread::Unreached(format!("{}: {error}", dir.display()))),
                }
            }
            Self::Bridge(bridge) => {
                bridge.agent_result(job_id, lease_epoch, staging)?;
                Ok(staging.to_path_buf())
            }
        }
    }

    /// An agent job's settled result removed from the gateway's spool:
    /// shared, its directory here; bridged, the gateway's
    /// ([`Self::reclaim`]). Whether it is gone (gone already included); a
    /// failure is said, and the next sweep tries again.
    pub(super) fn remove_agent_result(&self, job_id: &str, lease_epoch: i64) -> bool {
        match self {
            Self::Shared { results, .. } => {
                let dir = results.join(format!("{job_id}.{lease_epoch}"));
                match std::fs::remove_dir_all(&dir) {
                    Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                        eprintln!("integrate: remove {}: {error}", dir.display());
                        false
                    }
                    // Removed, or gone already.
                    _ => true,
                }
            }
            Self::Bridge(_) => self.reclaim(job_id, lease_epoch, &|| false),
        }
    }

    /// One page of the agent results the gateway's spool holds, as `(job,
    /// epoch)` of each `<job>.<epoch>` of an `agent-…` job, and the name
    /// the next page starts after (`None` at the end): the names after
    /// `after` (from the first when `None`), sorted, at most
    /// [`RESULTS_PAGE`] of the spool's. Shared, its directory read here;
    /// bridged, one page of the gateway's listing
    /// ([`AdminBridge::list_results_page`], [`ADMIN_LIST_IO`] for it). A
    /// spool that cannot be read is an error (the sweep waits for the next
    /// pass).
    pub(super) fn agent_results_page(&self, after: Option<&str>) -> Result<ResultsPage, String> {
        let page = match self {
            Self::Shared { results, .. } => {
                let mut names: Vec<String> = match std::fs::read_dir(results) {
                    Ok(entries) => entries
                        .filter_map(Result::ok)
                        .filter_map(|entry| entry.file_name().into_string().ok())
                        .filter(|name| is_result_name(name))
                        .filter(|name| after.is_none_or(|after| name.as_str() > after))
                        .collect(),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
                    Err(error) => return Err(format!("{}: {error}", results.display())),
                };
                names.sort_unstable();
                let mut next_after = None;
                if names.len() > RESULTS_PAGE {
                    names.truncate(RESULTS_PAGE);
                    next_after = names.last().cloned();
                }
                ResultsPage { names, next_after }
            }
            Self::Bridge(bridge) => bridge
                .list_results_page(after, Instant::now() + ADMIN_LIST_IO, &|| false)
                .map_err(|fault| fault.to_string())?,
        };
        Ok(page)
    }

    /// Every agent result the gateway's spool holds, as `(job, epoch)`:
    /// [`Self::agent_results_page`] page after page.
    #[cfg(test)]
    pub(super) fn agent_results_left(&self) -> Result<Vec<(String, i64)>, String> {
        let mut left = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let page = self.agent_results_page(after.as_deref())?;
            left.extend(page.agent_results());
            match page.next_after {
                Some(next) => after = Some(next),
                None => return Ok(left),
            }
        }
    }
}

/// The most names one page of the results' listing holds: the gateway's
/// own page (`spawn_node_gateway::admin::RESULTS_PAGE`), and a shared
/// spool's page read here.
pub(super) const RESULTS_PAGE: usize = 1000;

/// One page of a results spool's listing: its `<job>.<epoch>` names, sorted,
/// and the name the next page starts after (`None` at the end).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResultsPage {
    pub(crate) names: Vec<String>,
    pub(crate) next_after: Option<String>,
}

impl ResultsPage {
    /// The page's agent results, as `(job, epoch)` (gates' left out).
    pub(crate) fn agent_results(&self) -> Vec<(String, i64)> {
        self.names
            .iter()
            .filter_map(|name| {
                let (job, epoch) = name.rsplit_once('.')?;
                let epoch = epoch.parse::<i64>().ok()?;
                job.starts_with("agent-").then(|| (job.to_string(), epoch))
            })
            .collect()
    }
}

/// Whether `name` is a stored result's name as the gateway checks it
/// (`spawn_node_gateway::admin`'s `result_name`): a job id
/// ([`spawn_core::node_proto::is_job_id`]), `.`, a canonical decimal epoch.
pub(crate) fn is_result_name(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(job, epoch)| {
        spawn_core::node_proto::is_job_id(job)
            && spawn_core::node_proto::codec::parse_decimal(epoch).is_ok()
    })
}

/// What is wrong with a listing page of `names` and `next` read after
/// `after` (`None`: nothing): every name a result's ([`is_result_name`]),
/// strictly ascending and past `after`; `next` the page's last name, so it
/// is never named on an empty page and never skips a name.
pub(super) fn page_problem(
    after: Option<&str>,
    names: &[String],
    next: Option<&str>,
) -> Option<String> {
    if let Some(name) = names.iter().find(|name| !is_result_name(name)) {
        return Some(format!("{name:?} is no result's name"));
    }
    if !names.windows(2).all(|pair| pair[0] < pair[1]) {
        return Some("its names are not strictly ascending".to_string());
    }
    if let (Some(after), Some(first)) = (after, names.first())
        && first.as_str() <= after
    {
        return Some(format!("its first name {first:?} is not past {after:?}"));
    }
    match next {
        Some(next) if names.last().map(String::as_str) != Some(next) => Some(format!(
            "the next page cannot start after {next:?}, not its last name"
        )),
        _ => None,
    }
}

/// How long connecting to the admin bridge may take.
const ADMIN_CONNECT: Duration = Duration::from_secs(10);
/// How long one read or write on the admin bridge may wait without a byte.
const ADMIN_IO: Duration = Duration::from_mins(2);
/// Minimum upload throughput assumed for the client-side admin bridge deadline.
const ADMIN_PUBLISH_MIN_BYTES_PER_SEC: u64 = 32 * 1024;
/// Proactive client-side idle age limit for pooled keep-alive sockets (below
/// `spawn-node-gateway`'s 65 s idle close in `http.rs` so stale sockets are
/// rotated cleanly before the server closes them).
const ADMIN_KEEPALIVE_MAX_IDLE: Duration = Duration::from_secs(50);
/// How long one look of a wait lasts: a stop is seen within it.
const ADMIN_SLICE: Duration = Duration::from_millis(150);
/// How long one try to connect lasts: a stop is seen between tries (the
/// bridge's end of a tunnel is on loopback, so a connection takes far
/// less).
const ADMIN_CONNECT_SLICE: Duration = Duration::from_millis(500);
/// How long one try to remove a settled result may take.
const ADMIN_RECLAIM_IO: Duration = Duration::from_secs(5);
/// How long reading one page of the results' listing may take.
const ADMIN_LIST_IO: Duration = Duration::from_secs(30);
/// How long a `PUT` waits for `100 Continue` (or an early refusal) before
/// its body is sent anyway.
const ADMIN_CONTINUE: Duration = Duration::from_secs(3);
/// The largest answer body read from the bridge (a result's log is at most
/// 32 MiB).
const ADMIN_MAX_ANSWER: u64 = 64 * 1024 * 1024;
/// The fewest bytes of an admin token, as the gateway requires.
const ADMIN_MIN_TOKEN: usize = 16;
/// The most bytes of an admin token file.
const ADMIN_MAX_TOKEN_FILE: u64 = 4096;
/// The response header of an artifact's size on a `HEAD` hit.
const ADMIN_ARTIFACT_SIZE: &str = "Spawn-Artifact-Size";
/// The first pause before a transient failure is tried again; it doubles,
/// up to [`ADMIN_RETRY_MOST`].
const ADMIN_RETRY_FIRST: Duration = Duration::from_millis(500);
/// The longest pause between two tries.
const ADMIN_RETRY_MOST: Duration = Duration::from_secs(30);
/// How many times a result's removal is tried.
const ADMIN_RECLAIM_TRIES: u32 = 3;
/// How many publication tries an artifact gets when a `PUT` is answered
/// `400 short_body` (the gateway's body reader ended before
/// Content-Length: a cut tunnel, a reset, or the body deadline). The
/// artifact is content-addressed and the gateway stores nothing for a
/// short body, so every try opens a fresh connection and re-sends the same
/// immutable bytes; the final diagnostic stays the bridge's own.
pub(super) const ADMIN_PUBLISH_TRIES: u32 = 4;
/// The bridge's error codes said in a diagnostic; anything else of its
/// answer is never shown.
const ADMIN_CODES: [&str; 16] = [
    "unauthorized",
    "transfer_encoding",
    "content_length",
    "unexpected_body",
    "too_large",
    "bad_digest",
    "digest_mismatch",
    "short_body",
    "bad_manifest",
    "bad_result",
    "bad_result_file",
    "not_found",
    "method_not_allowed",
    "upload_in_flight",
    "io",
    "bad_request",
];

/// Why the bridge gave no answer to use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum BridgeFault {
    /// The connection, the tunnel, a deadline, or the gateway's own
    /// trouble (`503`, `409` while a node uploads): worth another try.
    Transient(String),
    /// An answer another try would not change: a refusal (`401`, an
    /// unexpected status) or a malformed answer.
    Permanent(String),
    /// The bridge answered `404`: no such file on the gateway.
    Absent(String),
}

impl std::fmt::Display for BridgeFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transient(why) | Self::Permanent(why) | Self::Absent(why) => f.write_str(why),
        }
    }
}

/// Whether the judging was stopped (an owner's urgent landing): every wait
/// on the bridge looks at it often and ends at once when it says so.
pub(super) type Stopped<'a> = &'a dyn Fn() -> bool;

/// What a step a stop ended says.
const STOPPED: &str = "the judging was stopped";

/// A judging that is never stopped.
#[cfg(test)]
fn never_stopped() -> bool {
    false
}

/// The socket under one absolute deadline and a stop: every read and write
/// waits in short slices ([`ADMIN_SLICE`]) until it moves, the deadline
/// passes (`TimedOut`), [`ADMIN_IO`] passes without a byte (`TimedOut`), or
/// the judging is stopped ([`stopped_error`]).
struct Deadlined<'a> {
    stream: &'a TcpStream,
    until: std::cell::Cell<Instant>,
    stopped: Stopped<'a>,
}

/// The error of a wait the judging's stop ended.
fn stopped_error() -> std::io::Error {
    std::io::Error::other(STOPPED)
}

impl<'a> Deadlined<'a> {
    fn new(stream: &'a TcpStream, until: Instant, stopped: Stopped<'a>) -> Self {
        Self {
            stream,
            until: std::cell::Cell::new(until),
            stopped,
        }
    }

    /// `op` given each slice's timeout until it does not time out.
    fn wait<T>(&self, mut op: impl FnMut(Duration) -> std::io::Result<T>) -> std::io::Result<T> {
        let stalled = Instant::now() + ADMIN_IO;
        loop {
            if (self.stopped)() {
                return Err(stopped_error());
            }
            let left = self
                .until
                .get()
                .min(stalled)
                .saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "the deadline passed",
                ));
            }
            match op(left.min(ADMIN_SLICE)) {
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                other => return other,
            }
        }
    }
}

impl std::io::Read for Deadlined<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let mut stream = self.stream;
        self.wait(|slice| {
            stream.set_read_timeout(Some(slice))?;
            std::io::Read::read(&mut stream, buf)
        })
    }
}

impl std::io::Write for Deadlined<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut stream = self.stream;
        self.wait(|slice| {
            stream.set_write_timeout(Some(slice))?;
            std::io::Write::write(&mut stream, buf)
        })
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let mut stream = self.stream;
        std::io::Write::flush(&mut stream)
    }
}

type AdminReader<'a> = std::io::BufReader<Deadlined<'a>>;

/// The gateway's loopback admin bridge as this host reaches it
/// (`spawn_node_gateway::admin`): a loopback address (an IP literal: no
/// name is resolved) and the bearer token, never printed. One persistent
/// HTTP/1.1 keep-alive TCP connection is shared by every call on the
/// bridge ([`AdminBridge::pool`]); a stale idle socket is transparently
/// replaced by one fresh connection and the call retried once. The token
/// never leaves loopback (a gateway on another host is reached through a
/// tunnel ending here).
pub(super) struct AdminBridge {
    addr: SocketAddr,
    token: String,
    /// The one idle keep-alive socket and when it last finished an exchange,
    /// checked out only for one exchange and returned when the answer is
    /// fully framed and the server keeps the connection alive. A socket idle
    /// at or past [`ADMIN_KEEPALIVE_MAX_IDLE`] is proactively discarded before
    /// reuse; a broken/closed socket is dropped instead of returned.
    pool: Arc<Mutex<Option<(TcpStream, Instant)>>>,
}

/// Cloning shares the pooled connection (and the address/token); the bridge
/// is cheap to clone for call sites that hold one per judging run.
impl Clone for AdminBridge {
    fn clone(&self) -> Self {
        Self {
            addr: self.addr,
            token: self.token.clone(),
            pool: Arc::clone(&self.pool),
        }
    }
}

/// Equality is the bridge's identity: the loopback address and the token.
/// The pooled socket is runtime state and never part of the identity.
impl PartialEq for AdminBridge {
    fn eq(&self, other: &Self) -> bool {
        self.addr == other.addr && self.token == other.token
    }
}

impl Eq for AdminBridge {}

// The Debug output keeps the token hidden and omits the runtime keep-alive
// pool (a live socket is not part of the bridge's identity; see the manual
// PartialEq/Clone above), so clippy's all-fields Debug lint is intentionally
// allowed here.
#[allow(clippy::missing_fields_in_debug)]
impl std::fmt::Debug for AdminBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdminBridge")
            .field("addr", &self.addr)
            .field("token", &"<hidden>")
            .finish()
    }
}

/// Uploads at or above this size use `Expect: 100-continue` (and wait for
/// the interim answer); smaller uploads send head and body together with no
/// interim round trip (`len < 1 MiB`).
const ADMIN_EXPECT_MIN_BYTES: u64 = 1_048_576;

/// A request body for the bridge.
#[derive(Clone, Copy)]
enum Upload<'a> {
    Empty,
    Bytes(&'a [u8]),
    File(&'a Path),
}

/// What came first after a `PUT`'s head.
enum Interim {
    /// `100 Continue`: send the body.
    Continue,
    /// Nothing within [`ADMIN_CONTINUE`]: send the body anyway.
    Silent,
    /// A final answer (a refusal): no body is sent.
    Final(AdminAnswer),
}

/// The bridge's answer.
struct AdminAnswer {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl AdminAnswer {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(field, _)| field.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// The status, and the bridge's error code when it is one of
    /// [`ADMIN_CODES`]: nothing else of the answer is ever shown.
    fn said(&self) -> String {
        let code = serde_json::from_slice::<Value>(&self.body)
            .ok()
            .and_then(|body| body.get("error").and_then(Value::as_str).map(str::to_owned))
            .filter(|code| ADMIN_CODES.contains(&code.as_str()));
        match code {
            Some(code) => format!("{} {code}", self.status),
            None => self.status.to_string(),
        }
    }

    /// This answer as the fault of `what`: transient for the gateway's
    /// own trouble, permanent otherwise.
    fn fault(&self, what: &str) -> BridgeFault {
        let why = format!("{what}: {}", self.said());
        match self.status {
            404 => BridgeFault::Absent(why),
            409 | 429 | 502 | 503 | 504 => BridgeFault::Transient(why),
            _ => BridgeFault::Permanent(why),
        }
    }

    /// Whether this answer is the bridge's `400 short_body`: its JSON
    /// `error` code is the one the admin bridge emits when the request
    /// body's reader ends before `Content-Length` (an early FIN/EOF, a
    /// reset, or the body deadline). The artifact is content-addressed and
    /// the gateway writes its store only after the whole body is streamed
    /// and its digest matches, so a short body stored nothing; the same
    /// bytes may therefore be PUT again on a fresh connection.
    fn is_short_body(&self) -> bool {
        self.status == 400
            && serde_json::from_slice::<Value>(&self.body)
                .ok()
                .and_then(|body| body.get("error").and_then(Value::as_str).map(str::to_owned))
                .as_deref()
                == Some("short_body")
    }
}

/// Why one read of a stored result failed.
enum ReadFault {
    /// The bridge's answer (or its absence).
    Bridge(BridgeFault),
    /// The files read are not the whole result they say they are.
    Corrupt(String),
}

impl From<BridgeFault> for ReadFault {
    fn from(fault: BridgeFault) -> Self {
        Self::Bridge(fault)
    }
}

/// An I/O failure of `what`: a malformed answer is permanent, anything else
/// (a reset, a timeout, a refused connection) transient.
fn io_fault(what: &str, error: &std::io::Error) -> BridgeFault {
    let why = format!("{what}: {error}");
    if error.kind() == std::io::ErrorKind::InvalidData {
        BridgeFault::Permanent(why)
    } else {
        BridgeFault::Transient(why)
    }
}

/// A file removed when dropped: a staged artifact, however publishing it
/// ends.
struct Discard<'a>(&'a Path);

impl Drop for Discard<'_> {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.0);
    }
}

impl AdminBridge {
    /// The bridge of `url` (`http://<loopback ip>:<port>`, a trailing `/`
    /// allowed, nothing else) with the token of `token_file`.
    pub(super) fn new(url: &str, token_file: &Path) -> Result<Self, String> {
        let addr = Self::address(url)?;
        let token = Self::read_token(token_file)?;
        Ok(Self {
            addr,
            token,
            pool: Arc::new(Mutex::new(None)),
        })
    }

    fn take_pooled(&self, now: Instant) -> Option<TcpStream> {
        let mut guard = self
            .pool
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match guard.take() {
            Some((stream, last_used))
                if now.saturating_duration_since(last_used) < ADMIN_KEEPALIVE_MAX_IDLE =>
            {
                Some(stream)
            }
            Some(_) | None => None,
        }
    }

    fn put_pooled(&self, stream: TcpStream, now: Instant) {
        *self
            .pool
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((stream, now));
    }

    fn address(url: &str) -> Result<SocketAddr, String> {
        let shape = || {
            format!(
                "{ADMIN_URL_ENV} must be http://<loopback ip>:<port> (127.0.0.1 or [::1]; \
                 the bridge is reached on loopback, through a tunnel when the gateway is on \
                 another host)"
            )
        };
        let rest = url.trim().strip_prefix("http://").ok_or_else(shape)?;
        let rest = rest.strip_suffix('/').unwrap_or(rest);
        let addr: SocketAddr = rest.parse().map_err(|_| shape())?;
        if !addr.ip().is_loopback() || addr.port() == 0 {
            return Err(shape());
        }
        Ok(addr)
    }

    /// The token of `path`, read from one descriptor: opened without
    /// following a symlink, a regular file of mode exactly 0400 or 0600, at
    /// most [`ADMIN_MAX_TOKEN_FILE`] bytes, its trimmed content at least
    /// [`ADMIN_MIN_TOKEN`] visible ASCII bytes. Errors name the file, never
    /// its content.
    fn read_token(path: &Path) -> Result<String, String> {
        use std::os::unix::fs::OpenOptionsExt as _;
        let shown = path.display();
        let fail = |error: std::io::Error| format!("{ADMIN_TOKEN_FILE_ENV} {shown}: {error}");
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(
                (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK)
                    .bits()
                    .cast_signed(),
            )
            .open(path)
            .map_err(fail)?;
        let meta = file.metadata().map_err(fail)?;
        if !meta.file_type().is_file() {
            return Err(format!(
                "{ADMIN_TOKEN_FILE_ENV} {shown} must be a regular file"
            ));
        }
        // Setuid, setgid and sticky bits count too: exactly 0400 or 0600.
        let mode = meta.mode() & 0o7777;
        if mode != 0o400 && mode != 0o600 {
            return Err(format!(
                "{ADMIN_TOKEN_FILE_ENV} {shown} has mode {mode:o}: must be 0400 or 0600"
            ));
        }
        let mut bytes = Vec::new();
        file.take(ADMIN_MAX_TOKEN_FILE + 1)
            .read_to_end(&mut bytes)
            .map_err(fail)?;
        if bytes.len() as u64 > ADMIN_MAX_TOKEN_FILE {
            return Err(format!(
                "{ADMIN_TOKEN_FILE_ENV} {shown} is over {ADMIN_MAX_TOKEN_FILE} bytes"
            ));
        }
        let text = String::from_utf8(bytes)
            .map_err(|_| format!("{ADMIN_TOKEN_FILE_ENV} {shown} is not UTF-8"))?;
        let token = text.trim();
        if token.len() < ADMIN_MIN_TOKEN || !token.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(format!(
                "{ADMIN_TOKEN_FILE_ENV} {shown} must hold one token of at least \
                 {ADMIN_MIN_TOKEN} visible ASCII bytes"
            ));
        }
        Ok(token.to_string())
    }

    /// One request over the bridge's persistent keep-alive connection,
    /// everything before `deadline`. The first attempt uses the pooled idle
    /// socket when one is held (otherwise a fresh connection); if that
    /// reused socket is stale (idle EOF, reset, broken pipe or aborted)
    /// while the head/answer is exchanged, the stale socket is dropped and
    /// exactly one fresh connection is opened for a retry. A `PUT` at or
    /// above [`ADMIN_EXPECT_MIN_BYTES`] says `Expect: 100-continue` and sends
    /// its body only after `100 Continue` (or a short silence); smaller
    /// uploads send head and body together. A refusal that comes instead of
    /// `100` is the answer and no body is sent. A fully read answer whose
    /// connection stays alive is returned to the pool; a `Connection: close`,
    /// HTTP/1.0-style failure or `5xx` closes the socket.
    fn call(
        &self,
        method: &str,
        target: &str,
        upload: Upload<'_>,
        deadline: Instant,
        stopped: Stopped<'_>,
    ) -> Result<AdminAnswer, BridgeFault> {
        let what = format!("the admin bridge {method} {target}");
        if deadline.saturating_duration_since(Instant::now()).is_zero() {
            return Err(BridgeFault::Transient(format!(
                "{what}: its deadline passed"
            )));
        }
        let mut retried = false;
        loop {
            let pooled = self.take_pooled(Instant::now());
            let (stream, reused) = match pooled {
                Some(stream) => (stream, true),
                None => match self.connect(deadline, stopped) {
                    Ok(stream) => (stream, false),
                    Err(error) => return Err(io_fault(&what, &error)),
                },
            };
            match self.exchange(&stream, method, target, upload, deadline, stopped) {
                Ok(answer) => {
                    if Self::socket_reusable(&answer) {
                        self.put_pooled(stream, Instant::now());
                    }
                    // Otherwise `stream` drops here, closing the dirty socket.
                    return Ok(answer);
                }
                Err(error) => {
                    // The stream is not returned to the pool; it drops at the
                    // end of this iteration.
                    if reused && !retried && Self::is_stale_socket_error(&error) {
                        retried = true;
                        eprintln!(
                            "integrate: {what}: the pooled keep-alive socket was stale \
                             ({error}); opening one fresh connection and retrying once"
                        );
                        continue;
                    }
                    return Err(io_fault(&what, &error));
                }
            }
        }
    }

    /// Runs one HTTP exchange on an already connected `stream`: writes the
    /// head (keep-alive, optional `Expect`), performs the interim handshake
    /// for large uploads, sends the body and reads the framed final answer.
    /// Every I/O or framing failure is returned as its `io::Error` so
    /// [`Self::call`] can classify a stale reused socket.
    fn exchange(
        &self,
        stream: &TcpStream,
        method: &str,
        target: &str,
        upload: Upload<'_>,
        deadline: Instant,
        stopped: Stopped<'_>,
    ) -> std::io::Result<AdminAnswer> {
        use std::fmt::Write as _;
        use std::io::Write as _;
        let (len, mut body): (Option<u64>, Box<dyn std::io::Read + '_>) = match upload {
            Upload::Empty => (None, Box::new(std::io::empty())),
            Upload::Bytes(bytes) => (Some(bytes.len() as u64), Box::new(bytes)),
            Upload::File(path) => {
                let opened = (|| -> std::io::Result<(std::fs::File, u64)> {
                    let file = std::fs::File::open(path)?;
                    let len = file.metadata()?.len();
                    Ok((file, len))
                })()
                .map_err(|error| {
                    // A missing/unreadable upload file is a permanent caller
                    // fault (the old `call` mapped it to BridgeFault::Permanent
                    // with the path); InvalidData keeps `io_fault` permanent
                    // and is never classified as a stale socket.
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("{}: {error}", path.display()),
                    )
                })?;
                let (file, len) = opened;
                (Some(len), Box::new(file.take(len)))
            }
        };
        let mut writer = Deadlined::new(stream, deadline, stopped);
        let mut reader = std::io::BufReader::new(Deadlined::new(stream, deadline, stopped));
        // Only large uploads pay the 100-continue round trip; small bodies
        // (manifest JSON, tiny artifacts) go out with the head.
        let expect_continue = len.is_some_and(|len| len >= ADMIN_EXPECT_MIN_BYTES);
        let mut head = format!(
            "{method} {target} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\n\
             Connection: keep-alive\r\n",
            self.addr, self.token
        );
        if let Some(len) = len {
            let _ = write!(head, "Content-Length: {len}\r\n");
            if expect_continue {
                let _ = write!(head, "Expect: 100-continue\r\n");
            }
        }
        head.push_str("\r\n");
        writer.write_all(head.as_bytes())?;
        writer.flush()?;
        let Some(len) = len else {
            return Self::answer(&mut reader, method == "HEAD");
        };
        if expect_continue {
            match Self::interim(&mut reader, deadline) {
                Ok(Interim::Final(answer)) => {
                    // The server refused before the body; the answer is fully
                    // framed. Do not half-close a possibly reusable socket:
                    // the reuse decision (and the server's own close) handles
                    // teardown.
                    return Ok(answer);
                }
                Ok(Interim::Continue | Interim::Silent) => {}
                Err(error) => return Err(error),
            }
        }
        let sent = Self::send(&mut writer, &mut body, len);
        if sent.is_err() {
            // The socket is dirty; the caller drops it on error.
            let _ = stream.shutdown(std::net::Shutdown::Write);
        }
        match (Self::answer(&mut reader, false), sent) {
            (Ok(answer), _) => Ok(answer),
            (Err(_), Err(send_error)) => Err(send_error),
            (Err(answer_error), Ok(())) => Err(answer_error),
        }
    }

    /// Whether a fully read answer leaves the socket clean for reuse: the
    /// answer must be a final (< 500) HTTP response without a
    /// `Connection: close` directive. `HTTP/1.0` answers fail the strict
    /// status-line parser before this point and their socket is dropped.
    fn socket_reusable(answer: &AdminAnswer) -> bool {
        if answer.status >= 500 {
            return false;
        }
        !answer.headers.iter().any(|(name, value)| {
            name.eq_ignore_ascii_case("Connection")
                && value
                    .split(',')
                    .any(|token| token.trim().eq_ignore_ascii_case("close"))
        })
    }

    /// I/O errors that mean a pooled idle socket was closed/reset by the
    /// peer and a fresh connection may transparently replace it.
    fn is_stale_socket_error(error: &std::io::Error) -> bool {
        matches!(
            error.kind(),
            std::io::ErrorKind::UnexpectedEof
                | std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::BrokenPipe
                | std::io::ErrorKind::ConnectionAborted
        )
    }

    /// A connection to the bridge within [`ADMIN_CONNECT`] (and `deadline`),
    /// tried in short slices ([`ADMIN_CONNECT_SLICE`]) so a stop is seen
    /// between them ([`stopped_error`]).
    fn connect(&self, deadline: Instant, stopped: Stopped<'_>) -> std::io::Result<TcpStream> {
        let until = deadline.min(Instant::now() + ADMIN_CONNECT);
        loop {
            if stopped() {
                return Err(stopped_error());
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "connecting took too long",
                ));
            }
            match TcpStream::connect_timeout(&self.addr, left.min(ADMIN_CONNECT_SLICE)) {
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    ) => {}
                other => return other,
            }
        }
    }

    /// What comes first after a `PUT`'s head: the whole of it (a status
    /// line and every header) within [`ADMIN_CONTINUE`] (and the deadline),
    /// or nothing at all (then the body goes anyway); bytes that begin an
    /// answer but do not finish its head in time are an error, and no body
    /// is sent. A `100 Continue` must frame no body of its own.
    fn interim(reader: &mut AdminReader<'_>, deadline: Instant) -> std::io::Result<Interim> {
        use std::io::BufRead as _;
        reader
            .get_ref()
            .until
            .set(deadline.min(Instant::now() + ADMIN_CONTINUE));
        let waited = match reader.fill_buf() {
            Ok([]) => Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "the bridge closed before answering",
            )),
            Ok(_) => Self::head(reader).map(Some),
            Err(error) if error.kind() == std::io::ErrorKind::TimedOut => Ok(None),
            Err(error) => Err(error),
        };
        reader.get_ref().until.set(deadline);
        match waited? {
            None => Ok(Interim::Silent),
            Some((100, headers)) => {
                Self::interim_framing(&headers)?;
                Ok(Interim::Continue)
            }
            Some((status, headers)) => {
                Self::finish(reader, status, headers, false).map(Interim::Final)
            }
        }
    }

    /// A `100 Continue` frames nothing: no `Transfer-Encoding`, and at most
    /// one `Content-Length`, of 0.
    fn interim_framing(headers: &[(String, String)]) -> std::io::Result<()> {
        let bad = |why: &str| std::io::Error::new(std::io::ErrorKind::InvalidData, why.to_string());
        let named = |name: &str| {
            headers
                .iter()
                .filter(|(field, _)| field.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
                .collect::<Vec<_>>()
        };
        if !named("Transfer-Encoding").is_empty() {
            return Err(bad("a 100 Continue with a Transfer-Encoding"));
        }
        match named("Content-Length").as_slice() {
            [] | ["0"] => Ok(()),
            _ => Err(bad("a 100 Continue with a body's length")),
        }
    }

    /// The body, exactly `len` bytes of it.
    fn send(
        writer: &mut Deadlined<'_>,
        body: &mut dyn std::io::Read,
        len: u64,
    ) -> std::io::Result<()> {
        use std::io::Write as _;
        let mut out = std::io::BufWriter::with_capacity(256 * 1024, writer);
        let copied = std::io::copy(body, &mut out)?;
        if copied != len {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "the upload changed while it was sent",
            ));
        }
        out.flush()
    }

    /// A status line and its headers.
    fn head(reader: &mut AdminReader<'_>) -> std::io::Result<(u16, Vec<(String, String)>)> {
        use std::io::BufRead as _;
        let bad = |why: &str| std::io::Error::new(std::io::ErrorKind::InvalidData, why.to_string());
        let mut limited = std::io::Read::take(&mut *reader, 16 * 1024);
        let mut line = String::new();
        if limited.read_line(&mut line)? == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "the bridge closed before answering",
            ));
        }
        let status = Self::status_line(&line).ok_or_else(|| bad("not an HTTP status line"))?;
        let mut headers = Vec::new();
        loop {
            line.clear();
            limited.read_line(&mut line)?;
            // Every line ends in CRLF; a lone CR, a bare LF or a line cut
            // off (the end of the stream, the head's bound) is malformed.
            let text = line
                .strip_suffix("\r\n")
                .ok_or_else(|| bad("the answer's head ended early"))?;
            if text.is_empty() {
                return Ok((status, headers));
            }
            if text.contains('\r') {
                return Err(bad("a header line"));
            }
            let (name, value) = text.split_once(':').ok_or_else(|| bad("a header line"))?;
            // A field name is a token, exactly (RFC 9110 §5.1): no space
            // before the colon, none around it, never trimmed into one.
            if name.is_empty() || !name.bytes().all(Self::tchar) {
                return Err(bad("a header's name"));
            }
            // No control byte in a value (NUL, DEL, any below a space but
            // a tab).
            if value.bytes().any(|b| b == 0x7f || (b < 0x20 && b != b'\t')) {
                return Err(bad("a header's value"));
            }
            headers.push((
                name.to_string(),
                value.trim_matches([' ', '\t']).to_string(),
            ));
        }
    }

    /// Whether `b` may be in a token (RFC 9110 `tchar`).
    fn tchar(b: u8) -> bool {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'!' | b'#'
                    | b'$'
                    | b'%'
                    | b'&'
                    | b'\''
                    | b'*'
                    | b'+'
                    | b'-'
                    | b'.'
                    | b'^'
                    | b'_'
                    | b'`'
                    | b'|'
                    | b'~'
            )
    }

    /// The status of a status line, strictly: `HTTP/1.1`, a space, exactly
    /// three digits, then a space (and a reason with no control byte: NUL,
    /// DEL, CR, LF or any below a space but a tab) or the line's CRLF.
    fn status_line(line: &str) -> Option<u16> {
        let line = line.strip_suffix("\r\n")?;
        let rest = line.strip_prefix("HTTP/1.1 ")?;
        let code = rest.get(..3)?;
        let after = rest.get(3..)?;
        if !code.bytes().all(|b| b.is_ascii_digit())
            || !(after.is_empty() || after.starts_with(' '))
            || after.bytes().any(|b| b == 0x7f || (b < 0x20 && b != b'\t'))
        {
            return None;
        }
        code.parse().ok()
    }

    /// The final answer on `reader` (a stray `100 Continue` skipped).
    fn answer(reader: &mut AdminReader<'_>, head_only: bool) -> std::io::Result<AdminAnswer> {
        loop {
            let (status, headers) = Self::head(reader)?;
            if status != 100 {
                return Self::finish(reader, status, headers, head_only);
            }
            Self::interim_framing(&headers)?;
        }
    }

    /// The length an answer's `headers` frame its body with: exactly one
    /// `Content-Length` of digits (none at all is `None`), never a
    /// `Transfer-Encoding`.
    fn body_length(headers: &[(String, String)]) -> std::io::Result<Option<u64>> {
        let bad = |why: &str| std::io::Error::new(std::io::ErrorKind::InvalidData, why.to_string());
        let named = |name: &str| {
            headers
                .iter()
                .filter(|(field, _)| field.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
                .collect::<Vec<_>>()
        };
        if !named("Transfer-Encoding").is_empty() {
            return Err(bad("an answer with a Transfer-Encoding"));
        }
        let lengths = named("Content-Length");
        if lengths.len() > 1 {
            return Err(bad("an answer with a repeated Content-Length"));
        }
        // A length is digits, whether a body follows or not (a `HEAD`).
        lengths
            .first()
            .map(|value| {
                Some(*value)
                    .filter(|value| !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()))
                    .and_then(|value| value.parse::<u64>().ok())
                    .ok_or_else(|| bad("an answer with a malformed Content-Length"))
            })
            .transpose()
    }

    /// An answer's body: framed by exactly one `Content-Length` of digits,
    /// never by a `Transfer-Encoding`; none for a `HEAD`.
    fn finish(
        reader: &mut AdminReader<'_>,
        status: u16,
        headers: Vec<(String, String)>,
        head_only: bool,
    ) -> std::io::Result<AdminAnswer> {
        let bad = |why: &str| std::io::Error::new(std::io::ErrorKind::InvalidData, why.to_string());
        let length = Self::body_length(&headers)?;
        let mut answer = AdminAnswer {
            status,
            headers: Vec::new(),
            body: Vec::new(),
        };
        if !head_only {
            let len = length.ok_or_else(|| bad("an answer without one Content-Length"))?;
            if len > ADMIN_MAX_ANSWER {
                return Err(bad("an answer over 64 MiB"));
            }
            std::io::Read::take(&mut *reader, len).read_to_end(&mut answer.body)?;
            if answer.body.len() as u64 != len {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "the answer's body ended early",
                ));
            }
        }
        answer.headers = headers;
        Ok(answer)
    }

    fn artifact_target(digest: &Digest) -> String {
        format!("/internal/v1/artifacts/{digest}")
    }

    /// The size of the gateway's artifact `digest` (its mtime refreshed
    /// there), or None when it holds none.
    #[cfg(test)]
    pub(super) fn head_artifact(
        &self,
        digest: &Digest,
        deadline: Instant,
    ) -> Result<Option<u64>, BridgeFault> {
        self.head_artifact_while(digest, deadline, &never_stopped)
    }

    /// The size of the gateway's artifact `digest` (its mtime refreshed
    /// there), or None when it holds none; a stop ends the `HEAD` at once.
    fn head_artifact_while(
        &self,
        digest: &Digest,
        deadline: Instant,
        stopped: Stopped<'_>,
    ) -> Result<Option<u64>, BridgeFault> {
        let target = Self::artifact_target(digest);
        let what = format!("the admin bridge HEAD {target}");
        let answer = self.call("HEAD", &target, Upload::Empty, deadline, stopped)?;
        match answer.status {
            200 => answer
                .header(ADMIN_ARTIFACT_SIZE)
                .filter(|size| size.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|size| size.parse().ok())
                .map(Some)
                .ok_or_else(|| BridgeFault::Permanent(format!("{what}: no size"))),
            404 => Ok(None),
            _ => Err(answer.fault(&what)),
        }
    }

    /// Client-side per-attempt deadline budget for publishing an artifact of `size` bytes.
    pub(super) fn publish_budget(size: u64) -> Duration {
        ADMIN_IO + Duration::from_secs(size / ADMIN_PUBLISH_MIN_BYTES_PER_SEC)
    }

    /// `file` as the artifact `published`: skipped when the gateway holds
    /// it whole already (a cache hit), uploaded otherwise; each try gets a
    /// deadline of its size at 32 KiB/s at the least. A `400 short_body`
    /// (the body ended short of Content-Length on a cut tunnel/reset or at
    /// the bridge's body deadline) is retried on a fresh connection up to
    /// [`ADMIN_PUBLISH_TRIES`] times: the PUT is content-addressed and
    /// idempotent and the gateway stored nothing for the short try. Any
    /// other answer, and the last short-body verdict, is returned with the
    /// bridge's own diagnostic unchanged.
    pub(super) fn publish(
        &self,
        file: &Path,
        published: &Published,
        stopped: Stopped<'_>,
    ) -> Result<(), String> {
        let target = Self::artifact_target(&published.digest);
        let what = format!("the admin bridge PUT {target}");
        let mut pause = ADMIN_RETRY_FIRST;
        for attempt in 1..=ADMIN_PUBLISH_TRIES {
            if stopped() {
                return Err(STOPPED.to_string());
            }
            // A fresh absolute budget per try: a slow or cut first
            // connection must not starve the retry's stream.
            let deadline = Instant::now() + Self::publish_budget(published.size);
            if self
                .head_artifact_while(&published.digest, deadline, stopped)
                .map_err(|fault| fault.to_string())?
                == Some(published.size)
            {
                return Ok(());
            }
            let answer = self
                .call("PUT", &target, Upload::File(file), deadline, stopped)
                .map_err(|fault| fault.to_string())?;
            if answer.status == 200 {
                return Ok(());
            }
            let fault = answer.fault(&what);
            if !answer.is_short_body() || attempt == ADMIN_PUBLISH_TRIES {
                return Err(fault.to_string());
            }
            eprintln!(
                "integrate: {fault}; publish try {attempt} of {ADMIN_PUBLISH_TRIES} ended \
                 short_body; retry in {} ms",
                pause.as_millis()
            );
            let until = Instant::now() + pause;
            while Instant::now() < until {
                if stopped() {
                    return Err(STOPPED.to_string());
                }
                std::thread::sleep(
                    ADMIN_SLICE.min(until.saturating_duration_since(Instant::now())),
                );
            }
            pause = (pause * 2).min(ADMIN_RETRY_MOST);
        }
        unreachable!("the publish loop returns on every attempt")
    }

    /// The registry manifest's bytes, put where the gateway serves them.
    pub(super) fn put_manifest(&self, bytes: &[u8], stopped: Stopped<'_>) -> Result<(), String> {
        let target = "/internal/v1/registry-manifest";
        let answer = self
            .call(
                "PUT",
                target,
                Upload::Bytes(bytes),
                Instant::now() + ADMIN_IO,
                stopped,
            )
            .map_err(|fault| fault.to_string())?;
        if answer.status == 200 {
            Ok(())
        } else {
            Err(answer
                .fault(&format!("the admin bridge PUT {target}"))
                .to_string())
        }
    }

    /// One file of a stored result.
    fn result_file(
        &self,
        job_id: &str,
        lease_epoch: i64,
        file: &str,
        deadline: Instant,
        stopped: Stopped<'_>,
    ) -> Result<Vec<u8>, BridgeFault> {
        let target = format!("/internal/v1/results/{job_id}.{lease_epoch}/{file}");
        let answer = self.call("GET", &target, Upload::Empty, deadline, stopped)?;
        match answer.status {
            200 => Ok(answer.body),
            _ => Err(answer.fault(&format!("the admin bridge GET {target}"))),
        }
    }

    /// One try of [`read_stored`] over the bridge: the bridge's trouble, or
    /// what the stored files themselves say ([`Unread::Unreadable`] when
    /// they are not the whole result).
    fn try_read_stored(
        &self,
        job_id: &str,
        lease_epoch: i64,
        deadline: Instant,
        stopped: Stopped<'_>,
    ) -> Result<Stored, ReadFault> {
        let line = self.result_file(job_id, lease_epoch, "meta.json", deadline, stopped)?;
        let meta = stored_meta(&line, job_id, lease_epoch).map_err(ReadFault::Corrupt)?;
        let log = self.result_file(job_id, lease_epoch, "log", deadline, stopped)?;
        bound_log(meta, log).map_err(ReadFault::Corrupt)
    }

    /// [`read_stored`] over the bridge. Only evidence against the result
    /// itself (a file of it `404`, its files not the whole result) is the
    /// node's ([`Unread::Unreadable`]); transient trouble is tried again (a
    /// pause doubling from [`ADMIN_RETRY_FIRST`]) until `deadline`, and any
    /// other trouble of the bridge's is [`Unread::Unreached`]. A stop is
    /// looked at before every try and through every wait and pause, and
    /// ends the read at once ([`Unread::Stopped`]).
    pub(super) fn read_stored(
        &self,
        job_id: &str,
        lease_epoch: i64,
        deadline: Instant,
        stopped: Stopped<'_>,
    ) -> Result<Stored, Unread> {
        let mut pause = ADMIN_RETRY_FIRST;
        loop {
            if stopped() {
                return Err(Unread::Stopped);
            }
            let why = match self.try_read_stored(job_id, lease_epoch, deadline, stopped) {
                // A stop as the read ends: the result is never judged.
                _ if stopped() => return Err(Unread::Stopped),
                Ok(stored) => return Ok(stored),
                Err(ReadFault::Corrupt(why) | ReadFault::Bridge(BridgeFault::Absent(why))) => {
                    return Err(Unread::Unreadable(why));
                }
                Err(ReadFault::Bridge(BridgeFault::Permanent(why))) => {
                    return Err(Unread::Unreached(why));
                }
                Err(ReadFault::Bridge(BridgeFault::Transient(why))) => why,
            };
            if Instant::now() + pause >= deadline {
                return Err(Unread::Unreached(why));
            }
            eprintln!("integrate: {why}; read again in {} ms", pause.as_millis());
            let until = Instant::now() + pause;
            while Instant::now() < until {
                if stopped() {
                    return Err(Unread::Stopped);
                }
                std::thread::sleep(
                    ADMIN_SLICE.min(until.saturating_duration_since(Instant::now())),
                );
            }
            pause = (pause * 2).min(ADMIN_RETRY_MOST);
        }
    }

    /// `GET target`, its `200` body streamed into `into` (never held in
    /// memory): its length, or `None`, nothing written, when the body is
    /// longer than `limit`. Any other status is the answer's fault.
    fn download(
        &self,
        target: &str,
        into: &mut std::fs::File,
        limit: u64,
        deadline: Instant,
        stopped: Stopped<'_>,
    ) -> Result<Option<u64>, BridgeFault> {
        use std::io::Write as _;
        let what = format!("the admin bridge GET {target}");
        if deadline.saturating_duration_since(Instant::now()).is_zero() {
            return Err(BridgeFault::Transient(format!(
                "{what}: its deadline passed"
            )));
        }
        let stream = self
            .connect(deadline, stopped)
            .map_err(|error| io_fault(&what, &error))?;
        let mut writer = Deadlined::new(&stream, deadline, stopped);
        let mut reader = std::io::BufReader::new(Deadlined::new(&stream, deadline, stopped));
        let head = format!(
            "GET {target} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\n\
             Connection: close\r\n\r\n",
            self.addr, self.token
        );
        writer
            .write_all(head.as_bytes())
            .and_then(|()| writer.flush())
            .map_err(|error| io_fault(&what, &error))?;
        let (status, headers) = loop {
            let (status, headers) = Self::head(&mut reader).map_err(|e| io_fault(&what, &e))?;
            if status != 100 {
                break (status, headers);
            }
            Self::interim_framing(&headers).map_err(|error| io_fault(&what, &error))?;
        };
        if status != 200 {
            let answer = Self::finish(&mut reader, status, headers, false)
                .map_err(|error| io_fault(&what, &error))?;
            return Err(answer.fault(&what));
        }
        let length = Self::body_length(&headers)
            .map_err(|error| io_fault(&what, &error))?
            .ok_or_else(|| BridgeFault::Permanent(format!("{what}: no Content-Length")))?;
        if length > limit {
            return Ok(None);
        }
        let copied = std::io::copy(&mut std::io::Read::take(&mut reader, length), into)
            .map_err(|error| io_fault(&what, &error))?;
        if copied != length {
            let ended = std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "the answer's body ended early",
            );
            return Err(io_fault(&what, &ended));
        }
        Ok(Some(length))
    }

    /// An agent job's stored result copied into `staging` (AR-5C
    /// collection): its `meta.json` and `log`, and the bundle its metadata
    /// names streamed to a file there, at most [`Limit::ResultBundle`] (a
    /// longer one is left out, so the bundle's check refuses the result).
    /// Metadata or log the gateway does not hold (`404`) is
    /// [`Unread::Unreadable`]; the bridge's trouble is [`Unread::Unreached`].
    pub(super) fn agent_result(
        &self,
        job_id: &str,
        lease_epoch: i64,
        staging: &Path,
    ) -> Result<(), Unread> {
        let deadline = Instant::now() + ADMIN_IO;
        let stopped: Stopped<'_> = &|| false;
        let unreached = |fault: BridgeFault| match fault {
            BridgeFault::Absent(why) => Unread::Unreadable(why),
            BridgeFault::Transient(why) | BridgeFault::Permanent(why) => Unread::Unreached(why),
        };
        let line = self
            .result_file(job_id, lease_epoch, "meta.json", deadline, stopped)
            .map_err(unreached)?;
        let log = self
            .result_file(job_id, lease_epoch, "log", deadline, stopped)
            .map_err(unreached)?;
        let local =
            |error: std::io::Error| Unread::Unreached(format!("{}: {error}", staging.display()));
        std::fs::create_dir_all(staging).map_err(local)?;
        std::fs::write(staging.join("meta.json"), &line).map_err(local)?;
        std::fs::write(staging.join("log"), &log).map_err(local)?;
        let named = ResultMeta::parse(line.strip_suffix(b"\n").unwrap_or(&line))
            .map_or(0, |meta| meta.bundle_bytes());
        if named == 0 {
            return Ok(());
        }
        let path = staging.join("bundle");
        let mut file = std::fs::File::create_new(&path).map_err(local)?;
        let target = format!("/internal/v1/results/{job_id}.{lease_epoch}/bundle");
        let limit = spawn_core::node_proto::Limit::ResultBundle.bytes() as u64;
        match self.download(&target, &mut file, limit, deadline, stopped) {
            Ok(Some(_)) => Ok(()),
            // Over the limit, or none: no bundle, which its check refuses.
            Ok(None) | Err(BridgeFault::Absent(_)) => {
                drop(file);
                std::fs::remove_file(&path).map_err(local)
            }
            Err(fault) => Err(unreached(fault)),
        }
    }

    /// One page of the names of the results the gateway's spool holds
    /// (`GET /internal/v1/results[?after=<after>]`, `<job>.<epoch>` each,
    /// at most the gateway's page): what a sweep removes once the ledger
    /// settled it, whatever the ledger kept of it. A page that is not one
    /// ([`page_problem`]: a name that is no result's, names not ascending
    /// past `after`, a next name other than the page's last) is the
    /// gateway's fault, never followed: a cursor never skips a result.
    pub(super) fn list_results_page(
        &self,
        after: Option<&str>,
        deadline: Instant,
        stopped: Stopped<'_>,
    ) -> Result<ResultsPage, BridgeFault> {
        #[derive(serde::Deserialize)]
        struct Listed {
            results: Vec<String>,
            #[serde(default)]
            next_after: Option<String>,
        }
        let target = after.map_or_else(
            || "/internal/v1/results".to_string(),
            |name| format!("/internal/v1/results?after={name}"),
        );
        let what = format!("the admin bridge GET {target}");
        let answer = self.call("GET", &target, Upload::Empty, deadline, stopped)?;
        if answer.status != 200 {
            return Err(answer.fault(&what));
        }
        let listed = serde_json::from_slice::<Listed>(&answer.body)
            .map_err(|error| BridgeFault::Permanent(format!("{what}: {error}")))?;
        if let Some(problem) = page_problem(after, &listed.results, listed.next_after.as_deref()) {
            return Err(BridgeFault::Permanent(format!("{what}: {problem}")));
        }
        Ok(ResultsPage {
            names: listed.results,
            next_after: listed.next_after,
        })
    }

    /// Every name of the results the gateway's spool holds:
    /// [`Self::list_results_page`] page after page.
    #[cfg(test)]
    pub(super) fn list_results(
        &self,
        deadline: Instant,
        stopped: Stopped<'_>,
    ) -> Result<Vec<String>, BridgeFault> {
        let mut names = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let page = self.list_results_page(after.as_deref(), deadline, stopped)?;
            names.extend(page.names);
            match page.next_after {
                Some(next) => after = Some(next),
                None => return Ok(names),
            }
        }
    }

    /// The gateway's directory of a result removed (gone already is fine).
    pub(super) fn delete_result(
        &self,
        job_id: &str,
        lease_epoch: i64,
        deadline: Instant,
        stopped: Stopped<'_>,
    ) -> Result<(), BridgeFault> {
        let target = format!("/internal/v1/results/{job_id}.{lease_epoch}");
        let answer = self.call("DELETE", &target, Upload::Empty, deadline, stopped)?;
        match answer.status {
            200 | 404 => Ok(()),
            _ => Err(answer.fault(&format!("the admin bridge DELETE {target}"))),
        }
    }
}

/// A fresh name for a scratch file or directory (this process, a counter
/// and the time), never reused.
fn unique(tag: &str) -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    format!(
        ".{tag}-{}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        super::now_ms()
    )
}

/// The sha256 of a file, streamed, and its size.
fn hash_file(path: &Path) -> std::io::Result<(String, u64)> {
    hash_reader(&mut std::fs::File::open(path)?)
}

/// The sha256 (hex) and size of what `reader` reads to its end.
fn hash_reader(reader: &mut impl std::io::Read) -> std::io::Result<(String, u64)> {
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    let mut size = 0u64;
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        size += read as u64;
    }
    Ok((hex(&hasher.finalize()), size))
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

/// A command's failure, in one line.
fn ran(command: &mut Command, what: &str) -> Result<Vec<u8>, String> {
    let output = command
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("cannot run {what}: {error}"))?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(format!(
            "{what} failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

fn touch_mtime(path: &Path) -> std::io::Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)?
        .set_modified(SystemTime::now())
}

/// The artifact directory: content-addressed files the gateway serves, and
/// the integrator's small caches of what it already wrote. Through the
/// admin bridge, `root` is this host's staging directory instead: an
/// artifact is made and hashed there, uploaded unless the gateway holds it
/// already, and removed; only the caches stay.
#[derive(Clone, Debug)]
pub(super) struct Artifacts {
    root: PathBuf,
    /// The gateway's admin bridge, when it does not share `root`.
    bridge: Option<AdminBridge>,
}

/// Classification of one D6 bundle scratch attempt, letting
/// [`Artifacts::export_d6_bundle`] retry a failed alternates-assisted
/// `git bundle create` exactly once against the complete CAS-only view.
enum D6BundleAttemptError {
    /// The border refs were exported and the scratch repo removed, but
    /// `git bundle create` failed: the borrowed mirror may be incomplete
    /// (a missing intermediate ancestor with no `shallow` marker).
    BundleCreate(String),
    /// Scratch setup or border export failed; switching object view does
    /// not address the cause.
    Fatal(String),
}

impl D6BundleAttemptError {
    fn into_message(self) -> String {
        match self {
            Self::BundleCreate(message) | Self::Fatal(message) => message,
        }
    }
}

/// Validate the controller-relative place the scenario set is packed at.
/// The path must be relative, non-empty and contain only normal components:
/// an absolute root or a `..`/prefix component would make the pax member
/// escape the controller stage. The production publish entry must enforce
/// the same check the test-only pack entry always had (round-3 review P2).
fn validate_scenarios_at(scenarios_at: &Path) -> Result<(), String> {
    if scenarios_at.is_absolute()
        || scenarios_at
            .components()
            .any(|part| !matches!(part, std::path::Component::Normal(_)))
        || scenarios_at.as_os_str().is_empty()
    {
        return Err(format!(
            "the scenarios' place {} is not a relative path",
            scenarios_at.display()
        ));
    }
    Ok(())
}

impl Artifacts {
    /// The directory the gateway serves, shared with it.
    pub(super) fn new(root: PathBuf) -> Self {
        Self { root, bridge: None }
    }

    /// Artifacts staged in `staging` and published through `bridge`.
    pub(super) fn bridged(staging: PathBuf, bridge: AdminBridge) -> Self {
        Self {
            root: staging,
            bridge: Some(bridge),
        }
    }

    /// Where the artifact of `digest` lives: `<root>/<algo>/<2 hex>/<hex>`.
    pub(super) fn path_of(&self, digest: &Digest) -> PathBuf {
        self.root
            .join(digest.algo().name())
            .join(digest.shard())
            .join(digest.hex())
    }

    /// A scratch path inside the directory (same filesystem: a rename
    /// moves it into place whole).
    fn scratch(&self, tag: &str) -> Result<PathBuf, String> {
        let dir = self.root.join(".tmp");
        std::fs::create_dir_all(&dir).map_err(|error| format!("{}: {error}", dir.display()))?;
        Ok(dir.join(unique(tag)))
    }

    /// Move `file` (a scratch file of this directory) into place by its
    /// digest; an artifact already there is replaced atomically so its mtime
    /// refreshes to now on reuse. Through the bridge, `file` is uploaded
    /// unless the gateway holds it already (its `HEAD` refreshes the mtime
    /// there) and removed here.
    pub(super) fn put_file(&self, file: &Path, stopped: Stopped<'_>) -> Result<Published, String> {
        // Staged for the bridge, the file never stays: removed however
        // hashing or publishing it ends.
        let _staged = self.bridge.as_ref().map(|_| Discard(file));
        let (hex, size) =
            hash_file(file).map_err(|error| format!("{}: {error}", file.display()))?;
        let digest = Digest::parse(&format!("sha256:{hex}"))
            .map_err(|error| format!("digest: {error:?}"))?;
        if let Some(bridge) = &self.bridge {
            let published = Published { digest, size };
            bridge.publish(file, &published, stopped)?;
            return Ok(published);
        }
        let target = self.path_of(&digest);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("{}: {error}", parent.display()))?;
        }
        let _ = touch_mtime(file);
        std::fs::rename(file, &target).map_err(|error| format!("{}: {error}", target.display()))?;
        Ok(Published { digest, size })
    }

    /// A copy of what `file` reads (a descriptor its caller opened and
    /// checked, [`open_regular_within`]) as an artifact: what a node fetches
    /// by a digest the job names, such as the controller's web lockfile
    /// (`web/package-lock.json` or `web/pnpm-lock.yaml`, detected by
    /// [`open_web_lock`]) for `requires.web_lock`. The bytes published
    /// are the ones that descriptor reads, never a path opened again, so
    /// nothing swapped in after the check is published instead.
    pub(super) fn put_open_copy(
        &self,
        file: &mut std::fs::File,
        stopped: Stopped<'_>,
    ) -> Result<Published, String> {
        let scratch = self.scratch("copy")?;
        let copied = std::fs::File::create(&scratch)
            .and_then(|mut out| std::io::copy(file, &mut out).map(|_| ()));
        if let Err(error) = copied {
            let _ = std::fs::remove_file(&scratch);
            return Err(format!("{}: {error}", scratch.display()));
        }
        self.put_file(&scratch, stopped)
    }

    /// `bytes` (a context pack's archive, made in memory) as an artifact,
    /// through a scratch file of this directory ([`Self::put_file`]).
    pub(super) fn put_bytes(
        &self,
        bytes: &[u8],
        stopped: Stopped<'_>,
    ) -> Result<Published, String> {
        let scratch = self.scratch("bytes")?;
        if let Err(error) = std::fs::write(&scratch, bytes) {
            let _ = std::fs::remove_file(&scratch);
            return Err(format!("{}: {error}", scratch.display()));
        }
        self.put_file(&scratch, stopped)
    }

    /// [`Self::put_open_copy`] of `file`, opened here.
    #[cfg(test)]
    pub(super) fn put_copy(&self, file: &Path, stopped: Stopped<'_>) -> Result<Published, String> {
        let mut opened =
            std::fs::File::open(file).map_err(|error| format!("{}: {error}", file.display()))?;
        self.put_open_copy(&mut opened, stopped)
    }

    fn cache_path(&self, kind: &str, key: &str) -> PathBuf {
        self.root.join(".cache").join(format!("{kind}-{key}"))
    }

    /// What a cache entry names, when its artifact is still there whole.
    /// Refreshes the mtime of both the blob and cache entry on hit so
    /// concurrent `spawn gc` cannot mistake a reused artifact for an orphan.
    /// Through the bridge, "still there" is the gateway's `HEAD` (which
    /// refreshes the mtime there), which a stop ends at once: then an
    /// error, never a miss (nothing is rebuilt or uploaded for a judging
    /// that was stopped).
    fn cached(
        &self,
        kind: &str,
        key: &str,
        stopped: Stopped<'_>,
    ) -> Result<Option<Published>, String> {
        if stopped() {
            return Err(STOPPED.to_string());
        }
        let cache_path = self.cache_path(kind, key);
        let Some((digest, size)) = std::fs::read_to_string(&cache_path).ok().and_then(|text| {
            let mut words = text.split_whitespace();
            let digest = Digest::parse(words.next()?).ok()?;
            let size: u64 = words.next()?.parse().ok()?;
            Some((digest, size))
        }) else {
            return Ok(None);
        };
        if let Some(bridge) = &self.bridge {
            let headed = bridge.head_artifact_while(&digest, Instant::now() + ADMIN_IO, stopped);
            if stopped() {
                return Err(STOPPED.to_string());
            }
            return Ok(match headed {
                Ok(Some(present)) if present == size => {
                    let _ = touch_mtime(&cache_path);
                    Some(Published { digest, size })
                }
                Ok(_) => None,
                Err(error) => {
                    eprintln!("integrate: {error}");
                    None
                }
            });
        }
        let artifact_path = self.path_of(&digest);
        if let Err(err) = touch_mtime(&artifact_path)
            && err.kind() == std::io::ErrorKind::NotFound
        {
            return Ok(None);
        }
        let Ok(meta) = std::fs::metadata(&artifact_path) else {
            return Ok(None);
        };
        if meta.len() != size {
            return Ok(None);
        }
        let _ = touch_mtime(&cache_path);
        Ok(Some(Published { digest, size }))
    }

    fn remember(&self, kind: &str, key: &str, published: &Published) {
        let path = self.cache_path(kind, key);
        let Some(parent) = path.parent() else {
            return;
        };
        if std::fs::create_dir_all(parent).is_err() {
            return;
        }
        let scratch = parent.join(unique("entry"));
        if std::fs::write(
            &scratch,
            format!("{} {}\n", published.digest, published.size),
        )
        .is_ok()
        {
            let _ = std::fs::rename(&scratch, &path);
        }
    }

    /// A bare repository of refs alone, its objects borrowed from `repo`
    /// (`git bundle` wants refs, not bare ids), with `refs` set; removed by
    /// the caller.
    fn refs_repo(&self, repo: &Path, refs: &[(&str, &str)]) -> Result<PathBuf, String> {
        let objects = ran(
            crate::sources::controller_git()
                .arg("--git-dir")
                .arg(repo)
                .args(["rev-parse", "--absolute-git-dir"]),
            "git rev-parse",
        )?;
        let objects = PathBuf::from(String::from_utf8_lossy(&objects).trim()).join("objects");
        let dir = self.scratch("refs")?;
        let result = (|| {
            ran(
                crate::sources::controller_git()
                    .args(["init", "-q", "--bare"])
                    .arg(&dir),
                "git init",
            )?;
            std::fs::write(
                dir.join("objects/info/alternates"),
                [objects.as_os_str().as_bytes(), b"\n"].concat(),
            )
            .map_err(|error| format!("alternates: {error}"))?;
            for (name, commit) in refs {
                ran(
                    crate::sources::controller_git()
                        .arg("--git-dir")
                        .arg(&dir)
                        .args(["update-ref", name, commit]),
                    "git update-ref",
                )?;
            }
            Ok(())
        })();
        match result {
            Ok(()) => Ok(dir),
            Err(error) => {
                let _ = std::fs::remove_dir_all(&dir);
                Err(error)
            }
        }
    }

    fn make_bundle_held(
        &self,
        repo: &Path,
        refs: &[(&str, &str)],
        args: &[&str],
    ) -> Result<PathBuf, String> {
        let dir = self.refs_repo(repo, refs)?;
        let made = self.scratch("bundle").and_then(|out| {
            let created = ran(
                crate::sources::controller_git()
                    .arg("--git-dir")
                    .arg(&dir)
                    .args(["bundle", "create", "-q"])
                    .arg(&out)
                    .args(args)
                    .stdout(Stdio::null()),
                "git bundle create",
            );
            match created {
                Ok(_) => Ok(out),
                Err(error) => {
                    let _ = std::fs::remove_file(&out);
                    Err(error)
                }
            }
        });
        let _ = std::fs::remove_dir_all(&dir);
        made
    }

    fn bundle(
        &self,
        repo: &Path,
        refs: &[(&str, &str)],
        args: &[&str],
        stopped: Stopped<'_>,
    ) -> Result<Published, String> {
        // `repo`'s objects are read (through the refs repository borrowing
        // them) only while it is a repository of its own, held so no
        // publication swaps it meanwhile ([`crate::sources::hold_safe_mirror`]);
        // the hold ends with the bundle, before its upload.
        let hold = crate::sources::hold_safe_mirror(repo).map_err(|error| error.to_string())?;
        let made = self.make_bundle_held(repo, refs, args);
        drop(hold);
        self.put_file(&made?, stopped)
    }

    /// The `delta_bundle`: the candidate (`refs/gate/candidate`) with the
    /// base as its prerequisite; kilobytes. A candidate with nothing past
    /// the base has no delta.
    pub(super) fn delta_bundle(
        &self,
        repo: &Path,
        base: &str,
        candidate: &str,
        stopped: Stopped<'_>,
    ) -> Result<Published, String> {
        if base == candidate {
            return Err("the candidate is the base: no delta to ship".to_string());
        }
        self.bundle(
            repo,
            &[("refs/gate/candidate", candidate)],
            &["refs/gate/candidate", &format!("^{base}")],
            stopped,
        )
    }

    /// The `baseline_bundle`: the base's whole history
    /// (`refs/gate/base`), made once per base and cached.
    pub(super) fn baseline_bundle(
        &self,
        repo: &Path,
        base: &str,
        stopped: Stopped<'_>,
    ) -> Result<Published, String> {
        if let Some(published) = self.cached("baseline", base, stopped)? {
            return Ok(published);
        }
        let published = self.bundle(
            repo,
            &[("refs/gate/base", base)],
            &["refs/gate/base"],
            stopped,
        )?;
        self.remember("baseline", base, &published);
        Ok(published)
    }

    /// Canonicalize `mirror` and validate its object directory as a Git
    /// `objects/info/alternates` line. A Unix path is arbitrary bytes except
    /// NUL, but Git reads one path per line (and treats CR/LF as line
    /// structure), so a non-absolute path or one containing LF/CR/NUL is
    /// rejected fail closed BEFORE any alternates scratch repository is
    /// initialized. The returned path is later written byte-for-byte with a
    /// single trailing LF (no lossy UTF-8 conversion, no trimming).
    fn safe_alternates_objects(mirror: &Path) -> Result<PathBuf, String> {
        let canonical_mirror = std::fs::canonicalize(mirror)
            .map_err(|error| format!("unsafe bare mirror: canonicalize: {error}"))?;
        let mirror_objects = canonical_mirror.join("objects");
        let bytes = mirror_objects.as_os_str().as_bytes();
        if !bytes.starts_with(b"/")
            || bytes.contains(&b'\n')
            || bytes.contains(&b'\r')
            || bytes.contains(&b'\0')
        {
            return Err(
                "unsafe bare mirror: mirror objects path cannot be represented safely in Git alternates"
                    .to_string(),
            );
        }
        Ok(mirror_objects)
    }

    /// Initialize the fresh scratch bare repository at `dir` and write its
    /// `objects/info/alternates` line verbatim naming the already-validated
    /// `mirror_objects` store, so the border export and `git bundle create`
    /// see the commits the mirror already holds without re-streaming them
    /// from the local CAS.
    fn init_alternates_scratch(dir: &Path, mirror_objects: &Path) -> Result<(), String> {
        ran(
            crate::sources::controller_git()
                .args(["init", "-q", "--bare"])
                .arg(dir),
            "git init",
        )?;
        std::fs::create_dir_all(dir.join("objects/info"))
            .map_err(|error| format!("alternates dir: {error}"))?;
        let bytes = mirror_objects.as_os_str().as_bytes();
        std::fs::write(dir.join("objects/info/alternates"), [bytes, b"\n"].concat())
            .map_err(|error| format!("alternates: {error}"))?;
        Ok(())
    }

    /// Resolve the optional project mirror into the object view the D6
    /// export should use.
    ///
    /// - `None` (no mirror argument, or no mirror path on disk with a
    ///   non-link parent) means a CAS-only export: the whole plan is
    ///   streamed from D6+CAS into a fresh scratch repo.
    /// - A present mirror that passes [`crate::sources::hold_safe_mirror`]
    ///   and has no `shallow` boundary yields `Some((objects_dir, hold))`:
    ///   the scratch repo borrows the mirror's object store through
    ///   `objects/info/alternates`.
    /// - A present but unsafe mirror (symlink root/component, an existing
    ///   alternates pointer, invalid bare layout, or an unrepresentable
    ///   alternates path) is a strict fail-closed `Err("unsafe bare mirror:
    ///   ...")`; callers must NEVER fall back to CAS-only for it.
    /// - A mirror carrying a `shallow` file (or whose `shallow` metadata
    ///   cannot be read for an unexpected reason) is treated as an
    ///   incomplete history: the hold is released and the export runs
    ///   CAS-only, because classification would stop at the shallow tip and
    ///   bundle creation would miss the un-fetched parent.
    fn prepare_mirror_view(
        mirror: Option<&Path>,
    ) -> Result<Option<(PathBuf, crate::sources::MirrorHold)>, String> {
        let Some(repo) = mirror else {
            return Ok(None);
        };
        match std::fs::symlink_metadata(repo) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // A symlinked parent (e.g. `<root>/.sources` itself a link
                // to a dangling target) makes the final-component lstat fail
                // with NotFound even though a link is present. Route through
                // the strict layout gate so it fails closed as
                // `unsafe bare mirror` instead of a silent CAS fallback.
                let parent_is_link = repo
                    .parent()
                    .and_then(|parent| std::fs::symlink_metadata(parent).ok())
                    .is_some_and(|metadata| metadata.file_type().is_symlink());
                if parent_is_link {
                    drop(crate::sources::hold_safe_mirror(repo).map_err(|error| {
                        format!(
                            "unsafe bare mirror: {}",
                            bounded_diagnostic(&error.to_string(), 256)
                        )
                    })?);
                }
                Ok(None)
            }
            // Present (including a symlink itself) or an unexpected metadata
            // error: let hold_safe_mirror enforce the layout and fail closed
            // rather than silently exporting without it.
            Ok(_) | Err(_) => {
                let hold = crate::sources::hold_safe_mirror(repo).map_err(|error| {
                    format!(
                        "unsafe bare mirror: {}",
                        bounded_diagnostic(&error.to_string(), 256)
                    )
                })?;
                match std::fs::symlink_metadata(repo.join("shallow")) {
                    Ok(_) => {
                        // A `shallow` boundary marker: the mirror history is
                        // not complete; use the complete D6+CAS view.
                        drop(hold);
                        Ok(None)
                    }
                    Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                        // An unexpected metadata error on the marker is also
                        // treated as an unreadable/incomplete mirror: the
                        // hold is released and the CAS-only export runs.
                        drop(hold);
                        Ok(None)
                    }
                    Err(_) => {
                        let mirror_objects = Self::safe_alternates_objects(repo)?;
                        Ok(Some((mirror_objects, hold)))
                    }
                }
            }
        }
    }

    /// Run one D6 bundle export into a fresh scratch bare repository and
    /// create the bundle file at a fresh scratch path. When
    /// `alternates_objects` is `Some`, the scratch repo borrows that mirror
    /// object store; otherwise every commit is streamed from CAS. The scratch
    /// repository directory is always removed before returning; on bundle
    /// failure the partial bundle file is removed too. On success the caller
    /// owns `out` and uploads it via [`Artifacts::put_file`].
    fn run_d6_bundle_attempt(
        &self,
        cas: &CasMerkleStore,
        ledger: &dyn RefLedger,
        targets: &[BorderRefTarget],
        args: &[&str],
        alternates_objects: Option<&Path>,
    ) -> Result<PathBuf, D6BundleAttemptError> {
        let dir = self
            .scratch("d6-refs")
            .map_err(D6BundleAttemptError::Fatal)?;
        if let Some(mirror_objects) = alternates_objects {
            Self::init_alternates_scratch(&dir, mirror_objects)
                .map_err(D6BundleAttemptError::Fatal)?;
        }
        if let Err(error) = GitBorderAdapter::new().export_refs(cas, Some(ledger), &dir, targets) {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(D6BundleAttemptError::Fatal(format!(
                "export D6 border refs: {error}"
            )));
        }
        let out = match self.scratch("bundle") {
            Ok(out) => out,
            Err(error) => {
                let _ = std::fs::remove_dir_all(&dir);
                return Err(D6BundleAttemptError::Fatal(error));
            }
        };
        let created = ran(
            crate::sources::controller_git()
                .arg("--git-dir")
                .arg(&dir)
                .args(["bundle", "create", "-q"])
                .arg(&out)
                .args(args)
                .stdout(Stdio::null()),
            "git bundle create",
        );
        // The scratch repo (and its alternates view) is gone before the
        // result is classified; the mirror hold is owned by the caller and
        // released around the upload.
        let _ = std::fs::remove_dir_all(&dir);
        match created {
            Ok(_) => Ok(out),
            Err(error) => {
                let _ = std::fs::remove_file(&out);
                Err(D6BundleAttemptError::BundleCreate(error))
            }
        }
    }

    /// Export D6 border refs into a fresh scratch bare repository and bundle
    /// `args` from it, then upload the bundle.
    ///
    /// When `mirror` is the project's real bare mirror and it passes
    /// [`crate::sources::hold_safe_mirror`] with no `shallow` boundary and a
    /// safe alternates path, the scratch repository is initialized with an
    /// `objects/info/alternates` line borrowing the mirror's object store.
    /// Classification (`classify_against_mirror`) then probes the mirror's
    /// commits through that alternates view and stops at the commits the
    /// mirror already holds: a long chain exports only the missing tail
    /// instead of re-streaming every commit from the local CAS, and the
    /// ledger walks are batched.
    ///
    /// Two completeness fallbacks keep the export correct when the mirror
    /// cannot serve the whole graph: a `shallow` marker (or an unreadable
    /// marker) switches to CAS-only before any alternates setup, and an
    /// alternates-assisted `git bundle create` failure (an incomplete mirror
    /// missing an intermediate ancestor even without a `shallow` file) is
    /// retried exactly once with a CAS-only scratch. A missing mirror path
    /// (`NotFound` with a non-link parent, e.g. a D6-only fixture) exports
    /// the whole plan from CAS as before. A present but unsafe mirror
    /// (symlink, existing alternates, non-bare layout, unsafe alternates
    /// bytes) fails closed with `unsafe bare mirror` and never falls back.
    ///
    /// The mirror shared lock is held only across the alternates attempt
    /// (and released before the CAS-only retry and before the bundle
    /// upload); the scratch directory is removed by the attempt helper.
    fn export_d6_bundle(
        &self,
        cas: &CasMerkleStore,
        ledger: &dyn RefLedger,
        targets: &[BorderRefTarget],
        args: &[&str],
        mirror: Option<&Path>,
        stopped: Stopped<'_>,
    ) -> Result<Published, String> {
        let mut alternates = Self::prepare_mirror_view(mirror)?;
        let objects = alternates
            .as_ref()
            .map(|(objects, _hold)| objects.as_path());
        let mut attempt = self.run_d6_bundle_attempt(cas, ledger, targets, args, objects);
        // An alternates view can still be incomplete without a shallow marker
        // (a missing intermediate ancestor object): retry once from the
        // complete D6+CAS store. Drop the mirror hold first: the retry never
        // touches the mirror.
        if matches!(&attempt, Err(D6BundleAttemptError::BundleCreate(_))) && alternates.is_some() {
            alternates = None;
            attempt = self.run_d6_bundle_attempt(cas, ledger, targets, args, None);
        }
        // Release the mirror lock before the upload: the lock must not span
        // `put_file`'s hashing/network.
        drop(alternates);
        let bundle = attempt.map_err(D6BundleAttemptError::into_message)?;
        self.put_file(&bundle, stopped)
    }

    #[cfg(test)]
    fn bundle_from_d6(
        &self,
        cas: &CasMerkleStore,
        ledger: &dyn RefLedger,
        refs: &[(&str, &str)],
        args: &[&str],
        stopped: Stopped<'_>,
    ) -> Result<Published, String> {
        let mut targets = Vec::with_capacity(refs.len());
        for (git_ref, commit_hex) in refs {
            let snap = d6_snapshot_id(ledger, commit_hex)?
                .ok_or_else(|| format!("commit {commit_hex} missing from D6 RefLedger"))?;
            targets.push(BorderRefTarget {
                git_ref: (*git_ref).to_string(),
                snapshot: snap,
            });
        }
        self.export_d6_bundle(cas, ledger, &targets, args, None, stopped)
    }

    /// D6-native `delta_bundle` reusing preflight snapshot digests.
    #[allow(clippy::too_many_arguments)] // delta export binds base OID + base/candidate digests + mirror view + stop token
    fn delta_bundle_from_d6_snapshots(
        &self,
        cas: &CasMerkleStore,
        ledger: &dyn RefLedger,
        base: &str,
        base_snap: Digest,
        candidate_snap: Digest,
        mirror: Option<&Path>,
        stopped: Stopped<'_>,
    ) -> Result<Published, String> {
        self.export_d6_bundle(
            cas,
            ledger,
            &[
                BorderRefTarget {
                    git_ref: "refs/gate/base".to_string(),
                    snapshot: base_snap,
                },
                BorderRefTarget {
                    git_ref: "refs/gate/candidate".to_string(),
                    snapshot: candidate_snap,
                },
            ],
            &["refs/gate/candidate", &format!("^{base}")],
            mirror,
            stopped,
        )
    }

    /// D6-native `baseline_bundle` reusing a preflight snapshot digest, cached per `base`.
    fn baseline_bundle_from_d6_snapshot(
        &self,
        cas: &CasMerkleStore,
        ledger: &dyn RefLedger,
        base: &str,
        base_snap: Digest,
        mirror: Option<&Path>,
        stopped: Stopped<'_>,
    ) -> Result<Published, String> {
        if let Some(published) = self.cached("baseline", base, stopped)? {
            return Ok(published);
        }
        let published = self.export_d6_bundle(
            cas,
            ledger,
            &[BorderRefTarget {
                git_ref: "refs/gate/base".to_string(),
                snapshot: base_snap,
            }],
            &["refs/gate/base"],
            mirror,
            stopped,
        )?;
        self.remember("baseline", base, &published);
        Ok(published)
    }

    /// D6-native `delta_bundle`: export `(base, candidate)` from `CasMerkleStore` + `RefLedger`
    /// via [`GitBorderAdapter`] without reading a bare mirror on disk.
    #[cfg(test)]
    pub(super) fn delta_bundle_from_d6(
        &self,
        cas: &CasMerkleStore,
        ledger: &dyn RefLedger,
        base: &str,
        candidate: &str,
        stopped: Stopped<'_>,
    ) -> Result<Published, String> {
        if base == candidate {
            return Err("the candidate is the base: no delta to ship".to_string());
        }
        self.bundle_from_d6(
            cas,
            ledger,
            &[("refs/gate/base", base), ("refs/gate/candidate", candidate)],
            &["refs/gate/candidate", &format!("^{base}")],
            stopped,
        )
    }

    /// D6-native `baseline_bundle`: export `base` from `CasMerkleStore` + `RefLedger`
    /// via [`GitBorderAdapter`] without reading a bare mirror on disk, cached per `base`.
    #[cfg(test)]
    pub(super) fn baseline_bundle_from_d6(
        &self,
        cas: &CasMerkleStore,
        ledger: &dyn RefLedger,
        base: &str,
        stopped: Stopped<'_>,
    ) -> Result<Published, String> {
        if let Some(published) = self.cached("baseline", base, stopped)? {
            return Ok(published);
        }
        let published = self.bundle_from_d6(
            cas,
            ledger,
            &[("refs/gate/base", base)],
            &["refs/gate/base"],
            stopped,
        )?;
        self.remember("baseline", base, &published);
        Ok(published)
    }

    /// The `controller_pack`: a deterministic pax tar archive (sorted names,
    /// mtime 0, owner and group 0) of the controller's `scripts/`, the scenario
    /// set `scenarios` under its place in the controller `scenarios_at` (e.g.
    /// `rsi/scenarios`), the web lockfile `web/package-lock.json` (precedence)
    /// or `web/pnpm-lock.yaml`, the gate slots under
    /// `bin/` and `deploy/gate/pin-manifest.json` (when the controller
    /// revision carries them). Cached under `key` when one is given (built by
    /// [`controller_pack_key`] from every packed input).
    ///
    /// CR round 2: [`verify_controller_gate_inputs`] opens and validates all
    /// gate inputs ONCE before the key is used and before the cache lookup,
    /// so a pre-seeded v4 marker or any stale cache entry for a controller
    /// whose gates fail the strict pin/placement checks can never serve a
    /// pack. The returned [`ControllerPack`] carries the validated placement
    /// map for [`Primary::requires_of`].
    #[cfg(test)]
    pub(super) fn controller_pack(
        &self,
        controller: &Path,
        scenarios: &Path,
        scenarios_at: &Path,
        key: Option<&str>,
        stopped: Stopped<'_>,
    ) -> Result<ControllerPack, String> {
        validate_scenarios_at(scenarios_at)?;
        let verified = verify_controller_gate_inputs(controller)?;
        self.pack_with_verified(controller, scenarios, scenarios_at, key, verified, stopped)
    }

    /// Verify-first production entry used by [`Primary::publish`]: verify the
    /// gate snapshot, derive the v4 key from its descriptors (never from a
    /// second tree read), then pack through the shared cache/stage path.
    pub(super) fn controller_pack_publish(
        &self,
        controller: &Path,
        scenarios: &Path,
        scenarios_at: &Path,
        controller_commit: &str,
        scenarios_sha256: &str,
        stopped: Stopped<'_>,
    ) -> Result<ControllerPack, String> {
        validate_scenarios_at(scenarios_at)?;
        let verified = verify_controller_gate_inputs(controller)?;
        let key = controller_pack_key_from_verified(
            controller,
            controller_commit,
            scenarios,
            scenarios_at,
            scenarios_sha256,
            &verified,
        )?;
        self.pack_with_verified(
            controller,
            scenarios,
            scenarios_at,
            Some(&key),
            verified,
            stopped,
        )
    }

    fn pack_with_verified(
        &self,
        controller: &Path,
        scenarios: &Path,
        scenarios_at: &Path,
        key: Option<&str>,
        verified: VerifiedControllerGates,
        stopped: Stopped<'_>,
    ) -> Result<ControllerPack, String> {
        validate_scenarios_at(scenarios_at)?;
        let gate_requires = verified.gate_requires.clone();
        // Verification already ran (and the publish entry derived the key
        // from the same snapshot); only now may a cache entry serve.
        if let Some(key) = key
            && let Some(published) = self.cached("controller", key, stopped)?
        {
            return Ok(ControllerPack {
                published,
                gate_requires,
            });
        }
        let stage = self.scratch("pack")?;
        let result = self.stage_verified_pack(
            controller,
            scenarios,
            scenarios_at,
            &stage,
            verified,
            stopped,
        );
        remove_tree(&stage);
        let published = result?;
        if let Some(key) = key {
            self.remember("controller", key, &published);
        }
        Ok(ControllerPack {
            published,
            gate_requires,
        })
    }

    fn stage_verified_pack(
        &self,
        controller: &Path,
        scenarios: &Path,
        scenarios_at: &Path,
        stage: &Path,
        verified: VerifiedControllerGates,
        stopped: Stopped<'_>,
    ) -> Result<Published, String> {
        use std::os::unix::fs::PermissionsExt as _;
        let copy = |from: &Path, to: &Path| -> Result<(), String> {
            if let Some(parent) = to.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|error| format!("{}: {error}", parent.display()))?;
            }
            ran(
                Command::new("cp").arg("-R").arg("--").arg(from).arg(to),
                "cp",
            )
            .map(|_| ())
        };
        std::fs::create_dir_all(stage).map_err(|error| format!("{}: {error}", stage.display()))?;
        let mut members: Vec<PathBuf> = Vec::new();
        if let Some(scripts) = controller_scripts(controller)? {
            copy(&scripts, &stage.join("scripts"))?;
            members.push(PathBuf::from("scripts"));
        }
        if !scenarios.is_dir() {
            return Err(format!("{} is not a directory", scenarios.display()));
        }
        copy(scenarios, &stage.join(scenarios_at))?;
        members.push(scenarios_at.to_path_buf());
        if let Some((rel_path, mut lock)) = open_web_lock(controller)? {
            copy_open(&mut lock, &stage.join(rel_path))?;
            members.push(PathBuf::from(rel_path));
        }
        // Gate slots are staged from the exact whole-file byte buffers read
        // once by verify_controller_gate_inputs and hashed in that same pass;
        // the mode sampled from the single metadata call is applied to the
        // destination. No gate path is reopened, seeked or re-metadata'd
        // between verification and staging, so the bytes placed are exactly
        // the bytes verified (round-3 review P1: the residual header/digest/
        // mode TOCTOU in the retained-handle copy path).
        for verified_slot in verified.slots {
            let destination = stage.join(verified_slot.slot.relative);
            if let Some(parent) = destination.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|error| format!("{}: {error}", parent.display()))?;
            }
            std::fs::write(&destination, &verified_slot.bytes)
                .map_err(|error| format!("{}: {error}", destination.display()))?;
            std::fs::set_permissions(
                &destination,
                std::fs::Permissions::from_mode(verified_slot.obs_mode),
            )
            .map_err(|error| format!("{}: {error}", destination.display()))?;
            members.push(PathBuf::from(verified_slot.slot.relative));
        }
        // The validated manifest bytes ride the pack verbatim with the
        // original permission bits; the strict parse and named-pin checks
        // already ran against these exact bytes in the verify pass.
        if let Some(manifest) = verified.manifest {
            let manifest_member = PathBuf::from("deploy/gate/pin-manifest.json");
            let destination = stage.join(&manifest_member);
            if let Some(parent) = destination.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|error| format!("{}: {error}", parent.display()))?;
            }
            std::fs::write(&destination, &manifest.bytes)
                .map_err(|error| format!("{}: {error}", destination.display()))?;
            std::fs::set_permissions(
                &destination,
                std::fs::Permissions::from_mode(manifest.key_mode & 0o777),
            )
            .map_err(|error| format!("{}: {error}", destination.display()))?;
            members.push(manifest_member);
        }
        // A deployed controller is read-only and cp keeps the modes: the
        // stage must stay removable.
        let _ = Command::new("chmod")
            .args(["-R", "u+rwX", "--"])
            .arg(stage)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        members.sort();
        self.pack(stage, &members, stopped)
    }

    /// A deterministic gzip-compressed POSIX pax tar archive of `members`
    /// (relative to `dir`) written as an artifact.
    ///
    /// Pipes deterministic GNU `tar` through `gzip -n -c` (stripping filename
    /// and timestamp from the gzip header) so identical trees always yield the
    /// exact same SHA-256 digest while compressing registry/controller packs.
    ///
    /// Uses `pax` rather than `ustar` so deep paths exceeding ustar's 100/155
    /// byte limits (such as long crate/vendor paths) pack cleanly while keeping
    /// `exthdr.name` and stripped timestamps deterministic. Requires GNU `tar`
    /// and `gzip` on `PATH`.
    ///
    /// `--hard-dereference` is mandatory: cargo's git db and checkouts trees
    /// alias the same pack/idx/rev inodes with hard links, and without it GNU
    /// tar emits the later-sorted names as TypeHardLink (`'1'`) entries. The
    /// spawn-node security extractor (`internal/untar`) refuses every type
    /// flag it does not explicitly handle, including `'1'`, so the node never
    /// installs the registry tree and never reports the `registry:<tree-sha>`
    /// hold; the grant loop then skips every queued gate and the lease takes
    /// the job back. Dereferencing turns every alias into a regular entry with
    /// the same bytes and paths, so [`registry_sha256`] (which hashes regular
    /// files only) is unchanged and the node's `TreeSHA256V1` still matches.
    fn pack(
        &self,
        dir: &Path,
        members: &[PathBuf],
        stopped: Stopped<'_>,
    ) -> Result<Published, String> {
        let out = self.scratch("tar.gz")?;
        let result =
            Self::pack_tar_gz(dir, members, &out).and_then(|()| self.put_file(&out, stopped));
        if result.is_err() {
            let _ = std::fs::remove_file(&out);
        }
        result
    }

    fn pack_tar_gz(dir: &Path, members: &[PathBuf], out: &Path) -> Result<(), String> {
        let out_file = std::fs::File::create(out)
            .map_err(|error| format!("create {}: {error}", out.display()))?;
        let mut tar_child = Command::new("tar")
            .env_remove("TAR_OPTIONS")
            .args([
                "--format=pax",
                "--pax-option=exthdr.name=%d/PaxHeaders/%f,delete=atime,delete=ctime",
                "--sort=name",
                "--mtime=@0",
                "--owner=0",
                "--group=0",
                "--numeric-owner",
                // Expand hard-linked aliases (cargo git db <-> checkouts)
                // into independent regular files; see the fn docs.
                "--hard-dereference",
                "--exclude=.package-cache",
                "--exclude=.package-cache-mutate",
                "-C",
            ])
            .arg(dir)
            .args(["-cf", "-", "--"])
            .args(members)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| format!("cannot run tar: {error}"))?;
        let tar_stdout = tar_child
            .stdout
            .take()
            .ok_or_else(|| "tar stdout pipe missing".to_string())?;
        let mut tar_stderr = tar_child
            .stderr
            .take()
            .ok_or_else(|| "tar stderr pipe missing".to_string())?;
        let gzip_child = match Command::new("gzip")
            .env_remove("GZIP")
            .args(["-n", "-c"])
            .stdin(Stdio::from(tar_stdout))
            .stdout(Stdio::from(out_file))
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            Err(error) => {
                let _ = tar_child.wait();
                return Err(format!("cannot run gzip: {error}"));
            }
        };
        let (tar_err_res, gzip_res, tar_res) = std::thread::scope(|scope| {
            let stderr_handle = scope.spawn(move || {
                let mut buf = Vec::new();
                let res = tar_stderr.read_to_end(&mut buf);
                (res, buf)
            });
            let gzip_res = gzip_child.wait_with_output();
            let tar_res = tar_child.wait();
            let tar_err_res = stderr_handle.join();
            (tar_err_res, gzip_res, tar_res)
        });
        let tar_status = tar_res.map_err(|error| format!("wait tar: {error}"))?;
        let tar_stderr_bytes = match tar_err_res {
            Ok((Ok(_), buf)) => buf,
            Ok((Err(error), _)) => return Err(format!("read tar stderr: {error}")),
            Err(_) => return Err("tar stderr reader panicked".to_string()),
        };
        let gzip_out = gzip_res.map_err(|error| format!("wait gzip: {error}"))?;
        if !tar_status.success() {
            return Err(format!(
                "tar failed ({tar_status}): {}",
                String::from_utf8_lossy(&tar_stderr_bytes).trim()
            ));
        }
        if !gzip_out.status.success() {
            return Err(format!(
                "gzip failed ({}): {}",
                gzip_out.status,
                String::from_utf8_lossy(&gzip_out.stderr).trim()
            ));
        }
        Ok(())
    }

    /// Cache namespace for registry packs. Versioned because the cache key is
    /// the registry *tree* digest ([`registry_sha256`]), which dereferencing
    /// hard links or gzip compression does not change (same paths and file
    /// bytes), while the pack serialization does: `registry-v2` held
    /// uncompressed pax tar whereas `registry-v3` compresses deterministically
    /// with `gzip -n` (old ref files are tiny orphans and old blobs are reaped
    /// by artifact GC once `registry-manifest.json` names the new pack).
    const REGISTRY_PACK_CACHE_KIND: &str = "registry-v3";

    /// The registry's manifest: `tree_sha256_v1` of `$CARGO_HOME/registry`
    /// and `$CARGO_HOME/git` ([`registry_sha256`]) and its pack (cached per
    /// digest), written to [`REGISTRY_MANIFEST`] in the directory.
    pub(super) fn registry_manifest(
        &self,
        cargo_home: &Path,
        stopped: Stopped<'_>,
    ) -> Result<RegistryManifest, String> {
        let registry = registry_sha256(cargo_home)
            .map_err(|error| format!("{}: {error}", cargo_home.display()))?;
        let pack =
            if let Some(pack) = self.cached(Self::REGISTRY_PACK_CACHE_KIND, &registry, stopped)? {
                pack
            } else {
                let members: Vec<PathBuf> = ["git", "registry"]
                    .into_iter()
                    .filter(|name| cargo_home.join(name).is_dir())
                    .map(PathBuf::from)
                    .collect();
                if members.is_empty() {
                    return Err(format!(
                        "{} has neither registry/ nor git/",
                        cargo_home.display()
                    ));
                }
                let pack = self.pack(cargo_home, &members, stopped)?;
                self.remember(Self::REGISTRY_PACK_CACHE_KIND, &registry, &pack);
                pack
            };
        let manifest = RegistryManifest { registry, pack };
        let text = format!("{}\n", manifest.to_json());
        if let Some(bridge) = &self.bridge {
            bridge.put_manifest(text.as_bytes(), stopped)?;
            return Ok(manifest);
        }
        let scratch = self.scratch("manifest")?;
        std::fs::write(&scratch, text)
            .map_err(|error| format!("{}: {error}", scratch.display()))?;
        std::fs::rename(&scratch, self.root.join(REGISTRY_MANIFEST))
            .map_err(|error| format!("{REGISTRY_MANIFEST}: {error}"))?;
        Ok(manifest)
    }
}

/// `tree_sha256_v1` (design §7) over `$CARGO_HOME/registry` and
/// `$CARGO_HOME/git` together, paths relative to `$CARGO_HOME`, cargo's
/// lock files ([`TREE_SKIP_REGISTRY`]) skipped: the digest
/// a node computes over the `cargo-homes/<registry>/` it unpacked the pack
/// into. A missing one of the two adds nothing.
pub(super) fn registry_sha256(cargo_home: &Path) -> std::io::Result<String> {
    let mut files: Vec<(Vec<u8>, PathBuf)> = Vec::new();
    for top in ["git", "registry"] {
        let dir = cargo_home.join(top);
        if dir.is_dir() {
            walk(&dir, Path::new(top), &mut files)?;
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let mut all = Sha256::new();
    for (relative, path) in files {
        let (digest, _) = hash_file(&path)?;
        all.update(digest.as_bytes());
        all.update(b"  ");
        all.update(&relative);
        all.update(b"\n");
    }
    Ok(hex(&all.finalize()))
}

fn walk(dir: &Path, relative: &Path, files: &mut Vec<(Vec<u8>, PathBuf)>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let name = relative.join(entry.file_name());
        if kind.is_dir() {
            walk(&entry.path(), &name, files)?;
        } else if kind.is_file()
            && !TREE_SKIP_REGISTRY
                .iter()
                .any(|skip| entry.file_name().as_bytes() == skip.as_bytes())
        {
            files.push((name.as_os_str().as_bytes().to_vec(), entry.path()));
        }
    }
    Ok(())
}

/// The `channel` of a controller's `rust-toolchain.toml`, when it names
/// one; read from the tree itself ([`open_regular_within`]): a symlink or a
/// file that is not a regular one is an error, never followed.
pub(super) fn toolchain_channel(controller: &Path) -> Result<Option<String>, String> {
    let Some(mut file) = open_regular_within(controller, &["rust-toolchain.toml"])? else {
        return Ok(None);
    };
    let mut text = String::new();
    file.read_to_string(&mut text).map_err(|error| {
        format!(
            "{}: {error}",
            controller.join("rust-toolchain.toml").display()
        )
    })?;
    Ok(text.lines().find_map(|line| {
        let value = line
            .trim()
            .strip_prefix("channel")?
            .trim()
            .strip_prefix('=')?;
        let value = value.trim().trim_matches('"').trim();
        (!value.is_empty()).then(|| value.to_string())
    }))
}

/// One packaged gate slot in a controller generation, as
/// `deploy/controller.sh build` installs it under the generation root.
/// One slot of the controller's gate set. All fields are `Copy` (a static
/// path slice and a small enum), so the table can be iterated by value and
/// reused in aggregation tests.
#[derive(Debug, Clone, Copy)]
struct GateSlot {
    /// Path components under the controller root, as [`open_regular_within`]
    /// names the file.
    components: &'static [&'static str],
    /// The slot's path relative to the controller root, used in pack member
    /// names, key descriptors and diagnostics.
    relative: &'static str,
    /// The architecture the slot's filename declares for a per-arch slot;
    /// `None` for the legacy host-native `bin/spawn-gate` positional, whose
    /// parsed header is the only target truth.
    named_arch: Option<GateTargetArch>,
}

/// The three gate slots a current multi-arch controller generation carries.
/// Order is the pack-key descriptor and requirement-aggregation order. The
/// legacy `bin/spawn-gate` is the host-native slot (the fifth
/// `controller.sh build` argument, kept for older callers and host-native
/// deploys); the two named slots are the pinned linux-x86_64 and
/// linux-aarch64 release assets `deploy/deploy.sh` fetches with
/// `scripts/rsi/gate-fetch.sh --platform`.
const GATE_SLOTS: [GateSlot; 3] = [
    GateSlot {
        components: &["bin", "spawn-gate"],
        relative: "bin/spawn-gate",
        named_arch: None,
    },
    GateSlot {
        components: &["bin", "spawn-gate-linux-x86_64"],
        relative: "bin/spawn-gate-linux-x86_64",
        named_arch: Some(GateTargetArch::X86_64),
    },
    GateSlot {
        components: &["bin", "spawn-gate-linux-aarch64"],
        relative: "bin/spawn-gate-linux-aarch64",
        named_arch: Some(GateTargetArch::Aarch64),
    },
];

/// The pinned gate manifest tracked at `deploy/gate/pin-manifest.json` in
/// the spawn checkout the controller is archived from (`git archive` of the
/// controller commit). It rides the controller pack so a node's gate resolver
/// has the pin the slots were built from, and its mode/size/sha256-or-absent
/// is part of the pack key.
const GATE_PIN_MANIFEST: [&str; 3] = ["deploy", "gate", "pin-manifest.json"];

/// Supported controller web lockfiles, in the same precedence order as
/// `spawn-node/mirror/controller.go` (`detectWebLock`).
const WEB_LOCKS: [(&str, [&str; 2]); 2] = [
    ("web/package-lock.json", ["web", "package-lock.json"]),
    ("web/pnpm-lock.yaml", ["web", "pnpm-lock.yaml"]),
];

/// Open the controller's supported web lockfile in [`WEB_LOCKS`] precedence
/// order, returning its controller-relative path label and the descriptor
/// opened and checked by [`open_regular_within`]. The first candidate that is
/// a regular file wins — `web/package-lock.json` before
/// `web/pnpm-lock.yaml`, matching `spawn-node/mirror/controller.go`
/// `detectWebLock`. A candidate that is present but cannot be opened as a
/// regular file (a symlinked lockfile or `web/`, a directory/FIFO/socket at
/// the path) is a fail-closed error immediately, even when a later
/// candidate could be read; only a candidate that is simply absent
/// (`Ok(None)`) advances to the next. `Ok(None)` when every candidate is
/// absent.
fn open_web_lock(controller: &Path) -> Result<Option<(&'static str, std::fs::File)>, String> {
    for (rel_path, parts) in WEB_LOCKS {
        if let Some(file) = open_regular_within(controller, &parts)? {
            return Ok(Some((rel_path, file)));
        }
    }
    Ok(None)
}

/// The operating system a packaged `bin/spawn-gate` was built for, read
/// from its executable header.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum GateTargetOs {
    /// A Linux ELF executable.
    Linux,
    /// A macOS Mach-O executable.
    MacOs,
}

impl GateTargetOs {
    /// The value a node advertises in `spec.holds.os`
    /// (`std::env::consts::OS` grammar) and the queue requires.
    fn holds_value(self) -> &'static str {
        match self {
            GateTargetOs::Linux => "linux",
            GateTargetOs::MacOs => "macos",
        }
    }
}

/// The CPU architecture a packaged `bin/spawn-gate` was built for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum GateTargetArch {
    /// x86-64 / AMD64 (`EM_X86_64`, Mach-O `CPU_TYPE_X86_64`).
    X86_64,
    /// 64-bit Arm / AArch64 (`EM_AARCH64`, Mach-O `CPU_TYPE_ARM64`).
    Aarch64,
}

impl GateTargetArch {
    /// The value a node advertises in `spec.holds.arch`
    /// (`std::env::consts::ARCH` grammar) and the queue requires.
    fn holds_value(self) -> &'static str {
        match self {
            GateTargetArch::X86_64 => "x86_64",
            GateTargetArch::Aarch64 => "aarch64",
        }
    }
}

/// The single platform a controller's packaged `bin/spawn-gate` runs on.
/// A controller ships one gate binary at that path; the remote queue's
/// `requires <@ spec->'holds'` placement rule constrains the job to nodes
/// advertising the same OS and architecture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PackedGateTarget {
    /// The binary's operating system/format.
    pub(crate) os: GateTargetOs,
    /// The binary's CPU architecture.
    pub(crate) arch: GateTargetArch,
}

/// Bytes probed from the gate binary: enough for the ELF header through
/// `e_machine` (offset 18, two bytes), the full thin Mach-O 64-bit header
/// (32 bytes) and the first fat Mach-O slice entry (offset 8 + 20).
const GATE_HEADER_PROBE: usize = 64;

/// Largest gate slot file the controller pack verifies and stages. A
/// candidate slot whose sampled length exceeds this is rejected before any
/// buffer is allocated, and the bounded read caps the bytes actually pulled
/// in, so an oversized planted slot cannot exhaust the packer's memory
/// (round-4 review P1: the unbounded `read_to_end`).
const MAX_GATE_SLOT_BYTES: u64 = 64 * 1024 * 1024;
/// Largest pin-manifest document the gate verifier reads and parses; the
/// closed 7-key manifest is a small fixed-domain JSON document.
const MAX_GATE_PIN_MANIFEST_BYTES: u64 = 64 * 1024;

/// ELF `EI_CLASS` values.
const ELFCLASS32: u8 = 1;
const ELFCLASS64: u8 = 2;
/// ELF `EI_DATA` values.
const ELFDATA2LSB: u8 = 1;
const ELFDATA2MSB: u8 = 2;
/// ELF machine numbers (`e_machine`, little-endian on the supported hosts).
const EM_386: u16 = 3;
const EM_ARM: u16 = 40;
const EM_X86_64: u16 = 62;
const EM_AARCH64: u16 = 183;

/// Thin Mach-O magic words as they read as a little-endian `u32` on disk.
/// The `CIGAM` forms are the byte-swapped variants (a big-endian header).
const MH_MAGIC: u32 = 0x_feed_face;
const MH_CIGAM: u32 = 0x_face_feed;
const MH_MAGIC_64: u32 = 0x_feed_facf;
const MH_CIGAM_64: u32 = 0xcffa_edfe;
/// Fat/universal Mach-O magic, stored big-endian on disk (`0xcafebabe`).
const FAT_MAGIC_BE: [u8; 4] = [0xca, 0xfe, 0xba, 0xbe];
/// Mach-O CPU types (`cputype`).
const CPU_TYPE_X86: u32 = 7;
const CPU_TYPE_X86_64: u32 = 0x_0100_0007;
const CPU_TYPE_ARM: u32 = 12;
const CPU_TYPE_ARM64: u32 = 0x_0100_000c;

/// Parse the target platform of the packaged gate binary from its leading
/// bytes. Truncation, unknown magic, unsupported class/endian/machine and
/// fat/universal Mach-O binaries are errors (fail closed): a gate whose
/// target cannot be established must never be queued for a worker that
/// cannot execute it.
pub(crate) fn parse_packed_gate_target(header: &[u8]) -> Result<PackedGateTarget, String> {
    if header.len() < 20 {
        return Err(format!(
            "packed spawn-gate header is only {} bytes; need at least 20",
            header.len()
        ));
    }
    if header[..4] == [0x7f, b'E', b'L', b'F'] {
        return parse_elf_gate_target(header);
    }
    parse_macho_gate_target(header)
}

/// Parse an ELF header probed by [`parse_packed_gate_target`].
fn parse_elf_gate_target(h: &[u8]) -> Result<PackedGateTarget, String> {
    let class = h[4];
    if class != ELFCLASS64 {
        return Err(match class {
            ELFCLASS32 => "a 32-bit ELF spawn-gate is not a supported remote target".into(),
            other => format!("unsupported ELF class {other} in packed spawn-gate"),
        });
    }
    let data = h[5];
    if data != ELFDATA2LSB {
        return Err(match data {
            ELFDATA2MSB => "a big-endian ELF spawn-gate is not a supported remote target".into(),
            other => format!("unsupported ELF data encoding {other} in packed spawn-gate"),
        });
    }
    let machine = u16::from_le_bytes([h[18], h[19]]);
    let arch = match machine {
        EM_X86_64 => GateTargetArch::X86_64,
        EM_AARCH64 => GateTargetArch::Aarch64,
        EM_386 => {
            return Err("a 32-bit x86 (EM_386) spawn-gate is not a supported remote target".into());
        }
        EM_ARM => {
            return Err("a 32-bit Arm (EM_ARM) spawn-gate is not a supported remote target".into());
        }
        other => {
            return Err(format!(
                "unsupported ELF machine {other} in packed spawn-gate"
            ));
        }
    };
    Ok(PackedGateTarget {
        os: GateTargetOs::Linux,
        arch,
    })
}

/// Read a `u32` field at `at` from a Mach-O header in the header's byte order.
fn macho_u32(h: &[u8], at: usize, big_endian: bool) -> u32 {
    let bytes = [h[at], h[at + 1], h[at + 2], h[at + 3]];
    if big_endian {
        u32::from_be_bytes(bytes)
    } else {
        u32::from_le_bytes(bytes)
    }
}

/// Parse a thin (non-fat) Mach-O header probed by [`parse_packed_gate_target`].
fn parse_macho_gate_target(h: &[u8]) -> Result<PackedGateTarget, String> {
    if h.len() < 8 {
        return Err("packed spawn-gate is neither ELF nor a complete Mach-O header".into());
    }
    if h[..4] == FAT_MAGIC_BE {
        return parse_fat_macho_gate_target(h);
    }
    let magic_le = u32::from_le_bytes([h[0], h[1], h[2], h[3]]);
    // The magic word identifies both the format width and the header byte
    // order: the native forms read as MH_MAGIC(_64) on a little-endian
    // host; the swapped forms read as MH_CIGAM(_64) and need byte swapping.
    let (big_endian, is_64) = match magic_le {
        MH_MAGIC_64 => (false, true),
        MH_MAGIC => (false, false),
        MH_CIGAM_64 => (true, true),
        MH_CIGAM => (true, false),
        other => {
            return Err(format!(
                "packed spawn-gate has unknown executable magic 0x{other:08x} \
                 (not an ELF or Mach-O header)"
            ));
        }
    };
    let header_len = if is_64 { 32 } else { 28 };
    if h.len() < header_len {
        return Err(format!(
            "Mach-O spawn-gate header is truncated: {} bytes, need {header_len}",
            h.len()
        ));
    }
    let cputype = macho_u32(h, 4, big_endian);
    let arch = match cputype {
        CPU_TYPE_X86_64 => GateTargetArch::X86_64,
        CPU_TYPE_ARM64 => GateTargetArch::Aarch64,
        CPU_TYPE_X86 => {
            return Err("a 32-bit x86 Mach-O spawn-gate is not a supported remote target".into());
        }
        CPU_TYPE_ARM => {
            return Err("a 32-bit Arm Mach-O spawn-gate is not a supported remote target".into());
        }
        other => {
            return Err(format!(
                "unsupported Mach-O cputype 0x{other:08x} in packed spawn-gate"
            ));
        }
    };
    Ok(PackedGateTarget {
        os: GateTargetOs::MacOs,
        arch,
    })
}

/// Parse a fat/universal Mach-O header. A fat binary whose slices all name
/// one supported architecture is accepted as that target; a universal
/// binary spanning both 64-bit architectures is refused because the single
/// `bin/spawn-gate` slot cannot express an OR constraint — ship
/// `bin/spawn-gate-<os>-<arch>` with per-arch selection instead.
fn parse_fat_macho_gate_target(h: &[u8]) -> Result<PackedGateTarget, String> {
    if h.len() < 8 {
        return Err("a fat Mach-O spawn-gate header is truncated".into());
    }
    let nfat = u32::from_be_bytes([h[4], h[5], h[6], h[7]]) as usize;
    if nfat == 0 {
        return Err("a fat Mach-O spawn-gate declares zero slices".into());
    }
    let slice_bytes = nfat
        .checked_mul(20)
        .ok_or("fat Mach-O slice count overflow")?;
    let needed = 8usize
        .checked_add(slice_bytes)
        .ok_or("fat Mach-O header length overflow")?;
    if h.len() < needed {
        return Err(format!(
            "fat Mach-O spawn-gate header is truncated: {} bytes, need {needed} for {nfat} slices",
            h.len()
        ));
    }
    let mut arch: Option<GateTargetArch> = None;
    for i in 0..nfat {
        let at = 8 + i * 20;
        let cputype = u32::from_be_bytes([h[at], h[at + 1], h[at + 2], h[at + 3]]);
        let slice = match cputype {
            CPU_TYPE_X86_64 => GateTargetArch::X86_64,
            CPU_TYPE_ARM64 => GateTargetArch::Aarch64,
            CPU_TYPE_X86 | CPU_TYPE_ARM => {
                return Err("a fat Mach-O spawn-gate contains a 32-bit slice; unsupported".into());
            }
            other => return Err(format!("unsupported fat Mach-O cputype 0x{other:08x}")),
        };
        if let Some(seen) = arch
            && seen != slice
        {
            return Err(
                "a universal (multi-arch) spawn-gate cannot be constrained by the single \
                 bin/spawn-gate slot; ship bin/spawn-gate-<os>-<arch> with selection"
                    .to_string(),
            );
        }
        arch = Some(slice);
    }
    Ok(PackedGateTarget {
        os: GateTargetOs::MacOs,
        arch: arch.expect("nfat is non-zero"),
    })
}

/// Whether a registered worker node can execute a controller whose packaged
/// gate is `target`: its effective holds must advertise the exact OS and
/// architecture. Effective holds are [`NodeSpec::effective_holds`], the Rust
/// mirror of the SQL helper `spawn_node_effective_holds` used by
/// `spawn_node_admits`/`spawn_node_place`/the gw beat: explicit
/// `spec.holds.os`/`arch` win, and when absent the platform is normalized from
/// `spec.labels` (`linux`/`darwin`/`macos`, `x86_64`/`amd64`,
/// `aarch64`/`arm64`); missing or conflicting label families stay absent.
/// [`gate_target_requires`] emits exactly these keys.
/// A node that advertises neither an explicit hold nor a coherent label
/// family (an older agent, or a conflicted spec) is ineligible — the
/// constraint is fail-closed.
///
/// Production enforcement is the `os`/`arch` entries merged into the job's
/// `requires` map in [`Primary::requires_of`] (the queue's JSONB containment
/// placement plus [`spawn_core::node_proto::spec::Holds`]); this predicate is
/// the unit-test oracle pinning the same matching semantics against
/// [`spawn_core::node_proto::spec::NodeSpec`].
#[cfg(test)]
pub(crate) fn node_matches_packed_gate(
    spec: &spawn_core::node_proto::spec::NodeSpec,
    target: PackedGateTarget,
) -> bool {
    let holds = spec.effective_holds();
    holds.os.as_deref() == Some(target.os.holds_value())
        && holds.arch.as_deref() == Some(target.arch.holds_value())
}

/// The `requires` entries a packaged gate target imposes. The keys are the
/// serialized [`spawn_core::node_proto::spec::Holds`] field names (`os`,
/// `arch`), so the existing JSONB containment placement enforces the
/// constraint without a schema or protocol-version change.
fn gate_target_requires(target: PackedGateTarget) -> BTreeMap<String, String> {
    BTreeMap::from([
        ("os".to_string(), target.os.holds_value().to_string()),
        ("arch".to_string(), target.arch.holds_value().to_string()),
    ])
}

/// One protected release pin for a named Linux gate slot, parsed from
/// `deploy/gate/pin-manifest.json`.
#[derive(Debug, Clone)]
struct GatePin {
    /// Lowercase 64-hex SHA-256 of the pinned asset bytes.
    sha256: String,
    /// Exact pinned size in bytes.
    size: u64,
}

/// The protected pin manifest's closed release domain. These exact scalars
/// and the exact four-asset shape are the same contract the worker's
/// `scripts/rsi/gate-fetch.sh` validates with its isolated Python parser
/// (`python3 -I`); the pack parser mirrors it field-for-field so a manifest
/// the pack accepts is exactly the domain the fetch/verify path accepts
/// (round-2 review P2 #6).
const GATE_PIN_MANIFEST_REPO: &str = "thinkseek/spawn-gate";
const GATE_PIN_MANIFEST_VERSION: &str = "v0.1.1";
const GATE_PIN_MANIFEST_RELEASE_URL: &str =
    "https://github.com/thinkseek/spawn-gate/releases/tag/v0.1.1";
const GATE_PIN_MANIFEST_COMMIT_SHA: &str = "a7ed7202c44538d7b07eef2c6751f139f8ea12c4";
const GATE_PIN_MANIFEST_TAG_OBJECT_SHA: &str = "7b7e3febba945a878ed7bdc2803443b50fb985f4";
const GATE_PIN_MANIFEST_LINKING: &str = "static-musl";
const GATE_PIN_MANIFEST_TOP_KEYS: [&str; 7] = [
    "repo",
    "version",
    "release_url",
    "commit_sha",
    "tag_object_sha",
    "linking",
    "assets",
];
const GATE_PIN_PLATFORMS: [&str; 2] = ["linux-x86_64", "linux-aarch64"];
const GATE_PIN_TOOLS: [&str; 2] = ["spawn-gate", "spawn-check"];

/// Parse the protected `deploy/gate/pin-manifest.json` with the SAME closed
/// four-asset domain as `scripts/rsi/gate-fetch.sh`:
///
/// * the top-level value is an object with EXACTLY the seven keys
///   `repo`, `version`, `release_url`, `commit_sha`, `tag_object_sha`,
///   `linking`, `assets`;
/// * the six release scalars equal the pinned values exactly (string
///   equality, no coercion);
/// * `assets` has EXACTLY the two Linux platform keys; each platform entry
///   has EXACTLY `spawn-gate` and `spawn-check`; each tool pin has EXACTLY
///   `sha256` and `size`;
/// * every one of the four digests is 64 lowercase hex, is not a
///   repeated-character placeholder (`"0".repeat(64)` etc.), and the four
///   digests are pairwise distinct;
/// * every size is a positive integer (`as_u64` rejects floats, negatives
///   and strings; zero is rejected explicitly).
///
/// The pack only verifies the two per-platform `spawn-gate` slots it carries,
/// but the whole closed domain is validated so a pack never rides a manifest
/// the worker's fetcher would reject (round-2 review P2 #6).
fn parse_gate_pin_manifest(bytes: &[u8]) -> Result<BTreeMap<GateTargetArch, GatePin>, String> {
    let manifest = "deploy/gate/pin-manifest.json";
    let document: serde_json::Value = serde_json::from_slice(bytes)
        .map_err(|error| format!("{manifest} is not valid JSON: {error}"))?;
    let object = document.as_object().ok_or_else(|| {
        format!(
            "{manifest}: top-level value must be a JSON object with exactly the seven pinned keys"
        )
    })?;
    if object.len() != GATE_PIN_MANIFEST_TOP_KEYS.len()
        || GATE_PIN_MANIFEST_TOP_KEYS
            .iter()
            .any(|key| !object.contains_key(*key))
    {
        return Err(format!(
            "{manifest}: top-level keys must be exactly {GATE_PIN_MANIFEST_TOP_KEYS:?}"
        ));
    }
    require_gate_pin_scalar(object, manifest, "repo", GATE_PIN_MANIFEST_REPO)?;
    require_gate_pin_scalar(object, manifest, "version", GATE_PIN_MANIFEST_VERSION)?;
    require_gate_pin_scalar(
        object,
        manifest,
        "release_url",
        GATE_PIN_MANIFEST_RELEASE_URL,
    )?;
    require_gate_pin_scalar(object, manifest, "commit_sha", GATE_PIN_MANIFEST_COMMIT_SHA)?;
    require_gate_pin_scalar(
        object,
        manifest,
        "tag_object_sha",
        GATE_PIN_MANIFEST_TAG_OBJECT_SHA,
    )?;
    require_gate_pin_scalar(object, manifest, "linking", GATE_PIN_MANIFEST_LINKING)?;

    let assets = object
        .get("assets")
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| format!("{manifest}: missing object \"assets\""))?;
    if assets.len() != GATE_PIN_PLATFORMS.len()
        || GATE_PIN_PLATFORMS
            .iter()
            .any(|platform| !assets.contains_key(*platform))
    {
        return Err(format!(
            "{manifest}: assets keys must be exactly {GATE_PIN_PLATFORMS:?}"
        ));
    }

    let mut pins = BTreeMap::new();
    let mut seen_digests: BTreeSet<String> = BTreeSet::new();
    for (platform, arch) in [
        ("linux-x86_64", GateTargetArch::X86_64),
        ("linux-aarch64", GateTargetArch::Aarch64),
    ] {
        let platform_assets = assets
            .get(platform)
            .and_then(serde_json::Value::as_object)
            .ok_or_else(|| format!("{manifest}: assets.{platform} must be a JSON object"))?;
        if platform_assets.len() != GATE_PIN_TOOLS.len()
            || GATE_PIN_TOOLS
                .iter()
                .any(|tool| !platform_assets.contains_key(*tool))
        {
            return Err(format!(
                "{manifest}: assets.{platform} keys must be exactly {GATE_PIN_TOOLS:?}"
            ));
        }
        for tool in GATE_PIN_TOOLS {
            // The exact-key check above guarantees this tool entry exists.
            let pin_value = platform_assets.get(tool).expect("closed tool key");
            let pin = parse_gate_pin_entry(manifest, platform, tool, pin_value, &mut seen_digests)?;
            if tool == "spawn-gate" {
                pins.insert(arch, pin);
            }
        }
    }
    Ok(pins)
}

/// Exact-string check for one pinned release scalar; the diagnostic shapes
/// mirror the worker fetcher's isolated Python manifest validation.
fn require_gate_pin_scalar(
    object: &serde_json::Map<String, serde_json::Value>,
    manifest: &str,
    key: &str,
    expected: &str,
) -> Result<(), String> {
    match object.get(key).and_then(serde_json::Value::as_str) {
        Some(actual) if actual == expected => Ok(()),
        Some(actual) => Err(format!(
            "{manifest}: {key} must equal {expected:?} (got {actual:?})"
        )),
        None => Err(format!(
            "{manifest}: {key} must be the pinned string {expected:?}"
        )),
    }
}

/// Validate one tool pin object (`sha256` + `size`) in the closed manifest
/// domain. The digest must be 64 lowercase hex, not a repeated-character
/// placeholder, and pairwise distinct across all four assets; the size must
/// be a positive JSON integer. Returns the parsed pin.
fn parse_gate_pin_entry(
    manifest: &str,
    platform: &str,
    tool: &str,
    pin: &serde_json::Value,
    seen_digests: &mut BTreeSet<String>,
) -> Result<GatePin, String> {
    let pin_object = pin
        .as_object()
        .ok_or_else(|| format!("{manifest}: assets.{platform}.{tool} must be a JSON object"))?;
    if pin_object.len() != 2
        || !pin_object.contains_key("sha256")
        || !pin_object.contains_key("size")
    {
        return Err(format!(
            "{manifest}: assets.{platform}.{tool} pin keys must be exactly [\"sha256\", \"size\"]"
        ));
    }
    let sha256 = pin_object
        .get("sha256")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| format!("{manifest}: assets.{platform}.{tool}.sha256 must be a string"))?;
    let hex_ok = sha256.len() == 64
        && sha256
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
    if !hex_ok {
        return Err(format!(
            "{manifest}: assets.{platform}.{tool}.sha256 must be 64 lowercase hex characters"
        ));
    }
    // Mirror `len(set(digest)) == 1` in gate-fetch.sh: a run of one
    // repeated character is a placeholder, not a content digest.
    let distinct_bytes = sha256.bytes().collect::<BTreeSet<u8>>().len();
    if distinct_bytes <= 1 {
        return Err(format!(
            "{manifest}: assets.{platform}.{tool}.sha256 is a repeated-character placeholder"
        ));
    }
    let size = pin_object
        .get("size")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| {
            format!("{manifest}: assets.{platform}.{tool}.size must be a positive integer")
        })?;
    if size == 0 {
        return Err(format!(
            "{manifest}: assets.{platform}.{tool}.size must be positive"
        ));
    }
    if !seen_digests.insert(sha256.to_string()) {
        return Err(format!(
            "{manifest}: assets.{platform}.{tool}.sha256 duplicates another asset pin; all four digests must be pairwise distinct"
        ));
    }
    Ok(GatePin {
        sha256: sha256.to_string(),
        size,
    })
}

/// One validated gate slot observed in a controller tree: the static slot
/// table entry, the target parsed from its executable header, and the
/// permission mode bits (`mode & 0o777`). The SAME observations feed
/// requirement aggregation and the pack's slot validation, so placement is
/// derived from the exact regular, executable, header-validated slot inputs
/// the pack carries (Codex CR P1 #2).
#[derive(Debug, Clone, Copy)]
struct GateSlotObservation {
    slot: GateSlot,
    target: PackedGateTarget,
    mode: u32,
}

impl GateSlotObservation {
    /// The node resolver (`scripts/rsi/gate-bin.sh`) accepts only a regular
    /// non-symlink EXECUTABLE slot; a present file without any execute bit is
    /// rejected even when its ELF header is valid.
    fn executable(self) -> bool {
        self.mode & 0o111 != 0
    }
}

/// Read every present packaged gate slot through the no-follow regular-file
/// opener, parse its executable header and record its mode. Absent slots are
/// skipped; a symlink, non-regular file, unreadable header or
/// unidentifiable/corrupt binary is an error so judging/packing fails before
/// any job is queued for a worker that cannot execute the gate.
///
/// Production packing uses [`verify_controller_gate_inputs`], which opens
/// each slot once and reuses the descriptor for the key, aggregation and
/// stage copy; this direct reader remains for the focused observation-layer
/// tests (round-2 review P1 #3).
#[cfg(test)]
fn read_gate_slot_observations(controller: &Path) -> Result<Vec<GateSlotObservation>, String> {
    let mut observed = Vec::new();
    for slot in GATE_SLOTS {
        let shown = controller.join(slot.relative);
        let Some(mut gate) = open_regular_within(controller, slot.components)? else {
            continue;
        };
        let mode = gate
            .metadata()
            .map_err(|error| format!("{}: {error}", shown.display()))?
            .mode()
            & 0o777;
        let mut header = [0u8; GATE_HEADER_PROBE];
        let read = gate
            .read(&mut header)
            .map_err(|error| format!("{}: {error}", shown.display()))?;
        let target = parse_packed_gate_target(&header[..read]).map_err(|why| {
            format!(
                "{}: cannot determine the packaged spawn-gate target: {why}",
                shown.display()
            )
        })?;
        observed.push(GateSlotObservation { slot, target, mode });
    }
    Ok(observed)
}

/// One line naming a present slot and the target its header declares, for
/// aggregation diagnostics.
fn describe_gate_slot_target(slot: GateSlot, target: PackedGateTarget) -> String {
    format!(
        "{}={}/{}",
        slot.relative,
        target.os.holds_value(),
        target.arch.holds_value()
    )
}

/// Aggregate the validated observations of the controller's present gate
/// slots into the queue `requires` map. The slot contract is [`GATE_SLOTS`].
///
/// * No slot present -> `None` (an older controller keeps the pre-R2
///   requirement set).
/// * Every present slot must be a regular EXECUTABLE file (mode has an
///   execute bit): the node resolver's strict predicate rejects a 0644 named
///   ELF even though its header parses, so a non-executable slot fails closed
///   instead of contributing an architecture (Codex CR P1 #2).
/// * A per-arch slot's filename must name exactly the OS/arch its header
///   declares (`bin/spawn-gate-linux-x86_64` is a Linux x86_64 ELF,
///   `bin/spawn-gate-linux-aarch64` a Linux aarch64 ELF); a mismatch is a
///   packaging error and fails closed.
/// * Linux-wide placement (`{"os":"linux"}`, arch omitted) is allowed ONLY
///   when BOTH executable named slots are present and header-valid — the exact
///   pair the node-side resolver (`scripts/rsi/gate-bin.sh`) chooses between
///   by kernel. A different architecture mix (e.g. an x86_64 legacy gate
///   plus only the aarch64 named slot) must not collapse to Linux-wide; if
///   the observed Linux arches span more than one without the complete named
///   pair, aggregation errors (Codex CR P1 #2). A single Linux arch ->
///   `{"os":"linux","arch":<arch>}`.
/// * A single macOS target (the legacy positional from a macOS build) ->
///   `{"os":"macos","arch":<arch>}`; a mixed-OS or mixed-macOS-arch set is
///   contradictory and errors.
fn aggregate_gate_requires(
    observed: &[GateSlotObservation],
) -> Result<Option<BTreeMap<String, String>>, String> {
    if observed.is_empty() {
        return Ok(None);
    }
    for obs in observed {
        if !obs.executable() {
            return Err(format!(
                "{}: gate slot is present but not executable (mode {:04o}); the node resolver rejects non-executable slots",
                obs.slot.relative, obs.mode
            ));
        }
    }
    for obs in observed {
        let slot = obs.slot;
        let target = obs.target;
        if let Some(named_arch) = slot.named_arch
            && (target.os != GateTargetOs::Linux || target.arch != named_arch)
        {
            return Err(format!(
                "{}: the slot filename names linux-{} but its header is {}/{}",
                slot.relative,
                named_arch.holds_value(),
                target.os.holds_value(),
                target.arch.holds_value()
            ));
        }
    }
    let describe = || {
        observed
            .iter()
            .map(|obs| describe_gate_slot_target(obs.slot, obs.target))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let oses: BTreeSet<GateTargetOs> = observed.iter().map(|o| o.target.os).collect();
    let arches: BTreeSet<GateTargetArch> = observed.iter().map(|o| o.target.arch).collect();
    if oses.len() > 1 {
        return Err(format!(
            "controller gate slots mix operating systems ({}); a generation must target one OS family",
            describe()
        ));
    }
    let os = *oses.iter().next().expect("observed is non-empty");
    match os {
        GateTargetOs::Linux => {
            let has_named_x86 = observed
                .iter()
                .any(|o| o.slot.named_arch == Some(GateTargetArch::X86_64));
            let has_named_arm = observed
                .iter()
                .any(|o| o.slot.named_arch == Some(GateTargetArch::Aarch64));
            if has_named_x86 && has_named_arm {
                Ok(Some(BTreeMap::from([(
                    "os".to_string(),
                    GateTargetOs::Linux.holds_value().to_string(),
                )])))
            } else if arches.len() >= 2 {
                Err(format!(
                    "controller gate slots span multiple Linux architectures without the complete \
                     executable named pair bin/spawn-gate-linux-x86_64 and \
                     bin/spawn-gate-linux-aarch64; Linux-wide placement requires both named slots ({})",
                    describe()
                ))
            } else {
                let arch = *arches.iter().next().expect("observed is non-empty");
                Ok(Some(gate_target_requires(PackedGateTarget { os, arch })))
            }
        }
        GateTargetOs::MacOs if arches.len() == 1 => {
            let arch = *arches.iter().next().expect("observed is non-empty");
            Ok(Some(gate_target_requires(PackedGateTarget { os, arch })))
        }
        GateTargetOs::MacOs => Err(format!(
            "controller gate slots mix macOS architectures ({}); a generation must target one architecture",
            describe()
        )),
    }
}

/// Read the controller's packaged gate slots through the no-follow regular
/// file opener and return the scheduling requirements their aggregated
/// validated observations impose. `None` when the controller ships no gate
/// slot (older controllers keep the pre-R2 requirement set); a present but
/// non-executable, unidentifiable, corrupt or internally inconsistent slot
/// set is an error so the judging fails before any job is queued for a worker
/// that cannot execute the gate.
///
/// Production `publish` carries the map out of
/// [`verify_controller_gate_inputs`] instead of re-reading the tree; this
/// wrapper stays for the focused filesystem/aggregation tests.
#[cfg(test)]
fn packaged_gate_requires(controller: &Path) -> Result<Option<BTreeMap<String, String>>, String> {
    let observed = read_gate_slot_observations(controller)?;
    aggregate_gate_requires(&observed)
}

/// The mode/size/sha256 descriptor the controller pack key encodes for one
/// opened regular file (a gate slot or the pin manifest). `mode` is already
/// masked with `0o7777`, exactly as the key stream's
/// `present\0<mode octal>\0<size>\0<digest>` record uses it.
#[derive(Debug, Clone)]
struct KeyFileDescriptor {
    mode: u32,
    size: u64,
    digest: String,
}

/// One present gate slot opened exactly once for a controller pack: the
/// exact whole-file bytes read from the no-follow regular file plus the
/// snapshot facts the v4 cache key, the header/placement aggregation and
/// the stage write all use.
struct VerifiedGateSlot {
    slot: GateSlot,
    /// The complete slot file read once in the verification pass; the pack
    /// stage writes this buffer verbatim (no reopen, seek or second read).
    bytes: Vec<u8>,
    /// Permission bits for the cache-key descriptor (`mode & 0o7777`).
    key_mode: u32,
    /// Permission bits for the executable/placement observation (`mode & 0o777`).
    obs_mode: u32,
    target: PackedGateTarget,
    digest: String,
    size: u64,
}

impl VerifiedGateSlot {
    /// The descriptor record the shared key encoder appends for this slot.
    fn key_descriptor(&self) -> KeyFileDescriptor {
        KeyFileDescriptor {
            mode: self.key_mode,
            size: self.size,
            digest: self.digest.clone(),
        }
    }

    /// The observation fed to [`aggregate_gate_requires`].
    fn observation(&self) -> GateSlotObservation {
        GateSlotObservation {
            slot: self.slot,
            target: self.target,
            mode: self.obs_mode,
        }
    }
}

/// The pin manifest opened and validated once for a pack: its exact bytes
/// (written verbatim into the stage with the original permission bits) and
/// the key descriptor facts.
struct VerifiedGateManifest {
    key_mode: u32,
    bytes: Vec<u8>,
    digest: String,
    size: u64,
}

impl VerifiedGateManifest {
    fn key_descriptor(&self) -> KeyFileDescriptor {
        KeyFileDescriptor {
            mode: self.key_mode,
            size: self.size,
            digest: self.digest.clone(),
        }
    }
}

/// The opened pin-manifest snapshot plus the closed-domain pins parsed from
/// its bytes; the pins cross-check the named per-arch slots before packing.
struct VerifiedGateManifestWithPins {
    manifest: VerifiedGateManifest,
    pins: BTreeMap<GateTargetArch, GatePin>,
}

/// The single open-once, verify-before-cache snapshot of a controller's gate
/// inputs. Every gate slot and the pin manifest are opened through
/// [`open_regular_within`] exactly once; the retained handles are reused for
/// the stage copy so no gate path is reopened between verification and
/// packing (round-2 review P1 #1 cached-pack pin bypass and P1 #3
/// placement-vs-artifact TOCTOU).
struct VerifiedControllerGates {
    slots: Vec<VerifiedGateSlot>,
    manifest: Option<VerifiedGateManifest>,
    /// Placement requirements aggregated from the same validated slot
    /// observations the pack carries; threaded into the job's `requires`
    /// without a second/third read of `controller/bin/*`.
    gate_requires: Option<BTreeMap<String, String>>,
}

/// Open and validate every gate input of `controller` ONCE. This is the pack
/// path's trust boundary and runs BEFORE the v4 key derivation and any
/// cache lookup, so a pre-seeded or stale cache entry for a controller whose
/// gates fail verification can never serve a cached artifact (round-2 review
/// P1 #1).
///
/// For each present [`GATE_SLOTS`] entry the descriptor records its mode
/// masked `& 0o7777` (key) and `& 0o777` (observation), parses the
/// executable header to a [`PackedGateTarget`], and takes `(sha256,size)`
/// from a rewind-then-[`hash_reader`] of the SAME retained handle. The
/// manifest, when present, is read whole and checked by the strict closed
/// domain parser; a named slot without a regular manifest fails closed with
/// the established phrase; every present NAMED slot's descriptor is compared
/// to its exact platform `spawn-gate` pin with the established mismatch
/// shape. Finally the observations are aggregated once into `gate_requires`.
fn verify_controller_gate_inputs(controller: &Path) -> Result<VerifiedControllerGates, String> {
    let mut slots: Vec<VerifiedGateSlot> = Vec::new();
    let mut observations: Vec<GateSlotObservation> = Vec::new();
    for slot in GATE_SLOTS {
        if let Some(verified_slot) = verify_gate_slot(controller, slot)? {
            observations.push(verified_slot.observation());
            slots.push(verified_slot);
        }
    }

    let mut manifest: Option<VerifiedGateManifest> = None;
    if let Some(verified_manifest) = verify_gate_manifest(controller)? {
        assert_named_slots_match_pins(&slots, &verified_manifest.pins)?;
        manifest = Some(verified_manifest.manifest);
    } else if slots.iter().any(|slot| slot.slot.named_arch.is_some()) {
        let names = slots
            .iter()
            .filter(|slot| slot.slot.named_arch.is_some())
            .map(|slot| slot.slot.relative)
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!(
            "controller pack carries named gate slots ({names}) but no regular deploy/gate/pin-manifest.json; \
             named slots require the protected pin manifest and exact size/SHA verification"
        ));
    }

    let gate_requires = aggregate_gate_requires(&observations)?;
    if slots.is_empty() {
        // Root cause 9 (production 2026-12-05): a controller generation
        // without any packaged gate binary packed a ControllerPack with no
        // `bin/spawn-gate*`; every remote gate then failed inside ~2 s with a
        // vague `exit 3` on the node (the gate resolver found no runner).
        // Fail at pack time with the exact missing paths and remediation so
        // the integrator log and the abort reason name the real defect.
        return Err(controller_gate_bin_missing_diagnostic(controller));
    }
    Ok(VerifiedControllerGates {
        slots,
        manifest,
        gate_requires,
    })
}

/// The fail-closed diagnostic for a controller generation that carries no
/// readable packaged gate slot (`bin/spawn-gate`, `bin/spawn-gate-linux-x86_64`
/// or `bin/spawn-gate-linux-aarch64`).
fn controller_gate_bin_missing_diagnostic(controller: &Path) -> String {
    format!(
        "controller pack for {} carries no gate binary: none of \
         bin/spawn-gate, bin/spawn-gate-linux-x86_64 or \
         bin/spawn-gate-linux-aarch64 is present as a readable executable slot. \
         A remote node unpacks this pack and its gate exits 3 within seconds \
         because it has no spawn-gate runner (the vague remote `exit 3` root \
         cause). Build the controller generation with `deploy/controller.sh \
         build` (it stages the per-arch slots via scripts/rsi/gate-fetch.sh) \
         or point the integrator at a controller checkout whose bin/ holds the \
         slots. SPAWN_GATE_BIN only pins the controller-host local gate and \
         is deliberately never forwarded to a node grant.",
        controller.display()
    )
}

/// Read a gate input through a hard size cap and return its exact bytes.
/// When the caller already sampled the file metadata, a declared length over
/// `max_bytes` is rejected BEFORE allocating any buffer. The read itself is
/// capped at `max_bytes + 1` via [`std::io::Read::take`], which also catches
/// a file that grew after the metadata sample or a stream with no known
/// length; one byte past the cap fails closed with the established
/// `exceeds maximum allowed size` diagnostic naming `shown`.
fn read_bounded(
    reader: &mut impl std::io::Read,
    meta_len: Option<u64>,
    max_bytes: u64,
    shown: &Path,
) -> Result<Vec<u8>, String> {
    if let Some(len) = meta_len
        && len > max_bytes
    {
        return Err(format!(
            "{}: exceeds maximum allowed size of {max_bytes} bytes ({len} bytes)",
            shown.display()
        ));
    }
    let mut bytes = Vec::new();
    std::io::Read::take(reader, max_bytes + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("{}: {error}", shown.display()))?;
    if bytes.len() as u64 > max_bytes {
        return Err(format!(
            "{}: exceeds maximum allowed size of {max_bytes} bytes",
            shown.display()
        ));
    }
    Ok(bytes)
}

/// Open one gate slot exactly once through [`open_regular_within`] and
/// snapshot its mode from a single metadata call, its executable-header
/// target from the buffer prefix and its SHA-256/size from the SAME whole-file
/// byte buffer the pack stage writes. Returns `None` when the slot path is
/// absent; a symlink, non-regular file or unreadable/corrupt slot is an
/// error.
fn verify_gate_slot(controller: &Path, slot: GateSlot) -> Result<Option<VerifiedGateSlot>, String> {
    let shown = controller.join(slot.relative);
    let Some(mut file) = open_regular_within(controller, slot.components)? else {
        return Ok(None);
    };
    let metadata = file
        .metadata()
        .map_err(|error| format!("{}: {error}", shown.display()))?;
    let key_mode = metadata.mode() & 0o7777;
    let obs_mode = metadata.mode() & 0o777;
    let bytes = read_bounded(&mut file, Some(metadata.len()), MAX_GATE_SLOT_BYTES, &shown)?;
    let header_len = bytes.len().min(GATE_HEADER_PROBE);
    let target = parse_packed_gate_target(&bytes[..header_len]).map_err(|why| {
        format!(
            "{}: cannot determine the packaged spawn-gate target: {why}",
            shown.display()
        )
    })?;
    let (digest, size) =
        hash_reader(&mut &bytes[..]).map_err(|error| format!("{}: {error}", shown.display()))?;
    Ok(Some(VerifiedGateSlot {
        slot,
        bytes,
        key_mode,
        obs_mode,
        target,
        digest,
        size,
    }))
}

/// Open the pin manifest exactly once, read and hash its bytes and run the
/// strict closed-domain parser. Returns the retained snapshot (its bytes are
/// staged verbatim) together with the parsed pins; `None` when the manifest
/// path is absent.
fn verify_gate_manifest(controller: &Path) -> Result<Option<VerifiedGateManifestWithPins>, String> {
    let manifest_shown = controller.join("deploy/gate/pin-manifest.json");
    let Some(mut file) = open_regular_within(controller, &GATE_PIN_MANIFEST)? else {
        return Ok(None);
    };
    let metadata = file
        .metadata()
        .map_err(|error| format!("{}: {error}", manifest_shown.display()))?;
    let key_mode = metadata.mode() & 0o7777;
    let bytes = read_bounded(
        &mut file,
        Some(metadata.len()),
        MAX_GATE_PIN_MANIFEST_BYTES,
        &manifest_shown,
    )?;
    let (digest, size) = hash_reader(&mut &bytes[..])
        .map_err(|error| format!("{}: {error}", manifest_shown.display()))?;
    let pins = parse_gate_pin_manifest(&bytes)?;
    Ok(Some(VerifiedGateManifestWithPins {
        manifest: VerifiedGateManifest {
            key_mode,
            bytes,
            digest,
            size,
        },
        pins,
    }))
}

/// Assert every present named slot's snapshot matches its exact platform
/// `spawn-gate` pin (size and lowercase-hex SHA-256) from the manifest.
fn assert_named_slots_match_pins(
    slots: &[VerifiedGateSlot],
    pins: &BTreeMap<GateTargetArch, GatePin>,
) -> Result<(), String> {
    for verified in slots.iter().filter(|slot| slot.slot.named_arch.is_some()) {
        let arch = verified
            .slot
            .named_arch
            .expect("the filter only keeps named slots");
        let pin = pins.get(&arch).ok_or_else(|| {
            format!(
                "{}: pin manifest has no {} spawn-gate pin",
                verified.slot.relative,
                arch.holds_value()
            )
        })?;
        if verified.size != pin.size || verified.digest != pin.sha256 {
            return Err(format!(
                "{}: staged named slot bytes do not match the protected pin for {} \
                 (staged sha256={} size={}; pin sha256={} size={})",
                verified.slot.relative,
                arch.holds_value(),
                verified.digest,
                verified.size,
                pin.sha256,
                pin.size
            ));
        }
    }
    Ok(())
}

/// The sha256 of the controller's web lockfile in [`WEB_LOCKS`] precedence
/// order (`web/package-lock.json` when present, else `web/pnpm-lock.yaml`),
/// when it has one ([`open_web_lock`] and [`open_regular_within`]: a
/// symlink is an error, never followed): what `requires.web_lock` names
/// ([`Primary::requires_of`] publishes it).
#[cfg(test)]
pub(super) fn web_lock(controller: &Path) -> Result<Option<String>, String> {
    let Some((rel_path, mut file)) = open_web_lock(controller)? else {
        return Ok(None);
    };
    hash_reader(&mut file)
        .map(|(digest, _)| Some(digest))
        .map_err(|error| format!("{}: {error}", controller.join(rel_path).display()))
}

/// The controller's `scripts/` when it is a directory (what is packed),
/// `None` when it is absent or something else; a symlink is an error,
/// never followed to a tree outside the controller.
fn controller_scripts(controller: &Path) -> Result<Option<PathBuf>, String> {
    let scripts = controller.join("scripts");
    match std::fs::symlink_metadata(&scripts) {
        Ok(meta) if meta.file_type().is_symlink() => Err(format!(
            "{} is a symbolic link: not followed",
            scripts.display()
        )),
        Ok(meta) if meta.is_dir() => Ok(Some(scripts)),
        Ok(_) => Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("{}: {error}", scripts.display())),
    }
}

/// `components` under `root` opened as a regular file without following a
/// symlink below `root`: each directory on the way, then the file, opened
/// relative to the one before with `O_NOFOLLOW` (`root` itself may lie
/// under a link, as a scratch directory does). What a candidate's
/// controller tree names is read from the tree itself, never from where a
/// link in it points. `None` when a component is absent, or one on the way
/// is no directory (nothing there to read); an error, failing closed, when
/// one is a symlink, the file is no regular file (a directory, a FIFO, a
/// socket, a device), or a component cannot be opened for another reason.
pub(super) fn open_regular_within(
    root: &Path,
    components: &[&str],
) -> Result<Option<std::fs::File>, String> {
    use rustix::fs::{Mode, OFlags};
    let Some((last, parents)) = components.split_last() else {
        return Err(format!("{}: no file named", root.display()));
    };
    let mut path = root.to_path_buf();
    let mut dir = rustix::fs::open(
        root,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| format!("{}: {error}", root.display()))?;
    for part in parents {
        path.push(part);
        dir = match rustix::fs::openat(
            &dir,
            *part,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(next) => next,
            Err(error) => return unopened(&path, error),
        };
    }
    path.push(last);
    let file = match rustix::fs::openat(
        &dir,
        *last,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(opened) => std::fs::File::from(opened),
        Err(error) => return unopened(&path, error),
    };
    let meta = file
        .metadata()
        .map_err(|error| format!("{}: {error}", path.display()))?;
    if !meta.file_type().is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    Ok(Some(file))
}

/// What a component `path` that did not open (`error`) comes to
/// ([`open_regular_within`]): absent, or no directory where one was
/// needed, is nothing to read; a symlink (`ELOOP`, or `ENOTDIR` for a link
/// where a directory was needed) or anything else is an error.
fn unopened(path: &Path, error: rustix::io::Errno) -> Result<Option<std::fs::File>, String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(format!(
            "{} is a symbolic link: not followed",
            path.display()
        )),
        Ok(meta) if error == rustix::io::Errno::NOTDIR && !meta.is_dir() => Ok(None),
        Err(missing)
            if error == rustix::io::Errno::NOENT
                && missing.kind() == std::io::ErrorKind::NotFound =>
        {
            Ok(None)
        }
        _ => Err(format!("{}: {error}", path.display())),
    }
}

/// `file` (a descriptor its caller opened and checked) copied to `to`
/// with its permission bits, as `cp` stages a file: the bytes staged are
/// the ones that descriptor reads.
fn copy_open(file: &mut std::fs::File, to: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt as _;
    let fail = |error: std::io::Error| format!("{}: {error}", to.display());
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent).map_err(fail)?;
    }
    let mode = file.metadata().map_err(fail)?.mode() & 0o777;
    let mut out = std::fs::File::create(to).map_err(fail)?;
    std::io::copy(file, &mut out).map_err(fail)?;
    std::fs::set_permissions(to, std::fs::Permissions::from_mode(mode)).map_err(fail)
}

/// Length-prefixed field of the controller pack key stream.
fn key_field(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_be_bytes());
    hasher.update(bytes);
}

/// Append one self-describing gate record: the caller's path label followed
/// by the fixed `absent` marker or the `present\0<mode octal>\0<size>\0
/// <digest>` descriptor. The record bytes are identical whether the
/// descriptor was hashed by the key pass itself or snapshotted once by
/// [`verify_controller_gate_inputs`].
fn append_key_file_record(key: &mut Sha256, label: &[u8], descriptor: Option<KeyFileDescriptor>) {
    key_field(key, label);
    match descriptor {
        None => key_field(key, b"absent"),
        Some(descriptor) => key_field(
            key,
            format!(
                "present\0{:o}\0{}\0{}",
                descriptor.mode, descriptor.size, descriptor.digest
            )
            .as_bytes(),
        ),
    }
}

/// Snapshot the key descriptor of an opened regular file at its current
/// position (callers open it at offset zero).
fn key_descriptor_from_file(
    file: &mut std::fs::File,
    shown: &Path,
) -> Result<KeyFileDescriptor, String> {
    let unread = |error: std::io::Error| format!("{}: {error}", shown.display());
    let mode = file.metadata().map_err(unread)?;
    let mode = mode.mode() & 0o7777;
    let (digest, size) = hash_reader(file).map_err(unread)?;
    Ok(KeyFileDescriptor { mode, size, digest })
}

/// Everything the controller pack key covers, with the domain label and the
/// gate descriptors supplied either by the verify snapshot (production pack
/// path: verification, key derivation and staging share one open) or by
/// opening the tree here (the direct unit-test entry).
struct ControllerKeyInputs<'a> {
    label: &'static [u8],
    controller: &'a Path,
    controller_commit: &'a str,
    scenarios: &'a Path,
    scenarios_at: &'a Path,
    scenarios_sha256: &'a str,
    verified: Option<&'a VerifiedControllerGates>,
}

fn encode_controller_pack_key(inputs: &ControllerKeyInputs<'_>) -> Result<String, String> {
    let label = inputs.label;
    let controller = inputs.controller;
    let controller_commit = inputs.controller_commit;
    let scenarios = inputs.scenarios;
    let scenarios_at = inputs.scenarios_at;
    let scenarios_sha256 = inputs.scenarios_sha256;
    let verified = inputs.verified;
    let mut key = Sha256::new();
    key_field(&mut key, label);
    key_field(&mut key, controller_commit.as_bytes());
    key_field(&mut key, scenarios_at.as_os_str().as_bytes());
    key_field(&mut key, scenarios_sha256.as_bytes());
    // As `stage_verified_pack` decides: packed when it is a directory, an
    // error when it is a symlink.
    if let Some(scripts) = controller_scripts(controller)? {
        key_field(&mut key, b"scripts:present");
        key_field(
            &mut key,
            pack_tree_digest(&scripts, Path::new("scripts"))?.as_bytes(),
        );
    } else {
        key_field(&mut key, b"scripts:absent");
    }
    key_field(&mut key, b"scenarios:present");
    key_field(
        &mut key,
        pack_tree_digest(scenarios, Path::new("scenarios"))?.as_bytes(),
    );
    if let Some((rel_path, mut lock)) = open_web_lock(controller)? {
        let shown = controller.join(rel_path);
        let descriptor = key_descriptor_from_file(&mut lock, &shown)?;
        key_field(&mut key, b"web-lock:present");
        // The relative path is part of the record: a swap between
        // `web/package-lock.json` and `web/pnpm-lock.yaml` (even with
        // identical bytes, mode and size) derives a different key.
        key_field(
            &mut key,
            format!(
                "{rel_path}\0{:o}\0{}\0{}",
                descriptor.mode, descriptor.size, descriptor.digest
            )
            .as_bytes(),
        );
    } else {
        key_field(&mut key, b"web-lock:absent");
    }
    // Every gate slot is part of the controller revision's pack: each
    // slot's presence, mode and bytes invalidate the key independently, so
    // adding or changing one arch slot never reuses a pack keyed without it.
    for slot in GATE_SLOTS {
        let label = format!("gate-slot:{}", slot.relative);
        if let Some(verified) = verified {
            let descriptor = verified
                .slots
                .iter()
                .find(|candidate| candidate.slot.relative == slot.relative)
                .map(VerifiedGateSlot::key_descriptor);
            append_key_file_record(&mut key, label.as_bytes(), descriptor);
        } else {
            let shown = controller.join(slot.relative);
            let descriptor = match open_regular_within(controller, slot.components)? {
                Some(mut gate) => Some(key_descriptor_from_file(&mut gate, &shown)?),
                None => None,
            };
            append_key_file_record(&mut key, label.as_bytes(), descriptor);
        }
    }
    // The pin manifest the slots were built from rides the pack and is
    // covered by the key the same way (presence, mode, size, digest).
    let manifest_label = b"gate-manifest:deploy/gate/pin-manifest.json";
    if let Some(verified) = verified {
        append_key_file_record(
            &mut key,
            manifest_label,
            verified
                .manifest
                .as_ref()
                .map(VerifiedGateManifest::key_descriptor),
        );
    } else {
        let manifest_shown = controller.join("deploy/gate/pin-manifest.json");
        let descriptor = match open_regular_within(controller, &GATE_PIN_MANIFEST)? {
            Some(mut manifest) => Some(key_descriptor_from_file(&mut manifest, &manifest_shown)?),
            None => None,
        };
        append_key_file_record(&mut key, manifest_label, descriptor);
    }
    Ok(hex(&key.finalize()))
}

/// The cache key of a `controller_pack` ([`Artifacts::controller_pack`]):
/// a sha256 over everything the pack holds, so no change the pack would
/// carry can be served from a stale cache entry. Fields, each
/// length-prefixed, under the `controller-pack-key-v4` domain label: the
/// controller's commit, `scenarios_at`, the set's `scenarios_sha256`, a
/// digest of the controller's `scripts/` (kinds, modes, contents and link
/// targets, walked in bytewise path order; absent marked as such), a digest
/// of the `scenarios` tree (kinds, modes, contents and link targets), the
/// detected web lockfile record — its controller-relative path
/// (`web/package-lock.json` in precedence over `web/pnpm-lock.yaml`), mode,
/// size and sha256 (absent marked as such) — the mode, size and
/// sha256-or-absent of EACH of the three gate slots in
/// [`GATE_SLOTS`] (`bin/spawn-gate`, `bin/spawn-gate-linux-x86_64`,
/// `bin/spawn-gate-linux-aarch64`), and the mode, size and sha256-or-absent
/// of `deploy/gate/pin-manifest.json`.
///
/// The v4 label exists because CR round 2 found that v3 keys were computed
/// over gate descriptors BEFORE the strict pin verification and the
/// open-once snapshot were enforced: a pre-seeded or stale v3 cache entry
/// for a controller whose named slots failed pin/placement verification
/// could be served without any verification running. v4 invalidates every
/// v3-era cache entry and every production v4 key is derived only from
/// descriptors of a [`verify_controller_gate_inputs`] snapshot (the direct
/// [`controller_pack_key`] entry still verifies first inside
/// [`Artifacts::controller_pack`]). The v3 label exists because v2 keys
/// covered only the legacy `bin/spawn-gate`: a multi-arch generation adds
/// two arch slots and the pin manifest. The v2 label existed because v1 keys
/// did not cover the gate binary at all. Cargo lockfiles listed in
/// [`TREE_SKIP_REGISTRY`] are skipped to match `tar --exclude`. An entry
/// that cannot be read is an error: the caller packs uncached then.
#[cfg(test)]
pub(super) fn controller_pack_key(
    controller: &Path,
    controller_commit: &str,
    scenarios: &Path,
    scenarios_at: &Path,
    scenarios_sha256: &str,
) -> Result<String, String> {
    encode_controller_pack_key(&ControllerKeyInputs {
        label: b"controller-pack-key-v4",
        controller,
        controller_commit,
        scenarios,
        scenarios_at,
        scenarios_sha256,
        verified: None,
    })
}

/// The v4 key derived from a verified snapshot: byte-for-byte the same
/// stream [`controller_pack_key`] produces for the same tree, but the gate
/// descriptors come from the single open-once verification pass so the key
/// cannot describe bytes different from those staged and checked.
fn controller_pack_key_from_verified(
    controller: &Path,
    controller_commit: &str,
    scenarios: &Path,
    scenarios_at: &Path,
    scenarios_sha256: &str,
    verified: &VerifiedControllerGates,
) -> Result<String, String> {
    encode_controller_pack_key(&ControllerKeyInputs {
        label: b"controller-pack-key-v4",
        controller,
        controller_commit,
        scenarios,
        scenarios_at,
        scenarios_sha256,
        verified: Some(verified),
    })
}

/// The CR1-era v3 key encoding over the current tree, retained only by the
/// CR2 regression proving v3 cache markers live in a separate namespace and
/// are never consulted under v4.
#[cfg(test)]
pub(super) fn controller_pack_key_legacy_v3(
    controller: &Path,
    controller_commit: &str,
    scenarios: &Path,
    scenarios_at: &Path,
    scenarios_sha256: &str,
) -> Result<String, String> {
    encode_controller_pack_key(&ControllerKeyInputs {
        label: b"controller-pack-key-v3",
        controller,
        controller_commit,
        scenarios,
        scenarios_at,
        scenarios_sha256,
        verified: None,
    })
}

/// A deterministic digest of the packed tree at `root` (not following links):
/// one length-prefixed record per entry, sorted bytewise by relative path,
/// of its kind, its permission bits and its content's sha256 (a file),
/// its target (a link) or nothing more (a directory), skipping cargo lock
/// files in [`TREE_SKIP_REGISTRY`] to match `tar --exclude`.
/// Any other kind of entry, or one that cannot be read, is an error.
fn pack_tree_digest(root: &Path, label: &Path) -> Result<String, String> {
    fn collect(
        path: &Path,
        relative: &Path,
        out: &mut Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<(), String> {
        let fail = |error: std::io::Error| format!("{}: {error}", path.display());
        let meta = std::fs::symlink_metadata(path).map_err(fail)?;
        let kind = meta.file_type();
        let mode = meta.mode() & 0o7777;
        let mut record = Vec::new();
        if kind.is_symlink() {
            record.extend_from_slice(b"link\0");
            record.extend_from_slice(
                std::fs::read_link(path)
                    .map_err(fail)?
                    .as_os_str()
                    .as_bytes(),
            );
        } else if kind.is_file() {
            let (digest, size) = hash_file(path).map_err(fail)?;
            record.extend_from_slice(format!("file\0{mode:o}\0{size}\0{digest}").as_bytes());
        } else if kind.is_dir() {
            record.extend_from_slice(format!("dir\0{mode:o}").as_bytes());
        } else {
            return Err(format!(
                "{} is neither a file, a directory nor a link",
                path.display()
            ));
        }
        out.push((relative.as_os_str().as_bytes().to_vec(), record));
        if kind.is_dir() {
            for entry in std::fs::read_dir(path).map_err(fail)? {
                let entry = entry.map_err(fail)?;
                let name = entry.file_name();
                if TREE_SKIP_REGISTRY
                    .iter()
                    .any(|skip| name.as_bytes() == skip.as_bytes())
                {
                    continue;
                }
                collect(&entry.path(), &relative.join(&name), out)?;
            }
        }
        Ok(())
    }
    let mut entries = Vec::new();
    collect(root, label, &mut entries)?;
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let mut all = Sha256::new();
    for (relative, record) in entries {
        all.update((relative.len() as u64).to_be_bytes());
        all.update(&relative);
        all.update((record.len() as u64).to_be_bytes());
        all.update(&record);
    }
    Ok(hex(&all.finalize()))
}

/// A fresh job id: `<prefix>-<the candidate's first 12 hex>-<8 random
/// lower-case letters and digits>` (`^[a-z0-9][a-z0-9._-]{7,63}$`).
pub(super) fn job_id(prefix: &str, candidate: &str) -> String {
    let mut random = [0u8; 8];
    let _ = std::fs::File::open("/dev/urandom").and_then(|mut file| file.read_exact(&mut random));
    let alphabet = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let tail: String = random
        .iter()
        .map(|byte| char::from(alphabet[usize::from(*byte) % alphabet.len()]))
        .collect();
    let head: String = candidate
        .chars()
        .filter(char::is_ascii_hexdigit)
        .take(12)
        .collect::<String>()
        .to_ascii_lowercase();
    format!("{prefix}-{head}-{tail}")
}

/// What a remote gate is given: its immutable inputs (what the node must
/// judge, and say it judged), its environment and its artifacts.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct GateJob {
    pub(super) kind: RemoteJobKind,
    pub(super) job_id: String,
    /// The judging it serves (a remote job's field is `judging_id`, never
    /// `judging`: F11).
    pub(super) judging_id: Option<String>,
    pub(super) task_id: Option<i64>,
    /// Its place on the queue: higher first, none for 0 (an owner's landing
    /// gate is [`OWNER_PRIORITY`]).
    pub(super) priority: Option<i32>,
    /// The repository's name for the node's mirror.
    pub(super) repo: String,
    /// `{base, candidate, controller, scenarios_sha256, scenario}`.
    pub(super) inputs: Value,
    pub(super) env: BTreeMap<String, String>,
    pub(super) artifacts: Vec<ArtifactUrl>,
    /// What a node must hold (`registry`, `web_lock`, `toolchain`, `pg`).
    pub(super) requires: BTreeMap<String, String>,
    /// The labels a node must advertise: the mission's `node_labels`.
    pub(super) required_labels: Vec<String>,
}

impl GateJob {
    /// The job as `spawn_remote_job_enqueue` takes it: its `spec` is what
    /// the gateway puts in the grant beside the row's own fields.
    #[cfg(test)]
    pub(super) fn spec(&self) -> RemoteJobSpec {
        self.spec_with_tmpfs_mb(GATE_TMPFS_MB)
    }

    /// Like [`Self::spec`], reserving `tmpfs_mb` MiB of L0 tmpfs in `cost`.
    pub(super) fn spec_with_tmpfs_mb(&self, tmpfs_mb: i64) -> RemoteJobSpec {
        let mut inputs = json!({"repo": self.repo});
        for field in super::inputs::FIELDS {
            inputs[field] = self.inputs.get(field).cloned().unwrap_or(Value::Null);
        }
        RemoteJobSpec {
            job_id: self.job_id.clone(),
            kind: self.kind,
            cell_id: None,
            priority: self.priority,
            judging_id: self.judging_id.clone(),
            mission_id: None,
            task_id: self.task_id,
            spec: json!({
                "timeout_s": GATE_TIMEOUT_S,
                "inputs": inputs,
                "env": self.env,
                "artifact_urls": self.artifacts,
                // The grant's `requires`, as the gateway builds it from the
                // spec; the row's own copy schedules.
                "requires": self.requires,
            }),
            requires: self.requires.clone(),
            cost: BTreeMap::from([
                ("gate_sandbox".to_string(), 1),
                ("tmpfs_mb".to_string(), tmpfs_mb),
            ]),
            base_commit: self.inputs["base"].as_str().map(str::to_string),
            max_attempts: None,
            queue_wait_ms: None,
            attended_on: None,
            required_labels: self.required_labels.clone(),
        }
    }
}

/// Compute the next gate's `tmpfs_mb` reservation from recent finished runs.
///
/// Uses `max(peak * 1.35 + headroom, overflow_req * 1.5)`, rounded up to
/// [`ADAPTIVE_TMPFS_STEP_MB`] and clamped to
/// `[ADAPTIVE_TMPFS_FLOOR_MB, ADAPTIVE_TMPFS_CEILING_MB]`. Falls back to
/// [`ADAPTIVE_TMPFS_DEFAULT_MB`] when neither signal is present.
pub(super) fn adaptive_gate_tmpfs_mb(samples: &[GateTmpfsSample]) -> i64 {
    let from_peak = samples
        .iter()
        .filter_map(|s| s.peak_mb.filter(|&mb| mb > 0))
        .max()
        .map(|peak| {
            peak.saturating_mul(135)
                .saturating_div(100)
                .saturating_add(ADAPTIVE_TMPFS_HEADROOM_MB)
        });
    let from_overflow = samples
        .iter()
        .filter(|s| s.overflowed && s.requested_mb > 0)
        .map(|s| s.requested_mb)
        .max()
        .map(|req| req.saturating_mul(3).saturating_div(2));
    let Some(raw) = from_peak.max(from_overflow) else {
        return ADAPTIVE_TMPFS_DEFAULT_MB;
    };
    let rounded = raw
        .saturating_add(ADAPTIVE_TMPFS_STEP_MB - 1)
        .saturating_div(ADAPTIVE_TMPFS_STEP_MB)
        .saturating_mul(ADAPTIVE_TMPFS_STEP_MB);
    rounded.clamp(ADAPTIVE_TMPFS_FLOOR_MB, ADAPTIVE_TMPFS_CEILING_MB)
}

/// Queue `job` (`spawn_remote_job_enqueue`), sizing `tmpfs_mb` from recent
/// finished runs for `job.repo` and falling back to [`GATE_TMPFS_MB`].
pub(super) fn enqueue(store: &PostgresStore, job: &GateJob) -> Result<String, String> {
    let tmpfs_mb = match store.recent_gate_tmpfs_samples(&job.repo, ADAPTIVE_TMPFS_SAMPLE_LIMIT) {
        Ok(samples) => adaptive_gate_tmpfs_mb(&samples),
        Err(error) => {
            eprintln!(
                "integrate: adaptive tmpfs lookup failed for {}: {error}; using default {} MiB",
                job.repo, GATE_TMPFS_MB
            );
            GATE_TMPFS_MB
        }
    };
    store
        .remote_job_enqueue(&job.spec_with_tmpfs_mb(tmpfs_mb))
        .map_err(|error| error.to_string())
}

static FAILOVER_POLICY_SYNCED: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct FailoverPolicyOverrides {
    /// Silent-node threshold override in milliseconds.
    pub(super) lost: Option<i64>,
    /// Remote-job lease duration override in milliseconds.
    pub(super) lease_ttl: Option<i64>,
    /// Post-expiry `result_pending` grace override in milliseconds.
    pub(super) grace: Option<i64>,
}

impl FailoverPolicyOverrides {
    pub(super) fn is_empty(self) -> bool {
        self.lost.is_none() && self.lease_ttl.is_none() && self.grace.is_none()
    }

    pub(super) fn apply_to(self, base: NodeFailoverPolicy) -> (i64, i64, i64) {
        (
            self.lost.unwrap_or(base.lost_ms),
            self.lease_ttl.unwrap_or(base.lease_ttl_ms),
            self.grace.unwrap_or(base.grace_ms),
        )
    }
}

fn parse_policy_bound_ms(
    env_name: &str,
    raw: Option<&str>,
    min_ms: i64,
    max_ms: i64,
    warnings: &mut Vec<String>,
) -> Option<i64> {
    let text = raw?.trim();
    if text.is_empty() {
        return None;
    }
    match text.parse::<i64>().ok().and_then(|s| s.checked_mul(1000)) {
        Some(ms) if (min_ms..=max_ms).contains(&ms) => Some(ms),
        _ => {
            warnings.push(format!(
                "{env_name}: {text:?} is not whole seconds from {} to {}; ignoring override",
                min_ms / 1000,
                max_ms / 1000
            ));
            None
        }
    }
}

pub(super) fn parse_failover_policy_overrides(
    lost: Option<&str>,
    lease_ttl: Option<&str>,
    grace: Option<&str>,
) -> (FailoverPolicyOverrides, Vec<String>) {
    let mut warnings = Vec::new();
    let overrides = FailoverPolicyOverrides {
        lost: parse_policy_bound_ms(
            NODE_V1_LOST_SECS_ENV,
            lost,
            MIN_NODE_LOST_MS,
            MAX_NODE_FAILOVER_MS,
            &mut warnings,
        ),
        lease_ttl: parse_policy_bound_ms(
            NODE_LEASE_TTL_SECS_ENV,
            lease_ttl,
            MIN_NODE_LEASE_TTL_MS,
            MAX_NODE_FAILOVER_MS,
            &mut warnings,
        ),
        grace: parse_policy_bound_ms(
            NODE_LEASE_GRACE_SECS_ENV,
            grace,
            MIN_NODE_GRACE_MS,
            MAX_NODE_FAILOVER_MS,
            &mut warnings,
        ),
    };
    (overrides, warnings)
}

/// Syncs `SPAWN_NODE_V1_LOST_SECS`, `SPAWN_NODE_LEASE_TTL_SECS`, and
/// `SPAWN_NODE_LEASE_GRACE_SECS` into `spawn_node_failover_policy` once per process
/// when at least one v1 override is configured (retrying on transient store errors).
/// Removing an environment override on a later restart does not automatically revert the
/// persisted database row; call `spawn_node_set_failover_policy` to reset or retune it.
pub(super) fn sync_failover_policy_from_env(store: &PostgresStore) {
    if FAILOVER_POLICY_SYNCED.load(Ordering::Acquire) {
        return;
    }
    let lost = crate::config::env_value(NODE_V1_LOST_SECS_ENV);
    let lease_ttl = crate::config::env_value(NODE_LEASE_TTL_SECS_ENV);
    let grace = crate::config::env_value(NODE_LEASE_GRACE_SECS_ENV);
    let (overrides, warnings) =
        parse_failover_policy_overrides(lost.as_deref(), lease_ttl.as_deref(), grace.as_deref());
    for warning in warnings {
        eprintln!("integrate: {warning}");
    }
    if overrides.is_empty() {
        FAILOVER_POLICY_SYNCED.store(true, Ordering::Release);
        return;
    }
    let current = match store.node_failover_policy() {
        Ok(policy) => policy,
        Err(error) => {
            eprintln!("integrate: read failover policy failed: {error}");
            return;
        }
    };
    let (lost_ms, lease_ttl_ms, grace_ms) = overrides.apply_to(current);
    if (lost_ms, lease_ttl_ms, grace_ms)
        != (current.lost_ms, current.lease_ttl_ms, current.grace_ms)
        && let Err(error) = store.set_node_failover_policy(lost_ms, lease_ttl_ms, grace_ms)
    {
        eprintln!("integrate: sync failover policy failed: {error}");
        return;
    }
    FAILOVER_POLICY_SYNCED.store(true, Ordering::Release);
}

/// The level-triggered sweep (`spawn_node_sweep`), once per integrator
/// pass.
pub(super) fn sweep(store: &PostgresStore) -> Result<SweepOutcome, String> {
    let outcome = store.node_sweep().map_err(|error| error.to_string())?;
    // The caller's summary line only fires when waiting/fenced/lost is
    // non-zero; a pure restart-grace deferral has all three at zero, so name
    // the correlated cohort here so the integrator log explains a quiet
    // sweep during a gateway restart instead of looking like a hang.
    if outcome.restart_grace > 0 {
        println!(
            "integrate: nodes swept: {n} node(s) in a correlated stale cohort held in the \
             gateway-restart grace window (0 waiting, 0 fenced, 0 lost this pass); nodes that \
             reconnect clear on their next beat, and a cohort still silent past the hard \
             window is lost/fenced on the ordinary timeout",
            n = outcome.restart_grace
        );
    }
    Ok(outcome)
}

/// A tree removed whole, read-only directories included (a deployed
/// controller is read-only, and the snapshot keeps its modes).
pub(super) fn remove_tree(path: &Path) {
    if std::fs::remove_dir_all(path).is_ok() || !path.exists() {
        return;
    }
    let _ = Command::new("chmod")
        .args(["-R", "u+rwX", "--"])
        .arg(path)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = std::fs::remove_dir_all(path);
}

/// Where a queued job is, read once ([`step`]).
#[cfg(test)]
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Waited {
    /// Still queued, within its wait.
    Queued,
    /// A node holds it (leased, or its result is pending).
    Leased(i64),
    /// A node's result is stored: judge it.
    Completed(Box<RemoteJob>),
    /// No node leased it in time: the primary took it back (and runs it
    /// itself, for a gate).
    TakenLocal,
    /// It ended otherwise (fallback_local, cancelled, dead_letter, gone).
    Ended(Option<RemoteJobState>),
}

/// One look at job `job_id`, queued `since` and allowed to wait `wait` for
/// a lease: past the wait a job still queued is taken back
/// (`spawn_remote_job_take_local` at the epoch read; a node that won the
/// race keeps it).
#[cfg(test)]
pub(super) fn step(
    store: &PostgresStore,
    job_id: &str,
    since: Instant,
    wait: Duration,
) -> Result<Waited, String> {
    let Some(job) = store
        .remote_job(job_id)
        .map_err(|error| error.to_string())?
    else {
        return Ok(Waited::Ended(None));
    };
    Ok(match job.state() {
        RemoteJobState::Queued if since.elapsed() < wait => Waited::Queued,
        RemoteJobState::Queued => {
            if store
                .remote_job_take_local(job_id, job.lease_epoch)
                .map_err(|error| error.to_string())?
            {
                Waited::TakenLocal
            } else {
                // A node was granted it meanwhile: read it again.
                return step(store, job_id, Instant::now(), wait);
            }
        }
        RemoteJobState::Leased | RemoteJobState::ResultPending => Waited::Leased(job.lease_epoch),
        RemoteJobState::Completed => Waited::Completed(Box::new(job)),
        other => Waited::Ended(Some(other)),
    })
}

/// Wait for job `job_id` to be leased, up to `wait` from now, looking every
/// `every`; past it, take it back ([`step`]). Returns the first state that
/// is not `Queued`. The primary path (`SPAWN_GATE_REMOTE=node`, PR S5)
/// follows its job with [`Primary::follow`] instead, which also sees a stop
/// and a completion.
#[cfg(test)]
pub(super) fn wait_for_lease(
    store: &PostgresStore,
    job_id: &str,
    wait: Duration,
    every: Duration,
) -> Result<Waited, String> {
    let since = Instant::now();
    loop {
        match step(store, job_id, since, wait)? {
            Waited::Queued => std::thread::sleep(every.min(wait.saturating_sub(since.elapsed()))),
            other => return Ok(other),
        }
    }
}

/// A node's result as the gateway stored it.
#[derive(Clone, Debug)]
pub(super) struct Stored {
    pub(super) meta: ResultMeta,
    pub(super) log: Vec<u8>,
}

/// Read `<results>/<job_id>.<lease_epoch>/{meta.json,log}`: the metadata
/// line (strict, for this job at this epoch) and the log it binds.
pub(super) fn read_stored(
    results: &Path,
    job_id: &str,
    lease_epoch: i64,
) -> Result<Stored, String> {
    let dir = results.join(format!("{job_id}.{lease_epoch}"));
    let line = std::fs::read(dir.join("meta.json"))
        .map_err(|error| format!("{}: {error}", dir.join("meta.json").display()))?;
    let meta = stored_meta(&line, job_id, lease_epoch)?;
    let log = std::fs::read(dir.join("log"))
        .map_err(|error| format!("{}: {error}", dir.join("log").display()))?;
    bound_log(meta, log)
}

/// A stored `meta.json`: strict, for `job_id` at `lease_epoch`.
fn stored_meta(line: &[u8], job_id: &str, lease_epoch: i64) -> Result<ResultMeta, String> {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    let meta = ResultMeta::parse(line).map_err(|error| format!("meta.json: {error:?}"))?;
    if meta.job_id != job_id || i64::try_from(meta.lease_epoch).ok() != Some(lease_epoch) {
        return Err(format!(
            "meta.json is for {} at epoch {}, not {job_id} at {lease_epoch}",
            meta.job_id, meta.lease_epoch
        ));
    }
    Ok(meta)
}

/// The result of `meta` with `log`, when the log is the one it binds.
fn bound_log(meta: ResultMeta, log: Vec<u8>) -> Result<Stored, String> {
    meta.check_log(&log)
        .map_err(|error| format!("log: {error:?}"))?;
    Ok(Stored { meta, log })
}

/// The exit status of a gate that exited `code` (its low eight bits, as a
/// process's status holds it).
fn exited(code: i64) -> ExitStatus {
    ExitStatus::from_raw(i32::try_from(code & 0xff).unwrap_or(0xff) << 8)
}

/// The [`gate::Run`] a stored result stands for: the gate's status, its
/// stdout and its stderr (the log split at `stdout_bytes`). None when the
/// gate has no status (it died of a signal, never started, or the node
/// said none, or one no process exits with).
pub(super) fn run_of(stored: &Stored) -> Option<gate::Run> {
    let code = stored
        .meta
        .exit_code
        .filter(|code| (0..=255).contains(code))?;
    let (stdout, stderr) = stored.meta.streams(&stored.log).ok()?;
    Some(gate::Run {
        status: exited(code),
        stdout: String::from_utf8_lossy(stdout).into_owned(),
        stderr: String::from_utf8_lossy(stderr).into_owned(),
    })
}

/// What a finished remote run means (design §6.2): a verdict to compare
/// (or, from M3, to believe), or the node's fault, struck or not, and
/// where the job goes next.
#[derive(Debug)]
pub(super) struct Judged {
    /// The row's name: `accepted`, `rejected`, `aborted`, `unequal_inputs`,
    /// `no_room`, `no_room_slot`, `base_disagrees`, `host_fault`,
    /// `validator_defect`, `main_red`, `cannot_judge`, `unread_version`,
    /// `signal`, `timed_out`, `wrapper_error`, `tmpfs_budget_exceeded`,
    /// `scratch_budget_exceeded`, `self_fenced`, `unreadable_result`.
    pub(super) evidence: &'static str,
    /// The gate's verdict (exit 0 with its file), when the node judged the
    /// job's own inputs.
    pub(super) verdict: Option<gate::Verdict>,
    /// What [`gate::decide`] said otherwise.
    pub(super) failure: Option<GateFailure>,
    /// The verdict file's `verdict`, as written, even when it is not
    /// believed (another commit, unequal inputs).
    pub(super) stated: Option<String>,
    /// A node strike (three make it degraded).
    pub(super) strike: bool,
    /// Where the job goes (`spawn_remote_job_fault`): None for a verdict
    /// (a valid run, judged by `spawn_remote_job_valid`) or a self-fenced
    /// run (judged by nothing).
    pub(super) next: Option<FaultNext>,
    /// In words, for the log.
    pub(super) reason: String,
}

impl Judged {
    fn fault(
        evidence: &'static str,
        strike: bool,
        next: FaultNext,
        reason: impl Into<String>,
    ) -> Self {
        Self {
            evidence,
            verdict: None,
            failure: None,
            stated: None,
            strike,
            next: Some(next),
            reason: reason.into(),
        }
    }

    /// A completed job whose stored result cannot be read (missing, not
    /// this job's, its log not the one it binds): the gateway's or this
    /// host's trouble, not the node's; no strike, the row kept.
    pub(super) fn unreadable(reason: impl Into<String>) -> Self {
        Self::fault("unreadable_result", false, FaultNext::Keep, reason)
    }

    fn with_failure(mut self, failure: GateFailure) -> Self {
        self.failure = Some(failure);
        self
    }
}

/// The `"v"` of a verdict file's fact when it is another than
/// [`gate::FACT_VERSION`] (a fact with none is read as that one).
fn unread_fact_version(verdict: Option<&str>) -> Option<Value> {
    let version = verdict
        .map(str::trim)
        .and_then(|line| serde_json::from_str::<Value>(line).ok())?
        .get("v")
        .cloned()?;
    (version != json!(gate::FACT_VERSION)).then_some(version)
}

/// The verdict file's `verdict`, when it states one.
fn stated_verdict(verdict: Option<&str>) -> Option<String> {
    let value: Value = serde_json::from_str(verdict?.trim()).ok()?;
    value["verdict"]
        .as_str()
        .filter(|verdict| matches!(*verdict, "accepted" | "rejected"))
        .map(str::to_string)
}

/// Judge a node's stored result for a job whose inputs are `inputs`
/// (`{base, candidate, controller, scenarios_sha256, scenario}`), as
/// [`gate::decide`] judges a local run and section 6.2 routes it.
pub(super) fn judge_stored(stored: &Stored, inputs: &Value) -> Judged {
    if let Some(early) = judge_without_a_run(&stored.meta) {
        return early;
    }
    let meta = &stored.meta;
    let verdict = meta.verdict_raw.as_deref();
    let Some(run) = run_of(stored) else {
        let reason = match &meta.signal {
            Some(Signal::Number(number)) => format!("the gate died of signal {number}"),
            Some(Signal::Name(name)) => format!("the gate died of {name}"),
            None => "the node gave no exit status".to_string(),
        };
        let evidence = if meta.signal.is_some() {
            "signal"
        } else {
            "wrapper_error"
        };
        return Judged::fault(evidence, true, FaultNext::Queued, reason);
    };
    // A fact of a version this integrator does not read: a skew, not a
    // fault; judged locally.
    if let Some(version) = unread_fact_version(verdict) {
        let mut judged = Judged::fault(
            "unread_version",
            false,
            FaultNext::FallbackLocal,
            format!("the node's gate wrote a fact of version {version}"),
        );
        judged.failure = gate::decide(&run, verdict).err();
        return judged;
    }
    match gate::decide(&run, verdict) {
        Ok(decided) => judge_verdict(decided, verdict, meta, inputs),
        Err(failure) => route_failure(run.status.code(), failure, stated_verdict(verdict)),
    }
}

/// The rows of §6.2 that need no run: a self-fenced job, a gate that never
/// started, one past its wall clock.
fn judge_without_a_run(meta: &ResultMeta) -> Option<Judged> {
    if meta.self_fenced {
        return Some(Judged {
            evidence: "self_fenced",
            verdict: None,
            failure: None,
            stated: None,
            strike: false,
            next: None,
            reason: "the node fenced itself: the epoch has moved".to_string(),
        });
    }
    if let Some(error) = &meta.wrapper_error {
        return Some(match WrapperErrorKind::classify(error) {
            // The watchdog's kills keep their names: the ledger spills a
            // job out of its RAM tier to the same node's L1 (W3), unstruck
            // (its footprint, not the node's fault), and sends one whose
            // data mount ran low elsewhere.
            WrapperErrorKind::TmpfsBudgetExceeded {} => Judged::fault(
                TMPFS_BUDGET_EXCEEDED,
                false,
                FaultNext::Queued,
                "the node's watchdog stopped the job: its RAM tier ran out",
            ),
            WrapperErrorKind::ScratchBudgetExceeded {} => Judged::fault(
                SCRATCH_BUDGET_EXCEEDED,
                true,
                FaultNext::Queued,
                "the node's watchdog stopped the job: its data mount ran low",
            ),
            // The engine's account is out of quota, rate-limited, or failed auth:
            // an external account state, never the node's hardware, so unstruck.
            WrapperErrorKind::QuotaExhausted {} => Judged::fault(
                QUOTA_EXHAUSTED,
                false,
                FaultNext::Queued,
                "the engine's account is out of quota (quota_exhausted)",
            ),
            WrapperErrorKind::RateLimited {} => Judged::fault(
                RATE_LIMITED,
                false,
                FaultNext::Queued,
                "the engine hit a transient rate limit (rate_limited)",
            ),
            WrapperErrorKind::AuthFailure {} => Judged::fault(
                AUTH_FAILURE,
                false,
                FaultNext::Queued,
                "the engine failed authentication (auth_failure)",
            ),
            WrapperErrorKind::AuthRevoked {} => Judged::fault(
                AUTH_REVOKED,
                false,
                FaultNext::Queued,
                "the engine's authorization was revoked (auth_revoked)",
            ),
            WrapperErrorKind::AgentDrained {}
            | WrapperErrorKind::PaneKilled {}
            | WrapperErrorKind::FetchFailed {}
            | WrapperErrorKind::DigestMismatch {}
            | WrapperErrorKind::InputsMissing {}
            | WrapperErrorKind::ScenariosMismatch {}
            | WrapperErrorKind::RequiresNotHeld {}
            | WrapperErrorKind::FloorOverCap {}
            | WrapperErrorKind::MountFailed {}
            | WrapperErrorKind::ForbiddenPathReadable {}
            | WrapperErrorKind::CapDropFailed {}
            | WrapperErrorKind::PopulateFailed {}
            | WrapperErrorKind::SandboxFailed {}
            | WrapperErrorKind::UnsupportedKind {}
            | WrapperErrorKind::Unknown { .. } => Judged::fault(
                "wrapper_error",
                true,
                FaultNext::Queued,
                format!("the gate never started on the node: {error}"),
            ),
        });
    }
    meta.timed_out.then(|| {
        Judged::fault(
            "timed_out",
            true,
            FaultNext::FallbackLocal,
            "the gate ran past its wall clock on the node",
        )
    })
}

/// Exit 0 with a verdict: believed only when the node judged this job's
/// own commits and inputs (the verdict's base and candidate, then all five
/// fields); otherwise an abort of the node's, struck.
fn judge_verdict(
    decided: gate::Verdict,
    verdict: Option<&str>,
    meta: &ResultMeta,
    inputs: &Value,
) -> Judged {
    let line: Value = verdict
        .and_then(|line| serde_json::from_str(line.trim()).ok())
        .unwrap_or(Value::Null);
    let word = if decided.accepted {
        "accepted"
    } else {
        "rejected"
    };
    let commits_differ = ["base", "candidate"]
        .into_iter()
        .any(|field| line[field].as_str() != inputs[field].as_str());
    let theirs = meta
        .inputs
        .as_ref()
        .and_then(|inputs| serde_json::to_value(inputs).ok())
        .unwrap_or(Value::Null);
    let unequal = super::inputs::unequal(&theirs, inputs);
    if commits_differ || !unequal.is_empty() {
        let mut judged = Judged::fault(
            "unequal_inputs",
            true,
            FaultNext::Queued,
            if commits_differ {
                "the node's verdict names other commits".to_string()
            } else {
                format!("the node judged other inputs: {}", unequal.join(", "))
            },
        );
        judged.stated = Some(word.to_string());
        return judged;
    }
    Judged {
        evidence: word,
        stated: Some(word.to_string()),
        verdict: Some(decided),
        failure: None,
        strike: false,
        next: None,
        reason: "the node's gate gave a verdict".to_string(),
    }
}

/// The rows of §6.2 for a run [`gate::decide`] gave no verdict for.
fn route_failure(code: Option<i32>, failure: GateFailure, stated: Option<String>) -> Judged {
    let mut judged = match (&failure, code) {
        (GateFailure::NoRoom { short, .. }, _) => match short {
            // A slot wait: the node's capacity, not its fault.
            Shortfall::Slot { .. } => Judged::fault(
                "no_room_slot",
                false,
                FaultNext::Queued,
                format!("no room on the node: {}", short.line()),
            ),
            // Its tmpfs budget was wrong: a strike.
            _ => Judged::fault(
                "no_room",
                true,
                FaultNext::Queued,
                format!("no room on the node: {}", short.line()),
            ),
        },
        (GateFailure::BaseDisagrees { scenario, .. }, _) => Judged::fault(
            "base_disagrees",
            true,
            FaultNext::Queued,
            format!("the base disagreed with itself on the node ({scenario})"),
        ),
        (GateFailure::HostFault { on, scenario, .. }, _) => {
            let elsewhere = on == "sandbox" || on == "test server";
            Judged::fault(
                "host_fault",
                true,
                if elsewhere {
                    FaultNext::Queued
                } else {
                    FaultNext::FallbackLocal
                },
                format!("a host fault on the node, on {on} ({scenario})"),
            )
        }
        (GateFailure::ValidatorDefect { scenario, .. }, _) => Judged::fault(
            "validator_defect",
            true,
            FaultNext::FallbackLocal,
            format!("a host fault on the node, on candidate and base ({scenario})"),
        ),
        // The primary confirms a red main itself.
        (GateFailure::MainRed { scenario, .. }, _) => Judged::fault(
            "main_red",
            false,
            FaultNext::FallbackLocal,
            format!("main is red on {scenario} on the node"),
        ),
        // The node cannot judge this scenario: excluded, no strike.
        (GateFailure::CannotJudge { scenario, .. }, _) => Judged::fault(
            "cannot_judge",
            false,
            FaultNext::FallbackLocal,
            format!("the node cannot judge {scenario}"),
        ),
        // Setup refused: struck and excluded, judged locally.
        (_, Some(3)) => Judged::fault(
            "aborted",
            true,
            FaultNext::FallbackLocal,
            "the node's gate refused its setup (exit 3)",
        ),
        // Exit 5 or 6 without a readable fact. Never measured here (NB9):
        // the primary's disk says nothing of the node's.
        (_, Some(gate::NO_ROOM_EXIT | gate::HOST_FAULT_EXIT)) => Judged::fault(
            "aborted",
            true,
            FaultNext::FallbackLocal,
            format!("the node's gate exited {} with no fact", code.unwrap_or(-1)),
        ),
        (_, Some(code)) if code >= 128 => Judged::fault(
            "signal",
            true,
            FaultNext::Queued,
            format!("the node's gate ended with {code} (signal {})", code - 128),
        ),
        // Exit 0 with no verdict, exit 2, exit 4 without its pair, any
        // other status: an abort, struck, on another node.
        _ => Judged::fault(
            "aborted",
            true,
            FaultNext::Queued,
            match &failure {
                GateFailure::Aborted { reason, .. } => format!("the node's gate: {reason}"),
                other => format!("the node's gate: {other:?}"),
            },
        ),
    };
    judged.stated = stated;
    judged.with_failure(failure)
}

/// Where a job of `kind` goes when the judging asked `next`: a historical
/// `GateShadow` job is never run locally, so its row is kept.
pub(super) fn next_for(kind: RemoteJobKind, next: FaultNext) -> FaultNext {
    match (kind, next) {
        (RemoteJobKind::GateShadow, FaultNext::FallbackLocal | FaultNext::DeadLetter) => {
            FaultNext::Keep
        }
        _ => next,
    }
}

/// Apply a judging to the ledger: a fault (struck or not) is judged once
/// per completion by `spawn_remote_job_fault`, which also excludes the
/// node from the job, makes a third strike `degraded` and refunds the
/// strike of a poison pill. A verdict (believed or not: the run was valid)
/// is judged once per completion by `spawn_remote_job_valid`, which puts
/// the node's strikes back to 0 and leaves `degraded` as it is. A
/// self-fenced run changes nothing here. Never anything toward a task's
/// halts or back-offs.
pub(super) fn settle(
    store: &PostgresStore,
    job: &RemoteJob,
    judged: &Judged,
) -> Result<Settlement, String> {
    let Some(next) = judged.next else {
        if judged.verdict.is_none() {
            return Ok(Settlement::Nothing);
        }
        return store
            .remote_job_valid(&job.job_id, job.lease_epoch)
            .map(|applied| Settlement::Valid { applied })
            .map_err(|error| format!("its valid run not judged: {error}"));
    };
    store
        .remote_job_fault(
            &job.job_id,
            job.lease_epoch,
            judged.evidence,
            judged.strike,
            next_for(job.kind, next),
        )
        .map(Settlement::Fault)
        .map_err(|error| format!("its fault not judged: {error}"))
}

/// What [`settle`] did on the ledger.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Settlement {
    /// Nothing to judge: a self-fenced run.
    Nothing,
    /// A valid run, `applied` when this call closed the epoch (`false`:
    /// the epoch was not, or no longer, the completed one).
    Valid { applied: bool },
    /// A fault judged ([`FaultOutcome`]).
    Fault(FaultOutcome),
}

impl Settlement {
    /// The fault judged, if any.
    #[cfg(test)]
    pub(super) fn fault(self) -> Option<FaultOutcome> {
        match self {
            Self::Fault(outcome) => Some(outcome),
            Self::Nothing | Self::Valid { .. } => None,
        }
    }

    /// Whether this settlement closed the run's epoch for good: a valid run
    /// the ledger recorded, or a fault applied that moves the job on
    /// (requeued, local, dead letter). Only then is the gateway's copy of
    /// the result no longer needed; a kept job (`Keep`), a fault not
    /// applied, a valid run not recorded and nothing settled all leave it.
    pub(super) fn closes_epoch(self) -> bool {
        match self {
            Self::Valid { applied } => applied,
            Self::Fault(FaultOutcome::Applied { next, .. }) => next != FaultNext::Keep,
            Self::Fault(FaultOutcome::NotApplied) | Self::Nothing => false,
        }
    }
}

/// Where a task's candidate gate is judged (design §12.2 S5): unset, empty
/// or `local`, on this host as ever; `node`, on spawn-node v1 first
/// ([`Primary`]), on this host when no node gives a verdict; `node-required`,
/// on spawn-node v1 only ([`Fallback::RemoteRequired`]). Any other value is
/// refused, and no gate is judged anywhere ([`Route::Refused`], AR-5C §3.1
/// item 4): only a value that reads as `node` keeps judging here when its
/// other settings are refused.
pub(super) const GATE_REMOTE_ENV: &str = "SPAWN_GATE_REMOTE";

/// What a gate no node gave a verdict to believe becomes (owner decision
/// 3A: a thin control plane never compiles).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Fallback {
    /// `SPAWN_GATE_REMOTE=node`: judged on this host instead
    /// ([`PrimaryOutcome::Local`]).
    FallbackLocal,
    /// `SPAWN_GATE_REMOTE=node-required`: never judged on this host; the
    /// judging is refused ([`PrimaryOutcome::Refused`]), fail closed.
    RemoteRequired,
}

impl Fallback {
    /// `outcome` under this fallback: a [`PrimaryOutcome::Local`] stays one
    /// for [`Self::FallbackLocal`] and is refused for
    /// [`Self::RemoteRequired`]; any other outcome is left as it is.
    pub(super) fn apply(self, outcome: PrimaryOutcome) -> PrimaryOutcome {
        match (self, outcome) {
            (Self::RemoteRequired, PrimaryOutcome::Local { why }) => {
                PrimaryOutcome::Refused { why }
            }
            (_, outcome) => outcome,
        }
    }
}

/// The reason a judging refused under [`Fallback::RemoteRequired`] records.
pub(super) const REMOTE_REQUIRED: &str =
    "no node's verdict, and this control plane judges no gate itself (remote_required)";

/// The failure a gate refused on this host ends with, for `why`: an abort
/// naming [`REMOTE_REQUIRED`], never a run here.
pub(super) fn remote_required(why: &str) -> GateFailure {
    GateFailure::Aborted {
        reason: format!("{REMOTE_REQUIRED}: {why}"),
        log: String::new(),
    }
}

/// Where an integrator's gates are judged (`SPAWN_GATE_REMOTE`).
#[derive(Clone)]
pub(super) enum Route {
    /// On this host: unset, empty or `local`; or `node` with a setting
    /// refused (said once, at the start).
    Here,
    /// On spawn-node v1 first ([`Primary`]); what no node gave a verdict
    /// on goes by its [`Fallback`].
    Nodes(Arc<Primary>),
    /// Nowhere: `node-required` with a setting it needs missing or refused,
    /// or a value of [`GATE_REMOTE_ENV`] not known, for `why`. A thin
    /// control plane does not fall back to judging here because its
    /// settings are wrong: every judging is refused.
    Refused(String),
}

impl Route {
    /// Whether a gate may run on this host at all: always [`Self::Here`],
    /// and the primary path whose [`Fallback`] judges here what no node
    /// judged. Under `node-required`, configured or refused, nothing that
    /// compiles or measures for a gate runs here: no warm, no room check,
    /// no adopted gate, no local judging (owner decision 3A).
    pub(super) fn judges_here(&self) -> bool {
        match self {
            Self::Here => true,
            Self::Nodes(primary) => primary.settings.fallback == Fallback::FallbackLocal,
            Self::Refused(_) => false,
        }
    }

    /// The failure a gate this host would run on `what` ends with instead,
    /// when no gate runs here (`node-required`, configured or refused);
    /// None when this host judges it.
    pub(super) fn refusal(&self, what: &str) -> Option<GateFailure> {
        match self {
            Self::Here => None,
            Self::Nodes(primary) => match primary.settings.fallback {
                Fallback::FallbackLocal => None,
                Fallback::RemoteRequired => {
                    Some(remote_required(&format!("{what} is queued for no node")))
                }
            },
            Self::Refused(why) => Some(remote_required(why)),
        }
    }
}

/// `1` beside `SPAWN_GATE_REMOTE=node`: a node's rejection on the job's own
/// inputs is believed too (M3b). Unset, empty or `0`: only an acceptance is
/// (M3a), and a node's rejection is judged again here. Under
/// `node-required` nothing is judged again here, so M3b is forced (AR-5C
/// decision D6): unset, empty or `1` is M3b, and any other value, `0`
/// included, is a setting refused.
pub(super) const BELIEVE_REJECT_ENV: &str = "SPAWN_GATE_REMOTE_BELIEVE_REJECT";

/// How often the primary path looks at its job while it waits.
const PRIMARY_EVERY: Duration = Duration::from_secs(1);

/// How long past a remote gate's own wall clock ([`GATE_TIMEOUT_S`]) the
/// primary path waits for a leased job's result before it judges here
/// (the sweep fences a silent lease long before).
const PRIMARY_GRACE: Duration = Duration::from_mins(15);

/// Ledger reads that may fail in a row before the primary path gives the
/// job up and judges here.
const PRIMARY_READ_FAILURES: u32 = 5;

/// How long the registry's manifest is reused before it is read again (it
/// hashes the whole cargo registry).
const PRIMARY_REGISTRY_EVERY: Duration = Duration::from_hours(1);

/// How the primary path runs: what it believes (M3a, or M3b too), where the
/// gateway's files are ([`Spool`]), the cargo home whose registry a node
/// must hold, how long a job waits for a lease, how often it is looked at,
/// and how long a leased job may take in all.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PrimarySettings {
    pub(super) fallback: Fallback,
    pub(super) believe_reject: bool,
    pub(super) spool: Spool,
    pub(super) cargo_home: PathBuf,
    pub(super) queue_wait: Duration,
    pub(super) every: Duration,
    pub(super) limit: Duration,
}

/// [`GATE_REMOTE_ENV`] from the environment (`lookup`): None for unset,
/// empty and `local`, the [`Fallback`] of `node` and `node-required`, an
/// error for any other value.
pub(super) fn gate_remote(
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<Option<Fallback>, String> {
    match lookup(GATE_REMOTE_ENV).as_deref().map(str::trim) {
        None | Some("" | "local") => Ok(None),
        Some("node") => Ok(Some(Fallback::FallbackLocal)),
        Some("node-required") => Ok(Some(Fallback::RemoteRequired)),
        Some(other) => Err(format!(
            "{GATE_REMOTE_ENV} is local, node or node-required, not {other:?}"
        )),
    }
}

/// The primary path's settings from the environment (`lookup`): None
/// unless [`GATE_REMOTE_ENV`] is `node` or `node-required` (unset, empty and
/// `local` are this host's gate, unchanged); an error, and no remote
/// judging, for another value of it or of [`BELIEVE_REJECT_ENV`], or
/// without a [`Spool`] ([`spool_of`]).
pub(super) fn primary_settings(
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<Option<PrimarySettings>, String> {
    let Some(fallback) = gate_remote(&lookup)? else {
        return Ok(None);
    };
    let believe_reject = believe_reject_of(fallback, lookup(BELIEVE_REJECT_ENV).as_deref())?;
    let spool = spool_of(&lookup)?;
    let cargo_home = lookup("CARGO_HOME")
        .filter(|text| !text.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| lookup("HOME").map(|home| PathBuf::from(home).join(".cargo")))
        .ok_or_else(|| format!("{GATE_REMOTE_ENV}=node(-required) needs CARGO_HOME or HOME"))?;
    Ok(Some(PrimarySettings {
        fallback,
        believe_reject,
        spool,
        cargo_home,
        queue_wait: queue_wait_or(
            lookup(QUEUE_WAIT_ENV).as_deref(),
            match fallback {
                Fallback::FallbackLocal => DEFAULT_QUEUE_WAIT,
                Fallback::RemoteRequired => REQUIRED_QUEUE_WAIT,
            },
        ),
        every: PRIMARY_EVERY,
        limit: Duration::from_secs(GATE_TIMEOUT_S) + PRIMARY_GRACE,
    }))
}

/// [`BELIEVE_REJECT_ENV`]'s `text` under `fallback`: M3a or M3b beside
/// `node`; M3b, and nothing else, under `node-required` (decision D6).
fn believe_reject_of(fallback: Fallback, text: Option<&str>) -> Result<bool, String> {
    match (fallback, text.map(str::trim)) {
        (Fallback::FallbackLocal, None | Some("" | "0")) => Ok(false),
        (_, Some("1")) | (Fallback::RemoteRequired, None | Some("")) => Ok(true),
        (Fallback::FallbackLocal, Some(other)) => {
            Err(format!("{BELIEVE_REJECT_ENV} is 1 or 0, not {other:?}"))
        }
        (Fallback::RemoteRequired, Some(other)) => Err(format!(
            "{GATE_REMOTE_ENV}=node-required believes a node's rejection: {BELIEVE_REJECT_ENV} \
             is 1 or unset, not {other:?}"
        )),
    }
}

/// Where the gateway's files are, from the environment (`lookup`), whatever
/// [`GATE_REMOTE_ENV`] says ([`spool_of`]): what `spawn task remote`
/// publishes an agent's base through (AR-5C §3.4).
pub(super) fn spool_from(lookup: &impl Fn(&str) -> Option<String>) -> Result<Spool, String> {
    spool_of(lookup)
}

/// A remote agent's context pack (Phase 2A: its deterministic ustar
/// `archive`, [`crate::deliver::ContextPack::archive`]) published where the
/// gateway reads artifacts, as an agent's baseline is (`lookup`'s shared
/// directory, or the admin bridge staging under `root`): the grant's
/// `context_pack` entry, its digest the one the agent's inputs name.
pub(crate) fn publish_context_pack(
    root: &Path,
    archive: &[u8],
    lookup: &impl Fn(&str) -> Option<String>,
) -> Result<ArtifactUrl, String> {
    let artifacts = match spool_from(lookup)? {
        Spool::Shared { artifacts, .. } => Artifacts::new(artifacts),
        Spool::Bridge(bridge) => Artifacts::bridged(root.join(".remote-agent"), bridge),
    };
    let published = artifacts.put_bytes(archive, &|| false)?;
    Ok(published.url(ArtifactRole::ContextPack))
}

/// The repository's name a node's mirror has for `mirror` (a gate's and an
/// agent's `repo`): its directory's name without `.git`.
pub(super) fn repo_slug(mirror: &Path) -> String {
    mirror
        .file_name()
        .map(|name| name.to_string_lossy().trim_end_matches(".git").to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "repo".to_string())
}

/// Where the gateway's files are, from the environment (`lookup`): the two
/// shared directories ([`ARTIFACTS_ENV`], [`RESULTS_ENV`], absolute), or
/// the admin bridge ([`ADMIN_URL_ENV`] with [`ADMIN_TOKEN_FILE_ENV`]),
/// never both and never half of the bridge.
fn spool_of(lookup: &impl Fn(&str) -> Option<String>) -> Result<Spool, String> {
    let set = |name: &str| lookup(name).filter(|text| !text.trim().is_empty());
    let shared = set(ARTIFACTS_ENV).is_some() || set(RESULTS_ENV).is_some();
    match (set(ADMIN_URL_ENV), set(ADMIN_TOKEN_FILE_ENV)) {
        (None, None) => {
            let directory = |name: &str| -> Result<PathBuf, String> {
                lookup(name)
                    .map(|text| PathBuf::from(text.trim()))
                    .filter(|path| path.is_absolute())
                    .ok_or_else(|| {
                        format!(
                            "{GATE_REMOTE_ENV}=node(-required) needs {name}, an absolute \
                             directory (or {ADMIN_URL_ENV} with {ADMIN_TOKEN_FILE_ENV})"
                        )
                    })
            };
            Ok(Spool::Shared {
                artifacts: directory(ARTIFACTS_ENV)?,
                results: directory(RESULTS_ENV)?,
            })
        }
        _ if shared => Err(format!(
            "{GATE_REMOTE_ENV}=node(-required) reaches the gateway's files through \
             {ARTIFACTS_ENV} and {RESULTS_ENV} (a directory shared with it) or through \
             {ADMIN_URL_ENV} and {ADMIN_TOKEN_FILE_ENV} (its loopback admin bridge), not both"
        )),
        (Some(url), Some(token_file)) => {
            let token_file = PathBuf::from(token_file.trim());
            if !token_file.is_absolute() {
                return Err(format!("{ADMIN_TOKEN_FILE_ENV} must be an absolute path"));
            }
            AdminBridge::new(&url, &token_file).map(Spool::Bridge)
        }
        _ => Err(format!(
            "{ADMIN_URL_ENV} and {ADMIN_TOKEN_FILE_ENV} go together: set both or neither"
        )),
    }
}

/// One candidate's gate to judge on a node: the task (none for an owner's
/// landing gate), its place on the queue and the job's prefix, the judging
/// it serves, the mirror holding both commits, the gate directory and the
/// task's scenario, and the gate's environment for this judging.
pub(super) struct PrimaryRequest<'a> {
    pub(super) task: Option<i64>,
    /// Who the judging is for, as the log names it (`task 7`, `owner
    /// request 12`).
    pub(super) whose: String,
    /// Higher first on the queue; none for 0.
    pub(super) priority: Option<i32>,
    /// The job id's prefix (`gate`, `owner`).
    pub(super) prefix: &'static str,
    pub(super) judging_id: Option<String>,
    pub(super) repo: &'a Path,
    pub(super) base: &'a str,
    pub(super) candidate: &'a str,
    pub(super) scenarios: &'a Path,
    pub(super) scenario: Option<&'a Path>,
    pub(super) gate_env: &'a [(String, String)],
    /// The gate runs on a test database ([`super::needs_test_database`]):
    /// a rejection naming only its connection or database errors is no
    /// verdict on the work ([`names_no_work_failure`]).
    pub(super) test_database: bool,
    /// The labels a node must advertise to be leased the gate: the
    /// mission's `node_labels`.
    pub(super) required_labels: &'a [String],
    /// Optional D6 store + ledger handles so primary remote gate bundles export
    /// natively via [`GitBorderAdapter`] without a bare mirror on disk.
    pub(super) d6_border: Option<(Arc<CasMerkleStore>, DynRefLedger)>,
}

/// The head's re-judging to queue on a node (integrate.rs
/// `Judge::head_on_node`): the mirror holding it, its own base, the gate
/// directory and scenario, its environment (never the red check), and
/// whether its gate runs on a test database.
pub(super) struct HeadRequest<'a> {
    pub(super) mirror: &'a Path,
    pub(super) base: &'a str,
    pub(super) head: &'a str,
    pub(super) scenarios: &'a Path,
    pub(super) scenario: Option<&'a Path>,
    pub(super) gate_env: &'a [(String, String)],
    pub(super) test_database: bool,
    pub(super) required_labels: &'a [String],
}

/// What the primary path came to.
#[derive(Debug)]
pub(super) enum PrimaryOutcome {
    /// A node's verdict on the job's own inputs, believed (M3a: an
    /// acceptance; M3b: a rejection too): judged as a local run's verdict
    /// is.
    Believed(Box<Believed>),
    /// Judged here instead (fallback_local), for `why`: no node leased the
    /// job in time and the primary took it back, the node's run was its
    /// fault or skew, a rejection M3a does not believe, or the job could
    /// not be queued. Nothing is recorded for the task by this path.
    Local { why: String },
    /// The judging was stopped (an owner's urgent landing) while it
    /// waited: a job still queued is taken back, a leased one's result is
    /// never read.
    Stopped,
    /// No node gave a verdict to believe, for `why`, and this control
    /// plane judges no gate itself ([`Fallback::RemoteRequired`]): nothing
    /// is judged here; the judging ends without a verdict.
    Refused { why: String },
    /// As [`Self::Refused`], but the node's run on the job's own inputs
    /// found something of the base first, believed as a local gate's
    /// would be: main is red, or the red check passed on the base.
    Unjudged(Box<Unjudged>),
}

/// A node's run on the job's own inputs (`given`) that gave no verdict
/// (`why`) under [`Fallback::RemoteRequired`], with what it found of the
/// base: `failure` main red on a check, or a check failing on the
/// candidate and on the base (never the node's); `base_check` the red
/// check it passed on the base before the candidate. At least one is set.
#[derive(Debug)]
pub(super) struct Unjudged {
    pub(super) given: Value,
    pub(super) env: Value,
    pub(super) why: String,
    pub(super) failure: Option<GateFailure>,
    pub(super) base_check: Option<String>,
}

/// A node's verdict the primary path believed: `given` is what the node
/// judged, `env` where (`runner` `node:<name>`), `belief` the rule (`M3a`,
/// `M3b`), and `base_check` the red check the node's gate passed on the
/// base before the candidate ([`gate::seen_base_check`] of its verdict
/// file): a grant carries `SPAWN_GATE_BASE_CHECK` ([`GATE_FLAGS`]), so a
/// node finds a red main green again as a local gate does.
#[derive(Debug)]
pub(super) struct Believed {
    pub(super) job_id: String,
    pub(super) verdict: gate::Verdict,
    pub(super) given: Value,
    pub(super) env: Value,
    pub(super) belief: &'static str,
    pub(super) base_check: Option<String>,
}

/// Where one look at a job leaves it ([`look`]).
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Look {
    /// Still queued, within its wait.
    Queued,
    /// A node holds it (leased, or its result is pending).
    Leased(i64),
    /// Its wait was over, but a node was granted it between the read and
    /// the take-back: read it again (the node keeps it).
    Raced,
    /// The primary took it back (`spawn_remote_job_take_local`).
    TakenLocal,
    /// A node's result is stored.
    Completed,
    /// It ended otherwise.
    Ended(RemoteJobState),
}

/// One look at `row`, read just before, queued `since` and allowed to wait
/// `wait` for a lease: past the wait a job still queued is taken back at
/// the epoch read, the fenced compare-and-set a node's grant also goes
/// through. Only the take-back's win is [`Look::TakenLocal`]; a node that
/// won is [`Look::Raced`], never a local judging.
pub(super) fn look(
    store: &PostgresStore,
    row: &RemoteJob,
    since: Instant,
    wait: Duration,
) -> Result<Look, String> {
    Ok(match row.state() {
        RemoteJobState::Queued if since.elapsed() < wait => Look::Queued,
        RemoteJobState::Queued => {
            if store
                .remote_job_take_local(&row.job_id, row.lease_epoch)
                .map_err(|error| error.to_string())?
            {
                Look::TakenLocal
            } else {
                Look::Raced
            }
        }
        RemoteJobState::Leased | RemoteJobState::ResultPending => Look::Leased(row.lease_epoch),
        RemoteJobState::Completed => Look::Completed,
        other => Look::Ended(other),
    })
}

/// The name of the node that ran `row`: the ledger's, else what the node
/// said, else its id's first 12 digits.
pub(super) fn node_name_of(store: &PostgresStore, row: &RemoteJob, stored: &Stored) -> String {
    let id = row.node_id().unwrap_or_default().to_string();
    store
        .nodes_v1()
        .ok()
        .and_then(|nodes| {
            nodes
                .into_iter()
                .find(|node| node.node_id.as_deref() == Some(id.as_str()))
        })
        .map(|node| node.name)
        .or_else(|| {
            stored
                .meta
                .env
                .as_ref()
                .and_then(|env| env.get("node").cloned())
        })
        .unwrap_or_else(|| id.chars().take(12).collect())
}

/// The `env` of a node's run: its host and toolchain as it said them (the
/// toolchain line of its log otherwise), on runner `node:<name>`.
fn node_env(stored: &Stored, node: &str) -> Value {
    let meta = &stored.meta;
    let said = |name: &str| meta.env.as_ref().and_then(|env| env.get(name).cloned());
    let toolchain = said("toolchain").or_else(|| {
        meta.streams(&stored.log)
            .ok()
            .and_then(|(stdout, _)| super::inputs::toolchain_of(&String::from_utf8_lossy(stdout)))
    });
    json!({"host": said("host"), "toolchain": toolchain, "runner": format!("node:{node}")})
}

/// Whether the node's run of a job stated the job's own inputs: all five
/// in its result ([`super::inputs::unequal`]), and the base and candidate
/// in its gate's verdict file (gate.sh writes both into every fact it
/// leaves there), as [`judge_verdict`] asks of a verdict. Only then is
/// what it found of these commits.
fn inputs_verified(meta: &ResultMeta, given: &Value) -> bool {
    let stated = meta
        .inputs
        .as_ref()
        .and_then(|inputs| serde_json::to_value(inputs).ok())
        .is_some_and(|theirs| super::inputs::unequal(&theirs, given).is_empty());
    let line: Value = meta
        .verdict_raw
        .as_deref()
        .and_then(|line| serde_json::from_str(line.trim()).ok())
        .unwrap_or(Value::Null);
    let judged = ["base", "candidate"].into_iter().all(|field| {
        line[field]
            .as_str()
            .is_some_and(|commit| Some(commit) == given[field].as_str())
    });
    stated && judged
}

/// Whether a gate's `failure` is a fact about the base, not the node: main
/// is red on a check, or a check fails on the candidate and on the base.
fn of_the_base(failure: &GateFailure) -> bool {
    match failure {
        GateFailure::MainRed { .. } => true,
        GateFailure::HostFault { on, .. } => on == "candidate and base",
        _ => false,
    }
}

/// What one completed run leaves the primary path ([`Primary::completed`]).
#[derive(Debug)]
pub(super) enum Settled {
    /// Believed: the outcome to return.
    Believed(PrimaryOutcome),
    /// Back in the queue for another node (this one excluded): waited for
    /// again.
    Requeued,
    /// Judged here, for this reason.
    Local(String),
    /// The judging was stopped while the result was read.
    Stopped,
}

/// What M3a or M3b makes of a node's judged run when it gave a verdict:
/// the rule that believes it, or None (M3a's rejection: a valid run,
/// judged again here, nothing recorded for the task).
pub(super) fn belief(judged: &Judged, believe_reject: bool) -> Option<&'static str> {
    let verdict = judged.verdict.as_ref()?;
    if verdict.accepted {
        Some("M3a")
    } else if believe_reject {
        Some("M3b")
    } else {
        None
    }
}

/// A node's rejection of a gate on a test database that names no failure
/// of the work's (connection or database errors only): maybe the node's
/// own test server crashed. Neither believed (M3b) nor a valid run that
/// resets the node's strikes; judged here. The crash window the host-fault
/// rule reads is this host's test server's, which says nothing of the
/// node's, so the sentinel stands for "maybe the node's server crashed".
pub(super) fn names_no_work_failure(verdict: &gate::Verdict, test_database: bool) -> bool {
    !verdict.accepted
        && test_database
        && super::host::host_fault(&verdict.reason, &verdict.output, || {
            vec!["the node's test server (not this host's log)".to_string()]
        })
        .is_some()
}

/// The primary path (design §12.2 S5, §12.4 M3a/M3b): a task's candidate
/// gate queued as a `gate` job for spawn-node v1, its artifacts published
/// for the gateway, waited for, and its node's verdict believed by the
/// rules of M3a (an acceptance on the job's own inputs) or M3b (a
/// rejection too); every other outcome is judged here, and a node's fault
/// is settled on the ledger alone (`spawn_remote_job_fault`), never on
/// the task, its halts or its back-offs. Shared by the judging threads.
pub(super) struct Primary {
    pub(super) settings: PrimarySettings,
    artifacts: Artifacts,
    /// Snapshots of gate directories, while their pack is made.
    work: PathBuf,
    registry: std::sync::Mutex<Option<(Instant, RegistryManifest)>>,
}

/// Bounds raw input or storage errors so diagnostic messages remain single-line
/// and capped without echoing arbitrarily large failure details.
///
/// The ceiling is INCLUSIVE on the returned `String`'s byte length after the
/// CR/LF flattening and after appending the ellipsis (issue #497): a truncated
/// value is a UTF-8-char-boundary prefix of at most `max_bytes - 3` bytes
/// followed by the three-byte `"..."`, so the result is always `<= max_bytes`
/// bytes (the previous form cut at `max_bytes` and appended `...`, reaching
/// `max_bytes + 3`). Callers that render the value with `{:?}` (Debug escaping
/// of malformed OIDs) should pass the already-Debug-escaped text so the
/// post-escape expansion is capped too.
fn bounded_diagnostic(text: &str, max_bytes: usize) -> String {
    const ELLIPSIS: &str = "...";
    let sanitized = text.replace(['\r', '\n'], " ");
    if sanitized.len() <= max_bytes {
        return sanitized;
    }
    if max_bytes <= ELLIPSIS.len() {
        // No room for the ellipsis: return a char-boundary prefix at the cap.
        return char_prefix_at(&sanitized, max_bytes);
    }
    let prefix_cap = max_bytes - ELLIPSIS.len();
    let end = char_boundary_end(&sanitized, prefix_cap);
    let mut out = String::with_capacity(end + ELLIPSIS.len());
    out.push_str(&sanitized[..end]);
    out.push_str(ELLIPSIS);
    debug_assert!(out.len() <= max_bytes);
    out
}

/// The largest byte index `<= cap` that is a UTF-8 char boundary in `text`.
fn char_boundary_end(text: &str, cap: usize) -> usize {
    let mut end = cap.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    end
}

/// A prefix of `text` of at most `max_bytes` bytes, cut on a UTF-8 boundary.
fn char_prefix_at(text: &str, max_bytes: usize) -> String {
    let end = char_boundary_end(text, max_bytes);
    text[..end].to_owned()
}

/// D6 snapshot id recorded for `commit_hex`. A malformed OID or a ledger
/// failure is an error, not a miss: neither may be mistaken for an absent
/// commit and silently redirected to the bare mirror.
fn d6_snapshot_id(ledger: &dyn RefLedger, commit_hex: &str) -> Result<Option<Digest>, String> {
    // Bound the Debug-escaped (quoted/escaped) rendering so a malformed OID
    // full of quotes/backslashes/control bytes cannot expand past the 64-byte
    // diagnostic ceiling after escaping (issue #497).
    let displayed = bounded_diagnostic(&format!("{commit_hex:?}"), 64);
    let oid = GitOid::parse_hex(commit_hex).map_err(|_| format!("invalid commit {displayed}"))?;
    ledger
        .get_snapshot_by_oid(&oid)
        .map(|snapshot| snapshot.map(|snap| snap.id))
        .map_err(|error| {
            format!(
                "ledger lookup {commit_hex}: {}",
                bounded_diagnostic(&error.to_string(), 256)
            )
        })
}

/// Whether the bare mirror (already verified and shared-locked via
/// `hold_safe_mirror`) can resolve `commit_hex` to a commit. Any failure to
/// inspect the repository is evidence that the fallback is unavailable; the
/// caller still fails closed with the D6 miss.
fn bare_repo_has_commit_held(repo: &Path, commit_hex: &str) -> bool {
    crate::sources::controller_git()
        .arg("--git-dir")
        .arg(repo)
        .args(["cat-file", "-e", &format!("{commit_hex}^{{commit}}")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

enum MirrorBaseline {
    Cached(Published),
    File(PathBuf),
}

impl Primary {
    pub(super) fn new(settings: PrimarySettings, work: PathBuf) -> Self {
        let artifacts = match &settings.spool {
            Spool::Shared { artifacts, .. } => Artifacts::new(artifacts.clone()),
            // Staged under the work directory, emptied with it at start.
            Spool::Bridge(bridge) => Artifacts::bridged(work.join(".artifacts"), bridge.clone()),
        };
        Self {
            settings,
            artifacts,
            work,
            registry: std::sync::Mutex::new(None),
        }
    }

    /// The registry's manifest (and [`REGISTRY_MANIFEST`] written), read
    /// again after [`PRIMARY_REGISTRY_EVERY`].
    fn registry(&self, stopped: Stopped<'_>) -> Result<RegistryManifest, String> {
        let mut cached = self
            .registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((read, manifest)) = cached.as_ref()
            && read.elapsed() < PRIMARY_REGISTRY_EVERY
        {
            return Ok(manifest.clone());
        }
        let manifest = self
            .artifacts
            .registry_manifest(&self.settings.cargo_home, stopped)?;
        *cached = Some((Instant::now(), manifest.clone()));
        Ok(manifest)
    }

    /// What a node must hold for a gate of `controller`: the registry, the
    /// gate's PostgreSQL, the web lockfile (`web/package-lock.json` with
    /// precedence, else `web/pnpm-lock.yaml`; published for the node to
    /// fetch by its digest) and the toolchain, when the controller names
    /// them. The gate placement map is the one validated once by
    /// [`verify_controller_gate_inputs`] while packing and threaded in as
    /// `gate_requires` (never re-read from `controller/bin/*` here, so the
    /// pack's trust snapshot and the job's requirements cannot diverge);
    /// its `os`/`arch` holds place the job only on a worker that can
    /// execute the exact packaged binary.
    fn requires_of(
        &self,
        controller: &Path,
        registry: String,
        gate_requires: Option<BTreeMap<String, String>>,
        stopped: Stopped<'_>,
    ) -> Result<BTreeMap<String, String>, String> {
        let mut requires = BTreeMap::from([
            ("registry".to_string(), registry),
            ("pg".to_string(), PG_MAJOR.to_string()),
        ]);
        // Read from one descriptor opened without following a link
        // ([`open_web_lock`] / [`open_regular_within`]): a symlinked
        // lockfile, or one under a symlinked `web/`, fails the judging
        // before any job is queued. The detected lockfile is published by
        // its content digest under the stable `web_lock` requirement key.
        if let Some((_, mut lock)) = open_web_lock(controller)? {
            let published = self.artifacts.put_open_copy(&mut lock, stopped)?;
            requires.insert("web_lock".to_string(), published.digest.hex().to_string());
        }
        if let Some(channel) = toolchain_channel(controller)? {
            requires.insert("toolchain".to_string(), channel);
        }
        if let Some(gate_requires) = gate_requires {
            requires.extend(gate_requires);
        }
        Ok(requires)
    }

    /// The delta and the baseline bundles of `request`. A candidate that is
    /// its base (an owner's judging of a commit already on main) ships no
    /// delta: the baseline alone brings the node the candidate.
    fn publish_bundles(
        &self,
        request: &PrimaryRequest<'_>,
        stopped: Stopped<'_>,
    ) -> Result<(Option<Published>, Published), String> {
        let needs_delta = request.base != request.candidate;
        if let Some((cas, ledger)) = &request.d6_border {
            return self.publish_d6_bundles(request, cas, ledger.as_ref(), needs_delta, stopped);
        }
        let delta = needs_delta
            .then(|| {
                self.artifacts
                    .delta_bundle(request.repo, request.base, request.candidate, stopped)
            })
            .transpose()?;
        let baseline = self
            .artifacts
            .baseline_bundle(request.repo, request.base, stopped)?;
        Ok((delta, baseline))
    }

    fn publish_d6_bundles(
        &self,
        request: &PrimaryRequest<'_>,
        cas: &CasMerkleStore,
        ledger: &dyn RefLedger,
        needs_delta: bool,
        stopped: Stopped<'_>,
    ) -> Result<(Option<Published>, Published), String> {
        // Single D6 preflight before any mirror lock, git probe, or upload.
        let base_snap = d6_snapshot_id(ledger, request.base)?;
        let candidate_snap = if needs_delta {
            d6_snapshot_id(ledger, request.candidate)?
        } else {
            base_snap.clone()
        };
        let mirror_delta = needs_delta && (base_snap.is_none() || candidate_snap.is_none());
        let mirror_baseline = base_snap.is_none();

        let (delta_file, baseline_source) = if mirror_delta || mirror_baseline {
            self.prepare_mirror_fallback_bundles(
                request,
                base_snap.is_some(),
                mirror_delta,
                mirror_baseline,
                stopped,
            )?
        } else {
            (None, None)
        };

        let delta = if let Some(df) = delta_file {
            match self.artifacts.put_file(&df, stopped) {
                Ok(published) => Some(published),
                Err(error) => {
                    if let Some(MirrorBaseline::File(bf)) = &baseline_source {
                        let _ = std::fs::remove_file(bf);
                    }
                    return Err(error);
                }
            }
        } else if needs_delta {
            Some(self.artifacts.delta_bundle_from_d6_snapshots(
                cas,
                ledger,
                request.base,
                base_snap.as_ref().expect("checked Some above").clone(),
                candidate_snap.expect("checked Some above"),
                Some(request.repo),
                stopped,
            )?)
        } else {
            None
        };

        let baseline = match baseline_source {
            Some(MirrorBaseline::Cached(published)) => published,
            Some(MirrorBaseline::File(bf)) => {
                let published = self.artifacts.put_file(&bf, stopped)?;
                self.artifacts
                    .remember("baseline", request.base, &published);
                published
            }
            None => self.artifacts.baseline_bundle_from_d6_snapshot(
                cas,
                ledger,
                request.base,
                base_snap.expect("checked Some above"),
                Some(request.repo),
                stopped,
            )?,
        };

        Ok((delta, baseline))
    }

    fn prepare_mirror_fallback_bundles(
        &self,
        request: &PrimaryRequest<'_>,
        base_in_d6: bool,
        mirror_delta: bool,
        mirror_baseline: bool,
        stopped: Stopped<'_>,
    ) -> Result<(Option<PathBuf>, Option<MirrorBaseline>), String> {
        let missing_delta = if base_in_d6 {
            request.candidate
        } else {
            request.base
        };
        let first_missing = if mirror_delta {
            missing_delta
        } else {
            request.base
        };

        // Issue #497 lock scope: the bridged baseline cache check performs a
        // network `HEAD` (bounded by `ADMIN_IO`, but slow HTTP can hold it
        // for the timeout). Run that check OUTSIDE the shared mirror lock so
        // it cannot delay concurrent mirror publication. A cache hit needs no
        // mirror access at all; on a miss the mirror hold is acquired below
        // (re-acquired) before the commit probes and the held bundle build.
        let baseline_cache_hit = if mirror_baseline {
            self.artifacts.cached("baseline", request.base, stopped)?
        } else {
            None
        };

        // The mirror lock is only needed for the delta path (probes + bundle)
        // or for a baseline cache MISS (probe + held baseline bundle). A
        // baseline cache hit with no delta skips the lock entirely.
        let needs_hold = mirror_delta || (mirror_baseline && baseline_cache_hit.is_none());
        let hold = if needs_hold {
            Some(crate::sources::hold_safe_mirror(request.repo).map_err(|error| {
                if std::fs::symlink_metadata(request.repo).is_err() {
                    format!("commit {first_missing} missing from D6 RefLedger")
                } else {
                    format!(
                        "commit {first_missing} missing from D6 RefLedger (unsafe bare mirror: {})",
                        bounded_diagnostic(&error.to_string(), 256)
                    )
                }
            })?)
        } else {
            None
        };

        if mirror_delta
            && !(bare_repo_has_commit_held(request.repo, request.base)
                && bare_repo_has_commit_held(request.repo, request.candidate))
        {
            drop(hold);
            return Err(format!("commit {missing_delta} missing from D6 RefLedger"));
        }
        if mirror_baseline
            && baseline_cache_hit.is_none()
            && !bare_repo_has_commit_held(request.repo, request.base)
        {
            drop(hold);
            return Err(format!("commit {} missing from D6 RefLedger", request.base));
        }

        eprintln!(
            "remote gate: commit {} missing from D6 RefLedger, falling back to bare mirror",
            &first_missing[..first_missing.len().min(12)]
        );

        let delta_file = if mirror_delta {
            Some(self.artifacts.make_bundle_held(
                request.repo,
                &[("refs/gate/candidate", request.candidate)],
                &["refs/gate/candidate", &format!("^{}", request.base)],
            )?)
        } else {
            None
        };

        let baseline_source = if mirror_baseline {
            if let Some(published) = baseline_cache_hit {
                // The lock-free HEAD/local cache check already proved the
                // baseline artifact is present and the right size.
                Some(MirrorBaseline::Cached(published))
            } else {
                // Cache miss: build the baseline bundle while the mirror hold
                // is held continuously for the git reads.
                let file = match self.artifacts.make_bundle_held(
                    request.repo,
                    &[("refs/gate/base", request.base)],
                    &["refs/gate/base"],
                ) {
                    Ok(file) => file,
                    Err(error) => {
                        if let Some(df) = &delta_file {
                            let _ = std::fs::remove_file(df);
                        }
                        drop(hold);
                        return Err(error);
                    }
                };
                Some(MirrorBaseline::File(file))
            }
        } else {
            None
        };

        drop(hold);
        Ok((delta_file, baseline_source))
    }

    /// The job for `request`, its artifacts written: the delta (none when
    /// the candidate is the base) and the baseline bundles, the controller pack of a snapshot of the gate
    /// directory (so `scenarios_sha256` is the set the node receives), the
    /// registry's pack and manifest; its inputs the five a verdict binds.
    /// Through the bridge, `stopped` ends an upload at once.
    pub(super) fn publish(
        &self,
        request: &PrimaryRequest<'_>,
        stopped: Stopped<'_>,
    ) -> Result<GateJob, String> {
        let scenarios = request.scenarios;
        let controller = super::inputs::controller_of(scenarios)
            .ok_or_else(|| format!("{} has no controller above it", scenarios.display()))?;
        let controller_commit = super::inputs::controller_commit(&controller).ok_or_else(|| {
            format!(
                "{} names no controller commit: a node could not say what it judged",
                controller.join(".controller").display()
            )
        })?;
        let scenarios_at = scenarios
            .strip_prefix(&controller)
            .map_err(|_| format!("{} is not inside its controller", scenarios.display()))?
            .to_path_buf();
        let registry = self.registry(stopped)?;
        std::fs::create_dir_all(&self.work)
            .map_err(|error| format!("{}: {error}", self.work.display()))?;
        let snapshot = self.work.join(unique(&match request.task {
            Some(task) => format!("task-{task}"),
            None => request.prefix.to_string(),
        }));
        let copied = ran(
            Command::new("cp")
                .arg("-R")
                .arg("--")
                .arg(scenarios)
                .arg(&snapshot),
            "cp",
        );
        if let Err(error) = copied {
            remove_tree(&snapshot);
            return Err(format!("cannot copy {}: {error}", scenarios.display()));
        }
        let Some(scenarios_sha256) = super::inputs::scenarios_sha256(&snapshot) else {
            remove_tree(&snapshot);
            return Err(format!("{} cannot be read whole", scenarios.display()));
        };
        // Verify the controller's gate inputs once, derive the v4 key from
        // that snapshot and pack from the retained handles; the returned map
        // is the exact placement set the job requires (CR2 P1 #1/#3).
        let pack = self.artifacts.controller_pack_publish(
            &controller,
            &snapshot,
            &scenarios_at,
            &controller_commit,
            &scenarios_sha256,
            stopped,
        );
        remove_tree(&snapshot);
        let pack = pack?;
        let (delta, baseline) = self.publish_bundles(request, stopped)?;
        let inputs = json!({
            "base": request.base,
            "candidate": request.candidate,
            "controller": controller_commit,
            "scenarios_sha256": scenarios_sha256,
            "scenario": request
                .scenario
                .and_then(Path::file_name)
                .map(|name| name.to_string_lossy().to_string()),
        });
        let requires = self.requires_of(
            &controller,
            registry.registry,
            pack.gate_requires.clone(),
            stopped,
        )?;
        let forward_new_env = new_node_gate_env_enabled(crate::config::env_value);
        let grant_env = grant_env_compat(request.gate_env, forward_new_env);
        if !forward_new_env
            && request
                .gate_env
                .iter()
                .any(|(name, _)| NEW_NODE_ONLY_GATE_ENV.contains(&name.as_str()))
        {
            eprintln!(
                "integrate: remote gate {} withholds new-node-only gate env \
                 ({}) for compatibility with spawn-node v0.1.11 and earlier; set \
                 {NEW_NODE_GATE_ENV_SWITCH}=1 after the node allowlist rollout to forward it",
                request.prefix,
                NEW_NODE_ONLY_GATE_ENV.join(", ")
            );
        }
        let repo = repo_slug(request.repo);
        Ok(GateJob {
            kind: RemoteJobKind::Gate,
            job_id: job_id(request.prefix, request.candidate),
            judging_id: request.judging_id.clone(),
            task_id: request.task,
            priority: request.priority,
            repo,
            inputs,
            env: grant_env,
            artifacts: delta
                .map(|delta| delta.url(ArtifactRole::DeltaBundle))
                .into_iter()
                .chain([
                    baseline.url(ArtifactRole::BaselineBundle),
                    pack.published.url(ArtifactRole::ControllerPack),
                ])
                .collect(),
            requires,
            required_labels: request.required_labels.to_vec(),
        })
    }

    /// Judge `request` on a node: publish and queue its job, then follow it
    /// ([`Self::follow`]); what no node gave a verdict on goes by the
    /// [`Fallback`]. `stopped` says whether the judging was stopped.
    pub(super) fn judge(
        &self,
        store: &PostgresStore,
        request: &PrimaryRequest<'_>,
        stopped: &dyn Fn() -> bool,
    ) -> PrimaryOutcome {
        self.settings
            .fallback
            .apply(self.judge_on_node(store, request, stopped))
    }

    /// [`Self::judge`] before its [`Fallback`].
    fn judge_on_node(
        &self,
        store: &PostgresStore,
        request: &PrimaryRequest<'_>,
        stopped: &dyn Fn() -> bool,
    ) -> PrimaryOutcome {
        let whose = request.whose.as_str();
        // A stop before, during or right after the artifacts are
        // published: nothing is queued, so no node runs it for nothing.
        if stopped() {
            return PrimaryOutcome::Stopped;
        }
        let job = match self.publish(request, stopped) {
            _ if stopped() => return PrimaryOutcome::Stopped,
            Ok(job) => job,
            Err(error) => {
                return PrimaryOutcome::Local {
                    why: format!("not queued for a node: {error}"),
                };
            }
        };
        let job_id = match enqueue(store, &job) {
            Ok(job_id) => job_id,
            Err(error) => {
                return PrimaryOutcome::Local {
                    why: format!("not queued for a node: {error}"),
                };
            }
        };
        println!(
            "integrate: {whose}: its gate queued for a node as {job_id} (a lease within {} s)",
            self.settings.queue_wait.as_secs()
        );
        self.follow(
            store,
            whose,
            &job_id,
            &job.inputs,
            request.test_database,
            stopped,
        )
    }

    /// Follow queued job `job_id` (granted `given`) to its end: a job no
    /// node leased within the queue wait is taken back and judged here
    /// (only when the take-back wins: a node granted it meanwhile keeps
    /// it, and its result is waited for); a lease fenced back to the queue
    /// gets a whole wait again; a completed run is judged ([`Self::completed`];
    /// `test_database` as [`PrimaryRequest::test_database`]). A node's run
    /// gets the whole of [`PrimarySettings::limit`] from its lease: the time
    /// the job waited in the queue is never taken from it.
    /// The nodes' sweep is the integrator pass's own, never run here.
    #[allow(clippy::too_many_lines)]
    pub(super) fn follow(
        &self,
        store: &PostgresStore,
        whose: &str,
        job_id: &str,
        given: &Value,
        test_database: bool,
        stopped: &dyn Fn() -> bool,
    ) -> PrimaryOutcome {
        let (queue_wait, limit) = (self.settings.queue_wait, self.settings.limit);
        let mut since = Instant::now();
        // Until a lease: the queue wait and a whole run after it; from each
        // lease (a new epoch), a whole run.
        let mut deadline = since + queue_wait + limit;
        let mut leased: Option<i64> = None;
        let mut failures = 0u32;
        loop {
            if stopped() {
                Self::abandon(store, job_id);
                return PrimaryOutcome::Stopped;
            }
            if Instant::now() >= deadline {
                Self::abandon(store, job_id);
                return PrimaryOutcome::Local {
                    why: format!(
                        "no node's result for {job_id} within {} s",
                        self.settings.limit.as_secs()
                    ),
                };
            }
            let (looked, row) = match self.look_up(store, job_id, since) {
                Ok(Some(looked)) => {
                    failures = 0;
                    looked
                }
                Ok(None) => {
                    return PrimaryOutcome::Local {
                        why: format!("{job_id} is gone from the ledger"),
                    };
                }
                Err(error) => {
                    failures += 1;
                    eprintln!("integrate: {whose}'s node gate {job_id}: {error}");
                    if failures >= PRIMARY_READ_FAILURES {
                        Self::abandon(store, job_id);
                        return PrimaryOutcome::Local {
                            why: format!("the ledger cannot be read: {error}"),
                        };
                    }
                    std::thread::sleep(self.settings.every);
                    continue;
                }
            };
            match looked {
                Look::Queued => std::thread::sleep(self.settings.every),
                Look::Leased(epoch) => {
                    since = Instant::now();
                    if leased != Some(epoch) {
                        leased = Some(epoch);
                        deadline = since + limit;
                    }
                    std::thread::sleep(self.settings.every);
                }
                Look::Raced => {
                    println!(
                        "integrate: {whose}'s node gate {job_id}: a node leased it as it \
                         was taken back; its result is waited for"
                    );
                    since = Instant::now();
                }
                Look::TakenLocal => {
                    return PrimaryOutcome::Local {
                        why: format!(
                            "no node leased {job_id} within {} s: taken back (fallback_local)",
                            self.settings.queue_wait.as_secs()
                        ),
                    };
                }
                Look::Completed => match self.completed(
                    store,
                    whose,
                    &row,
                    given,
                    test_database,
                    deadline,
                    stopped,
                ) {
                    Settled::Believed(outcome) => return outcome,
                    Settled::Requeued => {
                        since = Instant::now();
                        deadline = since + queue_wait + limit;
                    }
                    Settled::Local(why) => return PrimaryOutcome::Local { why },
                    Settled::Stopped => {
                        Self::abandon(store, job_id);
                        return PrimaryOutcome::Stopped;
                    }
                },
                Look::Ended(state) => {
                    return PrimaryOutcome::Local {
                        why: format!("{job_id} ended {state:?}"),
                    };
                }
            }
        }
    }

    /// One [`look`] at job `job_id`, queued `since`, with its row; None
    /// when it is gone from the ledger.
    fn look_up(
        &self,
        store: &PostgresStore,
        job_id: &str,
        since: Instant,
    ) -> Result<Option<(Look, RemoteJob)>, String> {
        let Some(row) = store
            .remote_job(job_id)
            .map_err(|error| error.to_string())?
        else {
            return Ok(None);
        };
        let looked = look(store, &row, since, self.settings.queue_wait)?;
        Ok(Some((looked, row)))
    }

    /// A job this judging no longer waits for: taken back while still
    /// queued, so no node runs it for nothing (a node that won the race
    /// keeps it, and its result is never read).
    fn abandon(store: &PostgresStore, job_id: &str) {
        if let Ok(Some(row)) = store.remote_job(job_id)
            && row.state() == RemoteJobState::Queued
        {
            let _ = store.remote_job_take_local(job_id, row.lease_epoch);
        }
    }

    /// A completed run of `row`: its stored result judged (§6.2). A verdict
    /// on the job's own inputs is believed by M3a or M3b; a rejection M3a
    /// does not believe is a valid run, judged again here; anything else
    /// is settled on the ledger (strike, exclusion, poison pill) and
    /// either waits for another node or is judged here.
    /// `deadline` bounds the reading of the stored result (the judging's
    /// own), and `stopped` ends it at once; the gateway's copy of it is
    /// reclaimed only once the ledger confirms the run's epoch closed
    /// ([`Self::reclaim_if_settled`]).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn completed(
        &self,
        store: &PostgresStore,
        whose: &str,
        row: &RemoteJob,
        given: &Value,
        test_database: bool,
        deadline: Instant,
        stopped: Stopped<'_>,
    ) -> Settled {
        let job_id = &row.job_id;
        let stored = match self.stored_of(store, whose, row, deadline, stopped) {
            Ok(stored) => stored,
            Err(settled) => return settled,
        };
        let judged = judge_stored(&stored, given);
        let node = node_name_of(store, row, &stored);
        // A stop that came as the result was read: nothing settled, no
        // verdict returned.
        if stopped() {
            return Settled::Stopped;
        }
        if let Some(verdict) = judged.verdict.clone() {
            // A valid run: the node's strikes go back to 0. A ledger error
            // is logged, never a reason to drop the verdict. A rejection
            // naming only test-database errors is no valid run: the strikes
            // and the epoch stay as they are (neither struck nor reset).
            if names_no_work_failure(&verdict, test_database) {
                println!(
                    "integrate: {whose}: node {node}'s rejection on {job_id} names no \
                     failure of the work's: its strikes are not reset"
                );
                // Believed or not, the integrator judges such a rejection
                // here; a control plane that judges nothing says so now.
                if self.settings.fallback == Fallback::RemoteRequired {
                    return Settled::Local(format!(
                        "node {node}'s rejection on {job_id} names no failure of the work's"
                    ));
                }
            } else {
                if stopped() {
                    return Settled::Stopped;
                }
                let settled = settle(store, row, &judged);
                if let Err(error) = &settled {
                    eprintln!("integrate: {whose}'s node gate {job_id} on {node}: {error}");
                }
                self.reclaim_if_settled(row, &settled, stopped);
                // A stop seen while the result was reclaimed: settled, but
                // no verdict returned.
                if stopped() {
                    return Settled::Stopped;
                }
            }
            let word = if verdict.accepted {
                "accepted"
            } else {
                "rejected"
            };
            return match belief(&judged, self.settings.believe_reject) {
                Some(rule) => {
                    println!(
                        "integrate: {whose}: node {node}'s verdict on {job_id} believed \
                         ({rule}): {word}"
                    );
                    Settled::Believed(PrimaryOutcome::Believed(Box::new(Believed {
                        job_id: job_id.clone(),
                        env: node_env(&stored, &node),
                        given: given.clone(),
                        verdict,
                        belief: rule,
                        base_check: stored
                            .meta
                            .verdict_raw
                            .as_deref()
                            .and_then(gate::seen_base_check),
                    })))
                }
                None => Settled::Local(format!(
                    "node {node} rejected it on {job_id}, a valid run (M3a believes only an \
                     acceptance): judged again here"
                )),
            };
        }
        if stopped() {
            return Settled::Stopped;
        }
        let settled = settle(store, row, &judged);
        self.reclaim_if_settled(row, &settled, stopped);
        if stopped() {
            return Settled::Stopped;
        }
        self.without_verdict(whose, row, &stored, given, judged, &node, &settled)
    }

    /// A completed run of `row` that gave no verdict, `settled` on the
    /// ledger: said, then waited for on another node, or judged here. A
    /// control plane that judges nothing here still believes what the
    /// node's run on the job's own inputs found of the base
    /// ([`PrimaryOutcome::Unjudged`]).
    #[allow(clippy::too_many_arguments)]
    fn without_verdict(
        &self,
        whose: &str,
        row: &RemoteJob,
        stored: &Stored,
        given: &Value,
        judged: Judged,
        node: &str,
        settled: &Result<Settlement, String>,
    ) -> Settled {
        let job_id = &row.job_id;
        match settled {
            Ok(Settlement::Fault(FaultOutcome::Applied { next, poison, .. })) => println!(
                "integrate: {whose}'s node gate {job_id} on {node}: {} ({}): strike {}, \
                 next {:?}{}",
                judged.evidence,
                judged.reason,
                judged.strike,
                next,
                if *poison {
                    ", the job is the poison"
                } else {
                    ""
                }
            ),
            Ok(
                Settlement::Fault(FaultOutcome::NotApplied)
                | Settlement::Nothing
                | Settlement::Valid { .. },
            ) => {}
            Err(error) => eprintln!("integrate: {whose}'s node gate {job_id}: {error}"),
        }
        if let Ok(Settlement::Fault(FaultOutcome::Applied {
            next: FaultNext::Queued,
            ..
        })) = settled
        {
            return Settled::Requeued;
        }
        let why = format!(
            "node {node} gave no verdict to believe on {job_id}: {} ({})",
            judged.evidence, judged.reason
        );
        if self.settings.fallback != Fallback::RemoteRequired
            || !inputs_verified(&stored.meta, given)
        {
            return Settled::Local(why);
        }
        let failure = judged.failure.filter(of_the_base);
        let base_check = stored
            .meta
            .verdict_raw
            .as_deref()
            .and_then(gate::seen_base_check);
        if failure.is_none() && base_check.is_none() {
            return Settled::Local(why);
        }
        Settled::Believed(PrimaryOutcome::Unjudged(Box::new(Unjudged {
            given: given.clone(),
            env: node_env(stored, node),
            why,
            failure,
            base_check,
        })))
    }

    /// `row`'s stored result, or what its absence comes to: a result that
    /// is missing or not whole is the node's fault (settled so); one the
    /// admin bridge could not deliver before `deadline` is nobody's (nothing
    /// settled, the node not struck), and judged here; a stop while it is
    /// read settles nothing either.
    fn stored_of(
        &self,
        store: &PostgresStore,
        whose: &str,
        row: &RemoteJob,
        deadline: Instant,
        stopped: Stopped<'_>,
    ) -> Result<Stored, Settled> {
        let job_id = &row.job_id;
        match self
            .settings
            .spool
            .read_stored(job_id, row.lease_epoch, deadline, stopped)
        {
            Ok(_) | Err(Unread::Unreadable(_)) if stopped() => Err(Settled::Stopped),
            Ok(stored) => Ok(stored),
            Err(Unread::Unreadable(error)) => {
                let settled = settle(store, row, &Judged::unreadable(error.clone()));
                if let Err(error) = &settled {
                    eprintln!("integrate: {whose}'s node gate {job_id}: {error}");
                }
                self.reclaim_if_settled(row, &settled, stopped);
                // A stop seen while it was settled: neither judged here nor
                // refused, the judging ends.
                if stopped() {
                    return Err(Settled::Stopped);
                }
                Err(Settled::Local(format!(
                    "{job_id}'s result cannot be read: {error}"
                )))
            }
            Err(Unread::Unreached(error)) => Err(Settled::Local(format!(
                "{job_id}'s result could not be fetched through the admin bridge before the \
                 judging's deadline (its node is not struck): {error}"
            ))),
            Err(Unread::Stopped) => Err(Settled::Stopped),
        }
    }

    /// The gateway's copy of `row`'s result reclaimed once the ledger
    /// confirmed this settlement closed the run's epoch
    /// ([`Settlement::closes_epoch`]): never before, so a crash, a ledger
    /// error, a kept job or a settlement the ledger did not apply loses no
    /// result the epoch still needs. A stop ends the removal at once
    /// ([`Spool::reclaim`]).
    pub(super) fn reclaim_if_settled(
        &self,
        row: &RemoteJob,
        settled: &Result<Settlement, String>,
        stopped: Stopped<'_>,
    ) {
        if settled
            .as_ref()
            .is_ok_and(|settlement| settlement.closes_epoch())
        {
            self.settings
                .spool
                .reclaim(&row.job_id, row.lease_epoch, stopped);
        }
    }

    /// Take back every queued `gate` job no judging of this integrator
    /// waits for (a predecessor's, left by a restart): nobody would read
    /// its result. A node that won the race keeps it. Run before any
    /// judging of this integrator starts.
    pub(super) fn reclaim_orphans(store: &PostgresStore) {
        let queued = match store.remote_jobs_queued(RemoteJobKind::Gate) {
            Ok(queued) => queued,
            Err(error) => {
                eprintln!("integrate: the queued node gates not read: {error}");
                return;
            }
        };
        for orphan in queued {
            match store.remote_job_take_local(&orphan.job_id, orphan.lease_epoch) {
                Ok(true) => println!(
                    "integrate: node gate {} (task {:?}) queued by an earlier integrator: taken \
                     back",
                    orphan.job_id, orphan.task_id
                ),
                Ok(false) => {}
                Err(error) => eprintln!(
                    "integrate: node gate {} not taken back: {error}",
                    orphan.job_id
                ),
            }
        }
    }
}

#[cfg(test)]
#[path = "remote_d6_fallback_tests.rs"]
mod d6_fallback_tests;

#[cfg(test)]
pub(super) mod tests {
    #![allow(clippy::disallowed_methods)]
    use super::*;
    use spawn_core::node_proto::codec::sha256_hex as core_sha256_hex;
    use spawn_core::node_proto::grant::{Grant, JobKind};
    use spawn_core::node_proto::json::OrderedMap;
    use spawn_core::node_proto::result::ResultInputs;
    use spawn_core::node_proto::spec::{Holds, NodeSpec, Resources};
    use spawn_core::node_proto::{VERSION, check_target, is_job_id};
    use spawn_postgres::{FaultStrike, NodeEnroll};
    use std::cell::RefCell;
    use std::collections::HashMap;

    pub(in crate::integrate) const BASE: &str = "1111111111111111111111111111111111111111";
    pub(in crate::integrate) const CANDIDATE: &str = "2222222222222222222222222222222222222222";
    const CONTROLLER: &str = "3333333333333333333333333333333333333333";
    const SCENARIOS: &str = "4444444444444444444444444444444444444444444444444444444444444444";
    pub(in crate::integrate) const SPEC_SHA: &str =
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    /// A scratch directory, removed when dropped.
    pub(in crate::integrate) struct Scratch(pub(in crate::integrate) PathBuf);
    impl Scratch {
        pub(in crate::integrate) fn new(case: &str) -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "spawn-remote-test-{case}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            super::remove_tree(&self.0);
        }
    }

    /// The retry safety conjunction: only the exact pair `400` plus JSON
    /// `error == "short_body"` is the gateway's idempotent,
    /// content-addressed short-body verdict (nothing is stored for it).
    /// Every other status/code pair must read as not-short — a `400` with
    /// another code is a permanent fault the loop must not retry, and the
    /// same code on another status is a different answer. This table kills
    /// a mutant whose guard is reduced to `self.status == 400`.
    #[test]
    fn is_short_body_pins_the_exact_status_and_error_pair() {
        let cases: &[(u16, &[u8], bool)] = &[
            (400, br#"{"error":"short_body"}"#, true),
            (400, br#"{"error":"digest_mismatch"}"#, false),
            (400, br#"{"error":"content_length"}"#, false),
            (400, br#"{"error":"transfer_encoding"}"#, false),
            (400, b"", false),
            (400, b"{not json", false),
            (401, br#"{"error":"short_body"}"#, false),
            (200, br#"{"error":"short_body"}"#, false),
        ];
        for &(status, body, expected) in cases {
            let answer = AdminAnswer {
                status,
                headers: Vec::new(),
                body: body.to_vec(),
            };
            assert_eq!(
                answer.is_short_body(),
                expected,
                "status={status} body={:?}",
                String::from_utf8_lossy(body)
            );
        }
    }

    #[test]
    fn publish_budget_covers_slow_uplink_uploads() {
        assert_eq!(
            AdminBridge::publish_budget(6_780_766),
            ADMIN_IO + Duration::from_secs(6_780_766 / (32 * 1024))
        );
        assert!(
            AdminBridge::publish_budget(50 * 1024 * 1024) >= ADMIN_IO + Duration::from_secs(1600)
        );
    }

    pub(in crate::integrate) fn job_inputs() -> Value {
        json!({"base": BASE, "candidate": CANDIDATE, "controller": CONTROLLER,
               "scenarios_sha256": SCENARIOS, "scenario": null})
    }

    fn result_inputs(inputs: &Value) -> ResultInputs {
        serde_json::from_value(inputs.clone()).unwrap()
    }

    /// A node's result: the gate's `exit`, its verdict file `verdict`, its
    /// `stdout` and `stderr`, as judging `inputs`.
    pub(in crate::integrate) fn meta(
        job_id: &str,
        epoch: i64,
        exit: Option<i64>,
        verdict: Option<&str>,
        stdout: &str,
        stderr: &str,
        inputs: Option<&Value>,
    ) -> (ResultMeta, Vec<u8>) {
        let log = [stdout.as_bytes(), stderr.as_bytes()].concat();
        let meta = ResultMeta {
            v: 1,
            job_id: job_id.to_string(),
            lease_epoch: u64::try_from(epoch).unwrap(),
            exit_code: exit,
            signal: None,
            timed_out: false,
            self_fenced: false,
            seconds: 42,
            verdict_raw: verdict.map(|line| format!("{line}\n")),
            stdout_bytes: stdout.len() as u64,
            log_bytes: log.len() as u64,
            log_sha256: core_sha256_hex(&log),
            truncated: None,
            inputs: inputs.map(result_inputs),
            env: Some(OrderedMap(vec![
                ("host".to_string(), "n252-host".to_string()),
                ("toolchain".to_string(), "rustc 1.95.0 x86_64".to_string()),
                ("node".to_string(), "n252".to_string()),
                ("tier".to_string(), "tmpfs-bwrap".to_string()),
            ])),
            wrapper_error: None,
            agent_return: None,
            tmpfs_peak_mb: None,
        };
        (meta, log)
    }

    fn stored(exit: Option<i64>, verdict: Option<&str>, stdout: &str, stderr: &str) -> Stored {
        let (meta, log) = meta(
            "gate-0123456789ab-k3x9q2ma",
            1,
            exit,
            verdict,
            stdout,
            stderr,
            Some(&job_inputs()),
        );
        Stored { meta, log }
    }

    /// A node's run is of the job's inputs only when its result states all
    /// five and its verdict file names the job's base and candidate: a fact
    /// on other commits, or on none, is no fact of this job's, even with
    /// the result's inputs equal.
    #[test]
    fn a_run_is_of_the_jobs_inputs_only_when_result_and_verdict_file_say_so() {
        let given = job_inputs();
        let red = |base: &str, candidate: &str| {
            format!(
                r#"{{"v":1,"host_fault":true,"on":"main","scenario":"check-tests.sh","runs":"1, 1","failures":[],"base":"{base}","candidate":"{candidate}"}}"#
            )
        };
        let other = "9".repeat(40);
        let unnamed = r#"{"v":1,"host_fault":true,"on":"main","scenario":"check-tests.sh"}"#;
        let own = red(BASE, CANDIDATE);
        assert!(inputs_verified(
            &stored(Some(6), Some(&own), "", "").meta,
            &given
        ));
        for (case, verdict) in [
            ("another base", Some(red(&other, CANDIDATE))),
            ("another candidate", Some(red(BASE, &other))),
            ("no commits named", Some(unnamed.to_string())),
            ("no verdict file", None),
        ] {
            let stored = stored(Some(6), verdict.as_deref(), "", "");
            assert!(!inputs_verified(&stored.meta, &given), "{case}");
        }
        let mut stated = stored(Some(6), Some(&own), "", "");
        stated.meta.inputs = Some(result_inputs(&json!({
            "base": BASE, "candidate": CANDIDATE, "controller": other,
            "scenarios_sha256": SCENARIOS, "scenario": null})));
        assert!(!inputs_verified(&stated.meta, &given), "another controller");
        stated.meta.inputs = None;
        assert!(!inputs_verified(&stated.meta, &given), "no inputs stated");
    }

    pub(in crate::integrate) fn verdict_on(word: &str, base: &str, candidate: &str) -> String {
        format!(
            r#"{{"v":1,"verdict":"{word}","reason":"r","base":"{base}","candidate":"{candidate}"}}"#
        )
    }

    fn verdict(word: &str) -> String {
        verdict_on(word, BASE, CANDIDATE)
    }

    /// Judged as the row it is: evidence, strike, next.
    fn row(judged: &Judged) -> (&'static str, bool, Option<FaultNext>) {
        (judged.evidence, judged.strike, judged.next)
    }

    #[test]
    fn the_grant_env_is_the_gate_env_without_what_the_node_sets_or_any_database() {
        let mut gate_env: Vec<(String, String)> = gate::GATE_ENV
            .iter()
            .map(|name| ((*name).to_string(), format!("value-of-{name}")))
            .collect();
        // Never a real URL: the shape alone (no password).
        let url = ["postgres", "://", "owner@db.example/spawn"].concat();
        gate_env.push(("SPAWN_DATABASE_URL".into(), url.clone()));
        gate_env.push(("ANTHROPIC_API_KEY".into(), "not-a-real-key".into()));
        // A database URL smuggled in under a name the gate may get.
        gate_env.retain(|(name, _)| name != "SUPPLY_PA_DEPS");
        gate_env.push((
            "SUPPLY_PA_DEPS".into(),
            ["PostgreSQL", "://", "user@db.example/x"].concat(),
        ));
        let env = grant_env(&gate_env);
        for owned in NODE_OWNED_ENV {
            assert!(!env.contains_key(owned), "{owned} reaches the node");
        }
        for name in ["SPAWN_DATABASE_URL", "ANTHROPIC_API_KEY", "SUPPLY_PA_DEPS"] {
            assert!(!env.contains_key(name), "{name} reaches the node");
        }
        assert!(env.values().all(|value| !names_a_database(value)));
        assert!(env.values().all(|value| !value.contains("not-a-real-key")));
        // Only GATE_ENV's names and the judging's flags, every one the node
        // does not own.
        assert!(env.keys().all(|name| {
            gate::GATE_ENV.contains(&name.as_str()) || GATE_FLAGS.contains(&name.as_str())
        }));
        // What a node sizes itself never reaches it (AR-5C §3.2 item 7).
        for sized in NODE_SIZED_ENV {
            assert!(!env.contains_key(sized), "{sized} reaches the node");
        }
        // The controller host's nested-sandbox pin path is local-only and
        // must never reach a node grant (the node resolves its own packed
        // per-arch gate slots).
        for local_only in LOCAL_ONLY_GATE_ENV {
            assert!(
                !env.contains_key(local_only),
                "{local_only} reaches the node"
            );
        }
        assert!(!env.contains_key("SPAWN_GATE_BIN"));
        assert_eq!(env["LANG"], "value-of-LANG");
        // The node's floor (F4), whatever the primary's.
        assert_eq!(env["SPAWN_GATE_MIN_FREE_GB"], NODE_MIN_FREE_GB);
        // A grant of it is one the node takes (its own refusal list).
        let grant = Grant {
            v: 1,
            job_id: "gate-0123456789ab-k3x9q2ma".into(),
            lease_epoch: 1,
            node_id: "a".repeat(64),
            kind: JobKind::Gate,
            expires_ms: 1,
            attempt: None,
            cost: None,
            timeout_s: None,
            inputs: None,
            env: Some(env.clone().into_iter().collect()),
            requires: None,
            artifact_urls: None,
        };
        grant.validate().unwrap();
        // An empty environment still gets a LANG and the floor.
        let bare = grant_env(&[]);
        assert_eq!(bare["LANG"], "C.UTF-8");
        assert_eq!(bare.len(), 2);
    }

    #[test]
    fn grant_env_omits_spawn_gate_bin_even_when_gate_env_carries_it() {
        // Part A regression: GATE_ENV now forwards SPAWN_GATE_BIN through the
        // local nested integrate->gate chain, but grant_env is the remote
        // node boundary and must strip the controller's private pin path.
        let gate_env = vec![
            (
                "SPAWN_GATE_BIN".to_string(),
                "/tmp/spawn-gate-pin/spawn-gate".to_string(),
            ),
            // PATH/HOME are GATE_ENV names but NODE_OWNED_ENV: the node sets
            // its own and a grant naming one is refused, so grant_env strips
            // them before the LOCAL_ONLY filter even matters.
            (
                "PATH".to_string(),
                "/usr/local/bin:/usr/bin:/bin".to_string(),
            ),
            ("HOME".to_string(), "/home/tiger".to_string()),
            // A gate variable the node neither owns nor sizes keeps its value.
            ("LANG".to_string(), "en_US.UTF-8".to_string()),
            (
                "SUPPLY_PA_DEPS".to_string(),
                "/data01/spawn-deps/supply-pa/current".to_string(),
            ),
        ];
        let env = grant_env(&gate_env);
        assert!(
            !env.contains_key("SPAWN_GATE_BIN"),
            "the controller-local SPAWN_GATE_BIN pin must not be granted to a node: {env:?}"
        );
        assert!(
            !env.contains_key("PATH") && !env.contains_key("HOME"),
            "node-owned PATH/HOME must be stripped: {env:?}"
        );
        assert_eq!(env["LANG"], "en_US.UTF-8");
        assert_eq!(
            env["SUPPLY_PA_DEPS"],
            "/data01/spawn-deps/supply-pa/current"
        );
        // The grant the node validates carries no such key.
        let grant = Grant {
            v: 1,
            job_id: "gate-0123456789ab-k3x9q2ma".into(),
            lease_epoch: 1,
            node_id: "a".repeat(64),
            kind: JobKind::Gate,
            expires_ms: 1,
            attempt: None,
            cost: None,
            timeout_s: None,
            inputs: None,
            env: Some(env.clone().into_iter().collect()),
            requires: None,
            artifact_urls: None,
        };
        grant.validate().unwrap();
        let grant_env_map = grant.env.expect("a grant carries its env");
        assert!(
            grant_env_map
                .0
                .iter()
                .all(|(name, _)| name != "SPAWN_GATE_BIN"),
            "the validated grant still carries SPAWN_GATE_BIN: {grant_env_map:?}"
        );
    }

    #[test]
    fn the_queue_wait_is_whole_seconds_with_a_default_of_30() {
        assert_eq!(queue_wait(None), Duration::from_secs(30));
        assert_eq!(queue_wait(Some(" 5 ")), Duration::from_secs(5));
        for bad in ["0", "-1", "x", "1.5", ""] {
            assert_eq!(queue_wait(Some(bad)), DEFAULT_QUEUE_WAIT, "{bad:?}");
        }
    }

    #[test]
    fn a_job_spec_carries_the_grant_and_names_its_judging_judging_id() {
        let job = GateJob {
            kind: RemoteJobKind::GateShadow,
            job_id: job_id("gs", CANDIDATE),
            judging_id: Some("0123456789ab0123456789abcdef".into()),
            task_id: Some(7),
            priority: None,
            repo: "spawn".into(),
            inputs: job_inputs(),
            env: grant_env(&[("SPAWN_GATE_JOBS".into(), "8".into())]),
            artifacts: vec![
                Published {
                    digest: spawn_cas::sha256_of(b"delta"),
                    size: 5,
                }
                .url(ArtifactRole::DeltaBundle),
            ],
            requires: BTreeMap::from([("pg".to_string(), "16".to_string())]),
            required_labels: vec!["data:langlogic".to_string()],
        };
        assert!(job.job_id.starts_with("gs-222222222222-"), "{}", job.job_id);
        assert!(is_job_id(&job.job_id));
        let spec = job.spec();
        let value = serde_json::to_value(&spec).unwrap();
        // F11: `judging_id`, never `judging`.
        assert_eq!(value["judging_id"], "0123456789ab0123456789abcdef");
        assert!(value.get("judging").is_none());
        assert!(!value.to_string().contains("\"judging\""));
        assert_eq!(value["kind"], "gate_shadow");
        assert_eq!(value["base_commit"], BASE);
        assert_eq!(value["required_labels"], json!(["data:langlogic"]));
        assert_eq!(
            value["cost"],
            json!({"gate_sandbox": 1, "tmpfs_mb": GATE_TMPFS_MB})
        );
        assert_eq!(value["spec"]["timeout_s"], 7200);
        assert_eq!(value["spec"]["inputs"]["repo"], "spawn");
        assert_eq!(value["spec"]["inputs"]["candidate"], CANDIDATE);
        // A node sizes itself (AR-5C §3.2 item 7): the plane's share is dropped.
        assert_eq!(value["spec"]["env"].get("SPAWN_GATE_JOBS"), None);
        assert_eq!(value["spec"]["artifact_urls"][0]["role"], "delta_bundle");
        let url = value["spec"]["artifact_urls"][0]["url"].as_str().unwrap();
        assert!(url.starts_with("/node/v1/artifacts/sha256:"), "{url}");
        check_target(url).unwrap();
    }

    /// Section 6.2, row by row, as `gate::decide` reads a stored result:
    /// exit 0 (this test), exits 2 to 5, exit 6, and the rows of no exit
    /// (the tests after it).
    #[test]
    fn every_row_of_the_outcomes_matrix() {
        let inputs = job_inputs();
        let judge = |stored: &Stored| judge_stored(stored, &inputs);

        // Exit 0 with a verdict on the job's own inputs: believed (no
        // fault, no strike), stderr marked `! `.
        let accepted = judge(&stored(
            Some(0),
            Some(&verdict("accepted")),
            "| gate ok\n",
            "warn\n",
        ));
        assert_eq!(row(&accepted), ("accepted", false, None));
        let said = accepted.verdict.as_ref().unwrap();
        assert!(said.accepted);
        assert!(said.output.contains("! warn"), "{}", said.output);
        assert!(said.output.contains("| gate ok"));
        let rejected = judge(&stored(Some(0), Some(&verdict("rejected")), "", ""));
        assert_eq!(row(&rejected), ("rejected", false, None));
        assert!(!rejected.verdict.unwrap().accepted);

        // Exit 0 on other commits, other inputs, or none said: an abort.
        let other = verdict_on("accepted", BASE, &"9".repeat(40));
        let other = judge(&stored(Some(0), Some(&other), "", ""));
        assert_eq!(
            row(&other),
            ("unequal_inputs", true, Some(FaultNext::Queued))
        );
        assert!(other.verdict.is_none());
        assert_eq!(other.stated.as_deref(), Some("accepted"));
        let mut theirs = inputs.clone();
        theirs["scenarios_sha256"] = json!("5".repeat(64));
        let (m, log) = meta(
            "gate-0123456789ab-k3x9q2ma",
            1,
            Some(0),
            Some(&verdict("accepted")),
            "",
            "",
            Some(&theirs),
        );
        let unequal = judge(&Stored { meta: m, log });
        assert_eq!(
            row(&unequal),
            ("unequal_inputs", true, Some(FaultNext::Queued))
        );
        assert!(
            unequal.reason.contains("scenarios_sha256"),
            "{}",
            unequal.reason
        );
        let (m, log) = meta(
            "gate-0123456789ab-k3x9q2ma",
            1,
            Some(0),
            Some(&verdict("accepted")),
            "",
            "",
            None,
        );
        assert_eq!(row(&judge(&Stored { meta: m, log })).0, "unequal_inputs");
        // Exit 0 with no verdict file, or two lines in it.
        let none = judge(&stored(Some(0), None, "", ""));
        assert_eq!(row(&none), ("aborted", true, Some(FaultNext::Queued)));
        assert!(matches!(none.failure, Some(GateFailure::Aborted { .. })));
        let two = format!("{}\n{}", verdict("accepted"), verdict("rejected"));
        assert_eq!(
            row(&judge(&stored(Some(0), Some(&two), "", ""))).0,
            "aborted"
        );
    }

    #[test]
    fn exits_2_to_5_are_the_nodes_aborts_its_base_or_its_room() {
        let inputs = job_inputs();
        let judge = |stored: &Stored| judge_stored(stored, &inputs);

        // Exit 2: not a gate.sh status.
        assert_eq!(
            row(&judge(&stored(Some(2), None, "", "boom\n"))),
            ("aborted", true, Some(FaultNext::Queued))
        );
        // Exit 3: setup refused; struck, excluded (by the fault), local.
        assert_eq!(
            row(&judge(&stored(Some(3), None, "", "no bwrap\n"))),
            ("aborted", true, Some(FaultNext::FallbackLocal))
        );
        // Exit 4 with the gate's pair, and without.
        let pair = "| check-x.sh exited 1, then 0 on the base: a harness error, not a verdict; \
                    the gate aborts\n| stage gate aborted 12ms base: check-x.sh again \
                    (unsolved needs two runs that agree)\n";
        let disagrees = judge(&stored(Some(4), None, pair, ""));
        assert_eq!(
            row(&disagrees),
            ("base_disagrees", true, Some(FaultNext::Queued))
        );
        assert!(matches!(
            disagrees.failure,
            Some(GateFailure::BaseDisagrees { .. })
        ));
        assert_eq!(
            row(&judge(&stored(Some(4), None, "| nothing\n", ""))),
            ("aborted", true, Some(FaultNext::Queued))
        );

        // Exit 5: the node's tmpfs (a strike), a slot wait (none).
        let disk =
            r#"{"v":1,"no_room":true,"free_kb":10,"min_gb":8,"tmpdir":"/data01/spawn-node/w/0/t"}"#;
        let disk = judge(&stored(Some(5), Some(disk), "", ""));
        assert_eq!(row(&disk), ("no_room", true, Some(FaultNext::Queued)));
        match &disk.failure {
            Some(GateFailure::NoRoom {
                short: Shortfall::Disk {
                    tmpdir, free_kb, ..
                },
                ..
            }) => {
                // The node's own measure, never this host's.
                assert_eq!(tmpdir, "/data01/spawn-node/w/0/t");
                assert_eq!(*free_kb, 10);
            }
            other => panic!("{other:?}"),
        }
        let slot =
            r#"{"v":1,"no_room":true,"check":"host scenario slot","waited_ms":5000,"budget":32}"#;
        assert_eq!(
            row(&judge(&stored(Some(5), Some(slot), "", ""))),
            ("no_room_slot", false, Some(FaultNext::Queued))
        );
    }

    #[test]
    fn exit_6_is_routed_by_the_fact_the_node_wrote() {
        let inputs = job_inputs();
        let judge = |stored: &Stored| judge_stored(stored, &inputs);

        // Exit 6: where the host fault was, a red main, a scenario the node
        // cannot judge, a validator's defect, no fact.
        let sandbox = r#"{"v":1,"host_fault":true,"scenario":"check-a.sh","on":"sandbox","runs":"","reason":"r","evidence":"sandbox_never_started","tree":"candidate"}"#;
        assert_eq!(
            row(&judge(&stored(Some(6), Some(sandbox), "", ""))),
            ("host_fault", true, Some(FaultNext::Queued))
        );
        let server = r#"{"v":1,"host_fault":true,"scenario":"check-a.sh","on":"test server","runs":"","reason":"r","evidence":"test_server_never_started","tree":"gate"}"#;
        assert_eq!(
            row(&judge(&stored(Some(6), Some(server), "", ""))),
            ("host_fault", true, Some(FaultNext::Queued))
        );
        let base = r#"{"v":1,"host_fault":true,"scenario":"check-a.sh","on":"base","runs":"2","reason":"r"}"#;
        assert_eq!(
            row(&judge(&stored(Some(6), Some(base), "", ""))),
            ("host_fault", true, Some(FaultNext::FallbackLocal))
        );
        let both = r#"{"v":1,"host_fault":true,"scenario":"check-a.sh","on":"candidate and base","runs":"1, 1","reason":"r"}"#;
        assert_eq!(
            row(&judge(&stored(Some(6), Some(both), "", ""))),
            ("host_fault", true, Some(FaultNext::FallbackLocal))
        );
        let defect = r#"{"v":1,"host_fault":true,"scenario":"check-a.sh","on":"candidate and base","runs":"1, 1","reason":"r","evidence":"validator_defect","validator_defects":["check-a.sh"]}"#;
        assert_eq!(
            row(&judge(&stored(Some(6), Some(defect), "", ""))),
            ("validator_defect", true, Some(FaultNext::FallbackLocal))
        );
        let red = r#"{"v":1,"host_fault":true,"on":"main","scenario":"check-tests.sh","runs":"1, 1","failures":[{"test":"a::b","message":"m"}]}"#;
        let red = judge(&stored(Some(6), Some(red), "", ""));
        assert_eq!(
            row(&red),
            ("main_red", false, Some(FaultNext::FallbackLocal))
        );
        assert!(matches!(red.failure, Some(GateFailure::MainRed { .. })));
        let cannot =
            r#"{"v":1,"cannot_judge":true,"scenario":"t029.sh","reason":"no user scopes"}"#;
        let cannot = judge(&stored(Some(6), Some(cannot), "", ""));
        assert_eq!(
            row(&cannot),
            ("cannot_judge", false, Some(FaultNext::FallbackLocal))
        );
        assert!(matches!(
            cannot.failure,
            Some(GateFailure::CannotJudge { .. })
        ));
        assert_eq!(
            row(&judge(&stored(Some(6), None, "", ""))),
            ("aborted", true, Some(FaultNext::FallbackLocal))
        );
    }

    #[test]
    fn a_skew_a_signal_a_timeout_a_wrapper_error_and_a_self_fence() {
        let inputs = job_inputs();
        let judge = |stored: &Stored| judge_stored(stored, &inputs);

        // A fact of another version: a skew, not a fault.
        for exit in [0, 5, 6] {
            let future = r#"{"v":2,"verdict":"accepted"}"#;
            let skew = judge(&stored(Some(exit), Some(future), "", ""));
            assert_eq!(
                row(&skew),
                ("unread_version", false, Some(FaultNext::FallbackLocal)),
                "{exit}"
            );
            assert!(skew.verdict.is_none());
        }

        // A signal: as a status 128+N, or reported as a signal.
        assert_eq!(
            row(&judge(&stored(Some(137), None, "", ""))),
            ("signal", true, Some(FaultNext::Queued))
        );
        let mut killed = stored(None, None, "", "");
        killed.meta.signal = Some(Signal::Number(9));
        let killed = judge(&killed);
        assert_eq!(row(&killed), ("signal", true, Some(FaultNext::Queued)));
        assert!(killed.reason.contains("signal 9"));
        // Past its wall clock; never started; fenced itself.
        let mut late = stored(None, None, "", "");
        late.meta.timed_out = true;
        assert_eq!(
            row(&judge(&late)),
            ("timed_out", true, Some(FaultNext::FallbackLocal))
        );
        let mut never = stored(None, None, "", "");
        never.meta.wrapper_error = Some("digest_mismatch".into());
        let never = judge(&never);
        assert_eq!(
            row(&never),
            ("wrapper_error", true, Some(FaultNext::Queued))
        );
        assert!(never.reason.contains("digest_mismatch"));
        let mut fenced = stored(Some(0), Some(&verdict("accepted")), "", "");
        fenced.meta.self_fenced = true;
        assert_eq!(row(&judge(&fenced)), ("self_fenced", false, None));
        // A status no process exits with: the node's fault.
        assert_eq!(
            row(&judge(&stored(Some(300), None, "", ""))).0,
            "wrapper_error"
        );
    }

    /// NB9: a node's exit 5 without its fact is an abort of the node's,
    /// never a `no_room` measured on this host's disk (which `judge_in`
    /// does for a local gate), even with a no-room line in its stdout.
    #[test]
    fn a_remote_exit_5_is_never_measured_on_this_host() {
        let inputs = job_inputs();
        let judged = judge_stored(
            &stored(
                Some(5),
                None,
                "| x\n{\"v\":1,\"no_room\":true,\"free_kb\":1,\"min_gb\":8,\"tmpdir\":\"/t\"}\n",
                "",
            ),
            &inputs,
        );
        assert_eq!(
            row(&judged),
            ("aborted", true, Some(FaultNext::FallbackLocal))
        );
        match &judged.failure {
            Some(GateFailure::Aborted { reason, log }) => {
                assert!(reason.contains("exit status: 5"), "{reason}");
                assert!(!log.contains("integrate: "), "{log}");
                assert!(!log.contains("measured"), "{log}");
            }
            other => panic!("not an abort: {other:?}"),
        }
    }

    #[test]
    fn a_shadow_is_never_judged_locally_and_its_row_is_kept() {
        for next in [FaultNext::FallbackLocal, FaultNext::DeadLetter] {
            assert_eq!(next_for(RemoteJobKind::GateShadow, next), FaultNext::Keep);
            assert_eq!(next_for(RemoteJobKind::Gate, next), next);
        }
        assert_eq!(
            next_for(RemoteJobKind::GateShadow, FaultNext::Queued),
            FaultNext::Queued
        );
    }

    /// Write a node's result where the gateway does.
    pub(in crate::integrate) fn store_result(results: &Path, meta: &ResultMeta, log: &[u8]) {
        let dir = results.join(format!("{}.{}", meta.job_id, meta.lease_epoch));
        std::fs::create_dir_all(&dir).unwrap();
        let mut line = meta.to_bytes();
        line.push(b'\n');
        std::fs::write(dir.join("meta.json"), line).unwrap();
        std::fs::write(dir.join("log"), log).unwrap();
    }

    #[test]
    fn a_stored_result_is_read_for_its_job_and_epoch_and_split_into_its_streams() {
        let dir = Scratch::new("stored");
        let job = "gate-0123456789ab-k3x9q2ma";
        let (m, log) = meta(
            job,
            3,
            Some(1),
            None,
            "| out\n",
            "err one\nerr two\n",
            Some(&job_inputs()),
        );
        store_result(&dir.0, &m, &log);
        let read = read_stored(&dir.0, job, 3).unwrap();
        let run = run_of(&read).unwrap();
        assert_eq!(run.status.code(), Some(1));
        assert_eq!(run.stdout, "| out\n");
        assert_eq!(run.stderr, "err one\nerr two\n");
        match gate::decide(&run, None).unwrap_err() {
            GateFailure::Aborted { log, .. } => {
                assert_eq!(log, "| out\n! err one\n! err two\n");
            }
            other => panic!("{other:?}"),
        }
        // Another epoch, another job, a log that is not the one it binds.
        assert!(read_stored(&dir.0, job, 2).is_err());
        let other = dir.0.join("gate-other-00000.3");
        std::fs::create_dir_all(&other).unwrap();
        let mine = dir.0.join(format!("{job}.3"));
        std::fs::copy(mine.join("meta.json"), other.join("meta.json")).unwrap();
        std::fs::copy(mine.join("log"), other.join("log")).unwrap();
        assert!(
            read_stored(&dir.0, "gate-other-00000", 3)
                .unwrap_err()
                .contains("is for")
        );
        std::fs::write(mine.join("log"), "changed").unwrap();
        assert!(read_stored(&dir.0, job, 3).unwrap_err().contains("log"));
    }

    pub(in crate::integrate) fn git(dir: &Path, args: &[&str]) -> String {
        let output = spawn_host::test_git_command()
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    /// A bare repository with a base and a candidate on it: `(repo, base,
    /// candidate)`.
    pub(in crate::integrate) fn repository(dir: &Path) -> (PathBuf, String, String) {
        let seed = dir.join("seed");
        std::fs::create_dir_all(&seed).unwrap();
        git(&seed, &["init", "-q", "--initial-branch=main"]);
        std::fs::write(seed.join("a"), "base\n").unwrap();
        git(&seed, &["add", "a"]);
        git(&seed, &["commit", "-q", "-m", "base"]);
        let base = git(&seed, &["rev-parse", "HEAD"]);
        std::fs::write(seed.join("b"), "candidate\n").unwrap();
        git(&seed, &["add", "b"]);
        git(&seed, &["commit", "-q", "-m", "candidate"]);
        let candidate = git(&seed, &["rev-parse", "HEAD"]);
        let repo = dir.join("source.git");
        let output = spawn_host::test_git_command()
            .args(["clone", "-q", "--bare"])
            .arg(&seed)
            .arg(&repo)
            .output()
            .unwrap();
        assert!(output.status.success());
        (repo, base, candidate)
    }

    #[test]
    fn bundles_ship_the_delta_on_its_base_and_the_baseline_once_per_base() {
        let dir = Scratch::new("bundles");
        let (repo, base, candidate) = repository(&dir.0);
        let artifacts = Artifacts::new(dir.0.join("artifacts"));
        let delta = artifacts
            .delta_bundle(&repo, &base, &candidate, &|| false)
            .unwrap();
        let path = artifacts.path_of(&delta.digest);
        assert!(path.starts_with(dir.0.join("artifacts/sha256")));
        assert_eq!(std::fs::metadata(&path).unwrap().len(), delta.size);
        spawn_cas::verify_reader(&mut std::fs::read(&path).unwrap().as_slice(), &delta.digest)
            .unwrap();
        // Its prerequisite is the base; its one head the candidate.
        let text = String::from_utf8_lossy(&std::fs::read(&path).unwrap()).into_owned();
        assert!(text.contains(&format!("-{base}")));
        assert!(text.contains(&format!("{candidate} refs/gate/candidate")));
        // A mirror that fetched the baseline takes it.
        let baseline = artifacts.baseline_bundle(&repo, &base, &|| false).unwrap();
        let mirror = dir.0.join("mirror.git");
        std::fs::create_dir_all(&mirror).unwrap();
        git(&mirror, &["init", "-q", "--bare"]);
        let whole = artifacts.path_of(&baseline.digest);
        git(
            &mirror,
            &[
                "fetch",
                "-q",
                &whole.to_string_lossy(),
                "refs/gate/base:refs/b",
            ],
        );
        assert_eq!(git(&mirror, &["rev-parse", "refs/b"]), base);
        let bundle = path.to_string_lossy().to_string();
        git(&mirror, &["bundle", "verify", "-q", &bundle]);
        git(
            &mirror,
            &["fetch", "-q", &bundle, "refs/gate/candidate:refs/c"],
        );
        assert_eq!(git(&mirror, &["rev-parse", "refs/c"]), candidate);
        // Cached per base: the same artifact, not made again.
        std::fs::remove_dir_all(dir.0.join("artifacts/.tmp")).unwrap();
        assert_eq!(
            artifacts.baseline_bundle(&repo, &base, &|| false).unwrap(),
            baseline
        );
        assert!(!dir.0.join("artifacts/.tmp").exists());
        // No delta when there is nothing past the base.
        assert!(
            artifacts
                .delta_bundle(&repo, &base, &base, &|| false)
                .is_err()
        );
    }

    /// A controller: scripts, a scenario set and a web lockfile.
    pub(in crate::integrate) fn controller(dir: &Path) -> PathBuf {
        let ctl = dir.join("ctl");
        std::fs::create_dir_all(ctl.join("scripts/rsi")).unwrap();
        std::fs::create_dir_all(ctl.join("rsi/scenarios/sub")).unwrap();
        std::fs::create_dir_all(ctl.join("web")).unwrap();
        std::fs::write(ctl.join("scripts/rsi/gate.sh"), "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::write(ctl.join("rsi/scenarios/check-ok.sh"), "exit 0\n").unwrap();
        std::fs::write(ctl.join("rsi/scenarios/sub/001.sh"), "exit 0\n").unwrap();
        std::fs::write(
            ctl.join("web/package-lock.json"),
            "{\"lockfileVersion\":3}\n",
        )
        .unwrap();
        std::fs::write(ctl.join("web/package.json"), "{}\n").unwrap();
        std::fs::write(
            ctl.join("rust-toolchain.toml"),
            "[toolchain]\nchannel = \"1.95.0\"\n",
        )
        .unwrap();
        std::fs::write(ctl.join(".controller"), format!("{CONTROLLER}\n")).unwrap();
        ctl
    }

    /// Plant a minimal header-valid, executable synthetic legacy gate slot
    /// (`bin/spawn-gate`, a 64-byte Linux x86_64 ELF header plus a marker
    /// suffix) into a tree built by [`controller`].
    ///
    /// Since PR #559 made [`super::verify_controller_gate_inputs`] fail closed
    /// on a controller that carries no readable `bin/spawn-gate*` slot, the
    /// broad pack/primary fixtures that exercise packing, keying and remote
    /// placement (but never execute the fake gate) must plant a slot exactly
    /// as [`cr2_plant_complete_controller`] does for its CR2 set. The slot
    /// aggregates to `gate_requires = {os: linux, arch: x86_64}`, so
    /// simulated nodes must hold those platform keys (see
    /// `remote_primary_tests::holds`). Tests that specifically exercise the
    /// missing-gate failure keep the bare [`controller`] tree and assert the
    /// pack error instead of calling this.
    pub(in crate::integrate) fn plant_synthetic_gate_slot(ctl: &Path) {
        use std::os::unix::fs::PermissionsExt as _;
        let bin = ctl.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let mut bytes = elf_header(EM_X86_64, ELFCLASS64, ELFDATA2LSB);
        bytes.extend_from_slice(b"-a4-synthetic-legacy-gate-slot\n");
        let path = bin.join("spawn-gate");
        std::fs::write(&path, bytes).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn tar_list(path: &Path) -> Vec<String> {
        let output = Command::new("tar")
            .args(["--numeric-owner", "-tvf"])
            .arg(path)
            .output()
            .unwrap();
        assert!(output.status.success());
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn names(listing: &[String]) -> Vec<String> {
        listing
            .iter()
            .map(|line| line.split_whitespace().last().unwrap().to_string())
            .collect()
    }

    #[test]
    fn the_controller_pack_is_deterministic_and_holds_only_what_the_gate_needs() {
        let dir = Scratch::new("pack");
        let ctl = controller(&dir.0);
        // #559 fail-closed packing requires a readable gate slot; this test
        // checks the deterministic archive shape, so plant the synthetic
        // x86_64 slot a real controller generation carries.
        plant_synthetic_gate_slot(&ctl);
        let artifacts = Artifacts::new(dir.0.join("artifacts"));
        let scenarios = ctl.join("rsi/scenarios");
        let at = Path::new("rsi/scenarios");
        let first = artifacts
            .controller_pack(&ctl, &scenarios, at, None, &|| false)
            .unwrap()
            .published;
        // Touched files, a later time: the same bytes.
        std::thread::sleep(Duration::from_millis(1100));
        for file in ["scripts/rsi/gate.sh", "rsi/scenarios/check-ok.sh"] {
            let text = std::fs::read(ctl.join(file)).unwrap();
            std::fs::write(ctl.join(file), text).unwrap();
        }
        let second = artifacts
            .controller_pack(&ctl, &scenarios, at, None, &|| false)
            .unwrap()
            .published;
        assert_eq!(first, second);
        let listing = tar_list(&artifacts.path_of(&first.digest));
        assert_eq!(
            names(&listing),
            [
                "bin/spawn-gate",
                "rsi/scenarios/",
                "rsi/scenarios/check-ok.sh",
                "rsi/scenarios/sub/",
                "rsi/scenarios/sub/001.sh",
                "scripts/",
                "scripts/rsi/",
                "scripts/rsi/gate.sh",
                "web/package-lock.json",
            ]
        );
        for line in &listing {
            assert!(line.contains(" 0/0 "), "{line}");
            assert!(line.contains("1970-01-01"), "{line}");
        }
        // Deterministic gzip-compressed pax tar archive.
        let bytes = std::fs::read(artifacts.path_of(&first.digest)).unwrap();
        assert_eq!(&bytes[..2], &[0x1f, 0x8b], "expected gzip magic");
        assert_eq!(&bytes[4..8], &[0, 0, 0, 0], "gzip -n must zero mtime");
        let gunzip = Command::new("gzip")
            .args(["-dc"])
            .arg(artifacts.path_of(&first.digest))
            .output()
            .unwrap();
        assert!(gunzip.status.success());
        assert_eq!(&gunzip.stdout[257..263], b"ustar\0");
        // A snapshot elsewhere, packed under the controller's place.
        let snapshot = dir.0.join("snapshot");
        let copied = Command::new("cp")
            .arg("-R")
            .arg(&scenarios)
            .arg(&snapshot)
            .status()
            .unwrap();
        assert!(copied.success());
        let from_snapshot = artifacts
            .controller_pack(&ctl, &snapshot, at, None, &|| false)
            .unwrap()
            .published;
        assert_eq!(from_snapshot, first);
        // Another set, another pack; a key caches it.
        std::fs::write(snapshot.join("check-new.sh"), "exit 0\n").unwrap();
        let keyed = artifacts
            .controller_pack(&ctl, &snapshot, at, Some("k1"), &|| false)
            .unwrap()
            .published;
        assert_ne!(keyed, first);
        assert_eq!(
            artifacts
                .controller_pack(&ctl, &scenarios, at, Some("k1"), &|| false)
                .unwrap()
                .published,
            keyed
        );
        assert!(
            artifacts
                .controller_pack(&ctl, &scenarios, Path::new("../x"), None, &|| false)
                .is_err()
        );
        assert!(
            artifacts
                .controller_pack(&ctl, &scenarios, Path::new("/abs"), None, &|| false)
                .is_err()
        );
        assert_eq!(toolchain_channel(&ctl).unwrap().as_deref(), Some("1.95.0"));
        assert_eq!(web_lock(&ctl).unwrap().unwrap().len(), 64);
        assert_eq!(web_lock(&dir.0), Ok(None));
    }

    /// Pack `ctl` keyed as `Primary::publish` keys it; the key and what was
    /// served.
    fn keyed_pack(artifacts: &Artifacts, ctl: &Path, at: &Path) -> (String, Published) {
        let scenarios = ctl.join("rsi/scenarios");
        let digest = super::super::inputs::scenarios_sha256(&scenarios).unwrap();
        let key = controller_pack_key(ctl, CONTROLLER, &scenarios, at, &digest).unwrap();
        let published = artifacts
            .controller_pack(ctl, &scenarios, at, Some(&key), &|| false)
            .unwrap()
            .published;
        (key, published)
    }

    /// A candidate's controller tree is read from the tree itself: a
    /// `web/package-lock.json` that is a symlink, one under a `web/` that is
    /// a symlink, and a `rust-toolchain.toml` that is a symlink, each
    /// pointing out of the controller, are errors, and so is a `scripts/`
    /// that is a symlink or a lockfile that is no regular file; nothing
    /// outside is hashed into a key, packed, or copied into the artifact
    /// store.
    #[test]
    fn a_controller_entry_that_is_a_symlink_is_refused_never_followed() {
        let dir = Scratch::new("ctl-links");
        let outside = dir.0.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let secret = b"{\"outside\":true}\n";
        std::fs::write(outside.join("package-lock.json"), secret).unwrap();
        std::fs::write(
            outside.join("rust-toolchain.toml"),
            "[toolchain]\nchannel = \"9.9.9\"\n",
        )
        .unwrap();
        let (outside_hex, _) = hash_reader(&mut &secret[..]).unwrap();
        let outside_digest = Digest::parse(&format!("sha256:{outside_hex}")).unwrap();
        let artifacts = Artifacts::new(dir.0.join("artifacts"));
        let at = Path::new("rsi/scenarios");
        let refused = |ctl: &Path, what: &str| {
            let scenarios = ctl.join("rsi/scenarios");
            let error = web_lock(ctl).expect_err(what);
            assert!(error.contains("symbolic link"), "{what}: {error}");
            assert!(open_web_lock(ctl).is_err(), "{what}: open_web_lock");
            assert!(
                open_regular_within(ctl, &WEB_LOCKS[0].1).is_err(),
                "{what}: the package-lock candidate"
            );
            assert!(
                controller_pack_key(ctl, CONTROLLER, &scenarios, at, "d").is_err(),
                "{what}: no key"
            );
            assert!(
                artifacts
                    .controller_pack(ctl, &scenarios, at, None, &|| false)
                    .is_err(),
                "{what}: no pack"
            );
        };

        let ctl = controller(&dir.0.join("lockfile"));
        std::fs::remove_file(ctl.join("web/package-lock.json")).unwrap();
        std::os::unix::fs::symlink(
            outside.join("package-lock.json"),
            ctl.join("web/package-lock.json"),
        )
        .unwrap();
        refused(&ctl, "a symlinked lockfile");

        let ctl = controller(&dir.0.join("web-dir"));
        std::fs::remove_dir_all(ctl.join("web")).unwrap();
        std::os::unix::fs::symlink(&outside, ctl.join("web")).unwrap();
        refused(&ctl, "a symlinked web/");

        let ctl = controller(&dir.0.join("toolchain"));
        std::fs::remove_file(ctl.join("rust-toolchain.toml")).unwrap();
        std::os::unix::fs::symlink(
            outside.join("rust-toolchain.toml"),
            ctl.join("rust-toolchain.toml"),
        )
        .unwrap();
        let error = toolchain_channel(&ctl).expect_err("a symlinked toolchain");
        assert!(error.contains("symbolic link"), "{error}");

        let ctl = controller(&dir.0.join("scripts"));
        std::fs::remove_dir_all(ctl.join("scripts")).unwrap();
        std::os::unix::fs::symlink(&outside, ctl.join("scripts")).unwrap();
        let scenarios = ctl.join("rsi/scenarios");
        assert!(controller_pack_key(&ctl, CONTROLLER, &scenarios, at, "d").is_err());
        assert!(
            artifacts
                .controller_pack(&ctl, &scenarios, at, None, &|| false)
                .is_err()
        );

        let ctl = controller(&dir.0.join("lock-dir"));
        std::fs::remove_file(ctl.join("web/package-lock.json")).unwrap();
        std::fs::create_dir(ctl.join("web/package-lock.json")).unwrap();
        assert!(
            open_regular_within(&ctl, &WEB_LOCKS[0].1)
                .is_err_and(|error| error.contains("not a regular file"))
        );
        assert!(
            open_web_lock(&ctl)
                .expect_err("a directory at the package-lock path must fail closed")
                .contains("not a regular file")
        );

        assert!(
            !artifacts.path_of(&outside_digest).exists(),
            "nothing from outside the controller published"
        );
    }

    /// `web/pnpm-lock.yaml` is a first-class controller web lockfile: with
    /// no `package-lock.json`, [`web_lock`] reports its SHA-256, the
    /// `controller_pack` tar carries it at its real path with its bytes, and
    /// [`controller_pack_key`] invalidates on edit, removal or a format swap
    /// (the relative path is hashed even when bytes/mode/size match). When
    /// both lockfiles exist, `package-lock.json` wins in the same precedence
    /// order as `spawn-node/mirror/controller.go` `detectWebLock`.
    #[test]
    fn the_web_lock_detects_pnpm_packs_it_keys_it_and_package_lock_wins() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = Scratch::new("web-pnpm-lock");
        let ctl = controller(&dir.0);
        plant_synthetic_gate_slot(&ctl);
        let scenarios = ctl.join("rsi/scenarios");
        let at = Path::new("rsi/scenarios");
        let scenarios_digest = super::super::inputs::scenarios_sha256(&scenarios).unwrap();
        let artifacts = Artifacts::new(dir.0.join("artifacts"));

        // The fixture ships web/package-lock.json; replace it with a
        // pnpm lockfile only, with a fixed mode so the swap comparison is
        // about the path record alone.
        let pnpm_bytes = b"lockfileVersion: '9.0'\nimporters:\n  .:\n    dependencies:\n      react:\n        specifier: 18.3.1\n        version: 18.3.1\n";
        let pnpm_path = ctl.join("web/pnpm-lock.yaml");
        std::fs::remove_file(ctl.join("web/package-lock.json")).unwrap();
        std::fs::write(&pnpm_path, pnpm_bytes).unwrap();
        std::fs::set_permissions(&pnpm_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let (pnpm_hex, pnpm_size) = hash_reader(&mut &pnpm_bytes[..]).unwrap();
        assert_eq!(pnpm_hex.len(), 64);
        assert_eq!(pnpm_size, pnpm_bytes.len() as u64);

        // Detection reports the pnpm digest and its relative label.
        assert_eq!(web_lock(&ctl).unwrap().as_deref(), Some(pnpm_hex.as_str()));
        assert_eq!(
            open_web_lock(&ctl).unwrap().map(|(rel, _)| rel),
            Some("web/pnpm-lock.yaml")
        );

        // The pack carries the pnpm lock at its real path with the exact
        // bytes and never invents the absent package-lock.
        let pack = artifacts
            .controller_pack(&ctl, &scenarios, at, None, &|| false)
            .unwrap()
            .published;
        let listing = tar_list(&artifacts.path_of(&pack.digest));
        let packed = names(&listing);
        assert!(
            packed.contains(&"web/pnpm-lock.yaml".to_string()),
            "the pnpm lock is packed: {listing:?}"
        );
        assert!(
            !packed.contains(&"web/package-lock.json".to_string()),
            "the absent package-lock is not packed: {listing:?}"
        );
        let extracted = Command::new("tar")
            .args(["-xOf"])
            .arg(artifacts.path_of(&pack.digest))
            .arg("web/pnpm-lock.yaml")
            .output()
            .unwrap();
        assert!(extracted.status.success());
        assert_eq!(extracted.stdout, pnpm_bytes);

        // The key covers the pnpm record and is deterministic.
        let key_pnpm =
            controller_pack_key(&ctl, CONTROLLER, &scenarios, at, &scenarios_digest).unwrap();
        assert_eq!(key_pnpm.len(), 64);
        assert_eq!(
            controller_pack_key(&ctl, CONTROLLER, &scenarios, at, &scenarios_digest).unwrap(),
            key_pnpm
        );

        // Editing the pnpm lock invalidates the key.
        let edited = b"lockfileVersion: '9.0'\nimporters: {}\n";
        std::fs::write(&pnpm_path, edited).unwrap();
        let key_edited =
            controller_pack_key(&ctl, CONTROLLER, &scenarios, at, &scenarios_digest).unwrap();
        assert_ne!(key_edited, key_pnpm);

        // Removing the pnpm lock moves the web record to absent.
        std::fs::remove_file(&pnpm_path).unwrap();
        let key_absent =
            controller_pack_key(&ctl, CONTROLLER, &scenarios, at, &scenarios_digest).unwrap();
        assert_ne!(key_absent, key_edited);
        assert_ne!(key_absent, key_pnpm);
        assert_eq!(web_lock(&ctl).unwrap(), None);

        // Swapping the pnpm lock for a package-lock with the SAME bytes,
        // mode and size changes the key anyway: the relative path is hashed.
        let package_path = ctl.join("web/package-lock.json");
        std::fs::write(&package_path, pnpm_bytes).unwrap();
        std::fs::set_permissions(&package_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let key_swap =
            controller_pack_key(&ctl, CONTROLLER, &scenarios, at, &scenarios_digest).unwrap();
        assert_ne!(
            key_swap, key_pnpm,
            "the lockfile format swap must invalidate the key"
        );
        assert_eq!(web_lock(&ctl).unwrap().as_deref(), Some(pnpm_hex.as_str()));
        assert_eq!(
            open_web_lock(&ctl).unwrap().map(|(rel, _)| rel),
            Some("web/package-lock.json")
        );
        let swapped_pack = artifacts
            .controller_pack(&ctl, &scenarios, at, None, &|| false)
            .unwrap()
            .published;
        let swapped_names = names(&tar_list(&artifacts.path_of(&swapped_pack.digest)));
        assert!(swapped_names.contains(&"web/package-lock.json".to_string()));
        assert!(!swapped_names.contains(&"web/pnpm-lock.yaml".to_string()));

        // Precedence: with both lockfiles present, package-lock.json wins
        // (its digest is reported and packed); the pnpm candidate is not
        // opened for the key or pack, so the key is unchanged by adding it.
        std::fs::write(&pnpm_path, b"lockfileVersion: '9.0'\nother: true\n").unwrap();
        let key_both =
            controller_pack_key(&ctl, CONTROLLER, &scenarios, at, &scenarios_digest).unwrap();
        assert_eq!(
            key_both, key_swap,
            "the precedence winner alone keys the pack"
        );
        assert_eq!(web_lock(&ctl).unwrap().as_deref(), Some(pnpm_hex.as_str()));
        let both_pack = artifacts
            .controller_pack(&ctl, &scenarios, at, None, &|| false)
            .unwrap()
            .published;
        let both_names = names(&tar_list(&artifacts.path_of(&both_pack.digest)));
        assert!(both_names.contains(&"web/package-lock.json".to_string()));
        assert!(
            !both_names.contains(&"web/pnpm-lock.yaml".to_string()),
            "only the precedence winner is packed: {both_names:?}"
        );
    }

    /// The pnpm lock path is held to the same no-follow, fail-closed boundary
    /// as package-lock: a symlinked `web/pnpm-lock.yaml`, a symlinked `web/`
    /// and a directory at `web/pnpm-lock.yaml` all error from
    /// [`open_web_lock`], [`web_lock`], the pack key and the pack, and the
    /// bytes outside the controller are never published.
    #[test]
    fn a_pnpm_web_lock_symlink_or_directory_is_refused_never_followed() {
        let dir = Scratch::new("web-pnpm-links");
        let outside = dir.0.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let secret = b"{\"lockfileVersion\":\"9\",\"outside\":true}\n";
        std::fs::write(outside.join("pnpm-lock.yaml"), secret).unwrap();
        let (outside_hex, _) = hash_reader(&mut &secret[..]).unwrap();
        let outside_digest = Digest::parse(&format!("sha256:{outside_hex}")).unwrap();
        let artifacts = Artifacts::new(dir.0.join("artifacts"));
        let at = Path::new("rsi/scenarios");

        // A symlinked web/pnpm-lock.yaml, with no package-lock candidate.
        let ctl = controller(&dir.0.join("pnpm-link"));
        std::fs::remove_file(ctl.join("web/package-lock.json")).unwrap();
        std::os::unix::fs::symlink(
            outside.join("pnpm-lock.yaml"),
            ctl.join("web/pnpm-lock.yaml"),
        )
        .unwrap();
        let error = open_web_lock(&ctl).expect_err("a symlinked pnpm lock must fail closed");
        assert!(error.contains("symbolic link"), "{error}");
        assert!(web_lock(&ctl).is_err());
        let scenarios = ctl.join("rsi/scenarios");
        assert!(
            controller_pack_key(&ctl, CONTROLLER, &scenarios, at, "d").is_err(),
            "a symlinked pnpm lock must fail the key"
        );
        assert!(
            artifacts
                .controller_pack(&ctl, &scenarios, at, None, &|| false)
                .is_err(),
            "a symlinked pnpm lock must fail the pack"
        );

        // A symlinked web/ directory: the first candidate's parent link.
        let ctl = controller(&dir.0.join("web-link"));
        std::fs::remove_dir_all(ctl.join("web")).unwrap();
        std::os::unix::fs::symlink(&outside, ctl.join("web")).unwrap();
        let error = open_web_lock(&ctl).expect_err("a symlinked web/ must fail closed");
        assert!(error.contains("symbolic link"), "{error}");
        assert!(web_lock(&ctl).is_err());
        let scenarios = ctl.join("rsi/scenarios");
        assert!(controller_pack_key(&ctl, CONTROLLER, &scenarios, at, "d").is_err());
        assert!(
            artifacts
                .controller_pack(&ctl, &scenarios, at, None, &|| false)
                .is_err()
        );

        // A directory (not a regular file) at web/pnpm-lock.yaml.
        let ctl = controller(&dir.0.join("pnpm-dir"));
        std::fs::remove_file(ctl.join("web/package-lock.json")).unwrap();
        std::fs::create_dir(ctl.join("web/pnpm-lock.yaml")).unwrap();
        let error = open_web_lock(&ctl).expect_err("a directory at the pnpm path must fail");
        assert!(error.contains("not a regular file"), "{error}");
        assert!(web_lock(&ctl).is_err());
        let scenarios = ctl.join("rsi/scenarios");
        assert!(controller_pack_key(&ctl, CONTROLLER, &scenarios, at, "d").is_err());
        assert!(
            artifacts
                .controller_pack(&ctl, &scenarios, at, None, &|| false)
                .is_err()
        );

        assert!(
            !artifacts.path_of(&outside_digest).exists(),
            "nothing from outside the controller published"
        );
    }

    #[test]
    fn the_controller_pack_key_covers_scripts_modes_links_the_web_lock_and_the_scenarios_place() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = Scratch::new("pack-key");
        let ctl = controller(&dir.0);
        plant_synthetic_gate_slot(&ctl);
        let artifacts = Artifacts::new(dir.0.join("artifacts"));
        let at = Path::new("rsi/scenarios");
        let chmod = |file: &str, mode: u32| {
            std::fs::set_permissions(ctl.join(file), std::fs::Permissions::from_mode(mode))
                .unwrap();
        };
        chmod("scripts/rsi/gate.sh", 0o644);
        chmod("rsi/scenarios/check-ok.sh", 0o644);
        chmod("web/package-lock.json", 0o644);
        std::os::unix::fs::symlink("gate.sh", ctl.join("scripts/rsi/link")).unwrap();
        // The same inputs: the same key, a cache hit (the cache entry is
        // what serves it: a planted entry is returned as is).
        let (key, first) = keyed_pack(&artifacts, &ctl, at);
        assert_eq!(key.len(), 64);
        let (again, hit) = keyed_pack(&artifacts, &ctl, at);
        assert_eq!((&again, &hit), (&key, &first));
        let entry = artifacts.cache_path("controller", &key);
        assert!(entry.is_file());
        let mut seen = vec![key.clone()];
        let mut last = first;
        // Each change: a new key and a fresh pack, never the stale one.
        let mut changed = |what: &str, at: &Path| {
            let (key, published) = keyed_pack(&artifacts, &ctl, at);
            assert!(!seen.contains(&key), "{what}: a key already seen");
            assert_ne!(published, last, "{what}: a stale pack");
            let fresh = artifacts
                .controller_pack(&ctl, &ctl.join("rsi/scenarios"), at, None, &|| false)
                .unwrap()
                .published;
            assert_eq!(published, fresh, "{what}: not what packing gives");
            seen.push(key);
            last = published;
        };
        std::fs::write(ctl.join("scripts/rsi/gate.sh"), "#!/bin/sh\nexit 1\n").unwrap();
        changed("gate.sh's contents", at);
        chmod("scripts/rsi/gate.sh", 0o755);
        changed("gate.sh's executable bit", at);
        std::fs::write(ctl.join("scripts/rsi/other.sh"), "exit 0\n").unwrap();
        std::fs::remove_file(ctl.join("scripts/rsi/link")).unwrap();
        std::os::unix::fs::symlink("other.sh", ctl.join("scripts/rsi/link")).unwrap();
        changed("a link's target (and a new script)", at);
        // Scenarios mode and symlink changes invalidate even when file contents stay the same.
        chmod("rsi/scenarios/check-ok.sh", 0o755);
        changed("scenario executable bit", at);
        std::os::unix::fs::symlink("check-ok.sh", ctl.join("rsi/scenarios/link")).unwrap();
        changed("scenario symlink added", at);
        std::fs::remove_file(ctl.join("rsi/scenarios/link")).unwrap();
        std::os::unix::fs::symlink("sub/001.sh", ctl.join("rsi/scenarios/link")).unwrap();
        changed("scenario symlink retargeted", at);
        // Web lockfile mode and contents changes invalidate.
        chmod("web/package-lock.json", 0o755);
        changed("the web lock's mode", at);
        std::fs::write(
            ctl.join("web/package-lock.json"),
            "{\"lockfileVersion\":2}\n",
        )
        .unwrap();
        changed("the web lock's contents", at);
        std::fs::remove_file(ctl.join("web/package-lock.json")).unwrap();
        changed("the web lock removed", at);
        std::fs::write(ctl.join("web/package-lock.json"), "{}\n").unwrap();
        changed("the web lock added", at);
        changed("the scenarios' place", Path::new("rsi/elsewhere"));
        // Excluded cargo lockfiles under scripts/ match `tar --exclude` and do not change the key.
        let before_skip = keyed_pack(&artifacts, &ctl, at).0;
        std::fs::write(ctl.join("scripts/.package-cache"), "lock").unwrap();
        assert_eq!(keyed_pack(&artifacts, &ctl, at).0, before_skip);

        // No scripts at all: a key of its own too.
        let bare = dir.0.join("bare");
        std::fs::create_dir_all(bare.join("rsi/scenarios")).unwrap();
        let bare_scenarios = bare.join("rsi/scenarios");
        std::fs::write(bare_scenarios.join("check-ok.sh"), "exit 0\n").unwrap();
        let ctl_scenarios = ctl.join("rsi/scenarios");
        let with = controller_pack_key(&ctl, CONTROLLER, &ctl_scenarios, at, "d").unwrap();
        let without = controller_pack_key(&bare, CONTROLLER, &bare_scenarios, at, "d").unwrap();
        assert_ne!(with, without);
        // Fields cannot run into each other.
        assert_ne!(
            controller_pack_key(&bare, "ab", &bare_scenarios, Path::new("c"), "d").unwrap(),
            controller_pack_key(&bare, "a", &bare_scenarios, Path::new("bc"), "d").unwrap()
        );
        // An entry that cannot be read: no key (packed uncached), not a
        // stale hit.
        let fifo = ctl.join("scripts/fifo");
        let made = Command::new("mkfifo").arg(&fifo).status().unwrap();
        assert!(made.success());
        assert!(controller_pack_key(&ctl, CONTROLLER, &ctl_scenarios, at, "d").is_err());
        std::fs::remove_file(&fifo).unwrap();
        if !nix_is_root() {
            chmod("scripts/rsi/gate.sh", 0o000);
            assert!(controller_pack_key(&ctl, CONTROLLER, &ctl_scenarios, at, "d").is_err());
            chmod("scripts/rsi/gate.sh", 0o644);
        }
    }

    /// Root reads files whatever their mode.
    fn nix_is_root() -> bool {
        Command::new("id")
            .arg("-u")
            .output()
            .is_ok_and(|output| String::from_utf8_lossy(&output.stdout).trim() == "0")
    }

    #[test]
    fn the_controller_pack_key_invalidates_when_scripts_modes_lockfile_or_path_change() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = Scratch::new("pack-key-invalidates");
        let ctl = controller(&dir.0);
        plant_synthetic_gate_slot(&ctl);
        let scenarios = ctl.join("rsi/scenarios");
        let at = Path::new("rsi/scenarios");
        let gate = ctl.join("scripts/rsi/gate.sh");
        std::fs::set_permissions(&gate, std::fs::Permissions::from_mode(0o644)).unwrap();
        let scenarios_digest = super::super::inputs::scenarios_sha256(&scenarios).unwrap();

        let key1 =
            controller_pack_key(&ctl, CONTROLLER, &scenarios, at, &scenarios_digest).expect("key1");
        assert_eq!(key1.len(), 64);
        assert_eq!(
            controller_pack_key(&ctl, CONTROLLER, &scenarios, at, &scenarios_digest).as_deref(),
            Ok(key1.as_str())
        );

        let artifacts = Artifacts::new(dir.0.join("artifacts"));
        let pack1 = artifacts
            .controller_pack(&ctl, &scenarios, at, Some(&key1), &|| false)
            .unwrap();
        let pack1_again = artifacts
            .controller_pack(&ctl, &scenarios, at, Some(&key1), &|| false)
            .unwrap();
        assert_eq!(pack1, pack1_again);

        // Editing scripts/rsi/gate.sh without touching .controller or scenarios changes the key and repacks.
        let v2_gate = "#!/bin/sh\necho gate-v2\nexit 0\n";
        std::fs::write(&gate, v2_gate).unwrap();
        let key2 =
            controller_pack_key(&ctl, CONTROLLER, &scenarios, at, &scenarios_digest).expect("key2");
        assert_ne!(key2, key1);
        let pack2 = artifacts
            .controller_pack(&ctl, &scenarios, at, Some(&key2), &|| false)
            .unwrap();
        assert_ne!(pack2, pack1);
        let extracted = Command::new("tar")
            .args(["-xOf"])
            .arg(artifacts.path_of(&pack2.published.digest))
            .arg("scripts/rsi/gate.sh")
            .output()
            .unwrap();
        assert!(extracted.status.success());
        assert_eq!(String::from_utf8_lossy(&extracted.stdout), v2_gate);

        // Changing script mode (e.g. chmod +x) invalidates the key.
        std::fs::set_permissions(&gate, std::fs::Permissions::from_mode(0o755)).unwrap();
        let key3 =
            controller_pack_key(&ctl, CONTROLLER, &scenarios, at, &scenarios_digest).expect("key3");
        assert_ne!(key3, key2);

        // Adding or repointing a symlink inside scripts/ invalidates the key.
        let link = ctl.join("scripts/rsi/link");
        std::os::unix::fs::symlink("gate.sh", &link).unwrap();
        let key4 =
            controller_pack_key(&ctl, CONTROLLER, &scenarios, at, &scenarios_digest).expect("key4");
        assert_ne!(key4, key3);
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink("other.sh", &link).unwrap();
        let key5 =
            controller_pack_key(&ctl, CONTROLLER, &scenarios, at, &scenarios_digest).expect("key5");
        assert_ne!(key5, key4);

        // Editing or removing web/package-lock.json invalidates the key.
        let lock = ctl.join("web/package-lock.json");
        std::fs::write(&lock, "{\"lockfileVersion\":4}\n").unwrap();
        let key6 =
            controller_pack_key(&ctl, CONTROLLER, &scenarios, at, &scenarios_digest).expect("key6");
        assert_ne!(key6, key5);
        std::fs::remove_file(&lock).unwrap();
        let key7 =
            controller_pack_key(&ctl, CONTROLLER, &scenarios, at, &scenarios_digest).expect("key7");
        assert_ne!(key7, key6);

        // Changing scenarios_at invalidates the key.
        let key8 = controller_pack_key(
            &ctl,
            CONTROLLER,
            &scenarios,
            Path::new("rsi/other"),
            &scenarios_digest,
        )
        .expect("key8");
        assert_ne!(key8, key7);

        // Editing scenarios invalidates the key.
        std::fs::write(scenarios.join("check-ok.sh"), "exit 1\n").unwrap();
        let scenarios_digest2 = super::super::inputs::scenarios_sha256(&scenarios).unwrap();
        let key9 = controller_pack_key(
            &ctl,
            CONTROLLER,
            &scenarios,
            Path::new("rsi/other"),
            &scenarios_digest2,
        )
        .expect("key9");
        assert_ne!(key9, key8);
    }

    #[test]
    fn the_controller_pack_carries_bin_spawn_gate_and_the_key_covers_it() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = Scratch::new("gate-pack");
        let ctl = controller(&dir.0);
        let artifacts = Artifacts::new(dir.0.join("artifacts"));
        let at = Path::new("rsi/scenarios");
        let scenarios = ctl.join("rsi/scenarios");
        let scenarios_digest = super::super::inputs::scenarios_sha256(&scenarios).unwrap();
        let key_of =
            || controller_pack_key(&ctl, CONTROLLER, &scenarios, at, &scenarios_digest).unwrap();

        // A controller without any bin/spawn-gate* slot still yields the
        // deterministic absent-marker KEY, but PR #559 (root cause 9) makes
        // the PACK fail closed: a gate-less pack used to reach a node and its
        // gate exited 3 within seconds. Assert the pack names the missing
        // slot and the remediation; the positive lifecycle below plants the
        // gate and covers the key's bytes/mode/presence coverage.
        let key_absent = key_of();
        assert_eq!(key_absent.len(), 64);
        let bare_pack = artifacts
            .controller_pack(&ctl, &scenarios, at, None, &|| false)
            .unwrap_err();
        assert!(
            bare_pack.contains("carries no gate binary") && bare_pack.contains("bin/spawn-gate"),
            "a bare controller pack must fail closed naming the slot: {bare_pack}"
        );

        // Install the gate exactly as deploy/controller.sh does: a regular
        // executable file at bin/spawn-gate with mode 0755. CR2 verification
        // parses the ELF header of every present slot, so the probe is a
        // header-valid Linux x86_64 ELF64 image with a deterministic suffix.
        let bin_dir = ctl.join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let gate = bin_dir.join("spawn-gate");
        let mut gate_bytes = elf_header(62, 2, 1);
        gate_bytes.extend_from_slice(b"-cr2-legacy-slot-bytes-7f3a9c\n");
        std::fs::write(&gate, &gate_bytes).unwrap();
        std::fs::set_permissions(&gate, std::fs::Permissions::from_mode(0o755)).unwrap();

        let key_present = key_of();
        assert_ne!(key_present, key_absent, "adding the gate changes the key");
        let (key_packed, published) = keyed_pack(&artifacts, &ctl, at);
        assert_eq!(key_packed, key_present);
        let listing = tar_list(&artifacts.path_of(&published.digest));
        let gate_line = listing
            .iter()
            .find(|line| line.ends_with("bin/spawn-gate"))
            .unwrap_or_else(|| panic!("tar holds bin/spawn-gate: {listing:?}"));
        assert!(
            gate_line.starts_with("-rwxr-xr-x"),
            "the packed gate must keep the executable 0755 mode: {gate_line}"
        );
        assert!(
            gate_line.contains(" 0/0 "),
            "tar owner/group are zero: {gate_line}"
        );
        let extracted = Command::new("tar")
            .args(["-xOf"])
            .arg(artifacts.path_of(&published.digest))
            .arg("bin/spawn-gate")
            .output()
            .unwrap();
        assert!(extracted.status.success());
        assert_eq!(extracted.stdout, gate_bytes);

        // The key covers the gate's bytes, mode and presence.
        std::fs::write(&gate, b"#!/bin/sh\necho changed-gate-bytes\nexit 0\n").unwrap();
        let key_bytes = key_of();
        assert_ne!(
            key_bytes, key_present,
            "gate content changes invalidate the key"
        );
        std::fs::set_permissions(&gate, std::fs::Permissions::from_mode(0o644)).unwrap();
        let key_mode = key_of();
        assert_ne!(
            key_mode, key_bytes,
            "gate mode 0755 -> 0644 invalidates the key"
        );
        std::fs::remove_file(&gate).unwrap();
        let key_removed = key_of();
        assert_ne!(key_removed, key_mode, "gate removal invalidates the key");
        assert_eq!(
            key_removed, key_absent,
            "removing the gate restores the gate-absent key"
        );

        // A symlink at bin/spawn-gate is refused fail-closed by the key and
        // the pack, never followed out of the controller.
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::os::unix::fs::symlink(dir.0.join("outside-gate"), &gate).unwrap();
        assert!(controller_pack_key(&ctl, CONTROLLER, &scenarios, at, &scenarios_digest).is_err());
        assert!(
            artifacts
                .controller_pack(&ctl, &scenarios, at, None, &|| false)
                .is_err()
        );
    }

    #[test]
    fn the_registry_manifest_is_the_tree_of_registry_and_git_without_cargos_locks() {
        let dir = Scratch::new("registry");
        let home = dir.0.join("cargo");
        for (path, text) in [
            ("registry/index/x/config.json", "{}"),
            ("registry/cache/x/a-1.0.crate", "crate"),
            ("registry/.package-cache", "lock"),
            ("git/db/repo/HEAD", "ref"),
            ("bin/cargo", "not shipped"),
            ("config.toml", "not shipped"),
        ] {
            let file = home.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
        }
        let digest = registry_sha256(&home).unwrap();
        // The same as tree_sha256_v1 over a directory holding just the two.
        let only = dir.0.join("only");
        std::fs::create_dir_all(&only).unwrap();
        for top in ["registry", "git"] {
            let copied = Command::new("cp")
                .arg("-R")
                .arg(home.join(top))
                .arg(only.join(top))
                .status()
                .unwrap();
            assert!(copied.success());
        }
        assert_eq!(digest, spawn_cas::registry_sha256(&only).unwrap());
        // Cargo's lock files never move it; a crate does.
        std::fs::write(home.join("registry/.package-cache"), "other").unwrap();
        std::fs::write(home.join("registry/.package-cache-mutate"), "x").unwrap();
        assert_eq!(registry_sha256(&home).unwrap(), digest);
        let artifacts = Artifacts::new(dir.0.join("artifacts"));
        let manifest = artifacts.registry_manifest(&home, &|| false).unwrap();
        assert_eq!(manifest.registry, digest);
        // The name the gateway serves (S3's artifacts.rs).
        assert!(dir.0.join("artifacts/registry-manifest.json").is_file());
        assert!(!dir.0.join("artifacts/registry-manifest").exists());
        let written: Value = serde_json::from_str(
            &std::fs::read_to_string(dir.0.join("artifacts").join(REGISTRY_MANIFEST)).unwrap(),
        )
        .unwrap();
        assert_eq!(written, manifest.to_json());
        assert_eq!(written["pack"]["digest"], manifest.pack.digest.to_string());
        let packed = names(&tar_list(&artifacts.path_of(&manifest.pack.digest)));
        assert!(
            packed.contains(&"registry/cache/x/a-1.0.crate".to_string()),
            "{packed:?}"
        );
        assert!(packed.contains(&"git/db/repo/HEAD".to_string()));
        assert!(
            packed.iter().all(|name| !name.contains(".package-cache")),
            "{packed:?}"
        );
        assert!(
            packed
                .iter()
                .all(|name| !name.starts_with("bin") && name != "config.toml")
        );
        std::fs::write(home.join("registry/cache/x/b-1.0.crate"), "new").unwrap();
        let moved = artifacts.registry_manifest(&home, &|| false).unwrap();
        assert_ne!(moved.registry, digest);
        assert_ne!(moved.pack, manifest.pack);
        assert!(
            artifacts
                .registry_manifest(&dir.0.join("none"), &|| false)
                .is_err()
        );
    }

    #[test]
    fn pack_produces_deterministic_compressed_gzip_and_bumps_registry_cache_v3() {
        assert_eq!(Artifacts::REGISTRY_PACK_CACHE_KIND, "registry-v3");
        let dir = Scratch::new("gzip-pack");
        let src = dir.0.join("src");
        std::fs::create_dir_all(src.join("sub")).unwrap();
        let compressible = "deterministic-spawn-registry-pack-content\n".repeat(512);
        std::fs::write(src.join("sub/blob.txt"), &compressible).unwrap();
        let art_a = Artifacts::new(dir.0.join("art-a"));
        let art_b = Artifacts::new(dir.0.join("art-b"));
        let members = [PathBuf::from("sub")];
        let p1 = art_a.pack(&src, &members, &|| false).unwrap();
        let p2 = art_b.pack(&src, &members, &|| false).unwrap();
        assert_eq!(p1, p2);
        assert!(
            p1.size < compressible.len() as u64 / 4,
            "expected material gzip compression ({} vs {} raw)",
            p1.size,
            compressible.len()
        );
        let bytes = std::fs::read(art_a.path_of(&p1.digest)).unwrap();
        assert_eq!(&bytes[..2], &[0x1f, 0x8b]);
        assert_eq!(&bytes[4..8], &[0, 0, 0, 0]);
    }

    /// A ledger in a schema of its own, with nodes a test enrolls and
    /// beats for, as the gateway would.
    pub(in crate::integrate) struct Ledger {
        pub(in crate::integrate) store: std::sync::Arc<PostgresStore>,
        seqs: RefCell<HashMap<String, i64>>,
        // Dropped after the store.
        schema: spawn_postgres::testing::TestSchema,
    }

    impl Ledger {
        pub(in crate::integrate) fn new(case: &str) -> Self {
            let schema = spawn_postgres::testing::TestSchema::new(case);
            let store = PostgresStore::connect_in_schema_with_options(
                schema.url(),
                &schema,
                &spawn_postgres::testing::test_connect_options(),
            )
            .expect("connect");
            Self {
                store: std::sync::Arc::new(store),
                seqs: RefCell::new(HashMap::new()),
                schema,
            }
        }

        fn boot() -> &'static str {
            "00000000000000018796a5b4c3d2e1f0"
        }

        /// Enroll node `name` (key from `seed`) holding `holds`; its id.
        pub(in crate::integrate) fn enroll(&self, name: &str, seed: u8, holds: &Value) -> String {
            let spec = json!({"v": 1, "name": name, "holds": holds});
            self.enroll_spec(name, seed, &spec)
        }

        /// Enroll node `name` (key from `seed`) with a caller-built spec body
        /// (used for label-bearing specs the R3 P1 #3 effective-holds rule
        /// derives platform from); its id.
        pub(in crate::integrate) fn enroll_spec(
            &self,
            name: &str,
            seed: u8,
            spec: &Value,
        ) -> String {
            let token = [seed; 32];
            let pubkey = [seed.wrapping_add(100); 32];
            self.store
                .node_enroll_token(name, None, &token, 600_000)
                .expect("a token");
            let enrolled = self
                .store
                .node_gw_enroll(
                    &NodeEnroll {
                        token_sha256: &token,
                        pubkey: &pubkey,
                        boot_id: Self::boot(),
                        spec_sha256: SPEC_SHA,
                        spec,
                    },
                    |answer| answer["ok"] == true,
                )
                .expect("enroll");
            assert!(enrolled.committed, "{}", enrolled.answer);
            enrolled.answer["node_id"].as_str().unwrap().to_string()
        }

        /// One beat of `node`, holding nothing: the grants it got.
        pub(in crate::integrate) fn beat(&self, node: &str) -> Vec<(String, i64)> {
            self.beat_grants(node)
                .iter()
                .map(|grant| {
                    (
                        grant["job_id"].as_str().unwrap().to_string(),
                        grant["lease_epoch"].as_i64().unwrap(),
                    )
                })
                .collect()
        }

        /// One beat of `node`, holding nothing: the grants as the ledger
        /// gives them to the gateway.
        pub(in crate::integrate) fn beat_grants(&self, node: &str) -> Vec<Value> {
            self.beat_answer(node)["grants"].as_array().unwrap().clone()
        }

        /// One beat of `node` with the standard harness body and the pinned
        /// spec SHA; the full gateway answer (grants plus `need_sync`).
        pub(in crate::integrate) fn beat_answer(&self, node: &str) -> Value {
            self.beat_answer_with_spec_sha(node, SPEC_SHA)
        }

        /// One beat with an explicit `spec_sha256` (after a
        /// [`PostgresStore::node_gw_spec`] update the body must carry the new
        /// hash or the gateway treats the spec as stale).
        pub(in crate::integrate) fn beat_answer_with_spec_sha(
            &self,
            node: &str,
            spec_sha: &str,
        ) -> Value {
            let seq = {
                let mut seqs = self.seqs.borrow_mut();
                let seq = seqs.entry(node.to_string()).or_insert(0);
                *seq += 1;
                *seq
            };
            let body = json!({"v": 1, "cell_id": "c0", "state": "idle", "spec_sha256": spec_sha,
                              "capacities": {"gate_sandbox": {"free": 4, "total": 4}},
                              "tmpfs_budget_mb": {"free": 262_144, "total": 262_144},
                              "leases": [], "lease_results_pending": [],
                              "warm_bases": [], "edge": "timer"});
            self.store
                .node_gw_beat(node, Self::boot(), seq, &body, |_| true)
                .expect("a beat")
                .answer
        }

        /// `node`'s result, stored and completed as the gateway does it.
        pub(in crate::integrate) fn complete(
            &self,
            results: &Path,
            node: &str,
            meta: &ResultMeta,
            log: &[u8],
        ) {
            store_result(results, meta, log);
            let line = meta.to_bytes();
            let mut result = serde_json::to_value(meta).unwrap();
            result["result_sha256"] = json!(core_sha256_hex(&line));
            result["log_bytes"] = json!(meta.log_bytes.to_string());
            let done = self
                .store
                .node_gw_result(
                    node,
                    &meta.job_id,
                    i64::try_from(meta.lease_epoch).unwrap(),
                    &result,
                    |_| true,
                )
                .expect("a result");
            assert!(done.answer, "{} completes", meta.job_id);
        }

        pub(in crate::integrate) fn strikes(&self, name: &str) -> (i32, bool) {
            let node = self.store.node_v1(name).unwrap().unwrap();
            (node.host_fault_strikes, node.degraded)
        }

        /// An owner's connection in the schema.
        pub(in crate::integrate) fn admin(&self) -> postgres::Client {
            let mut client = postgres::Client::connect(self.schema.url(), postgres::NoTls)
                .expect("an admin connection");
            client
                .batch_execute(&format!("set search_path to {}", self.schema))
                .unwrap();
            client
        }

        /// The records of `kind` in the log, in order.
        pub(in crate::integrate) fn records(&self, kind: &str) -> Vec<Value> {
            self.admin()
                .query(
                    "select kind #> '{detail,record}' from spawn_events
                      where kind #>> '{detail,record,type}' = $1 order by id",
                    &[&kind],
                )
                .unwrap()
                .iter()
                .map(|row| row.get(0))
                .collect()
        }
    }

    fn gate_job(judging: &str) -> GateJob {
        GateJob {
            kind: RemoteJobKind::Gate,
            job_id: job_id("gate", CANDIDATE),
            judging_id: Some(judging.to_string()),
            task_id: Some(7),
            priority: None,
            repo: "spawn".into(),
            inputs: job_inputs(),
            env: grant_env(&[]),
            artifacts: Vec::new(),
            requires: BTreeMap::from([("pg".to_string(), "16".to_string())]),
            required_labels: Vec::new(),
        }
    }

    const JUDGING: &str = "0123456789ab0123456789abcdef";

    /// Run `job` on `node` to a stored result of `exit` and `verdict`,
    /// judged and settled: the judging and the fault's outcome.
    fn run_on(
        ledger: &Ledger,
        results: &Path,
        node: &str,
        job: &str,
        exit: Option<i64>,
        verdict: Option<&str>,
    ) -> (Judged, Option<FaultOutcome>) {
        let grants = ledger.beat(node);
        let epoch = grants
            .iter()
            .find(|(id, _)| id == job)
            .unwrap_or_else(|| panic!("{job} not granted to {node}: {grants:?}"))
            .1;
        assert_eq!(
            step(&ledger.store, job, Instant::now(), DEFAULT_QUEUE_WAIT).unwrap(),
            Waited::Leased(epoch)
        );
        let (m, log) = meta(
            job,
            epoch,
            exit,
            verdict,
            "| out\n",
            "err\n",
            Some(&job_inputs()),
        );
        ledger.complete(results, node, &m, &log);
        let Waited::Completed(row) =
            step(&ledger.store, job, Instant::now(), DEFAULT_QUEUE_WAIT).unwrap()
        else {
            panic!("{job} not completed");
        };
        let stored = read_stored(results, job, row.lease_epoch).unwrap();
        let judged = judge_stored(&stored, &job_inputs());
        let outcome = settle(&ledger.store, &row, &judged).unwrap().fault();
        (judged, outcome)
    }

    /// The node's watchdog stopping a gate for its RAM tier, from its
    /// metadata line to the ledger: the collector keeps the kill's name,
    /// unstruck, and the ledger queues the job again on the same node's L1
    /// (W3): its cost on `scratch_mb`, one attempt more, the node not
    /// excluded, no completion kept. A data mount running low still
    /// strikes.
    #[test]
    fn a_tmpfs_watchdog_kill_reaches_the_ledger_as_a_spill() {
        let ledger = Ledger::new("remote_tmpfs_spill");
        let results = Scratch::new("tmpfs-spill-results");
        let node = ledger.enroll("n252", 1, &json!({"pg": "16"}));
        let job = enqueue(&ledger.store, &gate_job(JUDGING)).unwrap();
        let before = ledger.store.remote_job(&job).unwrap().unwrap();
        let grants = ledger.beat(&node);
        let epoch = grants
            .iter()
            .find(|(id, _)| *id == job)
            .unwrap_or_else(|| panic!("{job} not granted: {grants:?}"))
            .1;
        let (mut killed, log) = meta(&job, epoch, None, None, "", "", Some(&job_inputs()));
        killed.wrapper_error = Some(TMPFS_BUDGET_EXCEEDED.to_string());
        ledger.complete(&results.0, &node, &killed, &log);
        let Waited::Completed(completed) =
            step(&ledger.store, &job, Instant::now(), DEFAULT_QUEUE_WAIT).unwrap()
        else {
            panic!("{job} not completed");
        };
        let stored = read_stored(&results.0, &job, completed.lease_epoch).unwrap();
        let judged = judge_stored(&stored, &job_inputs());
        assert_eq!(
            row(&judged),
            (TMPFS_BUDGET_EXCEEDED, false, Some(FaultNext::Queued))
        );
        let outcome = settle(&ledger.store, &completed, &judged).unwrap().fault();
        assert_eq!(
            outcome.and_then(FaultOutcome::next),
            Some(FaultNext::Queued)
        );
        assert_eq!(ledger.strikes("n252"), (0, false));

        // The ledger reads the requeued row back (no completion fields on a
        // queued row without exclusions).
        let after = ledger.store.remote_job(&job).unwrap().unwrap();
        assert_eq!(after.state(), RemoteJobState::Queued);
        assert_eq!(
            after.cost,
            json!({"gate_sandbox": 1, "scratch_mb": GATE_TMPFS_MB})
        );
        assert!(after.excluded_nodes.is_empty());
        assert_eq!(after.max_attempts, before.max_attempts + 1);

        // The data mount's watchdog: struck, named.
        let mut low = stored.clone();
        low.meta.wrapper_error = Some(SCRATCH_BUDGET_EXCEEDED.to_string());
        assert_eq!(
            row(&judge_stored(&low, &job_inputs())),
            (SCRATCH_BUDGET_EXCEEDED, true, Some(FaultNext::Queued))
        );
    }

    #[test]
    fn adaptive_gate_tmpfs_mb_handles_cold_start_peaks_clamps_and_overflows() {
        let s = |peak_mb, requested_mb, overflowed| GateTmpfsSample {
            peak_mb,
            requested_mb,
            overflowed,
        };
        let cases: &[(&[GateTmpfsSample], i64)] = &[
            (&[], GATE_TMPFS_MB),
            (
                &[s(None, 81_920, false), s(Some(0), 81_920, false)],
                GATE_TMPFS_MB,
            ),
            (&[s(Some(6_144), 81_920, false)], 24_576),
            (&[s(Some(59_392), 81_920, false)], 94_208),
            (&[s(Some(112_640), 131_072, false)], 167_936),
            (&[s(Some(512_000), 262_144, false)], 262_144),
            (&[s(None, 81_920, true)], 122_880),
            // Combined peak + overflow picks the larger signal.
            (
                &[s(Some(59_392), 81_920, false), s(None, 81_920, true)],
                122_880,
            ),
            (
                &[s(Some(112_640), 163_840, false), s(None, 81_920, true)],
                167_936,
            ),
        ];
        for (samples, want) in cases {
            assert_eq!(adaptive_gate_tmpfs_mb(samples), *want, "{samples:?}");
        }
    }

    #[test]
    fn enqueue_sizes_tmpfs_from_recent_peak_and_overflow_history() {
        let ledger = Ledger::new("adaptive_gate_tmpfs");
        let results = Scratch::new("adaptive-tmpfs-results");
        let node = ledger.enroll("n252", 1, &json!({"pg": "16"}));
        let job_for = |repo: &str| GateJob {
            repo: repo.to_string(),
            ..gate_job(JUDGING)
        };
        let samples = |repo: &str| ledger.store.recent_gate_tmpfs_samples(repo, 10).unwrap();
        let cost_mb = |id: &str| -> i64 {
            ledger.store.remote_job(id).unwrap().unwrap().cost["tmpfs_mb"]
                .as_i64()
                .unwrap()
        };
        let lease_epoch = |id: &str| {
            ledger
                .beat(&node)
                .into_iter()
                .find(|(g, _)| g == id)
                .expect("job granted")
                .1
        };

        // Cold start reserves GATE_TMPFS_MB (80 GiB).
        let first_id = enqueue(&ledger.store, &job_for("spawn")).unwrap();
        assert_eq!(cost_mb(&first_id), GATE_TMPFS_MB);
        let epoch1 = lease_epoch(&first_id);
        let ok = verdict("accepted");
        let (mut m1, log1) = meta(
            &first_id,
            epoch1,
            Some(0),
            Some(&ok),
            "",
            "",
            Some(&job_inputs()),
        );
        m1.tmpfs_peak_mb = Some(59_392);
        ledger.complete(&results.0, &node, &m1, &log1);
        assert_eq!(
            samples("spawn"),
            vec![GateTmpfsSample {
                peak_mb: Some(59_392),
                requested_mb: GATE_TMPFS_MB,
                overflowed: false,
            }]
        );
        let second_id = enqueue(&ledger.store, &job_for("spawn")).unwrap();
        assert_eq!(cost_mb(&second_id), 94_208);
        assert!(ledger.store.remote_job_take_local(&second_id, 0).unwrap());

        // Repo isolation: "other" starts at GATE_TMPFS_MB, then scales 1.5x on overflow.
        assert!(samples("other").is_empty());
        let other_id = enqueue(&ledger.store, &job_for("other")).unwrap();
        assert_eq!(cost_mb(&other_id), GATE_TMPFS_MB);
        let ep_o = lease_epoch(&other_id);
        let (mut overflow_meta, overflow_log) =
            meta(&other_id, ep_o, None, None, "", "", Some(&job_inputs()));
        overflow_meta.wrapper_error = Some(TMPFS_BUDGET_EXCEEDED.to_string());
        ledger.complete(&results.0, &node, &overflow_meta, &overflow_log);
        assert_eq!(
            samples("other"),
            vec![GateTmpfsSample {
                peak_mb: None,
                requested_mb: GATE_TMPFS_MB,
                overflowed: true,
            }]
        );
        let other_scaled = enqueue(&ledger.store, &job_for("other")).unwrap();
        assert_eq!(cost_mb(&other_scaled), 122_880);

        // Samples older than 14 days fall outside the window -> back to cold-start default.
        ledger
            .admin()
            .execute(
                "update spawn_remote_jobs set finished_at_ms = spawn_now_ms() - 15 * 86400000::bigint where job_id = $1",
                &[&first_id],
            )
            .unwrap();
        assert!(samples("spawn").is_empty());
        let third_id = enqueue(&ledger.store, &job_for("spawn")).unwrap();
        assert_eq!(cost_mb(&third_id), GATE_TMPFS_MB);
    }

    /// The ledger end to end, without a strike: a verdict leaves no fault;
    /// a scenario the node cannot judge excludes it unstruck; a skewed fact
    /// is no strike. Every job names its judging `judging_id` (F11).
    #[test]
    fn remote_verdicts_exclusions_and_skews_strike_nothing_on_the_ledger() {
        let ledger = Ledger::new("remote_outcomes");
        let results = Scratch::new("outcomes-results");
        let node = ledger.enroll("n252", 1, &json!({"pg": "16"}));

        let accepted = enqueue(&ledger.store, &gate_job(JUDGING)).unwrap();
        let (judged, outcome) = run_on(
            &ledger,
            &results.0,
            &node,
            &accepted,
            Some(0),
            Some(&verdict("accepted")),
        );
        assert_eq!(row(&judged), ("accepted", false, None));
        assert!(outcome.is_none());
        assert_eq!(ledger.strikes("n252"), (0, false));
        let after = ledger.store.remote_job(&accepted).unwrap().unwrap();
        assert_eq!(after.state(), RemoteJobState::Completed);
        assert_eq!(after.judging_id.as_deref(), Some(JUDGING));

        // A scenario the node cannot judge: excluded, unstruck, local.
        let cannot = enqueue(&ledger.store, &gate_job(JUDGING)).unwrap();
        let (judged, outcome) = run_on(
            &ledger,
            &results.0,
            &node,
            &cannot,
            Some(6),
            Some(r#"{"v":1,"cannot_judge":true,"scenario":"t029.sh"}"#),
        );
        assert_eq!(judged.evidence, "cannot_judge");
        assert_eq!(
            outcome.unwrap(),
            FaultOutcome::Applied {
                next: FaultNext::FallbackLocal,
                poison: false,
                strike: None,
            }
        );
        let job = ledger.store.remote_job(&cannot).unwrap().unwrap();
        assert_eq!(job.state(), RemoteJobState::FallbackLocal);
        assert_eq!(job.excluded_nodes, vec![node.clone()]);
        assert!(job.fault_nodes.is_empty());
        assert_eq!(ledger.strikes("n252"), (0, false));

        // An unread fact version: a skew, no strike.
        let skew = enqueue(&ledger.store, &gate_job(JUDGING)).unwrap();
        let (judged, outcome) = run_on(
            &ledger,
            &results.0,
            &node,
            &skew,
            Some(0),
            Some(r#"{"v":2,"verdict":"accepted"}"#),
        );
        assert_eq!(judged.evidence, "unread_version");
        assert_eq!(outcome.unwrap().next(), Some(FaultNext::FallbackLocal));
        assert_eq!(ledger.strikes("n252"), (0, false));
        for record in ledger.records("remote_job.host_fault") {
            assert!(record.get("judging").is_none(), "{record}");
            assert_eq!(record["strike"], false);
        }
    }

    /// The ledger end to end, with strikes: a node's exit 5 without a fact
    /// goes local with a strike and nothing measured (NB9); three strikes
    /// make the node degraded (no grants) until an undrain; and nothing of
    /// it is recorded for a task. Several jobs of one judging, each naming
    /// it `judging_id` (F11), never meet the judging outcome's unique index.
    #[test]
    fn remote_outcomes_on_the_ledger_strike_exclude_and_degrade() {
        let ledger = Ledger::new("remote_strikes");
        let results = Scratch::new("strikes-results");
        let node = ledger.enroll("n252", 1, &json!({"pg": "16"}));

        // NB9: exit 5, no fact: struck, local, nothing measured here.
        let room = enqueue(&ledger.store, &gate_job(JUDGING)).unwrap();
        let (judged, outcome) = run_on(&ledger, &results.0, &node, &room, Some(5), None);
        assert_eq!(
            row(&judged),
            ("aborted", true, Some(FaultNext::FallbackLocal))
        );
        assert!(matches!(judged.failure, Some(GateFailure::Aborted { .. })));
        assert_eq!(outcome.unwrap().strike(), FaultStrike::new(1));
        assert_eq!(
            ledger.store.remote_job(&room).unwrap().unwrap().state(),
            RemoteJobState::FallbackLocal
        );

        // Exit 2, then exit 3: the second and the third strike; degraded.
        let two = enqueue(&ledger.store, &gate_job(JUDGING)).unwrap();
        let (_, outcome) = run_on(&ledger, &results.0, &node, &two, Some(2), None);
        assert_eq!(outcome.unwrap().strike(), FaultStrike::new(2));
        // Back in the queue, never to this node again.
        let job = ledger.store.remote_job(&two).unwrap().unwrap();
        assert_eq!(job.state(), RemoteJobState::Queued);
        assert_eq!(job.excluded_nodes, vec![node.clone()]);
        let three = enqueue(&ledger.store, &gate_job(JUDGING)).unwrap();
        let (_, outcome) = run_on(&ledger, &results.0, &node, &three, Some(3), None);
        assert_eq!(
            outcome.unwrap(),
            FaultOutcome::Applied {
                next: FaultNext::FallbackLocal,
                poison: false,
                strike: FaultStrike::new(3),
            }
        );
        assert_eq!(ledger.strikes("n252"), (3, true));
        // A degraded node is granted nothing, until the owner's undrain.
        enqueue(&ledger.store, &gate_job(JUDGING)).unwrap();
        assert!(ledger.beat(&node).is_empty());
        assert!(
            ledger
                .store
                .node_admin("n252", spawn_postgres::NodeAction::Undrain)
                .unwrap()
        );
        assert_eq!(ledger.strikes("n252"), (0, false));

        // F11: the ledger's records name the job, never a `judging`; and no
        // task record came of any remote run (no abort, host fault or
        // no_room toward a halt or a back-off).
        let faults = ledger.records("remote_job.host_fault");
        assert_eq!(faults.len(), 3, "{faults:?}");
        for record in faults.iter().chain(&ledger.records("remote_job.completed")) {
            assert!(record.get("judging").is_none(), "{record}");
            assert_eq!(record["proto"], "node-v1");
        }
        for kind in ["task.gated", "task.halted", "task.shadow_gated"] {
            assert!(ledger.records(kind).is_empty(), "{kind}");
        }
    }

    /// Poison pill: a job that faults on two nodes is the cause; the first
    /// node's strike is given back and the job goes local.
    #[test]
    fn a_job_that_faults_on_two_nodes_gives_the_first_its_strike_back() {
        let ledger = Ledger::new("remote_poison");
        let results = Scratch::new("poison-results");
        let first = ledger.enroll("na", 1, &json!({"pg": "16"}));
        let second = ledger.enroll("nb", 2, &json!({"pg": "16"}));
        let job = enqueue(&ledger.store, &gate_job(JUDGING)).unwrap();
        let (judged, outcome) = run_on(&ledger, &results.0, &first, &job, Some(2), None);
        assert!(judged.strike);
        assert_eq!(
            outcome.unwrap(),
            FaultOutcome::Applied {
                next: FaultNext::Queued,
                poison: false,
                strike: FaultStrike::new(1),
            }
        );
        assert_eq!(ledger.strikes("na"), (1, false));
        // Never back to the first node.
        assert!(ledger.beat(&first).is_empty());
        let (_, outcome) = run_on(&ledger, &results.0, &second, &job, Some(137), None);
        assert_eq!(
            outcome.unwrap(),
            FaultOutcome::Applied {
                next: FaultNext::FallbackLocal,
                poison: true,
                strike: None,
            }
        );
        assert_eq!(ledger.strikes("na"), (0, false));
        assert_eq!(ledger.strikes("nb"), (0, false));
        let row = ledger.store.remote_job(&job).unwrap().unwrap();
        assert_eq!(row.state(), RemoteJobState::FallbackLocal);
        assert_eq!(row.fault_nodes, vec![first, second]);
        let faults = ledger.records("remote_job.host_fault");
        assert_eq!(faults.last().unwrap()["poison"], true);
        assert_eq!(faults.last().unwrap()["strike"], false);
    }

    /// No node leases it within the wait: the primary takes it back, once;
    /// a job a node holds is never taken back.
    #[test]
    fn a_job_no_node_leases_in_time_is_taken_back_by_the_primary() {
        let ledger = Ledger::new("remote_take_local");
        let job = enqueue(&ledger.store, &gate_job(JUDGING)).unwrap();
        assert_eq!(
            step(&ledger.store, &job, Instant::now(), Duration::from_secs(30)).unwrap(),
            Waited::Queued
        );
        let waited = wait_for_lease(
            &ledger.store,
            &job,
            Duration::from_millis(300),
            Duration::from_millis(50),
        )
        .unwrap();
        assert_eq!(waited, Waited::TakenLocal);
        let row = ledger.store.remote_job(&job).unwrap().unwrap();
        assert_eq!(row.state(), RemoteJobState::FallbackLocal);
        assert_eq!(
            step(&ledger.store, &job, Instant::now(), Duration::ZERO).unwrap(),
            Waited::Ended(Some(RemoteJobState::FallbackLocal))
        );
        // Leased first: the wait ends with the lease, nothing taken back.
        let node = ledger.enroll("n1", 3, &json!({"pg": "16"}));
        let leased = enqueue(&ledger.store, &gate_job(JUDGING)).unwrap();
        let grants = ledger.beat(&node);
        assert_eq!(grants.len(), 1);
        let waited =
            wait_for_lease(&ledger.store, &leased, Duration::ZERO, Duration::ZERO).unwrap();
        assert_eq!(waited, Waited::Leased(grants[0].1));
        assert_eq!(
            step(
                &ledger.store,
                "no-such-job-0000",
                Instant::now(),
                Duration::ZERO
            )
            .unwrap(),
            Waited::Ended(None)
        );
        // The sweep runs as the owner, as the integrator's pass does.
        let swept = sweep(&ledger.store).unwrap();
        assert_eq!(swept.fenced, 0);
    }

    /// The sweep runs from the integrator's own pass: a node silent past
    /// a lease's time is recorded lost there, once (level-triggered).
    #[test]
    fn the_integrators_pass_sweeps_the_nodes() {
        let ledger = Ledger::new("remote_pass_sweeps");
        let dir = Scratch::new("pass-sweeps");
        ledger.enroll("quiet", 4, &json!({"pg": "16"}));
        ledger
            .admin()
            .batch_execute("update spawn_node_state set last_beat_ms = 1 where name = 'quiet'")
            .unwrap();
        let gate = dir.0.join("gate.sh");
        std::fs::write(&gate, "exit 0\n").unwrap();
        let room = gate::Room::from_env(|_| None).measured_by(
            |_| Some(u64::MAX),
            || Some(u64::MAX),
            |_| Ok(()),
        );
        let integrator = super::super::Integrator::new(
            dir.0.join("host"),
            gate,
            Vec::new(),
            room,
            super::super::DEFAULT_GATES,
        );
        integrator.pass_on(&ledger.store).expect("a pass");
        let lost = ledger.records("node.lost");
        assert_eq!(lost.len(), 1, "{lost:?}");
        assert_eq!(lost[0]["name"], "quiet");
        assert!(
            ledger
                .store
                .node_v1("quiet")
                .unwrap()
                .unwrap()
                .lost_recorded
        );
        integrator.pass_on(&ledger.store).expect("the next pass");
        assert_eq!(ledger.records("node.lost").len(), 1);
    }

    /// The grant a node is given carries the job's `requires` in its spec
    /// (the gateway builds the grant's `requires` from it), equal to the
    /// row's own, which the ledger schedules by.
    #[test]
    fn a_grant_carries_the_jobs_requires() {
        let ledger = Ledger::new("remote_grant_requires");
        let mut job = gate_job(JUDGING);
        job.requires.insert("registry".to_string(), "r".repeat(64));
        job.requires.insert("web_lock".to_string(), "w".repeat(64));
        let id = enqueue(&ledger.store, &job).unwrap();
        // A node without the registry is granted nothing.
        let short = ledger.enroll("short", 5, &json!({"pg": "16"}));
        assert!(ledger.beat_grants(&short).is_empty());
        let holds = serde_json::to_value(&job.requires).unwrap();
        let node = ledger.enroll("holder", 6, &holds);
        let grants = ledger.beat_grants(&node);
        assert_eq!(grants.len(), 1, "{grants:?}");
        assert_eq!(grants[0]["job_id"], id);
        assert_eq!(grants[0]["spec"]["requires"], holds);
        let row = ledger.store.remote_job(&id).unwrap().unwrap();
        assert_eq!(row.requires, holds);
        assert_eq!(row.spec["requires"], row.requires);
    }

    /// R3 P1 #3 (Rust/PG end-to-end): default spawn-node workers publish the
    /// platform only in `labels`. The gateway's effective-holds derivation
    /// (SQL `spawn_node_effective_holds`, mirrored by
    /// `NodeSpec::effective_holds`) must let the coherent label worker lease
    /// an os/arch-constrained packaged-gate job while incompatible,
    /// conflicted and label-less nodes are excluded before the `limit 32`
    /// candidate cut — with empty grants AND empty need_sync (the static
    /// platform keys never produce a sync request).
    #[test]
    fn r3_label_effective_holds_drive_platform_placement() {
        let ledger = Ledger::new("remote_r3_effective_labels");
        let mut job = gate_job(JUDGING);
        job.job_id = "gate-r3-label-x86-0001".to_string();
        job.requires = BTreeMap::from([
            ("os".to_string(), "linux".to_string()),
            ("arch".to_string(), "x86_64".to_string()),
        ]);
        let id = enqueue(&ledger.store, &job).unwrap();

        let px86 = ledger.enroll_spec(
            "px86",
            21,
            &json!({"v": 1, "name": "px86", "cell_id": "c0",
                    "labels": ["linux", "x86_64"],
                    "holds": {"pg": "17", "toolchain": "1.95.0"}}),
        );
        let parm = ledger.enroll_spec(
            "parm",
            22,
            &json!({"v": 1, "name": "parm", "cell_id": "c0",
                    "labels": ["linux", "aarch64"],
                    "holds": {"pg": "17"}}),
        );
        let pbad = ledger.enroll_spec(
            "pbad",
            23,
            &json!({"v": 1, "name": "pbad", "cell_id": "c0",
                    "labels": ["linux", "x86_64", "aarch64"],
                    "holds": {}}),
        );
        let pnone = ledger.enroll_spec(
            "pnone",
            24,
            &json!({"v": 1, "name": "pnone", "cell_id": "c0",
                    "labels": [], "holds": {}}),
        );

        // Every excluded node beats once: no grant and no sync ask, because
        // spawn_node_admits drops the job from the candidate set entirely.
        for node in [&parm, &pbad, &pnone] {
            let answer = ledger.beat_answer(node);
            assert!(
                answer["grants"].as_array().unwrap().is_empty(),
                "incompatible node {node} must get no grants: {answer}"
            );
            assert_eq!(
                answer["need_sync"],
                json!({}),
                "incompatible node {node} must not be asked to sync platform keys: {answer}"
            );
        }

        // The coherent linux/x86_64 label worker leases the job on its
        // first beat (seq 1, first lease epoch 1).
        let answer = ledger.beat_answer(&px86);
        let grants = answer["grants"].as_array().unwrap();
        assert_eq!(
            grants.len(),
            1,
            "matching label worker must lease: {answer}"
        );
        assert_eq!(grants[0]["job_id"], id);
        assert_eq!(grants[0]["lease_epoch"], 1);
        assert_eq!(answer["need_sync"], json!({}), "{answer}");

        // The job is now leased to px86; a second beat from an excluded node
        // still sees nothing (and the leased job is no longer queued anyway).
        let answer = ledger.beat_answer(&parm);
        assert!(answer["grants"].as_array().unwrap().is_empty());
    }

    /// R3 P1 #3 need_sync stripping: a label-matching worker that lacks a
    /// syncable hold (registry) is not leased but receives exactly the
    /// non-platform missing keys in `need_sync`; after the owner updates the
    /// spec with the registry hold and the matching spec SHA, the next beat
    /// leases the job.
    #[test]
    fn r3_missing_registry_yields_stripped_need_sync_then_leases_after_spec_update() {
        let ledger = Ledger::new("remote_r3_stripped_sync");
        let mut job = gate_job(JUDGING);
        job.job_id = "gate-r3-reg-x86-0001".to_string();
        job.requires = BTreeMap::from([
            ("os".to_string(), "linux".to_string()),
            ("arch".to_string(), "x86_64".to_string()),
            ("registry".to_string(), "r1".to_string()),
        ]);
        let id = enqueue(&ledger.store, &job).unwrap();

        let pxreg = ledger.enroll_spec(
            "pxreg",
            25,
            &json!({"v": 1, "name": "pxreg", "cell_id": "c0",
                    "labels": ["linux", "x86_64"],
                    "holds": {"pg": "17", "toolchain": "1.95.0"}}),
        );

        // First beat: platform matches via labels, registry missing → the
        // containment branch records need_sync with os/arch stripped.
        let answer = ledger.beat_answer(&pxreg);
        assert!(answer["grants"].as_array().unwrap().is_empty(), "{answer}");
        assert_eq!(answer["need_sync"], json!({"registry": "r1"}), "{answer}");

        // The owner pushes the completed spec (new SHA); the node's next
        // beat body must carry that SHA or v_need_spec suppresses grants.
        let new_sha = "c".repeat(64);
        let new_spec = json!({"v": 1, "name": "pxreg", "cell_id": "c0",
                              "labels": ["linux", "x86_64"],
                              "holds": {"pg": "17", "toolchain": "1.95.0",
                                        "registry": "r1"}});
        let updated = ledger
            .store
            .node_gw_spec(&pxreg, Ledger::boot(), &new_sha, &new_spec, |a| {
                a["ok"] == true
            })
            .expect("spec update");
        assert!(updated.committed, "{}", updated.answer);

        let answer = ledger.beat_answer_with_spec_sha(&pxreg, &new_sha);
        let grants = answer["grants"].as_array().unwrap();
        assert_eq!(grants.len(), 1, "updated worker must lease: {answer}");
        assert_eq!(grants[0]["job_id"], id);
        assert_eq!(grants[0]["lease_epoch"], 1);
        assert_eq!(answer["need_sync"], json!({}), "{answer}");
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn d6_border_baseline_and_delta_bundles_without_bare_mirror() {
        use spawn_host::{CasMerkleStore, D6RefKind, InMemoryRefLedger, PublishRequest, RefLedger};

        let dir = Scratch::new("d6-border-bundles");
        let cas = std::sync::Arc::new(CasMerkleStore::open(dir.0.join("cas")).unwrap());
        let ledger = std::sync::Arc::new(InMemoryRefLedger::new());
        let artifacts = Artifacts::new(dir.0.join("artifacts"));

        let (blob_a, size_a) = cas.put_bytes_blob(b"base\n").unwrap();
        let tree_base = cas
            .put_tree_cached(
                &spawn_cas::Tree::from_entries(vec![spawn_cas::TreeEntry::file(
                    b"a.txt".to_vec(),
                    &blob_a,
                    size_a,
                )])
                .unwrap(),
            )
            .unwrap();
        let body_base =
            spawn_host::format_commit_body("t <t@t> 1000 +0000", "t <t@t> 1000 +0000", "base\n");
        let pub_base = cas
            .publish_snapshot(
                ledger.as_ref(),
                &PublishRequest {
                    project: "d6-remote-proj",
                    ref_name: "main",
                    kind: D6RefKind::Main,
                    expected_ref: None,
                    tree: &tree_base,
                    parents: &[],
                    commit_body: &body_base,
                    created_at_ms: 1_000_000,
                    reason: "test:base",
                    landing_task_id: None,
                },
            )
            .unwrap();
        let base_oid = pub_base.git_oid.to_hex();

        let (blob_b, size_b) = cas.put_bytes_blob(b"candidate delta\n").unwrap();
        let tree_cand = cas
            .put_tree_cached(
                &spawn_cas::Tree::from_entries(vec![
                    spawn_cas::TreeEntry::file(b"a.txt".to_vec(), &blob_a, size_a),
                    spawn_cas::TreeEntry::file(b"b.txt".to_vec(), &blob_b, size_b),
                ])
                .unwrap(),
            )
            .unwrap();
        let body_cand = spawn_host::format_commit_body(
            "t <t@t> 1001 +0000",
            "t <t@t> 1001 +0000",
            "candidate\n",
        );
        let cand_snap = spawn_cas::Snapshot {
            tree: tree_cand.clone(),
            parents: vec![pub_base.snapshot.clone()],
            commit_body: body_cand,
        };
        let cand_snap_id = cas.cas().put_merkle_snapshot(&cand_snap).unwrap();
        let cand_git_oid = cas
            .project_snapshot_oid(&cand_snap, &[pub_base.git_oid])
            .unwrap();
        ledger
            .record_snapshot(
                &cand_snap_id,
                &cand_git_oid,
                &tree_cand,
                std::slice::from_ref(&pub_base.snapshot),
                "d6-remote-proj",
                1_001_000,
            )
            .unwrap();
        let cand_oid = cand_git_oid.to_hex();

        let baseline = artifacts
            .baseline_bundle_from_d6(&cas, ledger.as_ref(), &base_oid, &|| false)
            .unwrap();
        let baseline_path = artifacts.path_of(&baseline.digest);
        assert!(baseline_path.is_file());
        // Cached hit returns identical Published metadata.
        assert_eq!(
            artifacts
                .baseline_bundle_from_d6(&cas, ledger.as_ref(), &base_oid, &|| false)
                .unwrap(),
            baseline
        );

        let delta = artifacts
            .delta_bundle_from_d6(&cas, ledger.as_ref(), &base_oid, &cand_oid, &|| false)
            .unwrap();
        let delta_path = artifacts.path_of(&delta.digest);
        assert!(delta_path.is_file());
        assert!(
            artifacts
                .delta_bundle_from_d6(&cas, ledger.as_ref(), &base_oid, &base_oid, &|| false)
                .is_err()
        );

        // Verify both bundles reconstruct the exact commits in an empty git repository.
        let check_repo = dir.0.join("check.git");
        ran(
            crate::sources::controller_git()
                .args(["init", "-q", "--bare"])
                .arg(&check_repo),
            "git init",
        )
        .unwrap();
        let base_heads = String::from_utf8(
            ran(
                crate::sources::controller_git()
                    .arg("--git-dir")
                    .arg(&check_repo)
                    .args(["bundle", "list-heads"])
                    .arg(&baseline_path),
                "list-heads baseline",
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(base_heads.trim(), format!("{base_oid} refs/gate/base"));
        ran(
            crate::sources::controller_git()
                .arg("--git-dir")
                .arg(&check_repo)
                .args(["fetch", "-q"])
                .arg(&baseline_path)
                .args(["refs/gate/base:refs/gate/base"]),
            "fetch baseline bundle",
        )
        .unwrap();
        let delta_heads = String::from_utf8(
            ran(
                crate::sources::controller_git()
                    .arg("--git-dir")
                    .arg(&check_repo)
                    .args(["bundle", "list-heads"])
                    .arg(&delta_path),
                "list-heads delta",
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            delta_heads.trim(),
            format!("{cand_oid} refs/gate/candidate")
        );
        ran(
            crate::sources::controller_git()
                .arg("--git-dir")
                .arg(&check_repo)
                .args(["bundle", "verify", "-q"])
                .arg(&delta_path),
            "verify delta bundle",
        )
        .unwrap();
    }

    #[test]
    fn failover_policy_overrides_parse_validate_bounds_and_merge_with_current() {
        let (empty, warnings) = parse_failover_policy_overrides(None, Some("  "), None);
        assert!(empty.is_empty());
        assert!(warnings.is_empty());

        let (valid, warnings) = parse_failover_policy_overrides(Some("15"), Some("25"), Some("10"));
        assert!(warnings.is_empty());
        assert_eq!(
            valid.apply_to(NodeFailoverPolicy::default()),
            (15_000, 25_000, 10_000)
        );

        let (partial, warnings) = parse_failover_policy_overrides(Some("18"), None, Some("7"));
        assert!(warnings.is_empty());
        assert_eq!(
            partial.apply_to(NodeFailoverPolicy {
                lost_ms: 30_000,
                lease_ttl_ms: 45_000,
                grace_ms: 30_000,
                updated_at_ms: 1,
            }),
            (18_000, 45_000, 7_000)
        );

        let (bad, warnings) = parse_failover_policy_overrides(Some("9"), Some("14"), Some("301"));
        assert!(bad.is_empty());
        assert_eq!(warnings.len(), 3);
        assert!(warnings[0].contains(NODE_V1_LOST_SECS_ENV));
        assert!(warnings[1].contains(NODE_LEASE_TTL_SECS_ENV));
        assert!(warnings[2].contains(NODE_LEASE_GRACE_SECS_ENV));
    }

    #[test]
    fn put_file_and_cached_refresh_mtime_on_reuse() {
        let dir = Scratch::new("mtime-reuse");
        let artifacts = Artifacts::new(dir.0.join("artifacts"));
        let stale = SystemTime::now() - Duration::from_hours(240);

        let scratch_1 = artifacts.scratch("first").expect("scratch 1");
        std::fs::write(&scratch_1, b"reused-artifact-bytes").expect("write scratch 1");
        let pub_1 = artifacts
            .put_file(&scratch_1, &|| false)
            .expect("put_file 1");
        let blob_path = artifacts.path_of(&pub_1.digest);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&blob_path)
            .expect("open blob")
            .set_modified(stale)
            .expect("backdate blob");

        let scratch_2 = artifacts.scratch("second").expect("scratch 2");
        std::fs::write(&scratch_2, b"reused-artifact-bytes").expect("write scratch 2");
        let pub_2 = artifacts
            .put_file(&scratch_2, &|| false)
            .expect("put_file 2");
        assert_eq!(pub_1, pub_2);
        let after_put = std::fs::metadata(&blob_path)
            .expect("blob meta")
            .modified()
            .expect("mtime");
        assert!(
            after_put > stale + Duration::from_hours(24),
            "put_file must refresh existing blob mtime on reuse"
        );

        artifacts.remember("baseline", "b-reuse", &pub_1);
        let cache_entry = artifacts.cache_path("baseline", "b-reuse");
        for path in [&blob_path, &cache_entry] {
            std::fs::OpenOptions::new()
                .write(true)
                .open(path)
                .expect("open for stale")
                .set_modified(stale)
                .expect("backdate");
        }
        assert_eq!(
            artifacts.cached("baseline", "b-reuse", &|| false).unwrap(),
            Some(pub_1)
        );
        for path in [&blob_path, &cache_entry] {
            let mtime = std::fs::metadata(path)
                .expect("meta after cached")
                .modified()
                .expect("mtime");
            assert!(
                mtime > stale + Duration::from_hours(24),
                "cached() must refresh mtime on {}",
                path.display()
            );
        }
    }

    fn settings_of(pairs: &[(&str, &str)]) -> Result<Option<PrimarySettings>, String> {
        primary_settings(|name: &str| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_string())
        })
    }

    /// `node-required` is the fail-closed placement of a thin control
    /// plane; `node` keeps its local fallback; a near miss is refused.
    #[test]
    fn node_required_selects_remote_required_and_node_keeps_fallback_local() {
        let dirs = [
            ("SPAWN_NODE_ARTIFACTS", "/a"),
            ("SPAWN_NODE_RESULTS", "/r"),
            ("CARGO_HOME", "/c"),
        ];
        let with = |mode: &str| {
            let mut pairs = dirs.to_vec();
            pairs.push((GATE_REMOTE_ENV, mode));
            settings_of(&pairs)
        };
        let required = with(" node-required ").unwrap().expect("on");
        assert_eq!(required.fallback, Fallback::RemoteRequired);
        assert_eq!(
            with("node").unwrap().expect("on").fallback,
            Fallback::FallbackLocal
        );
        assert_eq!(with("local").unwrap(), None);
        for near in [
            "node_required",
            "required",
            "remote-required",
            "NODE-REQUIRED",
        ] {
            let refused = with(near).expect_err(near);
            assert!(refused.contains("node-required"), "{refused}");
        }
        // Its directories are required as `node`'s are.
        assert!(settings_of(&[(GATE_REMOTE_ENV, "node-required")]).is_err());
    }

    /// Under RemoteRequired a would-be local judging is refused; nothing
    /// else changes, and `node` keeps judging here.
    #[test]
    fn remote_required_refuses_exactly_what_fallback_local_judges_here() {
        let local = || PrimaryOutcome::Local {
            why: "no node leased it".to_string(),
        };
        assert!(matches!(
            Fallback::RemoteRequired.apply(local()),
            PrimaryOutcome::Refused { why } if why == "no node leased it"
        ));
        assert!(matches!(
            Fallback::FallbackLocal.apply(local()),
            PrimaryOutcome::Local { why } if why == "no node leased it"
        ));
        for fallback in [Fallback::FallbackLocal, Fallback::RemoteRequired] {
            assert!(matches!(
                fallback.apply(PrimaryOutcome::Stopped),
                PrimaryOutcome::Stopped
            ));
            assert!(matches!(
                fallback.apply(PrimaryOutcome::Refused { why: "x".into() }),
                PrimaryOutcome::Refused { .. }
            ));
        }
    }

    /// A thin control plane's judging that no node took, or that could not
    /// even be queued, ends refused, never judged here (owner decision 3A).
    #[test]
    fn a_remote_required_judging_no_node_takes_is_refused_never_local() {
        let ledger = Ledger::new("remote_required");
        let dir = Scratch::new("remote-required");
        let primary = |fallback: Fallback| {
            Primary::new(
                PrimarySettings {
                    fallback,
                    believe_reject: false,
                    spool: Spool::Shared {
                        artifacts: dir.0.join("artifacts"),
                        results: dir.0.join("results"),
                    },
                    cargo_home: dir.0.join("cargo"),
                    queue_wait: Duration::from_millis(200),
                    every: Duration::from_millis(20),
                    limit: Duration::from_mins(1),
                },
                dir.0.join("work"),
            )
        };
        // Not even queued: a gate directory with no controller above it.
        let scenarios = dir.0.join("scenarios");
        std::fs::create_dir_all(&scenarios).unwrap();
        let request = PrimaryRequest {
            task: Some(7),
            whose: "task 7".to_string(),
            priority: None,
            prefix: "gate",
            judging_id: Some(JUDGING.to_string()),
            repo: &dir.0,
            base: BASE,
            candidate: CANDIDATE,
            scenarios: &scenarios,
            scenario: None,
            gate_env: &[],
            test_database: false,
            d6_border: None,
            required_labels: &[],
        };
        let never = || false;
        match primary(Fallback::RemoteRequired).judge(&ledger.store, &request, &never) {
            PrimaryOutcome::Refused { why } => assert!(why.contains("not queued"), "{why}"),
            other => panic!("judged here under RemoteRequired: {other:?}"),
        }
        assert!(matches!(
            primary(Fallback::FallbackLocal).judge(&ledger.store, &request, &never),
            PrimaryOutcome::Local { .. }
        ));
        // Queued, but no node leases it within the wait: taken back, and
        // refused rather than judged here.
        let remote_required = primary(Fallback::RemoteRequired);
        let job = enqueue(&ledger.store, &gate_job(JUDGING)).unwrap();
        let followed =
            remote_required.follow(&ledger.store, "task 7", &job, &job_inputs(), false, &never);
        match remote_required.settings.fallback.apply(followed) {
            PrimaryOutcome::Refused { why } => assert!(why.contains("taken back"), "{why}"),
            other => panic!("judged here under RemoteRequired: {other:?}"),
        }
        let row = ledger.store.remote_job(&job).unwrap().unwrap();
        assert_eq!(
            row.state(),
            RemoteJobState::FallbackLocal,
            "the ledger's take-back"
        );
    }

    /// AR-5C §3.1, §3.2 item 7: a grant carries the judging's flags (a red
    /// main's base check, an owner's candidate) and never the plane's own
    /// sizing; the node sets and sizes those itself.
    #[test]
    fn a_grant_carries_the_judgings_flags_and_never_the_planes_sizing() {
        let mut gate_env: Vec<(String, String)> = vec![
            ("SPAWN_GATE_BASE_CHECK".into(), "check-tests.sh".into()),
            ("SPAWN_GATE_RED_UNSOLVED".into(), "1".into()),
            ("SPAWN_GATE_OWNER_CANDIDATE".into(), "1".into()),
            ("SPAWN_GATE_IMPACTED_CRATES".into(), "spawn-cli".into()),
        ];
        gate_env.extend(NODE_SIZED_ENV.map(|name| (name.to_string(), "64".to_string())));
        let env = grant_env(&gate_env);
        assert_eq!(env["SPAWN_GATE_BASE_CHECK"], "check-tests.sh");
        assert_eq!(env["SPAWN_GATE_RED_UNSOLVED"], "1");
        assert_eq!(env["SPAWN_GATE_OWNER_CANDIDATE"], "1");
        assert_eq!(env["SPAWN_GATE_IMPACTED_CRATES"], "spawn-cli");
        for sized in NODE_SIZED_ENV {
            assert!(!env.contains_key(sized), "{sized} reaches the node");
        }
        // A grant naming the flags is one the node takes.
        let grant = Grant {
            v: 1,
            job_id: "gate-0123456789ab-k3x9q2ma".into(),
            lease_epoch: 1,
            node_id: "a".repeat(64),
            kind: JobKind::Gate,
            expires_ms: 1,
            attempt: None,
            cost: None,
            timeout_s: None,
            inputs: None,
            env: Some(env.into_iter().collect()),
            requires: None,
            artifact_urls: None,
        };
        grant.validate().unwrap();
        // Nothing else of the plane's environment rides along with them.
        let env = grant_env(&[("SPAWN_GATE_SLOT_PRIORITY".into(), "low".into())]);
        assert!(!env.contains_key("SPAWN_GATE_SLOT_PRIORITY"));
    }

    /// AR-5C §3.3 items 9 and 10 (decision D6): under `node-required` M3b
    /// is forced (unset, empty or 1) and anything else, 0 included, is a
    /// setting refused; a lease is awaited 1800 s unless set. `node` keeps
    /// M3a by default and its 30 s wait.
    #[test]
    fn node_required_forces_m3b_and_waits_half_an_hour_for_a_lease() {
        let dirs = [
            ("SPAWN_NODE_ARTIFACTS", "/a"),
            ("SPAWN_NODE_RESULTS", "/r"),
            ("CARGO_HOME", "/c"),
        ];
        let with = |extra: &[(&'static str, &'static str)]| {
            settings_of(&[dirs.as_slice(), extra].concat())
        };
        for reject in [None, Some(""), Some("1"), Some(" 1 ")] {
            let mut extra = vec![(GATE_REMOTE_ENV, "node-required")];
            if let Some(reject) = reject {
                extra.push((BELIEVE_REJECT_ENV, reject));
            }
            let on = with(extra.as_slice()).unwrap().expect("on");
            assert!(on.believe_reject, "{reject:?}: M3b under node-required");
            assert_eq!(on.queue_wait, REQUIRED_QUEUE_WAIT);
            assert_eq!(on.queue_wait, Duration::from_mins(30));
        }
        for refused in ["0", "yes", "true"] {
            let error = with(&[
                (GATE_REMOTE_ENV, "node-required"),
                (BELIEVE_REJECT_ENV, refused),
            ])
            .expect_err(refused);
            assert!(error.contains(BELIEVE_REJECT_ENV), "{error}");
        }
        let explicit = with(&[(GATE_REMOTE_ENV, "node-required"), (QUEUE_WAIT_ENV, "45")])
            .unwrap()
            .expect("on");
        assert_eq!(
            explicit.queue_wait,
            Duration::from_secs(45),
            "an explicit wait wins"
        );
        let node = with(&[(GATE_REMOTE_ENV, "node")]).unwrap().expect("on");
        assert!(!node.believe_reject, "M3a by default beside node");
        assert_eq!(node.queue_wait, DEFAULT_QUEUE_WAIT);
        let node_m3a = with(&[(GATE_REMOTE_ENV, "node"), (BELIEVE_REJECT_ENV, "0")]).unwrap();
        assert!(!node_m3a.expect("on").believe_reject);
    }

    /// Only a route that judges here lets anything of a gate run on this
    /// host (AR-5C §3.1 item 3).
    #[test]
    fn only_a_route_that_judges_here_runs_anything_of_a_gate_here() {
        let dir = Scratch::new("judges-here");
        let nodes = |fallback: Fallback| {
            Route::Nodes(Arc::new(Primary::new(
                PrimarySettings {
                    fallback,
                    believe_reject: true,
                    spool: Spool::Shared {
                        artifacts: dir.0.join("artifacts"),
                        results: dir.0.join("results"),
                    },
                    cargo_home: dir.0.join("cargo"),
                    queue_wait: Duration::from_secs(1),
                    every: Duration::from_millis(20),
                    limit: Duration::from_mins(1),
                },
                dir.0.join("work"),
            )))
        };
        assert!(Route::Here.judges_here());
        assert!(nodes(Fallback::FallbackLocal).judges_here());
        assert!(!nodes(Fallback::RemoteRequired).judges_here());
        assert!(!Route::Refused("x".into()).judges_here());
        // And what does not judge here refuses: the two agree.
        for route in [nodes(Fallback::RemoteRequired), Route::Refused("x".into())] {
            assert!(route.refusal("a gate").is_some());
        }
        assert!(nodes(Fallback::FallbackLocal).refusal("a gate").is_none());
    }

    // --- R2 finding 2: packaged gate target parsing and arch eligibility ---

    /// A 64-byte ELF header probe with the given class, data encoding and
    /// `e_machine` (all multi-byte fields little-endian, as on Linux).
    fn elf_header(machine: u16, class: u8, data: u8) -> Vec<u8> {
        let mut h = vec![0u8; GATE_HEADER_PROBE];
        h[0..4].copy_from_slice(&[0x7f, b'E', b'L', b'F']);
        h[4] = class;
        h[5] = data;
        h[18..20].copy_from_slice(&machine.to_le_bytes());
        h
    }

    /// A thin Mach-O header with the given on-disk magic word and cputype.
    /// `fields_big_endian` picks the cputype byte order (the magic word
    /// itself is always written as the raw `u32` the parser reads).
    fn macho_header(magic_le: u32, cputype: u32, fields_big_endian: bool, is_64: bool) -> Vec<u8> {
        let mut h = vec![0u8; if is_64 { 32 } else { 28 }];
        h[0..4].copy_from_slice(&magic_le.to_le_bytes());
        h[4..8].copy_from_slice(&if fields_big_endian {
            cputype.to_be_bytes()
        } else {
            cputype.to_le_bytes()
        });
        h
    }

    /// A registered worker node advertising the given platform holds.
    fn worker_spec(arch: Option<&str>, os: Option<&str>) -> NodeSpec {
        NodeSpec {
            v: VERSION,
            name: "worker-arch-test".into(),
            cell_id: "cell-arch-test".into(),
            labels: vec![],
            resources_total: Resources {
                cores: 2,
                mem_mb: 4096,
                disk_mb: 65_536,
            },
            capacities_total: OrderedMap::default(),
            tmpfs_budget_mb: 8192,
            holds: Holds {
                arch: arch.map(str::to_owned),
                os: os.map(str::to_owned),
                ..Holds::default()
            },
            versions: None,
        }
    }

    #[test]
    fn parses_elf_gate_targets_for_x86_64_and_aarch64() {
        let x86 = parse_packed_gate_target(&elf_header(EM_X86_64, ELFCLASS64, ELFDATA2LSB))
            .expect("x86_64 ELF");
        assert_eq!(
            x86,
            PackedGateTarget {
                os: GateTargetOs::Linux,
                arch: GateTargetArch::X86_64,
            }
        );
        assert_eq!(gate_target_requires(x86)["arch"], "x86_64");
        assert_eq!(gate_target_requires(x86)["os"], "linux");

        let arm = parse_packed_gate_target(&elf_header(EM_AARCH64, ELFCLASS64, ELFDATA2LSB))
            .expect("aarch64 ELF");
        assert_eq!(
            arm,
            PackedGateTarget {
                os: GateTargetOs::Linux,
                arch: GateTargetArch::Aarch64,
            }
        );
        assert_eq!(gate_target_requires(arm)["arch"], "aarch64");
    }

    #[test]
    fn parses_macho_gate_targets_in_both_header_byte_orders() {
        // Little-endian thin MH_MAGIC_64 with CPU_TYPE_X86_64.
        let x86 =
            parse_packed_gate_target(&macho_header(MH_MAGIC_64, CPU_TYPE_X86_64, false, true))
                .expect("x86_64 Mach-O");
        assert_eq!(x86.os, GateTargetOs::MacOs);
        assert_eq!(x86.arch, GateTargetArch::X86_64);

        // Apple Silicon: MH_MAGIC_64 + CPU_TYPE_ARM64.
        let arm = parse_packed_gate_target(&macho_header(MH_MAGIC_64, CPU_TYPE_ARM64, false, true))
            .expect("arm64 Mach-O");
        assert_eq!(arm.arch, GateTargetArch::Aarch64);

        // A big-endian-header Mach-O (MH_CIGAM_64 on disk) with a
        // byte-swapped cputype must parse to the same target.
        let swapped =
            parse_packed_gate_target(&macho_header(MH_CIGAM_64, CPU_TYPE_ARM64, true, true))
                .expect("byte-swapped arm64 Mach-O");
        assert_eq!(swapped, arm);

        // 32-bit thin Mach-O magics are recognized but refused.
        let x86_32 = macho_header(MH_MAGIC, CPU_TYPE_X86, false, false);
        assert!(
            parse_packed_gate_target(&x86_32)
                .unwrap_err()
                .contains("32-bit x86")
        );
        let arm_32 = macho_header(MH_CIGAM, CPU_TYPE_ARM, true, false);
        assert!(
            parse_packed_gate_target(&arm_32)
                .unwrap_err()
                .contains("32-bit Arm")
        );
    }

    #[test]
    fn fat_macho_single_slice_is_accepted_but_universal_is_refused() {
        // One big-endian fat slice: x86_64 at entry offset 8.
        let mut fat = vec![0u8; 48];
        fat[0..4].copy_from_slice(&FAT_MAGIC_BE);
        fat[4..8].copy_from_slice(&1u32.to_be_bytes());
        fat[8..12].copy_from_slice(&CPU_TYPE_X86_64.to_be_bytes());
        let one = parse_packed_gate_target(&fat).expect("single-slice fat Mach-O");
        assert_eq!(one.arch, GateTargetArch::X86_64);

        // Two slices (x86_64 then arm64): a universal binary the single
        // bin/spawn-gate slot cannot constrain.
        let mut universal = vec![0u8; 64];
        universal[0..4].copy_from_slice(&FAT_MAGIC_BE);
        universal[4..8].copy_from_slice(&2u32.to_be_bytes());
        universal[8..12].copy_from_slice(&CPU_TYPE_X86_64.to_be_bytes());
        universal[28..32].copy_from_slice(&CPU_TYPE_ARM64.to_be_bytes());
        let err = parse_packed_gate_target(&universal).unwrap_err();
        assert!(err.contains("universal"), "{err}");
        assert!(err.contains("bin/spawn-gate-<os>-<arch>"), "{err}");
    }

    #[test]
    fn gate_target_parser_fails_closed_on_truncated_or_unknown_bytes() {
        assert!(parse_packed_gate_target(&[0x7f, b'E', b'L']).is_err());
        let garbage = b"#!/bin/sh\necho not an executable\n";
        assert!(parse_packed_gate_target(garbage).is_err());
        // ELF magic but 32-bit class.
        assert!(
            parse_packed_gate_target(&elf_header(EM_X86_64, ELFCLASS32, ELFDATA2LSB))
                .unwrap_err()
                .contains("32-bit ELF")
        );
        // ELF64 but big-endian encoding.
        assert!(
            parse_packed_gate_target(&elf_header(EM_X86_64, ELFCLASS64, ELFDATA2MSB))
                .unwrap_err()
                .contains("big-endian")
        );
        // ELF64 little-endian with an unknown machine number.
        assert!(
            parse_packed_gate_target(&elf_header(999, ELFCLASS64, ELFDATA2LSB))
                .unwrap_err()
                .contains("unsupported ELF machine 999")
        );
        // Mach-O magic with an unknown cputype.
        let weird = macho_header(MH_MAGIC_64, 0x_dead_beef, false, true);
        assert!(
            parse_packed_gate_target(&weird)
                .unwrap_err()
                .contains("unsupported Mach-O cputype")
        );
    }

    #[test]
    fn incompatible_arch_worker_is_ineligible_for_a_single_arch_packed_gate() {
        let x86_gate = PackedGateTarget {
            os: GateTargetOs::Linux,
            arch: GateTargetArch::X86_64,
        };
        // The matching worker is eligible.
        assert!(node_matches_packed_gate(
            &worker_spec(Some("x86_64"), Some("linux")),
            x86_gate
        ));
        // An aarch64 worker is NOT eligible for the x86_64 controller.
        assert!(!node_matches_packed_gate(
            &worker_spec(Some("aarch64"), Some("linux")),
            x86_gate
        ));
        // Architecture match alone is insufficient: the OS must match too.
        assert!(!node_matches_packed_gate(
            &worker_spec(Some("x86_64"), Some("macos")),
            x86_gate
        ));
        // An older agent that never advertised platform holds is fail-closed.
        assert!(!node_matches_packed_gate(
            &worker_spec(None, None),
            x86_gate
        ));

        // The symmetric case for an aarch64-packed controller.
        let arm_gate = PackedGateTarget {
            os: GateTargetOs::Linux,
            arch: GateTargetArch::Aarch64,
        };
        assert!(node_matches_packed_gate(
            &worker_spec(Some("aarch64"), Some("linux")),
            arm_gate
        ));
        assert!(!node_matches_packed_gate(
            &worker_spec(Some("x86_64"), Some("linux")),
            arm_gate
        ));

        // The requirement map the queue enforces is exactly the node holds
        // shape the predicate reads.
        let requires = gate_target_requires(x86_gate);
        let held = serde_json::to_value(&worker_spec(Some("x86_64"), Some("linux")).holds).unwrap();
        for (key, value) in &requires {
            assert_eq!(held[key], *value, "holds.{key} must equal requires.{key}");
        }
    }

    /// A default spawn-node worker: platform is published only as labels and
    /// `holds` carries the environment digests, exactly what the R3 P1 #3
    /// effective-holds derivation exists for.
    fn label_worker_spec(labels: &[&str]) -> NodeSpec {
        NodeSpec {
            v: VERSION,
            name: "worker-label-test".into(),
            cell_id: "cell-label-test".into(),
            labels: labels.iter().map(|s| (*s).to_string()).collect(),
            resources_total: Resources {
                cores: 2,
                mem_mb: 4096,
                disk_mb: 65_536,
            },
            capacities_total: OrderedMap::default(),
            tmpfs_budget_mb: 8192,
            holds: Holds {
                pg: Some("17".into()),
                toolchain: Some("1.95.0".into()),
                ..Holds::default()
            },
            versions: None,
        }
    }

    #[test]
    fn label_only_workers_match_packed_gate_via_effective_holds() {
        let x86_gate = PackedGateTarget {
            os: GateTargetOs::Linux,
            arch: GateTargetArch::X86_64,
        };
        let arm_gate = PackedGateTarget {
            os: GateTargetOs::Linux,
            arch: GateTargetArch::Aarch64,
        };
        let mac_arm_gate = PackedGateTarget {
            os: GateTargetOs::MacOs,
            arch: GateTargetArch::Aarch64,
        };

        // The stock default-node label shapes derive the exact gate grammar.
        assert!(node_matches_packed_gate(
            &label_worker_spec(&["linux", "x86_64"]),
            x86_gate
        ));
        assert!(node_matches_packed_gate(
            &label_worker_spec(&["linux", "amd64"]),
            x86_gate
        ));
        assert!(node_matches_packed_gate(
            &label_worker_spec(&["linux", "aarch64"]),
            arm_gate
        ));
        assert!(node_matches_packed_gate(
            &label_worker_spec(&["darwin", "arm64"]),
            mac_arm_gate
        ));
        assert!(node_matches_packed_gate(
            &label_worker_spec(&["macos", "aarch64"]),
            mac_arm_gate
        ));

        // Cross-family mismatches are excluded.
        assert!(!node_matches_packed_gate(
            &label_worker_spec(&["linux", "aarch64"]),
            x86_gate
        ));
        assert!(!node_matches_packed_gate(
            &label_worker_spec(&["darwin", "aarch64"]),
            x86_gate
        ));

        // Conflicting label families and missing platform labels fail closed.
        assert!(!node_matches_packed_gate(
            &label_worker_spec(&["linux", "x86_64", "aarch64"]),
            x86_gate
        ));
        assert!(!node_matches_packed_gate(
            &label_worker_spec(&["macos", "arm64", "amd64"]),
            mac_arm_gate
        ));
        assert!(!node_matches_packed_gate(&label_worker_spec(&[]), x86_gate));
        assert!(!node_matches_packed_gate(
            &label_worker_spec(&["registry-r1"]),
            x86_gate
        ));

        // Explicit holds still win over contradictory labels (the SQL helper
        // fills only absent keys).
        let mut explicit = label_worker_spec(&["linux", "x86_64"]);
        explicit.holds.os = Some("macos".into());
        explicit.holds.arch = Some("aarch64".into());
        assert!(node_matches_packed_gate(&explicit, mac_arm_gate));
        assert!(!node_matches_packed_gate(&explicit, x86_gate));
    }

    #[test]
    fn packaged_gate_requires_reads_the_controller_binary_and_fails_closed() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = Scratch::new("gate-arch-requires");
        let ctl = dir.0.join("ctl");
        std::fs::create_dir_all(ctl.join("bin")).unwrap();

        // No packaged gate: no arch requirements (older controller layout).
        assert_eq!(packaged_gate_requires(&ctl).unwrap(), None);

        // A real crafted x86_64 ELF probe at bin/spawn-gate wires the keys.
        // It must be executable: the resolver's strict predicate and the
        // CR P1 #2 aggregation both reject a present non-executable slot
        // before header aggregation.
        let legacy_gate = ctl.join("bin/spawn-gate");
        std::fs::write(&legacy_gate, elf_header(EM_X86_64, ELFCLASS64, ELFDATA2LSB)).unwrap();
        std::fs::set_permissions(&legacy_gate, std::fs::Permissions::from_mode(0o755)).unwrap();
        let requires = packaged_gate_requires(&ctl)
            .unwrap()
            .expect("a present gate yields requirements");
        assert_eq!(requires.get("os").map(String::as_str), Some("linux"));
        assert_eq!(requires.get("arch").map(String::as_str), Some("x86_64"));

        // A present but non-executable valid ELF fails the executable gate
        // even though its header parses (CR P1 #2: a 0644 named slot must
        // not contribute placement the node resolver would reject).
        std::fs::set_permissions(&legacy_gate, std::fs::Permissions::from_mode(0o644)).unwrap();
        let err = packaged_gate_requires(&ctl).unwrap_err();
        assert!(err.contains("not executable (mode 0644)"), "{err}");
        std::fs::set_permissions(&legacy_gate, std::fs::Permissions::from_mode(0o755)).unwrap();

        // A present but unparseable binary fails closed instead of dropping
        // the constraint.
        std::fs::write(&legacy_gate, b"this is not an executable header").unwrap();
        let err = packaged_gate_requires(&ctl).unwrap_err();
        assert!(
            err.contains("cannot determine the packaged spawn-gate target"),
            "{err}"
        );

        // A symlink at bin/spawn-gate is refused by the no-follow opener.
        std::fs::remove_file(&legacy_gate).unwrap();
        std::os::unix::fs::symlink("/etc/hosts", ctl.join("bin/spawn-gate")).unwrap();
        assert!(packaged_gate_requires(&ctl).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn artifacts_pack_handles_long_paths_deterministically_with_pax() {
        use std::os::unix::fs::PermissionsExt;

        let dir = Scratch::new("pax-long-path");
        let artifacts = Artifacts::new(dir.0.join("artifacts"));

        let top = "a".repeat(95);
        let mid = "b".repeat(95);
        let payload = b"#!/bin/sh\necho pax-long-path-ok\n";

        let make_tree = |root: &Path| {
            let nested = root.join(&top).join(&mid);
            std::fs::create_dir_all(&nested).unwrap();
            let file = nested.join("long_scenario.sh");
            std::fs::write(&file, payload).unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        };

        let src_a = dir.0.join("src-a");
        let src_b = dir.0.join("src-b");
        make_tree(&src_a);
        // Space out writes slightly to confirm mtime/atime/ctime/PID stripping keeps PAX reproducible.
        std::thread::sleep(std::time::Duration::from_millis(15));
        make_tree(&src_b);

        let members = [PathBuf::from(&top)];
        let first = artifacts.pack(&src_a, &members, &|| false).unwrap();
        // Pack from a separate directory and fresh store so tar executes again cleanly.
        let artifacts_b = Artifacts::new(dir.0.join("artifacts-b"));
        let second = artifacts_b.pack(&src_b, &members, &|| false).unwrap();
        assert_eq!(
            first.digest, second.digest,
            "deterministic pax archive digest must match across copies and timestamps"
        );
        assert_eq!(first.size, second.size);

        let tar_path = artifacts.path_of(&first.digest);
        let listing = tar_list(&tar_path);
        assert!(
            listing
                .iter()
                .any(|line| line.starts_with("-rwxr-xr-x 0/0 ")
                    && line.ends_with("long_scenario.sh")),
            "expected executable long_scenario.sh owned by 0/0: {listing:?}"
        );

        let unpacked = dir.0.join("unpacked");
        std::fs::create_dir_all(&unpacked).unwrap();
        let status = Command::new("tar")
            .args(["-xpf"])
            .arg(&tar_path)
            .arg("-C")
            .arg(&unpacked)
            .status()
            .unwrap();
        assert!(status.success());
        let extracted = unpacked.join(&top).join(&mid).join("long_scenario.sh");
        assert_eq!(std::fs::read(&extracted).unwrap(), payload);
        let mode = std::fs::metadata(&extracted).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);
    }

    // --- R8: the three-slot multi-arch gate contract (key v3 + requires) ---

    fn linux_gate_target(arch: GateTargetArch) -> PackedGateTarget {
        PackedGateTarget {
            os: GateTargetOs::Linux,
            arch,
        }
    }

    fn macos_gate_target(arch: GateTargetArch) -> PackedGateTarget {
        PackedGateTarget {
            os: GateTargetOs::MacOs,
            arch,
        }
    }

    /// Build a validated, executable observation for a slot/target pair —
    /// the shape [`read_gate_slot_observations`] produces for a 0755 slot.
    fn gate_obs(slot: GateSlot, target: PackedGateTarget) -> GateSlotObservation {
        GateSlotObservation {
            slot,
            target,
            mode: 0o755,
        }
    }

    /// Build an observation with an explicit mode, for the non-executable
    /// and mode-contract regression arms (CR P1 #2).
    fn gate_obs_mode(slot: GateSlot, target: PackedGateTarget, mode: u32) -> GateSlotObservation {
        GateSlotObservation { slot, target, mode }
    }

    #[test]
    #[allow(clippy::too_many_lines)] // one truth-table matrix; every placement/refusal arm is asserted case by case
    fn aggregate_gate_requires_truth_table_for_the_three_slot_contract() {
        let legacy = GATE_SLOTS[0];
        let x86_slot = GATE_SLOTS[1];
        let arm_slot = GATE_SLOTS[2];
        let linux_x86 = linux_gate_target(GateTargetArch::X86_64);
        let linux_arm = linux_gate_target(GateTargetArch::Aarch64);
        let mac_x86 = macos_gate_target(GateTargetArch::X86_64);
        let mac_arm = macos_gate_target(GateTargetArch::Aarch64);

        // No slot present: an older controller keeps the pre-R2 requirement
        // set (`None` means "no requires" at the call site).
        assert_eq!(aggregate_gate_requires(&[]).unwrap(), None);

        // The production dual-arch generation: the legacy host-native x86_64
        // slot plus both pinned named slots -> placement on ANY Linux node
        // (the node-side gate-bin.sh selects the matching slot).
        let dual_linux = vec![
            gate_obs(legacy, linux_x86),
            gate_obs(x86_slot, linux_x86),
            gate_obs(arm_slot, linux_arm),
        ];
        assert_eq!(
            aggregate_gate_requires(&dual_linux).unwrap(),
            Some(std::collections::BTreeMap::from([(
                "os".to_string(),
                "linux".to_string()
            )]))
        );

        // x86_64-only set (legacy and the x86 named slot agree).
        let x86_only = vec![gate_obs(legacy, linux_x86), gate_obs(x86_slot, linux_x86)];
        assert_eq!(
            aggregate_gate_requires(&x86_only).unwrap(),
            Some(std::collections::BTreeMap::from([
                ("os".to_string(), "linux".to_string()),
                ("arch".to_string(), "x86_64".to_string()),
            ]))
        );

        // A single aarch64 named slot constrains to aarch64 Linux nodes.
        let arm_only = vec![gate_obs(arm_slot, linux_arm)];
        assert_eq!(
            aggregate_gate_requires(&arm_only).unwrap(),
            Some(std::collections::BTreeMap::from([
                ("os".to_string(), "linux".to_string()),
                ("arch".to_string(), "aarch64".to_string()),
            ]))
        );

        // A single macOS legacy positional keeps the exact os/arch pair.
        let mac_only = vec![gate_obs(legacy, mac_x86)];
        assert_eq!(
            aggregate_gate_requires(&mac_only).unwrap(),
            Some(std::collections::BTreeMap::from([
                ("os".to_string(), "macos".to_string()),
                ("arch".to_string(), "x86_64".to_string()),
            ]))
        );

        // A per-arch filename must name exactly the header's target; every
        // contradiction fails closed and names the offending slot.
        let mismatch_x86 = vec![gate_obs(x86_slot, linux_arm)];
        let err = aggregate_gate_requires(&mismatch_x86).unwrap_err();
        assert!(
            err.contains(
                "bin/spawn-gate-linux-x86_64: the slot filename names linux-x86_64 \
                 but its header is linux/aarch64"
            ),
            "{err}"
        );
        let mismatch_arm = vec![gate_obs(arm_slot, linux_x86)];
        let err = aggregate_gate_requires(&mismatch_arm).unwrap_err();
        assert!(
            err.contains(
                "bin/spawn-gate-linux-aarch64: the slot filename names linux-aarch64 \
                 but its header is linux/x86_64"
            ),
            "{err}"
        );
        // A Mach-O header inside a linux-named slot reports the real OS.
        let mismatch_os = vec![gate_obs(x86_slot, mac_arm)];
        let err = aggregate_gate_requires(&mismatch_os).unwrap_err();
        assert!(
            err.contains("names linux-x86_64 but its header is macos/aarch64"),
            "{err}"
        );

        // Mixing OS families in one generation is contradictory.
        let mixed_os = vec![
            gate_obs(legacy, mac_x86),
            gate_obs(x86_slot, linux_x86),
            gate_obs(arm_slot, linux_arm),
        ];
        let err = aggregate_gate_requires(&mixed_os).unwrap_err();
        assert!(err.contains("mix operating systems"), "{err}");
        assert!(err.contains("bin/spawn-gate=macos/x86_64"), "{err}");
        assert!(
            err.contains("bin/spawn-gate-linux-aarch64=linux/aarch64"),
            "{err}"
        );

        // Mixing macOS architectures is rejected too (defensive branch; the
        // shipped GATE_SLOTS table cannot reach it because the named slots
        // are Linux-only and the filename check fires first).
        let mixed_mac_arch = vec![gate_obs(legacy, mac_x86), gate_obs(legacy, mac_arm)];
        let err = aggregate_gate_requires(&mixed_mac_arch).unwrap_err();
        assert!(err.contains("mix macOS architectures"), "{err}");

        // CR P1 #2: a present named slot whose mode lacks every execute bit
        // is rejected even though its ELF header is valid — the node
        // resolver's strict regular/executable predicate would refuse it,
        // and counting its header arch previously collapsed placement.
        let nonexec_x86 = vec![gate_obs_mode(x86_slot, linux_x86, 0o644)];
        let err = aggregate_gate_requires(&nonexec_x86).unwrap_err();
        assert!(
            err.contains(
                "bin/spawn-gate-linux-x86_64: gate slot is present but not executable \
                         (mode 0644)"
            ),
            "{err}"
        );
        let nonexec_arm_in_pair = vec![
            gate_obs(x86_slot, linux_x86),
            gate_obs_mode(arm_slot, linux_arm, 0o600),
        ];
        let err = aggregate_gate_requires(&nonexec_arm_in_pair).unwrap_err();
        assert!(err.contains("not executable (mode 0600)"), "{err}");

        // CR P1 #2: an x86_64 legacy gate plus only the aarch64 NAMED slot
        // spans two Linux header architectures but lacks the complete
        // executable named pair (no bin/spawn-gate-linux-x86_64). The old
        // distinct-arch count emitted {"os":"linux"}; it must now fail
        // closed naming both required named slots.
        let legacy_x86_plus_arm_named =
            vec![gate_obs(legacy, linux_x86), gate_obs(arm_slot, linux_arm)];
        let err = aggregate_gate_requires(&legacy_x86_plus_arm_named).unwrap_err();
        assert!(err.contains("span multiple Linux architectures"), "{err}");
        assert!(err.contains("without the complete"), "{err}");
        assert!(
            err.contains("bin/spawn-gate-linux-x86_64 and bin/spawn-gate-linux-aarch64"),
            "{err}"
        );

        // The complete executable named pair alone (no legacy positional) is
        // sufficient for Linux-wide placement: placement is derived from the
        // exact validated named-slot inputs the pack carries.
        let named_pair_only = vec![gate_obs(x86_slot, linux_x86), gate_obs(arm_slot, linux_arm)];
        assert_eq!(
            aggregate_gate_requires(&named_pair_only).unwrap(),
            Some(std::collections::BTreeMap::from([(
                "os".to_string(),
                "linux".to_string()
            )]))
        );

        // The full three-slot production set with the x86 named slot
        // non-executable fails the executable gate before the pair rule.
        let full_with_nonexec_x86 = vec![
            gate_obs(legacy, linux_x86),
            gate_obs_mode(x86_slot, linux_x86, 0o644),
            gate_obs(arm_slot, linux_arm),
        ];
        let err = aggregate_gate_requires(&full_with_nonexec_x86).unwrap_err();
        assert!(err.contains("not executable (mode 0644)"), "{err}");
    }

    #[test]
    fn packaged_gate_requires_aggregates_the_three_packed_slots() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = Scratch::new("gate-slots-requires");
        let ctl = dir.0.join("ctl");
        std::fs::create_dir_all(ctl.join("bin")).unwrap();
        std::fs::create_dir_all(ctl.join("deploy/gate")).unwrap();

        // Every planted slot is a regular executable file, exactly as
        // deploy/controller.sh installs them (0755 before the read-only
        // pass); the CR P1 #2 mode arm below flips one to 0644.
        let write_slot = |name: &str, bytes: Vec<u8>| {
            let path = ctl.join("bin").join(name);
            std::fs::write(&path, bytes).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let x86_elf = || elf_header(EM_X86_64, ELFCLASS64, ELFDATA2LSB);
        let arm_elf = || elf_header(EM_AARCH64, ELFCLASS64, ELFDATA2LSB);

        // The full current contract: legacy host-native x86_64 plus both
        // pinned per-arch Linux slots and the tracked pin manifest.
        write_slot("spawn-gate", x86_elf());
        write_slot("spawn-gate-linux-x86_64", x86_elf());
        write_slot("spawn-gate-linux-aarch64", arm_elf());
        std::fs::write(
            ctl.join("deploy/gate/pin-manifest.json"),
            br#"{"schema":1,"version":"v0.1.0","assets":[]}"#,
        )
        .unwrap();

        let requires = packaged_gate_requires(&ctl)
            .unwrap()
            .expect("the three slots yield requirements");
        assert_eq!(
            requires,
            std::collections::BTreeMap::from([("os".to_string(), "linux".to_string())]),
            "a dual-arch generation places on any Linux node"
        );

        // CR P1 #2 filesystem arm: a 0644 x86 named slot with a valid ELF
        // header is read through the opener, its mode recorded, and the
        // aggregation fails closed naming the mode — the same slot the node
        // resolver rejects as non-executable.
        let x86_named = ctl.join("bin/spawn-gate-linux-x86_64");
        std::fs::set_permissions(&x86_named, std::fs::Permissions::from_mode(0o644)).unwrap();
        let err = packaged_gate_requires(&ctl).unwrap_err();
        assert!(
            err.contains(
                "bin/spawn-gate-linux-x86_64: gate slot is present but not executable \
                         (mode 0644)"
            ),
            "{err}"
        );
        std::fs::set_permissions(&x86_named, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            packaged_gate_requires(&ctl)
                .unwrap()
                .expect("restoring exec bits restores the dual-arch requirement"),
            std::collections::BTreeMap::from([("os".to_string(), "linux".to_string())])
        );

        // Dropping the aarch64 named slot leaves the x86_64 constraint.
        std::fs::remove_file(ctl.join("bin/spawn-gate-linux-aarch64")).unwrap();
        let requires = packaged_gate_requires(&ctl)
            .unwrap()
            .expect("the x86 set yields requirements");
        assert_eq!(requires.get("os").map(String::as_str), Some("linux"));
        assert_eq!(requires.get("arch").map(String::as_str), Some("x86_64"));

        // An aarch64-only named slot constrains to aarch64.
        std::fs::remove_file(ctl.join("bin/spawn-gate")).unwrap();
        std::fs::remove_file(ctl.join("bin/spawn-gate-linux-x86_64")).unwrap();
        write_slot("spawn-gate-linux-aarch64", arm_elf());
        let requires = packaged_gate_requires(&ctl)
            .unwrap()
            .expect("the arm set yields requirements");
        assert_eq!(requires.get("arch").map(String::as_str), Some("aarch64"));

        // CR P1 #2 partial-pair filesystem arm: the x86_64 legacy gate plus
        // the aarch64 named slot (the x86 named slot is absent) must not
        // collapse to Linux-wide placement.
        write_slot("spawn-gate", x86_elf());
        let err = packaged_gate_requires(&ctl).unwrap_err();
        assert!(err.contains("span multiple Linux architectures"), "{err}");
        assert!(err.contains("complete executable named pair"), "{err}");
        std::fs::remove_file(ctl.join("bin/spawn-gate")).unwrap();

        // A filename/header mismatch fails closed and names the slot.
        write_slot("spawn-gate-linux-x86_64", arm_elf());
        let err = packaged_gate_requires(&ctl).unwrap_err();
        assert!(
            err.contains(
                "bin/spawn-gate-linux-x86_64: the slot filename names linux-x86_64 \
                 but its header is linux/aarch64"
            ),
            "{err}"
        );

        // A mixed-OS set (a Mach-O legacy slot beside Linux named slots)
        // fails closed.
        std::fs::remove_file(ctl.join("bin/spawn-gate-linux-x86_64")).unwrap();
        write_slot(
            "spawn-gate",
            macho_header(MH_MAGIC_64, CPU_TYPE_X86_64, false, true),
        );
        write_slot("spawn-gate-linux-x86_64", x86_elf());
        let err = packaged_gate_requires(&ctl).unwrap_err();
        assert!(err.contains("mix operating systems"), "{err}");

        // A symlinked per-arch slot is refused by the no-follow opener.
        std::fs::remove_file(ctl.join("bin/spawn-gate-linux-aarch64")).unwrap();
        std::os::unix::fs::symlink("/etc/hosts", ctl.join("bin/spawn-gate-linux-aarch64")).unwrap();
        assert!(packaged_gate_requires(&ctl).is_err());
    }

    #[test]
    #[allow(clippy::too_many_lines)] // full v4 key matrix: three slots + manifest, per-field invalidation and restore arms
    fn controller_pack_key_v4_covers_all_three_gate_slots_and_manifest() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = Scratch::new("gate-slots-key-v4");
        let ctl = controller(&dir.0);
        let artifacts = Artifacts::new(dir.0.join("artifacts"));
        let at = Path::new("rsi/scenarios");
        let scenarios = ctl.join("rsi/scenarios");
        let digest = super::super::inputs::scenarios_sha256(&scenarios).unwrap();
        let key_of = || {
            controller_pack_key(&ctl, CONTROLLER, &scenarios, at, &digest)
                .expect("the v4 key is computable")
        };

        let members = [
            "bin/spawn-gate",
            "bin/spawn-gate-linux-x86_64",
            "bin/spawn-gate-linux-aarch64",
            "deploy/gate/pin-manifest.json",
        ];

        // A bare controller: every slot and the manifest are absent. The v4
        // key stream still yields a deterministic 64-hex absent-marker key
        // (the key function reads descriptors and tolerates absence), but the
        // PR #559 fail-closed pack refuses to ship a gate-less controller:
        // the error names every missing slot. The full set planted below then
        // exercises the positive v4 coverage and the final removal restores
        // this same `key_absent`.
        let key_absent = key_of();
        assert_eq!(key_absent.len(), 64);
        let bare_error = artifacts
            .controller_pack(&ctl, &scenarios, at, None, &|| false)
            .unwrap_err();
        assert!(
            bare_error.contains("carries no gate binary"),
            "the bare controller pack must fail closed: {bare_error}"
        );
        for slot in [
            "bin/spawn-gate",
            "bin/spawn-gate-linux-x86_64",
            "bin/spawn-gate-linux-aarch64",
        ] {
            assert!(
                bare_error.contains(slot),
                "the missing-gate diagnostic names {slot}: {bare_error}"
            );
        }

        // Plant the full multi-arch gate set exactly as deploy.sh fetches and
        // controller.sh installs it: three regular executable ELF slots plus
        // the tracked pin manifest. The probes carry valid ELF headers so the
        // verify pass's target parse succeeds; distinct suffixes make the
        // three digests distinct.
        let bin = ctl.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let deploy_gate = ctl.join("deploy/gate");
        std::fs::create_dir_all(&deploy_gate).unwrap();
        let mut legacy_bytes = elf_header(62, 2, 1);
        legacy_bytes.extend_from_slice(b"-cr2-key-v4-legacy-slot-7f3a9c\n");
        let mut x86_bytes = elf_header(62, 2, 1);
        x86_bytes.extend_from_slice(b"-cr2-key-v4-x86_64-slot-8b2d1e\n");
        let mut arm_bytes = elf_header(183, 2, 1);
        arm_bytes.extend_from_slice(b"-cr2-key-v4-aarch64-slot-9c4f07\n");
        // CR P1 #1 / CR2 P2 #6: packing named slots requires the strict
        // closed-domain pin manifest whose exact size/SHA-256 pins match the
        // planted named copies. Derive the spawn-gate pins from the planted
        // bytes and use the shipped spawn-check pins via the helper.
        let (x86_sha, x86_size) = hash_reader(&mut &x86_bytes[..]).unwrap();
        let (arm_sha, arm_size) = hash_reader(&mut &arm_bytes[..]).unwrap();
        let manifest_bytes = cr2_pin_manifest(&x86_sha, x86_size, &arm_sha, arm_size);
        for (name, bytes) in [
            ("spawn-gate", &legacy_bytes[..]),
            ("spawn-gate-linux-x86_64", &x86_bytes[..]),
            ("spawn-gate-linux-aarch64", &arm_bytes[..]),
        ] {
            let path = bin.join(name);
            std::fs::write(&path, bytes).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let manifest = deploy_gate.join("pin-manifest.json");
        std::fs::write(&manifest, &manifest_bytes).unwrap();
        std::fs::set_permissions(&manifest, std::fs::Permissions::from_mode(0o644)).unwrap();

        let key_all = key_of();
        assert_ne!(key_all, key_absent, "the gate set changes the v4 key");
        let key_v3 =
            controller_pack_key_legacy_v3(&ctl, CONTROLLER, &scenarios, at, &digest).unwrap();
        assert_ne!(
            key_all, key_v3,
            "the CR2 v4 domain label separates the key namespace from v3"
        );
        let (key_packed, published) = keyed_pack(&artifacts, &ctl, at);
        assert_eq!(key_packed, key_all, "the pack is keyed by the v4 key");
        let pack_path = artifacts.path_of(&published.digest);
        let listing = tar_list(&pack_path);
        let packed_names = names(&listing);
        for member in members {
            assert!(
                packed_names.contains(&member.to_string()),
                "the pack carries {member}: {listing:?}"
            );
        }
        // The stage's owner-write chmod normalizes executable slots to 0755;
        // the non-executable manifest keeps 0644. Every member's bytes are
        // the planted bytes.
        for (member, mode_prefix, expected) in [
            ("bin/spawn-gate", "-rwxr-xr-x", &legacy_bytes[..]),
            ("bin/spawn-gate-linux-x86_64", "-rwxr-xr-x", &x86_bytes[..]),
            ("bin/spawn-gate-linux-aarch64", "-rwxr-xr-x", &arm_bytes[..]),
            (
                "deploy/gate/pin-manifest.json",
                "-rw-r--r--",
                &manifest_bytes[..],
            ),
        ] {
            let line = listing
                .iter()
                .find(|line| line.ends_with(member))
                .unwrap_or_else(|| panic!("{member} present in {listing:?}"));
            assert!(line.starts_with(mode_prefix), "{member} mode line: {line}");
            let extracted = Command::new("tar")
                .args(["-xOf"])
                .arg(&pack_path)
                .arg(member)
                .output()
                .unwrap();
            assert!(extracted.status.success(), "extract {member}");
            assert_eq!(extracted.stdout, expected, "{member} packed bytes");
        }

        // Each slot and the manifest independently invalidate the key via
        // bytes, mode and presence; restoring the exact descriptor restores
        // the key.
        std::fs::write(bin.join("spawn-gate"), b"#!/bin/sh\necho legacy-changed\n").unwrap();
        assert_ne!(key_of(), key_all, "legacy bytes invalidate the key");
        std::fs::write(bin.join("spawn-gate"), &legacy_bytes).unwrap();
        assert_eq!(key_of(), key_all, "restoring legacy bytes restores the key");

        std::fs::set_permissions(
            bin.join("spawn-gate-linux-x86_64"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        assert_ne!(key_of(), key_all, "x86 slot mode invalidates the key");
        std::fs::set_permissions(
            bin.join("spawn-gate-linux-x86_64"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        assert_eq!(key_of(), key_all, "restoring x86 mode restores the key");

        std::fs::write(
            bin.join("spawn-gate-linux-aarch64"),
            b"#!/bin/sh\necho arm-changed\n",
        )
        .unwrap();
        assert_ne!(key_of(), key_all, "aarch64 bytes invalidate the key");
        std::fs::write(bin.join("spawn-gate-linux-aarch64"), &arm_bytes).unwrap();
        assert_eq!(key_of(), key_all, "restoring arm bytes restores the key");

        std::fs::write(&manifest, br#"{"schema":1,"version":"v0.1.1"}"#).unwrap();
        assert_ne!(key_of(), key_all, "manifest bytes invalidate the key");
        std::fs::write(&manifest, &manifest_bytes).unwrap();
        assert_eq!(key_of(), key_all, "restoring the manifest restores the key");

        std::fs::remove_file(bin.join("spawn-gate-linux-aarch64")).unwrap();
        assert_ne!(
            key_of(),
            key_all,
            "removing the arm slot invalidates the key"
        );
        std::fs::write(bin.join("spawn-gate-linux-aarch64"), &arm_bytes).unwrap();
        std::fs::set_permissions(
            bin.join("spawn-gate-linux-aarch64"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        assert_eq!(
            key_of(),
            key_all,
            "re-planting the identical arm slot restores the key"
        );

        // Removing the whole gate set and the manifest returns the all-absent
        // v4 stream (the legacy-only pack test asserts the same equality for
        // its single slot).
        for name in [
            "spawn-gate",
            "spawn-gate-linux-x86_64",
            "spawn-gate-linux-aarch64",
        ] {
            std::fs::remove_file(bin.join(name)).unwrap();
        }
        std::fs::remove_file(&manifest).unwrap();
        assert_eq!(
            key_of(),
            key_absent,
            "all slots and manifest absent restore the absent key"
        );

        // A symlink at a per-arch slot is refused fail-closed by both the key
        // and the pack, never followed out of the controller.
        std::os::unix::fs::symlink(
            dir.0.join("outside-gate-arm"),
            bin.join("spawn-gate-linux-aarch64"),
        )
        .unwrap();
        assert!(controller_pack_key(&ctl, CONTROLLER, &scenarios, at, &digest).is_err());
        assert!(
            artifacts
                .controller_pack(&ctl, &scenarios, at, None, &|| false)
                .is_err()
        );

        // A symlinked pin manifest is refused the same way.
        std::fs::remove_file(bin.join("spawn-gate-linux-aarch64")).unwrap();
        std::os::unix::fs::symlink(dir.0.join("outside-manifest"), &manifest).unwrap();
        assert!(controller_pack_key(&ctl, CONTROLLER, &scenarios, at, &digest).is_err());
        assert!(
            artifacts
                .controller_pack(&ctl, &scenarios, at, None, &|| false)
                .is_err()
        );
    }

    // --- Gate packing across review rounds 1/2: manifest-mandatory named
    // packing, exact pin verification, and the strict closed four-asset
    // pin domain ---

    /// The two shipped `spawn-check` pins from `deploy/gate/pin-manifest.json`
    /// (the spawn-gate pair is parameterized by the planted slot bytes; no
    /// spawn-check slot is packed or verified here, but the closed parser
    /// still requires their exact shape and distinct digests).
    const CR2_X86_CHECK_SHA: &str =
        "c91c06ffb8461dcbd0c72134df8b33a153ebe58fb234e19b24c50d1693b7357d";
    const CR2_X86_CHECK_SIZE: u64 = 3_730_656;
    const CR2_ARM_CHECK_SHA: &str =
        "c90fd63ae2b99887bdc538af3cc34ad0f1587e0c9b72443c05d003a22e24bc42";
    const CR2_ARM_CHECK_SIZE: u64 = 3_289_088;

    /// Well-formed non-placeholder synthetic digests for negative matrix
    /// arms and synthetic closed manifests; distinct from every real pin.
    const CR2_SYNTH_X86_SHA: &str =
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const CR2_SYNTH_ARM_SHA: &str =
        "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

    /// Build the COMPLETE closed-domain pin manifest the CR2 parser mirrors
    /// from `scripts/rsi/gate-fetch.sh`: all seven exact top-level scalars,
    /// both Linux platforms, both tools and exact `{sha256,size}` pins.
    /// The two `spawn-gate` pins are the planted named-slot descriptors;
    /// the two `spawn-check` pins are the shipped release values.
    fn cr2_pin_manifest(x86_sha: &str, x86_size: u64, arm_sha: &str, arm_size: u64) -> Vec<u8> {
        serde_json::to_vec(&cr2_manifest_value(x86_sha, x86_size, arm_sha, arm_size)).unwrap()
    }

    /// The same closed document as a `serde_json::Value`, so mutation arms
    /// can add, remove or change exactly one key or scalar at a time.
    fn cr2_manifest_value(
        x86_sha: &str,
        x86_size: u64,
        arm_sha: &str,
        arm_size: u64,
    ) -> serde_json::Value {
        json!({
            "repo": "thinkseek/spawn-gate",
            "version": "v0.1.1",
            "release_url": "https://github.com/thinkseek/spawn-gate/releases/tag/v0.1.1",
            "commit_sha": "a7ed7202c44538d7b07eef2c6751f139f8ea12c4",
            "tag_object_sha": "7b7e3febba945a878ed7bdc2803443b50fb985f4",
            "linking": "static-musl",
            "assets": {
                "linux-x86_64": {
                    "spawn-gate": { "sha256": x86_sha, "size": x86_size },
                    "spawn-check": { "sha256": CR2_X86_CHECK_SHA, "size": CR2_X86_CHECK_SIZE }
                },
                "linux-aarch64": {
                    "spawn-gate": { "sha256": arm_sha, "size": arm_size },
                    "spawn-check": { "sha256": CR2_ARM_CHECK_SHA, "size": CR2_ARM_CHECK_SIZE }
                }
            }
        })
    }

    /// Plant the complete CR2 gate set in `root/ctl`: a legacy x86_64 ELF
    /// slot plus the named x86_64/aarch64 ELF pair, all executable, and the
    /// closed four-asset manifest whose `spawn-gate` pins match the named
    /// bytes exactly. Returns `(ctl, scenarios, scenarios_at, scenarios_sha256)`.
    fn cr2_plant_complete_controller(root: &Path) -> (PathBuf, PathBuf, PathBuf, String) {
        use std::os::unix::fs::PermissionsExt as _;
        let ctl = controller(root);
        let bin = ctl.join("bin");
        let gate_dir = ctl.join("deploy/gate");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&gate_dir).unwrap();
        let mut legacy_bytes = elf_header(62, 2, 1);
        legacy_bytes.extend_from_slice(b"-cr2-complete-legacy-slot-0001\n");
        let mut x86_bytes = elf_header(62, 2, 1);
        x86_bytes.extend_from_slice(b"-cr2-complete-x86_64-slot-0002\n");
        let mut arm_bytes = elf_header(183, 2, 1);
        arm_bytes.extend_from_slice(b"-cr2-complete-aarch64-slot-0003\n");
        for (name, bytes) in [
            ("spawn-gate", &legacy_bytes[..]),
            ("spawn-gate-linux-x86_64", &x86_bytes[..]),
            ("spawn-gate-linux-aarch64", &arm_bytes[..]),
        ] {
            let path = bin.join(name);
            std::fs::write(&path, bytes).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let (x86_sha, x86_size) = hash_reader(&mut &x86_bytes[..]).unwrap();
        let (arm_sha, arm_size) = hash_reader(&mut &arm_bytes[..]).unwrap();
        let manifest = cr2_pin_manifest(&x86_sha, x86_size, &arm_sha, arm_size);
        let manifest_path = gate_dir.join("pin-manifest.json");
        std::fs::write(&manifest_path, &manifest).unwrap();
        std::fs::set_permissions(&manifest_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let scenarios = ctl.join("rsi/scenarios");
        let at = Path::new("rsi/scenarios").to_path_buf();
        let digest = super::super::inputs::scenarios_sha256(&scenarios).unwrap();
        (ctl, scenarios, at, digest)
    }

    #[test]
    fn parse_gate_pin_manifest_accepts_exact_pins_and_fails_closed_on_malformed() {
        let good = cr2_pin_manifest(
            "03cc6d33a3602585f486cd4e63d1b45368600564b29b4ce921841ee67b25643f",
            4_350_224,
            "9c27746044c6099674170dc4c82b65397834de9bc83cb9d4494d97655ff99b21",
            3_874_496,
        );
        let pins = parse_gate_pin_manifest(&good).expect("the shipped manifest shape parses");
        let x86 = pins
            .get(&GateTargetArch::X86_64)
            .expect("x86_64 pin present");
        assert_eq!(
            x86.sha256,
            "03cc6d33a3602585f486cd4e63d1b45368600564b29b4ce921841ee67b25643f"
        );
        assert_eq!(x86.size, 4_350_224);
        assert_eq!(
            pins.get(&GateTargetArch::Aarch64)
                .expect("arm pin present")
                .size,
            3_874_496
        );

        assert!(
            parse_gate_pin_manifest(b"not json")
                .unwrap_err()
                .contains("not valid JSON")
        );
        // The CR2 parser enforces the closed seven-key top-level domain:
        // a loose CR1-era document is rejected at the key-shape check.
        assert!(
            parse_gate_pin_manifest(br#"{"schema":1}"#)
                .unwrap_err()
                .contains("top-level keys must be exactly")
        );
        assert!(
            parse_gate_pin_manifest(br#"{"assets":{}}"#)
                .unwrap_err()
                .contains("top-level keys must be exactly")
        );
        let bad_hex = cr2_pin_manifest(&"A".repeat(64), 1, CR2_SYNTH_ARM_SHA, 2);
        assert!(
            parse_gate_pin_manifest(&bad_hex)
                .unwrap_err()
                .contains("64 lowercase hex characters")
        );
        let short_hex = cr2_pin_manifest("deadbeef", 1, CR2_SYNTH_ARM_SHA, 2);
        assert!(
            parse_gate_pin_manifest(&short_hex)
                .unwrap_err()
                .contains("64 lowercase hex characters")
        );
        // A zero size is reached only after the digest shape/placeholder
        // checks, so use a well-formed non-placeholder digest here.
        let zero_size = cr2_pin_manifest(CR2_SYNTH_X86_SHA, 0, CR2_SYNTH_ARM_SHA, 2);
        assert!(
            parse_gate_pin_manifest(&zero_size)
                .unwrap_err()
                .contains("size must be positive")
        );
    }

    #[test]
    fn controller_pack_requires_regular_manifest_when_named_slots_are_packed() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = Scratch::new("cr1-named-no-manifest");
        let ctl = controller(&dir.0);
        let artifacts = Artifacts::new(dir.0.join("artifacts"));
        let scenarios = ctl.join("rsi/scenarios");
        let at = Path::new("rsi/scenarios");
        let bin = ctl.join("bin");
        std::fs::create_dir_all(&bin).unwrap();

        let plant_named = |name: &str, payload: &[u8]| {
            let path = bin.join(name);
            std::fs::write(&path, payload).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };

        // One named slot without any manifest is a markerless multi-arch
        // pack: rejected naming the slot and the required manifest path.
        // The slot carries a header-valid ELF probe so header parsing passes
        // and the missing-manifest check is the arm that fires.
        plant_named("spawn-gate-linux-x86_64", &elf_header(62, 2, 1));
        let err = artifacts
            .controller_pack(&ctl, &scenarios, at, None, &|| false)
            .unwrap_err();
        assert!(
            err.contains("controller pack carries named gate slots"),
            "{err}"
        );
        assert!(err.contains("bin/spawn-gate-linux-x86_64"), "{err}");
        assert!(err.contains("deploy/gate/pin-manifest.json"), "{err}");
        assert!(err.contains("require the protected pin manifest"), "{err}");

        // Both named slots without a manifest keep failing and list both
        // slots as the packaged-tree evidence.
        plant_named("spawn-gate-linux-aarch64", &elf_header(183, 2, 1));
        let err = artifacts
            .controller_pack(&ctl, &scenarios, at, None, &|| false)
            .unwrap_err();
        assert!(err.contains("bin/spawn-gate-linux-x86_64"), "{err}");
        assert!(err.contains("bin/spawn-gate-linux-aarch64"), "{err}");
        assert!(err.contains("require the protected pin manifest"), "{err}");

        // The legacy-only carve-out is unchanged: a single host-native
        // bin/spawn-gate with no manifest still packs (older controller
        // layout / host-native deploys), and no manifest member is added.
        std::fs::remove_file(bin.join("spawn-gate-linux-x86_64")).unwrap();
        std::fs::remove_file(bin.join("spawn-gate-linux-aarch64")).unwrap();
        let legacy = bin.join("spawn-gate");
        std::fs::write(&legacy, elf_header(62, 2, 1)).unwrap();
        std::fs::set_permissions(&legacy, std::fs::Permissions::from_mode(0o755)).unwrap();
        let published = artifacts
            .controller_pack(&ctl, &scenarios, at, None, &|| false)
            .expect("a legacy-only controller packs without a manifest")
            .published;
        let listing = tar_list(&artifacts.path_of(&published.digest));
        let packed_names = names(&listing);
        assert!(
            packed_names.contains(&"bin/spawn-gate".to_string()),
            "legacy slot packed: {listing:?}"
        );
        assert!(
            !packed_names.contains(&"deploy/gate/pin-manifest.json".to_string()),
            "no manifest is invented for a legacy-only pack: {listing:?}"
        );
    }

    #[test]
    fn controller_pack_verifies_exact_size_and_sha_for_each_named_slot() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = Scratch::new("cr1-named-wrong-pin");
        let ctl = controller(&dir.0);
        let artifacts = Artifacts::new(dir.0.join("artifacts"));
        let scenarios = ctl.join("rsi/scenarios");
        let at = Path::new("rsi/scenarios");
        let bin = ctl.join("bin");
        let gate_dir = ctl.join("deploy/gate");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&gate_dir).unwrap();
        let manifest = gate_dir.join("pin-manifest.json");

        let mut x86_bytes = elf_header(62, 2, 1);
        x86_bytes.extend_from_slice(b"-cr2-x86-named-pin-bytes-0001\n");
        let mut arm_bytes = elf_header(183, 2, 1);
        arm_bytes.extend_from_slice(b"-cr2-arm-named-pin-bytes-0002\n");
        for (name, bytes) in [
            ("spawn-gate-linux-x86_64", &x86_bytes[..]),
            ("spawn-gate-linux-aarch64", &arm_bytes[..]),
        ] {
            let path = bin.join(name);
            std::fs::write(&path, bytes).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let (x86_sha, x86_size) = hash_reader(&mut &x86_bytes[..]).unwrap();
        let (arm_sha, arm_size) = hash_reader(&mut &arm_bytes[..]).unwrap();

        // Correct structure and size but a wrong x86 digest: verification
        // must compare the STAGED bytes against the exact platform pin.
        // The wrong digest is well-formed and non-placeholder so the strict
        // parser accepts the manifest and the pin comparison is the arm.
        std::fs::write(
            &manifest,
            cr2_pin_manifest(CR2_SYNTH_X86_SHA, x86_size, &arm_sha, arm_size),
        )
        .unwrap();
        let err = artifacts
            .controller_pack(&ctl, &scenarios, at, None, &|| false)
            .unwrap_err();
        assert!(
            err.contains(
                "bin/spawn-gate-linux-x86_64: staged named slot bytes do not match \
                         the protected pin for x86_64"
            ),
            "{err}"
        );
        assert!(err.contains("staged sha256="), "{err}");
        assert!(
            err.contains(&format!("pin sha256={CR2_SYNTH_X86_SHA} size={x86_size}")),
            "{err}"
        );

        // Correct digest but a wrong size is rejected by the same check.
        std::fs::write(
            &manifest,
            cr2_pin_manifest(&x86_sha, x86_size + 1, &arm_sha, arm_size),
        )
        .unwrap();
        let err = artifacts
            .controller_pack(&ctl, &scenarios, at, None, &|| false)
            .unwrap_err();
        assert!(
            err.contains("do not match the protected pin for x86_64"),
            "{err}"
        );
        assert!(
            err.contains(&format!("pin sha256={x86_sha} size={}", x86_size + 1)),
            "{err}"
        );

        // A closed-domain document carrying an extra top-level key is
        // rejected by the strict parser before any slot verification
        // (fail closed for the dual-arch pack); the full matrix lives in
        // parse_gate_pin_manifest_mirrors_the_closed_four_asset_domain.
        let mut extra_top = cr2_manifest_value(&x86_sha, x86_size, &arm_sha, arm_size);
        extra_top
            .as_object_mut()
            .unwrap()
            .insert("extra_top_level".to_string(), serde_json::json!(true));
        std::fs::write(&manifest, serde_json::to_vec(&extra_top).unwrap()).unwrap();
        let err = artifacts
            .controller_pack(&ctl, &scenarios, at, None, &|| false)
            .unwrap_err();
        assert!(err.contains("top-level keys must be exactly"), "{err}");
    }

    #[test]
    fn controller_pack_packs_the_full_named_pair_with_matching_pins() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = Scratch::new("cr1-named-good-pins");
        let ctl = controller(&dir.0);
        let artifacts = Artifacts::new(dir.0.join("artifacts"));
        let scenarios = ctl.join("rsi/scenarios");
        let at = Path::new("rsi/scenarios");
        let bin = ctl.join("bin");
        let gate_dir = ctl.join("deploy/gate");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&gate_dir).unwrap();

        let mut legacy_bytes = elf_header(62, 2, 1);
        legacy_bytes.extend_from_slice(b"-cr2-legacy-good-pair-0001\n");
        let mut x86_bytes = elf_header(62, 2, 1);
        x86_bytes.extend_from_slice(b"-cr2-x86-good-pair-0002\n");
        let mut arm_bytes = elf_header(183, 2, 1);
        arm_bytes.extend_from_slice(b"-cr2-arm-good-pair-0003\n");
        for (name, bytes) in [
            ("spawn-gate", &legacy_bytes[..]),
            ("spawn-gate-linux-x86_64", &x86_bytes[..]),
            ("spawn-gate-linux-aarch64", &arm_bytes[..]),
        ] {
            let path = bin.join(name);
            std::fs::write(&path, bytes).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let (x86_sha, x86_size) = hash_reader(&mut &x86_bytes[..]).unwrap();
        let (arm_sha, arm_size) = hash_reader(&mut &arm_bytes[..]).unwrap();
        let manifest_bytes = cr2_pin_manifest(&x86_sha, x86_size, &arm_sha, arm_size);
        let manifest = gate_dir.join("pin-manifest.json");
        std::fs::write(&manifest, &manifest_bytes).unwrap();
        std::fs::set_permissions(&manifest, std::fs::Permissions::from_mode(0o644)).unwrap();

        // The enforcement path accepts the exact-pin set and publishes.
        let published = artifacts
            .controller_pack(&ctl, &scenarios, at, None, &|| false)
            .expect("matching exact pins allow the named-slot pack")
            .published;
        let pack_path = artifacts.path_of(&published.digest);
        let listing = tar_list(&pack_path);
        let packed_names = names(&listing);
        for member in [
            "bin/spawn-gate",
            "bin/spawn-gate-linux-x86_64",
            "bin/spawn-gate-linux-aarch64",
            "deploy/gate/pin-manifest.json",
        ] {
            assert!(
                packed_names.contains(&member.to_string()),
                "{member} in {listing:?}"
            );
        }
        for (member, mode_prefix, expected) in [
            ("bin/spawn-gate", "-rwxr-xr-x", &legacy_bytes[..]),
            ("bin/spawn-gate-linux-x86_64", "-rwxr-xr-x", &x86_bytes[..]),
            ("bin/spawn-gate-linux-aarch64", "-rwxr-xr-x", &arm_bytes[..]),
            (
                "deploy/gate/pin-manifest.json",
                "-rw-r--r--",
                manifest_bytes.as_slice(),
            ),
        ] {
            let line = listing
                .iter()
                .find(|line| line.ends_with(member))
                .unwrap_or_else(|| panic!("{member} present in {listing:?}"));
            assert!(line.starts_with(mode_prefix), "{member} mode line: {line}");
            let extracted = Command::new("tar")
                .args(["-xOf"])
                .arg(&pack_path)
                .arg(member)
                .output()
                .unwrap();
            assert!(extracted.status.success(), "extract {member}");
            assert_eq!(extracted.stdout, expected, "{member} packed bytes");
        }
    }

    // --- Round-2 review regressions: strict four-asset matrix, v4 key
    // namespace and verify-before-cache regressions, and the requires_of
    // map wiring ---

    /// Serialize one mutated manifest value and assert the strict parser
    /// rejects it with a diagnostic containing `needle`.
    fn cr2_expect_manifest_reject(value: &serde_json::Value, needle: &str) {
        let bytes = serde_json::to_vec(value).unwrap();
        let err = parse_gate_pin_manifest(&bytes).unwrap_err();
        assert!(err.contains(needle), "expected {needle:?} in error: {err}");
    }

    #[allow(clippy::too_many_lines)] // closed-domain matrix: every mutation arm is asserted case by case
    #[test]
    fn parse_gate_pin_manifest_mirrors_the_closed_four_asset_domain() {
        // A synthetic but fully valid closed document parses to exactly the
        // two spawn-gate pins keyed by target arch.
        let valid = cr2_pin_manifest(CR2_SYNTH_X86_SHA, 1_000, CR2_SYNTH_ARM_SHA, 2_000);
        let pins = parse_gate_pin_manifest(&valid).expect("the closed synthetic manifest parses");
        assert_eq!(pins.len(), 2);
        assert_eq!(pins[&GateTargetArch::X86_64].sha256, CR2_SYNTH_X86_SHA);
        assert_eq!(pins[&GateTargetArch::X86_64].size, 1_000);
        assert_eq!(pins[&GateTargetArch::Aarch64].sha256, CR2_SYNTH_ARM_SHA);
        assert_eq!(pins[&GateTargetArch::Aarch64].size, 2_000);

        // The shipped manifest tracked in the repo is the same closed domain
        // and carries the exact release pins the pack verifies against.
        let shipped_path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy/gate/pin-manifest.json");
        let shipped = std::fs::read(&shipped_path)
            .unwrap_or_else(|error| panic!("read {}: {error}", shipped_path.display()));
        let shipped_pins = parse_gate_pin_manifest(&shipped)
            .expect("the shipped pin manifest is the closed four-asset domain");
        assert_eq!(
            shipped_pins[&GateTargetArch::X86_64].sha256,
            "03cc6d33a3602585f486cd4e63d1b45368600564b29b4ce921841ee67b25643f"
        );
        assert_eq!(shipped_pins[&GateTargetArch::X86_64].size, 4_350_224);
        assert_eq!(
            shipped_pins[&GateTargetArch::Aarch64].sha256,
            "9c27746044c6099674170dc4c82b65397834de9bc83cb9d4494d97655ff99b21"
        );
        assert_eq!(shipped_pins[&GateTargetArch::Aarch64].size, 3_874_496);

        let expect_reject = |bytes: &[u8], needle: &str| {
            let err = parse_gate_pin_manifest(bytes).unwrap_err();
            assert!(err.contains(needle), "expected {needle:?} in error: {err}");
        };

        // Lexical / top-level shape failures.
        expect_reject(b"not json", "is not valid JSON");
        expect_reject(b"", "is not valid JSON");
        cr2_expect_manifest_reject(&json!([]), "top-level value must be a JSON object");
        cr2_expect_manifest_reject(&json!({"schema": 1}), "top-level keys must be exactly");
        let mut extra_top = cr2_manifest_value(CR2_SYNTH_X86_SHA, 1_000, CR2_SYNTH_ARM_SHA, 2_000);
        extra_top
            .as_object_mut()
            .unwrap()
            .insert("extra_top_level".to_string(), json!(1));
        cr2_expect_manifest_reject(&extra_top, "top-level keys must be exactly");
        let mut missing_top =
            cr2_manifest_value(CR2_SYNTH_X86_SHA, 1_000, CR2_SYNTH_ARM_SHA, 2_000);
        missing_top.as_object_mut().unwrap().remove("linking");
        cr2_expect_manifest_reject(&missing_top, "top-level keys must be exactly");

        // The six release scalars are exact strings, no coercion.
        let mut wrong_repo = cr2_manifest_value(CR2_SYNTH_X86_SHA, 1_000, CR2_SYNTH_ARM_SHA, 2_000);
        wrong_repo["repo"] = json!("other");
        cr2_expect_manifest_reject(&wrong_repo, "repo must equal \"thinkseek/spawn-gate\"");
        let mut wrong_version =
            cr2_manifest_value(CR2_SYNTH_X86_SHA, 1_000, CR2_SYNTH_ARM_SHA, 2_000);
        wrong_version["version"] = json!("v9.9.9");
        cr2_expect_manifest_reject(&wrong_version, "version must equal \"v0.1.1\"");
        let mut wrong_url = cr2_manifest_value(CR2_SYNTH_X86_SHA, 1_000, CR2_SYNTH_ARM_SHA, 2_000);
        wrong_url["release_url"] = json!("https://example.invalid/gate");
        cr2_expect_manifest_reject(&wrong_url, "release_url must equal");
        let mut wrong_commit =
            cr2_manifest_value(CR2_SYNTH_X86_SHA, 1_000, CR2_SYNTH_ARM_SHA, 2_000);
        wrong_commit["commit_sha"] = json!("0000000000000000000000000000000000000000");
        cr2_expect_manifest_reject(&wrong_commit, "commit_sha must equal");
        let mut wrong_tag = cr2_manifest_value(CR2_SYNTH_X86_SHA, 1_000, CR2_SYNTH_ARM_SHA, 2_000);
        wrong_tag["tag_object_sha"] = json!("1111111111111111111111111111111111111111");
        cr2_expect_manifest_reject(&wrong_tag, "tag_object_sha must equal");
        let mut wrong_linking =
            cr2_manifest_value(CR2_SYNTH_X86_SHA, 1_000, CR2_SYNTH_ARM_SHA, 2_000);
        wrong_linking["linking"] = json!("glibc");
        cr2_expect_manifest_reject(&wrong_linking, "linking must equal \"static-musl\"");
        let mut non_string_scalar =
            cr2_manifest_value(CR2_SYNTH_X86_SHA, 1_000, CR2_SYNTH_ARM_SHA, 2_000);
        non_string_scalar["repo"] = json!(123);
        cr2_expect_manifest_reject(&non_string_scalar, "repo must be the pinned string");

        // The assets / platform / tool / pin key domains are closed.
        let mut assets_null =
            cr2_manifest_value(CR2_SYNTH_X86_SHA, 1_000, CR2_SYNTH_ARM_SHA, 2_000);
        assets_null["assets"] = json!(null);
        cr2_expect_manifest_reject(&assets_null, "missing object \"assets\"");
        let mut extra_platform =
            cr2_manifest_value(CR2_SYNTH_X86_SHA, 1_000, CR2_SYNTH_ARM_SHA, 2_000);
        extra_platform["assets"]["linux-riscv64"] = json!({});
        cr2_expect_manifest_reject(&extra_platform, "assets keys must be exactly");
        let mut missing_arm_platform =
            cr2_manifest_value(CR2_SYNTH_X86_SHA, 1_000, CR2_SYNTH_ARM_SHA, 2_000);
        missing_arm_platform["assets"]
            .as_object_mut()
            .unwrap()
            .remove("linux-aarch64");
        cr2_expect_manifest_reject(&missing_arm_platform, "assets keys must be exactly");
        let mut extra_tool = cr2_manifest_value(CR2_SYNTH_X86_SHA, 1_000, CR2_SYNTH_ARM_SHA, 2_000);
        extra_tool["assets"]["linux-x86_64"]["spawn-extra"] = json!({});
        cr2_expect_manifest_reject(
            &extra_tool,
            "assets.linux-x86_64 keys must be exactly [\"spawn-gate\", \"spawn-check\"]",
        );
        let mut missing_check =
            cr2_manifest_value(CR2_SYNTH_X86_SHA, 1_000, CR2_SYNTH_ARM_SHA, 2_000);
        missing_check["assets"]["linux-x86_64"]
            .as_object_mut()
            .unwrap()
            .remove("spawn-check");
        cr2_expect_manifest_reject(
            &missing_check,
            "assets.linux-x86_64 keys must be exactly [\"spawn-gate\", \"spawn-check\"]",
        );
        let mut extra_pin_key =
            cr2_manifest_value(CR2_SYNTH_X86_SHA, 1_000, CR2_SYNTH_ARM_SHA, 2_000);
        extra_pin_key["assets"]["linux-x86_64"]["spawn-gate"]["extra"] = json!(1);
        cr2_expect_manifest_reject(&extra_pin_key, "pin keys must be exactly");

        // Digest shape and placeholder rejection.
        let mut uppercase_sha =
            cr2_manifest_value(CR2_SYNTH_X86_SHA, 1_000, CR2_SYNTH_ARM_SHA, 2_000);
        uppercase_sha["assets"]["linux-x86_64"]["spawn-gate"]["sha256"] = json!("A".repeat(64));
        cr2_expect_manifest_reject(&uppercase_sha, "64 lowercase hex characters");
        let mut short_sha = cr2_manifest_value(CR2_SYNTH_X86_SHA, 1_000, CR2_SYNTH_ARM_SHA, 2_000);
        short_sha["assets"]["linux-x86_64"]["spawn-gate"]["sha256"] = json!("deadbeef");
        cr2_expect_manifest_reject(&short_sha, "64 lowercase hex characters");
        let mut zero_placeholder =
            cr2_manifest_value(CR2_SYNTH_X86_SHA, 1_000, CR2_SYNTH_ARM_SHA, 2_000);
        zero_placeholder["assets"]["linux-x86_64"]["spawn-gate"]["sha256"] = json!("0".repeat(64));
        cr2_expect_manifest_reject(&zero_placeholder, "repeated-character placeholder");
        let mut letter_placeholder =
            cr2_manifest_value(CR2_SYNTH_X86_SHA, 1_000, CR2_SYNTH_ARM_SHA, 2_000);
        letter_placeholder["assets"]["linux-x86_64"]["spawn-gate"]["sha256"] =
            json!("a".repeat(64));
        cr2_expect_manifest_reject(&letter_placeholder, "repeated-character placeholder");
        let mut non_string_sha =
            cr2_manifest_value(CR2_SYNTH_X86_SHA, 1_000, CR2_SYNTH_ARM_SHA, 2_000);
        non_string_sha["assets"]["linux-x86_64"]["spawn-gate"]["sha256"] = json!(123);
        cr2_expect_manifest_reject(&non_string_sha, "sha256 must be a string");

        // Size must be a positive JSON integer (no float/negative/string/zero).
        let mut zero_size = cr2_manifest_value(CR2_SYNTH_X86_SHA, 1_000, CR2_SYNTH_ARM_SHA, 2_000);
        zero_size["assets"]["linux-x86_64"]["spawn-gate"]["size"] = json!(0);
        cr2_expect_manifest_reject(&zero_size, "size must be positive");
        for bad_size in [json!(1.5), json!(-1), json!("1000"), json!(true)] {
            let mut bad = cr2_manifest_value(CR2_SYNTH_X86_SHA, 1_000, CR2_SYNTH_ARM_SHA, 2_000);
            bad["assets"]["linux-x86_64"]["spawn-gate"]["size"] = bad_size;
            cr2_expect_manifest_reject(&bad, "size must be a positive integer");
        }

        // All four digests must be pairwise distinct.
        let mut duplicate_digest =
            cr2_manifest_value(CR2_SYNTH_X86_SHA, 1_000, CR2_SYNTH_ARM_SHA, 2_000);
        duplicate_digest["assets"]["linux-aarch64"]["spawn-check"]["sha256"] =
            json!(CR2_SYNTH_X86_SHA);
        cr2_expect_manifest_reject(&duplicate_digest, "duplicates another asset pin");
    }

    #[test]
    fn controller_pack_key_v4_matches_key_from_verified_snapshot() {
        let dir = Scratch::new("cr2-key-equality");
        let (ctl, scenarios, at, digest) = cr2_plant_complete_controller(&dir.0);
        let direct = controller_pack_key(&ctl, CONTROLLER, &scenarios, &at, &digest).unwrap();
        let verified = verify_controller_gate_inputs(&ctl).unwrap();
        let from_verified = controller_pack_key_from_verified(
            &ctl, CONTROLLER, &scenarios, &at, &digest, &verified,
        )
        .unwrap();
        assert_eq!(
            direct, from_verified,
            "both v4 encoders stream the same descriptors"
        );
        let legacy_v3 =
            controller_pack_key_legacy_v3(&ctl, CONTROLLER, &scenarios, &at, &digest).unwrap();
        assert_ne!(direct, legacy_v3, "the v4 domain label differs from v3");
        assert_eq!(direct.len(), 64);
    }

    #[test]
    fn controller_pack_rejects_preseeded_v4_cache_for_bad_named_controller() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = Scratch::new("cr2-preseed-v4-bad");
        let ctl = controller(&dir.0);
        let artifacts = Artifacts::new(dir.0.join("artifacts"));
        let scenarios = ctl.join("rsi/scenarios");
        let at = Path::new("rsi/scenarios");
        let bin = ctl.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        // A header-valid named slot with NO manifest: verification must fail
        // closed before the v4 key is used or the cache is consulted.
        let mut x86_bytes = elf_header(62, 2, 1);
        x86_bytes.extend_from_slice(b"-cr2-bad-preseed-slot-0001\n");
        let slot = bin.join("spawn-gate-linux-x86_64");
        std::fs::write(&slot, &x86_bytes).unwrap();
        std::fs::set_permissions(&slot, std::fs::Permissions::from_mode(0o755)).unwrap();
        let digest = super::super::inputs::scenarios_sha256(&scenarios).unwrap();
        let key = controller_pack_key(&ctl, CONTROLLER, &scenarios, at, &digest).unwrap();

        // Seed a structurally valid cache entry under that exact v4 key: a
        // blob plus a marker the cache layer would happily serve.
        let seed = dir.0.join("preseed-blob");
        std::fs::write(&seed, b"cr2-preseeded-v4-cache-blob-not-a-pack\n").unwrap();
        let seeded = artifacts.put_copy(&seed, &|| false).unwrap();
        let marker = artifacts.cache_path("controller", &key);
        std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
        std::fs::write(&marker, format!("{} {}\n", seeded.digest, seeded.size)).unwrap();
        assert!(
            artifacts
                .cached("controller", &key, &|| false)
                .unwrap()
                .is_some(),
            "the seeded v4 marker is a genuine cache hit"
        );

        let err = artifacts
            .controller_pack(&ctl, &scenarios, at, Some(&key), &|| false)
            .unwrap_err();
        assert!(
            err.contains("controller pack carries named gate slots (bin/spawn-gate-linux-x86_64)"),
            "{err}"
        );
        assert!(err.contains("deploy/gate/pin-manifest.json"), "{err}");
        assert!(
            err.contains("require the protected pin manifest and exact size/SHA verification"),
            "{err}"
        );
        assert!(
            marker.exists(),
            "a failed verification must not write, replace or consume the marker"
        );
    }

    #[test]
    fn controller_pack_v3_cache_entry_is_ignored_under_v4() {
        let dir = Scratch::new("cr2-v3-marker-ignored");
        let (ctl, scenarios, at, digest) = cr2_plant_complete_controller(&dir.0);
        let artifacts = Artifacts::new(dir.0.join("artifacts"));
        let v3_key =
            controller_pack_key_legacy_v3(&ctl, CONTROLLER, &scenarios, &at, &digest).unwrap();
        let v4_key = controller_pack_key(&ctl, CONTROLLER, &scenarios, &at, &digest).unwrap();
        assert_ne!(v3_key, v4_key);

        // A valid v3-namespaced marker with a matching blob is seeded and
        // its exact bytes recorded.
        let seed = dir.0.join("v3-seed-blob");
        std::fs::write(&seed, b"cr2-v3-era-cache-blob\n").unwrap();
        let seeded = artifacts.put_copy(&seed, &|| false).unwrap();
        let v3_marker = artifacts.cache_path("controller", &v3_key);
        std::fs::create_dir_all(v3_marker.parent().unwrap()).unwrap();
        std::fs::write(&v3_marker, format!("{} {}\n", seeded.digest, seeded.size)).unwrap();
        let v3_marker_bytes = std::fs::read(&v3_marker).unwrap();

        // Production publish verifies, derives the v4 key and builds fresh:
        // the v3 marker is in a different filename namespace and never read.
        let pack1 = artifacts
            .controller_pack_publish(&ctl, &scenarios, &at, CONTROLLER, &digest, &|| false)
            .unwrap();
        assert_eq!(
            pack1.gate_requires,
            Some(BTreeMap::from([("os".to_string(), "linux".to_string())]))
        );
        let v4_marker = artifacts.cache_path("controller", &v4_key);
        assert!(v4_marker.exists(), "the v4 publish writes its own marker");
        assert_ne!(v3_marker, v4_marker);
        assert_eq!(
            std::fs::read(&v3_marker).unwrap(),
            v3_marker_bytes,
            "the seeded v3 marker is untouched by the v4 publish"
        );

        // The second publish is a v4 cache hit: identical pack and map.
        let pack2 = artifacts
            .controller_pack_publish(&ctl, &scenarios, &at, CONTROLLER, &digest, &|| false)
            .unwrap();
        assert_eq!(pack1, pack2, "the v4 cache hit returns the same pack");
        assert_eq!(
            pack2.gate_requires,
            Some(BTreeMap::from([("os".to_string(), "linux".to_string())]))
        );
        assert_eq!(
            std::fs::read(&v3_marker).unwrap(),
            v3_marker_bytes,
            "the v3 marker remains untouched after the v4 cache hit"
        );
    }

    #[test]
    fn controller_pack_publish_carries_single_arch_gate_requires_on_miss_and_hit() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = Scratch::new("cr2-publish-single-arch-map");
        let ctl = controller(&dir.0);
        let artifacts = Artifacts::new(dir.0.join("artifacts"));
        let scenarios = ctl.join("rsi/scenarios");
        let at = Path::new("rsi/scenarios");
        let bin = ctl.join("bin");
        let gate_dir = ctl.join("deploy/gate");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&gate_dir).unwrap();
        // Only the x86_64 named slot is present; the closed manifest still
        // carries both platforms' pins (the absent arm slot is not checked).
        let mut x86_bytes = elf_header(62, 2, 1);
        x86_bytes.extend_from_slice(b"-cr2-publish-x86-only-0004\n");
        let slot = bin.join("spawn-gate-linux-x86_64");
        std::fs::write(&slot, &x86_bytes).unwrap();
        std::fs::set_permissions(&slot, std::fs::Permissions::from_mode(0o755)).unwrap();
        let (x86_sha, x86_size) = hash_reader(&mut &x86_bytes[..]).unwrap();
        let manifest = cr2_pin_manifest(&x86_sha, x86_size, CR2_SYNTH_ARM_SHA, 2_000);
        let manifest_path = gate_dir.join("pin-manifest.json");
        std::fs::write(&manifest_path, &manifest).unwrap();
        std::fs::set_permissions(&manifest_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let digest = super::super::inputs::scenarios_sha256(&scenarios).unwrap();

        let expected = Some(BTreeMap::from([
            ("os".to_string(), "linux".to_string()),
            ("arch".to_string(), "x86_64".to_string()),
        ]));
        let pack1 = artifacts
            .controller_pack_publish(&ctl, &scenarios, at, CONTROLLER, &digest, &|| false)
            .unwrap();
        assert_eq!(pack1.gate_requires, expected);
        let pack2 = artifacts
            .controller_pack_publish(&ctl, &scenarios, at, CONTROLLER, &digest, &|| false)
            .unwrap();
        assert_eq!(pack2.gate_requires, expected);
        assert_eq!(
            pack1.published, pack2.published,
            "the cache hit serves the same artifact digest and size"
        );

        let listing = tar_list(&artifacts.path_of(&pack1.published.digest));
        let packed_names = names(&listing);
        assert!(
            packed_names.contains(&"bin/spawn-gate-linux-x86_64".to_string()),
            "the x86 named slot is packed: {listing:?}"
        );
        assert!(
            packed_names.contains(&"deploy/gate/pin-manifest.json".to_string()),
            "the manifest is packed: {listing:?}"
        );
        assert!(
            !packed_names.contains(&"bin/spawn-gate-linux-aarch64".to_string()),
            "the absent arm slot is not invented: {listing:?}"
        );
    }

    #[test]
    fn primary_requires_of_uses_passed_gate_requires_without_rereading_slots() {
        let dir = Scratch::new("cr2-requires-of-map");
        let ctl = controller(&dir.0);
        let primary = Primary::new(
            PrimarySettings {
                fallback: Fallback::RemoteRequired,
                believe_reject: false,
                spool: Spool::Shared {
                    artifacts: dir.0.join("artifacts"),
                    results: dir.0.join("results"),
                },
                cargo_home: dir.0.join("cargo"),
                queue_wait: Duration::from_millis(200),
                every: Duration::from_millis(20),
                limit: Duration::from_mins(1),
            },
            dir.0.join("work"),
        );
        let gate_requires = BTreeMap::from([
            ("os".to_string(), "linux".to_string()),
            ("arch".to_string(), "x86_64".to_string()),
        ]);
        let requires = primary
            .requires_of(
                &ctl,
                "registry.example".to_string(),
                Some(gate_requires.clone()),
                &|| false,
            )
            .unwrap();
        assert_eq!(requires["registry"], "registry.example");
        assert_eq!(requires["pg"], "16");
        assert_eq!(requires["toolchain"], "1.95.0");
        assert_eq!(requires["os"], "linux");
        assert_eq!(requires["arch"], "x86_64");
        assert_eq!(requires["web_lock"].len(), 64);

        // A symlinked named slot would make any tree re-read fail closed;
        // requires_of must use the validated map handed to it and never open
        // a gate slot again.
        let bin = ctl.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::os::unix::fs::symlink("/etc/hosts", bin.join("spawn-gate-linux-x86_64")).unwrap();
        let requires_again = primary
            .requires_of(
                &ctl,
                "registry.example".to_string(),
                Some(gate_requires),
                &|| false,
            )
            .unwrap();
        assert_eq!(requires_again["os"], "linux");
        assert_eq!(requires_again["arch"], "x86_64");
        assert_eq!(requires_again["registry"], "registry.example");
    }

    /// `Primary::requires_of` publishes the detected web lockfile through the
    /// artifact store and names its digest under the stable `web_lock` key:
    /// a controller carrying only `web/pnpm-lock.yaml` yields
    /// `requires["web_lock"]` equal to that file's SHA-256, and the published
    /// artifact blob holds exactly the lockfile bytes. A symlinked pnpm lock
    /// makes the same call fail closed before any requirement map is returned.
    #[test]
    fn primary_requires_of_publishes_the_detected_pnpm_web_lock_digest() {
        let dir = Scratch::new("cr2-requires-pnpm-web-lock");
        let ctl = controller(&dir.0);
        let pnpm_bytes = b"lockfileVersion: '9.0'\nname: spawn-web\n";
        let pnpm_path = ctl.join("web/pnpm-lock.yaml");
        std::fs::remove_file(ctl.join("web/package-lock.json")).unwrap();
        std::fs::write(&pnpm_path, pnpm_bytes).unwrap();
        let expected_hex = hash_reader(&mut &pnpm_bytes[..]).unwrap().0;
        assert_eq!(expected_hex.len(), 64);

        let primary = Primary::new(
            PrimarySettings {
                fallback: Fallback::RemoteRequired,
                believe_reject: false,
                spool: Spool::Shared {
                    artifacts: dir.0.join("artifacts"),
                    results: dir.0.join("results"),
                },
                cargo_home: dir.0.join("cargo"),
                queue_wait: Duration::from_millis(200),
                every: Duration::from_millis(20),
                limit: Duration::from_mins(1),
            },
            dir.0.join("work"),
        );
        let requires = primary
            .requires_of(&ctl, "registry.example".to_string(), None, &|| false)
            .unwrap();
        assert_eq!(requires["web_lock"], expected_hex);
        assert_eq!(requires["pg"], PG_MAJOR);
        assert_eq!(requires["toolchain"], "1.95.0");

        // The digest names the artifact the primary published; its bytes are
        // exactly the pnpm lockfile the checked descriptor read.
        let artifacts = Artifacts::new(dir.0.join("artifacts"));
        let digest = Digest::parse(&format!("sha256:{expected_hex}")).unwrap();
        let blob = artifacts.path_of(&digest);
        assert!(
            blob.is_file(),
            "the web lock artifact was published at {blob:?}"
        );
        assert_eq!(std::fs::read(&blob).unwrap(), pnpm_bytes);

        // Fail closed on a symlinked pnpm lock in the production path too.
        std::fs::remove_file(&pnpm_path).unwrap();
        std::os::unix::fs::symlink("/etc/hosts", &pnpm_path).unwrap();
        let error = primary
            .requires_of(&ctl, "registry.example".to_string(), None, &|| false)
            .expect_err("a symlinked pnpm lock must fail requires_of");
        assert!(error.contains("symbolic link"), "{error}");
    }

    #[test]
    fn controller_pack_publish_rejects_absolute_and_traversal_scenarios_at() {
        // Round-3 review P2: the production publish entry must enforce the
        // relative-only scenarios_at place BEFORE gate verification and the
        // cache, matching the test-only controller_pack entry. Both shapes
        // fail closed with the established diagnostic even though the
        // controller and scenario paths do not exist.
        let dir = Scratch::new("cr3-scenarios-at-relative");
        let artifacts = Artifacts::new(dir.0.join("artifacts"));
        let controller = dir.0.join("controller");
        let scenarios = dir.0.join("scenarios");
        for bad in [
            std::path::Path::new("/etc/scenarios"),
            std::path::Path::new("../scenarios"),
        ] {
            let error = artifacts
                .controller_pack_publish(
                    &controller,
                    &scenarios,
                    bad,
                    "0000000000000000000000000000000000000000",
                    "0000000000000000000000000000000000000000000000000000000000000000",
                    &|| false,
                )
                .expect_err("absolute and traversal scenarios_at must fail closed");
            assert!(
                error.contains("the scenarios' place") && error.contains("is not a relative path"),
                "expected the relative-path diagnostic for {}; got: {error}",
                bad.display()
            );
        }
    }

    #[test]
    fn gate_slot_read_is_bounded_by_max_gate_slot_bytes() {
        // Round-4 review P1: an oversized candidate slot must be rejected
        // from its sampled metadata length BEFORE any buffer is allocated.
        // set_len plants a sparse file whose logical size is cap + 1 without
        // consuming 64 MiB of disk. The same failure must surface through the
        // production publish entry before key derivation or the cache.
        let dir = Scratch::new("cr4-gate-slot-cap");
        let controller = dir.0.join("controller");
        let bin = controller.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let slot = bin.join("spawn-gate");
        std::fs::File::create(&slot)
            .unwrap()
            .set_len(MAX_GATE_SLOT_BYTES + 1)
            .unwrap();

        let Err(error) = verify_controller_gate_inputs(&controller) else {
            panic!("an oversized gate slot must fail closed");
        };
        assert!(
            error.contains("bin/spawn-gate")
                && error
                    .contains("exceeds maximum allowed size of 67108864 bytes (67108865 bytes)"),
            "expected the bounded-read diagnostic with the sampled length; got: {error}"
        );

        let artifacts = Artifacts::new(dir.0.join("artifacts"));
        let scenarios = dir.0.join("scenarios");
        std::fs::create_dir_all(&scenarios).unwrap();
        let publish_error = artifacts
            .controller_pack_publish(
                &controller,
                &scenarios,
                Path::new("rsi/scenarios"),
                "0000000000000000000000000000000000000000",
                "0000000000000000000000000000000000000000000000000000000000000000",
                &|| false,
            )
            .expect_err("controller_pack_publish must reject the oversized slot");
        assert_eq!(publish_error, error);
    }

    #[test]
    fn gate_pin_manifest_read_is_bounded_by_max_gate_pin_manifest_bytes() {
        // Round-4 review P1: the closed pin manifest is a small fixed-domain
        // JSON document. A cap + 1 sparse manifest is rejected from its
        // metadata length before buffering, hashing or strict parsing.
        let dir = Scratch::new("cr4-gate-manifest-cap");
        let controller = dir.0.join("controller");
        let gate_dir = controller.join("deploy/gate");
        std::fs::create_dir_all(&gate_dir).unwrap();
        let manifest = gate_dir.join("pin-manifest.json");
        std::fs::File::create(&manifest)
            .unwrap()
            .set_len(MAX_GATE_PIN_MANIFEST_BYTES + 1)
            .unwrap();

        let Err(error) = verify_controller_gate_inputs(&controller) else {
            panic!("an oversized pin manifest must fail closed");
        };
        assert!(
            error.contains("deploy/gate/pin-manifest.json")
                && error.contains("exceeds maximum allowed size of 65536 bytes (65537 bytes)"),
            "expected the bounded-manifest diagnostic with the sampled length; got: {error}"
        );
    }

    #[test]
    fn read_bounded_rejects_a_stream_overflow_without_metadata_length() {
        // Round-4 review P1: with no sampled length the helper must still
        // cap the read at max_bytes + 1 via Read::take and reject the extra
        // byte after reading — the path that protects against a file growing
        // after its metadata sample or a length-less stream. Here
        // max_bytes = 16 and the Cursor holds max_bytes + 1 = 17 bytes.
        let mut overflow = std::io::Cursor::new(vec![0u8; 17]);
        let error = read_bounded(&mut overflow, None, 16, Path::new("bounded-stream"))
            .expect_err("a stream one byte over the cap must be rejected");
        assert_eq!(
            error,
            "bounded-stream: exceeds maximum allowed size of 16 bytes"
        );

        // A stream of exactly the cap is accepted and returned verbatim.
        let mut exact = std::io::Cursor::new(vec![b'z'; 16]);
        let bytes = read_bounded(&mut exact, None, 16, Path::new("bounded-stream"))
            .expect("a stream at exactly the cap is accepted");
        assert_eq!(bytes.len(), 16);
        assert!(bytes.iter().all(|byte| *byte == b'z'));
    }

    /// Issue #497: `bounded_diagnostic` enforces an INCLUSIVE byte ceiling on
    /// the final string after CR/LF flattening and the ellipsis, so a capped
    /// diagnostic is never `max_bytes + 3` (the old `cut at cap + "..."`).
    #[test]
    fn bounded_diagnostic_respects_inclusive_post_ellipsis_byte_cap() {
        // Short input is returned unchanged (CR/LF flattened to spaces).
        assert_eq!(bounded_diagnostic("hello", 256), "hello");
        assert_eq!(bounded_diagnostic("a\nb\r\nc", 256), "a b  c");

        // ASCII overflow at cap 64: prefix is 61 bytes + "..." = exactly 64.
        let long = "x".repeat(400);
        let out = bounded_diagnostic(&long, 64);
        assert!(out.len() <= 64, "len {} > 64: {out:?}", out.len());
        assert!(out.ends_with("..."));
        assert_eq!(out.len(), 64);
        assert_eq!(out[..61], "x".repeat(61));

        // At cap 256 the same invariant holds (the PR's main call site).
        let out256 = bounded_diagnostic(&long, 256);
        assert!(out256.len() <= 256);
        assert_eq!(out256.len(), 256);
        assert!(out256.ends_with("..."));

        // Multibyte scalars crossing the cut land on a char boundary and the
        // ellipsis still fits inside the cap (no split UTF-8, no overshoot).
        let multibyte = "汉".repeat(200); // 3 bytes each
        for cap in [10, 16, 64, 256] {
            let out = bounded_diagnostic(&multibyte, cap);
            assert!(out.len() <= cap, "cap {cap}: len {}", out.len());
            assert!(out.is_char_boundary(out.len()));
            assert!(out.ends_with("..."));
            let prefix = &out[..out.len() - 3];
            assert_eq!(prefix.len() % 3, 0, "cap {cap} prefix not char-aligned");
        }

        // A cap too small for the ellipsis still returns a bounded,
        // char-aligned prefix rather than panicking.
        let tiny = bounded_diagnostic(&multibyte, 2);
        assert!(tiny.len() <= 2);
        assert!(tiny.is_char_boundary(tiny.len()));
    }

    /// Issue #497: the malformed-OID diagnostic caps the Debug-escaped
    /// rendering, so quotes/backslashes/control bytes cannot expand the
    /// message past the ceiling after `{:?}` escaping.
    #[test]
    fn d6_snapshot_id_caps_debug_escaped_malformed_oid() {
        let ledger = spawn_host::InMemoryRefLedger::new();
        let nasty = format!("{}\"\\\n{}", "a".repeat(100), "b".repeat(100));
        let error = d6_snapshot_id(&ledger, &nasty).expect_err("malformed OID");
        assert!(error.starts_with("invalid commit "), "{error}");
        // The displayed diagnostic is the Debug form capped at 64 bytes; the
        // whole error (prefix + value) stays well under a generous bound.
        assert!(error.len() < 200, "error too long: {}", error.len());
    }
}

// ── RC8: backward-compatible gate env for old spawn-node builds ───────────

#[cfg(test)]
mod rc8_gate_env_compat_tests {
    use super::{NEW_NODE_GATE_ENV_SWITCH, grant_env_compat, new_node_gate_env_enabled};

    fn gate_env() -> Vec<(String, String)> {
        vec![
            (
                "SPAWN_GATE_IMPACTED_CRATES".to_string(),
                "spawn-cli,spawn-postgres".to_string(),
            ),
            ("LANG".to_string(), "C.UTF-8".to_string()),
        ]
    }

    #[test]
    fn the_new_node_only_env_is_stripped_by_default_for_old_nodes() {
        // spawn-node v0.1.11's fail-closed GATE_ENV allowlist rejects the
        // whole grant when SPAWN_GATE_IMPACTED_CRATES is present (production
        // n252 gate refused every 5 s). The default keeps grants compatible.
        let env = grant_env_compat(&gate_env(), false);
        assert!(
            !env.contains_key("SPAWN_GATE_IMPACTED_CRATES"),
            "the perf hint is stripped until the node allowlist rolls out: {env:?}"
        );
        // Ordinary gate env and the forced defaults survive.
        assert_eq!(env.get("LANG").map(String::as_str), Some("C.UTF-8"));
        assert!(env.contains_key("SPAWN_GATE_MIN_FREE_GB"));
    }

    #[test]
    fn the_rollout_switch_forwards_the_new_env() {
        let env = grant_env_compat(&gate_env(), true);
        assert_eq!(
            env.get("SPAWN_GATE_IMPACTED_CRATES").map(String::as_str),
            Some("spawn-cli,spawn-postgres")
        );
    }

    #[test]
    fn the_rollout_switch_parses_only_a_trimmed_one() {
        let enabled = |value: Option<&str>| {
            new_node_gate_env_enabled(move |name| {
                (name == NEW_NODE_GATE_ENV_SWITCH)
                    .then(|| value.map(str::to_string))
                    .flatten()
            })
        };
        assert!(enabled(Some("1")));
        assert!(enabled(Some(" 1 ")));
        assert!(!enabled(Some("0")));
        assert!(!enabled(Some("yes")));
        assert!(!enabled(Some("")));
        assert!(!enabled(None));
    }

    /// RC9: a controller pack missing every `bin/spawn-gate*` slot used to
    /// surface only as a vague remote gate `exit 3` within 2 s on every
    /// node. The pre-pack verification now names the missing slots, the
    /// symptom and the exact remediation in one diagnosable error.
    #[test]
    fn rc9_missing_gate_bin_diagnostic_names_slots_symptom_and_fix() {
        let message = super::controller_gate_bin_missing_diagnostic(std::path::Path::new(
            "/data01/spawn-rsi/controllers/spawn-deadbeef",
        ));
        for slot in [
            "bin/spawn-gate",
            "bin/spawn-gate-linux-x86_64",
            "bin/spawn-gate-linux-aarch64",
        ] {
            assert!(message.contains(slot), "names the slot {slot}: {message}");
        }
        assert!(
            message.contains("exit 3"),
            "names the observed symptom: {message}"
        );
        assert!(
            message.contains("deploy/controller.sh build") && message.contains("gate-fetch.sh"),
            "names the remediation: {message}"
        );
        assert!(
            message.contains("SPAWN_GATE_BIN"),
            "explains why the host pin does not help remote nodes: {message}"
        );
        assert!(
            message.contains("spawn-deadbeef"),
            "names the controller pack: {message}"
        );
    }
}

#[cfg(test)]
mod keepalive_pool_tests {
    //! Track 2B Task 3: the AdminBridge keeps one HTTP/1.1 connection alive
    //! across HEAD + small PUT (no `Expect: 100-continue`) + GET + DELETE,
    //! and transparently reconnects once when the pooled idle socket was
    //! closed by the server.

    use super::{AdminBridge, Stopped, Upload};
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    const TOKEN: &str = "keepalive-test-token-0123456789abcdef";
    static DIR_SEQ: AtomicU64 = AtomicU64::new(0);

    fn scratch_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "spawn-cli-ka-{name}-{}-{}",
            std::process::id(),
            DIR_SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn token_file(dir: &std::path::Path) -> PathBuf {
        let path = dir.join("admin.token");
        std::fs::write(&path, TOKEN).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        path
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct RecordedRequest {
        method: String,
        target: String,
        expect_continue: bool,
        connection_header: String,
        body_len: u64,
    }

    /// Reads one request (head + Content-Length body) from a buffered
    /// connection and records it. Returns the request line.
    fn read_and_record(
        reader: &mut BufReader<TcpStream>,
        records: &Mutex<Vec<RecordedRequest>>,
    ) -> std::io::Result<String> {
        let mut request_line = String::new();
        reader.read_line(&mut request_line)?;
        let mut content_length = 0u64;
        let mut expect_continue = false;
        let mut connection_header = String::new();
        loop {
            let mut line = String::new();
            let read = reader.read_line(&mut line)?;
            if read == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "closed between headers",
                ));
            }
            if line == "\r\n" || line == "\n" {
                break;
            }
            let Some((name, value)) = line.trim_end_matches(['\r', '\n']).split_once(':') else {
                continue;
            };
            let name = name.trim();
            let value = value.trim();
            if name.eq_ignore_ascii_case("Content-Length") {
                content_length = value.parse().unwrap_or(0);
            } else if name.eq_ignore_ascii_case("Expect")
                && value
                    .split(',')
                    .any(|token| token.trim().eq_ignore_ascii_case("100-continue"))
            {
                expect_continue = true;
            } else if name.eq_ignore_ascii_case("Connection") {
                connection_header = value.to_string();
            }
        }
        let body_len = usize::try_from(content_length).expect("test Content-Length fits usize");
        let mut body = vec![0u8; body_len];
        if content_length > 0 {
            reader.read_exact(&mut body)?;
        }
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or("").to_string();
        let target = parts.next().unwrap_or("").to_string();
        records.lock().unwrap().push(RecordedRequest {
            method,
            target,
            expect_continue,
            connection_header,
            body_len: content_length,
        });
        Ok(request_line.trim_end().to_string())
    }

    fn write_response(stream: &mut TcpStream, status: u16, reason: &str, body: &[u8]) {
        let head = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(body);
        let _ = stream.flush();
    }

    /// A mock bridge that serves every request on a keep-alive connection
    /// and counts accepted TCP connections.
    struct KeepAliveMock {
        addr: SocketAddr,
        connections: Arc<AtomicUsize>,
        records: Arc<Mutex<Vec<RecordedRequest>>>,
        _server: thread::JoinHandle<()>,
    }

    impl KeepAliveMock {
        fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let connections = Arc::new(AtomicUsize::new(0));
            let records = Arc::new(Mutex::new(Vec::new()));
            let conns = Arc::clone(&connections);
            let recs = Arc::clone(&records);
            let server = thread::spawn(move || {
                for incoming in listener.incoming() {
                    let Ok(stream) = incoming else { break };
                    conns.fetch_add(1, Ordering::SeqCst);
                    let recs = Arc::clone(&recs);
                    // Detached per-connection loop; the read timeout bounds
                    // how long a idle mock connection lingers.
                    thread::spawn(move || {
                        let _ = stream.set_nodelay(true);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        while let Ok(line) = read_and_record(&mut reader, &recs) {
                            let mut stream = reader.get_ref().try_clone().unwrap();
                            let mut parts = line.split_whitespace();
                            let method = parts.next().unwrap_or("");
                            let target = parts.next().unwrap_or("");
                            let body: &[u8] = match (method, target) {
                                ("PUT", _) => b"ok".as_slice(),
                                ("GET", t) if t.contains("meta") => b"hello-keepalive".as_slice(),
                                _ => b"".as_slice(),
                            };
                            write_response(&mut stream, 200, "OK", body);
                        }
                    });
                }
            });
            Self {
                addr,
                connections,
                records,
                _server: server,
            }
        }

        fn call_bridge(&self, dir: &std::path::Path) -> AdminBridge {
            AdminBridge::new(&format!("http://{}", self.addr), &token_file(dir)).unwrap()
        }
    }

    #[test]
    fn one_tcp_connection_serves_head_small_put_get_and_delete() {
        let dir = scratch_dir("sequence");
        let mock = KeepAliveMock::start();
        let bridge = mock.call_bridge(&dir);
        let stopped: Stopped<'_> = &|| false;
        let deadline = Instant::now() + Duration::from_secs(15);

        let head = bridge
            .call(
                "HEAD",
                "/internal/v1/artifacts/sha256/aa",
                Upload::Empty,
                deadline,
                stopped,
            )
            .unwrap();
        assert_eq!(head.status, 200);

        // 128 bytes is well under the 1 MiB Expect threshold.
        let put_body = vec![0xABu8; 128];
        let put = bridge
            .call(
                "PUT",
                "/internal/v1/artifacts/sha256/bb",
                Upload::Bytes(&put_body),
                deadline,
                stopped,
            )
            .unwrap();
        assert_eq!(put.status, 200);
        assert_eq!(put.body, b"ok");

        let get = bridge
            .call(
                "GET",
                "/internal/v1/results/job-1.1/meta.json",
                Upload::Empty,
                deadline,
                stopped,
            )
            .unwrap();
        assert_eq!(get.status, 200);
        assert_eq!(get.body, b"hello-keepalive");

        let delete = bridge
            .call(
                "DELETE",
                "/internal/v1/results/job-1.1/log",
                Upload::Empty,
                deadline,
                stopped,
            )
            .unwrap();
        assert_eq!(delete.status, 200);

        // Every response was fully read and keep-alive: exactly one TCP
        // connection carried all four requests.
        assert_eq!(
            mock.connections.load(Ordering::SeqCst),
            1,
            "HEAD+PUT+GET+DELETE must share one connection"
        );
        let records = mock.records.lock().unwrap();
        assert_eq!(records.len(), 4);
        assert_eq!(
            records
                .iter()
                .map(|r| r.method.as_str())
                .collect::<Vec<_>>(),
            ["HEAD", "PUT", "GET", "DELETE"]
        );
        assert_eq!(records[1].body_len, 128, "the PUT body arrived intact");
        assert!(
            !records[1].expect_continue,
            "a <1 MiB PUT must not send Expect: 100-continue"
        );
        for record in records.iter() {
            assert!(
                record
                    .connection_header
                    .split(',')
                    .any(|token| token.trim().eq_ignore_ascii_case("keep-alive")),
                "request sent Connection: keep-alive, got {:?}",
                record.connection_header
            );
        }
        drop(records);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_stale_pooled_idle_socket_is_reconnected_once_and_the_call_retried() {
        let dir = scratch_dir("stale");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr: SocketAddr = listener.local_addr().unwrap();
        let connections = Arc::new(AtomicUsize::new(0));
        let second_request = Arc::new(Mutex::new(Vec::<String>::new()));

        let conns = Arc::clone(&connections);
        let second = Arc::clone(&second_request);
        let server = thread::spawn(move || {
            // Connection 1: answer the first HEAD keep-alive, then close the
            // idle socket out from under the client's pool. The buffered
            // reader's clone must drop before the owned stream so the FIN is
            // actually sent.
            {
                let (mut first, _) = listener.accept().unwrap();
                conns.fetch_add(1, Ordering::SeqCst);
                {
                    let mut reader = BufReader::new(first.try_clone().unwrap());
                    let _ = read_and_record(&mut reader, &Mutex::new(Vec::new()));
                }
                write_response(&mut first, 200, "OK", b"");
                let _ = first.flush();
            }

            // Connection 2: the transparent retry's fresh socket.
            let (mut second_stream, _) = listener.accept().unwrap();
            conns.fetch_add(1, Ordering::SeqCst);
            let mut reader = BufReader::new(second_stream.try_clone().unwrap());
            let request_line =
                read_and_record(&mut reader, &Mutex::new(Vec::new())).unwrap_or_default();
            second.lock().unwrap().push(request_line);
            write_response(&mut second_stream, 200, "OK", b"recovered");
            let _ = second_stream.flush();
            // Keep the retry socket alive until the client has read.
            thread::sleep(Duration::from_millis(300));
        });

        let bridge = AdminBridge::new(&format!("http://{addr}"), &token_file(&dir)).unwrap();
        let stopped: Stopped<'_> = &|| false;
        let deadline = Instant::now() + Duration::from_secs(15);

        let first = bridge
            .call(
                "HEAD",
                "/internal/v1/results/job-1.1/meta.json",
                Upload::Empty,
                deadline,
                stopped,
            )
            .unwrap();
        assert_eq!(first.status, 200);
        // Let the server's close reach the client so the pooled socket is
        // observably stale on the next call.
        thread::sleep(Duration::from_millis(200));

        let retried = bridge
            .call(
                "GET",
                "/internal/v1/results/job-1.1/log",
                Upload::Empty,
                deadline,
                stopped,
            )
            .expect("the stale pooled socket triggers one reconnect and the retry succeeds");
        assert_eq!(retried.status, 200);
        assert_eq!(retried.body, b"recovered");
        assert_eq!(
            connections.load(Ordering::SeqCst),
            2,
            "exactly one fresh connection was opened for the retry"
        );
        let lines = second_request.lock().unwrap();
        assert_eq!(lines.len(), 1);
        assert!(
            lines[0].starts_with("GET /internal/v1/results/job-1.1/log HTTP/1.1"),
            "the retried request reached the fresh connection: {}",
            lines[0]
        );
        drop(lines);
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cloning_the_bridge_shares_the_pool_and_keeps_identity() {
        let dir = scratch_dir("clone");
        let mock = KeepAliveMock::start();
        let bridge = mock.call_bridge(&dir);
        let cloned = bridge.clone();
        assert_eq!(bridge, cloned);
        // The clone shares the same pool Arc: a call through one populates
        // the socket the other reuses (one connection total).
        let stopped: Stopped<'_> = &|| false;
        let deadline = Instant::now() + Duration::from_secs(15);
        bridge
            .call("HEAD", "/a", Upload::Empty, deadline, stopped)
            .unwrap();
        cloned
            .call("GET", "/b", Upload::Empty, deadline, stopped)
            .unwrap();
        assert_eq!(mock.connections.load(Ordering::SeqCst), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn proactive_idle_rotation_discards_socket_past_threshold() {
        let dir = scratch_dir("idle-rotate");
        let mock = KeepAliveMock::start();
        let bridge = mock.call_bridge(&dir);
        let stopped: Stopped<'_> = &|| false;
        let deadline = Instant::now() + Duration::from_secs(15);

        bridge
            .call("HEAD", "/first", Upload::Empty, deadline, stopped)
            .unwrap();
        assert_eq!(mock.connections.load(Ordering::SeqCst), 1);

        // Inspect exact boundary on take_pooled without sleeping 50s:
        // 49s keeps the socket; 50s discards it.
        let (stream, last_used) = bridge
            .pool
            .lock()
            .unwrap()
            .take()
            .expect("pooled socket after keep-alive exchange");
        bridge.put_pooled(stream, last_used);
        let kept = bridge
            .take_pooled(
                last_used + super::ADMIN_KEEPALIVE_MAX_IDLE.saturating_sub(Duration::from_secs(1)),
            )
            .expect("49s idle socket must still be reused");
        bridge.put_pooled(kept, last_used);
        assert!(
            bridge
                .take_pooled(last_used + super::ADMIN_KEEPALIVE_MAX_IDLE)
                .is_none(),
            "50s idle socket must be discarded proactively"
        );
        // Re-populate and backdate past 50s -> call() proactively opens connection #3.
        bridge
            .call("HEAD", "/reseed", Upload::Empty, deadline, stopped)
            .unwrap();
        assert_eq!(mock.connections.load(Ordering::SeqCst), 2);
        if let Some(old) = Instant::now().checked_sub(super::ADMIN_KEEPALIVE_MAX_IDLE) {
            let (s, _) = bridge.pool.lock().unwrap().take().unwrap();
            bridge.put_pooled(s, old);
            bridge
                .call("GET", "/rotated", Upload::Empty, deadline, stopped)
                .unwrap();
            assert_eq!(mock.connections.load(Ordering::SeqCst), 3);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
