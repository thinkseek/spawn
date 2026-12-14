//! `spawn gc --host` (and `--all`): two-tier fail-closed host scratch sweep (L0 RAM, L1 disk).

mod remove;

use std::cmp::Reverse;
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use rustix::fs::{FileType, Mode, OFlags};
use rustix::io::Errno;
use rustix::process::{Pid, test_kill_process};
use serde::Serialize;

use self::remove::{find, remove};
use super::releases::{Entry, age_within, walk_fd};

pub(super) use self::remove::{HostFlags, HostPlan, Removal};
#[cfg(test)]
pub(super) use self::remove::{Judged, RamAbsence, RamRoot};

const D6_STATE_DIR: &str = ".d6";
const TRANSCRIPT_EXTENSION: &str = "jsonl";
const HEAD_BYTES: u64 = 4096;
const D6_PREFIXES: [&str; 2] = ["spawn-d6", ".spawn-d6"];
const RAM_FILESYSTEMS: [&str; 2] = ["tmpfs", "ramfs"];
const PRESSURE_PERCENT: u64 = 10;
const BOOT_ID: &str = "/proc/sys/kernel/random/boot_id";
const CARGO_FAMILY: [&str; 8] = [
    "cargo",
    "rustc",
    "rustdoc",
    "clippy-driver",
    "cargo-clippy",
    "build-script-bu",
    "rust-analyzer",
    "rust-analyzer-p",
];

// --- Verdict Algebra ---

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::gc) enum GcKind {
    StaleWorktreeTarget,
    OrphanPostgresCluster,
    ExpiredScratchDir,
    StaleRunnerLog,
    ExpiredRamScratch,
}

