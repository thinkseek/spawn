//! `POST /node/v1/heartbeat` (section 3.1) and its answer.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::codec::{is_build_sha, is_lower_hex, is_node_version};
use crate::envelope::is_job_id;
use crate::grant::SignedGrant;
use crate::json::{self, OrderedMap};
use crate::spec::Holds;
use crate::{Error, Limit, VERSION};

/// `next_beat_ms` while the node holds a lease or a pending result, was
/// just granted one, or its cell has a queued job.
pub const NEXT_BEAT_BUSY_MS: u64 = 5_000;
/// `next_beat_ms` otherwise.
pub const NEXT_BEAT_IDLE_MS: u64 = 30_000;
/// The most grants one answer carries.
pub const MAX_GRANTS_PER_ANSWER: usize = 2;
/// The most `warm_bases` a beat lists.
pub const MAX_WARM_BASES: usize = 4;
/// The optional `features` key by which a gateway advertises that it
/// accepts an execution's usage-source report (spawn#731). A node sends the
/// extension only while the last signed answer carries the key, so the
/// reader deploys first and a rolled-back gateway never sees it.
pub const FEATURE_USAGE_REPORT: &str = "usage-report";
/// The usage-report feature's version.
pub const FEATURE_USAGE_REPORT_VERSION: u64 = 1;
/// Edges closer than this are coalesced into one beat.
pub const EDGE_COALESCE_MS: u64 = 500;
/// Maximum valid battery charge percentage (`0..=100`).
pub const MAX_BATTERY_PCT: u8 = 100;
/// Maximum remaining battery estimate in minutes (matches PG 9-digit limit).
pub const MAX_REMAINING_MINS: u32 = 999_999_999;
/// The largest scratch budget a beat states, in MiB: 2^43 − 1, the most
/// bytes an `int64` counts (Go `proto.MaxTmpfsBudgetMB`).
pub const MAX_SCRATCH_BUDGET_MB: u64 = (1 << 43) - 1;
/// The most `disks` a beat lists (Go `proto.MaxBeatDisks`).
pub const MAX_BEAT_DISKS: usize = 8;
/// The longest disk mount point, in bytes (Go `proto.MaxMountPointLen`).
pub const MAX_MOUNT_POINT_LEN: usize = 256;
/// The longest filesystem type, in bytes (Go `proto.MaxFSTypeLen`).
pub const MAX_FS_TYPE_LEN: usize = 32;
/// The most `unready_reasons` a beat lists.
pub const MAX_UNREADY_REASONS: usize = 8;
/// The most paths a `root_disk_misuse` names.
pub const MAX_MISUSED_PATHS: usize = 4;
/// The node paths a `root_disk_misuse` may name (Go `proto.Path*`).
pub const MISUSED_PATHS: [&str; 4] = ["agent_work_root", "cas", "tmpdir", "work_root"];
/// Largest release/upgrade sequence: 2^53 − 1, matching the ledger's
/// `c_max` numeric bound in `spawn_node_beat_valid`.
pub const MAX_UPGRADE_SEQ: u64 = crate::codec::MAX_SAFE - 1;
/// Most platform assets one release offer carries (the ledger setter allows 16).
pub const MAX_RELEASE_ASSETS: usize = 16;
/// Maximum release tag length (mirrors the ledger `tag` check).
pub const MAX_RELEASE_TAG_LEN: usize = 64;
/// The `sha256:` prefix of a content-addressed asset digest.
pub const ASSET_DIGEST_PREFIX: &str = "sha256:";

/// A node's auto-upgrade phase, as its latest beat reports it (issue #350).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpgradeState {
    /// The node is fetching, verifying, staging or installing the offer.
    Upgrading,
    /// The upgrade failed and the node is back on (or staying on) the old build.
    RolledBack,
}

/// The closed vocabulary of why an upgrade did not complete
/// (spawn-node#26). The wire words are snake_case; [`UpgradeReason::human`]
/// gives the exact fleet-visibility text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpgradeReason {
    /// Fetching the release assets failed.
    FetchFailed,
    /// A checksum/signature verification failed.
    VerifyFailed,
    /// The new binary crashed repeatedly.
    CrashLoop,
    /// The upgrading node stopped beating within the 120 s window.
    NoBeat,
}

