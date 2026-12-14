//! `BwrapView` construction, mask resolution, overlap refusal, per-engine data plans, and argv generation.

use std::ffi::OsString;
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use spawn_core::port::{EngineView, ViewedLaunch};

use super::config::{
    AgyBrain, AgyDataDir, AgyWorkerHome, ENGINE_HOMES, HOME_DIRECTORIES, HOME_FILES, HomeIsolation,
    HostInheritMode, TMP_FALLBACK, ViewConfig, ViewEngine, validate_config_for,
};
use super::inherit::{find_program, is_executable};
use super::sandbox_wire::{PinnedMount, WireMount, emit_mount_args_os, verify_pinned_mounts_list};

const CHECK_LIMIT: Duration = Duration::from_secs(10);

/// One mask of a plan, by the path it resolved to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mask {
    /// A directory, hidden by an empty tmpfs.
    Directory(PathBuf),
    /// A regular file, hidden by the private empty file.
    File(PathBuf),
}

/// What one launch's view is: its `bwrap` words and what it skipped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// `bwrap` and its arguments, up to and including `--`.
    pub words: Vec<String>,
    /// The masks, in order.
    pub masks: Vec<Mask>,
    pinned_mounts: Vec<PinnedMount>,
    /// The `TMPDIR` the engine gets.
    pub tmpdir: PathBuf,
    /// Each target not masked, and why.
    pub skipped: Vec<(PathBuf, String)>,
}

/// OsString-native form of a [`Plan`], preserving non-UTF-8 paths byte-for-byte.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativePlan {
    /// `bwrap` and its arguments as native OsStrings, up to and including `--`.
    pub argv: Vec<OsString>,
    /// The masks, in order.
    pub masks: Vec<Mask>,
    pinned_mounts: Vec<PinnedMount>,
    /// The `TMPDIR` the engine gets.
    pub tmpdir: PathBuf,
    /// Each target not masked, and why.
    pub skipped: Vec<(PathBuf, String)>,
}

/// The `bwrap` view (see the module's documentation).
#[derive(Debug, Clone)]
pub struct BwrapView {
    program: PathBuf,
    pub(super) config: ViewConfig,
}

pub(super) struct BindContext<'a> {
    pub(super) workspace_src: &'a Path,
    pub(super) workspace_dest: &'a Path,
    pub(super) private: &'a Path,
    pub(super) masked: &'a [&'a PathBuf],
}

struct PlannedBinds<'a> {
    home: &'a Path,
    workspace_src: &'a Path,
    workspace_dest: &'a Path,
    engine_home: &'a Path,
    tmpdir: &'a Path,
    worker_runtime: &'a Path,
    data_plan: Option<&'a EngineDataPlan>,
    mask_claude_cc_socks: bool,
    extra_binds: &'a [(PathBuf, bool)],
    engine_ro_binaries: &'a [(PathBuf, PathBuf)],
    host_inherit_binds: &'a [(PathBuf, PathBuf)],
}

enum EngineDataPlan {
    Agy {
        home: AgyWorkerHome,
        worker_home: PathBuf,
        worker_tmp: PathBuf,
        overlays: Vec<(PathBuf, &'static str)>,
        shared_brain: Option<PathBuf>,
    },
    Claude {
        worker_home: PathBuf,
        worker_tmp: PathBuf,
        host_projects: PathBuf,
        claude_json: PathBuf,
        ro_overlays: Vec<(PathBuf, &'static str)>,
    },
    Codex {
        worker_home: PathBuf,
        worker_tmp: PathBuf,
        host_sessions: PathBuf,
        ro_overlays: Vec<(PathBuf, &'static str)>,
    },
}

impl EngineDataPlan {
    fn worker_tmp(&self) -> Option<&Path> {
        match self {
            Self::Agy {
                home: AgyWorkerHome::PerWorker,
                worker_tmp,
                ..
            }
            | Self::Claude { worker_tmp, .. }
            | Self::Codex { worker_tmp, .. } => Some(worker_tmp),
            Self::Agy {
                home: AgyWorkerHome::Host,
                ..
            } => None,
        }
    }
}

enum Resolved {
    Directory(PathBuf),
    File(PathBuf),
}

pub(super) fn paths_overlap(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

pub(super) fn validate_abs_clean(path: &Path, what: &str) -> Result<(), String> {
    use std::path::Component;
    if !path.is_absolute() {
        return Err(format!("{what} {} is not absolute", path.display()));
    }
    if path == Path::new("/") {
        return Err(format!("{what} cannot be /"));
    }
    if path
        .components()
        .any(|p| matches!(p, Component::CurDir | Component::ParentDir))
    {
        return Err(format!(
            "{what} {} cannot contain `.` or `..`",
            path.display()
        ));
    }
    Ok(())
}

pub(super) fn prospective_canonical(path: &Path) -> Result<PathBuf, String> {
    if !path.is_absolute() {
        return Err("not absolute".to_string());
    }
    if path
        .components()
        .any(|p| p == std::path::Component::ParentDir)
    {
        return Err("holds `..`".to_string());
    }
    let mut existing = path.to_path_buf();
    let mut rest = Vec::new();
    while std::fs::symlink_metadata(&existing).is_err() {
        let Some(name) = existing.file_name().map(std::ffi::OsStr::to_os_string) else {
            return Err("no part of it exists".to_string());
        };
        rest.push(name);
        existing.pop();
    }
    let mut resolved = std::fs::canonicalize(&existing).map_err(|e| e.to_string())?;
    for name in rest.into_iter().rev() {
        resolved.push(name);
    }
    Ok(resolved)
}

fn resolve_target(target: &Path) -> Result<Resolved, String> {
    let path = std::fs::canonicalize(target).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            "missing".to_string()
        } else {
            e.to_string()
        }
    })?;
    let meta = std::fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
    if meta.is_dir() {
        Ok(Resolved::Directory(path))
    } else if meta.is_file() {
        Ok(Resolved::File(path))
    } else {
        Err(format!(
            "neither a directory nor a regular file ({})",
            path.display()
        ))
    }
}

pub(super) fn canonical_directory(path: &Path, what: &str) -> Result<PathBuf, String> {
    if !path.is_absolute() {
        return Err(format!("{what} {} is not absolute", path.display()));
    }
    let canonical =
        std::fs::canonicalize(path).map_err(|e| format!("{what} {}: {e}", path.display()))?;
    canonical
        .is_dir()
        .then_some(canonical)
        .ok_or_else(|| format!("{what} {} is not a directory", path.display()))
}

pub(super) fn ensure_dir_0700(path: &Path, what: &str) -> Result<PathBuf, String> {
    if std::fs::symlink_metadata(path).is_err() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)
            .map_err(|e| format!("create {what} {}: {e}", path.display()))?;
    }
    canonical_directory(path, what)
}