impl GcKind {
    fn tier(self) -> Tier {
        match self {
            Self::ExpiredRamScratch => Tier::L0,
            Self::StaleWorktreeTarget
            | Self::OrphanPostgresCluster
            | Self::ExpiredScratchDir
            | Self::StaleRunnerLog => Tier::L1,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Tier {
    L0,
    L1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::gc) enum SkipReason {
    ProtectedMainCheckout,
    WithinTtl,
    ActiveCargoProcess,
    LivePostgresPostmaster,
    ActivePidLock,
    OutsideAllowedRoot,
    NotOwned,
    HoldsTranscript,
    Unreadable,
    SymlinkRefused,
    DryRun,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::gc) enum GcDecision {
    Reclaim { bytes: u64 },
    Skip(SkipReason),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(in crate::gc) struct GcItem {
    pub(in crate::gc) kind: GcKind,
    pub(in crate::gc) path: String,
    pub(in crate::gc) bytes: u64,
    pub(in crate::gc) decision: GcDecision,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Site {
    Worktree { checkout: PathBuf },
    MainCheckout,
    Tmp,
    Ram,
}

#[derive(Debug)]
struct Candidate {
    kind: GcKind,
    site: Site,
    parent: PathBuf,
    parent_id: (u64, u64),
    path: PathBuf,
    meta: fs::Metadata,
}

// --- Descriptor Walk & Footprint ---

#[derive(Debug, Clone, PartialEq, Eq)]
enum Mark {
    CargoLock(PathBuf),
    Postmaster(PathBuf),
    Owner(PathBuf),
    PidFile(PathBuf),
    Lock(PathBuf),
}

impl Mark {
    fn of(path: &Path) -> Option<Self> {
        let name = path.file_name()?.to_str()?;
        let ext = path
            .extension()
            .and_then(OsStr::to_str)
            .map(str::to_ascii_lowercase);
        let mk: fn(PathBuf) -> Self = match (name, ext.as_deref()) {
            (".cargo-lock", _) => Self::CargoLock,
            ("postmaster.pid", _) => Self::Postmaster,
            (".gate-owner", _) => Self::Owner,
            (_, Some("lock")) if name.starts_with(".s.PGSQL.") => Self::Postmaster,
            (_, Some("pid")) => Self::PidFile,
            (_, Some("lock")) => Self::Lock,
            _ => return None,
        };
        Some(mk(path.to_path_buf()))
    }
}

#[derive(Debug)]
pub(in crate::gc) struct Footprint {
    bytes: u64,
    newest: SystemTime,
    marks: Vec<Mark>,
    ids: Vec<(u64, u64)>,
    pub(in crate::gc) refused: Option<SkipReason>,
}

impl Footprint {
    fn visit(&mut self, entry: &Entry<'_>, uid: u32) -> bool {
        self.newest = self.newest.max(entry.modified());
        #[cfg(target_os = "linux")]
        self.ids.push((entry.stat.st_dev, entry.stat.st_ino));
        if !entry.same_fs {
            self.refused.get_or_insert(SkipReason::OutsideAllowedRoot);
            return false;
        }
        if entry.stat.st_uid != uid {
            self.refused.get_or_insert(SkipReason::NotOwned);
            return false;
        }
        match entry.kind() {
            FileType::Directory => {
                if entry.path.file_name() == Some(OsStr::new(D6_STATE_DIR)) {
                    self.refused.get_or_insert(SkipReason::OutsideAllowedRoot);
                }
                true
            }
            FileType::RegularFile => {
                self.bytes = self.bytes.saturating_add(entry.size());
                if is_transcript(entry.path) {
                    self.refused.get_or_insert(SkipReason::HoldsTranscript);
                }
                self.marks.extend(Mark::of(entry.path));
                false
            }
            _ => false,
        }
    }
}

pub(in crate::gc) fn walk_footprint(path: &Path, meta: &fs::Metadata, uid: u32) -> Footprint {
    let mut found = Footprint {
        bytes: 0,
        newest: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
        marks: Vec::new(),
        ids: Vec::new(),
        refused: None,
    };
    #[cfg(target_os = "linux")]
    found.ids.push((meta.dev(), meta.ino()));
    if !meta.is_dir() {
        found.bytes = meta.len();
        return found;
    }
    if walk_fd(path, meta, &mut |entry| found.visit(entry, uid)).is_err() {
        found.refused.get_or_insert(SkipReason::Unreadable);
    }
    found
}

fn is_transcript(path: &Path) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case(TRANSCRIPT_EXTENSION))
}

fn read_head(path: &Path) -> std::io::Result<String> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = File::from(rustix::fs::open(path, flags, Mode::empty())?);
    let mut text = String::new();
    file.take(HEAD_BYTES).read_to_string(&mut text)?;
    Ok(text)
}

// --- Signs of Life ---

fn hold(candidate: &Candidate, walked: &Footprint, procs: &Procs) -> Option<SkipReason> {
    walked.marks.iter().find_map(proves).or_else(|| {
        let checkout = match &candidate.site {
            Site::Worktree { checkout } => Some(checkout.as_path()),
            Site::MainCheckout | Site::Tmp | Site::Ram => None,
        };
        procs.hold(&candidate.path, checkout, &walked.ids)
    })
}

fn proves(mark: &Mark) -> Option<SkipReason> {
    match mark {
        Mark::CargoLock(p) => locked(p).then_some(SkipReason::ActiveCargoProcess),
        Mark::Postmaster(p) => pid_file_runs(p).then_some(SkipReason::LivePostgresPostmaster),
        Mark::Owner(p) => owner_runs(p).then_some(SkipReason::ActivePidLock),
        Mark::PidFile(p) => pid_file_runs(p).then_some(SkipReason::ActivePidLock),
        Mark::Lock(p) => locked(p).then_some(SkipReason::ActivePidLock),
    }
}

fn locked(path: &Path) -> bool {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    match rustix::fs::open(path, flags, Mode::empty()) {
        Ok(fd) => File::from(fd).try_lock().is_err(),
        Err(err) => err != Errno::NOENT,
    }
}

fn exists(pid: u32) -> bool {
    let Some(pid) = i32::try_from(pid).ok().and_then(Pid::from_raw) else {
        return false;
    };
    !matches!(test_kill_process(pid), Err(Errno::SRCH))
}

fn pid_file_runs(path: &Path) -> bool {
    match read_head(path) {
        Ok(text) => text
            .lines()
            .next()
            .and_then(|l| l.trim().parse::<u32>().ok())
            .filter(|pid| *pid > 0)
            .is_none_or(exists),
        Err(err) => err.kind() != ErrorKind::NotFound,
    }
}

fn owner_runs(path: &Path) -> bool {
    let Ok(text) = read_head(path) else {
        return false;
    };
    let words: Vec<&str> = text.split_whitespace().collect();
    let [pid, start, boot, _] = words.as_slice() else {
        return false;
    };
    let (Ok(pid), Ok(start)) = (pid.parse::<u32>(), start.parse::<u64>()) else {
        return false;
    };
    let other_boot = fs::read_to_string(BOOT_ID).is_ok_and(|here| here.trim() != *boot);
    let started = fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|s| spawn_host::process::start_time_of(&s));
    !other_boot && exists(pid) && started.is_none_or(|now| now == start)
}

#[derive(Debug)]
pub(in crate::gc) enum Procs {
    Unseen,
    Blind,
    Seen {
        procs: Vec<Proc>,
        sockets: Vec<PathBuf>,
        locks: HashSet<(u64, u64)>,
    },
}

#[derive(Debug)]
pub(in crate::gc) struct Proc {
    cargo: bool,
    cwd: Option<PathBuf>,
    uses: Vec<PathBuf>,
}

impl Procs {
    pub(in crate::gc) fn read() -> Self {
        Self::from_proc(Path::new("/proc"))
    }

