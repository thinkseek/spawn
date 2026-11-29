//! Host RAM, the L0 storage tier ([`HostRam`]): what the host has, what is
//! available now, and how much of that ephemeral files may take while every
//! process keeps its share ([`HostRam::ephemeral_budget`]).

use super::GIB;

/// The RAM kept for processes whatever ephemeral files want: a quarter of
/// the host's, and never under this.
const RESERVE_MIN_BYTES: u64 = 32 * GIB;

/// Host RAM, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HostRam {
    pub(crate) total_bytes: u64,
    /// What new work may take without swapping: `MemAvailable` on Linux,
    /// the free, inactive and speculative pages on macOS.
    pub(crate) avail_bytes: u64,
    /// `None` where the host sizes no swap ahead: macOS grows it on demand.
    pub(crate) swap: Option<Swap>,
}

/// Swap, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Swap {
    pub(crate) total_bytes: u64,
    pub(crate) free_bytes: u64,
}

impl HostRam {
    /// The bytes ephemeral files may take in RAM: what is available beyond
    /// the reserve (a quarter of the host's RAM, at least
    /// [`RESERVE_MIN_BYTES`]). Nothing on a 24 GiB laptop, whose reserve is
    /// more than it has; about 364 GiB on a 495 GiB host with 488 GiB
    /// available.
    pub(crate) fn ephemeral_budget(&self) -> u64 {
        let reserve = RESERVE_MIN_BYTES.max(self.total_bytes / 4);
        self.avail_bytes.saturating_sub(reserve)
    }

    /// Host RAM from `/proc/meminfo` text; `None` without `MemTotal` and
    /// `MemAvailable`.
    pub(crate) fn from_meminfo(text: &str) -> Option<Self> {
        let field = |name: &str| meminfo_bytes(text, name);
        Some(Self {
            total_bytes: field("MemTotal")?,
            avail_bytes: field("MemAvailable")?,
            swap: field("SwapTotal")
                .zip(field("SwapFree"))
                .map(|(total_bytes, free_bytes)| Swap {
                    total_bytes,
                    free_bytes,
                }),
        })
    }

    /// Host RAM from what macOS prints: `sysctl -n hw.memsize` (the bytes)
    /// and `vm_stat` (pages, at the page size its first line states).
    /// `None` when either does not read.
    pub(crate) fn from_vm_stat(memsize: &str, vm_stat: &str) -> Option<Self> {
        let page: u64 = vm_stat
            .split_once("page size of ")?
            .1
            .split_whitespace()
            .next()?
            .parse()
            .ok()?;
        let pages = |name: &str| {
            vm_stat.lines().find_map(|line| {
                line.strip_prefix(name)?
                    .strip_prefix(':')?
                    .trim()
                    .trim_end_matches('.')
                    .parse::<u64>()
                    .ok()
            })
        };
        let avail_pages = ["Pages free", "Pages inactive", "Pages speculative"]
            .into_iter()
            .try_fold(0_u64, |sum, name| Some(sum.saturating_add(pages(name)?)))?;
        Some(Self {
            total_bytes: memsize.trim().parse().ok()?,
            avail_bytes: avail_pages.saturating_mul(page),
            swap: None,
        })
    }
}

/// The `/proc/meminfo` field `name` in bytes; `None` when the text does not
/// carry it in kB. [`crate::memory`] reads its fields through it too.
pub(crate) fn meminfo_bytes(text: &str, name: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        let rest = line.strip_prefix(name)?.strip_prefix(':')?;
        let mut words = rest.split_whitespace();
        let kib: u64 = words.next()?.parse().ok()?;
        (words.next()? == "kB").then(|| kib.saturating_mul(1024))
    })
}

/// This host's RAM now: `/proc/meminfo`, else macOS's `sysctl` and
/// `vm_stat`; `None` where neither reads.
pub(crate) fn host_ram() -> Option<HostRam> {
    match std::fs::read_to_string("/proc/meminfo") {
        Ok(text) => HostRam::from_meminfo(&text),
        Err(_) => HostRam::from_vm_stat(
            &super::printed("sysctl", &["-n", "hw.memsize"]).ok()?,
            &super::printed("vm_stat", &[]).ok()?,
        ),
    }
}
