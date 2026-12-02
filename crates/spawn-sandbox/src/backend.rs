//! Sandbox backend abstraction, execution plans, and typed validation errors.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, ExitStatus, Output, Stdio};

use serde::{Deserialize, Serialize};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use thiserror::Error;

use crate::limits::CgroupV2Plan;
use crate::profile::SandboxProfile;

/// Errors returned while validating or planning a sandboxed execution.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum SandboxError {
    /// A mount or working directory path is invalid (relative, empty, or contains NUL).
    #[error("invalid sandbox path `{path}`: {reason}")]
    InvalidPath {
        /// Offending path string.
        path: String,
        /// Explanation.
        reason: String,
    },
    /// A forbidden credential or database URL environment variable would enter the sandbox.
    #[error("forbidden environment variable `{key}` blocked from entering sandbox")]
    SecretEnvLeak {
        /// Offending variable name.
        key: String,
    },
    /// Sandbox profile lacked an explicit writable working tree or target root.
    #[error("sandbox profile requires at least one writable workspace/tmp mount")]
    MissingWritableRoot,
    /// Resource limits or cgroup v2 parameters failed validation.
    #[error("invalid resource limits: {0}")]
    InvalidLimits(String),
    /// Requested isolation or backend feature is unsupported on this host.
    #[error("sandbox backend unsupported on host: {0}")]
    UnsupportedOnHost(String),
    /// Backend-specific validation error.
    #[error("sandbox backend validation error: {0}")]
    BackendValidation(String),
}

/// Kind of a host path whose inode identity is pinned into an [`ExecutionPlan`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PinnedMountKind {
    /// A private empty `0o444` regular file bound over a secret file
    /// (`MountSpec::MaskFile`).
    MaskFile,
    /// A trusted host Unix-domain socket bound read-only into the sandbox
    /// (`MountSpec::UnixSocketBind`, e.g. the gate PostgreSQL socket).
    UnixSocket,
}

/// A mount source validated at plan time and pinned by its kernel identity
/// (`st_dev`, `st_ino`, `st_uid`, `st_mode`).
///
/// [`ExecutionPlan::verify_pinned_mounts`] re-stats every pinned source and
/// re-runs the trusted-ancestor-chain and file-type checks before the plan is
/// executed, so an inode swap (rename/replace) between planning and launch is
/// detected and fails closed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedMount {
    /// Whether the pinned source is a mask file or a Unix socket.
    pub kind: PinnedMountKind,
    /// Host source path as validated and normalized at plan time.
    pub src: PathBuf,
    /// Destination path inside the sandbox.
    pub dst: PathBuf,
    /// `st_dev` of the source inode.
    pub dev: u64,
    /// `st_ino` of the source inode.
    pub ino: u64,
    /// `st_uid` of the source inode.
    pub uid: u32,
    /// `st_mode` of the source inode (full mode bits).
    pub mode: u32,
    /// Exact 0-based index of the `--ro-bind` token of this pin's path-bind
    /// triple inside [`ExecutionPlan::argv`] (Codex R6 P1-1).
    ///
    /// Recorded at emit time against the raw bwrap argument vector and then
    /// shifted by the systemd wrapper prefix when a cgroup scope wraps the
    /// stream. `None` only for pins deserialized from pre-R6 plans; launch
    /// rewriting then falls back to a rightmost `(src, dst)` window search.
    #[serde(default)]
    pub argv_index: Option<usize>,
}

/// Classification of a generic bind source captured while planning an
/// [`ExecutionPlan`] (Codex R5 P1-4).
///
/// The launch re-verification in [`ExecutionPlan::verify_pinned_mounts`]
/// dispatches on this kind so that missing sources, plain files, real
/// directories, and symlinks-to-directories are each re-checked with the
/// matching `stat`/`read_link`/rescan contract instead of assuming every
/// audited source is a directory. The identity fields duplicate the
/// top-level [`AuditedDir::dev`]/[`AuditedDir::ino`] for self-contained
/// serialized records.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditedSourceKind {
    /// The source path did not exist at plan time (typically a
    /// `RoBindTry`); launch verification requires it to still be absent.
    Missing,
    /// A non-symlink regular file (or a bind whose followed source is a
    /// regular file) with its pinned kernel identity.
    RegularFile {
        /// `st_dev` of the file inode.
        dev: u64,
        /// `st_ino` of the file inode.
        ino: u64,
    },
    /// A real, non-symlink directory with its pinned kernel identity.
    Directory {
        /// `st_dev` of the directory inode.
        dev: u64,
        /// `st_ino` of the directory inode.
        ino: u64,
    },
    /// A symlink pointing at a directory.
    ///
    /// `link_target` is the exact `read_link` spelling recorded at plan
    /// time; `target_dev`/`target_ino` are the FOLLOWED target directory
    /// identity.
    SymlinkToDir {
        /// Raw symlink target string as returned by `read_link`.
        link_target: PathBuf,
        /// `st_dev` of the followed target directory.
        target_dev: u64,
        /// `st_ino` of the followed target directory.
        target_ino: u64,
    },
    /// A symlink pointing at a regular file (Codex R6 P1-4).
    ///
    /// The link itself is re-lstat'd at launch and its exact `read_link`
    /// spelling compared; the followed regular file keeps the recorded
    /// `(target_dev, target_ino)` identity.
    SymlinkToFile {
        /// Raw symlink target string as returned by `read_link`.
        link_target: PathBuf,
        /// `st_dev` of the followed regular file.
        target_dev: u64,
        /// `st_ino` of the followed regular file.
        target_ino: u64,
    },
    /// A symlink whose target does not exist at plan time (Codex R6 P1-4).
    ///
    /// Launch verification requires the link to still be a symlink with the
    /// same target spelling and the target to still be absent.
    DanglingSymlink {
        /// Raw symlink target string as returned by `read_link`.
        link_target: PathBuf,
    },
    /// A non-socket special node (FIFO, character/block device) or a symlink
    /// to one (Codex R6 P1-4). `category` is the stable classification token
    /// (`fifo`, `char_device`, `block_device`, `symlink_to_fifo`, ...).
    SpecialNode {
        /// Stable file-type category token.
        category: String,
    },
    /// A directory record serialized by pre-R6 code: the JSON carries
    /// top-level `dev`/`ino` and no `kind` field (Codex R6 P2-2).
    ///
    /// Verification compares against [`AuditedDir::dev`]/[`AuditedDir::ino`]
    /// rather than the zero identity of the old default variant.
    LegacyDirectory,
}

impl Default for AuditedSourceKind {
    /// Missing `kind` in a serialized record means a pre-R6 directory audit
    /// whose identity lives in the top-level [`AuditedDir::dev`]/
    /// [`AuditedDir::ino`] fields (Codex R6 P2-2).
    fn default() -> Self {
        Self::LegacyDirectory
    }
}

/// A mount tree whose directory identity and socket/credential contents were
/// audited while planning and are re-checked immediately before launch.
///
/// `BwrapBackend::plan` records one [`AuditedDir`] per non-exempt generic bind
/// source that participates in the socket-mask audit, including missing
/// sources, regular files, and symlinks-to-directories (Codex R5 P1-4).
/// [`ExecutionPlan::verify_pinned_mounts`] re-checks the source according to
/// [`AuditedSourceKind`] and re-runs the credential/socket scans so a
/// credential planted or a socket created after planning aborts the launch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditedDir {
    /// Host source path as normalized at plan time.
    pub src: PathBuf,
    /// Destination path inside the sandbox.
    pub dst: PathBuf,
    /// Source classification at plan time (defaults to
    /// [`AuditedSourceKind::Directory`] for records serialized before R5).
    #[serde(default)]
    pub kind: AuditedSourceKind,
    /// `st_dev` of the verified source inode at plan time.
    ///
    /// For [`AuditedSourceKind::SymlinkToDir`] this is the followed target
    /// directory's device; for [`AuditedSourceKind::Missing`] it is zero.
    pub dev: u64,
    /// `st_ino` of the verified source inode at plan time.
    ///
    /// For [`AuditedSourceKind::SymlinkToDir`] this is the followed target
    /// directory's inode; for [`AuditedSourceKind::Missing`] it is zero.
    pub ino: u64,
    /// Whether this tree belongs to a `GateBuild`/`GateScenario` profile
    /// (enables the recursive credential re-scan at launch).
    pub is_gate: bool,
    /// Socket paths discovered inside the tree at plan time (kernel identity
    /// is not pinned for these; any NEW socket at launch is rejected).
    #[serde(default)]
    pub known_sockets: Vec<PathBuf>,
    /// Normalized destinations of earlier `Tmpfs` mounts that shield runtime
    /// credential roots for this bind, used to rebuild the protected-root
    /// set during the launch credential re-scan (Codex R5 P1-4).
    #[serde(default)]
    pub shield_roots: Vec<PathBuf>,
    /// Canonicalized approved bind root used to allow internal symlinks whose
    /// resolved targets stay inside the approved tree while still rejecting
    /// escapes into protected roots (Codex R5 P2-4).
    #[serde(default)]
    pub approved_root: Option<PathBuf>,
    /// Whether launch verification must re-walk the tree for Unix sockets
    /// (Codex R6 P1-4). Defaults to `true` for records serialized before R6;
    /// gate profiles planned with `mask_host_sockets = false` record `false`
    /// because no socket audit ran at plan time.
    #[serde(default = "default_true")]
    pub check_sockets: bool,
    /// Whether the `.cargo/bin` PATH-separator carve-out may apply to this
    /// bind's credential/source audit (Codex R6 P1-5). `Some(true)` only for
    /// read-only `RoBind`/`RoBindTry` sources; writable `RwBind` records and
    /// workspace validation always carry `Some(false)`.
    ///
    /// Codex R7 P2-6: the field is now `Option<bool>` so records serialized by
    /// pre-R6 code (which never emitted it) deserialize as `None`; launch
    /// verification then infers the exception from the plan argv via
    /// [`ExecutionPlan::effective_cargo_exception`] instead of silently
    /// defaulting to `false` (which rejected legitimate pre-R6 cargo binds).
    #[serde(default)]
    pub allow_cargo_exception: Option<bool>,
}

/// Serde default for [`AuditedDir::check_sockets`]: older records always ran
/// the socket walk.
fn default_true() -> bool {
    true
}

/// Deterministic, shell-free execution plan produced by a [`SandboxBackend`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionPlan {
    /// Top-level launcher executable (e.g., `/usr/bin/bwrap` or `systemd-run`).
    pub program: PathBuf,
    /// Ordered argument list passed directly to `execve`.
    ///
    /// Native [`OsString`] storage so non-UTF-8 paths (for example a mask
    /// source or workspace containing arbitrary bytes) survive planning and
    /// reach `Command::arg` without a `to_string_lossy()` round-trip that
    /// would corrupt the path.
    pub argv: Vec<OsString>,
    /// Cleaned environment handed to the top-level launcher.
    ///
    /// Values are native [`OsString`] so non-UTF-8 values (raw byte paths in
    /// `TMPDIR`/`RUSTUP_HOME`, ...) survive to `execve`; keys remain strict
    /// UTF-8 environment variable names.
    pub env: BTreeMap<String, OsString>,
    /// Working directory inside the sandbox (`None` => backend default, no `--chdir`).
    pub workdir: Option<PathBuf>,
    /// Optional cgroup v2 enforcement / delegation metadata.
    pub cgroup: Option<CgroupV2Plan>,
    /// Non-fatal planning notes (e.g., seccomp / Landlock rules attached).
    pub notes: Vec<String>,
    /// Identity-pinned mask files and Unix sockets validated at plan time.
    ///
    /// Defaults to empty for plans that carry no pinned sources; older
    /// serialized plans deserialize without this field.
    #[serde(default)]
    pub pinned_mounts: Vec<PinnedMount>,
    /// Directory trees audited for sockets/credentials at plan time and
    /// re-verified before launch.
    #[serde(default)]
    pub audited_dirs: Vec<AuditedDir>,
}

/// A launch-ready command for an [`ExecutionPlan`].
///
/// # R10 child-side mask descriptors (Codex High R10 F1)
///
/// A [`PinnedMountKind::MaskFile`] pin is contractually an empty regular file
/// with mode `0o444`; its content is therefore identical to `/dev/null`. The
/// parent process no longer keeps any mask descriptor alive:
///
/// 1. [`ExecutionPlan::prepare_launch`] opens every pin once through the
///    private `open_pinned_mask_fd` helper solely to re-verify its identity,
///    type, size and mode, and drops the verification [`std::fs::File`]
///    immediately; the parent process retains no mask descriptor.
/// 2. Every spliced bwrap window uses the SAME deterministic child fd token
///    `3` via `--perms 0444 --ro-bind-data 3 <dst>` (one shared descriptor,
///    not `3..3+K-1`). This is sound because every MaskFile pin is
///    contractually an empty `0o444` regular file, byte-identical to
///    `/dev/null` content, so all materialized masks are identical zero-byte
///    mode-444 files.
/// 3. The shared descriptor is synthesized inside a tiny POSIX `/bin/sh`
///    trampoline: the generated script opens `3</dev/null` once and then
///    `exec`s the real program with the spliced argv. The trampoline is the
///    command stored in [`Self::command`] when `K > 0` on Unix; with no mask
///    pins (and on non-Unix) the command is the native program directly.
///
/// Because the parent holds zero mask FDs after preparation, unrelated
/// concurrent spawns can never inherit a pinned mask descriptor, and replacing
/// a host mask path after prepare cannot change what the child sees (the child
/// reads `/dev/null`, and bwrap synthesizes its own mode-444 zero-byte file
/// from the bound descriptor).
///
/// [`Self::target_args`] is the reminted + mask-spliced native argv (the
/// coordinates tests and host wrappers should index). [`Self::command`] is the
/// actual spawned command: for a trampoline launch its argument list carries
/// the `-c <script> _ <program>` prefix followed by the same target args.
#[derive(Debug)]
pub struct PreparedLaunch {
    /// The command to spawn: either the native program or the `/bin/sh`
    /// mask-trampoline wrapper.
    command: std::process::Command,
    /// The native program path from the plan (absolute for cgroup-scoped plans).
    program: PathBuf,
    /// The reminted and mask-spliced native argv, in plan-argv coordinates.
    target_args: Vec<OsString>,
    /// Number of MaskFile pins spliced into the target argv. Every spliced
    /// window references the SAME deterministic child fd
    /// [`MASK_TRAMPOLINE_FD`] (opened once to `/dev/null` by the trampoline);
    /// the count is the number of mask destinations, not the number of fds.
    /// Always `0` on non-Unix and for pin-free plans.
    pinned_mask_count: usize,
    /// Whether the caller explicitly configured stdin via [`Self::stdin`].
    /// [`Self::output`] attaches `Stdio::null()` only when this is `false`.
    stdin_configured: bool,
}