    pub(in crate::gc) fn from_proc(root: &Path) -> Self {
        if fs::symlink_metadata(root).is_err() {
            return if cfg!(target_os = "linux") {
                Self::Blind
            } else {
                Self::Unseen
            };
        }
        let (Ok(entries), Ok(_), Ok(unix), Ok(locks)) = (
            fs::read_dir(root),
            fs::read_link(root.join("self/cwd")),
            fs::read_to_string(root.join("net/unix")),
            fs::read_to_string(root.join("locks")),
        ) else {
            return Self::Blind;
        };
        let procs = entries
            .flatten()
            .filter(|e| {
                let name = e.file_name();
                !name.is_empty() && name.as_bytes().iter().all(u8::is_ascii_digit)
            })
            .filter_map(|e| Proc::read(&e.path()))
            .collect();
        Self::Seen {
            procs,
            sockets: parse_sockets(&unix),
            locks: parse_locks(&locks),
        }
    }

    fn hold(&self, path: &Path, checkout: Option<&Path>, ids: &[(u64, u64)]) -> Option<SkipReason> {
        let Self::Seen {
            procs,
            sockets,
            locks,
        } = self
        else {
            return matches!(self, Self::Blind).then_some(SkipReason::ActivePidLock);
        };
        let in_checkout = |cwd: &Path| checkout.is_some_and(|c| cwd.starts_with(c));
        if procs.iter().any(|p| {
            p.cargo
                && (p.uses.iter().any(|u| u.starts_with(path))
                    || p.cwd.as_deref().is_some_and(in_checkout))
        }) {
            return Some(SkipReason::ActiveCargoProcess);
        }
        let used = procs
            .iter()
            .any(|p| p.cwd.iter().chain(&p.uses).any(|u| u.starts_with(path)));
        let bound = sockets.iter().any(|s| s.starts_with(path));
        let locked = ids.iter().any(|id| locks.contains(id));
        (used || bound || locked).then_some(SkipReason::ActivePidLock)
    }
}

impl Proc {
    fn read(dir: &Path) -> Option<Self> {
        let comm = fs::read_to_string(dir.join("comm")).ok()?;
        let cargo = CARGO_FAMILY.contains(&comm.trim_end());
        let mut uses: Vec<PathBuf> = ["root", "exe"]
            .iter()
            .filter_map(|link| fs::read_link(dir.join(link)).ok())
            .collect();
        if let Ok(fds) = fs::read_dir(dir.join("fd")) {
            uses.extend(fds.flatten().filter_map(|fd| fs::read_link(fd.path()).ok()));
        }
        if let Ok(maps) = fs::read_to_string(dir.join("maps")) {
            uses.extend(
                maps.lines()
                    .filter_map(|l| Some(PathBuf::from(&l[l.find('/')?..]))),
            );
        }
        if cargo && let Ok(raw) = fs::read(dir.join("cmdline")) {
            uses.extend(
                raw.split(|b| *b == 0)
                    .filter_map(|arg| arg.rsplit(|b| *b == b'=').next())
                    .filter(|v| v.starts_with(b"/"))
                    .map(|v| PathBuf::from(OsStr::from_bytes(v))),
            );
        }
        uses.retain(|u| u.is_absolute() && u.parent().is_some());
        Some(Self {
            cargo,
            cwd: fs::read_link(dir.join("cwd")).ok(),
            uses,
        })
    }
}

pub(in crate::gc) fn parse_sockets(table: &str) -> Vec<PathBuf> {
    let socket = |line: &str| {
        let mut rest = line;
        for _ in 0..7 {
            rest = rest.trim_start().split_once(char::is_whitespace)?.1;
        }
        Some(PathBuf::from(rest.trim_start()))
    };
    table
        .lines()
        .skip(1)
        .filter_map(socket)
        .filter(|p| p.is_absolute())
        .collect()
}

pub(in crate::gc) fn parse_locks(text: &str) -> HashSet<(u64, u64)> {
    let id = |field: &str| {
        let mut parts = field.split(':');
        let (major, minor, inode) = (parts.next()?, parts.next()?, parts.next()?);
        if parts.next().is_some() {
            return None;
        }
        let major = u64::from_str_radix(major, 16).ok()?;
        let minor = u64::from_str_radix(minor, 16).ok()?;
        let device = (minor & 0xff)
            | ((major & 0xfff) << 8)
            | ((minor & !0xff) << 12)
            | ((major & !0xfff) << 32);
        Some((device, inode.parse::<u64>().ok()?))
    };
    text.lines()
        .filter_map(|l| l.split_whitespace().find_map(id))
        .collect()
}

// --- Rules, Mounts, Pressure, Judgment ---

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::gc) struct Ttls {
    pub(in crate::gc) ram: Duration,
    pub(in crate::gc) tmp: Duration,
    pub(in crate::gc) target: Duration,
}

