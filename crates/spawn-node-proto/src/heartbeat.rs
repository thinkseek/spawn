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

#[cfg(test)]
mod tests {
    use super::*;

    fn beat(leases: usize) -> Beat {
        Beat {
            v: 1,
            cell_id: "c0".into(),
            state: NodeState::Active,
            spec_sha256: "0".repeat(64),
            capacities: [("gate_sandbox", Pool { free: 1, total: 4 })]
                .into_iter()
                .collect(),
            tmpfs_budget_mb: Pool { free: 1, total: 2 },
            scratch_budget_mb: None,
            leases: (0..leases)
                .map(|n| Lease {
                    job_id: format!("gate-0123456789ab-{n:08}"),
                    lease_epoch: 1,
                    phase: Some(Phase::Running),
                    elapsed_s: Some(120),
                })
                .collect(),
            lease_results_pending: vec![],
            warm_bases: vec![],
            load1_milli: Some(1250),
            power: None,
            edge: Edge::Timer,
            build_sha: None,
            node_version: None,
            unready_reasons: vec![],
            mem_total_bytes: None,
            mem_avail_bytes: None,
            ephemeral_ram_budget_bytes: None,
            disks: vec![],
            root_disk_misuse: None,
            upgrade: None,
        }
    }

    fn disk(mount_point: &str, role: MountRole) -> Disk {
        Disk {
            mount_point: mount_point.into(),
            fs_type: "xfs".into(),
            role,
            read_only: false,
            total_bytes: 100,
            avail_bytes: 40,
            used_pct: 60,
        }
    }

    #[test]
    fn a_beat_without_build_fields_omits_them_and_parses() {
        let bytes = beat(0).to_bytes().unwrap();
        let text = String::from_utf8(bytes.clone()).unwrap();
        assert!(!text.contains("build_sha") && !text.contains("node_version"));
        let parsed = Beat::parse(&bytes).unwrap();
        assert_eq!(parsed.build_sha, None);
        assert_eq!(parsed.node_version, None);
    }

    #[test]
    fn a_beat_build_sha_and_node_version_roundtrip() {
        let mut with = beat(0);
        with.build_sha = Some("0123456789abcdef0123456789abcdef01234567".into());
        with.node_version = Some("0.1.0".into());
        let bytes = with.to_bytes().unwrap();
        let text = String::from_utf8(bytes.clone()).unwrap();
        assert!(text.ends_with(
            r#""edge":"timer","build_sha":"0123456789abcdef0123456789abcdef01234567","node_version":"0.1.0"}"#
        ));
        assert_eq!(Beat::parse(&bytes).unwrap(), with);
    }

