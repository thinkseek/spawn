//! Heavy-Backend hardware specification projection and aligned telemetry series
//! for `GET /api/nodes` and `GET /api/hardware`.
//!
//! Collects three streams onto one server-computed time axis (`series`):
//! 1. **CPU utilization % & 1m load** and **Memory utilization % & bytes** from:
//!    - Local control-plane host (`/proc/loadavg`, `/proc/stat`, `/proc/meminfo`)
//!    - Enrolled `spawn-node` v1 hosts (`spec.resources_total` + `beat.{load1_milli, mem_available_mb, tmpfs_budget_mb, capacities}`)
//!    - Legacy P1 hosts (`nodes` + `node_heartbeat_history` in PostgreSQL)
//! 2. **Token volume & cost** (`spawn_cost_messages` bucketed via `PostgresStore::token_trend`).
//! 3. **Rolling 7-day 1-minute sample ring** persisted atomically (`0600`) across restarts.
//!
//! Only the `hardware-sampler` thread samples this host (`/proc/stat` deltas
//! over its 60-second tick) and writes the ring to disk; a `GET` reads the
//! latest snapshot and the ring, and its computed answer is kept
//! [`PAYLOAD_TTL`] per `(window, node)` so rapid polls reuse it.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use spawn_postgres::{NodeDisk, NodeDiskRole, NodeRelease, NodeV1, PostgresStore};

use crate::nodes::availability::NodeAvailability;
use crate::nodes::rollout::{rollout_for, rollout_json};

use super::answers;
use super::host_pressure::{PressureEntry, PressureEpisodes, PressureKind, severe_kinds};
use super::ipc::RoleConnPool;
use super::{
    BAD_REQUEST, open_optional_store, parameter, percent_decoded, run_with_reader_pool_status,
};

const MIB: u64 = 1024 * 1024;
const ONE_MINUTE_MS: i64 = 60_000;
const SEVEN_DAYS_MS: i64 = 7 * 86_400_000;
const MIN_SAMPLE_GAP_MS: i64 = 55_000;
const MAX_SAMPLES_PER_NODE: usize = 10_080;
const DISK_FLUSH_INTERVAL_MS: i64 = 5 * 60_000;
const HEARTBEAT_HISTORY_LIMIT: i64 = 5_000;
const SAMPLER_TICK: Duration = Duration::from_mins(1);
pub(super) const LOCAL_CONTROL_PLANE_NAME: &str = "control-plane";
/// How long a computed `/api/hardware` answer is reused for the same `(window, node)`.
const PAYLOAD_TTL: Duration = Duration::from_secs(5);
/// At most this many `(window, node)` answers are kept.
const PAYLOAD_CACHE_MAX: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct WindowSpec {
    pub(super) name: &'static str,
    pub(super) length_ms: i64,
    pub(super) step_ms: i64,
}

const WINDOWS: [WindowSpec; 4] = [
    WindowSpec {
        name: "1h",
        length_ms: 3_600_000,
        step_ms: 60_000,
    },
    WindowSpec {
        name: "6h",
        length_ms: 21_600_000,
        step_ms: 300_000,
    },
    WindowSpec {
        name: "24h",
        length_ms: 86_400_000,
        step_ms: 1_800_000,
    },
    WindowSpec {
        name: "7d",
        length_ms: SEVEN_DAYS_MS,
        step_ms: 7_200_000,
    },
];

pub(super) fn parse_window(raw: Option<&str>) -> Result<WindowSpec, String> {
    let selected = raw.unwrap_or("24h").trim();
    WINDOWS
        .iter()
        .copied()
        .find(|spec| spec.name == selected)
        .ok_or_else(|| format!("{BAD_REQUEST}window must be 1h, 6h, 24h or 7d (got {selected:?})"))
}

pub(super) fn parse_hardware_query(query: &str) -> Result<(WindowSpec, Option<String>), String> {
    let raw_window = parameter(query, "window")
        .map(|text| percent_decoded(text).ok_or_else(|| format!("{BAD_REQUEST}bad window {text}")))
        .transpose()?;
    let window = parse_window(raw_window.as_deref())?;

    let raw_node = parameter(query, "node")
        .map(|text| percent_decoded(text).ok_or_else(|| format!("{BAD_REQUEST}bad node {text}")))
        .transpose()?;
    let selected_node = match raw_node {
        None => None,
        Some(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("all") {
                None
            } else if trimmed.len() > 128 || trimmed.chars().any(char::is_control) {
                return Err(format!("{BAD_REQUEST}bad node filter"));
            } else {
                Some(trimmed.to_string())
            }
        }
    };
    Ok((window, selected_node))
}

#[allow(clippy::cast_precision_loss)]
fn round_1dp(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

#[allow(clippy::cast_precision_loss)]
pub(super) fn compute_cpu_pct(load1: Option<f64>, cores: Option<u64>) -> Option<f64> {
    let l = load1?;
    let c = cores.filter(|c| *c > 0)?;
    if !l.is_finite() || l < 0.0 {
        return None;
    }
    Some(round_1dp((l / (c as f64)) * 100.0))
}

#[allow(clippy::cast_precision_loss)]
pub(super) fn compute_mem_usage(
    total_bytes: Option<u64>,
    available_bytes: Option<u64>,
) -> (Option<u64>, Option<f64>) {
    let Some(total) = total_bytes.filter(|t| *t > 0) else {
        return (None, None);
    };
    let Some(avail) = available_bytes else {
        return (None, None);
    };
    let used = total.saturating_sub(avail);
    let pct = round_1dp((used as f64 / total as f64) * 100.0);
    (Some(used), Some(pct))
}

fn known_arch(label: &str) -> Option<&str> {
    if let Some(arch) = label.strip_prefix("arch:") {
        return (!arch.trim().is_empty()).then_some(arch.trim());
    }
    match label {
        "x86_64" | "amd64" | "aarch64" | "arm64" | "armv7l" | "riscv64" => Some(label),
        _ => None,
    }
}

fn known_os(label: &str) -> Option<&str> {
    if let Some(os) = label.strip_prefix("os:") {
        return (!os.trim().is_empty()).then_some(os.trim());
    }
    match label {
        "linux" | "darwin" | "macos" => Some(label),
        _ => None,
    }
}

fn parse_gpu_spec(spec: Option<&Value>, labels: &[String]) -> Value {
    if let Some(gpu) = spec.and_then(|s| s.get("gpu"))
        && !gpu.is_null()
    {
        return gpu.clone();
    }
    if let Some(gpu_label) = labels.iter().find_map(|l| l.strip_prefix("gpu:"))
        && !gpu_label.trim().is_empty()
    {
        return json!([{ "name": gpu_label.trim() }]);
    }
    Value::Null
}

/// The memory a v1 node's last beat reports: its own measurement
/// (`mem_total_bytes`/`mem_avail_bytes`, newer daemons) and the older
/// `mem_available_mb`.
#[derive(Debug, Clone, Copy)]
struct BeatMemory {
    total_bytes: Option<u64>,
    avail_bytes: Option<u64>,
    available_mb: Option<u64>,
}

impl BeatMemory {
    fn of_node(node: &NodeV1) -> Self {
        Self {
            total_bytes: node.mem_total_bytes,
            avail_bytes: node.mem_avail_bytes,
            available_mb: node.mem_available_mb,
        }
    }

    fn of_beat(beat: &Value) -> Self {
        Self {
            total_bytes: beat["mem_total_bytes"].as_u64(),
            avail_bytes: beat["mem_avail_bytes"].as_u64(),
            available_mb: beat["mem_available_mb"].as_u64(),
        }
    }

    /// The `(total, available)` bytes to show: the beat's own pair when it
    /// measured a non-zero total (available from `mem_avail_bytes`, else
    /// `mem_available_mb`), otherwise `declared_total` (the spec's
    /// `resources_total.mem_mb`) with `mem_available_mb`. Taking the
    /// measured total keeps a declared total below the measured available
    /// from reading as 0 % used.
    fn pair(self, declared_total: Option<u64>) -> (Option<u64>, Option<u64>) {
        let available_mb = self.available_mb.map(|mb| mb.saturating_mul(MIB));
        match self.total_bytes.filter(|total| *total > 0) {
            Some(total) => (Some(total), self.avail_bytes.or(available_mb)),
            None => (declared_total, available_mb),
        }
    }
}

/// Aggregate all non-memory physical disks into `(total_bytes, avail_bytes)`.
/// Prefers writable mounts (`root` + `data` + `other`); falls back to any
/// non-memory mount when every reported mount is read-only.
fn aggregate_physical_disks(disks: &[NodeDisk]) -> (Option<u64>, Option<u64>) {
    let mut writable: Vec<&NodeDisk> = disks
        .iter()
        .filter(|d| d.role != NodeDiskRole::Memory && !d.read_only)
        .collect();
    if writable.is_empty() {
        writable = disks
            .iter()
            .filter(|d| d.role != NodeDiskRole::Memory)
            .collect();
    }
    if writable.is_empty() {
        return (None, None);
    }
    let mut total: u64 = 0;
    let mut avail: u64 = 0;
    for disk in writable {
        total = total.saturating_add(disk.total_bytes);
        avail = avail.saturating_add(disk.avail_bytes);
    }
    (Some(total), Some(avail))
}

/// Discover this control-plane host's mounted filesystems via `crate::disk`.
fn local_host_disks() -> Vec<NodeDisk> {
    let Ok(inventory) = crate::disk::discover_disks() else {
        return Vec::new();
    };
    inventory
        .disks
        .into_iter()
        .map(|disk| {
            let role = match disk.role {
                crate::disk::MountRole::Root => NodeDiskRole::Root,
                crate::disk::MountRole::Data => NodeDiskRole::Data,
                crate::disk::MountRole::Memory => NodeDiskRole::Memory,
                crate::disk::MountRole::Other => NodeDiskRole::Other,
            };
            let used_pct = u8::try_from(disk.figures.used_pct())
                .unwrap_or(100)
                .min(100);
            NodeDisk {
                mount_point: disk.mount_point.to_string_lossy().into_owned(),
                fs_type: disk.fs_type.unwrap_or_else(|| "unknown".to_string()),
                role,
                read_only: disk.read_only,
                total_bytes: disk.figures.total_bytes,
                avail_bytes: disk.figures.avail_bytes,
                used_pct,
            }
        })
        .collect()
}

/// Hardware specs and live telemetry projected out of `NodeV1.spec` + beat fields.
#[derive(Debug, Clone)]
pub(super) struct V1HardwareProjection {
    pub(super) arch: Option<String>,
    pub(super) os: Option<String>,
    pub(super) labels: Vec<String>,
    pub(super) cores: Option<u64>,
    pub(super) mem_total_bytes: Option<u64>,
    pub(super) disk_total_bytes: Option<u64>,
    pub(super) disk_free_bytes: Option<u64>,
    pub(super) disks: Vec<NodeDisk>,
    pub(super) gpu: Value,
    pub(super) load1: Option<f64>,
    pub(super) cpu_pct: Option<f64>,
    pub(super) mem_available_bytes: Option<u64>,
    pub(super) mem_used_bytes: Option<u64>,
    pub(super) mem_used_pct: Option<f64>,
    pub(super) tmpfs_free_mb: Option<u64>,
    pub(super) tmpfs_total_mb: Option<u64>,
    pub(super) ephemeral_ram_budget_bytes: Option<u64>,
    pub(super) capacities: Option<Value>,
}

/// Project v1 node `spec` + beat telemetry fields into hardware attributes.
#[allow(clippy::cast_precision_loss)]
pub(super) fn project_v1_hardware(node: &NodeV1) -> V1HardwareProjection {
    let spec = node.spec.as_ref().and_then(Value::as_object);
    let labels: Vec<String> = spec
        .and_then(|s| s.get("labels"))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    let arch = labels
        .iter()
        .find_map(|label| known_arch(label))
        .map(str::to_string);
    let os = labels
        .iter()
        .find_map(|label| known_os(label))
        .map(str::to_string);

    let res = spec
        .and_then(|s| s.get("resources_total"))
        .and_then(Value::as_object);
    let cores = res
        .and_then(|r| r.get("cores"))
        .and_then(Value::as_u64)
        .filter(|c| *c > 0);
    let declared_mem_total = res
        .and_then(|r| r.get("mem_mb"))
        .and_then(Value::as_u64)
        .filter(|m| *m > 0)
        .map(|mb| mb.saturating_mul(MIB));
    let (mem_total_bytes, mem_available_bytes) = BeatMemory::of_node(node).pair(declared_mem_total);
    let declared_disk_total = res
        .and_then(|r| r.get("disk_mb"))
        .and_then(Value::as_u64)
        .filter(|d| *d > 0)
        .map(|mb| mb.saturating_mul(MIB));
    let (measured_disk_total, disk_free_bytes) = aggregate_physical_disks(&node.disks);
    let disk_total_bytes = measured_disk_total.or(declared_disk_total);
    let tmpfs_total_spec_mb = spec
        .and_then(|s| s.get("tmpfs_budget_mb"))
        .and_then(Value::as_u64);
    let gpu = parse_gpu_spec(node.spec.as_ref(), &labels);

    let load1 = node
        .load1_milli
        .map(|milli| (milli as f64) / 1000.0)
        .filter(|v| v.is_finite());
    let (mem_used_bytes, mem_used_pct) = compute_mem_usage(mem_total_bytes, mem_available_bytes);
    let cpu_pct = compute_cpu_pct(load1, cores);

    V1HardwareProjection {
        arch,
        os,
        labels,
        cores,
        mem_total_bytes,
        disk_total_bytes,
        disk_free_bytes,
        disks: node.disks.clone(),
        gpu,
        load1,
        cpu_pct,
        mem_available_bytes,
        mem_used_bytes,
        mem_used_pct,
        tmpfs_free_mb: node.tmpfs_free_mb,
        tmpfs_total_mb: node.tmpfs_total_mb.or(tmpfs_total_spec_mb),
        ephemeral_ram_budget_bytes: node.ephemeral_ram_budget_bytes,
        capacities: node.capacities.clone(),
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct TelemetrySample {
    pub(super) at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) cpu_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) load1: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) mem_available_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) mem_used_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) mem_total_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) mem_used_pct: Option<f64>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct PersistedTelemetry {
    v: u32,
    nodes: BTreeMap<String, Vec<TelemetrySample>>,
}