impl Ttls {
    fn of(&self, site: &Site) -> Duration {
        match site {
            Site::Ram => self.ram,
            Site::Tmp => self.tmp,
            Site::Worktree { .. } | Site::MainCheckout => self.target,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(in crate::gc) struct Protected(pub(in crate::gc) Vec<PathBuf>);

impl Protected {
    fn covers(&self, path: &Path) -> bool {
        let d6 = path
            .file_name()
            .and_then(OsStr::to_str)
            .is_some_and(|n| D6_PREFIXES.iter().any(|p| n.starts_with(p)));
        d6 || self
            .0
            .iter()
            .any(|kept| kept.starts_with(path) || path.starts_with(kept))
    }
}

#[derive(Debug, Default)]
pub(in crate::gc) struct Mounts(pub(in crate::gc) Option<Vec<(PathBuf, String)>>);

impl Mounts {
    pub(in crate::gc) fn read() -> Self {
        Self(
            fs::read_to_string("/proc/self/mountinfo")
                .ok()
                .map(|t| Self::parse(&t)),
        )
    }

    pub(in crate::gc) fn parse(text: &str) -> Vec<(PathBuf, String)> {
        text.lines()
            .filter_map(|line| {
                let fields: Vec<&str> = line.split(' ').collect();
                let dash = fields.iter().skip(6).position(|f| *f == "-")? + 6;
                Some((
                    unescape(fields.get(4)?),
                    (*fields.get(dash + 1)?).to_string(),
                ))
            })
            .collect()
    }

    pub(in crate::gc) fn ram_backed(&self, dir: &Path) -> Option<bool> {
        let (_, fstype) = self
            .0
            .as_ref()?
            .iter()
            .filter(|(point, _)| dir.starts_with(point))
            .max_by_key(|(point, _)| point.as_os_str().len())?;
        Some(RAM_FILESYSTEMS.contains(&fstype.as_str()))
    }

    fn inside(&self, path: &Path) -> bool {
        self.0
            .as_ref()
            .is_some_and(|ms| ms.iter().any(|(point, _)| point.starts_with(path)))
    }
}

fn unescape(field: &str) -> PathBuf {
    let mut out = Vec::with_capacity(field.len());
    let mut rest = field.as_bytes();
    while let Some((&byte, tail)) = rest.split_first() {
        let octal = tail
            .get(..3)
            .and_then(|d| std::str::from_utf8(d).ok())
            .and_then(|d| u8::from_str_radix(d, 8).ok());
        if let (b'\\', Some(value)) = (byte, octal) {
            out.push(value);
            rest = &tail[3..];
        } else {
            out.push(byte);
            rest = tail;
        }
    }
    PathBuf::from(OsString::from_vec(out))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::gc) enum MemoryPressure {
    High,
    Normal,
    Unknown,
}

impl MemoryPressure {
    pub(in crate::gc) fn of_meminfo(text: &str) -> Self {
        let kib = |name: &str| {
            text.lines().find_map(|line| {
                line.strip_prefix(name)?
                    .strip_prefix(':')?
                    .trim()
                    .strip_suffix("kB")?
                    .trim()
                    .parse::<u64>()
                    .ok()
            })
        };
        match (kib("MemTotal"), kib("MemAvailable")) {
            (Some(total), Some(avail)) if total > 0 => {
                if avail.saturating_mul(100) < total.saturating_mul(PRESSURE_PERCENT) {
                    Self::High
                } else {
                    Self::Normal
                }
            }
            _ => Self::Unknown,
        }
    }
}

#[derive(Debug)]
pub(in crate::gc) struct HostFacts {
    pub(in crate::gc) mounts: Mounts,
    pub(in crate::gc) procs: Procs,
    pub(in crate::gc) uid: u32,
    pub(in crate::gc) pressure: MemoryPressure,
}

impl HostFacts {
    pub(in crate::gc) fn read() -> Self {
        Self {
            mounts: Mounts::read(),
            procs: Procs::read(),
            uid: rustix::process::geteuid().as_raw(),
            pressure: fs::read_to_string("/proc/meminfo")
                .map_or(MemoryPressure::Unknown, |t| MemoryPressure::of_meminfo(&t)),
        }
    }
}

struct Judge<'a> {
    ttl: Ttls,
    protected: &'a Protected,
    facts: &'a HostFacts,
    now: SystemTime,
}

impl Judge<'_> {
    fn before_walk(&self, candidate: &Candidate) -> Option<SkipReason> {
        let meta = &candidate.meta;
        if meta.file_type().is_symlink() {
            return Some(SkipReason::SymlinkRefused);
        }
        if meta.uid() != self.facts.uid {
            return Some(SkipReason::NotOwned);
        }
        let moved = !fs::symlink_metadata(&candidate.path)
            .is_ok_and(|now| (now.dev(), now.ino()) == (meta.dev(), meta.ino()))
            || !fs::metadata(&candidate.parent)
                .is_ok_and(|p| (p.dev(), p.ino()) == candidate.parent_id);
        let mounted =
            meta.dev() != candidate.parent_id.0 || self.facts.mounts.inside(&candidate.path);
        if moved || mounted || self.protected.covers(&candidate.path) {
            return Some(SkipReason::OutsideAllowedRoot);
        }
        (candidate.site == Site::MainCheckout).then_some(SkipReason::ProtectedMainCheckout)
    }

    fn after_walk(&self, candidate: &Candidate, walked: &Footprint) -> Option<SkipReason> {
        walked
            .refused
            .or_else(|| hold(candidate, walked, &self.facts.procs))
            .or_else(|| {
                age_within(self.now, walked.newest, self.ttl.of(&candidate.site))
                    .then_some(SkipReason::WithinTtl)
            })
    }
}

// --- Report & Sweep Orchestration ---

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(in crate::gc) struct HostGcOutcome {
    pub(in crate::gc) ram_root: remove::RamRoot,
    pub(in crate::gc) tmp_roots: Vec<String>,
    pub(in crate::gc) worktree_root: Option<String>,
    pub(in crate::gc) memory_pressure: MemoryPressure,
    pub(in crate::gc) items: Vec<GcItem>,
    pub(in crate::gc) reclaimed_bytes: u64,
    pub(in crate::gc) reclaimable_bytes: u64,
}

impl HostGcOutcome {
    fn new(plan: &HostPlan, memory_pressure: MemoryPressure, items: Vec<GcItem>) -> Self {
        let sum =
            |f: fn(&GcItem) -> Option<u64>| items.iter().filter_map(f).fold(0, u64::saturating_add);
        let reclaimed_bytes = sum(|i| match i.decision {
            GcDecision::Reclaim { bytes } => Some(bytes),
            GcDecision::Skip(_) => None,
        });
        let reclaimable_bytes =
            sum(|i| (i.decision == GcDecision::Skip(SkipReason::DryRun)).then_some(i.bytes));
        Self {
            ram_root: plan.ram.clone(),
            tmp_roots: plan
                .tmp_roots
                .iter()
                .map(|r| r.display().to_string())
                .collect(),
            worktree_root: plan.worktree_root.as_ref().map(|r| r.display().to_string()),
            memory_pressure,
            items,
            reclaimed_bytes,
            reclaimable_bytes,
        }
    }
}

fn name_of(value: &impl Serialize) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|json| json.as_str().map(str::to_string))
        .unwrap_or_default()
}