    #[test]
    fn a_beat_with_a_bad_build_sha_or_node_version_is_refused() {
        for sha in ["abc12", "ABCDEF0123", &"a".repeat(65), "xyz1234", ""] {
            let mut bad = beat(0);
            bad.build_sha = Some(sha.into());
            assert_eq!(bad.validate(), Err(Error::Body("build_sha")), "{sha:?}");
            let bytes = json::to_vec(&bad);
            assert_eq!(
                Beat::parse(&bytes),
                Err(Error::Body("build_sha")),
                "{sha:?}"
            );
        }
        for version in ["0.1\u{0}", &"1".repeat(65), "ver\u{e9}", "", "a\nb"] {
            let mut bad = beat(0);
            bad.node_version = Some(version.into());
            assert_eq!(
                bad.validate(),
                Err(Error::Body("node_version")),
                "{version:?}"
            );
        }
        // A non-string value is a shape error, not a silent drop.
        let text = String::from_utf8(beat(0).to_bytes().unwrap())
            .unwrap()
            .replace(r#""edge":"timer""#, r#""edge":"timer","build_sha":1234567"#);
        assert!(matches!(Beat::parse(text.as_bytes()), Err(Error::Shape(_))));
    }

    #[test]
    fn a_beat_power_field_roundtrips_and_enforces_bounds() {
        let mut with_power = beat(0);
        with_power.power = Some(PowerTelemetry {
            on_ac: false,
            battery_pct: Some(100),
            charging: false,
            remaining_mins: Some(MAX_REMAINING_MINS),
        });
        let bytes = with_power.to_bytes().unwrap();
        assert!(bytes.windows(7).any(|w| w == b"\"power\""));
        assert_eq!(Beat::parse(&bytes).unwrap(), with_power);

        let no_power = beat(0).to_bytes().unwrap();
        assert!(!no_power.windows(7).any(|w| w == b"\"power\""));

        let mut bad_pct = beat(0);
        bad_pct.power = Some(PowerTelemetry {
            on_ac: true,
            battery_pct: Some(101),
            charging: true,
            remaining_mins: None,
        });
        assert_eq!(bad_pct.validate(), Err(Error::Body("power.battery_pct")));

        let mut bad_mins = beat(0);
        bad_mins.power = Some(PowerTelemetry {
            on_ac: false,
            battery_pct: Some(50),
            charging: false,
            remaining_mins: Some(MAX_REMAINING_MINS + 1),
        });
        assert_eq!(
            bad_mins.validate(),
            Err(Error::Body("power.remaining_mins"))
        );
    }

    #[test]
    fn a_beat_over_four_kilobytes_drops_phases_first_then_is_refused() {
        let small = beat(2);
        let bytes = small.to_bytes().unwrap();
        assert!(bytes.windows(7).any(|w| w == b"\"phase\""));
        assert_eq!(Beat::parse(&bytes).unwrap(), small);

        let lean = beat(60).to_bytes().unwrap();
        assert!(lean.len() <= 4096);
        assert!(!lean.windows(7).any(|w| w == b"\"phase\""));

        assert!(matches!(
            beat(200).to_bytes(),
            Err(Error::TooLarge {
                limit: Limit::Beat,
                ..
            })
        ));
    }

    #[test]
    fn a_beat_with_bad_fields_is_refused() {
        let mut bad = beat(0);
        bad.warm_bases = vec!["a".repeat(40); 5];
        assert_eq!(bad.validate(), Err(Error::Body("warm_bases")));
        let mut bad = beat(1);
        bad.leases[0].job_id = "../x".into();
        assert_eq!(bad.validate(), Err(Error::Body("job_id")));
        let mut bad = beat(0);
        bad.v = 2;
        assert_eq!(bad.validate(), Err(Error::Body("v")));
        let bytes = String::from_utf8(beat(0).to_bytes().unwrap())
            .unwrap()
            .replace("\"timer\"", "\"sometime\"");
        assert!(matches!(
            Beat::parse(bytes.as_bytes()),
            Err(Error::Shape(_))
        ));
    }

    /// A beat with every §1.4 field, in bounds.
    fn hardware_beat() -> Beat {
        let mut good = beat(1);
        good.mem_total_bytes = Some(2_000);
        good.mem_avail_bytes = Some(1_500);
        good.ephemeral_ram_budget_bytes = Some(0);
        good.scratch_budget_mb = Some(Pool { free: 5, total: 5 });
        good.disks = vec![
            disk("/", MountRole::Root),
            disk("/data01", MountRole::Data),
            disk("/dev/shm", MountRole::Memory),
        ];
        good.root_disk_misuse = Some(RootDiskMisuse {
            paths: vec!["cas".into(), "tmpdir".into()],
            recommend: "/data01".into(),
        });
        good
    }

    /// [`hardware_beat`] changed by `change` is refused naming `field`.
    fn refused(change: fn(&mut Beat), field: &'static str) {
        let mut bad = hardware_beat();
        change(&mut bad);
        assert_eq!(bad.validate(), Err(Error::Body(field)), "{field}");
    }

    /// The §1.4 fields round-trip and are refused out of bounds, field by
    /// field; an older daemon's `mem_available_mb` is read no more.
    #[test]
    fn a_beats_hardware_telemetry_is_strict() {
        let good = hardware_beat();
        let bytes = good.to_bytes().unwrap();
        assert_eq!(Beat::parse(&bytes).unwrap(), good);
        let mut draining = good.clone();
        draining.state = NodeState::Draining;
        draining.unready_reasons =
            vec!["disk_low_workdir".into(), "mem_low".into(), "zz_new".into()];
        assert_eq!(
            Beat::parse(&draining.to_bytes().unwrap()).unwrap(),
            draining
        );

        let old = String::from_utf8(beat(0).to_bytes().unwrap())
            .unwrap()
            .replace(
                r#""edge":"timer""#,
                r#""edge":"timer","mem_available_mb":10"#,
            );
        assert_eq!(Beat::parse(old.as_bytes()).unwrap(), beat(0));

        refused(|b| b.mem_avail_bytes = Some(2_001), "memory");
        refused(|b| b.ephemeral_ram_budget_bytes = Some(1_501), "memory");
        refused(|b| b.ephemeral_ram_budget_bytes = None, "memory");
        refused(
            |b| b.scratch_budget_mb = Some(Pool { free: 6, total: 5 }),
            "scratch_budget_mb",
        );
        refused(
            |b| {
                b.scratch_budget_mb = Some(Pool {
                    free: 0,
                    total: MAX_SCRATCH_BUDGET_MB + 1,
                });
            },
            "scratch_budget_mb",
        );
        let mut widest = hardware_beat();
        widest.scratch_budget_mb = Some(Pool {
            free: MAX_SCRATCH_BUDGET_MB,
            total: MAX_SCRATCH_BUDGET_MB,
        });
        assert_eq!(widest.validate(), Ok(()));
        assert_eq!(MAX_SCRATCH_BUDGET_MB, 8_796_093_022_207);
        refused(
            |b| b.unready_reasons = vec!["mem_low".into()],
            "unready_reasons",
        );
        refused(
            |b| {
                b.state = NodeState::Draining;
                b.unready_reasons = vec!["mem_low".into(), "disk_low_root".into()];
            },
            "unready_reasons",
        );
        refused(
            |b| {
                b.state = NodeState::Draining;
                b.unready_reasons = vec!["mem_low".into(), "mem_low".into()];
            },
            "unready_reasons",
        );
        refused(
            |b| {
                b.state = NodeState::Draining;
                b.unready_reasons = vec!["Mem-Low".into()];
            },
            "unready_reasons",
        );
    }

    /// The disks and the misuse advisory are checked as the Go node checks
    /// them; a role or a size of another shape is refused as a shape.
    #[test]
    fn a_beats_disks_and_their_advisory_are_strict() {
        refused(|b| b.disks[1].mount_point = "/data01/".into(), "disks");
        refused(|b| b.disks[1].mount_point = "/data01/../x".into(), "disks");
        refused(|b| b.disks[1].mount_point = "data01".into(), "disks");
        refused(|b| b.disks[1].mount_point = "/".into(), "disks");
        refused(|b| b.disks[0].role = MountRole::Data, "disks");
        refused(|b| b.disks[1].read_only = true, "disks");
        refused(|b| b.disks[1].avail_bytes = 101, "disks");
        refused(|b| b.disks[1].used_pct = 101, "disks");
        refused(|b| b.disks[1].fs_type = "x fs".into(), "disks");
        refused(|b| b.disks[2].mount_point = "/data01".into(), "disks");
        refused(|b| b.disks = vec![disk("/m", MountRole::Other); 9], "disks");
        refused(
            |b| b.root_disk_misuse.as_mut().unwrap().recommend = "/".into(),
            "root_disk_misuse",
        );
        refused(
            |b| b.root_disk_misuse.as_mut().unwrap().paths = vec!["tmpdir".into(), "cas".into()],
            "root_disk_misuse",
        );
        refused(
            |b| b.root_disk_misuse.as_mut().unwrap().paths = vec!["home".into()],
            "root_disk_misuse",
        );
        let bytes = hardware_beat().to_bytes().unwrap();
        for (from, to) in [
            (r#""role":"data""#, r#""role":"ssd""#),
            (r#""used_pct":60"#, r#""used_pct":300"#),
        ] {
            let text = String::from_utf8(bytes.clone())
                .unwrap()
                .replacen(from, to, 1);
            assert!(
                matches!(Beat::parse(text.as_bytes()), Err(Error::Shape(_))),
                "{to}"
            );
        }
    }

    /// Past 4 KB the leases' phases go first, then the disks.
    #[test]
    fn a_beat_near_four_kilobytes_drops_its_disks_after_the_phases() {
        let mut big = beat(60);
        big.disks = (0..8)
            .map(|n| disk(&format!("/{}", "d".repeat(100 + n)), MountRole::Data))
            .collect();
        let bytes = big.to_bytes().unwrap();
        assert!(bytes.len() <= 4096);
        assert!(!bytes.windows(7).any(|w| w == b"\"disks\""));
        assert!(!bytes.windows(7).any(|w| w == b"\"phase\""));
        let parsed = Beat::parse(&bytes).unwrap();
        assert_eq!((parsed.leases.len(), parsed.disks.len()), (60, 0));
    }

    fn sample_release() -> Release {
        Release {
            seq: 1,
            tag: "v0.7.0".into(),
            build_sha: "0123456789abcdef0123456789abcdef01234567".into(),
            assets: OrderedMap(vec![
                ("linux/amd64".into(), format!("sha256:{}", "a".repeat(64))),
                ("linux/arm64".into(), format!("sha256:{}", "b".repeat(64))),
            ]),
        }
    }

    const MIN_ACK_JSON: &str = r#"{"v":1,"server_time_ms":1,"next_beat_ms":30000,"lease_ttl_s":300,"need_spec":false,"drain":false}"#;

    #[test]
    fn upgrade_reason_wire_and_human_texts_are_exact() {
        assert_eq!(UpgradeReason::FetchFailed.as_wire(), "fetch_failed");
        assert_eq!(UpgradeReason::VerifyFailed.as_wire(), "verify_failed");
        assert_eq!(UpgradeReason::CrashLoop.as_wire(), "crash_loop");
        assert_eq!(UpgradeReason::NoBeat.as_wire(), "no_beat");
        assert_eq!(UpgradeReason::FetchFailed.human(), "fetch failed");
        assert_eq!(UpgradeReason::VerifyFailed.human(), "verify failed");
        assert_eq!(UpgradeReason::CrashLoop.human(), "crash loop");
        assert_eq!(UpgradeReason::NoBeat.human(), "no beat within 120 s");
    }

    #[test]
    fn upgrade_roundtrips_snake_case_and_omits_absent_reason() {
        let upgrading = Upgrade {
            seq: 7,
            state: UpgradeState::Upgrading,
            build_sha: "abcdef0".into(),
            reason: None,
        };
        let text = String::from_utf8(crate::json::to_vec(&upgrading)).unwrap();
        assert!(text.contains(r#""state":"upgrading""#));
        assert!(!text.contains("reason"));
        let back: Upgrade = crate::json::parse(text.as_bytes()).unwrap();
        assert_eq!(back, upgrading);
        upgrading.validate().unwrap();

        let rolled = Upgrade {
            seq: 2,
            state: UpgradeState::RolledBack,
            build_sha: "0123456789abcdef".into(),
            reason: Some(UpgradeReason::NoBeat),
        };
        let text = String::from_utf8(crate::json::to_vec(&rolled)).unwrap();
        assert!(text.contains(r#""state":"rolled_back""#));
        assert!(text.contains(r#""reason":"no_beat""#));
        let back: Upgrade = crate::json::parse(text.as_bytes()).unwrap();
        assert_eq!(back, rolled);
        rolled.validate().unwrap();
    }

    #[test]
    fn upgrade_validation_mirrors_the_ledger_grammar() {
        let good = Upgrade {
            seq: MAX_UPGRADE_SEQ,
            state: UpgradeState::Upgrading,
            build_sha: "0123456789abcdef".into(),
            reason: None,
        };
        good.validate().unwrap();

        let mut bad = good.clone();
        bad.seq = 0;
        assert!(bad.validate().is_err());
        let mut bad = good.clone();
        bad.seq = MAX_UPGRADE_SEQ + 1;
        assert!(bad.validate().is_err());
        let mut bad = good.clone();
        bad.build_sha = "ZZZ".into();
        assert!(bad.validate().is_err());
        let mut bad = good.clone();
        bad.build_sha = "abc".into();
        assert!(bad.validate().is_err());

        let mut rolled_no_reason = good.clone();
        rolled_no_reason.state = UpgradeState::RolledBack;
        rolled_no_reason.reason = None;
        assert!(rolled_no_reason.validate().is_err());

        let mut rolled = rolled_no_reason.clone();
        rolled.reason = Some(UpgradeReason::FetchFailed);
        rolled.validate().unwrap();
    }

    #[test]
    fn beat_carries_upgrade_and_parse_rejects_invalid_blocks() {
        let plain = beat(0);
        let plain_text = String::from_utf8(plain.to_bytes().unwrap()).unwrap();
        assert!(!plain_text.contains("upgrade"));

        let mut with_upgrade = beat(0);
        with_upgrade.upgrade = Some(Upgrade {
            seq: 1,
            state: UpgradeState::Upgrading,
            build_sha: "0123456789abcdef".into(),
            reason: None,
        });
        let bytes = with_upgrade.to_bytes().unwrap();
        let parsed = Beat::parse(&bytes).unwrap();
        assert_eq!(parsed.upgrade, with_upgrade.upgrade);

        let mut bad = with_upgrade.clone();
        bad.upgrade = Some(Upgrade {
            seq: 1,
            state: UpgradeState::RolledBack,
            build_sha: "0123456789abcdef".into(),
            reason: None,
        });
        assert!(Beat::parse(&bad.to_bytes().unwrap()).is_err());

        // An unknown upgrade state word is a Shape error, not a silently
        // accepted enum (the beat's own top-level state stays "active").
        let bytes = with_upgrade.to_bytes().unwrap();
        let text = String::from_utf8(bytes).unwrap();
        let mutated = text.replacen(
            r#""upgrade":{"seq":1,"state":"upgrading""#,
            r#""upgrade":{"seq":1,"state":"weird""#,
            1,
        );
        assert_ne!(mutated, text);
        assert!(matches!(
            Beat::parse(mutated.as_bytes()),
            Err(Error::Shape(_))
        ));
    }

    #[test]
    fn release_roundtrips_preserving_asset_order() {
        let release = sample_release();
        release.validate().unwrap();
        let text = String::from_utf8(crate::json::to_vec(&release)).unwrap();
        let amd64_at = text.find("linux/amd64").unwrap();
        let arm64_at = text.find("linux/arm64").unwrap();
        assert!(amd64_at < arm64_at, "ledger asset order must survive");
        let back: Release = crate::json::parse(text.as_bytes()).unwrap();
        assert_eq!(back, release);
    }

    #[test]
    fn release_validation_mirrors_the_ledger_setter() {
        sample_release().validate().unwrap();

        let mut bad = sample_release();
        bad.tag = "bad tag!".into();
        assert!(bad.validate().is_err(), "tag with space");

        let mut bad = sample_release();
        bad.tag = "a".repeat(65);
        assert!(bad.validate().is_err(), "tag body over 64");

        // The optional single lowercase `v` is outside the 64-char body,
        // exactly like the SQL regex `^v?[A-Za-z0-9._-]{1,64}$`.
        let mut long_v = sample_release();
        long_v.tag = format!("v{}", "a".repeat(64));
        long_v.validate().unwrap();
        let mut too_long_v = sample_release();
        too_long_v.tag = format!("v{}", "a".repeat(65));
        assert!(too_long_v.validate().is_err());

        let mut bad = sample_release();
        bad.build_sha = "0".repeat(65);
        assert!(bad.validate().is_err(), "build_sha over 64");

        let mut bad = sample_release();
        bad.assets = OrderedMap(vec![("linux".into(), format!("sha256:{}", "a".repeat(64)))]);
        assert!(bad.validate().is_err(), "platform without slash");

        let mut bad = sample_release();
        bad.assets = OrderedMap(vec![(
            "linux/amd64/extra".into(),
            format!("sha256:{}", "a".repeat(64)),
        )]);
        assert!(bad.validate().is_err(), "platform with two slashes");

        let mut bad = sample_release();
        bad.assets = OrderedMap(vec![("linux/amd64".into(), "sha256:aaa".into())]);
        assert!(bad.validate().is_err(), "short digest");

        let mut bad = sample_release();
        bad.assets = OrderedMap(vec![(
            "linux/amd64".into(),
            format!("sha256:{}", "A".repeat(64)),
        )]);
        assert!(bad.validate().is_err(), "uppercase digest hex");

        let mut empty = sample_release();
        empty.assets = OrderedMap(vec![]);
        assert!(empty.validate().is_err(), "empty assets");

        let mut too_many = sample_release();
        too_many.assets = OrderedMap(
            (0..=MAX_RELEASE_ASSETS)
                .map(|n| {
                    (
                        format!("linux/arch{n}"),
                        format!("sha256:{}", "a".repeat(64)),
                    )
                })
                .collect(),
        );
        assert!(too_many.validate().is_err(), "17 assets");
    }

    #[test]
    fn ack_without_release_omits_the_key_and_parses() {
        let ack = Ack::parse(MIN_ACK_JSON.as_bytes()).unwrap();
        assert_eq!(ack.release, None);
        let text = String::from_utf8(ack.to_bytes()).unwrap();
        assert!(!text.contains("release"));
    }

    /// The optional features map is advertised only when present and is
    /// read back as sent; an old answer without it parses as none, which is
    /// what stops a node's extension after a gateway rollback.
    #[test]
    fn ack_features_advertise_capabilities_and_are_optional() {
        let ack = Ack {
            v: VERSION,
            server_time_ms: 1,
            next_beat_ms: 1000,
            lease_ttl_s: 90,
            need_spec: false,
            need_sync: Holds::default(),
            renewed: vec![],
            fenced: vec![],
            acked_results: vec![],
            grants: vec![],
            drain: false,
            release: None,
            features: Some(BTreeMap::from([(FEATURE_USAGE_REPORT.to_string(), 1)])),
        };
        let bytes = ack.to_bytes();
        let text = String::from_utf8(bytes.clone()).unwrap();
        assert!(text.contains(r#""features":{"usage-report":1}"#), "{text}");
        let parsed = Ack::parse(&bytes).unwrap();
        assert_eq!(parsed.features.unwrap()[FEATURE_USAGE_REPORT], 1);

        let mut old = ack.clone();
        old.features = None;
        let text = String::from_utf8(old.to_bytes()).unwrap();
        assert!(!text.contains("features"));
        assert_eq!(Ack::parse(text.as_bytes()).unwrap().features, None);
    }

    #[test]
    fn ack_carries_release_and_rejects_invalid_release() {
        let release_json = String::from_utf8(crate::json::to_vec(&sample_release())).unwrap();
        let ack_json = format!(
            r#"{{"v":1,"server_time_ms":1,"next_beat_ms":30000,"lease_ttl_s":300,"need_spec":false,"drain":false,"release":{release_json}}}"#
        );
        let ack = Ack::parse(ack_json.as_bytes()).unwrap();
        assert_eq!(ack.release.as_ref(), Some(&sample_release()));
        // Re-serializing keeps the release key and its contents.
        let again = Ack::parse(&ack.to_bytes()).unwrap();
        assert_eq!(again.release, ack.release);

        let bad = r#"{"v":1,"server_time_ms":1,"next_beat_ms":30000,"lease_ttl_s":300,"need_spec":false,"drain":false,"release":{"seq":0,"tag":"v1","build_sha":"0123456789abcdef","assets":{"linux/amd64":"sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}}"#;
        assert!(Ack::parse(bad.as_bytes()).is_err());
    }
}