impl UpgradeReason {
    /// The wire word this reason serializes to.
    pub fn as_wire(self) -> &'static str {
        match self {
            Self::FetchFailed => "fetch_failed",
            Self::VerifyFailed => "verify_failed",
            Self::CrashLoop => "crash_loop",
            Self::NoBeat => "no_beat",
        }
    }

    /// The exact human text used by `spawn node list`, `/api/nodes` and the
    /// Web UI rollout line (`rolled back from <tag>: <text>`).
    pub fn human(self) -> &'static str {
        match self {
            Self::FetchFailed => "fetch failed",
            Self::VerifyFailed => "verify failed",
            Self::CrashLoop => "crash loop",
            Self::NoBeat => "no beat within 120 s",
        }
    }
}

/// A beat's optional `upgrade` block: the node's progress on release `seq`.
/// Absent on older daemons; the ledger's `spawn_node_beat_valid` applies the
/// same closed grammar.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Upgrade {
    /// The monotonic release sequence this upgrade belongs to
    /// (`1..=[`MAX_UPGRADE_SEQ`]`).
    pub seq: u64,
    /// The node's current upgrade phase.
    pub state: UpgradeState,
    /// The target release's build SHA: 7 to 64 lowercase hex digits.
    pub build_sha: String,
    /// The closed failure reason. Required for
    /// [`UpgradeState::RolledBack`]; optional while [`UpgradeState::Upgrading`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<UpgradeReason>,
}

impl Upgrade {
    /// Strict shape and bounds, mirroring the ledger's beat validation.
    pub fn validate(&self) -> Result<(), Error> {
        if !(1..=MAX_UPGRADE_SEQ).contains(&self.seq) {
            return Err(Error::Body("upgrade.seq"));
        }
        if !is_build_sha(&self.build_sha) {
            return Err(Error::Body("upgrade.build_sha"));
        }
        if self.state == UpgradeState::RolledBack && self.reason.is_none() {
            return Err(Error::Body("upgrade.reason"));
        }
        Ok(())
    }
}

/// The active fleet release carried in an Ack's optional `release` key
/// (issue #350). The gateway copies the ledger answer verbatim; old nodes
/// ignore the unknown key, and a missing key means no offer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Release {
    /// The monotonic release sequence (never reused, even after `release off`).
    pub seq: u64,
    /// The release tag: an optional single leading `v` plus 1..=64 of
    /// `[A-Za-z0-9._-]`.
    pub tag: String,
    /// The release's embedded commit SHA: 7 to 64 lowercase hex digits.
    pub build_sha: String,
    /// Platform key (`linux/amd64`, `linux/arm64`) to the staged asset
    /// digest (`sha256:<64 lowercase hex>`), in ledger order.
    pub assets: OrderedMap<String>,
}

impl Release {
    /// Strict shape and bounds, mirroring `spawn_node_set_release`.
    pub fn validate(&self) -> Result<(), Error> {
        if !(1..=MAX_UPGRADE_SEQ).contains(&self.seq) {
            return Err(Error::Body("release.seq"));
        }
        if !is_release_tag(&self.tag) {
            return Err(Error::Body("release.tag"));
        }
        if !is_build_sha(&self.build_sha) {
            return Err(Error::Body("release.build_sha"));
        }
        if self.assets.is_empty() || self.assets.0.len() > MAX_RELEASE_ASSETS {
            return Err(Error::Body("release.assets"));
        }
        for (platform, digest) in &self.assets.0 {
            if !is_platform_key(platform) || !is_asset_digest(digest) {
                return Err(Error::Body("release.assets"));
            }
        }
        Ok(())
    }
}

