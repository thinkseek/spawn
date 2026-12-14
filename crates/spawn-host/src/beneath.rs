//! Descriptor-pinned file operations beneath a root (`openat2` `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS`
//! on Linux, `O_NOFOLLOW_ANY` on Apple), refusing symlinks and multi-hard-link files.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Component, Path, PathBuf};

use rustix::fs::{AtFlags, Mode, OFlags};
use rustix::io::Errno;

use crate::home::Home;

#[cfg(target_os = "linux")]
const AGAIN: usize = 32;

#[derive(Debug, Clone)]
struct Pin {
    base: PathBuf,
    device: u64,
    inode: u64,
    rest: PathBuf,
}

/// Files below `root`, opened strictly beneath `root` without following symlinks or extra hard links.
#[derive(Debug, Clone)]
pub struct Beneath {
    root: PathBuf,
    pin: Option<Pin>,
}

pub(crate) struct Directory {
    fd: OwnedFd,
    shown: PathBuf,
}

impl Directory {
    #[must_use]
    pub(crate) fn descriptor(&self) -> &OwnedFd {
        &self.fd
    }

    pub(crate) fn sync(&self) -> Result<(), String> {
        rustix::fs::fsync(&self.fd).map_err(|e| format!("sync {}: {e}", self.shown.display()))
    }
}

fn refusal(shown: &Path, what: &str, errno: Errno) -> String {
    if errno == Errno::LOOP || errno == Errno::XDEV {
        format!(
            "{} goes through a link or leaves its root: not followed",
            shown.display()
        )
    } else {
        format!(
            "{what} {}: {}",
            shown.display(),
            std::io::Error::from(errno)
        )
    }
}

#[cfg(target_os = "linux")]
fn open_below(dir: &impl AsFd, path: &Path, flags: OFlags, mode: Mode) -> Result<OwnedFd, Errno> {
    use rustix::fs::ResolveFlags;
    let mut tries = 0;
    loop {
        match rustix::fs::openat2(
            dir,
            path,
            flags | OFlags::CLOEXEC,
            mode,
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS,
        ) {
            Err(Errno::AGAIN) if tries < AGAIN => tries += 1,
            other => return other,
        }
    }
}

#[cfg(target_vendor = "apple")]
fn open_below(dir: &impl AsFd, path: &Path, flags: OFlags, mode: Mode) -> Result<OwnedFd, Errno> {
    if !path.components().all(|c| matches!(c, Component::Normal(_))) {
        return Err(Errno::XDEV);
    }
    rustix::fs::openat(
        dir,
        path,
        flags | OFlags::CLOEXEC | OFlags::NOFOLLOW_ANY,
        mode,
    )
}

fn plain(relative: &Path) -> Result<(), String> {
    if relative
        .components()
        .all(|c| matches!(c, Component::Normal(_)))
    {
        Ok(())
    } else {
        Err(format!(
            "{} is not a plain relative path: not followed",
            relative.display()
        ))
    }
}

fn one_link(file: &File, shown: &Path) -> Result<(), String> {
    let meta = file
        .metadata()
        .map_err(|e| format!("stat {}: {e}", shown.display()))?;
    if !meta.is_file() {
        return Err(format!("{} is not a regular file", shown.display()));
    }
    if meta.nlink() > 1 {
        return Err(format!(
            "{} has {} hard links: not followed",
            shown.display(),
            meta.nlink()
        ));
    }
    Ok(())
}

