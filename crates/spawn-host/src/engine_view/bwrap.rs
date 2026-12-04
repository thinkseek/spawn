//! The `bwrap` view: its plan's types, its construction and functional
//! check, and its private directory and empty file.

use std::ffi::OsString;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::config::ViewConfig;
use super::program::find_program;
use super::validate::validate_config_for;

/// The longest the functional check of `bwrap` may take.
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
    /// Identity-pinned mask-file sources carried by this plan (Codex R4
    /// P1-4). The legacy String launch path verifies these with
    /// [`super::sandbox_wire::verify_pinned_mounts_list`] before returning the
    /// words, so an inode swap of the shared `0o444` empty mask file fails
    /// the launch instead of being silently bound.
    pub(super) pinned_mounts: Vec<super::sandbox_wire::PinnedMount>,
    /// The `TMPDIR` the engine gets.
    pub tmpdir: PathBuf,
    /// Each target not masked, and why (missing, not a directory nor a
    /// regular file, unreadable).
    pub skipped: Vec<(PathBuf, String)>,
}

/// The OsString-native form of a [`Plan`]: every argv word (including the
/// program path and mirrored symlink targets) is stored as native bytes so
/// non-UTF-8 paths survive planning unchanged. [`BwrapView::plan`] is the
/// strict UTF-8 projection used by the legacy `Vec<String>` launch path;
/// [`BwrapView::plan_native`] is the core native wire representation used by
/// the strict UTF-8 projection and native round-trip tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativePlan {
    /// `bwrap` and its arguments as native OsStrings, up to and including `--`.
    pub argv: Vec<OsString>,
    /// The masks, in order.
    pub masks: Vec<Mask>,
    /// Identity-pinned mask-file sources (Codex R4 P1-4), shared with
    /// [`Plan::pinned_mounts`] after the strict UTF-8 projection.
    pub(super) pinned_mounts: Vec<super::sandbox_wire::PinnedMount>,
    /// The `TMPDIR` the engine gets.
    pub tmpdir: PathBuf,
    /// Each target not masked, and why.
    pub skipped: Vec<(PathBuf, String)>,
}

/// The `bwrap` view (see the module's documentation).
#[derive(Debug, Clone)]
pub struct BwrapView {
    pub(super) program: PathBuf,
    pub(super) config: ViewConfig,
}

impl BwrapView {
    /// The view through `program` (`bwrap` is looked up on `PATH`), once
    /// it has shown it works on this host: it starts `/bin/true` in a view
    /// of the same kind (same namespaces, a tmpfs and a bind) within
    /// `CHECK_LIMIT`.
    pub fn new(program: &str, config: ViewConfig) -> Result<Self, String> {
        let program = find_program(program, config.path_env.as_deref())
            .ok_or_else(|| format!("{program} is not installed (not found on PATH)"))?;
        let view = Self { program, config };
        view.validate_config()?;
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

    /// Run `/bin/true` in a view of the same kind, binding `probe` (the
    /// view's private directory, which exists by now) writable.
    ///
    /// This probe intentionally uses the native OsString argv directly (the
    /// pre-unification shape): `probe` is passed as a `&Path` so non-UTF8
    /// paths survive, and no `--chdir` is emitted (the probe profile carries
    /// no workdir). Routing the health check through the lossy String plan
    /// and an added `--chdir /` regressed hosts with unusual path encodings.
    fn check(&self, probe: &Path) -> Result<(), String> {
        let mut command = Command::new(&self.program);
        command
            .args(["--ro-bind", "/", "/", "--dev", "/dev", "--proc", "/proc"])
            .args(["--die-with-parent", "--unshare-pid", "--tmpfs", "/tmp"])
            .arg("--bind")
            .arg(probe)
            .arg(probe)
            .args(["--", "/bin/true"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = command
            .spawn()
            .map_err(|error| format!("{}: {error}", self.program.display()))?;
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
                Err(error) => return Err(format!("{}: {error}", self.program.display())),
            }
        }
    }

    /// The view's private directory, canonical: made 0700 (never more)
    /// when missing, then checked to be a directory of this user's that no
    /// one else may enter.
    pub(super) fn private_dir(&self) -> Result<PathBuf, String> {
        let dir = &self.config.private_dir;
        match std::fs::DirBuilder::new().mode(0o700).create(dir) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(format!("create {}: {error}", dir.display())),
        }
        if !crate::process::private_to_us(dir) {
            return Err(format!(
                "{} is not a directory only this user may enter",
                dir.display()
            ));
        }
        std::fs::canonicalize(dir).map_err(|error| format!("{}: {error}", dir.display()))
    }

    /// The private empty file a regular file is masked by: 0444, empty,
    /// this user's, in the view's private directory. When it is not so, a
    /// fresh one is made (`create_new`, then an explicit `0o444` chmod) and
    /// renamed over it, never removed first.
    ///
    /// The open mode alone cannot be trusted: the process umask masks it, so
    /// under `umask 0077` a `0o444` open lands as `0o400`, which the soundness
    /// check below rejects. The permissions are therefore set explicitly on
    /// the partial file before the atomic rename, regardless of the umask.
    pub(super) fn empty_file(&self) -> Result<PathBuf, String> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = self.private_dir()?;
        let file = dir.join("empty");
        let sound = |path: &Path| {
            std::fs::symlink_metadata(path).is_ok_and(|meta| {
                meta.is_file()
                    && meta.len() == 0
                    && meta.mode() & 0o7777 == 0o444
                    && meta.uid() == crate::current_uid()
            })
        };
        if sound(&file) {
            return Ok(file);
        }
        let ordinal = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let partial = dir.join(format!("empty.{}.{ordinal}", std::process::id()));
        let partial_file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o444)
            .open(&partial)
            .map_err(|error| format!("create {}: {error}", partial.display()))?;
        if let Err(error) = partial_file.set_permissions(std::fs::Permissions::from_mode(0o444)) {
            drop(partial_file);
            let _ = std::fs::remove_file(&partial);
            return Err(format!("chmod {}: {error}", partial.display()));
        }
        drop(partial_file);
        if let Err(error) = std::fs::rename(&partial, &file) {
            let _ = std::fs::remove_file(&partial);
            return Err(format!("rename to {}: {error}", file.display()));
        }
        if sound(&file) {
            Ok(file)
        } else {
            Err(format!(
                "{} is not a private empty 0444 file",
                file.display()
            ))
        }
    }

    /// Validate [`ViewConfig`] invariants (`canonical_workspace`,
    /// `extra_mounts`, configured [`EngineViews`](super::EngineViews) data roots,
    /// `inherit_host_paths`, and whitelist `$HOME`).
    pub(super) fn validate_config(&self) -> Result<(), String> {
        validate_config_for(&self.config)
    }
}