/// Deterministic child fd shared by every spliced `--ro-bind-data` mask
/// window. The trampoline opens it once as `3</dev/null`; every mask slot
/// emits the token `"3"`.
///
/// One shared descriptor is sufficient because every MaskFile pin is
/// contractually an EMPTY `0o444` regular file (each pin is re-verified and
/// opened in [`ExecutionPlan::prepare_launch`] before launch), so the
/// `--perms 0444 --ro-bind-data 3 <dst>` materialization is byte-identical
/// (zero bytes) at every destination.
///
/// Sharing also keeps the trampoline to a SINGLE-DIGIT fd redirection: the
/// verification host's `/bin/sh` is dash 0.5.10.2, whose tokenizer does not
/// parse multi-digit fd prefixes — `exec 10</dev/null` fails with
/// `exec: 10: not found` (rc 127), and `echo x 10</dev/null` treats `10` as
/// a word while redirecting stdin. Single-digit `3</dev/null` works under
/// dash and bash, and the Codex bwrap accepts the same fd number repeated
/// across many `--ro-bind-data` windows (empirically 12 windows all produced
/// `mode=444 size=0 type=regular empty file` with writes denied).
#[cfg(unix)]
const MASK_TRAMPOLINE_FD: i32 = 3;

/// Build the POSIX shell trampoline script that opens the shared mask
/// descriptor ([`MASK_TRAMPOLINE_FD`]) to `/dev/null` once and execs the
/// real target with the spliced argv (all mask windows reference fd 3).
///
/// The script is deliberately POSIX-sh compatible (it runs under dash on the
/// verification host and bash on macOS/CI):
///
/// * The only fd redirection is the single-digit `3</dev/null`, written with
///   NO `--` between the redirection list and the command — dash 0.5.10
///   rejects `exec 3</dev/null -- "$@"` with `exec: --: not found` (rc 127),
///   while bash accepts both forms. The `--` terminator is used only for the
///   `/usr/bin/env -u SHLVL -- "$@"` invocation, where env parses it.
/// * Shell-injected environment keys (`PWD`, `OLDPWD`, `_`, `SHLVL`) that
///   are absent from the cleared plan environment are unset/stripped so the
///   child sees exactly [`ExecutionPlan::env`]. `SHLVL` is stripped through
///   `env -u SHLVL` because the interpreter itself increments it; the unset
///   of `PWD/OLDPWD/_` handles the variables the shell sets at startup.
/// * A missing `/dev/null` or a non-character device makes the script exit
///   `126` before touching fd 3.
#[cfg(unix)]
fn mask_trampoline_script(env: &BTreeMap<String, OsString>) -> String {
    use std::fmt::Write as _;
    let redir_prefix = format!("{MASK_TRAMPOLINE_FD}</dev/null ");
    let mut script = String::new();
    script.push_str("[ -c /dev/null ] || exit 126\n");

    // Keys the POSIX shell injects/rewrites at startup; drop the ones the
    // plan did not explicitly provide.
    let mut unset = Vec::new();
    for key in ["PWD", "OLDPWD", "_"] {
        if !env.contains_key(key) {
            unset.push(key);
        }
    }
    if !unset.is_empty() {
        script.push_str("unset ");
        script.push_str(&unset.join(" "));
        script.push('\n');
    }

    // SHLVL is maintained by the shell itself; strip it via env when the plan
    // did not pin it. Prefer the absolute env binaries (the child environment
    // is cleared and PATH is the plan's, which may be empty).
    if !env.contains_key("SHLVL") {
        script.push_str("if [ -n \"${SHLVL+x}\" ]; then\n");
        script.push_str("  if [ -x /usr/bin/env ]; then\n");
        let _ = writeln!(
            script,
            "    exec {redir_prefix}/usr/bin/env -u SHLVL -- \"$@\""
        );
        script.push_str("  elif [ -x /bin/env ]; then\n");
        let _ = writeln!(script, "    exec {redir_prefix}/bin/env -u SHLVL -- \"$@\"");
        script.push_str("  fi\n");
        script.push_str("fi\n");
    }

    let _ = writeln!(script, "exec {redir_prefix}\"$@\"");
    script
}

impl PreparedLaunch {
    /// Borrow the underlying spawn command for argv/env/program inspection.
    ///
    /// For a mask-trampoline launch the command program is `/bin/sh` and its
    /// arguments begin with `-c <script> _ <program>`; use
    /// [`Self::target_args`] for the spliced native argv coordinates.
    #[must_use]
    pub fn command(&self) -> &std::process::Command {
        &self.command
    }

    /// The native program path the plan resolved (e.g. the absolute bwrap or
    /// systemd-run path).
    #[must_use]
    pub fn program(&self) -> &Path {
        &self.program
    }

    /// The reminted and mask-spliced native argv, in the same coordinate
    /// system as [`ExecutionPlan::argv`] after slot splicing.
    #[must_use]
    pub fn target_args(&self) -> &[OsString] {
        &self.target_args
    }

    /// Number of MaskFile pins assigned deterministic child fds.
    #[must_use]
    pub fn pinned_mask_count(&self) -> usize {
        self.pinned_mask_count
    }

    /// Append one argument to the native target argv.
    ///
    /// The argument is appended to BOTH the trampoline command (after the
    /// native program word, so the trampoline forwards it as part of `"$@"`)
    /// and [`Self::target_args`], keeping inspection coordinates consistent.
    /// Callers that append a trailing workload after the plan's own `--`
    /// (the spawn-host engine view appends `/bin/sh -c <workload>`) rely on
    /// this dual append.
    pub fn arg<S: AsRef<OsStr>>(&mut self, arg: S) -> &mut Self {
        self.target_args.push(arg.as_ref().to_owned());
        self.command.arg(arg);
        self
    }

    /// Append multiple arguments to the native target argv (see [`Self::arg`]).
    pub fn args<I, S>(&mut self, args: I) -> &mut Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        for arg in args {
            self.target_args.push(arg.as_ref().to_owned());
            self.command.arg(arg);
        }
        self
    }

    /// Set the working directory of the launch command.
    pub fn current_dir<P: AsRef<Path>>(&mut self, dir: P) -> &mut Self {
        self.command.current_dir(dir);
        self
    }

    /// Configure the child's standard input. This marks stdin as explicitly
    /// configured so [`Self::output`] does not replace it with `/dev/null`.
    pub fn stdin<T: Into<Stdio>>(&mut self, stdin: T) -> &mut Self {
        self.command.stdin(stdin);
        self.stdin_configured = true;
        self
    }

    /// Configure the child's standard output.
    pub fn stdout<T: Into<Stdio>>(&mut self, stdout: T) -> &mut Self {
        self.command.stdout(stdout);
        self
    }

    /// Configure the child's standard error.
    pub fn stderr<T: Into<Stdio>>(&mut self, stderr: T) -> &mut Self {
        self.command.stderr(stderr);
        self
    }

    /// Spawn the prepared command.
    ///
    /// The mask descriptors are synthesized inside the trampoline child (see
    /// the type docs); the parent holds no mask FDs, so a plain
    /// [`std::process::Command::spawn`] is sufficient and there is no
    /// CLOEXEC window to serialize.
    pub fn spawn(mut self) -> io::Result<Child> {
        self.command.spawn()
    }

    /// Run the prepared command to completion and capture its output.
    ///
    /// Unless the caller explicitly configured stdin via [`Self::stdin`],
    /// stdin is attached to `/dev/null` so the child never consumes the
    /// runner's stdin; stdout and stderr are piped.
    pub fn output(mut self) -> io::Result<Output> {
        if !self.stdin_configured {
            self.command.stdin(Stdio::null());
        }
        self.command.stdout(Stdio::piped());
        self.command.stderr(Stdio::piped());
        let child = self.spawn()?;
        child.wait_with_output()
    }

    /// Run the prepared command to completion with the configured stdio and
    /// return its exit status.
    ///
    /// R10 F4: when the caller configured piped stdout/stderr, both streams
    /// are drained concurrently on helper threads before [`Child::wait`]. A
    /// child that writes more than the pipe capacity to one stream while the
    /// parent waits only on the other would otherwise block forever on a full
    /// pipe (the classic stdout/stderr deadlock). Drained bytes are discarded
    /// — callers that need output should use [`Self::output`].
    pub fn status(self) -> io::Result<ExitStatus> {
        let mut child = self.spawn()?;
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        std::thread::scope(|scope| {
            if let Some(mut stdout) = stdout {
                scope.spawn(move || {
                    let _ = io::copy(&mut stdout, &mut io::sink());
                });
            }
            if let Some(mut stderr) = stderr {
                scope.spawn(move || {
                    let _ = io::copy(&mut stderr, &mut io::sink());
                });
            }
            child.wait()
        })
    }
}