impl Beneath {
    #[must_use]
    pub(crate) fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            pin: None,
        }
    }

    pub(crate) fn pinned(root: impl Into<PathBuf>, home: &Home) -> Result<Self, String> {
        let root = root.into();
        let (mut base, mut rest) = (root.clone(), Vec::new());
        while !base.is_dir() {
            let (Some(parent), Some(name)) = (base.parent(), base.file_name()) else {
                return Err(format!("{} has no directory to pin", root.display()));
            };
            rest.push(name.to_os_string());
            base = parent.to_path_buf();
        }
        let held = File::open(&base)
            .map_err(|e| format!("open {}: {e}", base.display()))?
            .metadata()
            .map_err(|e| format!("stat {}: {e}", base.display()))?;
        let canonical =
            std::fs::canonicalize(&base).map_err(|e| format!("resolve {}: {e}", base.display()))?;
        let named = std::fs::metadata(&canonical)
            .map_err(|e| format!("stat {}: {e}", canonical.display()))?;
        if (named.dev(), named.ino()) != (held.dev(), held.ino()) {
            return Err(format!(
                "{}: {} was replaced while it was pinned: not followed",
                root.display(),
                base.display()
            ));
        }
        if let Some(why) = home.refuses(&canonical, &root) {
            return Err(why);
        }
        Ok(Self {
            root,
            pin: Some(Pin {
                base: canonical,
                device: held.dev(),
                inode: held.ino(),
                rest: rest.iter().rev().collect(),
            }),
        })
    }

    #[must_use]
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    #[must_use]
    pub(crate) fn relative<'a>(&self, path: &'a Path) -> Option<&'a Path> {
        path.strip_prefix(&self.root)
            .ok()
            .filter(|r| !r.as_os_str().is_empty())
    }

    fn base(&self) -> Result<Option<(OwnedFd, &Path)>, String> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        match &self.pin {
            None => match rustix::fs::open(&self.root, flags, Mode::empty()) {
                Ok(fd) => Ok(Some((fd, Path::new("")))),
                Err(Errno::NOENT) => Ok(None),
                Err(e) => Err(refusal(&self.root, "open", e)),
            },
            Some(pin) => {
                let fd = rustix::fs::open(&pin.base, flags | OFlags::NOFOLLOW, Mode::empty())
                    .map_err(|e| {
                        format!(
                            "{} (the pinned directory of {}) cannot be opened: {}: not followed",
                            pin.base.display(),
                            self.root.display(),
                            std::io::Error::from(e)
                        )
                    })?;
                let held = File::from(fd);
                let stat = held
                    .metadata()
                    .map_err(|e| format!("stat {}: {e}", pin.base.display()))?;
                let fd = OwnedFd::from(held);
                if (stat.dev(), stat.ino()) != (pin.device, pin.inode) {
                    return Err(format!(
                        "{} is no longer the directory pinned for {}: not followed",
                        pin.base.display(),
                        self.root.display()
                    ));
                }
                Ok(Some((fd, pin.rest.as_path())))
            }
        }
    }

    fn shown(&self, relative: &Path) -> PathBuf {
        self.root.join(relative)
    }

    pub(crate) fn open_dir(&self, relative: &Path) -> Result<Option<Directory>, String> {
        plain(relative)?;
        let shown = self.shown(relative);
        let Some((base, rest)) = self.base()? else {
            return Ok(None);
        };
        let path = rest.join(relative);
        if path.as_os_str().is_empty() {
            return Ok(Some(Directory { fd: base, shown }));
        }
        match open_below(
            &base,
            &path,
            OFlags::RDONLY | OFlags::DIRECTORY,
            Mode::empty(),
        ) {
            Ok(fd) => Ok(Some(Directory { fd, shown })),
            Err(Errno::NOENT) => Ok(None),
            Err(e) => Err(refusal(&shown, "open", e)),
        }
    }

    pub(crate) fn make_dir(&self, relative: &Path) -> Result<Directory, String> {
        plain(relative)?;
        let shown = self.shown(relative);
        let (mut dir, rest) = if let Some((b, r)) = self.base()? {
            (b, r.to_path_buf())
        } else {
            std::fs::create_dir_all(&self.root)
                .map_err(|e| format!("create {}: {e}", self.root.display()))?;
            self.base()?
                .map(|(b, r)| (b, r.to_path_buf()))
                .ok_or_else(|| format!("{} is gone", self.root.display()))?
        };
        let flags = OFlags::RDONLY | OFlags::DIRECTORY;
        for component in rest.join(relative).components() {
            let name = Path::new(component.as_os_str());
            dir = match open_below(&dir, name, flags, Mode::empty()) {
                Ok(fd) => fd,
                Err(Errno::NOENT) => {
                    match rustix::fs::mkdirat(&dir, name, Mode::from(0o777)) {
                        Ok(()) | Err(Errno::EXIST) => {}
                        Err(e) => return Err(refusal(&shown, "create", e)),
                    }
                    let made = open_below(&dir, name, flags, Mode::empty())
                        .map_err(|e| refusal(&shown, "open", e))?;
                    rustix::fs::fsync(&dir).map_err(|e| refusal(&shown, "sync", e))?;
                    made
                }
                Err(e) => return Err(refusal(&shown, "open", e)),
            };
        }
        Ok(Directory { fd: dir, shown })
    }

    pub(crate) fn open_read(&self, relative: &Path) -> Result<Option<File>, String> {
        plain(relative)?;
        let shown = self.shown(relative);
        let Some((base, rest)) = self.base()? else {
            return Ok(None);
        };
        match open_below(
            &base,
            &rest.join(relative),
            OFlags::RDONLY | OFlags::NONBLOCK,
            Mode::empty(),
        ) {
            Ok(fd) => {
                let file = File::from(fd);
                one_link(&file, &shown)?;
                Ok(Some(file))
            }
            Err(Errno::NOENT) => Ok(None),
            Err(e) => Err(refusal(&shown, "open", e)),
        }
    }

    pub(crate) fn read(&self, relative: &Path) -> Result<Option<Vec<u8>>, String> {
        let Some(mut file) = self.open_read(relative)? else {
            return Ok(None);
        };
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)
            .map_err(|e| format!("read {}: {e}", self.shown(relative).display()))?;
        Ok(Some(bytes))
    }

    pub(crate) fn open_append(
        dir: &Directory,
        name: &str,
        create: bool,
    ) -> Result<Option<(File, bool)>, String> {
        let shown = dir.shown.join(name);
        let flags = OFlags::WRONLY | OFlags::APPEND | OFlags::NONBLOCK;
        let opened = match open_below(&dir.fd, Path::new(name), flags, Mode::empty()) {
            Ok(fd) => Some((fd, false)),
            Err(Errno::NOENT) if create => Some((
                open_below(
                    &dir.fd,
                    Path::new(name),
                    flags | OFlags::CREATE | OFlags::EXCL,
                    Mode::from(0o666),
                )
                .map_err(|e| refusal(&shown, "create", e))?,
                true,
            )),
            Err(Errno::NOENT) => None,
            Err(e) => return Err(refusal(&shown, "open", e)),
        };
        let Some((fd, made)) = opened else {
            return Ok(None);
        };
        let file = File::from(fd);
        one_link(&file, &shown)?;
        Ok(Some((file, made)))
    }

    pub(crate) fn list(&self, relative: &Path) -> Result<Vec<(String, bool)>, String> {
        let Some(dir) = self.open_dir(relative)? else {
            return Ok(Vec::new());
        };
        let mut names = Vec::new();
        let mut entries =
            rustix::fs::Dir::read_from(&dir.fd).map_err(|e| refusal(&dir.shown, "list", e))?;
        while let Some(entry) = entries.read() {
            let entry = entry.map_err(|e| refusal(&dir.shown, "list", e))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if name == "." || name == ".." {
                continue;
            }
            let is_dir = match entry.file_type() {
                rustix::fs::FileType::Directory => true,
                rustix::fs::FileType::Unknown => {
                    rustix::fs::statat(&dir.fd, name.as_str(), AtFlags::SYMLINK_NOFOLLOW).is_ok_and(
                        |s| {
                            rustix::fs::FileType::from_raw_mode(s.st_mode)
                                == rustix::fs::FileType::Directory
                        },
                    )
                }
                _ => false,
            };
            names.push((name, is_dir));
        }
        Ok(names)
    }

    fn temporary(
        dir: &Directory,
        name: &str,
        what: &str,
        bytes: &[u8],
        mode: Option<u32>,
        durable: bool,
    ) -> Result<String, String> {
        let temp = format!(".{name}.{}.{what}", std::process::id());
        let shown = dir.shown.join(&temp);
        match rustix::fs::unlinkat(&dir.fd, temp.as_str(), AtFlags::empty()) {
            Ok(()) | Err(Errno::NOENT) => {}
            Err(e) => return Err(refusal(&shown, "remove", e)),
        }
        let fd = open_below(
            &dir.fd,
            Path::new(&temp),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL,
            mode.map_or(Mode::from(0o666), |m| {
                rustix::fs::RawMode::try_from(m).map_or(Mode::empty(), Mode::from_bits_truncate)
            }),
        )
        .map_err(|e| refusal(&shown, "create", e))?;
        let mut file = File::from(fd);
        let written = file
            .write_all(bytes)
            .and_then(|()| match mode {
                Some(m) => file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(m)),
                None => Ok(()),
            })
            .and_then(|()| if durable { file.sync_all() } else { Ok(()) });
        if let Err(e) = written {
            let _ = rustix::fs::unlinkat(&dir.fd, temp.as_str(), AtFlags::empty());
            return Err(format!("write {}: {e}", shown.display()));
        }
        Ok(temp)
    }

    fn rename_temp(
        dir: &Directory,
        temp: &str,
        name: &str,
        shown: &Path,
        what: &str,
        durable: bool,
    ) -> Result<(), String> {
        if let Err(e) = rustix::fs::renameat(&dir.fd, temp, &dir.fd, name) {
            let _ = rustix::fs::unlinkat(&dir.fd, temp, AtFlags::empty());
            return Err(refusal(shown, what, e));
        }
        if durable {
            dir.sync()?;
        }
        Ok(())
    }

    pub(crate) fn replace_whole(
        dir: &Directory,
        name: &str,
        bytes: &[u8],
        durable: bool,
    ) -> Result<(), String> {
        let temp = Self::temporary(dir, name, "tmp", bytes, None, durable)?;
        Self::rename_temp(dir, &temp, name, &dir.shown.join(name), "rename", durable)
    }

    pub(crate) fn write_new(&self, relative: &Path, bytes: &[u8]) -> Result<bool, String> {
        let (parent, name) = split(relative)?;
        let dir = self.make_dir(parent)?;
        let temp = Self::temporary(&dir, &name, "spawn-write", bytes, None, true)?;
        let linked = rustix::fs::linkat(
            &dir.fd,
            temp.as_str(),
            &dir.fd,
            name.as_str(),
            AtFlags::empty(),
        );
        let _ = rustix::fs::unlinkat(&dir.fd, temp.as_str(), AtFlags::empty());
        match linked {
            Ok(()) => {
                dir.sync()?;
                Ok(true)
            }
            Err(Errno::EXIST) => Ok(false),
            Err(e) => Err(refusal(&self.shown(relative), "write", e)),
        }
    }

    pub(crate) fn replace_grown(
        &self,
        relative: &Path,
        bytes: &[u8],
        current: &[u8],
    ) -> Result<bool, String> {
        let shown = self.shown(relative);
        if bytes.len() < current.len() {
            return Err(format!(
                "replacing {} would shorten it: {} bytes for {}",
                shown.display(),
                bytes.len(),
                current.len()
            ));
        }
        let (parent, name) = split(relative)?;
        let (Some(dir), Some(mut file)) = (self.open_dir(parent)?, self.open_read(relative)?)
        else {
            return Ok(false);
        };
        let mode = file
            .metadata()
            .map_err(|e| format!("stat {}: {e}", shown.display()))?
            .mode()
            & 0o7777;
        let mut held = Vec::new();
        file.read_to_end(&mut held)
            .map_err(|e| format!("read {}: {e}", shown.display()))?;
        if held != current {
            return Ok(false);
        }
        let temp = Self::temporary(&dir, &name, "spawn-replace", bytes, Some(mode), true)?;
        Self::rename_temp(&dir, &temp, &name, &shown, "replace", true)?;
        Ok(true)
    }
}

fn split(relative: &Path) -> Result<(&Path, String), String> {
    plain(relative)?;
    match (relative.parent(), relative.file_name()) {
        (Some(p), Some(n)) => Ok((p, n.to_string_lossy().into_owned())),
        _ => Err(format!("{} names no file", relative.display())),
    }
}