/// `^v?[A-Za-z0-9._-]{1,64}$` with the optional leading `v` counted outside
/// the 1..=64 body (mirrors the ledger tag check).
fn is_release_tag(tag: &str) -> bool {
    let body = tag.strip_prefix('v').unwrap_or(tag);
    (1..=MAX_RELEASE_TAG_LEN).contains(&body.len())
        && body
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// `^[A-Za-z0-9._-]{1,64}/[A-Za-z0-9._-]{1,64}$`: a `GOOS/GOARCH` platform
/// key such as `linux/amd64`. Splitting at the first slash and validating
/// both tokens rejects extra slashes (a token may not contain `/`).
fn is_platform_key(key: &str) -> bool {
    let Some((os, arch)) = key.split_once('/') else {
        return false;
    };
    let token = |part: &str| {
        (1..=MAX_RELEASE_TAG_LEN).contains(&part.len())
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    };
    token(os) && token(arch)
}

/// `sha256:` followed by exactly 64 lowercase hex digits.
fn is_asset_digest(value: &str) -> bool {
    let Some(hex) = value.strip_prefix(ASSET_DIGEST_PREFIX) else {
        return false;
    };
    hex.len() == 64 && is_lower_hex(hex, 64)
}

/// The node's own wish (`state`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeState {
    /// Node holds no active work and is available for grants.
    Idle,
    /// Node is running or holding active leases.
    Active,
    /// Node is finishing existing leases and refuses new grants.
    Draining,
}

/// Why the beat is sent now (`edge`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Edge {
    /// Initial beat sent right after node boot.
    Boot,
    /// Periodic scheduled beat.
    Timer,
    /// Beat triggered immediately because an execution slot freed up.
    SlotFree,
    /// Beat triggered immediately upon finishing a job result.
    Completed,
    /// Beat triggered upon accepting or acting on a grant.
    Grant,
    /// Beat triggered to deliver sync or artifact state.
    Sync,
}

/// A lease's informational phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// Node is fetching workspace inputs or artifacts.
    Fetching,
    /// Node is executing the job workload.
    Running,
    /// Node is collecting and hashing job outputs.
    Collecting,
}

/// A filesystem's part in placement (Go `proto.DiskRole`, O55 #2's
/// `MountRole`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MountRole {
    /// `/`.
    Root,
    /// A writable local disk: where node data belongs (L1).
    Data,
    /// A sized tmpfs or ramfs, held in RAM (L0).
    Memory,
    /// A read-only or boot filesystem.
    Other,
}

/// One filesystem of a beat's `disks` (Go `proto.Disk`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Disk {
    /// A clean absolute path of at most [`MAX_MOUNT_POINT_LEN`] printable bytes.
    pub mount_point: String,
    /// `[A-Za-z0-9._-]`, at most [`MAX_FS_TYPE_LEN`] bytes.
    pub fs_type: String,
    /// `root` exactly for `/`; `data` is never read-only.
    pub role: MountRole,
    /// Mounted read-only (absent when not).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read_only: bool,
    /// Size in bytes.
    pub total_bytes: u64,
    /// Available bytes, within `total_bytes`.
    pub avail_bytes: u64,
    /// df's Use%, at most 100.
    pub used_pct: u8,
}

/// A beat's placement advisory (Go `proto.RootDiskMisuse`): node paths on
/// `/` while a data disk is far roomier.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootDiskMisuse {
    /// One to [`MAX_MISUSED_PATHS`] of [`MISUSED_PATHS`], sorted, distinct.
    pub paths: Vec<String>,
    /// The data disk to move them to (a mount point, never `/`).
    pub recommend: String,
}

/// A clean absolute path (Go `path.Clean(p) == p`) of at most
/// [`MAX_MOUNT_POINT_LEN`] bytes without a control character.
fn is_mount_point(path: &str) -> bool {
    path.len() <= MAX_MOUNT_POINT_LEN
        && !path.chars().any(|c| c < ' ' || c == '\u{7f}')
        && (path == "/"
            || (path.starts_with('/')
                && path[1..]
                    .split('/')
                    .all(|segment| !matches!(segment, "" | "." | ".."))))
}

/// `^[a-z][a-z0-9_]{0,31}$`: an unready reason, known to this side or not.
fn is_unready_reason(reason: &str) -> bool {
    let bytes = reason.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 32
        && bytes[0].is_ascii_lowercase()
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_')
}

/// Sorted (bytewise) and distinct.
fn sorted_distinct(items: &[String]) -> bool {
    items.windows(2).all(|pair| pair[0] < pair[1])
}

impl Disk {
    /// Go `proto.ValidateDisk`.
    pub fn validate(&self) -> Result<(), Error> {
        let fs_type = self.fs_type.as_bytes();
        if !is_mount_point(&self.mount_point)
            || fs_type.is_empty()
            || fs_type.len() > MAX_FS_TYPE_LEN
            || !fs_type
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
            || (self.role == MountRole::Root) != (self.mount_point == "/")
            || (self.role == MountRole::Data && self.read_only)
            || self.avail_bytes > self.total_bytes
            || self.used_pct > 100
        {
            return Err(Error::Body("disks"));
        }
        Ok(())
    }
}

