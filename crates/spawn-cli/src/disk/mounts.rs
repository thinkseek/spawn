//! The mount table, parsed: `/proc/self/mountinfo` on Linux
//! ([`parse_linux_mountinfo`]) and `df -Pk` / `df -Pki` output elsewhere
//! ([`parse_df_pk`], macOS). Text in, [`Mount`]s out, with no system call,
//! so every rule is tested without root or the disks a table names.

use std::path::{Path, PathBuf};

/// Kernel and container filesystems with no disk under them: what `df`
/// hides, a container's overlay root, and the initramfs `rootfs` the real
/// `/` is mounted over. A tmpfs is judged apart ([`Kind::Memory`]).
const PSEUDO: &[&str] = &[
    "autofs",
    "binfmt_misc",
    "bpf",
    "cgroup",
    "cgroup2",
    "configfs",
    "debugfs",
    "devfs",
    "devpts",
    "devtmpfs",
    "efivarfs",
    "fusectl",
    "hugetlbfs",
    "mqueue",
    "nsfs",
    "overlay",
    "proc",
    "pstore",
    "ramfs",
    "rootfs",
    "rpc_pipefs",
    "securityfs",
    "selinuxfs",
    "squashfs",
    "sysfs",
    "tracefs",
];

/// Filesystems served from another host: not this host's disk, and a dead
/// server would leave `statvfs(2)` hanging in the loop's pass. A `fuse.*`
/// filesystem (`fuse.lxcfs`, `fuse.sshfs`) is left out for the same reason:
/// its daemon answers the call.
const REMOTE: &[&str] = &[
    "9p",
    "afs",
    "ceph",
    "cifs",
    "glusterfs",
    "nfs",
    "nfs4",
    "smb3",
    "smbfs",
    "sshfs",
    "virtiofs",
];

/// Where the system keeps its own tmpfs mounts (`/run`, `/run/user/<uid>`,
/// a container's `/dev`, cgroup v1's `/sys/fs/cgroup`): no room for the
/// fleet's files. `/dev/shm` is room.
const SYSTEM_TREES: &[&str] = &["/run", "/sys", "/proc", "/dev"];

/// One mount, as the table lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Mount {
    /// What is mounted: `/dev/nvme0n1p1`, `/dev/disk3s5`, `tmpfs`.
    pub(crate) device: String,
    /// Its mount point.
    pub(crate) point: PathBuf,
    /// `None` where the table does not say (`df`).
    pub(crate) fs_type: Option<String>,
    /// Whether the table marks the mount or its filesystem read-only; `df`
    /// does not say (`statvfs(2)` does: [`super::space::statvfs`]).
    pub(crate) read_only: bool,
    /// Which filesystem this is: mounts with one key are one filesystem.
    /// A bind mount shares its source's `major:minor`; the volumes of an
    /// APFS container share their free space, so they share the
    /// container's key.
    pub(crate) filesystem: String,
}

/// What a mount holds, by its type and its place ([`Mount::kind`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// A filesystem on a device.
    Disk,
    /// A tmpfs outside the system's own trees: RAM the fleet may use, once
    /// it proves writable and big enough ([`super::inventory`]).
    Memory,
    /// No disk under it: a kernel pseudo filesystem, a remote or userspace
    /// one, a container's overlay, a system tmpfs, or one of the volumes
    /// macOS keeps for itself (`/System/Volumes/VM`, `Preboot`, `Update`).
    Skipped,
}

impl Mount {
    /// What this mount holds.
    pub(crate) fn kind(&self) -> Kind {
        let fs_type = self.fs_type.as_deref();
        if os_volume(&self.point) || fs_type.is_some_and(no_disk_under) {
            Kind::Skipped
        } else if fs_type == Some("tmpfs") {
            if system_tree(&self.point) {
                Kind::Skipped
            } else {
                Kind::Memory
            }
        } else if fs_type.is_some() || self.device.starts_with("/dev/") {
            Kind::Disk
        } else {
            Kind::Skipped
        }
    }
}

fn no_disk_under(fs_type: &str) -> bool {
    fs_type.starts_with("fuse.") || PSEUDO.contains(&fs_type) || REMOTE.contains(&fs_type)
}

fn system_tree(mount_point: &Path) -> bool {
    mount_point != Path::new("/dev/shm")
        && SYSTEM_TREES
            .iter()
            .any(|tree| mount_point.starts_with(tree))
}

/// A volume macOS keeps for itself under `/System/Volumes`: every one but
/// `Data`, which holds the users' files.
fn os_volume(mount_point: &Path) -> bool {
    mount_point.starts_with("/System/Volumes") && mount_point != Path::new("/System/Volumes/Data")
}

