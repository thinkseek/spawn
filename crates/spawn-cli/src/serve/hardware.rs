//! Hardware spec projection and aligned telemetry series for `/api/nodes` and `/api/hardware`.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{
    DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _,
};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use spawn_postgres::{NodeDisk, NodeDiskRole, NodeRelease, NodeV1, PostgresStore};

use crate::nodes::availability::NodeAvailability;
use crate::nodes::rollout::{rollout_for, rollout_json};

use super::answers;
use super::host_pressure::{PressureEntry, PressureEpisodes, PressureReading};
use super::ipc::RoleConnPool;
use super::lock::lock;
use super::{
    BAD_REQUEST, now_ms, open_optional_store, parameter, percent_decoded,
    run_with_reader_pool_status,
};

const MIB: u64 = 1024 * 1024;
const ONE_MINUTE_MS: i64 = 60_000;
const SEVEN_DAYS_MS: i64 = 7 * 86_400_000;
const MIN_SAMPLE_GAP_MS: i64 = 45_000;
const MAX_SAMPLES_PER_NODE: usize = 10_080;
const DISK_FLUSH_INTERVAL_MS: i64 = 5 * 60_000;
const HEARTBEAT_HISTORY_LIMIT: i64 = 5_000;
const SAMPLER_TICK: Duration = Duration::from_mins(1);
pub(super) const LOCAL_CONTROL_PLANE_NAME: &str = "control-plane";
const PAYLOAD_TTL: Duration = Duration::from_secs(5);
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
    let decode = |k: &str| {
        parameter(query, k)
            .map(|t| percent_decoded(t).ok_or_else(|| format!("{BAD_REQUEST}bad {k} {t}")))
            .transpose()
    };
    let window = parse_window(decode("window")?.as_deref())?;
    let selected_node = match decode("node")? {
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
fn pct_1dp(used: u64, total: u64) -> Option<f64> {
    (total > 0).then(|| round_1dp((used as f64 / total as f64) * 100.0))
}

#[allow(clippy::cast_precision_loss)]
fn avg_1dp(vals: &[f64]) -> Option<f64> {
    (!vals.is_empty()).then(|| round_1dp(vals.iter().sum::<f64>() / (vals.len() as f64)))
}

#[allow(clippy::cast_precision_loss)]
fn weighted_avg_cpu(entries: impl Iterator<Item = (f64, Option<u64>)>) -> Option<f64> {
    let (mut num, mut den, mut plain) = (0.0, 0.0, Vec::new());
    for (cpu, cores) in entries {
        plain.push(cpu);
        if let Some(c) = cores.filter(|c| *c > 0) {
            let w = c as f64;
            num += cpu * w;
            den += w;
        }
    }
    if den > 0.0 {
        Some(round_1dp(num / den))
    } else {
        avg_1dp(&plain)
    }
}

#[allow(clippy::cast_precision_loss)]
pub(super) fn compute_cpu_pct(load1: Option<f64>, cores: Option<u64>) -> Option<f64> {
    let l = load1.filter(|v| v.is_finite() && *v >= 0.0)?;
    let c = cores.filter(|c| *c > 0)?;
    Some(round_1dp((l / (c as f64)) * 100.0))
}

pub(super) fn compute_mem_usage(
    total_bytes: Option<u64>,
    available_bytes: Option<u64>,
) -> (Option<u64>, Option<f64>) {
    let (Some(total), Some(avail)) = (total_bytes.filter(|t| *t > 0), available_bytes) else {
        return (None, None);
    };
    let used = total.saturating_sub(avail);
    (Some(used), pct_1dp(used, total))
}

fn known_arch(label: &str) -> Option<&str> {
    if let Some(arch) = label.strip_prefix("arch:").map(str::trim) {
        return (!arch.is_empty()).then_some(arch);
    }
    matches!(
        label,
        "x86_64" | "amd64" | "aarch64" | "arm64" | "armv7l" | "riscv64"
    )
    .then_some(label)
}

fn known_os(label: &str) -> Option<&str> {
    if let Some(os) = label.strip_prefix("os:").map(str::trim) {
        return (!os.is_empty()).then_some(os);
    }
    matches!(label, "linux" | "darwin" | "macos").then_some(label)
}

fn parse_gpu_spec(spec: Option<&Value>, labels: &[String]) -> Value {
    if let Some(gpu) = spec.and_then(|s| s.get("gpu")).filter(|g| !g.is_null()) {
        return gpu.clone();
    }
    labels
        .iter()
        .find_map(|l| {
            l.strip_prefix("gpu:")
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .map_or(Value::Null, |name| json!([{ "name": name }]))
}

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

    fn pair(self, declared_total: Option<u64>) -> (Option<u64>, Option<u64>) {
        let available_mb = self.available_mb.map(|mb| mb.saturating_mul(MIB));
        match self.total_bytes.filter(|total| *total > 0) {
            Some(total) => (Some(total), self.avail_bytes.or(available_mb)),
            None => (declared_total, available_mb),
        }
    }
}

fn aggregate_physical_disks(disks: &[NodeDisk]) -> (Option<u64>, Option<u64>) {
    let mut picked: Vec<&NodeDisk> = disks
        .iter()
        .filter(|d| d.role != NodeDiskRole::Memory && !d.read_only)
        .collect();
    if picked.is_empty() {
        picked = disks
            .iter()
            .filter(|d| d.role != NodeDiskRole::Memory)
            .collect();
    }
    if picked.is_empty() {
        return (None, None);
    }
    let (total, avail) = picked.into_iter().fold((0u64, 0u64), |(t, a), d| {
        (
            t.saturating_add(d.total_bytes),
            a.saturating_add(d.avail_bytes),
        )
    });
    (Some(total), Some(avail))
}

fn local_host_disks() -> Vec<NodeDisk> {
    let Ok(inventory) = crate::disk::discover_disks() else {
        return Vec::new();
    };
    inventory
        .disks
        .into_iter()
        .map(|disk| NodeDisk {
            mount_point: disk.mount_point.to_string_lossy().into_owned(),
            fs_type: disk.fs_type.unwrap_or_else(|| "unknown".to_string()),
            role: match disk.role {
                crate::disk::MountRole::Root => NodeDiskRole::Root,
                crate::disk::MountRole::Data => NodeDiskRole::Data,
                crate::disk::MountRole::Memory => NodeDiskRole::Memory,
                crate::disk::MountRole::Other => NodeDiskRole::Other,
            },
            read_only: disk.read_only,
            total_bytes: disk.figures.total_bytes,
            avail_bytes: disk.figures.avail_bytes,
            used_pct: u8::try_from(disk.figures.used_pct())
                .unwrap_or(100)
                .min(100),
        })
        .collect()
}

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

#[allow(clippy::cast_precision_loss)]
pub(super) fn project_v1_hardware(node: &NodeV1) -> V1HardwareProjection {
    let spec = node.spec.as_ref().and_then(Value::as_object);
    let labels: Vec<String> = spec
        .and_then(|s| s.get("labels")?.as_array())
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    let res = spec.and_then(|s| s.get("resources_total")?.as_object());
    let pos_u64 = |k: &str| res.and_then(|r| r.get(k)?.as_u64()).filter(|v| *v > 0);
    let cores = pos_u64("cores");
    let (mem_total_bytes, mem_available_bytes) =
        BeatMemory::of_node(node).pair(pos_u64("mem_mb").map(|mb| mb.saturating_mul(MIB)));
    let (measured_disk_total, disk_free_bytes) = aggregate_physical_disks(&node.disks);
    let disk_total_bytes =
        measured_disk_total.or_else(|| pos_u64("disk_mb").map(|mb| mb.saturating_mul(MIB)));
    let load1 = node
        .load1_milli
        .map(|milli| (milli as f64) / 1000.0)
        .filter(|v| v.is_finite());
    let (mem_used_bytes, mem_used_pct) = compute_mem_usage(mem_total_bytes, mem_available_bytes);
    V1HardwareProjection {
        arch: labels
            .iter()
            .find_map(|l| known_arch(l))
            .map(str::to_string),
        os: labels.iter().find_map(|l| known_os(l)).map(str::to_string),
        gpu: parse_gpu_spec(node.spec.as_ref(), &labels),
        labels,
        cores,
        mem_total_bytes,
        disk_total_bytes,
        disk_free_bytes,
        disks: node.disks.clone(),
        load1,
        cpu_pct: node
            .cpu_pct_tenths
            .filter(|t| *t <= 1000)
            .map(|tenths| f64::from(tenths) / 10.0)
            .or_else(|| compute_cpu_pct(load1, cores)),
        mem_available_bytes,
        mem_used_bytes,
        mem_used_pct,
        tmpfs_free_mb: node.tmpfs_free_mb,
        tmpfs_total_mb: node
            .tmpfs_total_mb
            .or_else(|| spec.and_then(|s| s.get("tmpfs_budget_mb")?.as_u64())),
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
    latest_host: Option<LocalHostSnapshot>,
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
        let Some(parsed) = self
            .cache_path
            .as_ref()
            .and_then(|p| fs::read_to_string(p).ok())
            .and_then(|raw| serde_json::from_str::<PersistedTelemetry>(&raw).ok())
        else {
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
        if queue
            .back()
            .is_some_and(|last| sample.at_ms.saturating_sub(last.at_ms) < MIN_SAMPLE_GAP_MS)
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
            let mut guard = lock(&self.state);
            if !guard.dirty
                || (!force && now_ms.saturating_sub(guard.last_flush_ms) < DISK_FLUSH_INTERVAL_MS)
            {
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
        if let Ok(bytes) = serde_json::to_vec(&payload.1) {
            if let Some(parent) = payload.0.parent().filter(|p| !p.as_os_str().is_empty()) {
                let _ = ensure_owned_private_dir(parent);
            }
            let _ = write_atomic_0600(&payload.0, &bytes);
        }
    }

    pub(super) fn record_samples(&self, batch: &[(&str, TelemetrySample)], now_ms: i64) {
        if batch.is_empty() {
            return;
        }
        let mut guard = lock(&self.state);
        self.ensure_loaded(&mut guard, now_ms);
        for (name, sample) in batch {
            Self::record_locked(&mut guard, name, sample.clone(), now_ms);
        }
    }

    fn flush_due(&self, now_ms: i64) {
        self.maybe_flush(now_ms, false);
    }

    #[cfg(test)]
    pub(super) fn flush_now(&self, now_ms: i64) {
        self.maybe_flush(now_ms, true);
    }

    fn set_latest_host(&self, host: LocalHostSnapshot) {
        lock(&self.state).latest_host = Some(host);
    }

    fn advance_episodes(&self, cards: &[NodeHardwareCard], now_ms: i64) {
        lock(&self.state).episodes.advance(
            cards
                .iter()
                .filter(|c| card_is_live(c, now_ms))
                .map(|c| (c.name.as_str(), card_pressure_reading(c))),
            now_ms,
        );
    }

    fn pressure_of(&self, card: &NodeHardwareCard, now_ms: i64) -> Vec<PressureEntry> {
        if !card_is_live(card, now_ms) {
            return Vec::new();
        }
        lock(&self.state)
            .episodes
            .entries(&card.name, &card_pressure_reading(card))
    }

    fn latest_host(&self) -> Option<LocalHostSnapshot> {
        lock(&self.state).latest_host.clone()
    }

    pub(super) fn update_proc_stat_cpu(&self, stat: Option<(u64, u64)>) -> Option<f64> {
        let (total, idle) = stat?;
        let prev = lock(&self.state).last_proc_stat.replace((total, idle))?;
        compute_proc_stat_delta(prev, (total, idle))
    }

    pub(super) fn snapshot_samples(
        &self,
        since_ms: i64,
        until_ms: i64,
        node_filter: Option<&str>,
    ) -> BTreeMap<String, Vec<TelemetrySample>> {
        let mut guard = lock(&self.state);
        self.ensure_loaded(&mut guard, until_ms);
        guard
            .nodes
            .iter()
            .filter(|(name, _)| node_filter.is_none_or(|t| name.as_str() == t))
            .filter_map(|(name, samples)| {
                let slice: Vec<TelemetrySample> = samples
                    .iter()
                    .filter(|s| s.at_ms >= since_ms && s.at_ms <= until_ms)
                    .cloned()
                    .collect();
                (!slice.is_empty()).then(|| (name.clone(), slice))
            })
            .collect()
    }
}

fn walk_create_private_dirs(dir: &Path) -> std::io::Result<()> {
    let mut cur = PathBuf::new();
    for comp in dir.components() {
        cur.push(comp.as_os_str());
        match fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("{}: parent is a symlink", cur.display()),
                ));
            }
            Ok(meta) if !meta.is_dir() => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotADirectory,
                    format!("{}: parent is not a directory", cur.display()),
                ));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                fs::DirBuilder::new().mode(0o700).create(&cur)?;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn ensure_private_parent(dir: &Path) -> std::io::Result<()> {
    walk_create_private_dirs(dir)?;
    let meta = fs::symlink_metadata(dir)?;
    if meta.uid() != rustix::process::geteuid().as_raw() || meta.mode() & 0o077 != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "{}: parent is not private or owned by this user",
                dir.display()
            ),
        ));
    }
    Ok(())
}