#[derive(Default)]
struct RingState {
    loaded: bool,
    dirty: bool,
    last_flush_ms: i64,
    last_proc_stat: Option<(u64, u64)>,
    /// This host as the sampler last saw it; none before its first tick.
    latest_host: Option<LocalHostSnapshot>,
    /// Issue #621: the open host pressure episodes, advanced by the sampler.
    episodes: PressureEpisodes,
    nodes: BTreeMap<String, VecDeque<TelemetrySample>>,
}

pub(super) struct HardwareTelemetryStore {
    cache_path: Option<PathBuf>,
    state: Mutex<RingState>,
}

static HARDWARE_STORE: OnceLock<HardwareTelemetryStore> = OnceLock::new();
static SAMPLER_STARTED: OnceLock<()> = OnceLock::new();

impl HardwareTelemetryStore {
    pub(super) fn global() -> &'static Self {
        HARDWARE_STORE
            .get_or_init(|| Self::from_path(Some(crate::config::hardware_telemetry_cache_path())))
    }

    pub(super) fn from_path(cache_path: Option<PathBuf>) -> Self {
        Self {
            cache_path,
            state: Mutex::new(RingState::default()),
        }
    }

    fn ensure_loaded(&self, guard: &mut RingState, now_ms: i64) {
        if guard.loaded {
            return;
        }
        guard.loaded = true;
        let Some(path) = self.cache_path.as_ref() else {
            return;
        };
        let Ok(raw) = fs::read_to_string(path) else {
            return;
        };
        let Ok(parsed) = serde_json::from_str::<PersistedTelemetry>(&raw) else {
            return;
        };
        let cutoff = now_ms.saturating_sub(SEVEN_DAYS_MS);
        for (name, mut samples) in parsed.nodes {
            samples
                .retain(|s| s.at_ms >= cutoff && s.at_ms <= now_ms.saturating_add(ONE_MINUTE_MS));
            samples.sort_by_key(|s| s.at_ms);
            if samples.len() > MAX_SAMPLES_PER_NODE {
                let drop_n = samples.len() - MAX_SAMPLES_PER_NODE;
                samples.drain(..drop_n);
            }
            if !samples.is_empty() {
                guard.nodes.insert(name, VecDeque::from(samples));
            }
        }
    }

    fn record_locked(guard: &mut RingState, name: &str, sample: TelemetrySample, now_ms: i64) {
        if sample.cpu_pct.is_none()
            && sample.load1.is_none()
            && sample.mem_used_pct.is_none()
            && sample.mem_used_bytes.is_none()
        {
            return;
        }
        let cutoff = now_ms.saturating_sub(SEVEN_DAYS_MS);
        let queue = guard.nodes.entry(name.to_string()).or_default();
        while queue.front().is_some_and(|front| front.at_ms < cutoff) {
            queue.pop_front();
        }
        if let Some(last) = queue.back()
            && sample.at_ms.saturating_sub(last.at_ms) < MIN_SAMPLE_GAP_MS
        {
            return;
        }
        queue.push_back(sample);
        while queue.len() > MAX_SAMPLES_PER_NODE {
            queue.pop_front();
        }
        guard.dirty = true;
    }

    fn maybe_flush(&self, now_ms: i64, force: bool) {
        let payload = {
            let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if !guard.dirty {
                return;
            }
            if !force && now_ms.saturating_sub(guard.last_flush_ms) < DISK_FLUSH_INTERVAL_MS {
                return;
            }
            let Some(path) = self.cache_path.as_ref() else {
                guard.dirty = false;
                return;
            };
            let persisted = PersistedTelemetry {
                v: 1,
                nodes: guard
                    .nodes
                    .iter()
                    .map(|(k, v)| (k.clone(), v.iter().cloned().collect()))
                    .collect(),
            };
            guard.dirty = false;
            guard.last_flush_ms = now_ms;
            (path.clone(), persisted)
        };
        let Ok(bytes) = serde_json::to_vec(&payload.1) else {
            return;
        };
        let _ = write_atomic_0600(&payload.0, &bytes);
    }

    /// Record samples into the in-memory ring only; the disk copy is
    /// written by the sampler thread ([`Self::flush_due`]).
    pub(super) fn record_samples(&self, batch: &[(&str, TelemetrySample)], now_ms: i64) {
        if batch.is_empty() {
            return;
        }
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        self.ensure_loaded(&mut guard, now_ms);
        for (name, sample) in batch {
            Self::record_locked(&mut guard, name, sample.clone(), now_ms);
        }
    }

    /// Write the ring to disk when it changed and the last write is
    /// [`DISK_FLUSH_INTERVAL_MS`] old; called by the sampler thread only.
    fn flush_due(&self, now_ms: i64) {
        self.maybe_flush(now_ms, false);
    }

    #[cfg(test)]
    pub(super) fn flush_now(&self, now_ms: i64) {
        self.maybe_flush(now_ms, true);
    }

    fn set_latest_host(&self, host: LocalHostSnapshot) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .latest_host = Some(host);
    }

    /// Advance the pressure episodes over the live cards; sampler only.
    fn advance_episodes(&self, cards: &[NodeHardwareCard], now_ms: i64) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .episodes
            .advance(
                cards
                    .iter()
                    .filter(|c| card_is_live(c, now_ms))
                    .map(|c| (c.name.as_str(), card_severe_kinds(c))),
                now_ms,
            );
    }

    /// The `pressure` a card shows: its severe kinds while live, each with
    /// its episode's start when the sampler has seen it.
    fn pressure_of(&self, card: &NodeHardwareCard, now_ms: i64) -> Vec<PressureEntry> {
        if !card_is_live(card, now_ms) {
            return Vec::new();
        }
        let guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.episodes.entries(&card.name, &card_severe_kinds(card))
    }

    fn latest_host(&self) -> Option<LocalHostSnapshot> {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .latest_host
            .clone()
    }

    pub(super) fn update_proc_stat_cpu(&self, stat: Option<(u64, u64)>) -> Option<f64> {
        let (total, idle) = stat?;
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let prev = guard.last_proc_stat.replace((total, idle))?;
        compute_proc_stat_delta(prev, (total, idle))
    }

    pub(super) fn snapshot_samples(
        &self,
        since_ms: i64,
        until_ms: i64,
        node_filter: Option<&str>,
    ) -> BTreeMap<String, Vec<TelemetrySample>> {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        self.ensure_loaded(&mut guard, until_ms);
        let mut out = BTreeMap::new();
        for (name, samples) in &guard.nodes {
            if let Some(target) = node_filter
                && name != target
            {
                continue;
            }
            let slice: Vec<TelemetrySample> = samples
                .iter()
                .filter(|s| s.at_ms >= since_ms && s.at_ms <= until_ms)
                .cloned()
                .collect();
            if !slice.is_empty() {
                out.insert(name.clone(), slice);
            }
        }
        out
    }
}

fn write_atomic_0600(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    let mut file = fs::File::create(&tmp)?;
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(&tmp, path)?;
    Ok(())
}

#[allow(clippy::cast_precision_loss)]
fn compute_proc_stat_delta(prev: (u64, u64), curr: (u64, u64)) -> Option<f64> {
    let dt = curr.0.checked_sub(prev.0)?;
    let di = curr.1.checked_sub(prev.1)?;
    if dt == 0 {
        return None;
    }
    let busy = dt.saturating_sub(di);
    Some(round_1dp((busy as f64 / dt as f64) * 100.0))
}

fn parse_proc_stat_cpu(text: &str) -> Option<(u64, u64)> {
    let line = text.lines().find(|l| l.starts_with("cpu "))?;
    let nums: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .filter_map(|word| word.parse::<u64>().ok())
        .collect();
    if nums.len() < 4 {
        return None;
    }
    let total: u64 = nums.iter().copied().sum();
    let idle = nums[3].saturating_add(*nums.get(4).unwrap_or(&0));
    Some((total, idle))
}