pub(in crate::gc) fn print_host_report(outcome: &HostGcOutcome) {
    let ram_root = match &outcome.ram_root {
        remove::RamRoot::Swept(root) => root.display().to_string(),
        remove::RamRoot::Unavailable(why) => format!("none ({})", name_of(why)),
    };
    println!(
        "  host: memory_pressure={} ram_root={} tmp_roots={} worktree_root={} candidates={} reclaimed_bytes={} reclaimable_bytes={}",
        name_of(&outcome.memory_pressure),
        ram_root,
        if outcome.tmp_roots.is_empty() {
            "none".to_string()
        } else {
            outcome.tmp_roots.join(",")
        },
        outcome.worktree_root.as_deref().unwrap_or("none"),
        outcome.items.len(),
        outcome.reclaimed_bytes,
        outcome.reclaimable_bytes,
    );
    for item in &outcome.items {
        let verdict = match item.decision {
            GcDecision::Reclaim { bytes } => format!("reclaimed bytes={bytes}"),
            GcDecision::Skip(SkipReason::DryRun) => format!("would_reclaim bytes={}", item.bytes),
            GcDecision::Skip(reason) => format!("kept={} bytes={}", name_of(&reason), item.bytes),
        };
        println!("    {} {} {verdict}", name_of(&item.kind), item.path);
    }
}