fn write_file_atomic_noclobber(dst: &Path, bytes: &[u8], mode: u32) -> Result<(), String> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    if std::fs::symlink_metadata(dst).is_ok() {
        return Ok(());
    }
    let parent = dst
        .parent()
        .ok_or_else(|| format!("{} has no parent directory", dst.display()))?;
    let (tmp_path, mut tmp_file) = loop {
        let candidate = parent.join(format!(
            ".seed-{}-{}.tmp",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&candidate)
        {
            Ok(f) => break (candidate, f),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(format!("create temp seed {}: {e}", candidate.display())),
        }
    };
    let write_res = tmp_file.write_all(bytes);
    drop(tmp_file);
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("write {}: {e}", dst.display()));
    }
    if let Err(e) = std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(mode)) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("chmod {}: {e}", dst.display()));
    }
    let link_res = std::fs::hard_link(&tmp_path, dst);
    let _ = std::fs::remove_file(&tmp_path);
    match link_res {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(format!("publish {}: {e}", dst.display())),
    }
}

fn copy_file_atomic_noclobber(src: &Path, dst: &Path, mode: u32) -> Result<(), String> {
    if std::fs::symlink_metadata(dst).is_ok() {
        return Ok(());
    }
    let bytes = std::fs::read(src).map_err(|e| format!("read {}: {e}", src.display()))?;
    write_file_atomic_noclobber(dst, &bytes, mode)
}

fn ensure_empty_mount_file(path: &Path) -> Result<(), String> {
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Ok(file) => file
            .set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("chmod {}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(format!("create {}: {e}", path.display())),
    }
}

pub(super) fn engine_tmpdir(engine_home: &Path) -> Result<PathBuf, String> {
    let dir = engine_home.join(TMP_FALLBACK);
    match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(format!("create {}: {e}", dir.display())),
    }
    let canonical = std::fs::canonicalize(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    if canonical.is_dir() && canonical.starts_with(engine_home) && canonical != engine_home {
        Ok(canonical)
    } else {
        Err(format!(
            "the engine's TMPDIR {} leaves its home {}",
            dir.display(),
            engine_home.display()
        ))
    }
}

pub(super) fn make_engine_home(wanted: &Path, prospective: &Path) -> Result<PathBuf, String> {
    if std::fs::symlink_metadata(wanted).is_err() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(wanted)
            .map_err(|e| format!("create the engine's home {}: {e}", wanted.display()))?;
    }
    let made = canonical_directory(wanted, "the engine's home")?;
    if made == prospective {
        Ok(made)
    } else {
        Err(format!(
            "the engine's home {} resolves to {}, not {} where it was checked",
            wanted.display(),
            made.display(),
            prospective.display()
        ))
    }
}

pub(super) fn worker_key_for(launch: &ViewedLaunch<'_>, workspace_src: &Path) -> String {
    let raw = launch
        .worker_id
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map_or_else(
            || {
                workspace_src
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("worker")
                    .to_string()
            },
            str::to_string,
        );
    spawn_core::driver::sanitize_worker_key(&raw)
}

fn push_pair(words: &mut Vec<OsString>, flag: &str, src: &Path, dst: &Path) {
    words.extend([
        OsString::from(flag),
        src.as_os_str().to_owned(),
        dst.as_os_str().to_owned(),
    ]);
}

fn push_setenv(words: &mut Vec<OsString>, key: &str, value: &Path) {
    words.extend([
        OsString::from("--setenv"),
        OsString::from(key),
        value.as_os_str().to_owned(),
    ]);
}

fn resolve_canonical_list(paths: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    paths
        .into_iter()
        .filter_map(|p| {
            std::fs::canonicalize(&p)
                .ok()
                .or_else(|| prospective_canonical(&p).ok())
        })
        .collect()
}

fn prune_nested(directories: &[PathBuf], files: &[PathBuf]) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let inside_other =
        |p: &Path, all: &[PathBuf]| all.iter().any(|d| d.as_path() != p && p.starts_with(d));
    let kept: Vec<PathBuf> = directories
        .iter()
        .filter(|d| !inside_other(d, directories))
        .cloned()
        .collect();
    let files = files
        .iter()
        .filter(|f| !inside_other(f, &kept))
        .cloned()
        .collect();
    (kept, files)
}

fn emit_root_mirror_for_target(words: &mut Vec<OsString>, target: &Path) -> Result<(), String> {
    let parts: Vec<OsString> = target
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(n) => Some(n.to_os_string()),
            _ => None,
        })
        .collect();
    let refs: Vec<&std::ffi::OsStr> = parts.iter().map(OsString::as_os_str).collect();
    let mut mounts = Vec::new();
    mirror_dir_for_target(&mut mounts, Path::new("/"), &refs)?;
    emit_mount_args_os(&mounts, words).map_err(|e| e.to_string())?;
    Ok(())
}