/// A pool's free and total slots.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pool {
    /// Available capacity units in the pool.
    pub free: u64,
    /// Total configured capacity units in the pool.
    pub total: u64,
}

/// A lease the node holds and has not finished.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lease {
    /// Identifier of the leased job.
    pub job_id: String,
    /// Monotonic epoch identifying this lease assignment.
    pub lease_epoch: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Optional execution phase; stripped first when trimming past 4 KB.
    pub phase: Option<Phase>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Elapsed runtime in seconds; stripped with `phase` under 4 KB trim.
    pub elapsed_s: Option<u64>,
}

/// A job at one lease epoch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseRef {
    /// Identifier of the referenced job.
    pub job_id: String,
    /// Lease epoch of the referenced job.
    pub lease_epoch: u64,
}

/// Power and battery telemetry reported optionally by a worker node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PowerTelemetry {
    /// Whether the worker is connected to AC power.
    pub on_ac: bool,
    #[serde(default)]
    /// Remaining battery percentage (`0..=100`), when running on battery.
    pub battery_pct: Option<u8>,
    /// Whether the battery is currently charging.
    pub charging: bool,
    #[serde(default)]
    /// Estimated remaining battery runtime in minutes, if available.
    pub remaining_mins: Option<u32>,
}

impl PowerTelemetry {
    /// Validate power telemetry bounds (`battery_pct <= 100`, `remaining_mins <= 999_999_999`).
    pub fn validate(&self) -> Result<(), Error> {
        if self.battery_pct.is_some_and(|pct| pct > MAX_BATTERY_PCT) {
            return Err(Error::Body("power.battery_pct"));
        }
        if self
            .remaining_mins
            .is_some_and(|mins| mins > MAX_REMAINING_MINS)
        {
            return Err(Error::Body("power.remaining_mins"));
        }
        Ok(())
    }
}

/// A heartbeat body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Beat {
    /// Protocol version (must equal [`VERSION`]).
    pub v: u64,
    /// Logical cell identifier assigned to this node.
    pub cell_id: String,
    /// Node's current scheduling state.
    pub state: NodeState,
    /// 64-char lowercase hex SHA-256 of the node's active [`NodeSpec`](crate::spec::NodeSpec).
    pub spec_sha256: String,
    /// What is free after every lease the node holds, pool by pool.
    pub capacities: OrderedMap<Pool>,
    /// Free and total ephemeral tmpfs budget in MiB: the RAM tier (L0),
    /// whose free part follows the node's memory (§1.2).
    pub tmpfs_budget_mb: Pool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Free and total scratch budget in MiB on the data disks (L1), where a
    /// job spills when L0 is short; free within total.
    pub scratch_budget_mb: Option<Pool>,
    #[serde(default)]
    /// Active job leases currently held by the node.
    pub leases: Vec<Lease>,
    #[serde(default)]
    /// Finished job leases awaiting result upload or acknowledgment.
    pub lease_results_pending: Vec<LeaseRef>,
    #[serde(default)]
    /// Up to [`MAX_WARM_BASES`] 40-char git base object IDs kept warm locally.
    pub warm_bases: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// 1-minute host load average scaled by 1000 (milli-load).
    pub load1_milli: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Optional host power and battery telemetry.
    pub power: Option<PowerTelemetry>,
    /// Event that triggered this beat.
    pub edge: Edge,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// The commit the daemon was built at: 7 to 64 lowercase hex digits
    /// (absent: an older daemon, or a build that does not know it).
    pub build_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// The daemon's version string: 1 to 64 bytes of printable ASCII.
    pub node_version: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    /// Why the node takes no new grant (`mem_low`, `disk_low_root`,
    /// `disk_low_workdir`, `executor_missing`; a reason this side does not
    /// know still means unready): at most [`MAX_UNREADY_REASONS`] short
    /// names, sorted and distinct, only on a `draining` beat.
    pub unready_reasons: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// `min(MemTotal, cgroup memory.max)` in bytes; the memory block's three
    /// members come together or not at all.
    pub mem_total_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// `min(MemAvailable, memory.max − memory.current)` in bytes, within
    /// the total.
    pub mem_avail_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// What the RAM tier may hold: `max(0, avail − max(32 GiB, total/4))`
    /// bytes, within available.
    pub ephemeral_ram_budget_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    /// The host's filesystems, at most [`MAX_BEAT_DISKS`], each mount point
    /// once; dropped first when a beat nears 4 KB (after the leases'
    /// phases).
    pub disks: Vec<Disk>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Node paths on `/` that belong on a data disk.
    pub root_disk_misuse: Option<RootDiskMisuse>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// The node's auto-upgrade progress on the active release (issue #350);
    /// absent on daemons that do not upgrade.
    pub upgrade: Option<Upgrade>,
}

