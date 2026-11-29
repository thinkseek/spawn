//! What a candidate is judged by, cheapest first and each fail-closed: its
//! TTL ([`Ttls`]), what is never removed ([`Protected`]), the host's facts
//! read once per run ([`HostFacts`]: its mounts, its processes, the user,
//! its memory pressure), and the judgment ([`Judge`]).

use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::Serialize;

use super::super::paths::age_within;
use super::live::{Procs, hold};
use super::verdict::{Candidate, Site, SkipReason};
use super::walk::Footprint;

/// The names of D6's stores (`spawn-d6-l1` is its L1 tmpfs by default):
/// an entry so named is never removed, under any root, whether or not this
/// run's environment names the store (its per-branch layers hold
/// uncommitted work behind no lock).
const D6_PREFIXES: [&str; 2] = ["spawn-d6", ".spawn-d6"];

/// The filesystems that keep their files in memory.
const RAM_FILESYSTEMS: [&str; 2] = ["tmpfs", "ramfs"];

/// Under this share (percent) of its memory available, a host is under
/// pressure.
const PRESSURE_PERCENT: u64 = 10;

/// How long an untouched candidate stays, by where it was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::gc) struct Ttls {
    /// At the top of the RAM root.
    pub(in crate::gc) ram: Duration,
    /// At the top of a tmp root.
    pub(in crate::gc) tmp: Duration,
    /// A checkout's build directory.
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

/// What is never removed: D6's stores by name ([`D6_PREFIXES`]), and these
/// canonical paths (the configured Spawn directories). A candidate on, in
/// or around one stays.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(in crate::gc) struct Protected(pub(in crate::gc) Vec<PathBuf>);

impl Protected {
    fn covers(&self, path: &Path) -> bool {
        let d6 = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| D6_PREFIXES.iter().any(|prefix| name.starts_with(prefix)));
        d6 || self
            .0
            .iter()
            .any(|kept| kept.starts_with(path) || path.starts_with(kept))
    }
}

/// The mounts `/proc/self/mountinfo` lists, each mount point with its
/// filesystem type, in its order (a later mount covers an earlier one at
/// the same point); `None` where there is no such file (macOS).
#[derive(Debug, Default)]
pub(in crate::gc) struct Mounts(pub(in crate::gc) Option<Vec<(PathBuf, String)>>);

impl Mounts {
    /// This process's mounts now.
    pub(in crate::gc) fn read() -> Self {
        Self(
            fs::read_to_string("/proc/self/mountinfo")
                .ok()
                .map(|text| Self::parse(&text)),
        )
    }

    /// The mount point (fifth field, octal escapes undone) and filesystem
    /// type (the field after the `-`) of each mountinfo line.
    pub(in crate::gc) fn parse(text: &str) -> Vec<(PathBuf, String)> {
        text.lines()
            .filter_map(|line| {
                let fields: Vec<&str> = line.split(' ').collect();
                let dash = fields.iter().skip(6).position(|field| *field == "-")? + 6;
                Some((
                    unescape(fields.get(4)?),
                    (*fields.get(dash + 1)?).to_string(),
                ))
            })
            .collect()
    }

    /// Whether `dir` (canonical) is on a filesystem in memory, by the mount
    /// that holds it; `None` when no mount list can tell.
    pub(in crate::gc) fn ram_backed(&self, dir: &Path) -> Option<bool> {
        let (_, fstype) = self
            .0
            .as_ref()?
            .iter()
            .filter(|(point, _)| dir.starts_with(point))
            .max_by_key(|(point, _)| point.as_os_str().len())?;
        Some(RAM_FILESYSTEMS.contains(&fstype.as_str()))
    }

    /// Whether a mount point is at or under `path`.
    fn inside(&self, path: &Path) -> bool {
        self.0
            .as_ref()
            .is_some_and(|mounts| mounts.iter().any(|(point, _)| point.starts_with(path)))
    }
}