/// Prepare a state directory owned by the current user and tighten loose mode
/// bits (`0o077`) in place to `0o700`. Symlinks, non-directories, and foreign
/// owners are rejected.
pub(super) fn ensure_owned_private_dir(dir: &Path) -> std::io::Result<()> {
    walk_create_private_dirs(dir)?;
    let meta = fs::symlink_metadata(dir)?;
    if meta.file_type().is_symlink() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("{}: parent is a symlink", dir.display()),
        ));
    }
    if !meta.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotADirectory,
            format!("{}: parent is not a directory", dir.display()),
        ));
    }
    if meta.uid() != rustix::process::geteuid().as_raw() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("{}: parent is not owned by this user", dir.display()),
        ));
    }
    if meta.mode() & 0o077 != 0 {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn sync_parent_dir(path: &Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::File::open(parent)?.sync_all()?;
    }
    Ok(())
}

pub(super) fn write_atomic_0600(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        ensure_private_parent(parent)?;
    }
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("{}: refusing symlink or non-file target", path.display()),
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let name = path.file_name().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "path has no file name")
    })?;
    let mut raw = [0u8; 8];
    let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut raw);
    let tmp = path.with_file_name(format!(
        ".{}.{}.{}.{:016x}.tmp",
        name.to_string_lossy(),
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed),
        u64::from_le_bytes(raw)
    ));
    let flags = (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::CLOEXEC)
        .bits()
        .cast_signed();
    let attempt = (|| -> std::io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(flags)
            .open(&tmp)?;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&tmp, path)?;
        sync_parent_dir(path)
    })();
    if attempt.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    attempt
}