/// Re-validate every [`PinnedMount`] in `pins`.
///
/// Extracted as a free function so host-side plan wrappers that carry their
/// own pinned list (the spawn-host engine-view `Plan`/`NativePlan`) can run
/// the identical identity and file-type verification without constructing an
/// [`ExecutionPlan`].
pub fn verify_pinned_mounts_list(pins: &[PinnedMount]) -> Result<(), SandboxError> {
    for pin in pins {
        let metadata =
            std::fs::symlink_metadata(&pin.src).map_err(|error| SandboxError::InvalidPath {
                path: pin.src.to_string_lossy().into_owned(),
                reason: format!("pinned mount source cannot be stat'd: {error}"),
            })?;
        crate::profile::validate_trusted_ancestor_chain(&pin.src, &metadata)?;
        #[cfg(unix)]
        {
            if metadata.dev() != pin.dev
                || metadata.ino() != pin.ino
                || metadata.uid() != pin.uid
                || metadata.mode() != pin.mode
            {
                return Err(SandboxError::BackendValidation(format!(
                    "pinned {} source `{}` identity changed since planning \
                     (planned dev={} ino={} uid={} mode={:04o}; now \
                     dev={} ino={} uid={} mode={:04o}); refusing to launch \
                     the swapped mount source",
                    match pin.kind {
                        PinnedMountKind::MaskFile => "mask file",
                        PinnedMountKind::UnixSocket => "Unix socket",
                    },
                    pin.src.display(),
                    pin.dev,
                    pin.ino,
                    pin.uid,
                    pin.mode & 0o7777,
                    metadata.dev(),
                    metadata.ino(),
                    metadata.uid(),
                    metadata.mode() & 0o7777,
                )));
            }
        }
        match pin.kind {
            PinnedMountKind::MaskFile => {
                // R5 P2-3: compare the full permission mask (setuid/setgid/
                // sticky bits included) so a `0o4444` mask is rejected rather
                // than truncated to `0o444`.
                if !metadata.file_type().is_file()
                    || metadata.len() != 0
                    || metadata.mode() & 0o7777 != 0o444
                {
                    return Err(SandboxError::InvalidPath {
                        path: pin.src.to_string_lossy().into_owned(),
                        reason: "pinned MaskFile source is no longer an empty 0o444 regular file"
                            .to_string(),
                    });
                }
            }
            PinnedMountKind::UnixSocket => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::FileTypeExt;
                    if !metadata.file_type().is_socket() {
                        return Err(SandboxError::InvalidPath {
                            path: pin.src.to_string_lossy().into_owned(),
                            reason: "pinned UnixSocket source is no longer a Unix domain socket"
                                .to_string(),
                        });
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = metadata;
                    return Err(SandboxError::UnsupportedOnHost(
                        "Unix socket pin verification is only supported on Unix hosts".to_string(),
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Open a pinned MaskFile source with `O_RDONLY|O_NOFOLLOW|O_CLOEXEC` and
/// re-verify the open descriptor against the pinned identity and the empty
/// `0o444` contract (Codex R5 P1-1; R9 F6; R10 F1).
///
/// R10 F1: this descriptor is **verification-only**. [`ExecutionPlan::prepare_launch`]
/// calls it for every pin and drops the returned [`std::fs::File`] immediately;
/// the parent process retains no mask FD. The descriptor that reaches bwrap is
/// instead synthesized inside the child trampoline as a deterministic fd
/// opened to `/dev/null` (the pin contract makes the two content-equivalent).
#[cfg(unix)]
fn open_pinned_mask_fd(pin: &PinnedMount) -> Result<std::fs::File, SandboxError> {
    use rustix::fs::{Mode, OFlags};
    use std::os::unix::fs::MetadataExt;

    let owned = rustix::fs::open(
        &pin.src,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| SandboxError::InvalidPath {
        path: pin.src.to_string_lossy().into_owned(),
        reason: format!("pinned MaskFile source cannot be opened with O_NOFOLLOW: {error}"),
    })?;
    let file = std::fs::File::from(owned);
    let fd_meta = file.metadata().map_err(|error| {
        SandboxError::BackendValidation(format!(
            "fstat of pinned mask file `{}` failed: {error}",
            pin.src.display()
        ))
    })?;
    if fd_meta.dev() != pin.dev
        || fd_meta.ino() != pin.ino
        || fd_meta.uid() != pin.uid
        || fd_meta.mode() & 0o7777 != 0o444
        || fd_meta.len() != 0
    {
        return Err(SandboxError::BackendValidation(format!(
            "open mask file `{}` identity/contract mismatch after open \
             (planned dev={} ino={} uid={} mode={:04o}; fd dev={} ino={} uid={} \
             mode={:04o} len={}); refusing to launch",
            pin.src.display(),
            pin.dev,
            pin.ino,
            pin.uid,
            pin.mode & 0o7777,
            fd_meta.dev(),
            fd_meta.ino(),
            fd_meta.uid(),
            fd_meta.mode() & 0o7777,
            fd_meta.len(),
        )));
    }
    let lstat = std::fs::symlink_metadata(&pin.src).map_err(|error| SandboxError::InvalidPath {
        path: pin.src.to_string_lossy().into_owned(),
        reason: format!("pinned MaskFile source cannot be lstat'd after open: {error}"),
    })?;
    if lstat.file_type().is_symlink() || lstat.dev() != pin.dev || lstat.ino() != pin.ino {
        return Err(SandboxError::BackendValidation(format!(
            "pinned mask path `{}` became a symlink or changed inode while opening; \
             refusing to launch",
            pin.src.display()
        )));
    }
    Ok(file)
}

/// Arity-aware scan of the bwrap option prefix inside an [`ExecutionPlan`]
/// argv vector (Codex R7 P2-4).
///
/// The scan walks only the bwrap-owned portion of the vector:
/// * unscoped plans (`has_cgroup == false`) store the bwrap options directly
///   in `argv[0..]` (the bwrap program word lives in
///   [`ExecutionPlan::program`]);
/// * cgroup-wrapped plans (`has_cgroup == true`) are laid out as
///   `[systemd-run options…, "--", <bwrap program word>, <bwrap options…>,
///   "--", <workload…>]`, so the scan starts just after the first `--` and the
///   bwrap program word.
///
/// Arity awareness is essential: an option that consumes `--` as one of its
/// own value tokens (`--setenv SENTINEL --`, `--chdir --`) must not be mistaken
/// for the true workload separator. The arity table matches the vendored
/// bubblewrap `--help` grammar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BwrapArgvScan {
    /// `(absolute argv index of the option word, canonical option name)` for
    /// every recognized bwrap option before the true `--`.
    pub options: Vec<(usize, &'static str)>,
    /// Absolute index of the true bwrap `--` workload separator, if present.
    pub bwrap_dashdash: Option<usize>,
}

/// Canonical bwrap option grammar: `(canonical option name, number of VALUE
/// tokens consumed)`, verified against the vendored bubblewrap `--help`
/// (Codex R7 P2-4). The canonical name is `'static` so scan records never
/// borrow the argv vector.
const BWRAP_OPTION_ARITY_TABLE: &[(&str, usize)] = &[
    // Two value tokens: SRC DST (bind family), FD DEST (fd-bind family),
    // TARGET LINK (`--symlink`), OCTAL PATH (`--chmod`), FD DEST (`--file`),
    // and VAR VALUE (`--setenv VAR VALUE` — note `--setenv SENTINEL --`
    // consumes the embedded `--` as its VALUE).
    ("--ro-bind", 2),
    ("--ro-bind-try", 2),
    ("--bind", 2),
    ("--bind-try", 2),
    ("--dev-bind", 2),
    ("--dev-bind-try", 2),
    ("--ro-bind-data", 2),
    ("--bind-data", 2),
    ("--bind-fd", 2),
    ("--ro-bind-fd", 2),
    ("--symlink", 2),
    ("--chmod", 2),
    ("--file", 2),
    ("--setenv", 2),
    // `--overlay RWSRC WORKDIR DEST`.
    ("--overlay", 3),
    // One value token.
    ("--perms", 1),
    ("--tmpfs", 1),
    ("--dir", 1),
    ("--remount-ro", 1),
    ("--unsetenv", 1),
    ("--chdir", 1),
    ("--seccomp", 1),
    ("--add-seccomp-fd", 1),
    ("--info-fd", 1),
    ("--userns", 1),
    ("--userns2", 1),
    ("--pidns", 1),
    ("--uid", 1),
    ("--gid", 1),
    ("--hostname", 1),
    ("--size", 1),
    ("--mqueue", 1),
    ("--dev", 1),
    ("--proc", 1),
    ("--argv0", 1),
    ("--args", 1),
    ("--lock-file", 1),
    ("--sync-fd", 1),
    ("--overlay-src", 1),
    ("--tmp-overlay", 1),
    ("--ro-overlay", 1),
    ("--exec-label", 1),
    ("--file-label", 1),
    ("--block-fd", 1),
    ("--userns-block-fd", 1),
    ("--json-status-fd", 1),
    ("--cap-add", 1),
    ("--cap-drop", 1),
    // No value tokens.
    ("--unshare-user", 0),
    ("--unshare-user-try", 0),
    ("--unshare-pid", 0),
    ("--unshare-net", 0),
    ("--unshare-ipc", 0),
    ("--unshare-uts", 0),
    ("--unshare-cgroup", 0),
    ("--unshare-cgroup-try", 0),
    ("--unshare-all", 0),
    ("--share-net", 0),
    ("--die-with-parent", 0),
    ("--new-session", 0),
    ("--clearenv", 0),
    ("--as-pid-1", 0),
    ("--disable-userns", 0),
    ("--assert-userns-disabled", 0),
    ("--level-prefix", 0),
    ("--help", 0),
    ("--version", 0),
];

/// Look up a bwrap option word in [`BWRAP_OPTION_ARITY_TABLE`], returning the
/// canonical `'static` name and its value-token arity. Returns `None` for an
/// unrecognized (or non-UTF-8) option word; the scanner's unknown-option arm
/// and the `--flag=value` prefix validation both stop the scan on `None`.
fn bwrap_option_table_entry(option: &OsStr) -> Option<(&'static str, usize)> {
    let name = option.to_str()?;
    BWRAP_OPTION_ARITY_TABLE
        .iter()
        .find(|(candidate, _)| *candidate == name)
        .map(|(name, arity)| (*name, *arity))
}

/// Scan `argv` for bwrap options using the arity table (Codex R7 P2-4).
///
/// See [`BwrapArgvScan`] for the layout rules. The scan stops at the first
/// `--` that is NOT consumed as an option value; that index is recorded as
/// [`BwrapArgvScan::bwrap_dashdash`].
pub(crate) fn bwrap_option_positions(argv: &[OsString], has_cgroup: bool) -> BwrapArgvScan {
    let start = if has_cgroup {
        // First `--` is the systemd-run separator; skip it and the bwrap
        // program word that follows.
        match argv.iter().position(|w| w == OsStr::new("--")) {
            Some(dash) => dash.saturating_add(2),
            None => 0,
        }
    } else {
        0
    };
    let mut options = Vec::new();
    let mut bwrap_dashdash = None;
    let mut i = start;
    while i < argv.len() {
        let word = &argv[i];
        if word == OsStr::new("--") {
            bwrap_dashdash = Some(i);
            break;
        }
        // Codex R8 P2-3: the bwrap option stream ends at the first token that
        // is NOT an option word — the implicit workload command (e.g.
        // `/bin/echo`) or a bare environment assignment (e.g. `FOO=bar`).
        // bwrap accepts `bwrap [options] [--] COMMAND [ARGS...]` and the
        // planner's own argv always separates the workload with `--`, but a
        // synthetic/foreign argv (and the scanner's own unit fixtures) may
        // omit it; without this break the scan would walk workload arguments
        // and could mistake a trailing `--ro-bind <src> <dst>` meant for the
        // workload itself for a bwrap mount slot (mask rewrite / cargo
        // exception inference). This check precedes the `=` form so a bare
        // `FOO=bar` assignment stops the scan instead of being parsed as a
        // `--flag=value` candidate.
        if !word.as_encoded_bytes().starts_with(b"-") {
            break;
        }
        // `--flag=value` is self-contained (one token). Codex R9 F1: the
        // flag prefix before the FIRST `=` must be valid UTF-8 AND a
        // recognized option in the arity table before we accept and advance
        // past the token. An unknown prefix (`--unknown=value`) or a
        // non-UTF-8 prefix/word is handled exactly like the unknown
        // non-`=` option arm: stop the scan at THIS index. Advancing past
        // such a token used to let the scanner (and therefore
        // `rewrite_mask_slot_to_fd` / `effective_cargo_exception`) consume
        // the following real `--ro-bind <src> <dst>` window even though the
        // foreign `=word` had no known arity/grammar.
        if let Some(eq) = word
            .as_encoded_bytes()
            .iter()
            .position(|byte| *byte == b'=')
        {
            let prefix_bytes = &word.as_encoded_bytes()[..eq];
            let Ok(flag_prefix) = std::str::from_utf8(prefix_bytes) else {
                break;
            };
            let Some((static_name, arity)) = bwrap_option_table_entry(OsStr::new(flag_prefix))
            else {
                break;
            };
            // Codex R10 F2: an `=` form embeds exactly ONE value token. A
            // multi-operand option (`--ro-bind=/x` has arity 2,
            // `--overlay=x` arity 3) is never emitted with `=` by the
            // planner grammar; such a token is foreign/malformed and the scan
            // must stop at THIS index so the following separate words
            // (`/src`, `/dst`, …) are not consumed as its operands by the
            // mask/cargo consumers. Arity-0 flags with an `=value` are
            // likewise foreign and stop the scan.
            if arity != 1 {
                break;
            }
            options.push((i, static_name));
            i = i.saturating_add(1);
            continue;
        }
        match bwrap_option_table_entry(word) {
            Some((name, arity)) => {
                options.push((i, name));
                i = i.saturating_add(1 + arity);
            }
            None => {
                // Unknown option-like word (a dash-prefixed flag absent from
                // the arity table). Every flag emitted by this crate and the
                // spawn-host view is in the table; for synthetic/foreign argv
                // we stop the scan here rather than guessing its value arity
                // and possibly walking into later workload tokens (Codex R8
                // P2-3 conservative boundary). The non-option break above is
                // what stops at an implicit `/bin/echo` or `FOO=bar` command.
                break;
            }
        }
    }
    BwrapArgvScan {
        options,
        bwrap_dashdash,
    }
}

/// Rewrite one MaskFile path-bind argv triple into the descriptor-passing
/// five-token form (Codex R5 P1-1; R6 P1-1 rightmost fallback; R7 P2-4
/// arity-aware scan).
///
/// The exact `(src, dst)` pair is matched only at a recognized
/// `--ro-bind <src> <dst>` option position inside the bwrap prefix (the scan
/// skips the systemd wrapper and never walks the workload argv after the true
/// `--`). The RIGHTMOST match is chosen for legacy pins without a recorded
/// [`PinnedMount::argv_index`]: when a generic `RoBind { src: S, dst: D }`
/// precedes a `MaskFile { empty_file: S, dst: D }` (same pair), the MaskFile
/// triple is the later window and must be the one rewritten (Codex R6 P1-1).
#[cfg(unix)]
fn rewrite_mask_slot_to_fd(
    argv: &mut Vec<OsString>,
    src: &Path,
    dst: &Path,
    raw_fd: i32,
    has_cgroup: bool,
) -> Result<(), SandboxError> {
    let src_os: &OsStr = src.as_os_str();
    let dst_os: &OsStr = dst.as_os_str();
    let scan = bwrap_option_positions(argv, has_cgroup);
    let position = scan.options.iter().rev().find_map(|&(index, name)| {
        if name != "--ro-bind" {
            return None;
        }
        // Codex R10 F2: the recorded word at `index` must be the EXACT
        // separate `--ro-bind` token. An `=`-form prefix such as
        // `--ro-bind=/x` is a different token and must never be treated as a
        // separate slot even if a scanner record existed for it.
        if argv
            .get(index)
            .is_none_or(|word| word.as_os_str() != OsStr::new(name))
        {
            return None;
        }
        let src_word = index.checked_add(1).and_then(|i| argv.get(i))?;
        let dst_word = index.checked_add(2).and_then(|i| argv.get(i))?;
        let matches_pair = src_word.as_os_str() == src_os && dst_word.as_os_str() == dst_os;
        matches_pair.then_some(index)
    });
    let Some(index) = position else {
        return Err(SandboxError::BackendValidation(format!(
            "cannot locate the planned `--ro-bind` slot for mask `{}` -> `{}` in argv; \
             the descriptor-pinned launch requires the original path triple",
            src.display(),
            dst.display()
        )));
    };
    splice_mask_fd_tokens(argv, index, dst, raw_fd);
    Ok(())
}

/// Replace the three tokens at `index..index + 3` (strictly verified to be
/// the `--ro-bind <src> <dst>` triple of this pin) with the five
/// descriptor-passing tokens (Codex R6 P1-1).
#[cfg(unix)]
fn splice_mask_slot_at_index(
    argv: &mut Vec<OsString>,
    index: usize,
    src: &Path,
    dst: &Path,
    raw_fd: i32,
) -> Result<(), SandboxError> {
    // Codex R10 F8: a deserialized `argv_index` can be `usize::MAX`; the
    // checked window arithmetic must produce a typed validation error instead
    // of a wrapping slice range / debug-overflow panic.
    let Some(end) = index.checked_add(3) else {
        return Err(SandboxError::BackendValidation(format!(
            "pinned mask `{}` -> `{}` recorded argv index {index} overflows the argv window",
            src.display(),
            dst.display()
        )));
    };
    let aligned = argv.get(index..end).is_some_and(|window| {
        window[0] == OsStr::new("--ro-bind")
            && window[1].as_os_str() == src.as_os_str()
            && window[2].as_os_str() == dst.as_os_str()
    });
    if !aligned {
        return Err(SandboxError::BackendValidation(format!(
            "pinned mask `{}` -> `{}` recorded argv index {index} but the window there is \
             not the expected `--ro-bind <src> <dst>` triple; refusing to rewrite the wrong \
             mount slot",
            src.display(),
            dst.display()
        )));
    }
    splice_mask_fd_tokens(argv, index, dst, raw_fd);
    Ok(())
}

/// Splice the five `--perms 0444 --ro-bind-data <fd> <dst>` tokens over the
/// three-token window starting at `index`.
#[cfg(unix)]
fn splice_mask_fd_tokens(argv: &mut Vec<OsString>, index: usize, dst: &Path, raw_fd: i32) {
    argv.splice(
        index..index + 3,
        [
            OsString::from("--perms"),
            OsString::from("0444"),
            OsString::from("--ro-bind-data"),
            OsString::from(raw_fd.to_string()),
            dst.as_os_str().to_owned(),
        ],
    );
}

/// Rewrite the separate-word `--unit <name>` value in a cloned argv to a fresh
/// per-launch scope name (Codex R6 P2-3; R7 P2-3 prefix bound).
///
/// The compiled [`crate::limits::CgroupV2Plan::scope_name`] stays stable for
/// plan assertions; every [`ExecutionPlan::prepare_launch`] /
/// [`ExecutionPlan::build_command`] clone mints a new unit so two launches of
/// the SAME [`ExecutionPlan`] never request the same transient systemd scope.
/// The `--unit` word only ever appears in the systemd prefix as two separate
/// tokens (the `--slice=`/`--property=` options use `=` forms).
///
/// Codex R7 P2-3: the search is bounded to the tokens BEFORE the first `--`
/// (the systemd-run separator). A workload argument that itself spells
/// `--unit <value>` after the bwrap `--` (or after the systemd `--` + bwrap
/// program) is never reminted. Callers additionally invoke this only when
/// `cgroup` is `Some`.
fn remint_cgroup_unit(argv: &mut [OsString]) {
    let prefix_end = argv
        .iter()
        .position(|w| w == OsStr::new("--"))
        .unwrap_or(argv.len());
    let Some(position) = argv[..prefix_end]
        .windows(2)
        .position(|window| window[0] == OsStr::new("--unit"))
    else {
        return;
    };
    // Codex R10 F8: checked index arithmetic for the value word.
    let Some(value_index) = position.checked_add(1) else {
        return;
    };
    let Some(value) = argv.get_mut(value_index) else {
        return;
    };
    let compiled = value.to_string_lossy().into_owned();
    *value = OsString::from(crate::limits::remint_scope_unit(&compiled));
}

/// One MaskFile pin awaiting its argv slot rewrite.
#[cfg(unix)]
struct MaskSlot {
    /// Recorded index of the pin's `--ro-bind` token in the plan argv.
    argv_index: Option<usize>,
    /// Mask source path (must equal the triple's source word).
    src: PathBuf,
    /// Sandbox destination (must equal the triple's destination word).
    dst: PathBuf,
    /// Child fd number embedded in the rewritten argv. Every slot shares
    /// [`MASK_TRAMPOLINE_FD`] (3); the trampoline opens it once to
    /// `/dev/null` and bwrap consumes the same descriptor for every window.
    raw_fd: i32,
}

impl ExecutionPlan {
    /// Re-validate every [`PinnedMount`] and every [`AuditedDir`] recorded in
    /// this plan.
    ///
    /// For each pin this re-runs the full trusted ancestor-chain check,
    /// re-stats the source with `symlink_metadata`, confirms the expected
    /// file type and mask contract (empty `0o444` regular file for
    /// [`PinnedMountKind::MaskFile`]; Unix socket for
    /// [`PinnedMountKind::UnixSocket`]), and compares `(dev, ino, uid, mode)`
    /// against the identity captured at planning. Any inode replacement,
    /// permission change, symlink insertion, or untrusted ancestor fails
    /// closed with [`SandboxError`]. Each audited directory is re-statted and
    /// re-scanned for credentials and newly appeared sockets.
    pub fn verify_pinned_mounts(&self) -> Result<(), SandboxError> {
        verify_pinned_mounts_list(&self.pinned_mounts)?;
        for dir in &self.audited_dirs {
            let allow_cargo_exception = self.effective_cargo_exception(dir);
            crate::bwrap::verify_audited_dir(dir, allow_cargo_exception)?;
        }
        Ok(())
    }

    /// Resolve the `.cargo/bin` PATH-separator carve-out for one audited
    /// directory record (Codex R7 P2-6 backward-compatible Option).
    ///
    /// * Records written by R6+ carry an explicit `Some(flag)` captured at
    ///   plan time (`true` only for read-only `RoBind`/`RoBindTry` sources).
    /// * Pre-R6 JSON omits the field and deserializes as `None`. For those
    ///   records the flag is inferred from the plan argv with the same
    ///   arity-aware scanner used by mask-slot rewriting: the record's `src`
    ///   must be the source word of at least one `--ro-bind`/`--ro-bind-try`
    ///   option BEFORE the true bwrap `--`, and must NOT be the source of any
    ///   writable `--bind`/`--bind-try`/`--dev-bind`/`--dev-bind-try`. The
    ///   inference is fail-closed: any ambiguity yields `false`.
    pub fn effective_cargo_exception(&self, dir: &AuditedDir) -> bool {
        if let Some(flag) = dir.allow_cargo_exception {
            return flag;
        }
        let scan = bwrap_option_positions(&self.argv, self.cgroup.is_some());
        let src_os = dir.src.as_os_str();
        let mut read_only = false;
        let mut writable = false;
        for &(index, name) in &scan.options {
            // Codex R10 F2: only an exact separate option token at the
            // recorded index qualifies; an `=`-form prefix is a different
            // token and checked arithmetic guards deserialized indices.
            if self
                .argv
                .get(index)
                .is_none_or(|word| word.as_os_str() != OsStr::new(name))
            {
                continue;
            }
            let Some(source_index) = index.checked_add(1) else {
                continue;
            };
            let Some(source) = self.argv.get(source_index) else {
                continue;
            };
            if source.as_os_str() != src_os {
                continue;
            }
            match name {
                "--ro-bind" | "--ro-bind-try" => read_only = true,
                "--bind" | "--bind-try" | "--dev-bind" | "--dev-bind-try" => writable = true,
                _ => {}
            }
        }
        read_only && !writable
    }

    /// Verify the plan and build a [`PreparedLaunch`].
    ///
    /// In addition to [`ExecutionPlan::verify_pinned_mounts`], every
    /// [`PinnedMountKind::MaskFile`] source is opened once with
    /// `O_RDONLY|O_NOFOLLOW|O_CLOEXEC` via rustix and the open descriptor is
    /// fstat'd to confirm the pinned identity and the `0o444` empty-file
    /// contract; a final `symlink_metadata` confirms the path itself is still
    /// a non-symlink. The verification [`std::fs::File`] is dropped
    /// immediately — the parent process retains no mask descriptor (Codex R10
    /// F1).
    ///
    /// Each mask pin is verified (and its source opened once for the
    /// fstat/contract check, then dropped) but the parent retains no mask
    /// descriptor. Every matching argv slot is rewritten from the path-bind
    /// triple `--ro-bind <src> <dst>` to the descriptor-passing form
    /// `--perms 0444 --ro-bind-data 3 <dst>`; all slots share the single
    /// deterministic child fd 3 that the POSIX trampoline
    /// (`mask_trampoline_script`) opens once to `/dev/null`. This is valid
    /// because every MaskFile contract is an empty `0o444` regular file, so
    /// every materialized mask is the same zero-byte mode-0444 file, and the
    /// single-digit fd keeps the script parseable by dash 0.5.10 (which
    /// rejects multi-digit fd prefixes). Indexed slots are spliced in
    /// descending index order; index-less legacy pins fall back to the
    /// arity-aware rightmost exact `(src, dst)` search.
    ///
    /// Because the mask descriptor lives only in the trampoline child and
    /// points at `/dev/null`, unlinking or replacing the host mask path after
    /// this call cannot change what the child sees, and unrelated concurrent
    /// spawns in the parent can never inherit a mask fd.
    ///
    /// The returned command uses a cleared environment plus the plan's cleaned
    /// env map.
    pub fn prepare_launch(&self) -> Result<PreparedLaunch, SandboxError> {
        self.verify_pinned_mounts()?;
        let mut argv = self.argv.clone();
        // Codex R6 P2-3 / R7 P2-3: mint a fresh per-launch systemd scope unit
        // only for cgroup-wrapped plans, and only inside the systemd prefix
        // (remint itself bounds to the first `--`). Unscoped bwrap plans have
        // no `--unit` and must leave workload argv untouched.
        if self.cgroup.is_some() {
            remint_cgroup_unit(&mut argv);
        }

        #[cfg(unix)]
        let pinned_mask_count = {
            // Collect MaskFile pins in emission order. The order only drives
            // slot splicing; every slot references the shared trampoline fd.
            let mask_pins: Vec<&PinnedMount> = self
                .pinned_mounts
                .iter()
                .filter(|pin| pin.kind == PinnedMountKind::MaskFile)
                .collect();
            let mut mask_slots: Vec<MaskSlot> = Vec::with_capacity(mask_pins.len());
            for pin in &mask_pins {
                // Verification only: the File (and its CLOEXEC fd) is dropped
                // at the end of this iteration. The child's mask descriptor is
                // the shared trampoline fd opened to /dev/null, not this
                // verification descriptor.
                let verification = open_pinned_mask_fd(pin)?;
                drop(verification);
                mask_slots.push(MaskSlot {
                    argv_index: pin.argv_index,
                    src: pin.src.clone(),
                    dst: pin.dst.clone(),
                    raw_fd: MASK_TRAMPOLINE_FD,
                });
            }
            // Indexed slots and legacy index-less pins are partitioned first.
            let (indexed, legacy): (Vec<MaskSlot>, Vec<MaskSlot>) = mask_slots
                .into_iter()
                .partition(|slot| slot.argv_index.is_some());
            // Indexed slots are spliced in DESCENDING argv-index order so
            // replacing 3 tokens with 5 at a higher index never shifts the
            // window of a lower-index pin (Codex R6 P1-1).
            let mut indexed = indexed;
            indexed.sort_by_key(|slot| std::cmp::Reverse(slot.argv_index.unwrap_or(0)));
            for slot in indexed {
                let index = slot.argv_index.unwrap_or(0);
                splice_mask_slot_at_index(&mut argv, index, &slot.src, &slot.dst, slot.raw_fd)?;
            }
            // Pre-R6 serialized pins without an index fall back to the
            // arity-aware rightmost exact `(src, dst)` window search.
            for slot in legacy {
                rewrite_mask_slot_to_fd(
                    &mut argv,
                    &slot.src,
                    &slot.dst,
                    slot.raw_fd,
                    self.cgroup.is_some(),
                )?;
            }
            mask_pins.len()
        };
        #[cfg(not(unix))]
        let pinned_mask_count = 0usize;

        // Codex R8 P1-2 / R9 F3 / R10 F3: a cgroup-scoped plan whose outer
        // program is not an ABSOLUTE path is rejected UNCONDITIONALLY, no
        // matter what the validated plan env says about PATH. R10 extends the
        // guard from bare words (`systemd-run`) to relative multi-component
        // spellings (`./systemd-run`, `bin/systemd-run`, `../systemd-run`):
        // under `env_clear()` a relative program resolves against the child
        // cwd / ambient PATH semantics rather than the plan-time exclusive
        // byte-split/defpath resolution, so it could select an unintended
        // binary or escape the systemd version-capability probe. The resolver
        // in `bwrap.rs` likewise returns `None` for missing relative words.
        if self.cgroup.is_some() && !self.program.is_absolute() {
            return Err(SandboxError::BackendValidation(format!(
                "scoped execution plan retains an unresolved bare launcher program `{}`; \
                 a cgroup-scoped plan requires an ABSOLUTE systemd-run path resolved through \
                 the plan PATH or the /bin:/usr/bin defpath at plan time (relative spellings \
                 such as `./systemd-run`, `bin/systemd-run`, or `../systemd-run` are rejected \
                 even when the plan env carries an explicit PATH)",
                self.program.display()
            )));
        }

        #[cfg(unix)]
        let command = if pinned_mask_count > 0 {
            let script = mask_trampoline_script(&self.env);
            let mut trampoline = std::process::Command::new("/bin/sh");
            trampoline
                .arg("-c")
                .arg(script)
                .arg("_")
                .arg(&self.program)
                .args(&argv);
            trampoline.env_clear();
            trampoline.envs(&self.env);
            trampoline
        } else {
            let mut native = std::process::Command::new(&self.program);
            native.args(&argv);
            native.env_clear();
            native.envs(&self.env);
            native
        };
        #[cfg(not(unix))]
        let command = {
            let mut native = std::process::Command::new(&self.program);
            native.args(&argv);
            native.env_clear();
            native.envs(&self.env);
            native
        };
        Ok(PreparedLaunch {
            command,
            program: self.program.clone(),
            target_args: argv,
            pinned_mask_count,
            stdin_configured: false,
        })
    }

    /// Build the [`std::process::Command`] that executes this plan with the
    /// ORIGINAL path-bind argv (no mask-slot splicing and no trampoline).
    ///
    /// Runs [`ExecutionPlan::verify_pinned_mounts`] first so a swapped or
    /// tampered pinned source aborts before any process is spawned; the
    /// command then uses the native [`OsString`] argv with a cleared
    /// environment and the plan's cleaned env map.
    ///
    /// Callers that need MaskFile slots rewritten to child-side descriptor
    /// windows (the R10 F1 model: no mask descriptor held by the parent)
    /// should use [`ExecutionPlan::prepare_launch`] instead.
    pub fn build_command(&self) -> Result<std::process::Command, SandboxError> {
        self.verify_pinned_mounts()?;
        // Codex R6 P2-3 / R7 P2-3: each command build mints a fresh `--unit`
        // value only for cgroup-wrapped plans and only in the systemd prefix;
        // unscoped plans and workload `--unit` words are left untouched.
        let mut argv = self.argv.clone();
        if self.cgroup.is_some() {
            remint_cgroup_unit(&mut argv);
        }
        // Codex R8 P1-2 / R9 F3 / R10 F3: same unconditional
        // non-absolute-scoped-launcher fail-closed guard as `prepare_launch`,
        // applied before `Command::new` so the no-FD command builder cannot
        // spawn a bare or relative launcher under ambient PATH/cwd semantics
        // for ANY plan PATH state (absent, empty, colon-only, missing, or a
        // real directory).
        if self.cgroup.is_some() && !self.program.is_absolute() {
            return Err(SandboxError::BackendValidation(format!(
                "scoped execution plan retains an unresolved bare launcher program `{}`; \
                 a cgroup-scoped plan requires an ABSOLUTE systemd-run path resolved through \
                 the plan PATH or the /bin:/usr/bin defpath at plan time (relative spellings \
                 such as `./systemd-run`, `bin/systemd-run`, or `../systemd-run` are rejected \
                 even when the plan env carries an explicit PATH)",
                self.program.display()
            )));
        }
        let mut command = std::process::Command::new(&self.program);
        command.args(&argv);
        command.env_clear();
        command.envs(&self.env);
        Ok(command)
    }
}

/// Pluggable isolation backend compiler.
pub trait SandboxBackend {
    /// Human-readable backend identifier (`"bwrap"`, `"firecracker"`, `"apple-vz"`).
    fn name(&self) -> &'static str;

    /// Validate `profile` and compile a deterministic [`ExecutionPlan`].
    fn plan(&self, profile: &SandboxProfile) -> Result<ExecutionPlan, SandboxError>;
}

#[cfg(all(test, unix))]
mod r7_backend_tests {
    //! Codex R7 P2-3/P2-4/P2-6 unit coverage: scope-remint gating and prefix
    //! bound, the arity-aware bwrap argv scanner and index-less mask rewrite,
    //! and the backward-compatible `Option<bool>` cargo-exception inference
    //! for pre-R5/R6 serialized plans.

    use super::*;
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};

    static R7_BACKEND_NEXT: AtomicU64 = AtomicU64::new(1);

    /// Private 0700 scratch tree under the platform temp root (Codex R10 F6:
    /// the old hardcoded `/dev/shm` is Linux-only and absent on macOS; the
    /// temp root is canonicalized first so a `TMPDIR` symlink spelling cannot
    /// diverge from the path the pin validator canonicalizes). The short
    /// `n252-r7b-` prefix also keeps deep fixture paths under the
    /// `ENAMETOOLONG` limit.
    fn r7_scratch(label: &str) -> PathBuf {
        let ordinal = R7_BACKEND_NEXT.fetch_add(1, Ordering::Relaxed);
        let temp_root =
            std::fs::canonicalize(std::env::temp_dir()).unwrap_or_else(|_| std::env::temp_dir());
        let dir = temp_root.join(format!("n252-r7b-{label}-{}-{ordinal}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create r7 backend scratch");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
            .expect("chmod scratch 0700");
        dir
    }

    fn os_words(words: &[&str]) -> Vec<OsString> {
        words.iter().map(|word| OsString::from(*word)).collect()
    }

    fn arg_strings(command: &std::process::Command) -> Vec<String> {
        command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    /// Stringify an argv slice (e.g. [`PreparedLaunch::target_args`]).
    fn os_strings(args: &[OsString]) -> Vec<String> {
        args.iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    fn minimal_plan(argv: Vec<OsString>, cgroup: Option<CgroupV2Plan>) -> ExecutionPlan {
        ExecutionPlan {
            program: PathBuf::from("/usr/bin/bwrap"),
            argv,
            env: BTreeMap::new(),
            workdir: None,
            cgroup,
            notes: Vec::new(),
            pinned_mounts: Vec::new(),
            audited_dirs: Vec::new(),
        }
    }

    fn cgroup_plan(scope_name: &str) -> CgroupV2Plan {
        CgroupV2Plan {
            scope_name: scope_name.to_string(),
            properties: Vec::new(),
            delegated: false,
            slice: None,
        }
    }

    /// Create a real empty `0444` mask file and return `(path, identity)`.
    fn r7_mask_file(scratch: &Path, label: &str) -> (PathBuf, (u64, u64, u32, u32)) {
        let mask = scratch.join(format!("{label}-empty-mask"));
        std::fs::write(&mask, b"").expect("create empty mask file");
        std::fs::set_permissions(&mask, std::fs::Permissions::from_mode(0o444))
            .expect("chmod mask 0444");
        let meta = std::fs::symlink_metadata(&mask).expect("lstat mask");
        assert!(meta.is_file() && meta.len() == 0);
        assert_eq!(meta.mode() & 0o7777, 0o444);
        (mask, (meta.dev(), meta.ino(), meta.uid(), meta.mode()))
    }

    fn mask_pin(
        src: PathBuf,
        dst: PathBuf,
        identity: (u64, u64, u32, u32),
        argv_index: Option<usize>,
    ) -> PinnedMount {
        let (dev, ino, uid, mode) = identity;
        PinnedMount {
            kind: PinnedMountKind::MaskFile,
            src,
            dst,
            dev,
            ino,
            uid,
            mode,
            argv_index,
        }
    }

    // ---- F3 (P2-1): scope remint gating + prefix bound --------------------

    #[test]
    fn r7_p2_3_unscoped_plan_leaves_every_unit_word_untouched() {
        // An unscoped bwrap plan has no systemd prefix: even argv words that
        // spell `--unit` (before OR after the workload separator) must survive
        // both command builders byte-for-byte.
        let argv = os_words(&[
            "--unit",
            "example",
            "--die-with-parent",
            "--",
            "workload",
            "--unit",
            "workload-example",
        ]);
        let plan = minimal_plan(argv.clone(), None);

        let built = plan.build_command().expect("build_command");
        assert_eq!(built.get_program(), OsStr::new("/usr/bin/bwrap"));
        let built_args: Vec<&OsStr> = built.get_args().collect();
        let expected: Vec<&OsStr> = argv.iter().map(OsString::as_os_str).collect();
        assert_eq!(built_args, expected);

        let prepared = plan.prepare_launch().expect("prepare_launch");
        let prepared_args: Vec<&OsStr> = prepared.command().get_args().collect();
        assert_eq!(prepared_args, expected);
    }

    #[test]
    #[allow(clippy::similar_names)] // `argv` (input words) vs `args` (launched words) are intentionally parallel
    fn r7_p2_3_scoped_plan_remints_only_systemd_prefix_unit() {
        // Layout: [systemd `--unit example` …, first `--`, bwrap program word,
        // bwrap options, true bwrap `--`, workload … `--unit workload-example`].
        let argv = os_words(&[
            "--unit",
            "example",
            "--property=Delegate=yes",
            "--",
            "/usr/bin/bwrap",
            "--die-with-parent",
            "--",
            "workload",
            "--unit",
            "workload-example",
        ]);
        let plan = minimal_plan(argv.clone(), Some(cgroup_plan("example")));

        let built = plan.build_command().expect("build_command");
        let args = arg_strings(&built);
        assert_eq!(args[0], "--unit");
        let minted = &args[1];
        let prefix = format!("example-l{}-", std::process::id());
        assert!(
            minted.starts_with(&prefix),
            "systemd unit must be reminted as `{prefix}<seq>`, got `{minted}`"
        );
        assert!(
            minted[prefix.len()..].parse::<u64>().is_ok(),
            "remint suffix must be a numeric sequence, got `{minted}`"
        );
        assert_ne!(minted, "example");
        // The systemd separator and the embedded bwrap program word are intact.
        assert_eq!(args[3], "--");
        assert_eq!(args[4], "/usr/bin/bwrap");
        // The workload decoy `--unit workload-example` after the true bwrap
        // `--` is preserved verbatim and was not reminted.
        assert_eq!(args[7], "workload");
        assert_eq!(args[8], "--unit");
        assert_eq!(args[9], "workload-example");
        assert_eq!(
            args.iter()
                .filter(|word| word.as_str() == "workload-example")
                .count(),
            1
        );

        // Every build mints a fresh sequence (R6 P2-3 behavior preserved).
        let built_again = plan.build_command().expect("second build_command");
        let args_again = arg_strings(&built_again);
        assert_ne!(
            args_again[1], args[1],
            "two builds must mint distinct units"
        );
        assert_eq!(args_again[9], "workload-example");

        // prepare_launch applies the same gated, prefix-bounded remint.
        let prepared = plan.prepare_launch().expect("prepare_launch");
        let prepared_args = arg_strings(prepared.command());
        assert!(prepared_args[1].starts_with(&prefix));
        assert_ne!(prepared_args[1], args[1]);
        assert_eq!(prepared_args[9], "workload-example");

        // The original compiled argv is never mutated by the builders.
        assert_eq!(argv[1], OsString::from("example"));
        assert_eq!(argv[9], OsString::from("workload-example"));
    }

    #[test]
    fn r7_p2_3_remint_helper_bounds_search_before_first_dashdash() {
        // Direct helper coverage: a `--unit` AFTER the first `--` is out of
        // bounds even if a prefix `--unit` is absent.
        let mut argv = os_words(&["--", "/usr/bin/bwrap", "--", "workload", "--unit", "late"]);
        super::remint_cgroup_unit(&mut argv);
        assert_eq!(argv[5], OsString::from("late"));

        // A prefix unit is reminted in place with the shared mint format.
        let mut argv = os_words(&["--unit", "scope", "--", "/usr/bin/bwrap"]);
        super::remint_cgroup_unit(&mut argv);
        let minted = argv[1].to_string_lossy().into_owned();
        assert!(minted.starts_with(&format!("scope-l{}-", std::process::id())));
        assert_eq!(argv[2], OsString::from("--"));
    }

    // ---- F6 (P2-4): arity-aware scanner + legacy rewrite -------------------

    #[test]
    fn r7_p2_4_scanner_respects_option_arity_in_unscoped_layout() {
        // Index map:
        //  0 --die-with-parent
        //  1 --setenv 2 FOO 3 BAR
        //  4 --setenv 5 SENTINEL 6 `--` (consumed as the VAR VALUE)
        //  7 --ro-bind 8 /src/real 9 /dst/real
        // 10 --ro-bind-try 11 /src/try 12 /dst/try
        // 13 --overlay 14 /rw 15 /work 16 /dest
        // 17 --perms 18 0444
        // 19 --hostname=r7-host (self-contained = form)
        // 20 --  (true workload separator)
        // 21 workload
        // 22 --ro-bind 23 /src/real 24 /dst/real (workload decoy)
        let argv = os_words(&[
            "--die-with-parent",
            "--setenv",
            "FOO",
            "BAR",
            "--setenv",
            "SENTINEL",
            "--",
            "--ro-bind",
            "/src/real",
            "/dst/real",
            "--ro-bind-try",
            "/src/try",
            "/dst/try",
            "--overlay",
            "/rw",
            "/work",
            "/dest",
            "--perms",
            "0444",
            "--hostname=r7-host",
            "--",
            "workload",
            "--ro-bind",
            "/src/real",
            "/dst/real",
        ]);
        let scan = super::bwrap_option_positions(&argv, false);
        let recorded: Vec<(usize, &str)> = scan
            .options
            .iter()
            .map(|(index, name)| (*index, *name))
            .collect();
        assert!(recorded.contains(&(0, "--die-with-parent")));
        assert!(recorded.contains(&(1, "--setenv")));
        assert!(recorded.contains(&(4, "--setenv")));
        assert!(recorded.contains(&(7, "--ro-bind")));
        assert!(recorded.contains(&(10, "--ro-bind-try")));
        assert!(recorded.contains(&(13, "--overlay")));
        assert!(recorded.contains(&(17, "--perms")));
        assert!(recorded.contains(&(19, "--hostname")));
        assert_eq!(scan.bwrap_dashdash, Some(20));
        // The embedded `--` at index 6 is a `--setenv` VALUE, not a separator
        // and not an option position.
        assert!(!recorded.iter().any(|(index, _)| *index == 6));
        // Everything at/after the true separator is workload argv.
        assert!(recorded.iter().all(|(index, _)| *index < 20));
    }

    #[test]
    fn r7_p2_4_scanner_starts_after_systemd_separator_in_scoped_layout() {
        //  0 --unit 1 r7-scope-old 2 -- (systemd separator)
        //  3 /usr/bin/bwrap (bwrap program word)
        //  4 --die-with-parent
        //  5 --setenv 6 SENTINEL 7 `--` (embedded value)
        //  8 --ro-bind 9 /src/real 10 /dst/real
        // 11 -- (true bwrap separator)
        // 12 workload 13 --unit 14 workload-example
        let argv = os_words(&[
            "--unit",
            "r7-scope-old",
            "--",
            "/usr/bin/bwrap",
            "--die-with-parent",
            "--setenv",
            "SENTINEL",
            "--",
            "--ro-bind",
            "/src/real",
            "/dst/real",
            "--",
            "workload",
            "--unit",
            "workload-example",
        ]);
        let scan = super::bwrap_option_positions(&argv, true);
        let recorded: Vec<(usize, &str)> = scan
            .options
            .iter()
            .map(|(index, name)| (*index, *name))
            .collect();
        assert_eq!(
            recorded,
            vec![(4, "--die-with-parent"), (5, "--setenv"), (8, "--ro-bind"),]
        );
        assert_eq!(scan.bwrap_dashdash, Some(11));
    }

    #[test]
    #[allow(clippy::similar_names)] // `argv` (input words) vs `args` (rewritten launched words)
    fn r7_p2_4_indexless_mask_rewrite_splices_only_real_slot() {
        let scratch = r7_scratch("f6-unscoped");
        let (mask, identity) = r7_mask_file(&scratch, "mask");
        let dst = PathBuf::from("/r7-p2-4/unscoped-masked.sock");
        let decoy_src = scratch.join("decoy-source");
        let decoy_dst = PathBuf::from("/r7-p2-4/decoy-destination");

        // Original indices:
        // 0 --die-with-parent
        // 1 --setenv 2 SENTINEL 3 `--` (embedded setenv value)
        // 4 --ro-bind 5 <mask> 6 <dst>            <- the legacy pin slot
        // 7 --ro-bind 8 <decoy_src> 9 <decoy_dst>  <- unrelated triple
        // 10 --  11 workload
        // 12 --ro-bind 13 <mask> 14 <dst>          <- workload decoy triple
        let argv = os_words(&[
            "--die-with-parent",
            "--setenv",
            "SENTINEL",
            "--",
            "--ro-bind",
            &mask.to_string_lossy(),
            &dst.to_string_lossy(),
            "--ro-bind",
            &decoy_src.to_string_lossy(),
            &decoy_dst.to_string_lossy(),
            "--",
            "workload",
            "--ro-bind",
            &mask.to_string_lossy(),
            &dst.to_string_lossy(),
        ]);
        let plan = ExecutionPlan {
            program: PathBuf::from("/usr/bin/bwrap"),
            argv,
            env: BTreeMap::new(),
            workdir: None,
            cgroup: None,
            notes: Vec::new(),
            pinned_mounts: vec![mask_pin(mask.clone(), dst.clone(), identity, None)],
            audited_dirs: Vec::new(),
        };

        let prepared = plan
            .prepare_launch()
            .expect("prepare rewrites index-less slot");
        // R10 F1: the single pin gets the deterministic child fd 3 and the
        // parent holds no mask File. Coordinates index `target_args` (the
        // reminted+spliced native argv), not the trampoline command prefix.
        assert_eq!(prepared.pinned_mask_count(), 1);
        assert_eq!(prepared.program(), Path::new("/usr/bin/bwrap"));
        let args = os_strings(prepared.target_args());

        // The real triple at 4..7 was replaced by the five fd-pin tokens.
        assert_eq!(args[4], "--perms");
        assert_eq!(args[5], "0444");
        assert_eq!(args[6], "--ro-bind-data");
        assert_eq!(args[7], "3");
        assert_eq!(args[8], dst.to_string_lossy());
        // The `--setenv SENTINEL --` trap survives with its embedded `--` value.
        assert_eq!(args[1], "--setenv");
        assert_eq!(args[2], "SENTINEL");
        assert_eq!(args[3], "--");
        // The unrelated decoy bind triple is untouched.
        assert_eq!(args[9], "--ro-bind");
        assert_eq!(args[10], decoy_src.to_string_lossy());
        assert_eq!(args[11], decoy_dst.to_string_lossy());
        // The true separator and the workload decoy triple are untouched.
        assert_eq!(args[12], "--");
        assert_eq!(args[13], "workload");
        assert_eq!(args[14], "--ro-bind");
        assert_eq!(args[15], mask.to_string_lossy());
        assert_eq!(args[16], dst.to_string_lossy());
        // Exactly one slot was spliced; the two surviving `--ro-bind` words
        // are the unrelated decoy and the workload decoy.
        assert_eq!(
            args.iter()
                .filter(|a| a.as_str() == "--ro-bind-data")
                .count(),
            1
        );
        assert_eq!(args.iter().filter(|a| a.as_str() == "--ro-bind").count(), 2);

        drop(prepared);
        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[test]
    #[allow(clippy::similar_names)] // `argv` (input words) vs `args` (rewritten launched words)
    fn r7_p2_4_scoped_indexless_mask_rewrite_skips_systemd_prefix() {
        let scratch = r7_scratch("f6-scoped");
        let (mask, identity) = r7_mask_file(&scratch, "mask");
        let dst = PathBuf::from("/r7-p2-4/scoped-masked.sock");

        //  0 --unit 1 r7-scope-old 2 -- (systemd) 3 /usr/bin/bwrap
        //  4 --die-with-parent
        //  5 --setenv 6 SENTINEL 7 `--` (embedded value)
        //  8 --ro-bind 9 <mask> 10 <dst>
        // 11 -- (bwrap) 12 workload 13 --unit 14 workload-example
        let argv = os_words(&[
            "--unit",
            "r7-scope-old",
            "--",
            "/usr/bin/bwrap",
            "--die-with-parent",
            "--setenv",
            "SENTINEL",
            "--",
            "--ro-bind",
            &mask.to_string_lossy(),
            &dst.to_string_lossy(),
            "--",
            "workload",
            "--unit",
            "workload-example",
        ]);
        let plan = ExecutionPlan {
            program: PathBuf::from("/usr/bin/systemd-run"),
            argv,
            env: BTreeMap::new(),
            workdir: None,
            cgroup: Some(cgroup_plan("r7-scope-old")),
            notes: Vec::new(),
            pinned_mounts: vec![mask_pin(mask.clone(), dst.clone(), identity, None)],
            audited_dirs: Vec::new(),
        };

        let prepared = plan.prepare_launch().expect("scoped prepare rewrites slot");
        assert_eq!(prepared.pinned_mask_count(), 1);
        assert_eq!(prepared.program(), Path::new("/usr/bin/systemd-run"));
        let args = os_strings(prepared.target_args());

        // The systemd prefix unit was reminted in place (same token count).
        assert_eq!(args[0], "--unit");
        assert!(args[1].starts_with(&format!("r7-scope-old-l{}-", std::process::id())));
        assert_ne!(args[1], "r7-scope-old");
        assert_eq!(args[2], "--");
        assert_eq!(args[3], "/usr/bin/bwrap");
        // The setenv arity trap is intact.
        assert_eq!(args[5], "--setenv");
        assert_eq!(args[6], "SENTINEL");
        assert_eq!(args[7], "--");
        // The bwrap triple at 8..11 was spliced to fd form at 8..13; the
        // deterministic child fd for the single pin is 3.
        assert_eq!(args[8], "--perms");
        assert_eq!(args[9], "0444");
        assert_eq!(args[10], "--ro-bind-data");
        assert_eq!(args[11], "3");
        assert_eq!(args[12], dst.to_string_lossy());
        // Shifted tail: true bwrap `--`, workload, decoy unit preserved.
        assert_eq!(args[13], "--");
        assert_eq!(args[14], "workload");
        assert_eq!(args[15], "--unit");
        assert_eq!(args[16], "workload-example");
        assert_eq!(
            args.iter()
                .filter(|a| a.as_str() == "--ro-bind-data")
                .count(),
            1
        );

        drop(prepared);
        let _ = std::fs::remove_dir_all(&scratch);
    }

    // ---- F8 (P2-6): Option<bool> cargo exception backward compat ----------

    /// Build a `.cargo/bin` tree with a nonempty `cargo` shim and return the
    /// `(cargo_bin_path, dev, ino)` identity of the bin directory.
    fn r7_cargo_bin_fixture(label: &str) -> (PathBuf, u64, u64) {
        let scratch = r7_scratch(label);
        let cargo_bin = scratch.join(".cargo").join("bin");
        std::fs::create_dir_all(&cargo_bin).expect("create .cargo/bin");
        std::fs::write(
            cargo_bin.join("cargo"),
            b"#!/bin/sh\nexec /data00/spawn-toolchain/bin/cargo \"$@\"\n",
        )
        .expect("write cargo shim");
        let meta = std::fs::symlink_metadata(&cargo_bin).expect("lstat cargo bin");
        (cargo_bin, meta.dev(), meta.ino())
    }

    fn plan_json(argv_json: &str, dir_json: &str) -> String {
        format!(
            r#"{{
  "program": "/usr/bin/bwrap",
  "argv": {argv_json},
  "env": {{}},
  "workdir": null,
  "cgroup": null,
  "notes": [],
  "pinned_mounts": [],
  "audited_dirs": [{dir_json}]
}}"#
        )
    }

    /// Encode an argv vector in the native `Vec<OsString>` serde wire format.
    ///
    /// serde 1.0.229 encodes a Unix [`OsString`] as the newtype-variant enum
    /// `{"Unix":[<raw bytes…>]}` (unlike [`PathBuf`], which deserializes from
    /// a plain JSON string). The legacy compatibility under test here is the
    /// missing `kind`/`allow_cargo_exception` fields of `AuditedDir`; the argv
    /// words use the exact encoding this crate's own `Serialize` derive emits.
    fn os_argv_json(words: &[&str]) -> String {
        let elements: Vec<String> = words
            .iter()
            .map(|word| serde_json::to_string(&OsString::from(*word)).expect("encode OsString"))
            .collect();
        format!("[{}]", elements.join(","))
    }

    fn dir_json_legacy(cargo_bin: &Path, dev: u64, ino: u64) -> String {
        format!(
            r#"{{
  "src": "{src}",
  "dst": "/opt/r7-cargo/bin",
  "dev": {dev},
  "ino": {ino},
  "is_gate": true,
  "known_sockets": [],
  "shield_roots": [],
  "approved_root": null,
  "check_sockets": true
}}"#,
            src = cargo_bin.display(),
            dev = dev,
            ino = ino
        )
    }

    #[test]
    fn r7_p2_6_pre_r5_json_with_ro_bind_infers_cargo_exception_and_verifies() {
        // Pre-R5 record: no `kind` (-> LegacyDirectory) and no
        // `allow_cargo_exception` (-> None). The argv carries a read-only
        // `--ro-bind` of the same `.cargo/bin` source, so inference grants the
        // cargo/bin carve-out and launch verification passes.
        let (cargo_bin, dev, ino) = r7_cargo_bin_fixture("f8-prer5");
        let src = cargo_bin.to_string_lossy().into_owned();
        let argv_json = os_argv_json(&[
            "--ro-bind",
            &src,
            "/opt/r7-cargo/bin",
            "--",
            "cargo",
            "build",
        ]);
        let json = plan_json(&argv_json, &dir_json_legacy(&cargo_bin, dev, ino));
        let plan: ExecutionPlan =
            serde_json::from_str(&json).expect("pre-R5 plan JSON must deserialize");
        let dir = &plan.audited_dirs[0];
        assert_eq!(dir.allow_cargo_exception, None);
        assert_eq!(dir.kind, AuditedSourceKind::LegacyDirectory);
        assert!(
            plan.effective_cargo_exception(dir),
            "ro-bind of .cargo/bin must infer the cargo exception"
        );
        plan.verify_pinned_mounts()
            .expect("unchanged nonempty .cargo/bin verifies under inferred exception");
        let _ = std::fs::remove_dir_all(
            cargo_bin
                .parent()
                .and_then(Path::parent)
                .unwrap_or(&cargo_bin),
        );
    }

    #[test]
    fn r7_p2_6_r5_json_explicit_directory_kind_without_flag_infers() {
        // R5 record: explicit `kind: directory` with identity, but the R6
        // `allow_cargo_exception` field is still absent (None). Same argv
        // inference must apply.
        let (cargo_bin, dev, ino) = r7_cargo_bin_fixture("f8-r5");
        let src = cargo_bin.to_string_lossy().into_owned();
        let argv_json = os_argv_json(&[
            "--ro-bind-try",
            &src,
            "/opt/r7-cargo/bin",
            "--",
            "cargo",
            "--version",
        ]);
        let dir_json = format!(
            r#"{{
  "src": "{src}",
  "dst": "/opt/r7-cargo/bin",
  "kind": {{"directory": {{"dev": {dev}, "ino": {ino}}}}},
  "dev": {dev},
  "ino": {ino},
  "is_gate": true,
  "known_sockets": [],
  "shield_roots": [],
  "approved_root": null,
  "check_sockets": true
}}"#,
            src = cargo_bin.display(),
            dev = dev,
            ino = ino
        );
        let json = plan_json(&argv_json, &dir_json);
        let plan: ExecutionPlan =
            serde_json::from_str(&json).expect("R5 plan JSON must deserialize");
        let dir = &plan.audited_dirs[0];
        assert_eq!(dir.allow_cargo_exception, None);
        assert!(plan.effective_cargo_exception(dir));
        plan.verify_pinned_mounts()
            .expect("R5 directory record with ro-bind-try cargo source verifies");
        let _ = std::fs::remove_dir_all(
            cargo_bin
                .parent()
                .and_then(Path::parent)
                .unwrap_or(&cargo_bin),
        );
    }

    #[test]
    fn r7_p2_6_pre_r6_json_with_writable_bind_infers_no_exception_and_fails() {
        // Pre-R6 record whose argv binds the same `.cargo/bin` with a writable
        // `--bind`: inference must be fail-closed (read_only && !writable is
        // false), so the credential rescan rejects the `.cargo` tree.
        let (cargo_bin, dev, ino) = r7_cargo_bin_fixture("f8-prer6-writable");
        let src = cargo_bin.to_string_lossy().into_owned();
        let argv_json =
            os_argv_json(&["--bind", &src, "/opt/r7-cargo/bin", "--", "cargo", "build"]);
        let json = plan_json(&argv_json, &dir_json_legacy(&cargo_bin, dev, ino));
        let plan: ExecutionPlan =
            serde_json::from_str(&json).expect("pre-R6 writable-bind JSON must deserialize");
        let dir = &plan.audited_dirs[0];
        assert_eq!(dir.allow_cargo_exception, None);
        assert!(
            !plan.effective_cargo_exception(dir),
            "a writable --bind of .cargo/bin must NOT infer the cargo exception"
        );
        let error = plan
            .verify_pinned_mounts()
            .expect_err("writable .cargo/bin bind must fail closed");
        let message = error.to_string();
        assert!(
            message.contains("credential"),
            "expected credential-scan rejection, got: {message}"
        );
        assert!(
            message.contains(".cargo") || message.contains("cargo"),
            "expected the cargo tree to be named, got: {message}"
        );
        let _ = std::fs::remove_dir_all(
            cargo_bin
                .parent()
                .and_then(Path::parent)
                .unwrap_or(&cargo_bin),
        );
    }

    #[test]
    fn r7_p2_6_explicit_some_false_overrides_argv_inference() {
        // An R6+ record carrying explicit `Some(false)` stays strict even when
        // the argv happens to use `--ro-bind` (the recorded flag wins).
        let (cargo_bin, dev, ino) = r7_cargo_bin_fixture("f8-explicit-false");
        let src = cargo_bin.to_string_lossy().into_owned();
        let argv_json = os_argv_json(&["--ro-bind", &src, "/opt/r7-cargo/bin", "--", "cargo"]);
        let dir_json = format!(
            r#"{{
  "src": "{src}",
  "dst": "/opt/r7-cargo/bin",
  "dev": {dev},
  "ino": {ino},
  "is_gate": true,
  "known_sockets": [],
  "shield_roots": [],
  "approved_root": null,
  "check_sockets": true,
  "allow_cargo_exception": false
}}"#,
            src = cargo_bin.display(),
            dev = dev,
            ino = ino
        );
        let json = plan_json(&argv_json, &dir_json);
        let plan: ExecutionPlan = serde_json::from_str(&json).unwrap();
        assert_eq!(plan.audited_dirs[0].allow_cargo_exception, Some(false));
        assert!(!plan.effective_cargo_exception(&plan.audited_dirs[0]));
        assert!(plan.verify_pinned_mounts().is_err());
        let _ = std::fs::remove_dir_all(
            cargo_bin
                .parent()
                .and_then(Path::parent)
                .unwrap_or(&cargo_bin),
        );
    }

    // ---- Codex R9 F1: `--flag=value` prefix validation in the scanner -----

    #[test]
    fn r9_f1_unknown_equals_prefix_stops_scan_and_blocks_slot_consumption() {
        // Exact R9 F1 fixture: an unknown self-contained `--unknown=value` at
        // index 0 must stop the arity scan at index 0. The following real
        // `--ro-bind /src /dst` window at indices 1..3 must NOT be recorded, so
        // neither mask-slot rewriting nor cargo-exception inference can
        // consume it (the pre-R9 `=` arm advanced past every `=` token
        // blindly and then walked index 1 as a recognized option).
        let argv = os_words(&["--unknown=value", "--ro-bind", "/src", "/dst"]);
        let scan = bwrap_option_positions(&argv, false);
        assert!(
            scan.options.is_empty(),
            "unknown `--flag=value` prefix must record no options: {:?}",
            scan.options
        );
        assert_eq!(scan.bwrap_dashdash, None);

        let mut rewrite_argv = argv.clone();
        let rewrite = rewrite_mask_slot_to_fd(
            &mut rewrite_argv,
            Path::new("/src"),
            Path::new("/dst"),
            7,
            false,
        );
        let error = rewrite.expect_err("rewrite must not locate the index-1 --ro-bind window");
        assert!(
            matches!(error, SandboxError::BackendValidation(_)),
            "expected BackendValidation for the missing slot, got {error:?}"
        );

        let dir = AuditedDir {
            src: PathBuf::from("/src"),
            dst: PathBuf::from("/opt/r9-f1/cargo-bin"),
            kind: AuditedSourceKind::LegacyDirectory,
            dev: 0,
            ino: 0,
            is_gate: true,
            known_sockets: Vec::new(),
            shield_roots: Vec::new(),
            approved_root: None,
            check_sockets: true,
            allow_cargo_exception: None,
        };
        let plan = ExecutionPlan {
            program: PathBuf::from("/usr/bin/bwrap"),
            argv,
            env: BTreeMap::new(),
            workdir: None,
            cgroup: None,
            notes: Vec::new(),
            pinned_mounts: Vec::new(),
            audited_dirs: vec![dir],
        };
        assert!(
            !plan.effective_cargo_exception(&plan.audited_dirs[0]),
            "cargo inference must not consume the --ro-bind at index 1 after the unknown =word"
        );
    }

    #[test]
    fn r9_f1_non_utf8_equals_word_stops_scan_at_index_zero() {
        use std::os::unix::ffi::OsStringExt;

        // Invalid UTF-8 inside the flag PREFIX: the UTF-8 gate rejects the arm
        // and the scan stops at index 0.
        let bad_prefix = OsString::from_vec(b"--f\xffoo=bar".to_vec());
        let argv = vec![
            bad_prefix,
            OsString::from("--ro-bind"),
            OsString::from("/src"),
            OsString::from("/dst"),
        ];
        let scan = bwrap_option_positions(&argv, false);
        assert!(
            scan.options.is_empty(),
            "non-UTF-8 prefix must stop the scan at index 0: {:?}",
            scan.options
        );
        assert_eq!(scan.bwrap_dashdash, None);

        // Invalid byte in the `=value` portion with an unknown ASCII prefix:
        // the prefix is valid UTF-8 but absent from the arity table, so the
        // table lookup fails and the scan stops at index 0 as well.
        let bad_value = OsString::from_vec(b"--unknown=\xffvalue".to_vec());
        let argv = vec![bad_value, OsString::from("--die-with-parent")];
        let scan = bwrap_option_positions(&argv, false);
        assert!(
            scan.options.is_empty(),
            "unknown prefix with raw value bytes must stop at index 0: {:?}",
            scan.options
        );

        // Positive boundary: a RECOGNIZED prefix is accepted even when the
        // embedded value carries raw non-UTF-8 bytes (the whole token is
        // passed through verbatim to bwrap; only the prefix grammar is
        // scanned). The scan then continues to the following option.
        let known_raw_value = OsString::from_vec(b"--hostname=\xffhost".to_vec());
        let argv = vec![known_raw_value, OsString::from("--die-with-parent")];
        let scan = bwrap_option_positions(&argv, false);
        assert_eq!(
            scan.options,
            vec![(0usize, "--hostname"), (1usize, "--die-with-parent")]
        );
    }

    #[test]
    fn r9_f1_known_equals_prefix_records_token_and_continues() {
        // Positive control for the validated `=` arm: a recognized
        // `--flag=value` token is recorded under its canonical name as a
        // single self-contained token and the scan advances to the next word.
        let argv = os_words(&[
            "--hostname=r9-host",
            "--ro-bind",
            "/r9-f1/ok-src",
            "/r9-f1/ok-dst",
        ]);
        let scan = bwrap_option_positions(&argv, false);
        assert_eq!(
            scan.options,
            vec![(0usize, "--hostname"), (1usize, "--ro-bind")]
        );
        assert_eq!(scan.bwrap_dashdash, None);
    }

    // ---- Codex R10: child-side mask fds, exact bind tokens, absolute
    // ---- scoped launchers, status draining, portable scratch, indices ----

    #[test]
    fn r10_f1_trampoline_script_shape_is_posix_and_dash_compatible() {
        let empty_env = BTreeMap::new();
        // The script shape is independent of the mask count: every spliced
        // window shares the single deterministic fd 3.
        let script = mask_trampoline_script(&empty_env);
        assert!(script.starts_with("[ -c /dev/null ] || exit 126\n"));
        assert!(script.contains("unset PWD OLDPWD _\n"));
        assert!(script.contains("if [ -n \"${SHLVL+x}\" ]; then"));
        // Every exec line carries the SAME single-digit redirection; the
        // dash-incompatible `exec 3</dev/null --` form must not appear.
        assert!(script.contains("exec 3</dev/null /usr/bin/env -u SHLVL -- \"$@\""));
        assert!(script.contains("exec 3</dev/null /bin/env -u SHLVL -- \"$@\""));
        assert!(script.contains("exec 3</dev/null \"$@\""));
        assert!(!script.contains("exec 3</dev/null --"));
        // Exactly three exec lines open fd 3 (two env fallbacks + final).
        assert_eq!(
            script.matches("3</dev/null").count(),
            3,
            "script:\n{script}"
        );
        // No multi-digit fd prefix may be emitted: dash 0.5.10 cannot parse
        // `10</dev/null` (it treats `10` as a command word).
        for fd in 4..=20 {
            assert!(
                !script.contains(&format!("{fd}</dev/null")),
                "script must not emit multi/single-other fd {fd} redirection:\n{script}"
            );
        }

        // All shell-injected keys explicit in the plan env: no unset line and
        // no SHLVL stripping block; the shared fd 3 redirection is unchanged.
        let mut full_env = BTreeMap::new();
        full_env.insert("PWD".to_string(), OsString::from("/work"));
        full_env.insert("OLDPWD".to_string(), OsString::from("/old"));
        full_env.insert("_".to_string(), OsString::from("/custom/underscore"));
        full_env.insert("SHLVL".to_string(), OsString::from("7"));
        full_env.insert("FOO".to_string(), OsString::from("bar"));
        let script_full = mask_trampoline_script(&full_env);
        assert!(!script_full.contains("unset "));
        assert!(!script_full.contains("SHLVL+x"));
        assert!(script_full.contains("exec 3</dev/null \"$@\""));
        assert_eq!(script_full.matches("3</dev/null").count(), 1);

        // SHLVL explicit but PWD/OLDPWD/_ absent: unset still emitted, the
        // SHLVL block omitted.
        let mut mixed = BTreeMap::new();
        mixed.insert("SHLVL".to_string(), OsString::from("3"));
        let script_mixed = mask_trampoline_script(&mixed);
        assert!(script_mixed.contains("unset PWD OLDPWD _\n"));
        assert!(!script_mixed.contains("${SHLVL+x}"));
        assert!(script_mixed.contains("exec 3</dev/null \"$@\""));
    }

    #[test]
    #[allow(clippy::too_many_lines)] // end-to-end shell contract with three phases
    fn r10_f1_trampoline_runs_under_dash_with_clean_env_and_shared_fd() {
        // Exact production invocation shape: `sh -c <script> _ <target>...`.
        let script = mask_trampoline_script(&BTreeMap::new());

        // (a) Clean-environment semantics: target is `/usr/bin/env` with no
        //     arguments; the empty plan env plus the script's unset/SHLVL
        //     stripping must yield an empty environment. This runs the
        //     generated script under the host `/bin/sh` (dash 0.5.10),
        //     proving the single-digit fd redirection parses and executes.
        let out = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(&script)
            .arg("_")
            .arg("/usr/bin/env")
            .env_clear()
            .output()
            .expect("run trampoline under /bin/sh");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.stdout.is_empty(),
            "trampoline leaked shell-injected env: {}",
            String::from_utf8_lossy(&out.stdout)
        );

        // (b) Preservation: explicit plan env reaches the target verbatim.
        //     PWD is set to the real cwd because dash rewrites a mismatched
        //     PWD to getcwd.
        let cwd = std::env::current_dir().expect("cwd");
        let mut preserved = BTreeMap::new();
        preserved.insert("PWD".to_string(), OsString::from(&cwd));
        preserved.insert("OLDPWD".to_string(), OsString::from("/old/pwd"));
        preserved.insert("_".to_string(), OsString::from("/custom/underscore"));
        preserved.insert("SHLVL".to_string(), OsString::from("7"));
        preserved.insert("R10_PRESERVE".to_string(), OsString::from("yes"));
        let script_p = mask_trampoline_script(&preserved);
        let out = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(&script_p)
            .arg("_")
            .arg("/usr/bin/env")
            .env_clear()
            .envs(&preserved)
            .output()
            .expect("run preservation trampoline");
        assert!(out.status.success());
        let env_out = String::from_utf8_lossy(&out.stdout);
        assert!(env_out.contains("R10_PRESERVE=yes"), "{env_out}");
        assert!(env_out.contains("OLDPWD=/old/pwd"), "{env_out}");
        assert!(env_out.contains("_=/custom/underscore"), "{env_out}");
        assert!(env_out.contains("SHLVL=7"), "{env_out}");
        assert!(
            env_out.contains(&format!("PWD={}", cwd.display())),
            "{env_out}"
        );

        // (c) Linux fd table: the target probe inherits the shared fd 3
        //     pointing at `/dev/null` and reading zero bytes. The same
        //     script must also work under bash when present. The repeated
        //     use of fd 3 across 12 bwrap windows is covered by the
        //     sandbox_plans real-bwrap integration test and the standalone
        //     shared-fd probe; here we only assert the descriptor contract.
        #[cfg(target_os = "linux")]
        {
            let probe = "link=$(readlink /proc/$$/fd/3 2>/dev/null) || link=MISSING; \
                         bytes=$(wc -c < /proc/$$/fd/3 2>/dev/null) || bytes=ERR; \
                         echo \"FD3_LINK=$link\"; echo \"FD3_BYTES=$bytes\"";
            let run_fd_probe = |interpreter: &str| {
                let out = std::process::Command::new(interpreter)
                    .arg("-c")
                    .arg(&script)
                    .arg("_")
                    .arg("/bin/sh")
                    .arg("-c")
                    .arg(probe)
                    .env_clear()
                    .output()
                    .unwrap_or_else(|e| panic!("run fd probe under {interpreter}: {e}"));
                assert!(
                    out.status.success(),
                    "{}",
                    String::from_utf8_lossy(&out.stderr)
                );
                let text = String::from_utf8_lossy(&out.stdout);
                assert!(
                    text.contains("FD3_LINK=/dev/null"),
                    "fd 3 target under {interpreter}: {text}"
                );
                assert!(
                    text.contains("FD3_BYTES=0"),
                    "fd 3 content under {interpreter}: {text}"
                );
            };
            run_fd_probe("/bin/sh");
            let bash_executable =
                std::fs::metadata("/bin/bash").is_ok_and(|meta| meta.mode() & 0o111 != 0);
            if bash_executable {
                run_fd_probe("/bin/bash");
            }
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)] // threaded stress harness
    fn r10_f1_concurrent_prepare_spawn_never_retains_or_leaks_mask_fds() {
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;

        // Probe shell scans its own fd table for any reference to a worker
        // scratch/mask path while workers prepare and spawn concurrently.
        let fd_list = (3..=31)
            .map(|fd| fd.to_string())
            .collect::<Vec<_>>()
            .join(" ");
        let probe = format!(
            "for fd in {fd_list}; do \
             link=$(readlink /proc/$$/fd/$fd 2>/dev/null || true); \
             case \"$link\" in *n252-r7b-stress*|*stress-mask*) echo \"LEAK:$fd=$link\";; \
             esac; done"
        );

        let stop_prober = Arc::new(AtomicBool::new(false));
        let prober_stop = stop_prober.clone();
        let prober = std::thread::spawn(move || {
            let mut leaks = Vec::new();
            let mut probes = 0u32;
            while !prober_stop.load(Ordering::Relaxed) && probes < 240 {
                probes += 1;
                let out = std::process::Command::new("/bin/sh")
                    .arg("-c")
                    .arg(&probe)
                    .output()
                    .expect("concurrent fd probe");
                let stdout = String::from_utf8_lossy(&out.stdout);
                if !stdout.trim().is_empty() {
                    leaks.push(stdout.into_owned());
                }
            }
            leaks
        });

        let threads = 8usize;
        let iterations = 12usize;
        let mut workers = Vec::new();
        for thread in 0..threads {
            workers.push(std::thread::spawn(move || {
                for iteration in 0..iterations {
                    let scratch = r7_scratch(&format!("stress-t{thread}-i{iteration}"));
                    let (mask, identity) = r7_mask_file(&scratch, "stress-mask");
                    let dst = PathBuf::from(format!("/r10-stress/{thread}/{iteration}/mask"));
                    let pin = mask_pin(mask.clone(), dst.clone(), identity, Some(0));
                    // Indexed triple at argv coordinate 0.
                    let argv = os_words(&[
                        "--ro-bind",
                        &mask.to_string_lossy(),
                        &dst.to_string_lossy(),
                        "--",
                        "/bin/true",
                    ]);
                    let plan = ExecutionPlan {
                        program: PathBuf::from("/bin/true"),
                        argv,
                        env: BTreeMap::new(),
                        workdir: None,
                        cgroup: None,
                        notes: Vec::new(),
                        pinned_mounts: vec![pin],
                        audited_dirs: Vec::new(),
                    };
                    let prepared = plan.prepare_launch().expect("stress prepare");
                    assert_eq!(prepared.pinned_mask_count(), 1);
                    assert_eq!(prepared.program(), Path::new("/bin/true"));
                    let target = prepared.target_args();
                    assert_eq!(target[0], OsStr::new("--perms"));
                    assert_eq!(target[3], OsStr::new("3"));
                    let status = prepared.status().expect("stress trampoline spawn");
                    assert!(status.success(), "stress trampoline chain must succeed");
                    let _ = std::fs::remove_dir_all(&scratch);
                }
            }));
        }
        for worker in workers {
            worker.join().expect("stress worker");
        }
        stop_prober.store(true, Ordering::Relaxed);
        let leaks = prober.join().expect("fd prober");
        assert!(
            leaks.is_empty(),
            "unrelated probes observed mask fd leaks: {leaks:?}"
        );

        // The parent test process itself must hold no stress mask descriptor.
        #[cfg(target_os = "linux")]
        {
            let entries = std::fs::read_dir("/proc/self/fd").expect("read /proc/self/fd");
            for entry in entries.flatten() {
                if let Ok(target) = std::fs::read_link(entry.path()) {
                    assert!(
                        !target.to_string_lossy().contains("n252-r7b-stress"),
                        "parent retains a stress mask fd: {target:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn r10_f4_status_drains_large_piped_stdout_and_stderr_without_deadlock() {
        let argv = os_words(&[
            "-c",
            "/usr/bin/head -c 300000 /dev/zero; /usr/bin/head -c 300000 /dev/zero >&2",
        ]);
        let plan = ExecutionPlan {
            program: PathBuf::from("/bin/sh"),
            argv,
            env: BTreeMap::new(),
            workdir: None,
            cgroup: None,
            notes: Vec::new(),
            pinned_mounts: Vec::new(),
            audited_dirs: Vec::new(),
        };
        let mut prepared = plan.prepare_launch().expect("prepare drain plan");
        prepared.stdout(Stdio::piped());
        prepared.stderr(Stdio::piped());
        let started = std::time::Instant::now();
        let status = prepared.status().expect("status with concurrent drains");
        assert!(status.success());
        assert!(
            started.elapsed().as_secs() < 30,
            "concurrent stream draining must not deadlock"
        );
    }

    #[test]
    #[allow(clippy::similar_names)] // `argv` vs `argv_rewrite` are the input/output pair
    fn r10_f2_equals_multi_operand_token_stops_scan_and_consumers() {
        // `--ro-bind=/x` is an arity-2 option in `=` form: the scan stops at
        // it and never consumes `/src` `/dst` as its operands.
        let argv = os_words(&["--ro-bind=/x", "/src", "/dst"]);
        let scan = bwrap_option_positions(&argv, false);
        assert!(
            scan.options.is_empty(),
            "scan must stop at the arity-2 `=` token: {scan:?}"
        );
        assert_eq!(scan.bwrap_dashdash, None);

        // The mask-slot consumer cannot locate a slot and must leave argv
        // untouched on error.
        let mut argv_rewrite = argv.clone();
        let error = rewrite_mask_slot_to_fd(
            &mut argv_rewrite,
            Path::new("/src"),
            Path::new("/dst"),
            3,
            false,
        )
        .expect_err("the `=` token must not be consumed as a --ro-bind slot");
        assert!(matches!(error, SandboxError::BackendValidation(_)));
        assert_eq!(
            argv_rewrite, argv,
            "failed rewrite must leave argv untouched"
        );

        // The cargo-exception inference must not read the following words as
        // the bind source.
        let dir = AuditedDir {
            src: PathBuf::from("/src"),
            dst: PathBuf::from("/dst"),
            kind: AuditedSourceKind::LegacyDirectory,
            dev: 0,
            ino: 0,
            is_gate: false,
            known_sockets: Vec::new(),
            shield_roots: Vec::new(),
            approved_root: None,
            check_sockets: true,
            allow_cargo_exception: None,
        };
        let plan = minimal_plan(argv.clone(), None);
        assert!(
            !plan.effective_cargo_exception(&dir),
            "a foreign `--ro-bind=` token must not infer a read-only cargo bind"
        );

        // An arity-3 `=` form (`--overlay=x`) stops the scan as well.
        let overlay = os_words(&["--overlay=x", "a", "b", "c"]);
        assert!(bwrap_option_positions(&overlay, false).options.is_empty());

        // Positive control: an arity-1 `=` form is recorded and a separate
        // `--ro-bind` window after it scans normally.
        let ok = os_words(&["--hostname=r10", "--ro-bind", "/a", "/b", "--"]);
        let scan_ok = bwrap_option_positions(&ok, false);
        assert_eq!(
            scan_ok.options,
            vec![(0usize, "--hostname"), (1usize, "--ro-bind")]
        );
        assert_eq!(scan_ok.bwrap_dashdash, Some(4));
    }

    #[test]
    fn r10_f3_relative_scoped_launchers_rejected_by_both_builders() {
        for program in [
            "./systemd-run",
            "bin/systemd-run",
            "../systemd-run",
            "systemd-run",
        ] {
            let plan = ExecutionPlan {
                program: PathBuf::from(program),
                argv: os_words(&["--user", "--scope", "--"]),
                env: BTreeMap::from([("PATH".to_string(), OsString::from("/usr/bin:/bin"))]),
                workdir: None,
                cgroup: Some(cgroup_plan("r10-rel-scope")),
                notes: Vec::new(),
                pinned_mounts: Vec::new(),
                audited_dirs: Vec::new(),
            };
            for builder_name in ["build_command", "prepare_launch"] {
                let result = if builder_name == "build_command" {
                    plan.build_command().map(|_| ())
                } else {
                    plan.prepare_launch().map(|_| ())
                };
                let error = result.expect_err(&format!(
                    "{program}: {builder_name} must reject a non-absolute scoped launcher"
                ));
                let message = error.to_string();
                assert!(
                    message.contains("unresolved bare launcher"),
                    "{program} {builder_name}: {message}"
                );
            }
        }

        // Positive control: an absolute scoped launcher passes both builders.
        let absolute = ExecutionPlan {
            program: PathBuf::from("/usr/bin/systemd-run"),
            argv: os_words(&["--user", "--scope", "--"]),
            env: BTreeMap::new(),
            workdir: None,
            cgroup: Some(cgroup_plan("r10-abs-scope")),
            notes: Vec::new(),
            pinned_mounts: Vec::new(),
            audited_dirs: Vec::new(),
        };
        assert!(absolute.build_command().is_ok());
        assert!(absolute.prepare_launch().is_ok());
    }

    #[test]
    fn r10_f8_overflowing_deserialized_argv_index_is_validation_error_without_panic() {
        let scratch = r7_scratch("f8-overflow");
        let (mask, identity) = r7_mask_file(&scratch, "mask");
        let dst = PathBuf::from("/r10-f8/mask");
        for bad_index in [usize::MAX, usize::MAX - 1] {
            let pin = mask_pin(mask.clone(), dst.clone(), identity, Some(bad_index));
            let argv = os_words(&[
                "--ro-bind",
                &mask.to_string_lossy(),
                &dst.to_string_lossy(),
                "--",
                "/bin/true",
            ]);
            let plan = ExecutionPlan {
                program: PathBuf::from("/usr/bin/bwrap"),
                argv,
                env: BTreeMap::new(),
                workdir: None,
                cgroup: None,
                notes: Vec::new(),
                pinned_mounts: vec![pin],
                audited_dirs: Vec::new(),
            };
            let error = plan
                .prepare_launch()
                .expect_err("overflow argv_index must be a typed validation error");
            assert!(
                matches!(error, SandboxError::BackendValidation(_)),
                "expected BackendValidation, got {error:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&scratch);
    }
}

/// Codex R8 P1-2 launch-guard and P2-3 implicit-workload-boundary coverage.
#[cfg(all(test, unix))]
mod r8_backend_tests {
    use super::*;

    fn r8_os_words(words: &[&str]) -> Vec<OsString> {
        words.iter().map(|word| OsString::from(*word)).collect()
    }

    fn r8_cgroup() -> CgroupV2Plan {
        CgroupV2Plan {
            scope_name: "r8-guard-scope".to_string(),
            properties: Vec::new(),
            delegated: false,
            slice: None,
        }
    }

    fn r8_legacy_cargo_dir(src: &str) -> AuditedDir {
        AuditedDir {
            src: PathBuf::from(src),
            dst: PathBuf::from("/opt/r8-cargo/bin"),
            kind: AuditedSourceKind::LegacyDirectory,
            dev: 0,
            ino: 0,
            is_gate: true,
            known_sockets: Vec::new(),
            shield_roots: Vec::new(),
            approved_root: None,
            check_sockets: true,
            allow_cargo_exception: None,
        }
    }

    // ---- R8 P1-2: unresolved bare scoped launcher guard --------------------

    #[test]
    fn r8_p1_2_scoped_bare_unresolved_plan_is_rejected_by_both_builders() {
        // A cgroup-scoped plan whose program is a bare word absent from the
        // hardcoded defpath and whose env omits PATH must fail in BOTH command
        // builders with BackendValidation BEFORE any Command is constructed.
        let plan = ExecutionPlan {
            program: PathBuf::from("nonexistent-systemd-run-r8"),
            argv: r8_os_words(&["--user", "--scope", "--"]),
            env: BTreeMap::new(),
            workdir: None,
            cgroup: Some(r8_cgroup()),
            notes: Vec::new(),
            pinned_mounts: Vec::new(),
            audited_dirs: Vec::new(),
        };

        let build_err = plan
            .build_command()
            .expect_err("build_command must reject the unresolved bare scoped launcher");
        let build_msg = build_err.to_string();
        assert!(
            build_msg.contains("unresolved bare launcher"),
            "build_command error must name the guard: {build_msg}"
        );

        let prepare_err = plan
            .prepare_launch()
            .expect_err("prepare_launch must reject the unresolved bare scoped launcher");
        let prepare_msg = prepare_err.to_string();
        assert!(
            prepare_msg.contains("unresolved bare launcher"),
            "prepare_launch error must name the guard: {prepare_msg}"
        );
    }

    #[test]
    fn r8_p1_2_guard_does_not_fire_for_absolute_explicit_path_or_unscoped() {
        // Codex R9 F3 rewrote the old "explicit PATH makes a bare scoped
        // launcher acceptable" expectation: the guard now rejects EVERY bare
        // cgroup-scoped program regardless of the plan PATH state (the
        // planner must resolve systemd-run to an absolute path). The positive
        // controls that remain are: an absolute resolved scoped launcher and
        // an unscoped bare `bwrap` plan, both of which build and prepare.
        let absolute = ExecutionPlan {
            program: PathBuf::from("/usr/bin/systemd-run"),
            argv: r8_os_words(&["--user", "--scope"]),
            env: BTreeMap::new(),
            workdir: None,
            cgroup: Some(r8_cgroup()),
            notes: Vec::new(),
            pinned_mounts: Vec::new(),
            audited_dirs: Vec::new(),
        };
        assert!(absolute.build_command().is_ok(), "absolute program passes");
        assert!(
            absolute.prepare_launch().is_ok(),
            "absolute program prepares"
        );

        // A bare scoped `systemd-run` with an explicit real PATH is now
        // REJECTED by both builders (R9 F3); the exhaustive PATH matrix lives
        // in `r9_f3_bare_scoped_guard_fires_for_every_path_state`.
        let explicit_path = ExecutionPlan {
            program: PathBuf::from("systemd-run"),
            argv: r8_os_words(&["--user", "--scope"]),
            env: BTreeMap::from([("PATH".to_string(), OsString::from("/usr/bin"))]),
            workdir: None,
            cgroup: Some(r8_cgroup()),
            notes: Vec::new(),
            pinned_mounts: Vec::new(),
            audited_dirs: Vec::new(),
        };
        let build_err = explicit_path
            .build_command()
            .expect_err("R9 F3: bare scoped launcher with explicit PATH must be rejected");
        assert!(
            build_err.to_string().contains("unresolved bare launcher"),
            "guard must name the bare launcher: {build_err}"
        );
        let prepare_err = explicit_path
            .prepare_launch()
            .expect_err("R9 F3: bare scoped launcher with explicit PATH must not prepare");
        assert!(
            prepare_err.to_string().contains("unresolved bare launcher"),
            "guard must name the bare launcher: {prepare_err}"
        );

        let unscoped = ExecutionPlan {
            program: PathBuf::from("bwrap"),
            argv: r8_os_words(&["--die-with-parent"]),
            env: BTreeMap::new(),
            workdir: None,
            cgroup: None,
            notes: Vec::new(),
            pinned_mounts: Vec::new(),
            audited_dirs: Vec::new(),
        };
        assert!(
            unscoped.build_command().is_ok(),
            "unscoped bwrap plans are not subject to the systemd launcher guard"
        );
        assert!(
            unscoped.prepare_launch().is_ok(),
            "unscoped bare bwrap plan prepares (no cgroup guard)"
        );
    }

    #[test]
    fn r9_f3_bare_scoped_guard_fires_for_every_path_state() {
        // Codex R9 F3: the unconditional bare-scoped guard must fire on BOTH
        // builders for every plan PATH state named in the finding: key absent,
        // empty string, colon-only, a missing directory, a colon list with a
        // missing entry, and a real directory. None of these may let a bare
        // `systemd-run` reach Command construction.
        let path_states: Vec<Option<&str>> = vec![
            None,
            Some(""),
            Some(":"),
            Some("/missing-r9-f3-path"),
            Some(":/missing-r9-f3-path"),
            Some("/usr/bin"),
        ];
        for path_state in path_states {
            let mut env = BTreeMap::new();
            if let Some(value) = path_state {
                env.insert("PATH".to_string(), OsString::from(value));
            }
            let plan = ExecutionPlan {
                program: PathBuf::from("systemd-run"),
                argv: r8_os_words(&["--user", "--scope", "--"]),
                env,
                workdir: None,
                cgroup: Some(r8_cgroup()),
                notes: Vec::new(),
                pinned_mounts: Vec::new(),
                audited_dirs: Vec::new(),
            };
            let label = match path_state {
                None => "PATH absent".to_string(),
                Some(value) => format!("PATH={value:?}"),
            };
            let build_err = plan.build_command().expect_err(&format!(
                "{label}: build_command must reject the bare scoped launcher"
            ));
            assert!(
                build_err.to_string().contains("unresolved bare launcher"),
                "{label}: build error must name the guard: {build_err}"
            );
            let prepare_err = plan.prepare_launch().expect_err(&format!(
                "{label}: prepare_launch must reject the bare scoped launcher"
            ));
            assert!(
                prepare_err.to_string().contains("unresolved bare launcher"),
                "{label}: prepare error must name the guard: {prepare_err}"
            );
        }
    }

    // ---- R8 P2-3: scanner stops at the implicit workload boundary ----------

    #[test]
    fn r8_p2_3_scanner_stops_at_implicit_slash_command() {
        // No explicit bwrap `--`: after the real `--ro-bind` triple the
        // implicit workload command `/bin/echo` ends the option stream; the
        // trailing `--ro-bind <same pair>` is a workload argument and must not
        // be recorded as a bwrap option.
        let argv = r8_os_words(&[
            "--ro-bind",
            "/r8/src",
            "/r8/dst",
            "/bin/echo",
            "--ro-bind",
            "/r8/src",
            "/r8/dst",
        ]);
        let scan = super::bwrap_option_positions(&argv, false);
        let recorded: Vec<(usize, &str)> = scan
            .options
            .iter()
            .map(|(index, name)| (*index, *name))
            .collect();
        assert_eq!(recorded, vec![(0, "--ro-bind")]);
        assert_eq!(scan.bwrap_dashdash, None);
    }

    #[test]
    fn r8_p2_3_scanner_stops_at_bare_env_assignment() {
        // A bare `FOO=bar` workload token (no leading dash) stops the scan
        // BEFORE the `--flag=value` arm; the later `--ro-bind` is workload
        // argv and is not recorded.
        let argv = r8_os_words(&[
            "--die-with-parent",
            "FOO=bar",
            "--ro-bind",
            "/r8/src",
            "/r8/dst",
        ]);
        let scan = super::bwrap_option_positions(&argv, false);
        let recorded: Vec<(usize, &str)> = scan
            .options
            .iter()
            .map(|(index, name)| (*index, *name))
            .collect();
        assert_eq!(recorded, vec![(0, "--die-with-parent")]);
        assert_eq!(scan.bwrap_dashdash, None);
    }

    #[test]
    fn r8_p2_3_scanner_boundary_works_after_systemd_separator() {
        // Scoped layout: the scan starts after the systemd `--` + bwrap word;
        // the implicit `/bin/echo` boundary still halts before the workload
        // decoy `--ro-bind`.
        let argv = r8_os_words(&[
            "--unit",
            "r8-scope",
            "--",
            "/usr/bin/bwrap",
            "--ro-bind",
            "/r8/src",
            "/r8/dst",
            "/bin/echo",
            "--ro-bind",
            "/r8/ws",
            "/r8/wd",
        ]);
        let scan = super::bwrap_option_positions(&argv, true);
        let recorded: Vec<(usize, &str)> = scan
            .options
            .iter()
            .map(|(index, name)| (*index, *name))
            .collect();
        assert_eq!(recorded, vec![(4, "--ro-bind")]);
        assert_eq!(scan.bwrap_dashdash, None);
    }

    #[test]
    fn r8_p2_3_scanner_unknown_option_halts_before_later_options() {
        // Conservative None arm: an unknown dash option ends the scan rather
        // than guessing its arity and reaching later known mount options.
        let argv = r8_os_words(&[
            "--die-with-parent",
            "--totally-unknown-r8",
            "--ro-bind",
            "/r8/src",
            "/r8/dst",
        ]);
        let scan = super::bwrap_option_positions(&argv, false);
        let indices: Vec<usize> = scan.options.iter().map(|(index, _)| *index).collect();
        assert_eq!(indices, vec![0]);
    }

    #[test]
    fn r8_p2_3_mask_rewrite_chooses_real_slot_before_echo_boundary() {
        // The legacy index-less rewrite must match the LEADING real
        // `--ro-bind` triple (the only one the scanner sees). The trailing
        // identical triple after the implicit `/bin/echo` is a workload
        // argument and must survive byte-for-byte; exactly one fd splice.
        let src = PathBuf::from("/r8-p2-3/mask-src");
        let dst = PathBuf::from("/r8-p2-3/mask-dst");
        let mut argv = r8_os_words(&[
            "--ro-bind",
            "/r8-p2-3/mask-src",
            "/r8-p2-3/mask-dst",
            "/bin/echo",
            "--ro-bind",
            "/r8-p2-3/mask-src",
            "/r8-p2-3/mask-dst",
        ]);
        super::rewrite_mask_slot_to_fd(&mut argv, &src, &dst, 42, false)
            .expect("the leading real --ro-bind slot must rewrite");
        let words: Vec<String> = argv
            .iter()
            .map(|word| word.to_string_lossy().into_owned())
            .collect();
        assert_eq!(words[0], "--perms");
        assert_eq!(words[1], "0444");
        assert_eq!(words[2], "--ro-bind-data");
        assert_eq!(words[3], "42");
        assert_eq!(words[4], "/r8-p2-3/mask-dst");
        // Implicit command and the trailing workload decoy triple intact.
        assert_eq!(words[5], "/bin/echo");
        assert_eq!(words[6], "--ro-bind");
        assert_eq!(words[7], "/r8-p2-3/mask-src");
        assert_eq!(words[8], "/r8-p2-3/mask-dst");
        assert_eq!(
            words
                .iter()
                .filter(|w| w.as_str() == "--ro-bind-data")
                .count(),
            1
        );
        assert_eq!(
            words.iter().filter(|w| w.as_str() == "--ro-bind").count(),
            1,
            "only the trailing workload decoy --ro-bind may remain"
        );
    }

    #[test]
    fn r8_p2_3_mask_rewrite_stops_at_bare_assignment_boundary() {
        // Same guarantee with a bare `FOO=bar` boundary token.
        let src = PathBuf::from("/r8-p2-3/mask-src-2");
        let dst = PathBuf::from("/r8-p2-3/mask-dst-2");
        let mut argv = r8_os_words(&[
            "--ro-bind",
            "/r8-p2-3/mask-src-2",
            "/r8-p2-3/mask-dst-2",
            "FOO=bar",
            "--ro-bind",
            "/r8-p2-3/mask-src-2",
            "/r8-p2-3/mask-dst-2",
        ]);
        super::rewrite_mask_slot_to_fd(&mut argv, &src, &dst, 7, false)
            .expect("leading slot rewrites across the FOO=bar boundary");
        let words: Vec<String> = argv
            .iter()
            .map(|word| word.to_string_lossy().into_owned())
            .collect();
        assert_eq!(words[2], "--ro-bind-data");
        assert_eq!(words[3], "7");
        assert_eq!(words[5], "FOO=bar");
        assert_eq!(words[6], "--ro-bind");
        assert_eq!(
            words
                .iter()
                .filter(|w| w.as_str() == "--ro-bind-data")
                .count(),
            1
        );
        assert_eq!(
            words.iter().filter(|w| w.as_str() == "--ro-bind").count(),
            1
        );
    }

    #[test]
    fn r8_p2_3_cargo_exception_ignores_trailing_bind_after_echo() {
        // Inference for a legacy (None flag) cargo dir sees only the leading
        // read-only `--ro-bind`; the trailing writable `--bind <same src>`
        // is a workload argument after the implicit `/bin/echo` and must not
        // flip the inference to fail-closed false.
        let src = "/r8-p2-3/cargo-bin-echo";
        let plan = ExecutionPlan {
            program: PathBuf::from("/usr/bin/bwrap"),
            argv: r8_os_words(&[
                "--ro-bind",
                src,
                "/opt/r8-cargo/bin",
                "/bin/echo",
                "--bind",
                src,
                "/workload/cargo-bin",
            ]),
            env: BTreeMap::new(),
            workdir: None,
            cgroup: None,
            notes: Vec::new(),
            pinned_mounts: Vec::new(),
            audited_dirs: vec![r8_legacy_cargo_dir(src)],
        };
        let dir = &plan.audited_dirs[0];
        assert!(
            plan.effective_cargo_exception(dir),
            "leading --ro-bind before /bin/echo grants the cargo exception; \
             the trailing workload --bind must be ignored"
        );
    }

    #[test]
    fn r8_p2_3_cargo_exception_ignores_trailing_bind_after_assignment() {
        // Same boundary via a bare `FOO=bar` token.
        let src = "/r8-p2-3/cargo-bin-env";
        let plan = ExecutionPlan {
            program: PathBuf::from("/usr/bin/bwrap"),
            argv: r8_os_words(&[
                "--ro-bind",
                src,
                "/opt/r8-cargo/bin",
                "FOO=bar",
                "--bind",
                src,
                "/workload/cargo-bin",
            ]),
            env: BTreeMap::new(),
            workdir: None,
            cgroup: None,
            notes: Vec::new(),
            pinned_mounts: Vec::new(),
            audited_dirs: vec![r8_legacy_cargo_dir(src)],
        };
        let dir = &plan.audited_dirs[0];
        assert!(
            plan.effective_cargo_exception(dir),
            "leading --ro-bind before FOO=bar grants the cargo exception; \
             the trailing workload --bind must be ignored"
        );
    }
}
