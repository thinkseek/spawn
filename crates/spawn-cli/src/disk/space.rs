//! What `statvfs(2)` says of the filesystem holding a path: its free and
//! total bytes, which the loop watches ([`space`]), and the whole reading a
//! disk of the inventory carries ([`statvfs`]).

use std::path::Path;

use rustix::fs::StatVfsMountFlags;

/// Free (unprivileged available) and total bytes of a filesystem.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Space {
    pub(crate) free: u64,
    pub(crate) total: u64,
}

/// A filesystem's size in bytes, as `df` counts it: `used` is the total less
/// what is free (the root reserve counts as used), `avail` what an
/// unprivileged writer may still take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Figures {
    pub(crate) total_bytes: u64,
    pub(crate) used_bytes: u64,
    pub(crate) avail_bytes: u64,
    /// `None` where the filesystem keeps no inode count (btrfs says 0).
    pub(crate) inodes: Option<Inodes>,
}

/// A filesystem's inodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Inodes {
    pub(crate) total: u64,
    pub(crate) free: u64,
}

impl Figures {
    /// The share in use, in whole percent rounded up, as `df`'s capacity
    /// column (`used` over `used + avail`, so the root reserve is not
    /// counted as room); 0 for an empty filesystem.
    pub(crate) fn used_pct(&self) -> u64 {
        let used = u128::from(self.used_bytes);
        let room = used + u128::from(self.avail_bytes);
        if room == 0 {
            return 0;
        }
        u64::try_from((used * 100).div_ceil(room)).unwrap_or(100)
    }
}

/// One `statvfs(2)` reading: the figures, and whether the filesystem is
/// mounted read-only there (the sealed system volume of macOS is).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Statvfs {
    pub(crate) figures: Figures,
    pub(crate) read_only: bool,
}

/// The `statvfs(2)` reading of the filesystem that holds `path`.
pub(crate) fn statvfs(path: &Path) -> Result<Statvfs, String> {
    let stat = rustix::fs::statvfs(path)
        .map_err(|error| format!("statvfs {}: {error}", path.display()))?;
    let unit = if stat.f_frsize > 0 {
        stat.f_frsize
    } else {
        stat.f_bsize
    };
    let total_bytes = stat.f_blocks.saturating_mul(unit);
    Ok(Statvfs {
        figures: Figures {
            total_bytes,
            used_bytes: total_bytes.saturating_sub(stat.f_bfree.saturating_mul(unit)),
            avail_bytes: stat.f_bavail.saturating_mul(unit),
            inodes: (stat.f_files > 0).then_some(Inodes {
                total: stat.f_files,
                free: stat.f_ffree,
            }),
        },
        read_only: stat.f_flag.contains(StatVfsMountFlags::RDONLY),
    })
}

/// Free and total bytes on the filesystem that holds `path`, via `statvfs(2)`.
pub(crate) fn space(path: &Path) -> Result<Space, String> {
    statvfs(path).map(|stat| Space {
        free: stat.figures.avail_bytes,
        total: stat.figures.total_bytes,
    })
}

/// Free bytes on the filesystem that holds `path`, as `statvfs(2)` reports
/// them to an unprivileged user.
pub(crate) fn free_bytes(path: &Path) -> Result<u64, String> {
    space(path).map(|measured| measured.free)
}