impl Beat {
    /// A received beat: within 4 KB, strict JSON, valid fields.
    pub fn parse(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() > Limit::Beat.bytes() {
            return Err(Error::TooLarge {
                limit: Limit::Beat,
                size: bytes.len(),
            });
        }
        let beat: Self = json::parse(bytes)?;
        beat.validate()?;
        Ok(beat)
    }

    /// Validates beat version, hashes, warm bases, job ids, power telemetry,
    /// the optional `build_sha` and `node_version`, and the hardware
    /// telemetry ([`Self::validate_hardware`]).
    pub fn validate(&self) -> Result<(), Error> {
        if self.v != VERSION {
            return Err(Error::Body("v"));
        }
        if !is_lower_hex(&self.spec_sha256, 64) {
            return Err(Error::Body("spec_sha256"));
        }
        if self.warm_bases.len() > MAX_WARM_BASES
            || !self.warm_bases.iter().all(|base| is_lower_hex(base, 40))
        {
            return Err(Error::Body("warm_bases"));
        }
        let ids = self
            .leases
            .iter()
            .map(|lease| &lease.job_id)
            .chain(self.lease_results_pending.iter().map(|lease| &lease.job_id));
        if !ids.into_iter().all(|id| is_job_id(id)) {
            return Err(Error::Body("job_id"));
        }
        if let Some(power) = &self.power {
            power.validate()?;
        }
        if self
            .build_sha
            .as_deref()
            .is_some_and(|sha| !is_build_sha(sha))
        {
            return Err(Error::Body("build_sha"));
        }
        if self
            .node_version
            .as_deref()
            .is_some_and(|version| !is_node_version(version))
        {
            return Err(Error::Body("node_version"));
        }
        if let Some(upgrade) = &self.upgrade {
            upgrade.validate()?;
        }
        self.validate_hardware()
    }

    /// The §1.4 fields, as strictly as the Go node's checks (and the
    /// ledger's `spawn_node_beat_valid`): the memory block whole or absent,
    /// budget ≤ available ≤ total; the scratch budget's free within its
    /// total, at most [`MAX_SCRATCH_BUDGET_MB`]; the unready reasons; the disks; the misuse advisory.
    pub fn validate_hardware(&self) -> Result<(), Error> {
        match (
            self.mem_total_bytes,
            self.mem_avail_bytes,
            self.ephemeral_ram_budget_bytes,
        ) {
            (None, None, None) => {}
            (Some(total), Some(avail), Some(budget)) if budget <= avail && avail <= total => {}
            _ => return Err(Error::Body("memory")),
        }
        if self.scratch_budget_mb.is_some_and(|scratch| {
            scratch.free > scratch.total || scratch.total > MAX_SCRATCH_BUDGET_MB
        }) {
            return Err(Error::Body("scratch_budget_mb"));
        }
        if self.unready_reasons.len() > MAX_UNREADY_REASONS
            || !self
                .unready_reasons
                .iter()
                .all(|reason| is_unready_reason(reason))
            || !sorted_distinct(&self.unready_reasons)
            || (!self.unready_reasons.is_empty() && self.state != NodeState::Draining)
        {
            return Err(Error::Body("unready_reasons"));
        }
        if self.disks.len() > MAX_BEAT_DISKS {
            return Err(Error::Body("disks"));
        }
        for (at, disk) in self.disks.iter().enumerate() {
            disk.validate()?;
            if self.disks[..at]
                .iter()
                .any(|earlier| earlier.mount_point == disk.mount_point)
            {
                return Err(Error::Body("disks"));
            }
        }
        if let Some(misuse) = &self.root_disk_misuse
            && (misuse.paths.is_empty()
                || misuse.paths.len() > MAX_MISUSED_PATHS
                || !misuse
                    .paths
                    .iter()
                    .all(|path| MISUSED_PATHS.contains(&path.as_str()))
                || !sorted_distinct(&misuse.paths)
                || misuse.recommend == "/"
                || !misuse.recommend.starts_with('/')
                || !is_mount_point(&misuse.recommend))
        {
            return Err(Error::Body("root_disk_misuse"));
        }
        Ok(())
    }