/// The mount a path is on: the one whose mount point is the path's longest
/// prefix, and of two on one point the later, which hides the earlier.
pub(crate) fn mount_of<'a>(mounts: &'a [Mount], path: &Path) -> Option<&'a Mount> {
    mounts
        .iter()
        .filter(|mount| path.starts_with(&mount.point))
        .max_by_key(|mount| mount.point.components().count())
}

/// The mounts `/proc/self/mountinfo` lists (proc(5)); a line that does not
/// parse is left out.
pub(crate) fn parse_linux_mountinfo(text: &str) -> Vec<Mount> {
    text.lines().filter_map(mountinfo_line).collect()
}

/// `id parent major:minor root mount_point options [optional...] - fs_type
/// source super_options`: read-only when either option list says `ro`.
fn mountinfo_line(line: &str) -> Option<Mount> {
    let (head, tail) = line.split_once(" - ")?;
    let fields: Vec<&str> = head.split(' ').collect();
    let [_, _, device_id, _, mount_point, options, ..] = fields.as_slice() else {
        return None;
    };
    let mut tail = tail.split(' ');
    let fs_type = tail.next().filter(|word| !word.is_empty())?;
    let source = tail.next()?;
    let super_options = tail.next().unwrap_or_default();
    let read_only = [*options, super_options]
        .iter()
        .any(|list| list.split(',').any(|option| option == "ro"));
    Some(Mount {
        device: unescape(source),
        point: PathBuf::from(unescape(mount_point)),
        fs_type: Some(unescape(fs_type)),
        read_only,
        filesystem: (*device_id).to_string(),
    })
}

/// A mountinfo field with its octal escapes undone (`\040` is a space).
fn unescape(field: &str) -> String {
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let escaped = bytes
            .get(at + 1..at + 4)
            .filter(|_| bytes[at] == b'\\')
            .and_then(|digits| {
                digits.iter().try_fold(0_u32, |value, digit| {
                    (b'0'..=b'7')
                        .contains(digit)
                        .then(|| value * 8 + u32::from(digit - b'0'))
                })
            })
            .and_then(|value| u8::try_from(value).ok());
        if let Some(byte) = escaped {
            out.push(byte);
            at += 4;
        } else {
            out.push(bytes[at]);
            at += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The mounts `df -Pk` or `df -Pki` prints (POSIX format; `-i` adds three
/// inode columns on macOS): the device and the mount point, either of which
/// may hold spaces, on each side of the numeric columns. The header and a
/// line that does not parse are left out.
pub(crate) fn parse_df_pk(text: &str) -> Vec<Mount> {
    text.lines().filter_map(df_line).collect()
}

fn df_line(line: &str) -> Option<Mount> {
    let words: Vec<&str> = line.split_whitespace().collect();
    let at = (1..words.len()).find(|&at| size_columns(&words[at..]))?;
    let columns = if inode_columns(&words[at + 4..]) {
        7
    } else {
        4
    };
    let mount_point = words
        .get(at + columns..)
        .filter(|rest| !rest.is_empty())?
        .join(" ");
    let device = words[..at].join(" ");
    Some(Mount {
        filesystem: filesystem_of(&device),
        device,
        point: PathBuf::from(mount_point),
        fs_type: None,
        read_only: false,
    })
}

/// Whether `words` start with `blocks used available capacity%`.
fn size_columns(words: &[&str]) -> bool {
    matches!(words, [blocks, used, available, capacity, ..]
        if [blocks, used, available].iter().all(|word| word.parse::<u64>().is_ok())
            && capacity.ends_with('%'))
}

/// Whether `words` start with `iused ifree %iused` (`-` for a filesystem
/// that counts no inodes).
fn inode_columns(words: &[&str]) -> bool {
    matches!(words, [used, free, share, ..]
        if [used, free].iter().all(|word| word.parse::<u64>().is_ok())
            && (share.ends_with('%') || *share == "-"))
}

/// The filesystem a `df` device is: an APFS volume (`/dev/disk3s5`, the
/// sealed system snapshot `/dev/disk3s1s1`) takes its free space from its
/// container, so the container (`/dev/disk3`) is the key; any other device
/// is its own.
fn filesystem_of(device: &str) -> String {
    device
        .strip_prefix("/dev/disk")
        .and_then(|rest| {
            let digits = rest.find(|c: char| !c.is_ascii_digit())?;
            (digits > 0 && rest[digits..].starts_with('s'))
                .then(|| format!("/dev/disk{}", &rest[..digits]))
        })
        .unwrap_or_else(|| device.to_string())
}