fn mirror_dir_for_target(
    mounts: &mut Vec<WireMount>,
    dir: &Path,
    remaining: &[&std::ffi::OsStr],
) -> Result<(), String> {
    if remaining.is_empty() {
        mounts.push(WireMount::Dir {
            dst: dir.to_path_buf(),
        });
        return Ok(());
    }
    let is_root = dir == Path::new("/");
    if !is_root {
        mounts.push(WireMount::Dir {
            dst: dir.to_path_buf(),
        });
    }
    mounts.push(WireMount::Tmpfs {
        dst: dir.to_path_buf(),
        size_bytes: None,
    });
    let mut entries: Vec<(OsString, PathBuf)> = std::fs::read_dir(dir)
        .map_err(|e| format!("read {}: {e}", dir.display()))?
        .filter_map(Result::ok)
        .map(|e| (e.file_name(), e.path()))
        .collect();
    entries.sort_by(|(a, _), (b, _)| a.cmp(b));
    let head = remaining[0];
    for (name, path) in entries {
        if name.as_os_str() == head || (is_root && (name == "dev" || name == "proc")) {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            if let Ok(target) = std::fs::read_link(&path) {
                mounts.push(WireMount::Symlink { target, link: path });
            }
        } else {
            mounts.push(WireMount::RoBindTry {
                src: path.clone(),
                dst: path,
            });
        }
    }
    let next = dir.join(head);
    if is_root {
        mounts.push(WireMount::Dir {
            dst: PathBuf::from("/dev"),
        });
        mounts.push(WireMount::Dir {
            dst: PathBuf::from("/proc"),
        });
    }
    if remaining.len() == 1 {
        mounts.push(WireMount::Dir { dst: next });
    } else if std::fs::symlink_metadata(&next).is_ok_and(|m| m.is_dir()) {
        mirror_dir_for_target(mounts, &next, &remaining[1..])?;
    } else {
        let mut cur = dir.to_path_buf();
        for comp in remaining {
            cur.push(comp);
            mounts.push(WireMount::Dir { dst: cur.clone() });
        }
    }
    mounts.push(WireMount::RemountRo {
        dst: dir.to_path_buf(),
    });
    Ok(())
}

impl BwrapView {
    /// Construct a `bwrap` view after checking it can run `/bin/true` inside namespaces.
    pub fn new(program: &str, config: ViewConfig) -> Result<Self, String> {
        let program = find_program(program, config.path_env.as_deref())
            .ok_or_else(|| format!("{program} is not installed (not found on PATH)"))?;
        let view = Self { program, config };
        validate_config_for(&view.config)?;
        let private = view.private_dir()?;
        view.check(&private)?;
        Ok(view)
    }

    /// The program the view runs, as found.
    pub fn program(&self) -> &Path {
        &self.program
    }

    /// What the view is configured with.
    pub fn config(&self) -> &ViewConfig {
        &self.config
    }