/// A mountinfo field with its `\NNN` octal escapes (space, tab, newline,
/// backslash) undone.
fn unescape(field: &str) -> PathBuf {
    let mut out = Vec::with_capacity(field.len());
    let mut rest = field.as_bytes();
    while let Some((&byte, tail)) = rest.split_first() {
        let octal = tail
            .get(..3)
            .and_then(|digits| std::str::from_utf8(digits).ok())
            .and_then(|digits| u8::from_str_radix(digits, 8).ok());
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

/// The host's memory pressure when the run starts: under it the RAM tier
/// goes biggest first, so a run cut short has freed the most memory it
/// could.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::gc) enum MemoryPressure {
    /// Under [`PRESSURE_PERCENT`] of its memory available.
    High,
    /// That much or more available.
    Normal,
    /// No `/proc/meminfo` to tell (macOS).
    Unknown,
}

impl MemoryPressure {
    /// The pressure `/proc/meminfo`'s text tells: `MemAvailable` against
    /// `MemTotal`.
    pub(in crate::gc) fn of_meminfo(text: &str) -> Self {
        let kib = |name: &str| {
            text.lines().find_map(|line| {
                let value = line.strip_prefix(name)?.strip_prefix(':')?.trim();
                value.strip_suffix("kB")?.trim().parse::<u64>().ok()
            })
        };
        match (kib("MemTotal"), kib("MemAvailable")) {
            (Some(total), Some(available)) if total > 0 => {
                if available.saturating_mul(100) < total.saturating_mul(PRESSURE_PERCENT) {
                    Self::High
                } else {
                    Self::Normal
                }
            }
            _ => Self::Unknown,
        }
    }
}

/// What the host shows when the run starts, read once.
#[derive(Debug)]
pub(in crate::gc) struct HostFacts {
    pub(in crate::gc) mounts: Mounts,
    pub(in crate::gc) procs: Procs,
    /// The effective uid: only its own entries are this sweep's.
    pub(in crate::gc) uid: u32,
    pub(in crate::gc) pressure: MemoryPressure,
}

impl HostFacts {
    /// This host now.
    pub(in crate::gc) fn read() -> Self {
        Self {
            mounts: Mounts::read(),
            procs: Procs::read(),
            uid: rustix::process::geteuid().as_raw(),
            pressure: fs::read_to_string("/proc/meminfo").map_or(MemoryPressure::Unknown, |text| {
                MemoryPressure::of_meminfo(&text)
            }),
        }
    }
}

/// Judges candidates by their TTLs, the protected paths and the host's
/// facts, at `now`.
pub(super) struct Judge<'a> {
    pub(super) ttl: Ttls,
    pub(super) protected: &'a Protected,
    pub(super) facts: &'a HostFacts,
    pub(super) now: SystemTime,
}

impl Judge<'_> {
    /// What keeps `candidate` before it is walked: a symlink, another
    /// user's, not where it was found, protected, a mount point or holding
    /// one, a main checkout's.
    pub(super) fn before_walk(&self, candidate: &Candidate) -> Option<SkipReason> {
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
                .is_ok_and(|parent| (parent.dev(), parent.ino()) == candidate.parent_id);
        let mounted =
            meta.dev() != candidate.parent_id.0 || self.facts.mounts.inside(&candidate.path);
        if moved || mounted || self.protected.covers(&candidate.path) {
            return Some(SkipReason::OutsideAllowedRoot);
        }
        (candidate.site == Site::MainCheckout).then_some(SkipReason::ProtectedMainCheckout)
    }

    /// What keeps it once walked: what is in it, a sign of life, a change
    /// within its TTL.
    pub(super) fn after_walk(
        &self,
        candidate: &Candidate,
        walked: &Footprint,
    ) -> Option<SkipReason> {
        walked
            .refused
            .or_else(|| hold(candidate, walked, &self.facts.procs))
            .or_else(|| {
                age_within(self.now, walked.newest, self.ttl.of(&candidate.site))
                    .then_some(SkipReason::WithinTtl)
            })
    }
}