#[allow(clippy::cast_precision_loss)]
fn compute_proc_stat_delta(prev: (u64, u64), curr: (u64, u64)) -> Option<f64> {
    let dt = curr.0.checked_sub(prev.0).filter(|&d| d > 0)?;
    let busy = dt.saturating_sub(curr.1.checked_sub(prev.1)?);
    Some(round_1dp((busy as f64 / dt as f64) * 100.0))
}

fn parse_proc_stat_cpu(text: &str) -> Option<(u64, u64)> {
    let nums: Vec<u64> = text
        .lines()
        .find(|l| l.starts_with("cpu "))?
        .split_whitespace()
        .skip(1)
        .filter_map(|word| word.parse::<u64>().ok())
        .collect();
    if nums.len() < 4 {
        return None;
    }
    let total: u64 = nums.iter().take(8).copied().sum();
    let idle = nums[3].saturating_add(*nums.get(4).unwrap_or(&0));
    Some((total, idle))
}

#[derive(Debug, Clone)]
pub(super) struct LocalHostSnapshot {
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
    let mem = crate::memory::report();
    let (mem_total_bytes, mem_available_bytes) =
        (mem["total_bytes"].as_u64(), mem["available_bytes"].as_u64());
    let (mem_used_bytes, mem_used_pct) = compute_mem_usage(mem_total_bytes, mem_available_bytes);
    let disks = local_host_disks();
    let (disk_total_bytes, disk_free_bytes) = aggregate_physical_disks(&disks);
    LocalHostSnapshot {
        at_ms,
        arch: std::env::consts::ARCH.to_string(),
        os: std::env::consts::OS.to_string(),
        cores,
        load1,
        cpu_pct: busy_pct.or_else(|| compute_cpu_pct(load1, cores)),
        mem_total_bytes,
        mem_available_bytes,
        mem_used_bytes,
        mem_used_pct,
        disk_total_bytes,
        disk_free_bytes,
        disks,
    }
}