    fn check(&self, probe: &Path) -> Result<(), String> {
        let mut child = Command::new(&self.program)
            .args(["--ro-bind", "/", "/", "--dev", "/dev", "--proc", "/proc"])
            .args(["--die-with-parent", "--unshare-pid", "--tmpfs", "/tmp"])
            .arg("--bind")
            .arg(probe)
            .arg(probe)
            .args(["--", "/bin/true"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("{}: {e}", self.program.display()))?;
        let deadline = Instant::now() + CHECK_LIMIT;
        loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => return Ok(()),
                Ok(Some(status)) => {
                    let mut said = String::new();
                    if let Some(mut stderr) = child.stderr.take() {
                        let _ = std::io::Read::read_to_string(&mut stderr, &mut said);
                    }
                    return Err(format!(
                        "{} does not work on this host ({status}): {}",
                        self.program.display(),
                        said.lines().next().unwrap_or("no message")
                    ));
                }
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Ok(None) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "{} did not finish its check within {} s",
                        self.program.display(),
                        CHECK_LIMIT.as_secs()
                    ));
                }
                Err(e) => return Err(format!("{}: {e}", self.program.display())),
            }
        }
    }

    fn private_dir(&self) -> Result<PathBuf, String> {
        let dir = &self.config.private_dir;
        match std::fs::DirBuilder::new().mode(0o700).create(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(format!("create {}: {e}", dir.display())),
        }
        if !crate::process::private_to_us(dir) {
            return Err(format!(
                "{} is not a directory only this user may enter",
                dir.display()
            ));
        }
        std::fs::canonicalize(dir).map_err(|e| format!("{}: {e}", dir.display()))
    }

    fn empty_file(&self) -> Result<PathBuf, String> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = self.private_dir()?;
        let file = dir.join("empty");
        let sound = |p: &Path| {
            std::fs::symlink_metadata(p).is_ok_and(|m| {
                m.is_file()
                    && m.len() == 0
                    && m.mode() & 0o7777 == 0o444
                    && m.uid() == crate::current_uid()
            })
        };
        if sound(&file) {
            return Ok(file);
        }
        let partial = dir.join(format!(
            "empty.{}.{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let partial_file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o444)
            .open(&partial)
            .map_err(|e| format!("create {}: {e}", partial.display()))?;
        if let Err(e) = partial_file.set_permissions(std::fs::Permissions::from_mode(0o444)) {
            drop(partial_file);
            let _ = std::fs::remove_file(&partial);
            return Err(format!("chmod {}: {e}", partial.display()));
        }
        drop(partial_file);
        if let Err(e) = std::fs::rename(&partial, &file) {
            let _ = std::fs::remove_file(&partial);
            return Err(format!("rename to {}: {e}", file.display()));
        }
        sound(&file).then_some(file).ok_or_else(|| {
            format!(
                "{} is not a private empty 0444 file",
                dir.join("empty").display()
            )
        })
    }

    fn targets_for(
        &self,
        engine: Option<ViewEngine>,
    ) -> (Vec<PathBuf>, Vec<PathBuf>, Vec<(PathBuf, String)>) {
        let home =
            std::fs::canonicalize(&self.config.home).unwrap_or_else(|_| self.config.home.clone());
        let mut skipped = Vec::new();
        let mut directories = Vec::new();
        let mut files = Vec::new();
        if self.config.home_isolation == HomeIsolation::Whitelist {
            match resolve_target(&self.config.home) {
                Ok(Resolved::Directory(p)) if p != Path::new("/") => directories.push(p),
                Ok(Resolved::Directory(_)) => {
                    skipped.push((
                        self.config.home.clone(),
                        "holds the user's home".to_string(),
                    ));
                }
                Ok(Resolved::File(p)) => {
                    skipped.push((
                        self.config.home.clone(),
                        format!("is a file ({})", p.display()),
                    ));
                }
                Err(why) => skipped.push((self.config.home.clone(), why)),
            }
        }
        for target in self
            .config
            .directory_targets()
            .into_iter()
            .chain(self.config.file_targets())
        {
            match resolve_target(&target) {
                Ok(Resolved::Directory(p))
                    if home.starts_with(&p)
                        && (self.config.home_isolation == HomeIsolation::Blacklist
                            || p != home) =>
                {
                    skipped.push((target, "holds the user's home".to_string()));
                }
                Ok(Resolved::Directory(p)) => {
                    if !directories.contains(&p) {
                        directories.push(p);
                    }
                }
                Ok(Resolved::File(p)) => {
                    if !files.contains(&p) {
                        files.push(p);
                    }
                }
                Err(why)
                    if self.config.home_isolation == HomeIsolation::Whitelist
                        && why == "missing"
                        && prospective_canonical(&target).is_ok_and(|p| p.starts_with(&home)) => {}
                Err(why) => skipped.push((target, why)),
            }
        }
        if self.config.inherit_host == HostInheritMode::Auto
            && self.config.home_isolation == HomeIsolation::Blacklist
            && engine != Some(ViewEngine::Claude)
        {
            for rel in [".cargo/credentials", ".cargo/credentials.toml"] {
                if let Ok(Resolved::File(p)) = resolve_target(&self.config.home.join(rel))
                    && !files.contains(&p)
                {
                    files.push(p);
                }
            }
        }
        (directories, files, skipped)
    }

    fn allowed_self_homes_for(&self, engine: Option<ViewEngine>) -> Vec<PathBuf> {
        match engine {
            Some(ViewEngine::Claude) => resolve_canonical_list(self.config.claude_config_targets()),
            Some(ViewEngine::Codex) => resolve_canonical_list(self.config.below_home(".codex")),
            Some(ViewEngine::Agy) | None => Vec::new(),
        }
    }

    fn omit_self_engine_mask(
        &self,
        engine: Option<ViewEngine>,
        engine_home: &Path,
        directories: &mut Vec<PathBuf>,
    ) {
        if self.config.home_isolation == HomeIsolation::Blacklist
            && let Some(e) = engine
            && self.config.engines.data_dir(e).is_none()
            && self
                .allowed_self_homes_for(Some(e))
                .iter()
                .any(|d| d == engine_home)
        {
            directories.retain(|d| d != engine_home);
        }
    }

    pub(super) fn canonical_engine_homes_for(&self, engine: Option<ViewEngine>) -> Vec<PathBuf> {
        let mut homes =
            resolve_canonical_list(ENGINE_HOMES.iter().flat_map(|d| self.config.below_home(d)));
        if engine == Some(ViewEngine::Claude) {
            homes.extend(resolve_canonical_list(self.config.claude_config_targets()));
        }
        homes
    }

    pub(super) fn forbidden_home_targets_for(&self, engine: Option<ViewEngine>) -> Vec<PathBuf> {
        let is_claude = engine == Some(ViewEngine::Claude);
        let mut paths = Vec::new();
        for dir in HOME_DIRECTORIES.iter().copied().filter(|d| {
            !(ENGINE_HOMES.contains(d)
                || (is_claude && (*d == ".claude" || *d == ".local/state/spawn/claude-config")))
        }) {
            paths.extend(self.config.below_home(dir));
        }
        paths.extend(self.config.below_home(".config/herdr"));
        paths.extend(self.config.below_home(".config/herdr-core"));
        paths.push(self.config.home.join(".local/state/herdr-core"));
        if let Some(state) = &self.config.xdg_state_home {
            paths.push(state.join("herdr-core"));
            paths.push(state.join("cc-socks"));
            if !is_claude {
                paths.push(state.join("spawn/claude-config"));
            }
        }
        paths.extend(HOME_FILES.iter().map(|f| self.config.home.join(f)));
        paths.extend(self.config.loop_dirs.iter().cloned());
        resolve_canonical_list(paths)
    }

    fn refuse_binds_for(
        &self,
        engine: Option<ViewEngine>,
        ctx: &BindContext<'_>,
        engine_home: &Path,
    ) -> Result<(), String> {
        let home =
            std::fs::canonicalize(&self.config.home).unwrap_or_else(|_| self.config.home.clone());
        let whitelist = self.config.home_isolation == HomeIsolation::Whitelist;
        if paths_overlap(ctx.workspace_src, ctx.private)
            || paths_overlap(ctx.workspace_dest, ctx.private)
        {
            return Err(format!(
                "the workspace {} overlaps the view's private directory {}",
                ctx.workspace_src.display(),
                ctx.private.display()
            ));
        }
        if let Some(target) = ctx.masked.iter().find(|t| {
            t.starts_with(ctx.workspace_src)
                || paths_overlap(ctx.workspace_dest, t)
                || (ctx.workspace_src.starts_with(t)
                    && (***t != home || self.config.canonical_workspace.is_none()))
        }) {
            return Err(format!(
                "the workspace {} overlaps {}, which the view masks",
                ctx.workspace_src.display(),
                target.display()
            ));
        }
        if self.config.canonical_workspace.is_none()
            && whitelist
            && paths_overlap(ctx.workspace_src, &home)
        {
            return Err(format!(
                "the workspace {} overlaps $HOME {}, which the view masks",
                ctx.workspace_src.display(),
                home.display()
            ));
        }
        if engine_home == Path::new("/") || home.starts_with(engine_home) {
            return Err(format!(
                "the engine's home {} holds the user's home",
                engine_home.display()
            ));
        }
        if paths_overlap(engine_home, ctx.private) {
            return Err(format!(
                "the engine's home {} overlaps the view's private directory {}",
                engine_home.display(),
                ctx.private.display()
            ));
        }
        let engine_homes = self.canonical_engine_homes_for(engine);
        let allowed_self = self.allowed_self_homes_for(engine);
        let overlap_err = |bad: &Path| {
            Err(format!(
                "the engine's home {} overlaps {}, which the view masks",
                engine_home.display(),
                bad.display()
            ))
        };
        if let Some(c) = engine_homes
            .iter()
            .find(|d| d.starts_with(engine_home) && !allowed_self.iter().any(|s| s == *d))
        {
            return overlap_err(c);
        }
        if (whitelist || matches!(engine, Some(ViewEngine::Claude | ViewEngine::Codex)))
            && let Some(bad) = self
                .forbidden_home_targets_for(engine)
                .into_iter()
                .find(|f| paths_overlap(engine_home, f))
        {
            return overlap_err(&bad);
        }
        if let Some(target) = ctx.masked.iter().find(|t| {
            let tp = t.as_path();
            if tp == engine_home && allowed_self.iter().any(|d| d == tp) {
                return false;
            }
            t.starts_with(engine_home)
                || (engine_home.starts_with(t)
                    && !engine_homes.iter().any(|d| d == **t)
                    && !(whitelist && tp == home.as_path()))
        }) {
            return overlap_err(target);
        }
        Ok(())
    }

    pub(super) fn refuse_extra_target(
        path: &Path,
        what: &str,
        ctx: &BindContext<'_>,
        home: &Path,
    ) -> Result<(), String> {
        if paths_overlap(path, ctx.private) {
            return Err(format!(
                "{what} {} overlaps the view's private directory {}",
                path.display(),
                ctx.private.display()
            ));
        }
        if let Some(target) = ctx.masked.iter().find(|t| paths_overlap(path, t)) {
            return Err(format!(
                "{what} {} overlaps {}, which the view masks",
                path.display(),
                target.display()
            ));
        }
        if paths_overlap(path, home) {
            return Err(format!(
                "{what} {} lies in or holds the user's home {}",
                path.display(),
                home.display()
            ));
        }
        if paths_overlap(path, ctx.workspace_dest) {
            return Err(format!(
                "{what} {} overlaps workspace mount {}",
                path.display(),
                ctx.workspace_dest.display()
            ));
        }
        Ok(())
    }

    fn prepare_worker_dirs(
        root: &Path,
        label: &str,
        launch: &ViewedLaunch<'_>,
        ctx: &BindContext<'_>,
        home: &Path,
    ) -> Result<(PathBuf, PathBuf, PathBuf, PathBuf), String> {
        let canonical_root = ensure_dir_0700(root, label)?;
        let workers_dir = ensure_dir_0700(&canonical_root.join("workers"), "workers dir")?;
        let worker_base = ensure_dir_0700(
            &workers_dir.join(worker_key_for(launch, ctx.workspace_src)),
            "worker dir",
        )?;
        let worker_home = ensure_dir_0700(&worker_base.join("home"), "worker home")?;
        let worker_tmp = ensure_dir_0700(&worker_base.join("tmp"), "worker tmp")?;
        Self::refuse_extra_target(&worker_home, "worker home", ctx, home)?;
        Self::refuse_extra_target(&worker_tmp, "worker tmp", ctx, home)?;
        Ok((canonical_root, worker_base, worker_home, worker_tmp))
    }

    fn collect_ro_file_overlays(
        host_engine_home: &Path,
        worker_home: &Path,
        rels: &[&'static str],
    ) -> Result<Vec<(PathBuf, &'static str)>, String> {
        let mut out = Vec::new();
        for &rel in rels {
            let src = host_engine_home.join(rel);
            if std::fs::metadata(&src).is_ok_and(|m| m.is_file()) {
                let canon =
                    std::fs::canonicalize(&src).map_err(|e| format!("{}: {e}", src.display()))?;
                ensure_empty_mount_file(&worker_home.join(rel))?;
                out.push((canon, rel));
            }
        }
        Ok(out)
    }

    fn prepare_agy_data(
        data: &AgyDataDir,
        launch: &ViewedLaunch<'_>,
        host_engine_home: &Path,
        ctx: &BindContext<'_>,
        home: &Path,
    ) -> Result<EngineDataPlan, String> {
        let (canonical_root, _, worker_home, worker_tmp) =
            Self::prepare_worker_dirs(&data.root, "SPAWN_AGY_DATA_DIR", launch, ctx, home)?;
        ensure_dir_0700(&worker_home.join("brain"), "worker brain")?;
        let mut overlays = Vec::new();
        if data.home == AgyWorkerHome::PerWorker {
            for rel in [
                "installation_id",
                "jetski_state.pbtxt",
                "settings.json",
                "cache/onboarding.json",
            ] {
                let (src, dst) = (host_engine_home.join(rel), worker_home.join(rel));
                if std::fs::metadata(&src).is_ok_and(|m| m.is_file()) {
                    if let Some(p) = dst.parent()
                        && p != worker_home
                    {
                        ensure_dir_0700(p, "worker cache dir")?;
                    }
                    copy_file_atomic_noclobber(&src, &dst, 0o600)?;
                }
            }
            let worker_bin = ensure_dir_0700(&worker_home.join("bin"), "worker bin")?;
            if let Ok(entries) = std::fs::read_dir(host_engine_home.join("bin")) {
                for entry in entries.flatten() {
                    let src = entry.path();
                    if let Ok(meta) = std::fs::symlink_metadata(&src)
                        && meta.file_type().is_file()
                    {
                        let mode = (meta.permissions().mode() & 0o700) | 0o600;
                        copy_file_atomic_noclobber(
                            &src,
                            &worker_bin.join(entry.file_name()),
                            mode,
                        )?;
                    }
                }
            }
            ensure_dir_0700(&worker_home.join("xdg-cache"), "worker xdg-cache")?;
            let builtin = host_engine_home.join("builtin");
            if std::fs::metadata(&builtin).is_ok_and(|m| m.is_dir()) {
                overlays.push((
                    std::fs::canonicalize(&builtin)
                        .map_err(|e| format!("{}: {e}", builtin.display()))?,
                    "builtin",
                ));
            }
            overlays.extend(Self::collect_ro_file_overlays(
                host_engine_home,
                &worker_home,
                &["antigravity-oauth-token"],
            )?);
        }
        let shared_brain = match data.brain {
            AgyBrain::PerWorker => None,
            AgyBrain::Shared => {
                let shared = ensure_dir_0700(&canonical_root.join("brain"), "shared brain")?;
                Self::refuse_extra_target(&shared, "shared brain", ctx, home)?;
                Some(shared)
            }
        };
        Ok(EngineDataPlan::Agy {
            home: data.home,
            worker_home,
            worker_tmp,
            overlays,
            shared_brain,
        })
    }

    fn prepare_claude_data(
        root: &Path,
        launch: &ViewedLaunch<'_>,
        engine_home: &Path,
        ctx: &BindContext<'_>,
        home: &Path,
    ) -> Result<EngineDataPlan, String> {
        let (_, worker_base, worker_home, worker_tmp) =
            Self::prepare_worker_dirs(root, "SPAWN_CLAUDE_DATA_DIR", launch, ctx, home)?;
        for sub in [
            "todos",
            "tasks",
            "plans",
            "session-env",
            "debug",
            "telemetry",
            "shell-snapshots",
            "file-history",
            "paste-cache",
            "statsig",
            "cache",
            "backups",
            "sessions",
            "projects",
            "cc-socks",
            "run",
        ] {
            ensure_dir_0700(&worker_home.join(sub), "claude worker subdir")?;
        }
        let host_projects = ensure_dir_0700(&engine_home.join("projects"), "claude host projects")?;
        let claude_json = worker_base.join("claude.json");
        write_file_atomic_noclobber(
            &claude_json,
            b"{\"hasCompletedOnboarding\":true,\"theme\":\"dark\"}\n",
            0o600,
        )?;
        ensure_empty_mount_file(&worker_home.join(".claude.json"))?;
        let mut ro_overlays = Self::collect_ro_file_overlays(
            engine_home,
            &worker_home,
            &["settings.json", "settings.local.json", ".credentials.json"],
        )?;
        let plugins = engine_home.join("plugins");
        if std::fs::metadata(&plugins).is_ok_and(|m| m.is_dir()) {
            let canon = std::fs::canonicalize(&plugins)
                .map_err(|e| format!("{}: {e}", plugins.display()))?;
            ensure_dir_0700(&worker_home.join("plugins"), "claude worker plugins")?;
            ro_overlays.push((canon, "plugins"));
        }
        Ok(EngineDataPlan::Claude {
            worker_home,
            worker_tmp,
            host_projects,
            claude_json,
            ro_overlays,
        })
    }

    fn prepare_data_plan(
        &self,
        engine: Option<ViewEngine>,
        launch: &ViewedLaunch<'_>,
        engine_home: &Path,
        ctx: &BindContext<'_>,
        home: &Path,
    ) -> Result<Option<EngineDataPlan>, String> {
        match engine {
            Some(ViewEngine::Agy) => self
                .config
                .engines
                .agy_data()
                .map(|d| Self::prepare_agy_data(d, launch, engine_home, ctx, home))
                .transpose(),
            Some(ViewEngine::Claude) => self
                .config
                .engines
                .data_dir(ViewEngine::Claude)
                .map(|r| Self::prepare_claude_data(r, launch, engine_home, ctx, home))
                .transpose(),
            Some(ViewEngine::Codex) => self
                .config
                .engines
                .data_dir(ViewEngine::Codex)
                .map(|root| {
                    let (_, _, worker_home, worker_tmp) =
                        Self::prepare_worker_dirs(root, "SPAWN_CODEX_DATA_DIR", launch, ctx, home)?;
                    for sub in ["sessions", "log", "cache", "run"] {
                        ensure_dir_0700(&worker_home.join(sub), "codex worker subdir")?;
                    }
                    let host_sessions =
                        ensure_dir_0700(&engine_home.join("sessions"), "codex host sessions")?;
                    let ro_overlays = Self::collect_ro_file_overlays(
                        engine_home,
                        &worker_home,
                        &[
                            "config.toml",
                            "auth.json",
                            "credentials.json",
                            ".credentials.json",
                        ],
                    )?;
                    Ok(EngineDataPlan::Codex {
                        worker_home,
                        worker_tmp,
                        host_sessions,
                        ro_overlays,
                    })
                })
                .transpose(),
            None => Ok(None),
        }
    }

    fn resolve_engine_home_for_plan(
        &self,
        engine: Option<ViewEngine>,
        wanted: &Path,
        ctx: &BindContext<'_>,
        directories: &[PathBuf],
        isolate_agy_workers: bool,
    ) -> Result<PathBuf, String> {
        let prospective = prospective_canonical(wanted)
            .map_err(|why| format!("the engine's home {}: {why}", wanted.display()))?;
        self.refuse_binds_for(engine, ctx, &prospective)?;
        let covered_by_tmpfs = directories
            .iter()
            .any(|mask| prospective.starts_with(mask) && prospective != *mask);
        if isolate_agy_workers && std::fs::symlink_metadata(wanted).is_ok() {
            let made = canonical_directory(wanted, "the engine's home")?;
            self.refuse_binds_for(engine, ctx, &made)?;
            Ok(made)
        } else if isolate_agy_workers && covered_by_tmpfs {
            Ok(prospective)
        } else {
            let made = make_engine_home(wanted, &prospective)?;
            self.refuse_binds_for(engine, ctx, &made)?;
            Ok(made)
        }
    }

    fn append_root_prefix(&self, words: &mut Vec<OsString>) -> Result<(), String> {
        let mut mounts = Vec::new();
        match &self.config.canonical_workspace {
            Some(target) => match std::fs::symlink_metadata(target) {
                Ok(m) if m.is_dir() => mounts.push(WireMount::RoBind {
                    src: PathBuf::from("/"),
                    dst: PathBuf::from("/"),
                }),
                Ok(_) => {
                    return Err(format!(
                        "canonical workspace {} exists on host and is not a directory",
                        target.display()
                    ));
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    emit_root_mirror_for_target(words, target)?;
                }
                Err(e) => return Err(format!("canonical workspace {}: {e}", target.display())),
            },
            None => mounts.push(WireMount::RoBind {
                src: PathBuf::from("/"),
                dst: PathBuf::from("/"),
            }),
        }
        mounts.extend([WireMount::Dev, WireMount::Proc]);
        emit_mount_args_os(&mounts, words).map_err(|e| e.to_string())?;
        // Never pass --new-session or --unshare-net (breaks Herdr and localhost control plane).
        words.extend([
            OsString::from("--die-with-parent"),
            OsString::from("--unshare-pid"),
        ]);
        Ok(())
    }

    fn emit_mask_words(
        &self,
        directories: &[PathBuf],
        files: &[PathBuf],
        words: &mut Vec<OsString>,
    ) -> Result<(Vec<Mask>, Vec<PinnedMount>), String> {
        let mut masks = Vec::with_capacity(directories.len() + files.len());
        let mut mounts = Vec::with_capacity(directories.len() + files.len());
        for dir in directories {
            mounts.push(WireMount::Tmpfs {
                dst: dir.clone(),
                size_bytes: None,
            });
            masks.push(Mask::Directory(dir.clone()));
        }
        if !files.is_empty() {
            let empty = self.empty_file()?;
            for file in files {
                mounts.push(WireMount::MaskFile {
                    empty_file: empty.clone(),
                    dst: file.clone(),
                });
                masks.push(Mask::File(file.clone()));
            }
        }
        let pins = emit_mount_args_os(&mounts, words).map_err(|e| e.to_string())?;
        Ok((masks, pins))
    }

    fn append_default_engine_binds<'a>(
        words: &mut Vec<OsString>,
        bound: &mut Vec<&'a Path>,
        engine_home: &'a Path,
        tmpdir: &'a Path,
    ) {
        for path in [engine_home, tmpdir] {
            if !bound.iter().any(|done| path.starts_with(done)) {
                bound.push(path);
                push_pair(words, "--bind", path, path);
            }
        }
    }

    fn bind_worker_home(
        words: &mut Vec<OsString>,
        eh: &Path,
        wh: &Path,
        overlays: &[(PathBuf, &'static str)],
        shared: Option<(&Path, &str)>,
    ) {
        push_pair(words, "--bind", wh, eh);
        for (src, rel) in overlays {
            push_pair(words, "--ro-bind", src, &eh.join(rel));
        }
        if let Some((src, rel)) = shared {
            push_pair(words, "--bind", src, &eh.join(rel));
        }
    }

    fn append_engine_data_binds(
        words: &mut Vec<OsString>,
        engine: Option<ViewEngine>,
        binds: &PlannedBinds<'_>,
    ) -> Result<(), String> {
        let eh = binds.engine_home;
        match binds.data_plan {
            Some(EngineDataPlan::Agy {
                home: AgyWorkerHome::PerWorker,
                worker_home,
                overlays,
                shared_brain,
                ..
            }) => {
                Self::bind_worker_home(
                    words,
                    eh,
                    worker_home,
                    overlays,
                    shared_brain.as_deref().map(|s| (s, "brain")),
                );
                push_pair(words, "--bind", binds.tmpdir, binds.tmpdir);
                push_setenv(words, "XDG_CACHE_HOME", &eh.join("xdg-cache"));
            }
            Some(EngineDataPlan::Agy {
                home: AgyWorkerHome::Host,
                worker_home,
                shared_brain,
                ..
            }) => {
                let mut bound = vec![binds.workspace_dest];
                Self::append_default_engine_binds(words, &mut bound, eh, binds.tmpdir);
                let brain = shared_brain
                    .clone()
                    .unwrap_or_else(|| worker_home.join("brain"));
                push_pair(words, "--bind", &brain, &eh.join("brain"));
            }
            Some(EngineDataPlan::Claude {
                worker_home,
                host_projects,
                claude_json,
                ro_overlays,
                ..
            }) => {
                Self::bind_worker_home(
                    words,
                    eh,
                    worker_home,
                    ro_overlays,
                    Some((host_projects, "projects")),
                );
                words.extend([
                    OsString::from("--tmpfs"),
                    eh.join("cc-socks").into_os_string(),
                ]);
                push_pair(
                    words,
                    "--bind",
                    claude_json,
                    &binds.home.join(".claude.json"),
                );
                push_pair(words, "--bind", claude_json, &eh.join(".claude.json"));
                push_pair(words, "--bind", binds.tmpdir, binds.tmpdir);
                push_setenv(words, "CLAUDE_CONFIG_DIR", eh);
            }
            Some(EngineDataPlan::Codex {
                worker_home,
                host_sessions,
                ro_overlays,
                ..
            }) => {
                Self::bind_worker_home(
                    words,
                    eh,
                    worker_home,
                    ro_overlays,
                    Some((host_sessions, "sessions")),
                );
                push_pair(words, "--bind", binds.tmpdir, binds.tmpdir);
                push_setenv(words, "CODEX_HOME", eh);
            }
            None => {
                let mut bound = vec![binds.workspace_dest];
                Self::append_default_engine_binds(words, &mut bound, eh, binds.tmpdir);
                if engine == Some(ViewEngine::Claude) && binds.mask_claude_cc_socks {
                    emit_mount_args_os(
                        &[WireMount::Tmpfs {
                            dst: eh.join("cc-socks"),
                            size_bytes: None,
                        }],
                        words,
                    )
                    .map_err(|e| e.to_string())?;
                }
                if let Some(var) = engine.and_then(ViewEngine::home_env_var) {
                    push_setenv(words, var, eh);
                }
            }
        }
        Ok(())
    }

    fn append_binds_and_env(
        &self,
        words: &mut Vec<OsString>,
        engine: Option<ViewEngine>,
        launch: &ViewedLaunch<'_>,
        binds: &PlannedBinds<'_>,
    ) -> Result<(), String> {
        let mut head: Vec<WireMount> = binds
            .host_inherit_binds
            .iter()
            .map(|(s, d)| WireMount::RoBind {
                src: s.clone(),
                dst: d.clone(),
            })
            .collect();
        head.push(WireMount::RwBind {
            src: binds.workspace_src.to_path_buf(),
            dst: binds.workspace_dest.to_path_buf(),
        });
        emit_mount_args_os(&head, words).map_err(|e| e.to_string())?;
        Self::append_engine_data_binds(words, engine, binds)?;

        let mut tail = Vec::with_capacity(binds.extra_binds.len() + binds.engine_ro_binaries.len());
        for (p, writable) in binds.extra_binds {
            tail.push(if *writable {
                WireMount::RwBind {
                    src: p.clone(),
                    dst: p.clone(),
                }
            } else {
                WireMount::RoBind {
                    src: p.clone(),
                    dst: p.clone(),
                }
            });
        }
        for (src, dst) in binds.engine_ro_binaries {
            tail.push(WireMount::RoBind {
                src: src.clone(),
                dst: dst.clone(),
            });
        }
        emit_mount_args_os(&tail, words).map_err(|e| e.to_string())?;

        push_setenv(words, "TMPDIR", binds.tmpdir);
        push_setenv(words, "XDG_RUNTIME_DIR", binds.worker_runtime);
        for var in engine.map_or(&[][..], ViewEngine::scrubbed_env_vars) {
            words.extend([OsString::from("--unsetenv"), OsString::from(*var)]);
        }
        if let Some(target) = &self.config.canonical_workspace {
            for key in [
                "SPAWN_WORKSPACE",
                "SPAWN_SANDBOX_CANONICAL_WORKSPACE",
                "PWD",
            ] {
                push_setenv(words, key, target);
            }
            if let Some(ef) = launch.exit_file {
                let ef_path = Path::new(ef);
                if let Some(rel) = ef_path
                    .strip_prefix(Path::new(launch.workspace))
                    .ok()
                    .or_else(|| ef_path.strip_prefix(binds.workspace_src).ok())
                    .filter(|r| !r.as_os_str().is_empty())
                {
                    push_setenv(words, "SPAWN_EXIT_FILE", &target.join(rel));
                }
            }
        } else if let Some(ef) = launch.exit_file {
            push_setenv(words, "SPAWN_EXIT_FILE", Path::new(ef));
        }
        words.extend([
            OsString::from("--chdir"),
            binds.workspace_dest.as_os_str().to_owned(),
            OsString::from("--"),
        ]);
        Ok(())
    }

    /// OsString-native view plan for one launch, preserving non-UTF-8 paths byte-for-byte.
    pub fn plan_native(&self, launch: &ViewedLaunch<'_>) -> Result<NativePlan, String> {
        validate_config_for(&self.config)?;
        let engine = ViewEngine::parse(launch.engine);
        let workspace = canonical_directory(Path::new(launch.workspace), "the workspace")?;
        let workspace_dest = self
            .config
            .canonical_workspace
            .as_deref()
            .unwrap_or(&workspace);
        let home =
            std::fs::canonicalize(&self.config.home).unwrap_or_else(|_| self.config.home.clone());
        let private = self.private_dir()?;
        let (all_dirs, all_files, mut skipped) = self.targets_for(engine);
        let masked: Vec<&PathBuf> = all_dirs.iter().chain(&all_files).collect();
        let ctx = BindContext {
            workspace_src: &workspace,
            workspace_dest,
            private: &private,
            masked: &masked,
        };
        let (mut directories, files) = prune_nested(&all_dirs, &all_files);
        let isolate_agy = engine == Some(ViewEngine::Agy)
            && self.config.engines.isolates_workers(ViewEngine::Agy);
        let engine_home = self.resolve_engine_home_for_plan(
            engine,
            Path::new(launch.engine_home),
            &ctx,
            &directories,
            isolate_agy,
        )?;
        self.omit_self_engine_mask(engine, &engine_home, &mut directories);

        let data_plan = self.prepare_data_plan(engine, launch, &engine_home, &ctx, &home)?;
        let mask_claude_cc_socks = engine == Some(ViewEngine::Claude) && data_plan.is_none();
        if mask_claude_cc_socks {
            ensure_dir_0700(&engine_home.join("cc-socks"), "claude cc-socks")?;
        }
        let tmpdir = match data_plan.as_ref().and_then(EngineDataPlan::worker_tmp) {
            Some(wt) => wt.to_path_buf(),
            None => engine_tmpdir(&engine_home)?,
        };
        let worker_runtime = match std::fs::canonicalize(&self.config.runtime_dir) {
            Ok(c) if directories.contains(&c) && c != engine_home && c != workspace => c,
            _ => ensure_dir_0700(&tmpdir.join("run"), "worker runtime dir")?,
        };
        let extra_binds = self.resolve_extra_mounts(&ctx, &home, &engine_home)?;
        let host_inherit_binds =
            self.resolve_host_inherit_ro_binds(engine, &ctx, &home, &engine_home, &mut skipped)?;
        let engine_ro_binaries: Vec<(PathBuf, PathBuf)> = self
            .resolve_engine_ro_binaries(engine, &home, &engine_home, &ctx)
            .into_iter()
            .filter(|(_, dest)| {
                !host_inherit_binds
                    .iter()
                    .any(|(_, d)| d.is_dir() && dest.starts_with(d))
            })
            .collect();

        let mut argv = vec![self.program.as_os_str().to_owned()];
        self.append_root_prefix(&mut argv)?;
        let (masks, pinned_mounts) = self.emit_mask_words(&directories, &files, &mut argv)?;
        self.append_binds_and_env(
            &mut argv,
            engine,
            launch,
            &PlannedBinds {
                home: &home,
                workspace_src: &workspace,
                workspace_dest,
                engine_home: &engine_home,
                tmpdir: &tmpdir,
                worker_runtime: &worker_runtime,
                data_plan: data_plan.as_ref(),
                mask_claude_cc_socks,
                extra_binds: &extra_binds,
                engine_ro_binaries: &engine_ro_binaries,
                host_inherit_binds: &host_inherit_binds,
            },
        )?;
        Ok(NativePlan {
            argv,
            masks,
            pinned_mounts,
            tmpdir,
            skipped,
        })
    }

    /// Strict UTF-8 projection of [`BwrapView::plan_native`], re-verifying mask-file pins.
    pub fn plan(&self, launch: &ViewedLaunch<'_>) -> Result<Plan, String> {
        let native = self.plan_native(launch)?;
        let words = native
            .argv
            .into_iter()
            .map(|a| {
                a.into_string()
                    .map_err(|raw| format!("non-UTF-8 bwrap argument: {}", raw.to_string_lossy()))
            })
            .collect::<Result<Vec<String>, String>>()?;
        verify_pinned_mounts_list(&native.pinned_mounts).map_err(|e| e.to_string())?;
        Ok(Plan {
            words,
            masks: native.masks,
            pinned_mounts: native.pinned_mounts,
            tmpdir: native.tmpdir,
            skipped: native.skipped,
        })
    }
}

impl EngineView for BwrapView {
    fn name(&self) -> &'static str {
        "bwrap"
    }

    fn canonical_workspace(&self) -> Option<&Path> {
        self.config.canonical_workspace.as_deref()
    }

    fn wrap(&self, launch: &ViewedLaunch<'_>) -> Result<Vec<String>, String> {
        if !is_executable(&self.program) {
            return Err(format!("{} is gone", self.program.display()));
        }
        let plan = self.plan(launch)?;
        verify_pinned_mounts_list(&plan.pinned_mounts).map_err(|e| e.to_string())?;
        if !plan.skipped.is_empty() {
            let said: Vec<String> = plan
                .skipped
                .iter()
                .map(|(p, why)| format!("{} ({why})", p.display()))
                .collect();
            eprintln!(
                "engine view: {} in {}: not masked: {}",
                launch.engine,
                launch.workspace,
                said.join(", ")
            );
        }
        Ok(plan.words)
    }
}