pub(super) fn sweep_host(
    plan: &HostPlan,
    facts: &HostFacts,
    apply: bool,
    now: SystemTime,
    warnings: &mut Vec<String>,
) -> HostGcOutcome {
    let candidates = find(plan, warnings);
    let judge = Judge {
        ttl: plan.ttl,
        protected: &plan.protected,
        facts,
        now,
    };
    let mut items = Vec::with_capacity(candidates.len());
    for tier in [Tier::L0, Tier::L1] {
        let mut order: Vec<&Candidate> = candidates
            .iter()
            .filter(|c| c.kind.tier() == tier)
            .collect();
        if tier == Tier::L0 && facts.pressure == MemoryPressure::High {
            order.sort_by_cached_key(|c| Reverse(would_free(&judge, c)));
        }
        for candidate in order {
            let walked = judge.before_walk(candidate).map_or_else(
                || Ok(walk_footprint(&candidate.path, &candidate.meta, facts.uid)),
                Err,
            );
            items.push(decide(&judge, candidate, walked, apply, warnings));
        }
    }
    HostGcOutcome::new(plan, facts.pressure, items)
}

fn would_free(judge: &Judge<'_>, candidate: &Candidate) -> u64 {
    if judge.before_walk(candidate).is_some() {
        return 0;
    }
    let walked = walk_footprint(&candidate.path, &candidate.meta, judge.facts.uid);
    if walked.refused.is_none() {
        walked.bytes
    } else {
        0
    }
}

fn decide(
    judge: &Judge<'_>,
    candidate: &Candidate,
    walked: Result<Footprint, SkipReason>,
    apply: bool,
    warnings: &mut Vec<String>,
) -> GcItem {
    let (bytes, decision) = match walked {
        Err(reason) => (0, GcDecision::Skip(reason)),
        Ok(walked) => {
            let decision = match judge.after_walk(candidate, &walked) {
                Some(reason) => GcDecision::Skip(reason),
                None if !apply => GcDecision::Skip(SkipReason::DryRun),
                None => reclaim(candidate, walked.bytes, judge.facts.uid, warnings),
            };
            (walked.bytes, decision)
        }
    };
    GcItem {
        kind: candidate.kind,
        path: candidate.path.display().to_string(),
        bytes,
        decision,
    }
}

fn reclaim(candidate: &Candidate, bytes: u64, uid: u32, warnings: &mut Vec<String>) -> GcDecision {
    match remove(candidate, uid) {
        Ok(()) => GcDecision::Reclaim { bytes },
        Err(Removal::Moved) => GcDecision::Skip(SkipReason::OutsideAllowedRoot),
        Err(Removal::Failed(why)) => {
            warnings.push(format!(
                "host gc: removing {} stopped part way: {why}",
                candidate.path.display()
            ));
            let left = fs::symlink_metadata(&candidate.path)
                .map_or(0, |meta| walk_footprint(&candidate.path, &meta, uid).bytes);
            GcDecision::Reclaim {
                bytes: bytes.saturating_sub(left),
            }
        }
    }
}