    /// The bytes a node sends: the whole beat, or, when that passes 4 KB,
    /// the beat without the leases' `phase` and `elapsed_s`, then also
    /// without its `disks` (and their advisory); a beat that still does not
    /// fit is refused locally.
    pub fn to_bytes(&self) -> Result<Vec<u8>, Error> {
        let full = json::to_vec(self);
        if full.len() <= Limit::Beat.bytes() {
            return Ok(full);
        }
        let mut lean = self.clone();
        for lease in &mut lean.leases {
            lease.phase = None;
            lease.elapsed_s = None;
        }
        let bytes = json::to_vec(&lean);
        if bytes.len() <= Limit::Beat.bytes() {
            return Ok(bytes);
        }
        lean.disks.clear();
        lean.root_disk_misuse = None;
        let bytes = json::to_vec(&lean);
        if bytes.len() <= Limit::Beat.bytes() {
            Ok(bytes)
        } else {
            Err(Error::TooLarge {
                limit: Limit::Beat,
                size: bytes.len(),
            })
        }
    }
}

/// A lease the ledger does not hold for the node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fenced {
    /// Identifier of the fenced job.
    pub job_id: String,
    /// Lease epoch rejected by the ledger.
    pub lease_epoch: u64,
    /// Human-readable reason the lease was fenced.
    pub reason: String,
}

/// The answer to a heartbeat (signed as every response is).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ack {
    /// Protocol version (`1`).
    pub v: u64,
    /// Gateway clock timestamp in Unix milliseconds.
    pub server_time_ms: u64,
    /// Suggested delay before the next timer beat in milliseconds.
    pub next_beat_ms: u64,
    /// Lease expiration TTL in seconds.
    pub lease_ttl_s: u64,
    /// Whether the gateway requests a fresh `POST /node/v1/spec`.
    pub need_spec: bool,
    #[serde(default)]
    /// Cache/store holds the gateway instructs the node to sync.
    pub need_sync: Holds,
    #[serde(default)]
    /// Active leases renewed by this heartbeat.
    pub renewed: Vec<LeaseRef>,
    #[serde(default)]
    /// Leases the gateway no longer considers valid for this node.
    pub fenced: Vec<Fenced>,
    #[serde(default)]
    /// Pending job results acknowledged by the ledger.
    pub acked_results: Vec<LeaseRef>,
    #[serde(default)]
    /// Signed work grants allocated to the node.
    pub grants: Vec<SignedGrant>,
    /// Whether the node should transition to [`NodeState::Draining`].
    pub drain: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// The active release the ledger offers this node (issue #350); absent
    /// when no offer applies. Old nodes ignore the unknown key.
    pub release: Option<Release>,
    /// Optional capability map (spawn#731): an extension the gateway
    /// accepts, keyed by name, with its version. Absent means none; an
    /// older node ignores the unknown key, and a new node sends an
    /// extension only while this answer advertises it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub features: Option<BTreeMap<String, u64>>,
}

impl Ack {
    /// A received answer: strict JSON, version 1, at most two grants.
    pub fn parse(bytes: &[u8]) -> Result<Self, Error> {
        let ack: Self = json::parse(bytes)?;
        if ack.v != VERSION {
            return Err(Error::Body("v"));
        }
        if ack.grants.len() > MAX_GRANTS_PER_ANSWER {
            return Err(Error::Body("grants"));
        }
        if let Some(release) = &ack.release {
            release.validate()?;
        }
        Ok(ack)
    }

    /// Serializes the heartbeat acknowledgment to JSON bytes.
    pub fn to_bytes(&self) -> Vec<u8> {
        json::to_vec(self)
    }
}