#[allow(clippy::cast_precision_loss)]
pub(super) fn record_v1_beat(node_name: &str, beat: &Value, at_ms: i64) {
    let load1 = beat["load1_milli"]
        .as_u64()
        .map(|milli| (milli as f64) / 1000.0);
    let cpu_pct = beat["cpu_pct_tenths"]
        .as_u64()
        .filter(|t| *t <= 1000)
        .map(|tenths| (tenths as f64) / 10.0);
    let (mem_total, mem_avail) = BeatMemory::of_beat(beat).pair(None);
    if cpu_pct.is_none() && load1.is_none() && mem_avail.is_none() {
        return;
    }
    let (mem_used_bytes, mem_used_pct) = compute_mem_usage(mem_total, mem_avail);
    HardwareTelemetryStore::global().record_samples(
        &[(
            node_name,
            TelemetrySample {
                at_ms,
                cpu_pct,
                load1,
                mem_available_bytes: mem_avail,
                mem_used_bytes,
                mem_total_bytes: mem_total,
                mem_used_pct,
            },
        )],
        at_ms,
    );
}

pub(super) fn start_sampler(reader_pool: Option<Arc<RoleConnPool>>) {
    if SAMPLER_STARTED.set(()).is_err() {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("hardware-sampler".to_string())
        .spawn(move || {
            loop {
                sampler_tick(reader_pool.as_ref());
                std::thread::sleep(SAMPLER_TICK);
            }
        });
}

fn sampler_tick(reader_pool: Option<&Arc<RoleConnPool>>) {
    let now = now_ms();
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

fn live_ring_samples(cards: &[NodeHardwareCard], now_ms: i64) -> Vec<(&str, TelemetrySample)> {
    cards
        .iter()
        .filter(|c| card_is_live(c, now_ms))
        .map(|c| {
            (
                c.name.as_str(),
                TelemetrySample {
                    at_ms: c.last_seen_ms.unwrap_or(now_ms),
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

pub(super) fn card_is_live(c: &NodeHardwareCard, now_ms: i64) -> bool {
    let max_age = if c.kind == super::hardware_extra::RELAY_KIND {
        super::hardware_extra::RELAY_STALE_MS
    } else {
        120_000
    };
    (matches!(c.state.as_str(), "live" | "active" | "drained" | "degraded")
        || c.kind == "control-plane")
        && now_ms.saturating_sub(c.last_seen_ms.unwrap_or(now_ms)) <= max_age
}

fn card_pressure_reading(c: &NodeHardwareCard) -> PressureReading<'_> {
    PressureReading {
        cpu_pct: c.cpu_pct,
        mem_used_pct: c.mem_used_pct,
        disks: &c.disks,
    }
}

#[derive(Debug, Clone)]
pub(super) struct NodeHardwareCard {
    pub(super) name: String,
    pub(super) kind: &'static str,
    pub(super) state: String,
    pub(super) schedulable: Option<bool>,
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
    pub(super) rollout: Value,
    pub(super) traffic: Option<super::hardware_extra::NodeTraffic>,
}

impl Default for NodeHardwareCard {
    fn default() -> Self {
        Self {
            name: String::new(),
            kind: "",
            state: String::new(),
            schedulable: None,
            availability: NodeAvailability::AlwaysOn,
            arch: None,
            os: None,
            labels: Vec::new(),
            cores: None,
            load1: None,
            cpu_pct: None,
            mem_total_bytes: None,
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
            last_seen_ms: None,
            rollout: Value::Null,
            traffic: None,
        }
    }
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
    let active = node.status == spawn_postgres::NodeStatus::Active;
    let standby = active && node.drained && lost;
    let state = if node.status == spawn_postgres::NodeStatus::Revoked {
        "revoked"
    } else if standby {
        "standby"
    } else if lost {
        "lost"
    } else if node.drained {
        "drained"
    } else if node.degraded {
        "degraded"
    } else if active {
        "live"
    } else {
        node.status.as_str()
    }
    .to_string();
    let low_battery = node
        .power
        .as_ref()
        .is_some_and(|p| crate::nodes::power::low_battery(p, threshold));
    NodeHardwareCard {
        name: node.name.clone(),
        kind: "node-v1",
        state,
        schedulable: Some(active && !lost && !node.drained && !node.degraded && !low_battery),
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
    let effective_mem_total = match (node["mem_total"].as_u64(), node["mem_max"].as_u64()) {
        (Some(t), Some(m)) => Some(t.min(m)),
        (t, _) => t,
    };
    let beat = &node["heartbeat"];
    let (load1, cores) = (
        beat["load1"].as_f64(),
        node["cores"].as_u64().filter(|c| *c > 0),
    );
    let mem_avail = beat["mem_available"].as_u64();
    let (mem_used_bytes, mem_used_pct) = compute_mem_usage(effective_mem_total, mem_avail);
    Some(NodeHardwareCard {
        name,
        kind: "node-p1",
        state: node["state"].as_str().unwrap_or("live").to_string(),
        schedulable: node["schedulable"].as_bool(),
        availability: NodeAvailability::of_node(node),
        arch: node["arch"].as_str().map(str::to_string),
        os: node["os"].as_str().map(str::to_string),
        cores,
        load1,
        cpu_pct: compute_cpu_pct(load1, cores),
        mem_total_bytes: effective_mem_total,
        mem_available_bytes: mem_avail,
        mem_used_bytes,
        mem_used_pct,
        disk_free_bytes: beat["disk_free"]
            .as_u64()
            .or_else(|| node["disk_free"].as_u64()),
        gpu: node["gpu"].clone(),
        power: node["power"].clone(),
        build_sha: node["build_sha"].as_str().map(str::to_string),
        node_version: node["node_version"].as_str().map(str::to_string),
        last_seen_ms: beat["at_ms"].as_i64(),
        ..NodeHardwareCard::default()
    })
}

fn card_from_local_host(host: &LocalHostSnapshot) -> NodeHardwareCard {
    NodeHardwareCard {
        name: LOCAL_CONTROL_PLANE_NAME.to_string(),
        kind: "control-plane",
        state: "live".to_string(),
        schedulable: Some(true),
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
        build_sha: spawn_core::server_error::compiled_build_sha().map(str::to_string),
        node_version: Some(
            spawn_core::server_error::compiled_build_version_or(env!("CARGO_PKG_VERSION"))
                .to_string(),
        ),
        last_seen_ms: Some(host.at_ms),
        ..NodeHardwareCard::default()
    }
}

fn enrich_historical_sample(card: &NodeHardwareCard, raw: &TelemetrySample) -> TelemetrySample {
    let load1 = raw.load1;
    let cpu_pct = raw.cpu_pct.or_else(|| compute_cpu_pct(load1, card.cores));
    let total_mem = raw.mem_total_bytes.or(card.mem_total_bytes);
    let (mem_used_bytes, mem_used_pct) = match (raw.mem_used_bytes, raw.mem_used_pct) {
        (Some(used), Some(pct)) => (Some(used), Some(pct)),
        (Some(used), None) => (Some(used), total_mem.and_then(|t| pct_1dp(used, t))),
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

fn build_bucket_json(
    idx: usize,
    since_ms: i64,
    step_ms: i64,
    bucket: &BucketAcc,
    cards_by_name: &BTreeMap<String, NodeHardwareCard>,
    tokens_by_bucket: &BTreeMap<i64, TokenBucket>,
) -> Value {
    let bucket_ms = since_ms + i64::try_from(idx).unwrap_or(0) * step_ms;
    let (mut total_load1, mut has_load1) = (0.0, false);
    let (mut mem_used_sum, mut mem_total_sum, mut plain_mem_pct) = (0_u64, 0_u64, Vec::new());

    let cpu_pct = weighted_avg_cpu(bucket.per_node.iter().filter_map(|(name, sample)| {
        let cores = cards_by_name.get(name).and_then(|c| c.cores).unwrap_or(1);
        sample.cpu_pct.map(|cpu| (cpu, Some(cores)))
    }));
    for sample in bucket.per_node.values() {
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

    let (mem_used_pct, mem_used_out, mem_total_out) =
        if let Some(p) = pct_1dp(mem_used_sum, mem_total_sum) {
            (Some(p), Some(mem_used_sum), Some(mem_total_sum))
        } else {
            (avg_1dp(&plain_mem_pct), None, None)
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

fn load_cards(store: &PostgresStore, now_ms: i64) -> Vec<NodeHardwareCard> {
    let threshold = crate::nodes::power::low_battery_from_env();
    let (mut cards, mut seen_names) = (Vec::new(), BTreeSet::new());
    if let Ok(mut arr) = store.nodes() {
        crate::nodes::power::with_soft_drain(&mut arr, threshold);
        for card in arr
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(card_from_p1)
        {
            seen_names.insert(card.name.clone());
            cards.push(card);
        }
    }
    if let Ok(v1) = store.nodes_v1() {
        let lost_ms =
            super::node_v1_lost_after_ms(store).unwrap_or(spawn_postgres::DEFAULT_NODE_LOST_MS);
        let release = store
            .node_release()
            .map_err(|e| eprintln!("/api/hardware: active node release not read: {e}"))
            .ok()
            .flatten();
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
            if let (Some(name), Some(at_ms)) = (item["name"].as_str(), item["at_ms"].as_i64()) {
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

fn compute_summary(
    cards: &[NodeHardwareCard],
    series: &[Value],
    visible_cards: &[&NodeHardwareCard],
) -> Value {
    let (mut cpu_vals, mut mem_vals) = (Vec::new(), Vec::new());
    let (mut total_tokens, mut input_tokens, mut output_tokens, mut cache_tokens) =
        (0_u64, 0_u64, 0_u64, 0_u64);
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

    let peak =
        |vals: &[f64]| -> Option<f64> { vals.iter().copied().reduce(f64::max).map(round_1dp) };
    let current_cpu = weighted_avg_cpu(
        visible_cards
            .iter()
            .filter_map(|c| c.cpu_pct.map(|cpu| (cpu, c.cores))),
    );
    let sum_opt = |f: fn(&NodeHardwareCard) -> Option<u64>| -> u64 {
        visible_cards.iter().filter_map(|c| f(c)).sum()
    };
    let (total_cores, total_mem_bytes, used_mem_bytes, total_disk_bytes, free_disk_bytes) = (
        sum_opt(|c| c.cores),
        sum_opt(|c| c.mem_total_bytes),
        sum_opt(|c| c.mem_used_bytes),
        sum_opt(|c| c.disk_total_bytes),
        sum_opt(|c| c.disk_free_bytes),
    );
    let current_mem_pct = pct_1dp(used_mem_bytes, total_mem_bytes).or_else(|| avg_1dp(&mem_vals));
    let live_nodes = cards.iter().filter(|c| c.state == "live").count();
    let standby_nodes = cards.iter().filter(|c| c.state == "standby").count();
    let active_nodes = cards
        .iter()
        .filter(|c| !matches!(c.state.as_str(), "standby" | "revoked"))
        .count();

    json!({
        "current_cpu_pct": current_cpu,
        "avg_cpu_pct": avg_1dp(&cpu_vals),
        "peak_cpu_pct": peak(&cpu_vals),
        "current_mem_used_pct": current_mem_pct,
        "avg_mem_used_pct": avg_1dp(&mem_vals),
        "peak_mem_used_pct": peak(&mem_vals),
        "total_tokens": total_tokens,
        "input_tokens": input_tokens,
        "output_tokens": output_tokens,
        "cache_tokens": cache_tokens,
        "total_usd": (total_usd * 10_000.0).round() / 10_000.0,
        "live_nodes": live_nodes,
        "total_nodes": active_nodes,
        "standby_nodes": standby_nodes,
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
        let host = hw_store
            .latest_host()
            .unwrap_or_else(|| sample_local_host(None, now_ms));
        cards.push(card_from_local_host(&host));
    }
    super::hardware_extra::apply_extra_hosts_from_env(&mut cards, now_ms);
    cards.sort_by(|a, b| a.name.cmp(&b.name));
    let cards_by_name: BTreeMap<String, NodeHardwareCard> =
        cards.iter().map(|c| (c.name.clone(), c.clone())).collect();
    let all_ring = hw_store.snapshot_samples(since_ms, until_ms, None);
    let sample_counts: BTreeMap<String, usize> =
        all_ring.iter().map(|(n, h)| (n.clone(), h.len())).collect();
    let mut combined: BTreeMap<String, Vec<TelemetrySample>> = BTreeMap::new();
    for (name, hist) in pg_history.into_iter().chain(all_ring) {
        if selected_node.as_deref().is_none_or(|t| name == t) {
            let card = cards_by_name.get(&name);
            let entry = combined.entry(name).or_default();
            entry.extend(
                hist.into_iter()
                    .map(|s| card.map_or(s.clone(), |c| enrich_historical_sample(c, &s))),
            );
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
        .filter(|c| match selected_node.as_deref() {
            Some(n) => c.name == n,
            None => !matches!(c.state.as_str(), "standby" | "revoked"),
        })
        .collect();
    let summary = compute_summary(&cards, &series, &visible_cards);
    let nodes_json: Vec<Value> = cards
        .iter()
        .map(|c| {
            card_to_json(
                c,
                sample_counts.get(&c.name).copied().unwrap_or(0),
                &hw_store.pressure_of(c, now_ms),
            )
        })
        .collect();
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

type PayloadKey = (&'static str, Option<String>);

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
    fn get(&self, key: &PayloadKey, now: Instant) -> Option<V> {
        lock(&self.entries)
            .get(key)
            .filter(|(at, _)| now.saturating_duration_since(*at) < PAYLOAD_TTL)
            .map(|(_, value)| value.clone())
    }

    fn put(&self, key: PayloadKey, value: V, now: Instant) {
        let mut entries = lock(&self.entries);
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

    fn sample_v1(name: &str) -> NodeV1 {
        NodeV1 {
            name: name.into(),
            node_id: Some("a".repeat(64)),
            cell_id: "c0".into(),
            status: spawn_postgres::NodeStatus::Active,
            boot_id: Some("0".repeat(32)),
            beat_seq: 12,
            last_beat_ms: Some(1_000_000),
            spec_sha256: Some("b".repeat(64)),
            spec: Some(json!({
                "v": 1, "name": name, "cell_id": "c0",
                "labels": ["linux", "x86_64", "gpu:RTX 4090"],
                "resources_total": {"cores": 192, "mem_mb": 2_063_000, "disk_mb": 3_460_000},
                "tmpfs_budget_mb": 262_144
            })),
            build_sha: Some("0123456789abcdef".into()),
            node_version: Some("0.1.0".into()),
            load1_milli: Some(19_200),
            mem_available_mb: Some(1_031_500),
            tmpfs_free_mb: Some(250_000),
            tmpfs_total_mb: Some(262_144),
            capacities: Some(json!({"gate_sandbox": {"free": 3, "total": 4}})),
            beat_check: spawn_postgres::NodeBeatCheck {
                spec_matched: true,
                root_disk_misuse: false,
            },
            beat_state: Some("idle".into()),
            ..NodeV1::default()
        }
    }

    #[test]
    fn hardware_projection_query_parser_and_ring_persistence_matrix() {
        let mut node = sample_v1("n252");
        let hw = project_v1_hardware(&node);
        assert_eq!(hw.arch.as_deref(), Some("x86_64"));
        assert_eq!(hw.os.as_deref(), Some("linux"));
        assert_eq!(hw.cores, Some(192));
        assert_eq!(hw.cpu_pct, Some(10.0));
        assert_eq!(hw.mem_used_pct, Some(50.0));

        node.cpu_pct_tenths = Some(235);
        node.mem_total_bytes = Some(1000 * MIB);
        node.mem_avail_bytes = Some(250 * MIB);
        let hw_measured = project_v1_hardware(&node);
        assert_eq!(hw_measured.cpu_pct, Some(23.5));
        assert_eq!(hw_measured.mem_total_bytes, Some(1000 * MIB));
        assert_eq!(hw_measured.mem_used_pct, Some(75.0));

        assert!(parse_hardware_query("").is_ok());
        assert!(parse_hardware_query("window=24h&node=n252").is_ok());
        assert!(parse_hardware_query("window=bogus").is_err());

        let dir = std::env::temp_dir().join(format!("spawn-hw-ring-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = HardwareTelemetryStore::from_path(Some(dir.join("ring.json")));
        store.flush_now(1_000_000);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ring_keeps_50s_gap_and_throttles_20s_gap() {
        let now = 2_000_000_000_000_i64;
        let store = HardwareTelemetryStore::from_path(None);
        store.record_samples(
            &[
                (
                    "n252",
                    TelemetrySample {
                        at_ms: now - 120_000,
                        cpu_pct: Some(10.0),
                        ..TelemetrySample::default()
                    },
                ),
                (
                    "n252",
                    TelemetrySample {
                        at_ms: now - 100_000, // 20s gap -> throttled
                        cpu_pct: Some(99.0),
                        ..TelemetrySample::default()
                    },
                ),
                (
                    "n252",
                    TelemetrySample {
                        at_ms: now - 70_000, // 50s after -120s -> kept
                        cpu_pct: Some(20.0),
                        ..TelemetrySample::default()
                    },
                ),
            ],
            now,
        );
        let snap = store.snapshot_samples(now - 200_000, now, Some("n252"));
        let cpus: Vec<_> = snap["n252"].iter().map(|s| s.cpu_pct).collect();
        assert_eq!(cpus, vec![Some(10.0), Some(20.0)]);
    }

    #[test]
    fn proc_stat_excludes_guest_columns_and_summary_weights_cpu_by_cores() {
        // 10-column Linux /proc/stat: guest (col 9 = 80) and guest_nice (col 10 = 5)
        // must not be double-counted into total.
        assert_eq!(
            parse_proc_stat_cpu(
                "cpu  100 10 50 800 40 0 0 0 80 5\ncpu0 50 5 25 400 20 0 0 0 40 2\n",
            ),
            Some((1000, 840))
        );
        assert_eq!(
            compute_proc_stat_delta((1000, 800), (1200, 920)),
            Some(40.0)
        );
        assert_eq!(compute_proc_stat_delta((1000, 800), (1000, 800)), None);

        let mut small = card_from_v1(&sample_v1("vultr"), 1_000_000, 30_000, 20, None);
        small.kind = "relay";
        small.cores = Some(1);
        small.cpu_pct = Some(100.0);
        let mut big = card_from_v1(&sample_v1("n252"), 1_000_000, 30_000, 20, None);
        big.cores = Some(192);
        big.cpu_pct = Some(10.0);
        let cards = [small, big];
        let visible: Vec<&NodeHardwareCard> = cards.iter().collect();
        // (100*1 + 10*192) / 193 = 10.466... -> 10.5 (not unweighted 55.0).
        assert_eq!(
            compute_summary(&cards, &[], &visible)["current_cpu_pct"],
            json!(10.5)
        );

        // When no cards report cores, fall back to unweighted average.
        let mut a = card_from_v1(&sample_v1("a"), 1_000_000, 30_000, 20, None);
        a.cores = None;
        a.cpu_pct = Some(100.0);
        let mut b = card_from_v1(&sample_v1("b"), 1_000_000, 30_000, 20, None);
        b.cores = None;
        b.cpu_pct = Some(10.0);
        let no_core_cards = [a, b];
        let no_core_visible: Vec<&NodeHardwareCard> = no_core_cards.iter().collect();
        assert_eq!(
            compute_summary(&no_core_cards, &[], &no_core_visible)["current_cpu_pct"],
            json!(55.0)
        );
    }

    #[test]
    fn pressure_episode_sustain_and_relay_disk_pressure() {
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
        // 91% memory requires 2 consecutive ticks, backdating severe_since_ms to tick 1.
        tick(now + 180_000, 91.0);
        assert_eq!(pressure(now + 180_000), json!([]));
        tick(now + 240_000, 91.0);
        assert_eq!(
            pressure(now + 240_000),
            json!([{ "kind": "memory", "severe_since_ms": now + 180_000 }]),
            "a relapse opens after sustain with tick 1 as start"
        );
        // A card not seen for over two minutes shows no pressure.
        assert_eq!(pressure(now + 240_000 + 121_000), json!([]));

        // Relay host with full root disk triggers immediate emergency disk pressure.
        let dir = std::env::temp_dir().join(format!(
            "spawn-hw-relay-disk-pressure-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        fs::write(
            dir.join("vultr.json"),
            json!({
                "name": "vultr",
                "at_ms": now - 30_000,
                "arch": "x86_64",
                "os": "linux",
                "cores": 1,
                "cpu_pct": 12.0,
                "mem_total_bytes": 1000,
                "mem_available_bytes": 500,
                "disk_total_bytes": 1000,
                "disk_free_bytes": 40
            })
            .to_string(),
        )
        .expect("write relay snapshot");

        let mut cards = Vec::new();
        super::super::hardware_extra::apply_extra_hosts_dir(&mut cards, &dir, now);
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].disks.len(), 1);
        assert_eq!(cards[0].disks[0].used_pct, 96);

        let relay_store = HardwareTelemetryStore::from_path(None);
        assert_eq!(
            serde_json::to_value(relay_store.pressure_of(&cards[0], now)).expect("json"),
            json!([{ "kind": "disk", "severe_since_ms": null }])
        );
        relay_store.advance_episodes(&cards, now);
        assert_eq!(
            serde_json::to_value(relay_store.pressure_of(&cards[0], now)).expect("json"),
            json!([{ "kind": "disk", "severe_since_ms": now }])
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_atomic_0600_rejects_symlinks_and_preplanted_temp_paths() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        let dir = std::env::temp_dir().join(format!(
            "spawn-hw-atomic-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let (victim, dest) = (dir.join("victim"), dir.join("ring.json"));
        let loose = dir.join("loose");
        fs::create_dir(&loose).unwrap();
        fs::set_permissions(&loose, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(write_atomic_0600(&loose.join("x.json"), b"x").is_err());
        assert!(!loose.join("x.json").exists());
        fs::write(&victim, b"keep").unwrap();
        let legacy_tmp = dest.with_extension(format!("tmp.{}", std::process::id()));
        symlink(&victim, &legacy_tmp).unwrap();
        write_atomic_0600(&dest, b"fresh").unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"fresh");
        assert_eq!(fs::read(&victim).unwrap(), b"keep");
        assert_eq!(
            fs::symlink_metadata(&dest).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(
            fs::symlink_metadata(&legacy_tmp)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        let linked = dir.join("linked.json");
        symlink(&victim, &linked).unwrap();
        assert!(write_atomic_0600(&linked, b"overwrite").is_err());
        assert_eq!(fs::read(&victim).unwrap(), b"keep");
        let (real, dirlink) = (dir.join("real"), dir.join("dirlink"));
        fs::create_dir_all(&real).unwrap();
        symlink(&real, &dirlink).unwrap();
        assert!(write_atomic_0600(&dirlink.join("x.json"), b"x").is_err());
        assert!(!real.join("x.json").exists());
        let nested = dir.join("new-parent").join("sub");
        write_atomic_0600(&nested.join("f"), b"ok").unwrap();
        assert_eq!(
            fs::symlink_metadata(dir.join("new-parent"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(fs::read(nested.join("f")).unwrap(), b"ok");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ensure_owned_private_dir_tightens_owned_loose_dir_and_rejects_symlinks() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        let dir = std::env::temp_dir().join(format!(
            "spawn-hw-private-dir-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();

        let loose = dir.join("graft-monitor");
        fs::create_dir(&loose).unwrap();
        fs::set_permissions(&loose, fs::Permissions::from_mode(0o775)).unwrap();
        ensure_owned_private_dir(&loose).unwrap();
        assert_eq!(
            fs::symlink_metadata(&loose).unwrap().permissions().mode() & 0o777,
            0o700
        );
        write_atomic_0600(&loose.join("sample.jsonl"), b"ok\n").unwrap();
        assert_eq!(fs::read(loose.join("sample.jsonl")).unwrap(), b"ok\n");

        let real = dir.join("real");
        let link = dir.join("link");
        fs::create_dir(&real).unwrap();
        symlink(&real, &link).unwrap();
        let err = ensure_owned_private_dir(&link).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);

        let _ = fs::remove_dir_all(&dir);
    }
}