/// Live hardware snapshot of this control-plane host.
#[derive(Debug, Clone)]
pub(super) struct LocalHostSnapshot {
    /// When it was read, epoch milliseconds.
    pub(super) at_ms: i64,
    pub(super) arch: String,
    pub(super) os: String,
    pub(super) cores: Option<u64>,
    pub(super) load1: Option<f64>,
    pub(super) cpu_pct: Option<f64>,
    pub(super) mem_total_bytes: Option<u64>,
    pub(super) mem_available_bytes: Option<u64>,
    pub(super) mem_used_bytes: Option<u64>,
    pub(super) mem_used_pct: Option<f64>,
    pub(super) disk_total_bytes: Option<u64>,
    pub(super) disk_free_bytes: Option<u64>,
    pub(super) disks: Vec<NodeDisk>,
}

fn read_proc_stat_cpu() -> Option<(u64, u64)> {
    fs::read_to_string("/proc/stat")
        .ok()
        .and_then(|raw| parse_proc_stat_cpu(&raw))
}

/// Read this host's load, memory, and local disks; `busy_pct` is the `/proc/stat` busy
/// share since the sampler's previous tick, when there is one, else CPU
/// falls back to load over cores. Changes no state.
fn sample_local_host(busy_pct: Option<f64>, at_ms: i64) -> LocalHostSnapshot {
    let cores = std::thread::available_parallelism()
        .ok()
        .and_then(|n| u64::try_from(n.get()).ok())
        .filter(|c| *c > 0);
    let load1 = fs::read_to_string("/proc/loadavg")
        .ok()
        .and_then(|raw| raw.split_whitespace().next()?.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map(|one| (one * 100.0).round() / 100.0);
    let cpu_pct = busy_pct.or_else(|| compute_cpu_pct(load1, cores));

    let mem = crate::memory::report();
    let mem_total_bytes = mem["total_bytes"].as_u64();
    let mem_available_bytes = mem["available_bytes"].as_u64();
    let (mem_used_bytes, mem_used_pct) = compute_mem_usage(mem_total_bytes, mem_available_bytes);
    let disks = local_host_disks();
    let (disk_total_bytes, disk_free_bytes) = aggregate_physical_disks(&disks);

    LocalHostSnapshot {
        at_ms,
        arch: std::env::consts::ARCH.to_string(),
        os: std::env::consts::OS.to_string(),
        cores,
        load1,
        cpu_pct,
        mem_total_bytes,
        mem_available_bytes,
        mem_used_bytes,
        mem_used_pct,
        disk_total_bytes,
        disk_free_bytes,
        disks,
    }
}

/// Record an incoming `spawn-node` v1 heartbeat into the in-memory ring
/// (no disk write on the heartbeat path).
#[allow(clippy::cast_precision_loss)]
pub(super) fn record_v1_beat(node_name: &str, beat: &Value, at_ms: i64) {
    let load1 = beat["load1_milli"]
        .as_u64()
        .map(|milli| (milli as f64) / 1000.0);
    // No spec here: a beat without its own total leaves the total to the
    // node's card when the curve is drawn (`enrich_historical_sample`).
    let (mem_total, mem_avail) = BeatMemory::of_beat(beat).pair(None);
    if load1.is_none() && mem_avail.is_none() {
        return;
    }
    let (mem_used_bytes, mem_used_pct) = compute_mem_usage(mem_total, mem_avail);
    let sample = TelemetrySample {
        at_ms,
        load1,
        mem_available_bytes: mem_avail,
        mem_used_bytes,
        mem_total_bytes: mem_total,
        mem_used_pct,
        ..TelemetrySample::default()
    };
    HardwareTelemetryStore::global().record_samples(&[(node_name, sample)], at_ms);
}

/// Start the background 60-second hardware telemetry sampler once per process.
pub(super) fn start_sampler(reader_pool: Option<Arc<RoleConnPool>>) {
    if SAMPLER_STARTED.set(()).is_err() {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("hardware-sampler".to_string())
        .spawn(move || sampler_loop(reader_pool.as_ref()));
}

fn sampler_loop(reader_pool: Option<&Arc<RoleConnPool>>) {
    loop {
        sampler_tick(reader_pool);
        std::thread::sleep(SAMPLER_TICK);
    }
}

/// One sampler tick: this host's `/proc/stat` busy share since the last
/// tick becomes the snapshot every `GET` shows, every live card (this
/// host, P1 and v1 nodes) goes into the ring, and the ring is written to
/// disk when due. The only place that samples this host or writes the ring.
fn sampler_tick(reader_pool: Option<&Arc<RoleConnPool>>) {
    let now = epoch_now_ms();
    let hw_store = HardwareTelemetryStore::global();
    let host = sample_local_host(hw_store.update_proc_stat_cpu(read_proc_stat_cpu()), now);
    hw_store.set_latest_host(host.clone());

    let mut cards = reader_pool.map_or_else(Vec::new, |pool| {
        run_with_reader_pool_status(
            pool,
            true,
            || match open_optional_store() {
                Ok(Some(pg)) => load_cards(&pg, now),
                _ => Vec::new(),
            },
            |_| false,
            |_| Vec::new(),
        )
    });
    if !cards.iter().any(|c| c.name == LOCAL_CONTROL_PLANE_NAME) {
        cards.push(card_from_local_host(&host));
    }
    super::hardware_extra::apply_extra_hosts_from_env(&mut cards, now);
    hw_store.record_samples(&live_ring_samples(&cards, now), now);
    hw_store.advance_episodes(&cards, now);
    hw_store.flush_due(now);
}

/// The ring samples of the cards seen live within the last two minutes, at
/// the time each was last seen.
fn live_ring_samples(cards: &[NodeHardwareCard], now_ms: i64) -> Vec<(&str, TelemetrySample)> {
    cards
        .iter()
        .filter(|c| card_is_live(c, now_ms))
        .map(|c| {
            let at = c.last_seen_ms.unwrap_or(now_ms);
            (
                c.name.as_str(),
                TelemetrySample {
                    at_ms: at,
                    cpu_pct: c.cpu_pct,
                    load1: c.load1,
                    mem_available_bytes: c.mem_available_bytes,
                    mem_used_bytes: c.mem_used_bytes,
                    mem_total_bytes: c.mem_total_bytes,
                    mem_used_pct: c.mem_used_pct,
                },
            )
        })
        .collect()
}

/// A card seen live within the last two minutes.
pub(super) fn card_is_live(c: &NodeHardwareCard, now_ms: i64) -> bool {
    (matches!(c.state.as_str(), "live" | "active" | "drained" | "degraded")
        || c.kind == "control-plane")
        && now_ms.saturating_sub(c.last_seen_ms.unwrap_or(now_ms))
            <= if c.kind == super::hardware_extra::RELAY_KIND {
                super::hardware_extra::RELAY_STALE_MS
            } else {
                120_000
            }
}

fn card_severe_kinds(c: &NodeHardwareCard) -> BTreeSet<PressureKind> {
    severe_kinds(c.cpu_pct, c.mem_used_pct, &c.disks)
}

fn epoch_now_ms() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(i64::MAX)
}

#[derive(Debug, Clone)]
pub(super) struct NodeHardwareCard {
    pub(super) name: String,
    pub(super) kind: &'static str,
    pub(super) state: String,
    pub(super) schedulable: Option<bool>,
    /// Issue #622: whether its loss is an outage
    /// ([`crate::nodes::availability`]).
    pub(super) availability: NodeAvailability,
    pub(super) arch: Option<String>,
    pub(super) os: Option<String>,
    pub(super) labels: Vec<String>,
    pub(super) cores: Option<u64>,
    pub(super) load1: Option<f64>,
    pub(super) cpu_pct: Option<f64>,
    pub(super) mem_total_bytes: Option<u64>,
    pub(super) mem_available_bytes: Option<u64>,
    pub(super) mem_used_bytes: Option<u64>,
    pub(super) mem_used_pct: Option<f64>,
    pub(super) disk_total_bytes: Option<u64>,
    pub(super) disk_free_bytes: Option<u64>,
    pub(super) disks: Vec<NodeDisk>,
    pub(super) tmpfs_free_mb: Option<u64>,
    pub(super) tmpfs_total_mb: Option<u64>,
    pub(super) ephemeral_ram_budget_bytes: Option<u64>,
    pub(super) gpu: Value,
    pub(super) power: Value,
    pub(super) build_sha: Option<String>,
    pub(super) node_version: Option<String>,
    pub(super) last_seen_ms: Option<i64>,
    /// Issue #350 rollout verdict for v1 nodes against the active release;
    /// `Value::Null` for P1/control-plane cards and without a release row.
    pub(super) rollout: Value,
    /// Monthly network traffic from a `SPAWN_HARDWARE_EXTRA_DIR` snapshot.
    pub(super) traffic: Option<super::hardware_extra::NodeTraffic>,
}

fn card_from_v1(
    node: &NodeV1,
    now: i64,
    lost_after_ms: i64,
    threshold: u8,
    release: Option<&NodeRelease>,
) -> NodeHardwareCard {
    let hw = project_v1_hardware(node);
    let lost = super::v1_node_is_lost(node, now, lost_after_ms);
    let state = if node.status == spawn_postgres::NodeStatus::Revoked {
        "revoked".to_string()
    } else if lost {
        "lost".to_string()
    } else if node.drained {
        "drained".to_string()
    } else if node.degraded {
        "degraded".to_string()
    } else if node.status == spawn_postgres::NodeStatus::Active {
        "live".to_string()
    } else {
        node.status.as_str().to_string()
    };
    let low_battery = node
        .power
        .as_ref()
        .is_some_and(|p| crate::nodes::power::low_battery(p, threshold));
    let schedulable = Some(
        node.status == spawn_postgres::NodeStatus::Active
            && !lost
            && !node.drained
            && !node.degraded
            && !low_battery,
    );
    NodeHardwareCard {
        name: node.name.clone(),
        kind: "node-v1",
        state,
        schedulable,
        availability: NodeAvailability::from_labels(hw.labels.iter().map(String::as_str)),
        arch: hw.arch,
        os: hw.os,
        labels: hw.labels,
        cores: hw.cores,
        load1: hw.load1,
        cpu_pct: hw.cpu_pct,
        mem_total_bytes: hw.mem_total_bytes,
        mem_available_bytes: hw.mem_available_bytes,
        mem_used_bytes: hw.mem_used_bytes,
        mem_used_pct: hw.mem_used_pct,
        disk_total_bytes: hw.disk_total_bytes,
        disk_free_bytes: hw.disk_free_bytes,
        disks: hw.disks,
        tmpfs_free_mb: hw.tmpfs_free_mb,
        tmpfs_total_mb: hw.tmpfs_total_mb,
        ephemeral_ram_budget_bytes: hw.ephemeral_ram_budget_bytes,
        gpu: hw.gpu,
        power: node.power.clone().unwrap_or(Value::Null),
        build_sha: node.build_sha.clone(),
        node_version: node.node_version.clone(),
        last_seen_ms: node.last_beat_ms,
        rollout: rollout_json(rollout_for(node, release).as_ref()),
        traffic: None,
    }
}

fn card_from_p1(node: &Value) -> Option<NodeHardwareCard> {
    let name = node["name"].as_str()?.to_string();
    let mem_total = node["mem_total"].as_u64();
    let mem_max = node["mem_max"].as_u64();
    let effective_mem_total = match (mem_total, mem_max) {
        (Some(t), Some(m)) => Some(t.min(m)),
        (t, _) => t,
    };
    let beat = &node["heartbeat"];
    let load1 = beat["load1"].as_f64();
    let cores = node["cores"].as_u64().filter(|c| *c > 0);
    let mem_avail = beat["mem_available"].as_u64();
    let (mem_used_bytes, mem_used_pct) = compute_mem_usage(effective_mem_total, mem_avail);
    let disk_free_bytes = beat["disk_free"]
        .as_u64()
        .or_else(|| node["disk_free"].as_u64());
    Some(NodeHardwareCard {
        name,
        kind: "node-p1",
        state: node["state"].as_str().unwrap_or("live").to_string(),
        schedulable: node["schedulable"].as_bool(),
        availability: NodeAvailability::of_node(node),
        arch: node["arch"].as_str().map(str::to_string),
        os: node["os"].as_str().map(str::to_string),
        labels: Vec::new(),
        cores,
        load1,
        cpu_pct: compute_cpu_pct(load1, cores),
        mem_total_bytes: effective_mem_total,
        mem_available_bytes: mem_avail,
        mem_used_bytes,
        mem_used_pct,
        disk_total_bytes: None,
        disk_free_bytes,
        disks: Vec::new(),
        tmpfs_free_mb: None,
        tmpfs_total_mb: None,
        ephemeral_ram_budget_bytes: None,
        gpu: node["gpu"].clone(),
        power: node["power"].clone(),
        build_sha: node["build_sha"].as_str().map(str::to_string),
        node_version: node["node_version"].as_str().map(str::to_string),
        last_seen_ms: beat["at_ms"].as_i64(),
        rollout: Value::Null,
        traffic: None,
    })
}

fn card_from_local_host(host: &LocalHostSnapshot) -> NodeHardwareCard {
    NodeHardwareCard {
        name: LOCAL_CONTROL_PLANE_NAME.to_string(),
        kind: "control-plane",
        state: "live".to_string(),
        schedulable: Some(true),
        availability: NodeAvailability::AlwaysOn,
        arch: Some(host.arch.clone()),
        os: Some(host.os.clone()),
        labels: vec![
            format!("os:{}", host.os),
            format!("arch:{}", host.arch),
            "role:control-plane".to_string(),
        ],
        cores: host.cores,
        load1: host.load1,
        cpu_pct: host.cpu_pct,
        mem_total_bytes: host.mem_total_bytes,
        mem_available_bytes: host.mem_available_bytes,
        mem_used_bytes: host.mem_used_bytes,
        mem_used_pct: host.mem_used_pct,
        disk_total_bytes: host.disk_total_bytes,
        disk_free_bytes: host.disk_free_bytes,
        disks: host.disks.clone(),
        tmpfs_free_mb: None,
        tmpfs_total_mb: None,
        ephemeral_ram_budget_bytes: None,
        gpu: Value::Null,
        power: Value::Null,
        build_sha: spawn_core::server_error::compiled_build_sha().map(str::to_string),
        node_version: Some(
            spawn_core::server_error::compiled_build_version_or(env!("CARGO_PKG_VERSION"))
                .to_string(),
        ),
        last_seen_ms: Some(host.at_ms),
        rollout: Value::Null,
        traffic: None,
    }
}

fn enrich_historical_sample(card: &NodeHardwareCard, raw: &TelemetrySample) -> TelemetrySample {
    let load1 = raw.load1;
    let cpu_pct = raw.cpu_pct.or_else(|| compute_cpu_pct(load1, card.cores));
    let total_mem = raw.mem_total_bytes.or(card.mem_total_bytes);
    let (mem_used_bytes, mem_used_pct) = match (raw.mem_used_bytes, raw.mem_used_pct) {
        (Some(used), Some(pct)) => (Some(used), Some(pct)),
        (Some(used), None) => {
            #[allow(clippy::cast_precision_loss)]
            let pct = total_mem
                .filter(|t| *t > 0)
                .map(|t| round_1dp((used as f64 / t as f64) * 100.0));
            (Some(used), pct)
        }
        (None, None) if raw.mem_available_bytes.is_some() => {
            compute_mem_usage(total_mem, raw.mem_available_bytes)
        }
        _ => (raw.mem_used_bytes, raw.mem_used_pct),
    };
    TelemetrySample {
        at_ms: raw.at_ms,
        cpu_pct,
        load1,
        mem_available_bytes: raw.mem_available_bytes,
        mem_used_bytes,
        mem_total_bytes: total_mem,
        mem_used_pct,
    }
}

#[derive(Default)]
struct BucketAcc {
    per_node: BTreeMap<String, TelemetrySample>,
}

#[derive(Debug, Clone)]
struct TokenBucket {
    tokens: u64,
    input_tokens: u64,
    output_tokens: u64,
    cache_tokens: u64,
    usd: f64,
}

fn merge_series(
    since_ms: i64,
    until_ms: i64,
    step_ms: i64,
    cards_by_name: &BTreeMap<String, NodeHardwareCard>,
    samples_by_node: &BTreeMap<String, Vec<TelemetrySample>>,
    tokens_by_bucket: &BTreeMap<i64, TokenBucket>,
) -> Vec<Value> {
    let bucket_count = usize::try_from((until_ms - since_ms).max(0) / step_ms).unwrap_or(0);
    let mut buckets: Vec<BucketAcc> = (0..bucket_count).map(|_| BucketAcc::default()).collect();

    for (node_name, samples) in samples_by_node {
        for sample in samples {
            if sample.at_ms < since_ms || sample.at_ms >= until_ms {
                continue;
            }
            let idx = usize::try_from((sample.at_ms - since_ms) / step_ms).unwrap_or(usize::MAX);
            if let Some(bucket) = buckets.get_mut(idx) {
                bucket.per_node.insert(node_name.clone(), sample.clone());
            }
        }
    }

    (0..bucket_count)
        .map(|idx| {
            build_bucket_json(
                idx,
                since_ms,
                step_ms,
                &buckets[idx],
                cards_by_name,
                tokens_by_bucket,
            )
        })
        .collect()
}

#[allow(clippy::cast_precision_loss)]
fn build_bucket_json(
    idx: usize,
    since_ms: i64,
    step_ms: i64,
    bucket: &BucketAcc,
    cards_by_name: &BTreeMap<String, NodeHardwareCard>,
    tokens_by_bucket: &BTreeMap<i64, TokenBucket>,
) -> Value {
    let bucket_ms = since_ms + i64::try_from(idx).unwrap_or(0) * step_ms;
    let mut weighted_cpu_num = 0.0;
    let mut weighted_cpu_den = 0.0;
    let mut plain_cpu = Vec::new();
    let mut total_load1 = 0.0;
    let mut has_load1 = false;
    let mut mem_used_sum: u64 = 0;
    let mut mem_total_sum: u64 = 0;
    let mut plain_mem_pct = Vec::new();

    for (name, sample) in &bucket.per_node {
        let cores = cards_by_name.get(name).and_then(|c| c.cores).unwrap_or(1) as f64;
        if let Some(cpu) = sample.cpu_pct {
            weighted_cpu_num += cpu * cores;
            weighted_cpu_den += cores;
            plain_cpu.push(cpu);
        }
        if let Some(l) = sample.load1 {
            total_load1 += l;
            has_load1 = true;
        }
        if let (Some(u), Some(t)) = (sample.mem_used_bytes, sample.mem_total_bytes) {
            mem_used_sum = mem_used_sum.saturating_add(u);
            mem_total_sum = mem_total_sum.saturating_add(t);
        } else if let Some(p) = sample.mem_used_pct {
            plain_mem_pct.push(p);
        }
    }

    let cpu_pct = if weighted_cpu_den > 0.0 {
        Some(round_1dp(weighted_cpu_num / weighted_cpu_den))
    } else if !plain_cpu.is_empty() {
        Some(round_1dp(
            plain_cpu.iter().sum::<f64>() / (plain_cpu.len() as f64),
        ))
    } else {
        None
    };

    let (mem_used_pct, mem_used_out, mem_total_out) = if mem_total_sum > 0 {
        (
            Some(round_1dp(
                (mem_used_sum as f64 / mem_total_sum as f64) * 100.0,
            )),
            Some(mem_used_sum),
            Some(mem_total_sum),
        )
    } else if !plain_mem_pct.is_empty() {
        let avg = plain_mem_pct.iter().sum::<f64>() / (plain_mem_pct.len() as f64);
        (Some(round_1dp(avg)), None, None)
    } else {
        (None, None, None)
    };

    let tok = tokens_by_bucket.get(&bucket_ms);
    json!({
        "at_ms": bucket_ms,
        "cpu_pct": cpu_pct,
        "load1": has_load1.then(|| round_1dp(total_load1)),
        "mem_used_pct": mem_used_pct,
        "mem_used_bytes": mem_used_out,
        "mem_total_bytes": mem_total_out,
        "tokens": tok.map_or(0, |t| t.tokens),
        "input_tokens": tok.map_or(0, |t| t.input_tokens),
        "output_tokens": tok.map_or(0, |t| t.output_tokens),
        "cache_tokens": tok.map_or(0, |t| t.cache_tokens),
        "usd": tok.map_or(0.0, |t| (t.usd * 10_000.0).round() / 10_000.0),
        "samples": bucket.per_node.len(),
    })
}

fn parse_token_buckets(raw: &Value) -> BTreeMap<i64, TokenBucket> {
    let mut out = BTreeMap::new();
    for item in raw.as_array().into_iter().flatten() {
        let Some(since_ms) = item["since_ms"].as_i64() else {
            continue;
        };
        let input_tokens = item["input_tokens"].as_u64().unwrap_or(0);
        let output_tokens = item["output_tokens"].as_u64().unwrap_or(0);
        let cache_tokens = item["cache_write_tokens"]
            .as_u64()
            .unwrap_or(0)
            .saturating_add(item["cache_read_tokens"].as_u64().unwrap_or(0));
        let tokens = item["tokens"]
            .as_u64()
            .unwrap_or_else(|| input_tokens + output_tokens + cache_tokens);
        let usd = item["usd"].as_f64().unwrap_or(0.0);
        out.insert(
            since_ms,
            TokenBucket {
                tokens,
                input_tokens,
                output_tokens,
                cache_tokens,
                usd,
            },
        );
    }
    out
}

#[derive(Default)]
struct LoadedTelemetry {
    cards: Vec<NodeHardwareCard>,
    pg_history: BTreeMap<String, Vec<TelemetrySample>>,
    token_buckets: BTreeMap<i64, TokenBucket>,
}

/// The P1 and v1 node cards, P1 first on a shared name.
fn load_cards(store: &PostgresStore, now_ms: i64) -> Vec<NodeHardwareCard> {
    let threshold = crate::nodes::power::low_battery_from_env();
    let mut cards = Vec::new();
    let mut seen_names = BTreeSet::new();

    if let Ok(p1) = store.nodes() {
        let mut arr = p1;
        crate::nodes::power::with_soft_drain(&mut arr, threshold);
        for item in arr.as_array().into_iter().flatten() {
            if let Some(card) = card_from_p1(item) {
                seen_names.insert(card.name.clone());
                cards.push(card);
            }
        }
    }

    if let Ok(v1) = store.nodes_v1() {
        let lost_ms =
            super::node_v1_lost_after_ms(store).unwrap_or(spawn_postgres::DEFAULT_NODE_LOST_MS);
        // Issue #350: one active release row drives every v1 card's rollout.
        let release = match store.node_release() {
            Ok(release) => release,
            Err(error) => {
                eprintln!("/api/hardware: active node release not read: {error}");
                None
            }
        };
        for node in &v1 {
            if seen_names.insert(node.name.clone()) {
                cards.push(card_from_v1(
                    node,
                    now_ms,
                    lost_ms,
                    threshold,
                    release.as_ref(),
                ));
            }
        }
    }
    cards
}

fn load_store_inputs(
    store: &PostgresStore,
    since_ms: i64,
    until_ms: i64,
    step_ms: i64,
    now_ms: i64,
) -> LoadedTelemetry {
    let cards = load_cards(store, now_ms);
    let mut pg_history: BTreeMap<String, Vec<TelemetrySample>> = BTreeMap::new();
    if let Ok(hist) = store.node_heartbeat_history(since_ms, until_ms, HEARTBEAT_HISTORY_LIMIT) {
        for item in hist.as_array().into_iter().flatten() {
            let Some(name) = item["name"].as_str() else {
                continue;
            };
            let Some(at_ms) = item["at_ms"].as_i64() else {
                continue;
            };
            pg_history
                .entry(name.to_string())
                .or_default()
                .push(TelemetrySample {
                    at_ms,
                    load1: item["load1"].as_f64(),
                    mem_available_bytes: item["mem_available"].as_u64(),
                    ..TelemetrySample::default()
                });
        }
    }

    let token_buckets = store
        .token_trend(since_ms, until_ms, step_ms)
        .map(|val| parse_token_buckets(&val))
        .unwrap_or_default();

    LoadedTelemetry {
        cards,
        pg_history,
        token_buckets,
    }
}

#[allow(clippy::cast_precision_loss)]
fn compute_summary(
    cards: &[NodeHardwareCard],
    series: &[Value],
    visible_cards: &[&NodeHardwareCard],
) -> Value {
    let mut cpu_vals = Vec::new();
    let mut mem_vals = Vec::new();
    let mut total_tokens: u64 = 0;
    let mut input_tokens: u64 = 0;
    let mut output_tokens: u64 = 0;
    let mut cache_tokens: u64 = 0;
    let mut total_usd = 0.0;
    for pt in series {
        if let Some(c) = pt["cpu_pct"].as_f64() {
            cpu_vals.push(c);
        }
        if let Some(m) = pt["mem_used_pct"].as_f64() {
            mem_vals.push(m);
        }
        total_tokens = total_tokens.saturating_add(pt["tokens"].as_u64().unwrap_or(0));
        input_tokens = input_tokens.saturating_add(pt["input_tokens"].as_u64().unwrap_or(0));
        output_tokens = output_tokens.saturating_add(pt["output_tokens"].as_u64().unwrap_or(0));
        cache_tokens = cache_tokens.saturating_add(pt["cache_tokens"].as_u64().unwrap_or(0));
        total_usd += pt["usd"].as_f64().unwrap_or(0.0);
    }

    let avg = |vals: &[f64]| -> Option<f64> {
        (!vals.is_empty()).then(|| round_1dp(vals.iter().sum::<f64>() / (vals.len() as f64)))
    };
    let peak =
        |vals: &[f64]| -> Option<f64> { vals.iter().copied().reduce(f64::max).map(round_1dp) };

    let current_cpu = avg(&visible_cards
        .iter()
        .filter_map(|c| c.cpu_pct)
        .collect::<Vec<_>>());
    let total_cores: u64 = visible_cards.iter().filter_map(|c| c.cores).sum();
    let total_mem_bytes: u64 = visible_cards.iter().filter_map(|c| c.mem_total_bytes).sum();
    let used_mem_bytes: u64 = visible_cards.iter().filter_map(|c| c.mem_used_bytes).sum();
    let total_disk_bytes: u64 = visible_cards
        .iter()
        .filter_map(|c| c.disk_total_bytes)
        .sum();
    let free_disk_bytes: u64 = visible_cards.iter().filter_map(|c| c.disk_free_bytes).sum();
    let current_mem_pct = if total_mem_bytes > 0 {
        Some(round_1dp(
            (used_mem_bytes as f64 / total_mem_bytes as f64) * 100.0,
        ))
    } else {
        avg(&mem_vals)
    };
    let live_nodes = cards.iter().filter(|c| c.state == "live").count();

    json!({
        "current_cpu_pct": current_cpu,
        "avg_cpu_pct": avg(&cpu_vals),
        "peak_cpu_pct": peak(&cpu_vals),
        "current_mem_used_pct": current_mem_pct,
        "avg_mem_used_pct": avg(&mem_vals),
        "peak_mem_used_pct": peak(&mem_vals),
        "total_tokens": total_tokens,
        "input_tokens": input_tokens,
        "output_tokens": output_tokens,
        "cache_tokens": cache_tokens,
        "total_usd": (total_usd * 10_000.0).round() / 10_000.0,
        "live_nodes": live_nodes,
        "total_nodes": cards.len(),
        "total_cores": total_cores,
        "total_mem_bytes": total_mem_bytes,
        "used_mem_bytes": used_mem_bytes,
        "total_disk_bytes": total_disk_bytes,
        "free_disk_bytes": free_disk_bytes,
    })
}

fn card_to_json(
    card: &NodeHardwareCard,
    samples_count: usize,
    pressure: &[PressureEntry],
) -> Value {
    json!({
        "name": card.name,
        "kind": card.kind,
        "state": card.state,
        "schedulable": card.schedulable,
        "always_on": card.availability.always_on(),
        "arch": card.arch,
        "os": card.os,
        "labels": card.labels,
        "cores": card.cores,
        "load1": card.load1,
        "cpu_pct": card.cpu_pct,
        "mem_total_bytes": card.mem_total_bytes,
        "mem_available_bytes": card.mem_available_bytes,
        "mem_used_bytes": card.mem_used_bytes,
        "mem_used_pct": card.mem_used_pct,
        "disk_total_bytes": card.disk_total_bytes,
        "disk_free_bytes": card.disk_free_bytes,
        "disks": card.disks,
        "tmpfs_free_mb": card.tmpfs_free_mb,
        "tmpfs_total_mb": card.tmpfs_total_mb,
        "ephemeral_ram_budget_bytes": card.ephemeral_ram_budget_bytes,
        "gpu": card.gpu,
        "power": card.power,
        "build_sha": card.build_sha,
        "node_version": card.node_version,
        "last_seen_ms": card.last_seen_ms,
        "rollout": card.rollout,
        "traffic": card.traffic,
        "pressure": pressure,
        "samples_count": samples_count,
    })
}

pub(super) fn build_hardware_payload(
    query: &str,
    now_ms: i64,
    hw_store: &HardwareTelemetryStore,
    pg_store: Option<&PostgresStore>,
) -> Result<Value, String> {
    let (window, selected_node) = parse_hardware_query(query)?;
    // Snap window end to the next minute boundary so repeated polls share steady buckets & ETags.
    let until_ms = ((now_ms / ONE_MINUTE_MS) + 1) * ONE_MINUTE_MS;
    let since_ms = until_ms - window.length_ms;

    let LoadedTelemetry {
        mut cards,
        pg_history,
        token_buckets,
    } = pg_store
        .map(|pg| load_store_inputs(pg, since_ms, until_ms, window.step_ms, now_ms))
        .unwrap_or_default();
    if !cards.iter().any(|c| c.name == LOCAL_CONTROL_PLANE_NAME) {
        // The sampler's latest snapshot; before its first tick, a read that
        // changes nothing (CPU from load over cores).
        let host = hw_store
            .latest_host()
            .unwrap_or_else(|| sample_local_host(None, now_ms));
        cards.push(card_from_local_host(&host));
    }
    super::hardware_extra::apply_extra_hosts_from_env(&mut cards, now_ms);
    cards.sort_by(|a, b| a.name.cmp(&b.name));

    let cards_by_name: BTreeMap<String, NodeHardwareCard> =
        cards.iter().map(|c| (c.name.clone(), c.clone())).collect();
    let ring_samples = hw_store.snapshot_samples(since_ms, until_ms, selected_node.as_deref());
    let ring_counts_from_selected: Option<BTreeMap<String, usize>> =
        selected_node.is_none().then(|| {
            ring_samples
                .iter()
                .map(|(name, hist)| (name.clone(), hist.len()))
                .collect()
        });

    let mut combined: BTreeMap<String, Vec<TelemetrySample>> = BTreeMap::new();
    for (name, hist) in pg_history {
        if let Some(target) = selected_node.as_deref()
            && name != target
        {
            continue;
        }
        let card = cards_by_name.get(&name);
        let enriched = hist
            .into_iter()
            .map(|s| card.map_or_else(|| s.clone(), |c| enrich_historical_sample(c, &s)))
            .collect::<Vec<_>>();
        combined.insert(name, enriched);
    }
    for (name, hist) in ring_samples {
        let card = cards_by_name.get(&name);
        let entry = combined.entry(name).or_default();
        for s in hist {
            entry.push(card.map_or_else(|| s.clone(), |c| enrich_historical_sample(c, &s)));
        }
    }

    let series = merge_series(
        since_ms,
        until_ms,
        window.step_ms,
        &cards_by_name,
        &combined,
        &token_buckets,
    );
    let visible_cards: Vec<&NodeHardwareCard> = cards
        .iter()
        .filter(|c| selected_node.as_deref().is_none_or(|n| c.name == n))
        .collect();
    let summary = compute_summary(&cards, &series, &visible_cards);
    let nodes_json: Vec<Value> = if let Some(counts) = ring_counts_from_selected {
        cards
            .iter()
            .map(|c| {
                card_to_json(
                    c,
                    counts.get(&c.name).copied().unwrap_or(0),
                    &hw_store.pressure_of(c, now_ms),
                )
            })
            .collect()
    } else {
        let all_ring = hw_store.snapshot_samples(since_ms, until_ms, None);
        cards
            .iter()
            .map(|c| {
                card_to_json(
                    c,
                    all_ring.get(&c.name).map_or(0, Vec::len),
                    &hw_store.pressure_of(c, now_ms),
                )
            })
            .collect()
    };

    Ok(json!({
        "generated_at_ms": now_ms,
        "window": window.name,
        "since_ms": since_ms,
        "until_ms": until_ms,
        "step_ms": window.step_ms,
        "selected_node": selected_node,
        "tokens_scope": "fleet",
        "summary": summary,
        "nodes": nodes_json,
        "series": series,
    }))
}

/// An `/api/hardware` answer's cache key: the window's name and the
/// selected node (none for all).
type PayloadKey = (&'static str, Option<String>);

/// Computed `/api/hardware` payloads, each reused for [`PAYLOAD_TTL`] and at
/// most [`PAYLOAD_CACHE_MAX`] of them.
struct PayloadCache<V = Value> {
    entries: Mutex<HashMap<PayloadKey, (Instant, V)>>,
}

impl<V> Default for PayloadCache<V> {
    fn default() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }
}

impl<V: Clone> PayloadCache<V> {
    /// The payload computed for `key` less than [`PAYLOAD_TTL`] before `now`.
    fn get(&self, key: &PayloadKey, now: Instant) -> Option<V> {
        let entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        entries
            .get(key)
            .filter(|(at, _)| now.saturating_duration_since(*at) < PAYLOAD_TTL)
            .map(|(_, value)| value.clone())
    }

    /// Keep `value` for `key` as computed at `now`, sweeping expired
    /// entries, then the oldest while the cache is full.
    fn put(&self, key: PayloadKey, value: V, now: Instant) {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        entries.retain(|_, (at, _)| now.saturating_duration_since(*at) < PAYLOAD_TTL);
        while entries.len() >= PAYLOAD_CACHE_MAX && !entries.contains_key(&key) {
            let Some(oldest) = entries
                .iter()
                .min_by_key(|(_, (at, _))| *at)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            entries.remove(&oldest);
        }
        entries.insert(key, (now, value));
    }
}

static PAYLOADS: LazyLock<PayloadCache<Arc<answers::Answer>>> =
    LazyLock::new(PayloadCache::default);

/// Read-only `GET|HEAD /api/hardware[?window=1h|6h|24h|7d&node=<all|name>]` answer
/// with weak `ETag` validation. Reads only: the sampler thread samples the
/// host and writes the ring; an answer computed within [`PAYLOAD_TTL`] for
/// the same `(window, node)` is reused.
pub(in crate::serve) fn hardware_answer(query: &str) -> answers::Answer {
    let (window, selected_node) = match parse_hardware_query(query) {
        Ok(parsed) => parsed,
        Err(error) => return answers::answer("/api/hardware", Err(error), BAD_REQUEST),
    };
    let key: PayloadKey = (window.name, selected_node);
    let asked_at = Instant::now();
    if let Some(hit) = PAYLOADS.get(&key, asked_at) {
        return (*hit).clone();
    }
    let read = (|| -> Result<Value, String> {
        let pg = open_optional_store()?;
        build_hardware_payload(
            query,
            super::now_ms(),
            HardwareTelemetryStore::global(),
            pg.as_deref(),
        )
    })();
    let answer = answers::answer("/api/hardware", read, BAD_REQUEST);
    if answer.status == 200 {
        PAYLOADS.put(key, Arc::new(answer.clone()), asked_at);
    }
    answer
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nodes::availability::INTERMITTENT_LABEL as INTERMITTENT;

    fn sample_v1(name: &str) -> NodeV1 {
        NodeV1 {
            name: name.to_string(),
            node_id: Some("a".repeat(64)),
            cell_id: "c0".to_string(),
            status: spawn_postgres::NodeStatus::Active,
            drained: false,
            degraded: false,
            lost_recorded: false,
            host_fault_strikes: 0,
            boot_id: Some("0".repeat(32)),
            beat_seq: 12,
            last_beat_ms: Some(1_000_000),
            spec_sha256: Some("b".repeat(64)),
            spec: Some(json!({
                "v": 1,
                "name": name,
                "cell_id": "c0",
                "labels": ["linux", "x86_64", "gpu:RTX 4090"],
                "resources_total": { "cores": 192, "mem_mb": 2_063_000, "disk_mb": 3_460_000 },
                "tmpfs_budget_mb": 262_144
            })),
            warm_bases: Vec::new(),
            power: None,
            build_sha: Some("0123456789abcdef".to_string()),
            node_version: Some("0.1.0".to_string()),
            load1_milli: Some(19_200),
            mem_available_mb: Some(1_031_500),
            mem_total_bytes: None,
            mem_avail_bytes: None,
            tmpfs_free_mb: Some(250_000),
            tmpfs_total_mb: Some(262_144),
            capacities: Some(json!({"gate_sandbox": {"free": 3, "total": 4}})),
            spec_matched: true,
            beat_state: Some("idle".to_string()),
            unready_reasons: Vec::new(),
            root_disk_misuse: false,
            scratch_free_mb: None,
            scratch_total_mb: None,
            ephemeral_ram_budget_bytes: None,
            disks: Vec::new(),
            upgrade: None,
        }
    }

    #[test]
    fn project_v1_hardware_extracts_spec_and_beat_telemetry() {
        let mut node = sample_v1("n252");
        let hw = project_v1_hardware(&node);
        assert_eq!(hw.arch.as_deref(), Some("x86_64"));
        assert_eq!(hw.os.as_deref(), Some("linux"));
        assert_eq!(hw.cores, Some(192));
        assert_eq!(hw.mem_total_bytes, Some(2_063_000 * MIB));
        assert_eq!(hw.disk_total_bytes, Some(3_460_000 * MIB));
        assert_eq!(hw.gpu, json!([{ "name": "RTX 4090" }]));
        assert_eq!(hw.load1, Some(19.2));
        assert_eq!(hw.cpu_pct, Some(10.0));
        assert_eq!(hw.mem_available_bytes, Some(1_031_500 * MIB));
        assert_eq!(hw.mem_used_bytes, Some(1_031_500 * MIB));
        assert_eq!(hw.mem_used_pct, Some(50.0));
        assert_eq!(hw.tmpfs_free_mb, Some(250_000));
        assert_eq!(hw.tmpfs_total_mb, Some(262_144));

        // Explicit `os:<name>` / `arch:<name>` labels also resolve cleanly; missing spec -> nulls.
        node.spec = Some(json!({"v": 1, "labels": ["os:darwin", "arch:aarch64"]}));
        node.load1_milli = None;
        node.mem_available_mb = None;
        let hw_mac = project_v1_hardware(&node);
        assert_eq!(hw_mac.os.as_deref(), Some("darwin"));
        assert_eq!(hw_mac.arch.as_deref(), Some("aarch64"));
        assert_eq!(hw_mac.cores, None);
        assert_eq!(hw_mac.cpu_pct, None);
        assert_eq!(hw_mac.mem_used_pct, None);
    }

    #[test]
    fn hardware_cards_say_always_on_from_v1_labels_and_p1_joins() {
        let server = card_from_v1(&sample_v1("n252"), 1_000_000, 30_000, 20, None);
        assert_eq!(card_to_json(&server, 0, &[])["always_on"], true);
        let mut laptop = sample_v1("mac24");
        laptop.spec = Some(json!({"v": 1, "labels": ["darwin", "aarch64", INTERMITTENT]}));
        let laptop = card_from_v1(&laptop, 1_000_000, 30_000, 20, None);
        assert_eq!(card_to_json(&laptop, 0, &[])["always_on"], false);
        let p1 = card_from_p1(&json!({"name": "desk", "always_on": false})).expect("p1 card");
        assert_eq!(card_to_json(&p1, 0, &[])["always_on"], false);
        let legacy = card_from_p1(&json!({"name": "old"})).expect("p1 card");
        assert_eq!(card_to_json(&legacy, 0, &[])["always_on"], true);
    }

    #[test]
    fn hardware_query_parser_validates_windows_and_node_filter() {
        let (w_def, n_def) = parse_hardware_query("").expect("default");
        assert_eq!(w_def.name, "24h");
        assert_eq!(n_def, None);

        for (raw, expected) in [
            ("1h", 3_600_000),
            ("6h", 21_600_000),
            ("24h", 86_400_000),
            ("7d", SEVEN_DAYS_MS),
        ] {
            let (spec, node) = parse_hardware_query(&format!("window={raw}&node=all")).expect(raw);
            assert_eq!(spec.length_ms, expected);
            assert_eq!(node, None);
        }
        let (w_node, sel) = parse_hardware_query("window=1h&node=n252").expect("node filter");
        assert_eq!(w_node.name, "1h");
        assert_eq!(sel.as_deref(), Some("n252"));

        assert!(parse_hardware_query("window=bogus").is_err());
        assert!(parse_hardware_query("node=bad%00node").is_err());
    }

    #[test]
    fn ring_persists_atomically_and_prunes_past_seven_days() {
        let tmp = std::env::temp_dir().join(format!(
            "spawn-hw-ring-test-{}-{:?}.json",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_file(&tmp);

        let now = 2_000_000_000_000_i64;
        let stale = now - SEVEN_DAYS_MS - 10_000;
        let store = HardwareTelemetryStore::from_path(Some(tmp.clone()));
        store.record_samples(
            &[
                (
                    "n252",
                    TelemetrySample {
                        at_ms: stale,
                        cpu_pct: Some(5.0),
                        load1: Some(1.0),
                        mem_used_bytes: Some(1024),
                        mem_total_bytes: Some(2048),
                        mem_used_pct: Some(50.0),
                        ..TelemetrySample::default()
                    },
                ),
                (
                    "n252",
                    TelemetrySample {
                        at_ms: now - 120_000,
                        cpu_pct: Some(25.0),
                        load1: Some(48.0),
                        mem_used_bytes: Some(1024),
                        mem_total_bytes: Some(2048),
                        mem_used_pct: Some(50.0),
                        ..TelemetrySample::default()
                    },
                ),
                (
                    "n252",
                    TelemetrySample {
                        at_ms: now - 100_000, // throttled (<55s after -120s)
                        cpu_pct: Some(99.0),
                        load1: Some(99.0),
                        ..TelemetrySample::default()
                    },
                ),
            ],
            now,
        );
        store.flush_now(now);

        let reloaded = HardwareTelemetryStore::from_path(Some(tmp.clone()));
        let snap = reloaded.snapshot_samples(now - SEVEN_DAYS_MS, now, Some("n252"));
        let list = snap.get("n252").expect("n252 samples");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].cpu_pct, Some(25.0));

        let _ = fs::remove_file(&tmp);
    }

    fn make_test_card(
        name: &str,
        kind: &'static str,
        cores: u64,
        mem_total_bytes: u64,
        last_seen_ms: i64,
    ) -> NodeHardwareCard {
        NodeHardwareCard {
            name: name.to_string(),
            kind,
            state: "live".into(),
            schedulable: Some(true),
            availability: NodeAvailability::AlwaysOn,
            arch: Some("x86_64".into()),
            os: Some("linux".into()),
            labels: vec![],
            cores: Some(cores),
            load1: None,
            cpu_pct: None,
            mem_total_bytes: Some(mem_total_bytes),
            mem_available_bytes: None,
            mem_used_bytes: None,
            mem_used_pct: None,
            disk_total_bytes: None,
            disk_free_bytes: None,
            disks: Vec::new(),
            tmpfs_free_mb: None,
            tmpfs_total_mb: None,
            ephemeral_ram_budget_bytes: None,
            gpu: Value::Null,
            power: Value::Null,
            build_sha: None,
            node_version: None,
            last_seen_ms: Some(last_seen_ms),
            rollout: Value::Null,
            traffic: None,
        }
    }

    #[test]
    fn merge_series_weights_cpu_and_memory_and_aligns_tokens() {
        let since = 1_000_000;
        let step = 60_000;
        let until = since + 2 * step;

        let mut cards = BTreeMap::new();
        cards.insert(
            "big".to_string(),
            make_test_card("big", "node-v1", 90, 900, since + 10_000),
        );
        cards.insert(
            "small".to_string(),
            make_test_card("small", "control-plane", 10, 100, since + 15_000),
        );

        let mut samples = BTreeMap::new();
        samples.insert(
            "big".into(),
            vec![TelemetrySample {
                at_ms: since + 5_000,
                cpu_pct: Some(10.0),
                load1: Some(9.0),
                mem_used_bytes: Some(450),
                mem_total_bytes: Some(900),
                mem_used_pct: Some(50.0),
                ..TelemetrySample::default()
            }],
        );
        samples.insert(
            "small".into(),
            vec![TelemetrySample {
                at_ms: since + 15_000,
                cpu_pct: Some(50.0),
                load1: Some(5.0),
                mem_used_bytes: Some(100),
                mem_total_bytes: Some(100),
                mem_used_pct: Some(100.0),
                ..TelemetrySample::default()
            }],
        );

        let mut tokens = BTreeMap::new();
        tokens.insert(
            since + step,
            TokenBucket {
                tokens: 125_000,
                input_tokens: 20_000,
                output_tokens: 5_000,
                cache_tokens: 100_000,
                usd: 0.42,
            },
        );

        let series = merge_series(since, until, step, &cards, &samples, &tokens);
        assert_eq!(series.len(), 2);
        // Weighted CPU = (10*90 + 50*10) / 100 = 14.0%; Mem = (450+100)/(900+100) = 55.0%.
        assert_eq!(series[0]["cpu_pct"], json!(14.0));
        assert_eq!(series[0]["mem_used_pct"], json!(55.0));
        assert_eq!(series[0]["load1"], json!(14.0));
        assert_eq!(series[0]["tokens"], json!(0));
        // Second bucket has token count cleanly aligned with null hardware gaps.
        assert_eq!(series[1]["tokens"], json!(125_000));
        assert_eq!(series[1]["cpu_pct"], Value::Null);
    }

    #[test]
    fn enrich_historical_sample_computes_memory_usage_from_available_bytes() {
        let card = make_test_card("n252", "node-v1", 64, 1_000_000, 2_000_000);
        let raw = TelemetrySample {
            at_ms: 1_900_000,
            load1: Some(16.0),
            mem_available_bytes: Some(250_000),
            ..TelemetrySample::default()
        };
        let enriched = enrich_historical_sample(&card, &raw);
        assert_eq!(enriched.cpu_pct, Some(25.0));
        assert_eq!(enriched.mem_used_bytes, Some(750_000));
        assert_eq!(enriched.mem_used_pct, Some(75.0));
        assert_eq!(enriched.mem_total_bytes, Some(1_000_000));
    }

    #[test]
    fn proc_stat_delta_computes_busy_percent() {
        assert_eq!(
            compute_proc_stat_delta((1000, 800), (2000, 1400)),
            Some(40.0)
        );
        assert_eq!(compute_proc_stat_delta((1000, 800), (1000, 800)), None);
        let parsed =
            parse_proc_stat_cpu("cpu  100 10 50 800 40 0 0 0 0 0\ncpu0 50 5 25 400 20 0 0 0 0 0\n");
        assert_eq!(parsed, Some((1000, 840)));
    }

    /// n252's live numbers: a declared `mem_mb` below what the beat
    /// measures as available.
    const N252_DECLARED_MB: u64 = 2_015_000;
    const N252_TOTAL_BYTES: u64 = 2_162_164_400_128;
    const N252_AVAIL_BYTES: u64 = 2_138_391_445_504;

    fn n252_like() -> NodeV1 {
        let mut node = sample_v1("n252");
        node.spec.as_mut().expect("spec")["resources_total"]["mem_mb"] = json!(N252_DECLARED_MB);
        node.mem_available_mb = Some(N252_AVAIL_BYTES / MIB);
        node
    }

    #[test]
    fn v1_memory_uses_the_beats_measured_pair_over_the_declared_total() {
        let mut node = n252_like();
        // Before: the declared total against the measured available read as 0 %.
        let declared = project_v1_hardware(&node);
        assert_eq!(declared.mem_total_bytes, Some(N252_DECLARED_MB * MIB));
        assert_eq!(declared.mem_used_pct, Some(0.0));

        node.mem_total_bytes = Some(N252_TOTAL_BYTES);
        node.mem_avail_bytes = Some(N252_AVAIL_BYTES);
        let hw = project_v1_hardware(&node);
        assert_eq!(hw.mem_total_bytes, Some(N252_TOTAL_BYTES));
        assert_eq!(hw.mem_available_bytes, Some(N252_AVAIL_BYTES));
        assert_eq!(hw.mem_used_bytes, Some(N252_TOTAL_BYTES - N252_AVAIL_BYTES));
        assert_eq!(hw.mem_used_pct, Some(1.1));

        // A measured total without `mem_avail_bytes` pairs with `mem_available_mb`.
        node.mem_avail_bytes = None;
        let hw = project_v1_hardware(&node);
        assert_eq!(hw.mem_total_bytes, Some(N252_TOTAL_BYTES));
        assert_eq!(hw.mem_available_bytes, Some(N252_AVAIL_BYTES / MIB * MIB));
        assert!(hw.mem_used_pct.is_some_and(|pct| pct > 0.0));
    }

    #[test]
    fn v1_memory_before_any_beat_shows_the_declared_total_and_no_usage() {
        let mut node = n252_like();
        node.last_beat_ms = None;
        node.load1_milli = None;
        node.mem_available_mb = None;
        let hw = project_v1_hardware(&node);
        assert_eq!(hw.mem_total_bytes, Some(N252_DECLARED_MB * MIB));
        assert_eq!(hw.mem_available_bytes, None);
        assert_eq!((hw.mem_used_bytes, hw.mem_used_pct), (None, None));
    }

    #[test]
    fn v1_memory_falls_back_to_the_spec_for_old_daemons_and_a_zero_total() {
        // An old daemon sends no memory block: the spec total with `mem_available_mb`.
        let old = sample_v1("n1");
        let hw = project_v1_hardware(&old);
        assert_eq!(hw.mem_total_bytes, Some(2_063_000 * MIB));
        assert_eq!(hw.mem_available_bytes, Some(1_031_500 * MIB));
        assert_eq!(hw.mem_used_pct, Some(50.0));

        // A zero measured total is no measurement: same fallback.
        let mut zero = sample_v1("n2");
        zero.mem_total_bytes = Some(0);
        zero.mem_avail_bytes = Some(0);
        let hw = project_v1_hardware(&zero);
        assert_eq!(hw.mem_total_bytes, Some(2_063_000 * MIB));
        assert_eq!(hw.mem_available_bytes, Some(1_031_500 * MIB));
        assert_eq!(hw.mem_used_pct, Some(50.0));
    }

    #[test]
    fn history_and_ring_samples_use_the_measured_total() {
        let mut node = n252_like();
        node.mem_total_bytes = Some(N252_TOTAL_BYTES);
        node.mem_avail_bytes = Some(N252_AVAIL_BYTES);
        let card = card_from_v1(
            &node,
            1_000_000,
            spawn_postgres::DEFAULT_NODE_LOST_MS,
            20,
            None,
        );
        assert_eq!(card.mem_total_bytes, Some(N252_TOTAL_BYTES));

        // A beat-path or PG-history sample carrying only what is available
        // takes the card's (measured) total.
        let raw = TelemetrySample {
            at_ms: 990_000,
            load1: Some(1.0),
            mem_available_bytes: Some(N252_AVAIL_BYTES),
            ..TelemetrySample::default()
        };
        let enriched = enrich_historical_sample(&card, &raw);
        assert_eq!(enriched.mem_total_bytes, Some(N252_TOTAL_BYTES));
        assert_eq!(enriched.mem_used_pct, Some(1.1));

        // The sampler's ring sample of the card carries the pair itself.
        let ring = live_ring_samples(std::slice::from_ref(&card), 1_000_000);
        assert_eq!(ring.len(), 1);
        assert_eq!(ring[0].1.mem_total_bytes, Some(N252_TOTAL_BYTES));
        assert_eq!(ring[0].1.mem_used_pct, Some(1.1));

        // A raw beat with the memory block pairs its own numbers.
        let beat = json!({
            "load1_milli": 1000,
            "mem_available_mb": N252_AVAIL_BYTES / MIB,
            "mem_total_bytes": N252_TOTAL_BYTES,
            "mem_avail_bytes": N252_AVAIL_BYTES,
        });
        assert_eq!(
            BeatMemory::of_beat(&beat).pair(None),
            (Some(N252_TOTAL_BYTES), Some(N252_AVAIL_BYTES))
        );
        let old_beat = json!({"load1_milli": 1000, "mem_available_mb": 10});
        assert_eq!(
            BeatMemory::of_beat(&old_beat).pair(None),
            (None, Some(10 * MIB))
        );
    }

    fn temp_ring_path(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "spawn-hw-{tag}-{}-{:?}.json",
            std::process::id(),
            std::thread::current().id()
        ))
    }

    #[test]
    fn a_get_samples_nothing_records_nothing_and_writes_nothing() {
        let path = temp_ring_path("get-readonly");
        let _ = fs::remove_file(&path);
        let store = HardwareTelemetryStore::from_path(Some(path.clone()));
        let now = 2_000_000_000_000_i64;

        // Warm-up: no sampler tick yet, the card comes from a read-only sample.
        let first = build_hardware_payload("window=1h", now, &store, None).expect("payload");
        let second =
            build_hardware_payload("window=1h", now + 1_000, &store, None).expect("payload");
        for payload in [&first, &second] {
            let nodes = payload["nodes"].as_array().expect("nodes");
            assert_eq!(nodes.len(), 1);
            assert_eq!(nodes[0]["name"], LOCAL_CONTROL_PLANE_NAME);
        }
        {
            let guard = store.state.lock().expect("state");
            assert_eq!(guard.last_proc_stat, None, "a GET changed the CPU baseline");
            assert!(guard.nodes.is_empty(), "a GET recorded ring samples");
            assert!(!guard.dirty);
        }
        assert!(!path.exists(), "a GET wrote the ring to disk");

        // After a tick, the card shows the sampler's snapshot, unchanged by GETs.
        store.set_latest_host(LocalHostSnapshot {
            at_ms: now - 30_000,
            arch: "x86_64".into(),
            os: "linux".into(),
            cores: Some(4),
            load1: Some(1.0),
            cpu_pct: Some(42.5),
            mem_total_bytes: Some(1000),
            mem_available_bytes: Some(250),
            mem_used_bytes: Some(750),
            mem_used_pct: Some(75.0),
            disk_total_bytes: None,
            disk_free_bytes: None,
            disks: Vec::new(),
        });
        for at in [now, now + 200] {
            let payload = build_hardware_payload("window=1h", at, &store, None).expect("payload");
            let card = &payload["nodes"][0];
            assert_eq!(card["cpu_pct"], json!(42.5));
            assert_eq!(card["mem_used_pct"], json!(75.0));
            assert_eq!(card["last_seen_ms"], json!(now - 30_000));
        }
        assert_eq!(store.state.lock().expect("state").last_proc_stat, None);
        assert!(!path.exists());
    }

    #[test]
    fn record_samples_keeps_the_ring_in_memory_until_the_sampler_flushes() {
        let path = temp_ring_path("record-memory");
        let _ = fs::remove_file(&path);
        let store = HardwareTelemetryStore::from_path(Some(path.clone()));
        let now = 2_000_000_000_000_i64;
        let sample = TelemetrySample {
            at_ms: now,
            load1: Some(1.0),
            ..TelemetrySample::default()
        };
        store.record_samples(&[("n252", sample)], now);
        assert!(!path.exists(), "record_samples wrote to disk");
        assert_eq!(store.snapshot_samples(now - 1, now, None).len(), 1);
        store.flush_due(now);
        assert!(path.exists(), "the sampler's flush wrote the ring");
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn payload_cache_hits_within_ttl_misses_after_and_keys_apart() {
        let cache = PayloadCache::default();
        let t0 = Instant::now();
        let all_1h: PayloadKey = ("1h", None);
        let n252_1h: PayloadKey = ("1h", Some("n252".into()));
        let all_24h: PayloadKey = ("24h", None);

        assert_eq!(cache.get(&all_1h, t0), None);
        cache.put(all_1h.clone(), json!({"v": 1}), t0);
        assert_eq!(
            cache.get(&all_1h, t0 + Duration::from_secs(4)),
            Some(json!({"v": 1}))
        );
        assert_eq!(cache.get(&n252_1h, t0), None);
        assert_eq!(cache.get(&all_24h, t0), None);
        assert_eq!(cache.get(&all_1h, t0 + PAYLOAD_TTL), None);

        cache.put(n252_1h.clone(), json!({"v": 2}), t0);
        assert_eq!(cache.get(&n252_1h, t0), Some(json!({"v": 2})));
        assert_eq!(cache.get(&all_1h, t0), Some(json!({"v": 1})));

        // Bounded: a full cache drops its oldest entry for a new key, and a
        // put sweeps the expired ones.
        for i in 0..PAYLOAD_CACHE_MAX {
            let at = t0 + Duration::from_millis(u64::try_from(i).expect("i") + 1);
            cache.put(("6h", Some(format!("n{i}"))), json!(i), at);
        }
        let entries = cache.entries.lock().expect("entries");
        assert_eq!(entries.len(), PAYLOAD_CACHE_MAX);
        assert!(!entries.contains_key(&all_1h));
        drop(entries);
        cache.put(
            all_24h.clone(),
            json!(0),
            t0 + PAYLOAD_TTL + Duration::from_secs(1),
        );
        assert_eq!(cache.entries.lock().expect("entries").len(), 1);
    }

    #[test]
    fn v1_node_with_multi_disk_beat_sums_physical_disks_and_overrides_static_spec() {
        const TIB: u64 = 1024 * 1024 * 1024 * 1024;
        let mut node = n252_like();
        // Static spec only declared 1,000,000 MiB (~977 GiB), whereas n252 has /, /data00, /data01 + /dev/shm.
        node.spec.as_mut().expect("spec")["resources_total"]["disk_mb"] = json!(1_000_000);
        node.ephemeral_ram_budget_bytes = Some(1_600_000_000_000);
        node.disks = vec![
            NodeDisk {
                mount_point: "/".into(),
                fs_type: "ext4".into(),
                role: NodeDiskRole::Root,
                read_only: false,
                total_bytes: 99 * 1024 * 1024 * 1024,
                avail_bytes: 45 * 1024 * 1024 * 1024,
                used_pct: 55,
            },
            NodeDisk {
                mount_point: "/data00".into(),
                fs_type: "xfs".into(),
                role: NodeDiskRole::Data,
                read_only: false,
                total_bytes: 3 * TIB + 512 * 1024 * 1024 * 1024,
                avail_bytes: TIB + 512 * 1024 * 1024 * 1024,
                used_pct: 57,
            },
            NodeDisk {
                mount_point: "/data01".into(),
                fs_type: "xfs".into(),
                role: NodeDiskRole::Data,
                read_only: false,
                total_bytes: 3 * TIB + 512 * 1024 * 1024 * 1024,
                avail_bytes: 3 * TIB,
                used_pct: 14,
            },
            // Memory tmpfs mount must NOT be summed into physical disk space.
            NodeDisk {
                mount_point: "/dev/shm".into(),
                fs_type: "tmpfs".into(),
                role: NodeDiskRole::Memory,
                read_only: false,
                total_bytes: TIB,
                avail_bytes: TIB,
                used_pct: 0,
            },
        ];

        let hw = project_v1_hardware(&node);
        let expected_total = node.disks[..3].iter().map(|d| d.total_bytes).sum::<u64>();
        let expected_free = node.disks[..3].iter().map(|d| d.avail_bytes).sum::<u64>();
        assert_eq!(hw.disk_total_bytes, Some(expected_total));
        assert_eq!(hw.disk_free_bytes, Some(expected_free));
        assert_eq!(hw.disks.len(), 4);
        assert_eq!(hw.ephemeral_ram_budget_bytes, Some(1_600_000_000_000));

        let card = card_from_v1(
            &node,
            1_000_000,
            spawn_postgres::DEFAULT_NODE_LOST_MS,
            20,
            None,
        );
        assert_eq!(card.disk_total_bytes, Some(expected_total));
        assert_eq!(card.disk_free_bytes, Some(expected_free));
        let json_card = card_to_json(&card, 5, &[]);
        assert_eq!(json_card["disk_total_bytes"], json!(expected_total));
        assert_eq!(json_card["disk_free_bytes"], json!(expected_free));
        assert_eq!(json_card["disks"].as_array().map(Vec::len), Some(4));

        // Older daemon without `beat.disks` falls back to spec resources_total.disk_mb with disk_free_bytes = None.
        let mut legacy = n252_like();
        legacy.spec.as_mut().expect("spec")["resources_total"]["disk_mb"] = json!(1_000_000);
        let hw_legacy = project_v1_hardware(&legacy);
        assert_eq!(hw_legacy.disk_total_bytes, Some(1_000_000 * MIB));
        assert_eq!(hw_legacy.disk_free_bytes, None);
        assert!(hw_legacy.disks.is_empty());
    }

    #[test]
    fn control_plane_local_host_discovers_non_empty_physical_disks() {
        let now = 2_000_000_000_000_i64;
        let host = sample_local_host(Some(10.0), now);
        assert!(
            host.disk_total_bytes.is_some_and(|b| b > 0),
            "control-plane should discover physical disk total"
        );
        assert!(host.disk_free_bytes.is_some());
        assert!(!host.disks.is_empty());
        let card = card_from_local_host(&host);
        assert_eq!(card.disk_total_bytes, host.disk_total_bytes);
        assert_eq!(card.disk_free_bytes, host.disk_free_bytes);
        assert_eq!(card.disks.len(), host.disks.len());
    }

    /// Issue #350: the `/api/hardware` card carries the same closed rollout
    /// verdict and exact wording as `/api/nodes` and `spawn node list`.
    #[test]
    fn hardware_card_carries_the_rollout_verdict() {
        use spawn_postgres::{NodeUpgrade, NodeUpgradeReason, NodeUpgradeState};
        use std::collections::BTreeMap;

        let target = "0123456789abcdef0123456789abcdef01234567";
        let release = NodeRelease {
            seq: 5,
            tag: "v0.9.0".into(),
            build_sha: target.into(),
            assets: BTreeMap::from([(
                "linux/amd64".to_string(),
                format!("sha256:{}", "b".repeat(64)),
            )]),
            updated_at_ms: 1,
        };

        let mut rolled_back = sample_v1("rb-node");
        rolled_back.build_sha = Some("fedcba9876543210fedcba9876543210fedcba98".into());
        rolled_back.upgrade = Some(NodeUpgrade {
            seq: 5,
            state: NodeUpgradeState::RolledBack,
            build_sha: target.into(),
            reason: Some(NodeUpgradeReason::NoBeat),
        });
        let card = card_from_v1(
            &rolled_back,
            1_000_000,
            spawn_postgres::DEFAULT_NODE_LOST_MS,
            20,
            Some(&release),
        );
        let json_card = card_to_json(&card, 0, &[]);
        assert_eq!(json_card["rollout"]["state"], "rolled_back");
        assert_eq!(json_card["rollout"]["reason"], "no_beat");
        assert_eq!(
            json_card["rollout"]["text"],
            "rolled back from v0.9.0: no beat within 120 s"
        );

        // A current node renders the bare contract word.
        let mut current = sample_v1("cur-node");
        current.build_sha = Some(target[..12].to_string());
        let current_card = card_from_v1(
            &current,
            1_000_000,
            spawn_postgres::DEFAULT_NODE_LOST_MS,
            20,
            Some(&release),
        );
        assert_eq!(
            card_to_json(&current_card, 0, &[])["rollout"]["text"],
            "current"
        );

        // No active release -> explicit null (the web hides the chip).
        let bare_card = card_from_v1(
            &rolled_back,
            1_000_000,
            spawn_postgres::DEFAULT_NODE_LOST_MS,
            20,
            None,
        );
        assert_eq!(card_to_json(&bare_card, 0, &[])["rollout"], Value::Null);

        // P1 and control-plane cards never carry a rollout.
        assert_eq!(
            card_to_json(
                &card_from_local_host(&sample_local_host(Some(1.0), 1)),
                0,
                &[]
            )["rollout"],
            Value::Null
        );
    }

    #[test]
    fn pressure_episode_starts_at_the_sampler_tick_and_a_get_only_reads_it() {
        let store = HardwareTelemetryStore::from_path(None);
        let now = 2_000_000_000_000_i64;
        let host = |at_ms: i64, mem_used_pct: f64| LocalHostSnapshot {
            at_ms,
            arch: "x86_64".into(),
            os: "linux".into(),
            cores: Some(4),
            load1: Some(1.0),
            cpu_pct: Some(10.0),
            mem_total_bytes: Some(1000),
            mem_available_bytes: Some(50),
            mem_used_bytes: Some(950),
            mem_used_pct: Some(mem_used_pct),
            disk_total_bytes: None,
            disk_free_bytes: None,
            disks: Vec::new(),
        };
        let pressure = |at: i64| {
            build_hardware_payload("window=1h", at, &store, None).expect("payload")["nodes"][0]
                ["pressure"]
                .clone()
        };

        store.set_latest_host(host(now, 95.0));
        assert_eq!(
            pressure(now),
            json!([{ "kind": "memory", "severe_since_ms": null }]),
            "severe before any tick: start unknown"
        );
        assert_eq!(pressure(now + 1), pressure(now), "a GET opens no episode");

        let tick = |at: i64, pct: f64| {
            store.set_latest_host(host(at, pct));
            store.advance_episodes(&[card_from_local_host(&host(at, pct))], at);
        };
        tick(now, 95.0);
        tick(now + 60_000, 96.0);
        assert_eq!(
            pressure(now + 60_000),
            json!([{ "kind": "memory", "severe_since_ms": now }])
        );
        tick(now + 120_000, 50.0);
        assert_eq!(pressure(now + 120_000), json!([]));
        tick(now + 180_000, 91.0);
        assert_eq!(
            pressure(now + 180_000),
            json!([{ "kind": "memory", "severe_since_ms": now + 180_000 }]),
            "a relapse is a new episode"
        );
        // A card not seen for over two minutes shows no pressure.
        assert_eq!(pressure(now + 180_000 + 121_000), json!([]));
    }
}
