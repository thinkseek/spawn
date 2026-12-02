//! Bubblewrap (`bwrap`) backend planner with optional `systemd-run` cgroup v2 wrapper.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, MetadataExt};

use crate::backend::{
    AuditedDir, AuditedSourceKind, ExecutionPlan, PinnedMount, PinnedMountKind, SandboxBackend,
    SandboxError,
};
use crate::isolation::{NetworkPolicy, SeccompProfile};
use crate::profile::{
    MountSpec, SandboxProfile, audit_gate_bind_source_with_mode, canonicalize_lenient,
    normalize_abs_path, resolve_link_target, validate_trusted_ancestor_chain,
    validate_unix_socket_source,
};

/// Environment variable names permitted in [`BwrapBackend::systemd_user_env`].
///
/// These are exactly the variables the outer `systemd-run --user --scope`
/// launcher needs to locate and talk to the per-user systemd bus. No secret
/// or arbitrary environment key may be injected through this tier.
const SYSTEMD_USER_ENV_KEYS: &[&str] = &["XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS", "PATH"];

/// Bubblewrap (`bwrap`) backend unifying `engine_view`, `sandbox.sh`, and `gate.sh`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BwrapBackend {
    /// Path to `bwrap` executable.
    pub bwrap_program: PathBuf,
    /// Optional path to `systemd-run` when cgroup v2 limits or delegation are active.
    pub systemd_run_program: PathBuf,
    /// Wrap the bwrap argv in `systemd-run --user --scope` when a cgroup plan
    /// exists. When `false`, any requested resource limit is rejected fail-closed
    /// because plain bwrap cannot enforce cgroup v2 properties.
    pub systemd_scope: bool,
    /// Environment handed ONLY to the outer `systemd-run` launcher when a
    /// cgroup plan is compiled (so `systemd-run --user` can reach the user
    /// bus). Keys are restricted to the private `SYSTEMD_USER_ENV_KEYS`
    /// allowlist; values are native [`OsString`] and must not contain NUL. The
    /// inner bwrap workload gets `--unsetenv` for the two bus keys unless the
    /// profile sets them.
    pub systemd_user_env: BTreeMap<String, OsString>,
}

impl Default for BwrapBackend {
    fn default() -> Self {
        Self {
            bwrap_program: PathBuf::from("bwrap"),
            systemd_run_program: PathBuf::from("systemd-run"),
            systemd_scope: true,
            systemd_user_env: BTreeMap::new(),
        }
    }
}

impl BwrapBackend {
    /// Set the outer `systemd-run --user` connection environment.
    ///
    /// See [`BwrapBackend::systemd_user_env`] for the key allowlist and the
    /// inner-sandbox unsetenv contract. The map is validated at plan time by
    /// the private `validate_systemd_user_env` helper.
    #[must_use]
    pub fn with_systemd_user_env(mut self, env: BTreeMap<String, OsString>) -> Self {
        self.systemd_user_env = env;
        self
    }

    /// Validate [`BwrapBackend::systemd_user_env`]: every key must be one of
    /// [`SYSTEMD_USER_ENV_KEYS`] and every value must be NUL-free.
    fn validate_systemd_user_env(&self) -> Result<(), SandboxError> {
        for (key, value) in &self.systemd_user_env {
            if !SYSTEMD_USER_ENV_KEYS.iter().any(|allowed| allowed == key) {
                return Err(SandboxError::InvalidPath {
                    path: key.clone(),
                    reason: format!(
                        "systemd_user_env key `{key}` is not allowed; only {} may be passed to \
                         the outer systemd-run launcher",
                        SYSTEMD_USER_ENV_KEYS.join(", ")
                    ),
                });
            }
            if value.as_os_str().as_encoded_bytes().contains(&0) {
                return Err(SandboxError::SecretEnvLeak { key: key.clone() });
            }
        }
        Ok(())
    }
}

impl SandboxBackend for BwrapBackend {
    fn name(&self) -> &'static str {
        "bwrap"
    }

    #[allow(clippy::too_many_lines)] // R6 systemd wrap/cgroup + mount contract grew the planner state machine
    fn plan(&self, profile: &SandboxProfile) -> Result<ExecutionPlan, SandboxError> {
        if profile.command.is_empty() {
            return Err(SandboxError::BackendValidation(
                "sandbox command cannot be empty".to_string(),
            ));
        }
        // `LimitNOFILE=` is a systemd *service* property: `systemd-run
        // --user --scope` rejects it for transient scopes, and plain bwrap
        // has no rlimit flag for RLIMIT_NOFILE. Fail closed before compiling
        // anything instead of silently dropping the requested descriptor cap.
        if profile.limits.nofile_limit.is_some() {
            return Err(SandboxError::UnsupportedOnHost(
                "ResourceLimits.nofile_limit is not enforceable by the bwrap \
                 backend: `systemd-run --scope` rejects `LimitNOFILE=` (a \
                 .service-only property) and bwrap cannot set RLIMIT_NOFILE; \
                 remove nofile_limit or enforce the descriptor limit in the \
                 process launcher"
                    .to_string(),
            ));
        }
        // P2-2 (Codex R3): named cgroup subtree delegation is not provisioned
        // by this planner. Reject before emitting any argv rather than
        // producing a `Delegate=yes` property for a subtree that does not
        // exist. `ResourceLimits::compile_cgroup_plan` applies the same rule.
        if let Some(subtree) = &profile.limits.delegate_cgroup_subtree {
            return Err(SandboxError::UnsupportedOnHost(format!(
                "named cgroup subtree delegation (`delegate_cgroup_subtree = \
                 Some({subtree:?})`) is not implemented: the planner cannot \
                 provision the delegated subtree; remove the delegate request \
                 or use a backend that creates and delegates the cgroup"
            )));
        }
        // P2-2 (Codex R4): the outer systemd-run connection env is a strict
        // key allowlist; validate it before compiling anything.
        self.validate_systemd_user_env()?;
        let workdir = match &profile.workdir {
            Some(dir) => Some(normalize_abs_path(dir)?),
            None => None,
        };
        profile.env.validate()?;
        ensure_isolation_supported(profile)?;

        let has_writable = profile
            .mounts
            .iter()
            .any(|m| matches!(m, MountSpec::RwBind { .. } | MountSpec::Tmpfs { .. }));
        if !has_writable {
            return Err(SandboxError::MissingWritableRoot);
        }

        // Compile the cgroup plan early so the env tiering and the scope
        // wrapper decision are known while emitting argv. Plain bwrap has no
        // cgroup enforcement; a limit field without the systemd scope wrapper
        // must fail closed rather than silently ignore it.
        if !self.systemd_scope && profile.limits.has_any_limit() {
            return Err(SandboxError::UnsupportedOnHost(
                "resource limits require the systemd-run scope wrapper \
                 (BwrapBackend.systemd_scope = true); direct bwrap cannot enforce cgroup limits"
                    .to_string(),
            ));
        }
        let cgroup = profile.limits.compile_cgroup_plan(&profile.name)?;
        // P2-2: the validated systemd user-bus env reaches ONLY the outer
        // launcher (ExecutionPlan.env is applied with env_clear to the
        // top-level Command). Without a cgroup wrapper there is no
        // systemd-run and the plan env stays empty.
        let plan_env = if cgroup.is_some() {
            self.systemd_user_env.clone()
        } else {
            BTreeMap::new()
        };

        // Mount-order/layout contract evaluated as a sequential stream state
        // machine FIRST: it works from the RAW destination spellings and
        // resolves `..` left-to-right after earlier symlink aliases expand
        // (Codex R6 P1-2), so a bind at `/a/../shield` through `/a ->
        // /dst/child` is adjudicated against the kernel-order form
        // `/dst/shield` before emission's strict lexical `..` guard. The
        // check is a pure profile validation and does not depend on the
        // emitted words.
        validate_final_mount_layout(&profile.mounts)?;

        // Native OsString argv end-to-end: paths with arbitrary (non-UTF-8)
        // bytes are never rounded through `to_string_lossy` in argv construction.
        // Emission also validates and records identity pins for MaskFile and
        // UnixSocketBind sources.
        let mut bwrap_args = Vec::new();
        let mut pinned_mounts = emit_mount_args_os(&profile.mounts, &mut bwrap_args)?;

        // Host-socket masking: refuse inherited-network + mask (abstract
        // sockets), refuse wholesale root binds, enforce the allow list for
        // typed socket pins, classify every generic source before walking,
        // and recursively audit every directory tree for unallowlisted
        // sockets. Returns the audited directory records for launch re-check.
        let audited_dirs = enforce_socket_mask(profile)?;
        // P1-2: gate profiles may be mutated after the preset constructor
        // ran; repeat the full credential/symlink/source audit on every
        // final non-FHS generic bind.
        audit_gate_mount_sources(profile)?;

        append_isolation_args(profile, &mut bwrap_args);
        if profile.env.clear_env {
            bwrap_args.push(OsString::from("--clearenv"));
        }
        for key in &profile.env.unset_vars {
            bwrap_args.push(OsString::from("--unsetenv"));
            bwrap_args.push(OsString::from(key));
        }
        // Codex R5 P2-1: every variable carried in the OUTER systemd-run
        // connection environment (`plan_env`, the validated allowlisted map
        // handed to the top-level launcher via `ExecutionPlan.env`) must be
        // stripped from the inner bwrap workload unless the profile itself
        // explicitly unsets or sets that key. The R4 block only hardcoded the
        // two D-Bus bus keys, so any additional outer key (for example the
        // host user's `PATH`) could reach the sandboxed process through
        // environment inheritance. `BTreeMap` iteration is sorted, making the
        // emitted argv deterministic. When the profile sets `clear_env`, the
        // `--clearenv` word above already removes every inherited variable.
        if cgroup.is_some() && !profile.env.clear_env {
            for key in plan_env.keys() {
                let already_unset = profile.env.unset_vars.iter().any(|k| k == key);
                let explicitly_set = profile.env.vars.contains_key(key);
                if already_unset || explicitly_set {
                    continue;
                }
                bwrap_args.push(OsString::from("--unsetenv"));
                bwrap_args.push(OsString::from(key));
            }
        }
        for (key, val) in &profile.env.vars {
            bwrap_args.push(OsString::from("--setenv"));
            bwrap_args.push(OsString::from(key));
            bwrap_args.push(val.clone());
        }
        if let Some(dir) = &workdir {
            bwrap_args.push(OsString::from("--chdir"));
            bwrap_args.push(dir.as_os_str().to_owned());
        }
        bwrap_args.push(OsString::from("--"));
        bwrap_args.extend(profile.command.iter().cloned().map(OsString::from));

        let (program, argv) = wrap_with_systemd(
            self,
            cgroup.as_ref(),
            &plan_env,
            bwrap_args,
            &mut pinned_mounts,
        );

        Ok(ExecutionPlan {
            program,
            argv,
            env: plan_env,
            workdir: profile.workdir.clone(),
            cgroup,
            // Every requested control is either compiled into argv above or
            // rejected by `ensure_isolation_supported` / the mount enforcement
            // passes; there are no notes-only enforcement claims.
            notes: Vec::new(),
            pinned_mounts,
            audited_dirs,
        })
    }
}

/// Reject isolation requests that this planner cannot compile into real
/// bwrap enforcement.
///
/// The bwrap argv stream emitted here covers PID namespace, parent-death
/// signaling, user namespace mapping, terminal-session isolation
/// (`--new-session`), and network namespace mode. Host Unix-socket masking is
/// compiled by [`enforce_socket_mask`] (FHS root set, shield ordering, socket
/// audit and pinned socket binds). Landlock rules, seccomp-BPF profiles, and
/// `PR_SET_DUMPABLE` are NOT emitted by this planner; accepting them would
/// produce a plan that looks isolated while the control is absent, so the
/// plan fails closed with [`SandboxError::UnsupportedOnHost`].
fn ensure_isolation_supported(profile: &SandboxProfile) -> Result<(), SandboxError> {
    let isolation = &profile.isolation;
    if isolation.landlock.enabled {
        return Err(SandboxError::UnsupportedOnHost(
            "Landlock rules are not compiled into the bwrap plan; use a backend \
             that applies Landlock or disable `landlock.enabled`"
                .to_string(),
        ));
    }
    if isolation.seccomp != SeccompProfile::Disabled {
        return Err(SandboxError::UnsupportedOnHost(format!(
            "seccomp profile `{:?}` is not compiled into the bwrap plan; bwrap \
             does not emit a seccomp-BPF filter from this planner",
            isolation.seccomp
        )));
    }
    if isolation.undumpable {
        return Err(SandboxError::UnsupportedOnHost(
            "non-dumpable (`PR_SET_DUMPABLE=0`) is not compiled into the bwrap \
             plan; disable `undumpable` or use a backend that sets it"
                .to_string(),
        ));
    }
    if isolation.network == NetworkPolicy::HostLoopbackRelayOnly {
        return Err(SandboxError::UnsupportedOnHost(
            "HostLoopbackRelayOnly network mode is not compiled into the bwrap \
             plan (the relay is a host-side policy, not a bwrap flag); use \
             LoopbackOnly or Inherited"
                .to_string(),
        ));
    }
    Ok(())
}

/// Validate and serialize `mounts` into native bubblewrap CLI arguments
/// ([`OsString`], so non-UTF-8 paths are preserved byte-for-byte).
///
/// Every path is lexically normalized through
/// [`crate::profile::normalize_abs_path`] so equivalent spellings
/// (`//`, `/./`, `/foo//bar`) cannot bypass root checks. Writable binds onto
/// the normalized root `/` are refused. [`MountSpec::MaskFile`] sources are
/// validated by [`validate_mask_file_checked`] and
/// [`MountSpec::UnixSocketBind`] sources by the private
/// `validate_unix_socket_source` helper; both produce an identity-pinned
/// [`PinnedMount`] that [`ExecutionPlan::verify_pinned_mounts`] re-checks
/// before launch.
///
/// Returns the pins in mount order (one per MaskFile/UnixSocketBind).
#[allow(clippy::too_many_lines)] // mount-kind stream with identity pins and R6 colliding slots
pub fn emit_mount_args_os(
    mounts: &[MountSpec],
    args: &mut Vec<OsString>,
) -> Result<Vec<PinnedMount>, SandboxError> {
    let mut pins = Vec::new();
    for mount in mounts {
        match mount {
            MountSpec::RoBind { src, dst } => {
                let s = normalize_abs_path(src)?;
                let d = normalize_abs_path(dst)?;
                args.push(OsString::from("--ro-bind"));
                args.push(s.into_os_string());
                args.push(d.into_os_string());
            }
            MountSpec::RoBindTry { src, dst } => {
                let s = normalize_abs_path(src)?;
                let d = normalize_abs_path(dst)?;
                args.push(OsString::from("--ro-bind-try"));
                args.push(s.into_os_string());
                args.push(d.into_os_string());
            }
            MountSpec::RwBind { src, dst } => {
                let s = normalize_abs_path(src)?;
                let d = normalize_abs_path(dst)?;
                if d.as_os_str() == "/" {
                    return Err(SandboxError::InvalidPath {
                        path: "/".to_string(),
                        reason: "refusing writable mount of `/` root (normalized destination)"
                            .to_string(),
                    });
                }
                args.push(OsString::from("--bind"));
                args.push(s.into_os_string());
                args.push(d.into_os_string());
            }
            MountSpec::Dir { dst } => {
                let d = normalize_abs_path(dst)?;
                args.push(OsString::from("--dir"));
                args.push(d.into_os_string());
            }
            MountSpec::RemountRo { dst } => {
                let d = normalize_abs_path(dst)?;
                args.push(OsString::from("--remount-ro"));
                args.push(d.into_os_string());
            }
            MountSpec::Tmpfs { dst, size_bytes } => {
                let d = normalize_abs_path(dst)?;
                if let Some(sz) = size_bytes {
                    args.push(OsString::from("--size"));
                    args.push(OsString::from(sz.to_string()));
                }
                args.push(OsString::from("--tmpfs"));
                args.push(d.into_os_string());
            }
            MountSpec::MaskFile { empty_file, dst } => {
                let (empty, metadata) = validate_mask_file_checked(empty_file)?;
                let d = normalize_abs_path(dst)?;
                // Record the exact index of this triple's `--ro-bind` token in
                // the emitted vector so launch can splice THIS slot even when
                // an earlier generic bind shares the same `(src, dst)` pair
                // (Codex R6 P1-1).
                let slot = args.len();
                args.push(OsString::from("--ro-bind"));
                args.push(empty.as_os_str().to_owned());
                args.push(d.as_os_str().to_owned());
                pins.push(pin_from_metadata(
                    PinnedMountKind::MaskFile,
                    &empty,
                    &d,
                    &metadata,
                    Some(slot),
                ));
            }
            MountSpec::UnixSocketBind { src, dst } => {
                let (s, metadata) = validate_unix_socket_source(src)?;
                let d = normalize_abs_path(dst)?;
                let slot = args.len();
                args.push(OsString::from("--ro-bind"));
                args.push(s.as_os_str().to_owned());
                args.push(d.as_os_str().to_owned());
                pins.push(pin_from_metadata(
                    PinnedMountKind::UnixSocket,
                    &s,
                    &d,
                    &metadata,
                    Some(slot),
                ));
            }
            MountSpec::Dev => {
                args.push(OsString::from("--dev"));
                args.push(OsString::from("/dev"));
            }
            MountSpec::Proc => {
                args.push(OsString::from("--proc"));
                args.push(OsString::from("/proc"));
            }
            MountSpec::Symlink { target, link } => {
                let target_bytes = target.as_os_str().as_encoded_bytes();
                if target_bytes.is_empty() || target_bytes.contains(&0) {
                    return Err(SandboxError::InvalidPath {
                        path: target.to_string_lossy().into_owned(),
                        reason: "symlink target is empty or contains a NUL byte".to_string(),
                    });
                }
                let l = normalize_abs_path(link)?;
                args.push(OsString::from("--symlink"));
                // Push the raw target OsString: relative targets and
                // non-UTF-8 byte sequences must reach bwrap unchanged.
                args.push(target.as_os_str().to_owned());
                args.push(l.into_os_string());
            }
        }
    }
    Ok(pins)
}

/// Validate and serialize `mounts` into bubblewrap CLI flag pairs as UTF-8
/// [`String`]s.
///
/// This is the String-view entry point used by callers that still speak
/// `Vec<String>` (the spawn-host `Plan` words and its existing test modules).
/// The [`BwrapBackend`] planner itself uses the OsString-native
/// [`emit_mount_args_os`] core so non-UTF-8 paths survive planning; the
/// identity pins produced by the core are discarded here because the String
/// word stream is the legacy engine-view path whose launch is executed by
/// `BwrapView::wrap`. Every emitted argument must be valid UTF-8 for this
/// wrapper; a non-UTF-8 argument fails with [`SandboxError::InvalidPath`]
/// rather than being lossily corrupted.
pub fn emit_mount_args(
    mounts: &[MountSpec],
    bwrap_args: &mut Vec<String>,
) -> Result<(), SandboxError> {
    let mut os_args = Vec::new();
    emit_mount_args_os(mounts, &mut os_args)?;
    for arg in os_args {
        bwrap_args.push(arg.into_string().map_err(|raw| {
            SandboxError::InvalidPath {
                path: raw.to_string_lossy().into_owned(),
                reason: "bwrap argument is not valid UTF-8; use the OsString-native \
                     BwrapBackend plan for non-UTF-8 paths"
                    .to_string(),
            }
        })?);
    }
    Ok(())
}

/// Build an identity pin from source metadata (Unix `dev`/`ino`/`uid`/`mode`).
///
/// `argv_index` is the exact index of the pin's `--ro-bind` token in the
/// argument vector passed to [`emit_mount_args_os`]; callers that prepend a
/// wrapper prefix must shift it accordingly.
fn pin_from_metadata(
    kind: PinnedMountKind,
    src: &Path,
    dst: &Path,
    metadata: &std::fs::Metadata,
    argv_index: Option<usize>,
) -> PinnedMount {
    #[cfg(unix)]
    {
        PinnedMount {
            kind,
            src: src.to_path_buf(),
            dst: dst.to_path_buf(),
            dev: metadata.dev(),
            ino: metadata.ino(),
            uid: metadata.uid(),
            mode: metadata.mode(),
            argv_index,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        PinnedMount {
            kind,
            src: src.to_path_buf(),
            dst: dst.to_path_buf(),
            dev: 0,
            ino: 0,
            uid: 0,
            mode: 0,
            argv_index,
        }
    }
}

/// Validate the empty regular file used to shadow a secret file via
/// `--ro-bind empty_file dst`.
///
/// This is the String-path convenience wrapper over
/// [`validate_mask_file_checked`]; it returns only the normalized source path.
pub fn validate_empty_mask_file(empty_file: &Path) -> Result<PathBuf, SandboxError> {
    validate_mask_file_checked(empty_file).map(|(normalized, _)| normalized)
}

/// Strictly validate a MaskFile source and return its normalized path plus
/// metadata for identity pinning.
///
/// The file must:
/// - be an absolute lexical path (normalized, no `..`/NUL);
/// - not be `/` or `/dev/null` (which is a character device and would make the
///   mask silently read as EOF in a way that diverges from a real empty file);
/// - exist and be a regular file according to `symlink_metadata` (so symlinks,
///   directories, FIFOs, and devices are rejected without following links);
/// - have length zero;
/// - have permission bits exactly `0o444` (read-only for everyone, no owner
///   write and no setuid/setgid/sticky bits in the low nine bits);
/// - pass the shared private `validate_trusted_ancestor_chain` (real
///   directory ancestors, no symlink components, sound ownership and mode).
pub fn validate_mask_file_checked(
    empty_file: &Path,
) -> Result<(PathBuf, std::fs::Metadata), SandboxError> {
    let normalized = normalize_abs_path(empty_file)?;
    let rendered = normalized.to_string_lossy().into_owned();
    if normalized == Path::new("/") || normalized == Path::new("/dev/null") {
        return Err(SandboxError::InvalidPath {
            path: rendered,
            reason: "MaskFile must use a real 0444 empty regular file, never /dev/null".to_string(),
        });
    }
    let metadata =
        std::fs::symlink_metadata(&normalized).map_err(|error| SandboxError::InvalidPath {
            path: rendered.clone(),
            reason: format!("mask empty file cannot be stat'd with symlink_metadata: {error}"),
        })?;
    if !metadata.file_type().is_file() {
        return Err(SandboxError::InvalidPath {
            path: rendered,
            reason: "mask empty file must be a regular non-symlink file (symlinks, directories, \
                     FIFOs, and devices are rejected)"
                .to_string(),
        });
    }
    if metadata.len() != 0 {
        return Err(SandboxError::InvalidPath {
            path: rendered,
            reason: "mask empty file must be zero bytes".to_string(),
        });
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let mode = metadata.mode();
        // R5 P2-3: test the full permission mask so setuid/setgid/sticky
        // bits (e.g. mode 0o4444) are rejected instead of being truncated to
        // the low nine bits and mistaken for 0o444.
        if mode & 0o7777 != 0o444 {
            return Err(SandboxError::InvalidPath {
                path: rendered,
                reason: format!(
                    "mask empty file must have permission bits exactly 0o444, got {:04o}; \
                     modes such as 0o400/0o555/0o4444 or any writable/setuid bit are rejected",
                    mode & 0o7777
                ),
            });
        }
    }
    validate_trusted_ancestor_chain(&normalized, &metadata)?;
    Ok((normalized, metadata))
}

/// One non-root `MountSpec::Tmpfs` shield recorded while walking the mount
/// stream in order.
///
/// `lex` is the lexical destination spelling used in diagnostics; `forms`
/// holds every spelling that later binds must be checked against: the lexical
/// path, its lenient-canonical form, and all bounded multi-hop alias-rewritten
/// forms through earlier `Symlink` mounts (Codex R5 P1-2). A shield whose own
/// destination traverses an earlier alias (e.g. `Tmpfs /a/cred` after
/// `Symlink /a -> /b`) is therefore matched under its effective `/b/cred`
/// spelling too.
struct LayoutShield {
    idx: usize,
    lex: PathBuf,
    forms: Vec<PathBuf>,
}

/// One earlier `MountSpec::Symlink` alias.
///
/// `link` is the strict normalized absolute link spelling (the emit layer
/// rejects `..` in link paths); `link_forms` is that link expanded through
/// still-earlier aliases (a later alias may be created under a path that
/// traverses an earlier symlink). `target` is the lexically folded absolute
/// target used in diagnostics; `raw_target` is the DECLARED target bytes,
/// which may be relative and may contain `..` that must be folded only after
/// preceding alias components expand (Codex R6 P1-2).
struct LayoutAlias {
    idx: usize,
    link: PathBuf,
    link_forms: BTreeSet<PathBuf>,
    target: PathBuf,
    raw_target: PathBuf,
}

/// Directional shield predicate for a single root spelling: `form` equals the
/// shield root or is a component-wise ancestor of it (a later bind stacking at
/// an ancestor would hide the earlier shield). A descendant form is the
/// intended stacking shape and does not match.
fn form_covers_root(form: &Path, root: &Path) -> bool {
    form == root || root.starts_with(form)
}

/// Whether `form` matches any recorded spelling of `shield` under the
/// directional shield predicate.
fn form_covers_shield(form: &Path, shield: &LayoutShield) -> bool {
    shield.forms.iter().any(|root| form_covers_root(form, root))
}

/// Validate a RAW sandbox path spelling for the layout state machine
/// (Codex R6 P1-2): non-empty, NUL-free, absolute. Unlike
/// [`normalize_abs_path`] this deliberately accepts `..` components so they
/// can be folded LEFT-TO-RIGHT after earlier symlink aliases expand, matching
/// the kernel's resolution order inside the bwrap namespace.
fn validate_raw_absolute_sandbox_path(raw: &Path) -> Result<(), SandboxError> {
    let bytes = raw.as_os_str().as_encoded_bytes();
    if bytes.is_empty() {
        return Err(SandboxError::InvalidPath {
            path: String::new(),
            reason: "sandbox path is empty".to_string(),
        });
    }
    if bytes.contains(&0) {
        return Err(SandboxError::InvalidPath {
            path: raw.to_string_lossy().into_owned(),
            reason: "sandbox path contains a NUL byte".to_string(),
        });
    }
    if !raw.is_absolute() {
        return Err(SandboxError::InvalidPath {
            path: raw.to_string_lossy().into_owned(),
            reason: "sandbox path must be absolute".to_string(),
        });
    }
    Ok(())
}

/// Maximum number of alias hops expanded for one path spelling
/// (Codex R5 P1-2 / R6 P1-2). The per-walk active-link set makes alias cycles
/// terminate regardless; the hop bound is defense-in-depth against
/// pathological alias chains.
const ALIAS_REWRITE_MAX_HOPS: usize = 40;

/// Build a clean absolute [`PathBuf`] from a stack of normal component names.
fn stack_to_path(stack: &[OsString]) -> PathBuf {
    let mut path = PathBuf::from("/");
    for part in stack {
        path.push(Path::new(part));
    }
    path
}

/// One step in the explicit left-to-right component resolution stream
/// (Codex R7 P1-1).
#[derive(Clone)]
enum WalkStep<'a> {
    /// A path component to push, fold (`..`), or expand through an alias.
    Component(std::path::Component<'a>),
    /// Remove the named alias link from the branch's scoped cycle-guard set
    /// once that alias's target expansion has been fully walked. The guard
    /// therefore scopes ONLY to the target expansion, not to the outer tail
    /// that follows the expanded link.
    PopActive(PathBuf),
}

/// One branch of the step-stream walk: the unprocessed suffix of the stream,
/// the resolved component stack, the scoped active-link set, and the hop count.
#[derive(Clone)]
struct WalkState<'a> {
    steps: Vec<WalkStep<'a>>,
    stack: Vec<OsString>,
    active: BTreeSet<PathBuf>,
    hops: usize,
}

/// Apply one alias expansion at stream index `index` in `state`: pop the
/// matched link frame from the stack (the target resolves against the link
/// parent), insert the link into the scoped active set, bump the hop count,
/// and replace the matched component step with the raw target components
/// followed by a [`WalkStep::PopActive`] marker. The original tail after the
/// matched component stays in the stream and is processed after the marker.
fn apply_alias_expansion<'a>(state: &mut WalkState<'a>, index: usize, alias: &'a LayoutAlias) {
    state.stack.pop();
    state.active.insert(alias.link.clone());
    state.hops += 1;
    let mut replacement: Vec<WalkStep<'a>> = alias
        .raw_target
        .components()
        .map(WalkStep::Component)
        .collect();
    replacement.push(WalkStep::PopActive(alias.link.clone()));
    state.steps.splice(index..=index, replacement);
}

/// Left-to-right POSIX component walker with declared alias expansion
/// (Codex R6 P1-2; R7 P1-1 scoped cycle guard and explicit step stream).
///
/// `seq` is the component sequence currently being resolved; `stack` is the
/// already-resolved prefix as normal component names (empty means root; the
/// anchor helper seeds it from a relative link's parent). When a pushed normal
/// component's current prefix matches an alias link (under any of its
/// precomputed effective forms), the link component is replaced by the alias's
/// raw target: an absolute target restarts at root (its RootDir component
/// clears the stack), a relative target resolves against the seeded parent
/// stack. The target components are followed by a `PopActive(link)` marker so
/// the cycle guard is released as soon as the target expansion finishes; the
/// remaining outer tail is then walked with the guard no longer covering the
/// link (a later spelling of the same link in the tail may expand again, as
/// in `/sub/../sub/secret` with `/sub -> /real`).
///
/// Each component may match several aliases; the first expansion is applied
/// in place to the current state and every additional match clones the
/// pre-expansion state onto a worklist (active sets are cloned only for such
/// branching). `active` is the set of alias links currently inside a target
/// expansion on this branch; `hops` enforces
/// [`ALIAS_REWRITE_MAX_HOPS`]. Terminal resolved paths are collected in `out`.
fn walk_sandbox_components<'a>(
    seq: &[std::path::Component<'a>],
    stack: Vec<OsString>,
    aliases: &'a [LayoutAlias],
    hops: usize,
    active: &BTreeSet<PathBuf>,
    out: &mut BTreeSet<PathBuf>,
) {
    let initial_steps: Vec<WalkStep<'a>> = seq.iter().copied().map(WalkStep::Component).collect();
    let mut work: Vec<WalkState<'a>> = vec![WalkState {
        steps: initial_steps,
        stack,
        active: active.clone(),
        hops,
    }];
    while let Some(mut state) = work.pop() {
        let mut i = 0;
        while i < state.steps.len() {
            let Some(step) = state.steps.get(i).cloned() else {
                break;
            };
            match step {
                WalkStep::PopActive(link) => {
                    state.active.remove(&link);
                    i += 1;
                }
                WalkStep::Component(component) => match component {
                    std::path::Component::RootDir | std::path::Component::Prefix(_) => {
                        state.stack.clear();
                        i += 1;
                    }
                    std::path::Component::CurDir => {
                        // `.` is a no-op.
                        i += 1;
                    }
                    std::path::Component::ParentDir => {
                        // Pop the resolved stack: if a preceding symlink
                        // component was expanded, the stack already holds the
                        // TARGET's components.
                        state.stack.pop();
                        i += 1;
                    }
                    std::path::Component::Normal(name) => {
                        state.stack.push(name.to_owned());
                        let current = stack_to_path(&state.stack);
                        let expandable: Vec<&LayoutAlias> = aliases
                            .iter()
                            .filter(|alias| alias.link_forms.contains(&current))
                            .filter(|alias| {
                                state.hops < ALIAS_REWRITE_MAX_HOPS
                                    && !state.active.contains(&alias.link)
                            })
                            .collect();
                        if expandable.is_empty() {
                            // No expandable match (or every match is cycle/hop
                            // blocked): keep the literal component and continue.
                            i += 1;
                            continue;
                        }
                        // Branch over every match after the first by cloning
                        // the pre-expansion state onto the worklist.
                        for &alias in expandable.iter().skip(1) {
                            let mut child = state.clone();
                            apply_alias_expansion(&mut child, i, alias);
                            work.push(child);
                        }
                        // Apply the first expansion to the current state and
                        // resume at the first inserted target component (same
                        // index); the splice grew the stream in place.
                        apply_alias_expansion(&mut state, i, expandable[0]);
                    }
                },
            }
        }
        out.insert(stack_to_path(&state.stack));
    }
}

/// Resolve a RAW sandbox path through the declared earlier `Symlink` alias
/// table with kernel-order left-to-right semantics (Codex R6 P1-2; R7 P1-1).
///
/// Returns every distinct effective path form reachable through alias
/// expansion (the unexpanded lexical fold is the terminal form when no alias
/// matches). The result is sorted via [`BTreeSet`].
fn resolve_sandbox_path_through_aliases<'a>(
    raw: &'a Path,
    aliases: &'a [LayoutAlias],
) -> BTreeSet<PathBuf> {
    let seq: Vec<std::path::Component<'a>> = raw.components().collect();
    let mut out = BTreeSet::new();
    walk_sandbox_components(&seq, Vec::new(), aliases, 0, &BTreeSet::new(), &mut out);
    out
}

/// Compute every effective target form of one alias for the anchor rule
/// (Codex R7 P1-1).
///
/// The lexical resolved target (`alias.target`, which already anchors a
/// relative declared target at the link parent) is ALWAYS included. The raw
/// declared target is NEVER inserted as a bare spelling: a relative raw
/// target such as `run` or `../run` must be anchored at each effective link
/// parent form (`/opt/app/current -> run` means `/opt/app/run`, never the
/// root-anchored `/run` that the old code produced and then falsely matched
/// the `/run` runtime shield). Absolute raw targets are walked through the
/// full alias table from the root; relative raw targets are walked with the
/// component stack seeded from each link parent and the alias's own link
/// pre-seeded in the scoped cycle guard.
fn alias_anchor_target_forms(alias: &LayoutAlias, aliases: &[LayoutAlias]) -> BTreeSet<PathBuf> {
    let mut forms: BTreeSet<PathBuf> = BTreeSet::new();
    forms.insert(alias.target.clone());
    if alias.raw_target.is_absolute() {
        forms.extend(resolve_sandbox_path_through_aliases(
            &alias.raw_target,
            aliases,
        ));
        return forms;
    }
    let mut seed_parents: BTreeSet<PathBuf> = alias
        .link_forms
        .iter()
        .map(|form| {
            form.parent()
                .unwrap_or_else(|| Path::new("/"))
                .to_path_buf()
        })
        .collect();
    if !alias.link_forms.contains(&alias.link) {
        seed_parents.insert(
            alias
                .link
                .parent()
                .unwrap_or_else(|| Path::new("/"))
                .to_path_buf(),
        );
    }
    let seq: Vec<std::path::Component<'_>> = alias.raw_target.components().collect();
    let guard = BTreeSet::from([alias.link.clone()]);
    for parent in seed_parents {
        let stack: Vec<OsString> = parent
            .components()
            .filter_map(|component| match component {
                std::path::Component::Normal(name) => Some(name.to_owned()),
                _ => None,
            })
            .collect();
        let mut walked = BTreeSet::new();
        walk_sandbox_components(&seq, stack, aliases, 0, &guard, &mut walked);
        forms.extend(walked);
    }
    forms
}

/// All spelling forms a shield/bind destination must be checked under:
/// the strict normalized lexical form (when the spelling has no `..`), its
/// lenient-canonical form, and every raw alias-expanded kernel-order form.
fn layout_path_forms(raw: &Path, aliases: &[LayoutAlias]) -> BTreeSet<PathBuf> {
    let mut forms = resolve_sandbox_path_through_aliases(raw, aliases);
    if let Ok(normalized) = normalize_abs_path(raw) {
        forms.insert(normalized.clone());
        if let Some(canon) = canonicalize_lenient(&normalized) {
            forms.insert(canon);
        }
    }
    forms
}

/// Validate the mount ordering contract as a SEQUENTIAL stream state machine
/// (Codex R4 P1-1; R6 P1-2 raw kernel-order alias resolution).
///
/// The stream is evaluated mount-by-mount so earlier `Symlink` aliases and
/// earlier Tmpfs shields are both visible to every later generic bind:
///
/// - Every non-root Tmpfs destination is recorded as a shield in lexical,
///   lenient-canonical, and raw alias-expanded form.
/// - Every earlier Symlink is recorded in an alias table carrying its raw
///   target (with `..` preserved) and its lexical target.
/// - For each later generic bind (`RoBind`/`RoBindTry`/`RwBind`):
///   1. Its destination is walked raw through the alias table left-to-right
///      (so `..` after an expanded alias pops the target stack); every form
///      must not equal or be an ancestor of an earlier shield.
///   2. Its SOURCE is checked lexically and canonically against the same
///      directional shield predicate: binding `/var` after a `/var/run`
///      shield (or `/run` under `/opt/leaked`) would import protected host
///      runtime sockets at the new destination.
///   3. Anchor rule: a later bind destination that equals or is an ancestor of
///      an earlier Symlink's LINK path whose resolved target reaches a runtime
///      socket root or an earlier shield is rejected (the `/mnt` bind over
///      the earlier `/mnt/r -> /run` alias anchor).
///
/// Descendant stacking (a workspace under `/tmp/...` after the `/tmp` shield,
/// a PG socket file under `/run/...`) is the intended shape and passes.
fn validate_final_mount_layout(mounts: &[MountSpec]) -> Result<(), SandboxError> {
    let mut shields: Vec<LayoutShield> = Vec::new();
    let mut aliases: Vec<LayoutAlias> = Vec::new();

    for (idx, mount) in mounts.iter().enumerate() {
        match mount {
            MountSpec::Tmpfs { dst, .. } => {
                validate_raw_absolute_sandbox_path(dst)?;
                let forms = layout_path_forms(dst, &aliases);
                let is_root = normalize_abs_path(dst)
                    .map_or_else(|_| dst.as_os_str() == "/", |d| d.as_os_str() == "/");
                if !is_root {
                    let lex = normalize_abs_path(dst)
                        .unwrap_or_else(|_| forms.iter().next().cloned().unwrap_or(dst.clone()));
                    shields.push(LayoutShield {
                        idx,
                        lex,
                        forms: forms.into_iter().collect(),
                    });
                }
            }
            MountSpec::Symlink { target, link } => {
                let link_norm = normalize_abs_path(link)?;
                let target_resolved = resolve_link_target(&link_norm, target);
                // Expand the link spelling through aliases EARLIER than this
                // Symlink only; the new alias is not visible to itself.
                let link_forms = resolve_sandbox_path_through_aliases(&link_norm, &aliases);
                aliases.push(LayoutAlias {
                    idx,
                    link: link_norm,
                    link_forms,
                    target: target_resolved,
                    raw_target: target.clone(),
                });
            }
            MountSpec::RoBind { src, dst }
            | MountSpec::RoBindTry { src, dst }
            | MountSpec::RwBind { src, dst } => {
                validate_generic_bind_layout(idx, src, dst, &shields, &aliases)?;
            }
            // Dev/Proc/Dir/RemountRo/MaskFile/UnixSocketBind do not introduce
            // generic source/destination trees subject to this state check;
            // typed pins carry their own identity validation.
            _ => {}
        }
    }
    Ok(())
}

/// Per-generic-bind step of the sequential layout state machine: validate the
/// source strictly, build the RAW kernel-order destination forms, then run
/// the destination-shield, source-shield, and alias-anchor predicates.
fn validate_generic_bind_layout(
    idx: usize,
    src: &Path,
    dst: &Path,
    shields: &[LayoutShield],
    aliases: &[LayoutAlias],
) -> Result<(), SandboxError> {
    let src_norm = normalize_abs_path(src)?;
    let src_canon = canonicalize_lenient(&src_norm).unwrap_or_else(|| src_norm.clone());
    validate_raw_absolute_sandbox_path(dst)?;
    let dst_forms = layout_path_forms(dst, aliases);
    let dst_norm = normalize_abs_path(dst).unwrap_or_else(|_| {
        dst_forms
            .iter()
            .next()
            .cloned()
            .unwrap_or_else(|| dst.to_path_buf())
    });
    let dst_forms_vec: Vec<PathBuf> = dst_forms.into_iter().collect();

    check_destination_against_shields(idx, &dst_norm, &dst_forms_vec, shields)?;
    check_source_against_shields(idx, &src_norm, &src_canon, &dst_norm, shields)?;
    check_alias_anchor(idx, &dst_norm, &dst_forms_vec, aliases, shields)?;
    Ok(())
}

/// Reject a generic bind whose destination (in any spelling) equals or is an
/// ancestor of an earlier non-root Tmpfs shield.
fn check_destination_against_shields(
    idx: usize,
    dst_norm: &Path,
    dst_forms: &[PathBuf],
    shields: &[LayoutShield],
) -> Result<(), SandboxError> {
    for form in dst_forms {
        for shield in shields {
            if form_covers_shield(form, shield) {
                return Err(SandboxError::InvalidPath {
                    path: dst_norm.to_string_lossy().into_owned(),
                    reason: format!(
                        "mount at index {idx} destination form `{}` equals or is an \
                         ancestor of the earlier non-root Tmpfs shield at index {} \
                         (`{}`); a later bind over a shield root or through a \
                         symlink alias would defeat runtime/home shielding",
                        form.display(),
                        shield.idx,
                        shield.lex.display()
                    ),
                });
            }
        }
    }
    Ok(())
}

/// Reject a generic bind whose SOURCE equals or is an ancestor of an earlier
/// shield root: binding a shielded host root at another destination would
/// re-expose its sockets/credentials.
fn check_source_against_shields(
    idx: usize,
    src_norm: &Path,
    src_canon: &Path,
    dst_norm: &Path,
    shields: &[LayoutShield],
) -> Result<(), SandboxError> {
    for form in [src_norm, src_canon] {
        for shield in shields {
            if form_covers_shield(form, shield) {
                return Err(SandboxError::InvalidPath {
                    path: src_norm.to_string_lossy().into_owned(),
                    reason: format!(
                        "mount at index {idx} source `{}` (destination `{}`) equals or \
                         is an ancestor of the earlier Tmpfs shield at index {} \
                         (`{}`); binding a shielded host root at another destination \
                         would re-expose its sockets/credentials",
                        form.display(),
                        dst_norm.display(),
                        shield.idx,
                        shield.lex.display()
                    ),
                });
            }
        }
    }
    Ok(())
}

/// Anchor rule: a later bind destination that equals or is an ancestor of an
/// earlier Symlink's LINK path whose resolved target reaches a runtime
/// socket root or an earlier shield is rejected (the `/mnt` bind over the
/// earlier `/mnt/r -> /run` alias anchor).
///
/// Codex R5 P1-2: the alias target is itself expanded through the full
/// alias table (e.g. `/a -> /b`, `/b -> /run` makes the `/a` anchor reach
/// `/run`), and every recorded shield spelling is considered. Codex R6 P1-2:
/// the raw target is walked left-to-right so `..` inside a chained target
/// folds after preceding alias expansion, and the bind's raw destination forms
/// are matched against the link's effective forms.
fn check_alias_anchor(
    idx: usize,
    dst_norm: &Path,
    dst_forms: &[PathBuf],
    aliases: &[LayoutAlias],
    shields: &[LayoutShield],
) -> Result<(), SandboxError> {
    for alias in aliases {
        let covers_alias_link = dst_forms.iter().any(|form| {
            alias
                .link_forms
                .iter()
                .any(|link_form| form == link_form || link_form.starts_with(form))
        }) || alias.link == dst_norm
            || alias.link.starts_with(dst_norm);
        if !covers_alias_link {
            continue;
        }
        let target_forms = alias_anchor_target_forms(alias, aliases);
        let alias_protected = target_forms.iter().any(|target| {
            crate::profile::runtime_shield_covering(target).is_some()
                || shields.iter().any(|shield| {
                    // The target overlaps a shield in either directional
                    // spelling: the alias target may equal/ancestor a shield
                    // spelling, or the shield's lexical root may lie inside
                    // the alias target (the R4 synthetic-shield clause).
                    form_covers_shield(target, shield) || form_covers_root(&shield.lex, target)
                })
        });
        if alias_protected {
            return Err(SandboxError::InvalidPath {
                path: dst_norm.to_string_lossy().into_owned(),
                reason: format!(
                    "mount at index {idx} destination `{}` stacks over the earlier \
                     Symlink alias at index {} (`{}` -> `{}`) whose resolved \
                     target reaches a protected runtime/shield root; reorder the bind \
                     before the symlink or point the alias chain at a non-protected path",
                    dst_norm.display(),
                    alias.idx,
                    alias.link.display(),
                    alias.target.display()
                ),
            });
        }
    }
    Ok(())
}

/// The eight immutable FHS root trees that gate profiles bind via
/// `--ro-bind-try` (including `/etc`). Every one of them is audited by the
/// socket pass with the shared directory-identity dedup set; none is skipped.
/// They are not recorded as [`AuditedDir`] launch re-checks because their
/// identity is the host's own OS root set and the gate preset never mutates
/// them; caller-controlled trees (workspace, toolchains, custom binds) are
/// recorded.
const FHS_AUDIT_ROOTS: &[&str] = &[
    "/usr", "/bin", "/sbin", "/lib", "/lib64", "/lib32", "/libx32", "/etc",
];

/// A directory bind collected for the socket audit, with normalized host and
/// sandbox destinations and its position in the mount list (used to decide
/// whether a later shield or mask covers a discovered socket).
struct DirBind {
    idx: usize,
    src: PathBuf,
    dst: PathBuf,
}

/// Whether `path` is `/etc` or a component-wise descendant of `/etc`
/// (`/etc2` is not a match because [`Path::starts_with`] is component-wise).
fn is_etc_subtree(path: &Path) -> bool {
    path == Path::new("/etc") || path.starts_with(Path::new("/etc"))
}

/// Enforce [`crate::isolation::SocketMaskPolicy::mask_host_sockets`] for a
/// planned profile and return the audited non-FHS directory records used by
/// [`ExecutionPlan::verify_pinned_mounts`] before launch.
///
/// Contract (Codex R4 P1-3/P2-1; R6 P1-4):
/// - `mask_host_sockets = false` on a non-gate profile records nothing.
/// - `mask_host_sockets = false` on a `GateBuild`/`GateScenario` profile
///   STILL records every non-FHS-exempt generic bind with
///   `check_sockets: false`, so launch-time identity and credential rechecks
///   run even though no socket walk was performed at plan time.
/// - Masking combined with [`NetworkPolicy::Inherited`] fails with
///   [`SandboxError::UnsupportedOnHost`]: path audits cannot cover host
///   ABSTRACT Unix sockets reachable through the shared network namespace.
/// - A wholesale `RoBind { /, / }` is rejected (the gate model uses the FHS
///   root set plus explicit shields).
/// - The `allow_sockets` list applies ONLY to explicit
///   [`MountSpec::UnixSocketBind`] pins, checked in lexical and canonical
///   spelling. Sockets discovered inside generic binds are never
///   allow-bypassed; they are accepted only when a LATER Tmpfs covers an
///   ancestor destination or a later MaskFile sits at the exact destination.
/// - Every generic bind source is classified with `symlink_metadata` BEFORE
///   `read_dir`: socket/symlink-to-socket sources are rejected, regular files
///   and symlinks-to-files/dangling links/special nodes all receive rich
///   launch records, and real directories (or symlinks to them) are
///   recursively audited with an active-ancestor identity stack so distinct
///   non-ancestor exposures of the same `(dev, ino)` are each walked and
///   adjudicated (Codex R6 P1-3). All eight FHS roots are audited; `/etc`
///   uses the strict EACCES dot-probe rule implemented in
///   [`audit_tree_sockets`].
fn enforce_socket_mask(profile: &SandboxProfile) -> Result<Vec<AuditedDir>, SandboxError> {
    let mask_on = profile.isolation.socket_mask.mask_host_sockets;
    let is_gate = matches!(
        profile.kind,
        crate::profile::SandboxKind::GateBuild | crate::profile::SandboxKind::GateScenario
    );
    if !mask_on && !is_gate {
        return Ok(Vec::new());
    }

    if mask_on {
        if profile.isolation.network == NetworkPolicy::Inherited {
            return Err(SandboxError::UnsupportedOnHost(
                "mask_host_sockets cannot be combined with NetworkPolicy::Inherited: host abstract \
                 Unix-domain sockets (for example `@/tmp/...` or the per-user D-Bus abstract socket) \
                 remain reachable through the shared network namespace and cannot be masked by mount \
                 audits; use NetworkPolicy::LoopbackOnly (`--unshare-net`) or disable \
                 mask_host_sockets"
                    .to_string(),
            ));
        }

        for mount in &profile.mounts {
            if let MountSpec::RoBind { src, dst } = mount {
                let src_norm = normalize_abs_path(src)?;
                let dst_norm = normalize_abs_path(dst)?;
                if src_norm.as_os_str() == "/" && dst_norm.as_os_str() == "/" {
                    return Err(SandboxError::UnsupportedOnHost(
                        "host socket masking cannot be combined with a wholesale `--ro-bind / /`; \
                         use the eight FHS RoBindTry roots (/usr /bin /sbin /lib /lib64 /lib32 \
                         /libx32 /etc) with explicit /tmp /var/tmp /run /var/run and home shields, \
                         or mount the specific socket via MountSpec::UnixSocketBind"
                            .to_string(),
                    ));
                }
            }
        }

        // Allow list in both lexical and lenient-canonical spellings so alias
        // spellings cannot bypass the typed-pin identity check.
        let mut allow_lex: BTreeSet<PathBuf> = BTreeSet::new();
        let mut allow_canon: BTreeSet<PathBuf> = BTreeSet::new();
        for path in &profile.isolation.socket_mask.allow_sockets {
            let norm = normalize_abs_path(path)?;
            allow_lex.insert(norm.clone());
            allow_canon.insert(canonicalize_lenient(&norm).unwrap_or_else(|| norm.clone()));
        }

        for mount in &profile.mounts {
            if let MountSpec::UnixSocketBind { src, .. } = mount {
                let src_norm = normalize_abs_path(src)?;
                let src_canon = canonicalize_lenient(&src_norm).unwrap_or_else(|| src_norm.clone());
                let allowed = allow_lex.contains(&src_norm)
                    || allow_lex.contains(&src_canon)
                    || allow_canon.contains(&src_norm)
                    || allow_canon.contains(&src_canon);
                if !allowed {
                    return Err(SandboxError::BackendValidation(format!(
                        "UnixSocketBind source `{}` is not listed in socket_mask.allow_sockets while \
                         mask_host_sockets is enabled; add the exact socket path to the allow list",
                        src_norm.display()
                    )));
                }
            }
        }
    }

    let mut dir_binds = Vec::new();
    for (idx, mount) in profile.mounts.iter().enumerate() {
        let (MountSpec::RoBind { src, dst }
        | MountSpec::RoBindTry { src, dst }
        | MountSpec::RwBind { src, dst }) = mount
        else {
            continue;
        };
        dir_binds.push(DirBind {
            idx,
            src: normalize_abs_path(src)?,
            dst: normalize_abs_path(dst)?,
        });
    }

    // Codex R5 P1-3: the directory-identity set is PER BIND. Each generic
    // bind independently walks its own source tree, adjudicates socket
    // coverage under its OWN destination, and stores the FULL set of
    // discovered sockets on its record. Codex R6 P1-3: the set is the
    // active-ancestor stack of the DFS event walk (insert on enter, remove on
    // exit), so the same `(dev, ino)` exposed through two non-ancestor paths
    // (submounts / hard-linked directory trees) is walked under every path.
    // Codex R7 P1-2: identity is the mount-aware triple `(mnt_id, dev, ino)`;
    // an ancestor bind of a directory onto its own descendant shares dev:ino
    // with the root frame but has a distinct mnt_id, so the anchor exposure
    // is walked instead of being collapsed into the root frame.
    let mut audited_dirs = Vec::new();
    for bind in &dir_binds {
        let mut active_ancestors: BTreeSet<(u64, u64, u64)> = BTreeSet::new();
        if let Some(record) = audit_one_generic_bind(profile, bind, &mut active_ancestors, mask_on)?
        {
            audited_dirs.push(record);
        }
    }
    Ok(audited_dirs)
}

/// Classification of one generic bind source for the socket audit and the
/// rich launch record (Codex R5 P1-4; R6 P1-4 adds file/dangling/special
/// classes so no bind source is silently dropped from launch verification).
enum GenericBindSource {
    /// `symlink_metadata` returned `NotFound`: the source is absent.
    Missing,
    /// A non-symlink regular file with its pinned `(dev, ino)`.
    RegularFile { dev: u64, ino: u64 },
    /// A real directory with its pinned `(dev, ino)`; the walk root is the
    /// source path itself.
    Directory { dev: u64, ino: u64 },
    /// A symlink to a directory: the raw `read_link` target, the followed
    /// target `(dev, ino)`, and the canonical walk root.
    SymlinkToDir {
        link_target: PathBuf,
        target_dev: u64,
        target_ino: u64,
        walk_root: PathBuf,
    },
    /// A symlink to a regular file: the raw target spelling and the followed
    /// file identity (Codex R6 P1-4).
    SymlinkToFile {
        link_target: PathBuf,
        target_dev: u64,
        target_ino: u64,
    },
    /// A symlink whose target is absent (Codex R6 P1-4).
    DanglingSymlink { link_target: PathBuf },
    /// A non-socket special node (FIFO / char / block device) or a symlink to
    /// one. `category` is the stable token from [`special_node_category`],
    /// prefixed with `symlink_to_` for link sources; `dev`/`ino` are the
    /// lstat identity of the node itself for direct nodes and the FOLLOWED
    /// target identity for symlinks.
    SpecialNode {
        category: String,
        dev: u64,
        ino: u64,
    },
}

/// Stable category token for a non-socket special file type.
#[cfg(unix)]
fn special_node_category(file_type: std::fs::FileType) -> &'static str {
    use std::os::unix::fs::FileTypeExt;
    if file_type.is_fifo() {
        "fifo"
    } else if file_type.is_char_device() {
        "char_device"
    } else if file_type.is_block_device() {
        "block_device"
    } else {
        "special"
    }
}

/// Stable category token for a non-socket special file type (non-Unix builds
/// have no FIFO/device distinctions).
#[cfg(not(unix))]
fn special_node_category(_file_type: std::fs::FileType) -> &'static str {
    "special"
}

/// Whether a generic bind has the narrow Codex R5 P1-5 FHS exemption shape:
/// a strict or try read-only bind whose normalized source and destination
/// are the SAME path and that path is exactly one of the eight FHS audit
/// roots.
///
/// A `RwBind` of an FHS root and any relocated (`src != dst`) read-only FHS
/// bind are NOT exempt: they must run the full gate credential/source audit
/// and receive an [`AuditedDir`] record.
fn fhs_canonical_same_path_exempt(mount: &MountSpec, src_norm: &Path, dst_norm: &Path) -> bool {
    matches!(
        mount,
        MountSpec::RoBind { .. } | MountSpec::RoBindTry { .. }
    ) && src_norm == dst_norm
        && FHS_AUDIT_ROOTS
            .iter()
            .any(|root| src_norm == Path::new(root))
}

/// Normalized destinations of all `Tmpfs` mounts emitted BEFORE `bind_idx`.
/// These order-aware shield roots are stored on the audited record so the
/// launch credential re-scan rebuilds the same protected-root set (R5 P1-4).
fn earlier_tmpfs_shield_roots(profile: &SandboxProfile, bind_idx: usize) -> Vec<PathBuf> {
    profile.mounts[..bind_idx]
        .iter()
        .filter_map(|earlier| match earlier {
            MountSpec::Tmpfs { dst, .. } => normalize_abs_path(dst).ok(),
            _ => None,
        })
        .collect()
}

/// Classify and audit one generic bind, adjudicate every socket found in its
/// tree under THIS bind's destination, and return the rich [`AuditedDir`]
/// record for every non-exempt bind (Codex R5 P1-4; R6 P1-3/P1-4/P1-5).
///
/// `active_ancestors` is the per-bind DFS active-identity stack used by
/// [`audit_tree_sockets`]. `socket_audit` is `false` for gate profiles whose
/// `mask_host_sockets` is disabled: classification and launch records are
/// still produced, but no socket walk/coverage adjudication runs.
#[allow(clippy::too_many_lines)] // one bind's ordered classify/adjudicate/record audit sequence
fn audit_one_generic_bind(
    profile: &SandboxProfile,
    bind: &DirBind,
    active_ancestors: &mut BTreeSet<(u64, u64, u64)>,
    socket_audit: bool,
) -> Result<Option<AuditedDir>, SandboxError> {
    let class = classify_generic_bind_source(bind)?;
    let is_gate = matches!(
        profile.kind,
        crate::profile::SandboxKind::GateBuild | crate::profile::SandboxKind::GateScenario
    );
    let fhs_exempt = profile
        .mounts
        .get(bind.idx)
        .is_some_and(|mount| fhs_canonical_same_path_exempt(mount, &bind.src, &bind.dst));
    let shield_roots = earlier_tmpfs_shield_roots(profile, bind.idx);
    // Codex R6 P1-5: the `.cargo/bin` carve-out belongs to read-only
    // toolchain binds only; a writable RwBind record always carries false.
    let allow_cargo_exception = matches!(
        profile.mounts.get(bind.idx),
        Some(MountSpec::RoBind { .. } | MountSpec::RoBindTry { .. })
    );

    // Walk the tree only for directory classes when socket auditing is on,
    // using this bind's OWN active-ancestor set (the caller creates a fresh
    // set per bind, R5 P1-3 / R6 P1-3).
    let (sockets, walk_root): (Vec<PathBuf>, Option<PathBuf>) = if socket_audit {
        match &class {
            GenericBindSource::Directory { .. } => {
                let sockets =
                    audit_tree_sockets(&bind.src, is_etc_subtree(&bind.src), active_ancestors)?;
                (sockets, Some(bind.src.clone()))
            }
            GenericBindSource::SymlinkToDir { walk_root, .. } => {
                let sockets =
                    audit_tree_sockets(walk_root, is_etc_subtree(&bind.src), active_ancestors)?;
                (sockets, Some(walk_root.clone()))
            }
            _ => (Vec::new(), None),
        }
    } else {
        (Vec::new(), None)
    };

    // Adjudicate socket coverage under this bind's own destination.
    if let Some(walk_root) = &walk_root {
        for host_socket in &sockets {
            let relative = host_socket
                .strip_prefix(walk_root)
                .unwrap_or_else(|_| Path::new(""));
            let sandbox_socket = bind.dst.join(relative);
            let sandbox_norm =
                normalize_abs_path(&sandbox_socket).unwrap_or(sandbox_socket.clone());
            if socket_covered_by_later_mount(profile, bind.idx, &sandbox_norm) {
                continue;
            }
            return Err(SandboxError::BackendValidation(format!(
                "Unix socket `{}` found inside generic mounted tree `{}` (sandbox path `{}`); \
                 host-socket masking is enabled. Mount the socket via MountSpec::UnixSocketBind with \
                 an allow-list entry, add a later Tmpfs over its parent directory, or add a MaskFile \
                 over the socket destination",
                host_socket.display(),
                bind.src.display(),
                sandbox_norm.display()
            )));
        }
    }

    if fhs_exempt {
        // Canonical same-path FHS root binds are the host OS root set: the
        // socket walk and coverage adjudication above still run when masking
        // is on, but no launch record is stored (R5 P1-5 narrows this
        // exemption).
        return Ok(None);
    }

    let record = match class {
        GenericBindSource::Missing => AuditedDir {
            src: bind.src.clone(),
            dst: bind.dst.clone(),
            kind: AuditedSourceKind::Missing,
            dev: 0,
            ino: 0,
            is_gate,
            known_sockets: Vec::new(),
            shield_roots,
            approved_root: None,
            check_sockets: socket_audit,
            allow_cargo_exception: Some(allow_cargo_exception),
        },
        GenericBindSource::RegularFile { dev, ino } => AuditedDir {
            src: bind.src.clone(),
            dst: bind.dst.clone(),
            kind: AuditedSourceKind::RegularFile { dev, ino },
            dev,
            ino,
            is_gate,
            known_sockets: Vec::new(),
            shield_roots,
            approved_root: None,
            check_sockets: socket_audit,
            allow_cargo_exception: Some(allow_cargo_exception),
        },
        GenericBindSource::Directory { dev, ino } => {
            let approved_root = canonicalize_lenient(&bind.src).unwrap_or_else(|| bind.src.clone());
            AuditedDir {
                src: bind.src.clone(),
                dst: bind.dst.clone(),
                kind: AuditedSourceKind::Directory { dev, ino },
                dev,
                ino,
                is_gate,
                known_sockets: sockets,
                shield_roots,
                approved_root: Some(approved_root),
                check_sockets: socket_audit,
                allow_cargo_exception: Some(allow_cargo_exception),
            }
        }
        GenericBindSource::SymlinkToDir {
            link_target,
            target_dev,
            target_ino,
            walk_root,
        } => AuditedDir {
            src: bind.src.clone(),
            dst: bind.dst.clone(),
            kind: AuditedSourceKind::SymlinkToDir {
                link_target,
                target_dev,
                target_ino,
            },
            dev: target_dev,
            ino: target_ino,
            is_gate,
            known_sockets: sockets,
            shield_roots,
            approved_root: Some(walk_root),
            check_sockets: socket_audit,
            allow_cargo_exception: Some(allow_cargo_exception),
        },
        GenericBindSource::SymlinkToFile {
            link_target,
            target_dev,
            target_ino,
        } => AuditedDir {
            src: bind.src.clone(),
            dst: bind.dst.clone(),
            kind: AuditedSourceKind::SymlinkToFile {
                link_target,
                target_dev,
                target_ino,
            },
            dev: target_dev,
            ino: target_ino,
            is_gate,
            known_sockets: Vec::new(),
            shield_roots,
            approved_root: None,
            check_sockets: false,
            allow_cargo_exception: Some(allow_cargo_exception),
        },
        GenericBindSource::DanglingSymlink { link_target } => AuditedDir {
            src: bind.src.clone(),
            dst: bind.dst.clone(),
            kind: AuditedSourceKind::DanglingSymlink { link_target },
            dev: 0,
            ino: 0,
            is_gate,
            known_sockets: Vec::new(),
            shield_roots,
            approved_root: None,
            check_sockets: false,
            allow_cargo_exception: Some(allow_cargo_exception),
        },
        GenericBindSource::SpecialNode { category, dev, ino } => AuditedDir {
            src: bind.src.clone(),
            dst: bind.dst.clone(),
            kind: AuditedSourceKind::SpecialNode { category },
            dev,
            ino,
            is_gate,
            known_sockets: Vec::new(),
            shield_roots,
            approved_root: None,
            check_sockets: false,
            allow_cargo_exception: Some(allow_cargo_exception),
        },
    };
    Ok(Some(record))
}

/// Stat a generic bind source and classify it for the socket audit and the
/// launch record (Codex R5 P1-4; R6 P1-4).
///
/// Socket sources (direct or via a symlink) are rejected with the typed-pin
/// guidance. Missing sources, regular files, real directories, and
/// symlinks-to-directories are returned as their rich classes; symlinks to
/// regular files, dangling symlinks, and FIFO/device nodes (including
/// symlinks to them) are returned as the R6 rich classes so every generic
/// bind gets a launch verification record.
#[allow(clippy::too_many_lines)] // R6 P1-2/P1-4 source classification across alias/symlink/rich-kind branches
fn classify_generic_bind_source(bind: &DirBind) -> Result<GenericBindSource, SandboxError> {
    let lstat = match std::fs::symlink_metadata(&bind.src) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(GenericBindSource::Missing);
        }
        Err(error) => {
            return Err(SandboxError::InvalidPath {
                path: bind.src.to_string_lossy().into_owned(),
                reason: format!("cannot stat generic bind source before socket audit: {error}"),
            });
        }
    };

    #[cfg(unix)]
    if lstat.file_type().is_socket() {
        return Err(SandboxError::BackendValidation(format!(
            "generic bind source `{}` (destination `{}`) is a Unix domain socket; mount it \
             through MountSpec::UnixSocketBind with an allow-listed, identity-pinned socket \
             instead of a generic directory/file bind",
            bind.src.display(),
            bind.dst.display()
        )));
    }

    if lstat.file_type().is_file() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            return Ok(GenericBindSource::RegularFile {
                dev: lstat.dev(),
                ino: lstat.ino(),
            });
        }
        #[cfg(not(unix))]
        {
            let _ = lstat;
            return Ok(GenericBindSource::RegularFile { dev: 0, ino: 0 });
        }
    }
    if lstat.file_type().is_symlink() {
        let link_target = std::fs::read_link(&bind.src).unwrap_or_else(|_| PathBuf::new());
        return match std::fs::metadata(&bind.src) {
            Ok(target) => {
                #[cfg(unix)]
                if target.file_type().is_socket() {
                    return Err(SandboxError::BackendValidation(format!(
                        "generic bind source `{}` is a symlink to a Unix domain socket; mount \
                         the socket through MountSpec::UnixSocketBind instead",
                        bind.src.display()
                    )));
                }
                if target.file_type().is_dir() {
                    let walk_root =
                        canonicalize_lenient(&bind.src).unwrap_or_else(|| bind.src.clone());
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::MetadataExt;
                        return Ok(GenericBindSource::SymlinkToDir {
                            link_target,
                            target_dev: target.dev(),
                            target_ino: target.ino(),
                            walk_root,
                        });
                    }
                    #[cfg(not(unix))]
                    {
                        return Ok(GenericBindSource::SymlinkToDir {
                            link_target,
                            target_dev: 0,
                            target_ino: 0,
                            walk_root,
                        });
                    }
                }
                if target.file_type().is_file() {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::MetadataExt;
                        return Ok(GenericBindSource::SymlinkToFile {
                            link_target,
                            target_dev: target.dev(),
                            target_ino: target.ino(),
                        });
                    }
                    #[cfg(not(unix))]
                    {
                        return Ok(GenericBindSource::SymlinkToFile {
                            link_target,
                            target_dev: 0,
                            target_ino: 0,
                        });
                    }
                }
                // Symlink to a FIFO / char / block special node: record it
                // with a stable category instead of silently dropping it
                // (Codex R6 P1-4).
                let category = format!("symlink_to_{}", special_node_category(target.file_type()));
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    Ok(GenericBindSource::SpecialNode {
                        category,
                        dev: target.dev(),
                        ino: target.ino(),
                    })
                }
                #[cfg(not(unix))]
                {
                    let _ = category;
                    Ok(GenericBindSource::SpecialNode {
                        category: "symlink_to_special".to_string(),
                        dev: 0,
                        ino: 0,
                    })
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // Dangling symlink: the link exists but its target is absent.
                Ok(GenericBindSource::DanglingSymlink { link_target })
            }
            Err(error) => Err(SandboxError::InvalidPath {
                path: bind.src.to_string_lossy().into_owned(),
                reason: format!("cannot follow generic bind symlink source: {error}"),
            }),
        };
    }
    if lstat.file_type().is_dir() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            return Ok(GenericBindSource::Directory {
                dev: lstat.dev(),
                ino: lstat.ino(),
            });
        }
        #[cfg(not(unix))]
        {
            return Ok(GenericBindSource::Directory { dev: 0, ino: 0 });
        }
    }
    // FIFO, block/char device, ...: record the special node with its own
    // lstat identity and stable category (Codex R6 P1-4).
    let category = special_node_category(lstat.file_type()).to_string();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(GenericBindSource::SpecialNode {
            category,
            dev: lstat.dev(),
            ino: lstat.ino(),
        })
    }
    #[cfg(not(unix))]
    {
        let _ = category;
        Ok(GenericBindSource::SpecialNode {
            category: "special".to_string(),
            dev: 0,
            ino: 0,
        })
    }
}

/// Re-verify one [`AuditedDir`] immediately before launch (Codex R4
/// P1-2/P1-3; R5 P1-4 generalized kinds; R6 P1-4/P2-2 adds file,
/// dangling, special-node and legacy records and gates the socket walk on
/// [`AuditedDir::check_sockets`]).
///
/// The check is dispatched on [`AuditedSourceKind`]:
/// - [`AuditedSourceKind::Missing`]: the source must still be absent
///   (`lstat` returns `NotFound`); a reappeared path aborts launch.
/// - [`AuditedSourceKind::RegularFile`]: the source must still be a
///   non-symlink regular file with the recorded `(dev, ino)`; gate trees
///   additionally re-run the credential leaf-name check with the record's
///   cargo flag.
/// - [`AuditedSourceKind::Directory`]: the source must still be a directory
///   with the same `(dev, ino)` identity (an inode swap or rename is
///   rejected). Gate trees get the full recursive credential re-scan with
///   the record's order-aware shield roots and approved root. When
///   `check_sockets` is set, the socket walk is then repeated with a fresh
///   active-ancestor stack; every socket found now must be one of the
///   `known_sockets` recorded at plan time.
/// - [`AuditedSourceKind::SymlinkToDir`]: the link itself must still be a
///   symlink with the exact recorded `read_link` target, and the followed
///   directory must keep the recorded target `(dev, ino)`; the resolved
///   target is re-scanned for credentials and (when enabled) fresh sockets.
/// - [`AuditedSourceKind::SymlinkToFile`]: the link spelling and the
///   followed regular-file identity must be unchanged.
/// - [`AuditedSourceKind::DanglingSymlink`]: the link spelling is unchanged
///   and its target is still absent.
/// - [`AuditedSourceKind::SpecialNode`]: the node category (and identity for
///   direct nodes / followed identity for symlinks) is unchanged.
/// - [`AuditedSourceKind::LegacyDirectory`]: pre-R5 records verify against
///   the top-level [`AuditedDir::dev`]/[`AuditedDir::ino`].
#[allow(clippy::too_many_lines)] // one recorded source's ordered re-verification branches
pub(crate) fn verify_audited_dir(
    dir: &AuditedDir,
    allow_cargo_exception: bool,
) -> Result<(), SandboxError> {
    match &dir.kind {
        AuditedSourceKind::Missing => match std::fs::symlink_metadata(&dir.src) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Ok(metadata) => Err(SandboxError::BackendValidation(format!(
                "audited mount source `{}` (destination `{}`) was missing at planning but \
                     now exists (file type {:?}); refusing launch",
                dir.src.display(),
                dir.dst.display(),
                metadata.file_type()
            ))),
            Err(error) => Err(SandboxError::InvalidPath {
                path: dir.src.to_string_lossy().into_owned(),
                reason: format!("audited missing source cannot be stat'd before launch: {error}"),
            }),
        },
        AuditedSourceKind::RegularFile { dev, ino } => {
            let metadata =
                std::fs::symlink_metadata(&dir.src).map_err(|error| SandboxError::InvalidPath {
                    path: dir.src.to_string_lossy().into_owned(),
                    reason: format!(
                        "audited regular-file source cannot be stat'd before launch: {error}"
                    ),
                })?;
            if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
                return Err(SandboxError::BackendValidation(format!(
                    "audited mount source `{}` (destination `{}`) is no longer a regular file; \
                     refusing launch",
                    dir.src.display(),
                    dir.dst.display()
                )));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if metadata.dev() != *dev || metadata.ino() != *ino {
                    return Err(SandboxError::BackendValidation(format!(
                        "audited regular file `{}` identity changed since planning (planned \
                         dev={dev} ino={ino}; now dev={} ino={}); refusing launch",
                        dir.src.display(),
                        metadata.dev(),
                        metadata.ino()
                    )));
                }
            }
            if dir.is_gate
                && let Some(secret_name) =
                    crate::profile::gate_credential_name_hit(&dir.src, allow_cargo_exception)
            {
                return Err(SandboxError::BackendValidation(format!(
                    "gate bind source `{}` (destination `{}`) now contains a credential \
                     entry named `{secret_name}`; refusing launch",
                    dir.src.display(),
                    dir.dst.display()
                )));
            }
            Ok(())
        }
        AuditedSourceKind::Directory { dev, ino } => {
            let metadata =
                std::fs::symlink_metadata(&dir.src).map_err(|error| SandboxError::InvalidPath {
                    path: dir.src.to_string_lossy().into_owned(),
                    reason: format!("audited mount source cannot be stat'd before launch: {error}"),
                })?;
            if !metadata.file_type().is_dir() {
                return Err(SandboxError::BackendValidation(format!(
                    "audited mount source `{}` (destination `{}`) is no longer a directory; \
                     refusing launch",
                    dir.src.display(),
                    dir.dst.display()
                )));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if metadata.dev() != *dev || metadata.ino() != *ino {
                    return Err(SandboxError::BackendValidation(format!(
                        "audited mount directory `{}` identity changed since planning (planned \
                         dev={dev} ino={ino}; now dev={} ino={}); refusing launch",
                        dir.src.display(),
                        metadata.dev(),
                        metadata.ino()
                    )));
                }
            }
            if dir.is_gate {
                crate::profile::rescan_directory_credentials(
                    &dir.src,
                    &dir.shield_roots,
                    dir.approved_root.as_deref(),
                    allow_cargo_exception,
                )?;
            }
            if dir.check_sockets {
                verify_known_sockets(&dir.src, &dir.known_sockets, &dir.src, dir.is_gate)?;
            }
            Ok(())
        }
        AuditedSourceKind::SymlinkToDir {
            link_target,
            target_dev,
            target_ino,
        } => {
            let link_metadata =
                std::fs::symlink_metadata(&dir.src).map_err(|error| SandboxError::InvalidPath {
                    path: dir.src.to_string_lossy().into_owned(),
                    reason: format!(
                        "audited symlink source cannot be lstat'd before launch: {error}"
                    ),
                })?;
            if !link_metadata.file_type().is_symlink() {
                return Err(SandboxError::BackendValidation(format!(
                    "audited mount source `{}` (destination `{}`) is no longer a symlink; \
                     refusing launch",
                    dir.src.display(),
                    dir.dst.display()
                )));
            }
            let current_target =
                std::fs::read_link(&dir.src).map_err(|error| SandboxError::InvalidPath {
                    path: dir.src.to_string_lossy().into_owned(),
                    reason: format!("cannot read audited symlink target before launch: {error}"),
                })?;
            if &current_target != link_target {
                return Err(SandboxError::BackendValidation(format!(
                    "audited symlink `{}` target changed since planning (planned `{}`; now \
                     `{}`); refusing launch",
                    dir.src.display(),
                    link_target.display(),
                    current_target.display()
                )));
            }
            let target_metadata =
                std::fs::metadata(&dir.src).map_err(|error| SandboxError::InvalidPath {
                    path: dir.src.to_string_lossy().into_owned(),
                    reason: format!("cannot follow audited symlink target before launch: {error}"),
                })?;
            if !target_metadata.file_type().is_dir() {
                return Err(SandboxError::BackendValidation(format!(
                    "audited symlink `{}` target is no longer a directory; refusing launch",
                    dir.src.display()
                )));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if target_metadata.dev() != *target_dev || target_metadata.ino() != *target_ino {
                    return Err(SandboxError::BackendValidation(format!(
                        "audited symlink target of `{}` identity changed since planning \
                         (planned dev={target_dev} ino={target_ino}; now dev={} ino={}); \
                         refusing launch",
                        dir.src.display(),
                        target_metadata.dev(),
                        target_metadata.ino()
                    )));
                }
            }
            let resolved = canonicalize_lenient(&dir.src).unwrap_or_else(|| dir.src.clone());
            if dir.is_gate {
                crate::profile::rescan_directory_credentials(
                    &resolved,
                    &dir.shield_roots,
                    dir.approved_root.as_deref().or(Some(&resolved)),
                    allow_cargo_exception,
                )?;
            }
            if dir.check_sockets {
                verify_known_sockets(&resolved, &dir.known_sockets, &resolved, dir.is_gate)?;
            }
            Ok(())
        }
        AuditedSourceKind::SymlinkToFile {
            link_target,
            target_dev,
            target_ino,
        } => {
            let link_metadata =
                std::fs::symlink_metadata(&dir.src).map_err(|error| SandboxError::InvalidPath {
                    path: dir.src.to_string_lossy().into_owned(),
                    reason: format!(
                        "audited symlink-to-file source cannot be lstat'd before launch: {error}"
                    ),
                })?;
            if !link_metadata.file_type().is_symlink() {
                return Err(SandboxError::BackendValidation(format!(
                    "audited mount source `{}` (destination `{}`) is no longer a symlink; \
                     refusing launch",
                    dir.src.display(),
                    dir.dst.display()
                )));
            }
            let current_target =
                std::fs::read_link(&dir.src).map_err(|error| SandboxError::InvalidPath {
                    path: dir.src.to_string_lossy().into_owned(),
                    reason: format!("cannot read audited symlink target before launch: {error}"),
                })?;
            if &current_target != link_target {
                return Err(SandboxError::BackendValidation(format!(
                    "audited symlink `{}` target changed since planning (planned `{}`; now \
                     `{}`); refusing launch",
                    dir.src.display(),
                    link_target.display(),
                    current_target.display()
                )));
            }
            let target_metadata =
                std::fs::metadata(&dir.src).map_err(|error| SandboxError::InvalidPath {
                    path: dir.src.to_string_lossy().into_owned(),
                    reason: format!(
                        "cannot follow audited symlink-to-file target before launch: {error}"
                    ),
                })?;
            if !target_metadata.file_type().is_file() {
                return Err(SandboxError::BackendValidation(format!(
                    "audited symlink `{}` target is no longer a regular file; refusing launch",
                    dir.src.display()
                )));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if target_metadata.dev() != *target_dev || target_metadata.ino() != *target_ino {
                    return Err(SandboxError::BackendValidation(format!(
                        "audited symlink-to-file target of `{}` identity changed since planning \
                         (planned dev={target_dev} ino={target_ino}; now dev={} ino={}); \
                         refusing launch",
                        dir.src.display(),
                        target_metadata.dev(),
                        target_metadata.ino()
                    )));
                }
            }
            if dir.is_gate
                && let Some(secret_name) =
                    crate::profile::gate_credential_name_hit(&dir.src, allow_cargo_exception)
            {
                return Err(SandboxError::BackendValidation(format!(
                    "gate bind symlink source `{}` (destination `{}`) now matches a credential \
                     entry named `{secret_name}`; refusing launch",
                    dir.src.display(),
                    dir.dst.display()
                )));
            }
            Ok(())
        }
        AuditedSourceKind::DanglingSymlink { link_target } => {
            let link_metadata =
                std::fs::symlink_metadata(&dir.src).map_err(|error| SandboxError::InvalidPath {
                    path: dir.src.to_string_lossy().into_owned(),
                    reason: format!(
                        "audited dangling symlink source cannot be lstat'd before launch: {error}"
                    ),
                })?;
            if !link_metadata.file_type().is_symlink() {
                return Err(SandboxError::BackendValidation(format!(
                    "audited mount source `{}` (destination `{}`) is no longer a symlink; \
                     refusing launch",
                    dir.src.display(),
                    dir.dst.display()
                )));
            }
            let current_target =
                std::fs::read_link(&dir.src).map_err(|error| SandboxError::InvalidPath {
                    path: dir.src.to_string_lossy().into_owned(),
                    reason: format!(
                        "cannot read audited dangling symlink target before launch: {error}"
                    ),
                })?;
            if &current_target != link_target {
                return Err(SandboxError::BackendValidation(format!(
                    "audited dangling symlink `{}` target spelling changed since planning \
                     (planned `{}`; now `{}`); refusing launch",
                    dir.src.display(),
                    link_target.display(),
                    current_target.display()
                )));
            }
            match std::fs::metadata(&dir.src) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Ok(metadata) => Err(SandboxError::BackendValidation(format!(
                    "audited dangling symlink `{}` target now exists (file type {:?}); refusing \
                     launch",
                    dir.src.display(),
                    metadata.file_type()
                ))),
                Err(error) => Err(SandboxError::InvalidPath {
                    path: dir.src.to_string_lossy().into_owned(),
                    reason: format!("cannot follow audited dangling symlink target: {error}"),
                }),
            }
        }
        AuditedSourceKind::SpecialNode { category } => {
            let metadata =
                std::fs::symlink_metadata(&dir.src).map_err(|error| SandboxError::InvalidPath {
                    path: dir.src.to_string_lossy().into_owned(),
                    reason: format!(
                        "audited special-node source cannot be stat'd before launch: {error}"
                    ),
                })?;
            if let Some(suffix) = category.strip_prefix("symlink_to_") {
                if !metadata.file_type().is_symlink() {
                    return Err(SandboxError::BackendValidation(format!(
                        "audited mount source `{}` (destination `{}`) is no longer a symlink; \
                         refusing launch",
                        dir.src.display(),
                        dir.dst.display()
                    )));
                }
                let target =
                    std::fs::metadata(&dir.src).map_err(|error| SandboxError::InvalidPath {
                        path: dir.src.to_string_lossy().into_owned(),
                        reason: format!(
                            "cannot follow audited special-node symlink target: {error}"
                        ),
                    })?;
                let current = special_node_category(target.file_type());
                if current != suffix {
                    return Err(SandboxError::BackendValidation(format!(
                        "audited special-node symlink `{}` target category changed since planning \
                         (planned `{category}`; now `symlink_to_{current}`); refusing launch",
                        dir.src.display()
                    )));
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    if target.dev() != dir.dev || target.ino() != dir.ino {
                        return Err(SandboxError::BackendValidation(format!(
                            "audited special-node symlink target of `{}` identity changed since \
                             planning (planned dev={} ino={}; now dev={} ino={}); refusing launch",
                            dir.src.display(),
                            dir.dev,
                            dir.ino,
                            target.dev(),
                            target.ino()
                        )));
                    }
                }
            } else {
                let current = special_node_category(metadata.file_type());
                if current != category.as_str() {
                    return Err(SandboxError::BackendValidation(format!(
                        "audited special node `{}` category changed since planning (planned \
                         `{category}`; now `{current}`); refusing launch",
                        dir.src.display()
                    )));
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    if metadata.dev() != dir.dev || metadata.ino() != dir.ino {
                        return Err(SandboxError::BackendValidation(format!(
                            "audited special node `{}` identity changed since planning (planned \
                             dev={} ino={}; now dev={} ino={}); refusing launch",
                            dir.src.display(),
                            dir.dev,
                            dir.ino,
                            metadata.dev(),
                            metadata.ino()
                        )));
                    }
                }
            }
            if dir.is_gate
                && let Some(secret_name) =
                    crate::profile::gate_credential_name_hit(&dir.src, allow_cargo_exception)
            {
                return Err(SandboxError::BackendValidation(format!(
                    "gate bind source `{}` (destination `{}`) now matches a credential entry \
                     named `{secret_name}`; refusing launch",
                    dir.src.display(),
                    dir.dst.display()
                )));
            }
            Ok(())
        }
        AuditedSourceKind::LegacyDirectory => {
            // Codex R6 P2-2: records serialized before R5 carry top-level
            // dev/ino and no `kind`; verify against those fields.
            let metadata =
                std::fs::symlink_metadata(&dir.src).map_err(|error| SandboxError::InvalidPath {
                    path: dir.src.to_string_lossy().into_owned(),
                    reason: format!(
                        "audited legacy directory source cannot be stat'd before launch: {error}"
                    ),
                })?;
            if !metadata.file_type().is_dir() {
                return Err(SandboxError::BackendValidation(format!(
                    "audited mount source `{}` (destination `{}`) is no longer a directory; \
                     refusing launch",
                    dir.src.display(),
                    dir.dst.display()
                )));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if metadata.dev() != dir.dev || metadata.ino() != dir.ino {
                    return Err(SandboxError::BackendValidation(format!(
                        "audited legacy directory `{}` identity changed since planning (recorded \
                         dev={} ino={}; now dev={} ino={}); refusing launch",
                        dir.src.display(),
                        dir.dev,
                        dir.ino,
                        metadata.dev(),
                        metadata.ino()
                    )));
                }
            }
            if dir.is_gate {
                crate::profile::rescan_directory_credentials(
                    &dir.src,
                    &dir.shield_roots,
                    dir.approved_root.as_deref(),
                    allow_cargo_exception,
                )?;
            }
            if dir.check_sockets {
                verify_known_sockets(&dir.src, &dir.known_sockets, &dir.src, dir.is_gate)?;
            }
            Ok(())
        }
    }
}

/// Re-walk `walk_root` with a fresh dedup set and reject any socket that was
/// not recorded in `known_sockets` at plan time. `etc_subtree` follows the
/// same permission policy as the planning walk.
fn verify_known_sockets(
    walk_root: &Path,
    known_sockets: &[PathBuf],
    identity_root: &Path,
    is_gate: bool,
) -> Result<(), SandboxError> {
    let _ = is_gate;
    let mut visited = BTreeSet::new();
    let current_sockets =
        audit_tree_sockets(walk_root, is_etc_subtree(identity_root), &mut visited)?;
    for socket in current_sockets {
        if !known_sockets.iter().any(|known| known == &socket) {
            return Err(SandboxError::BackendValidation(format!(
                "new Unix socket `{}` appeared in audited mount tree `{}` after planning; \
                 refusing launch (re-plan the profile to audit, cover, or pin it)",
                socket.display(),
                identity_root.display()
            )));
        }
    }
    Ok(())
}

/// Repeat the full gate bind-source credential/symlink/source audit on the
/// FINAL mount stream (Codex R4 P1-2; R5 P1-5 narrows the FHS exemption).
///
/// The gate preset constructors audit their own inputs, but callers may
/// mutate `profile.mounts` after construction or build a profile literal;
/// [`BwrapBackend::plan`] therefore runs
/// [`audit_gate_bind_source`](crate::profile::audit_gate_bind_source) for
/// every generic bind of `GateBuild`/`GateScenario`. The ONLY exemption is
/// the narrow canonical same-path read-only FHS shape — `RoBind`/`RoBindTry`
/// with normalized `src == dst` equal to one of the eight
/// [`FHS_AUDIT_ROOTS`] (the host OS root trees covered by the socket pass and
/// the layout state machine). A `RwBind` of an FHS root and any relocated
/// FHS bind (`src != dst`, e.g. a scratch copy mounted at `/etc-copy`) run
/// the full audit and receive an [`AuditedDir`] record.
///
/// The shield list passed to each audit is ORDER-AWARE: only non-root Tmpfs
/// destinations emitted BEFORE that bind can be defeated by the bind's
/// source/destination. A Tmpfs or MaskFile emitted LATER stacks over the
/// earlier bind and is the accepted cover pattern (see
/// [`socket_covered_by_later_mount`] and the sequential
/// [`validate_final_mount_layout`] state machine); rejecting an earlier tree
/// because a later shield covers one of its sub-paths would break the
/// bind-tree-then-cover ordering the socket audit explicitly supports.
fn audit_gate_mount_sources(profile: &SandboxProfile) -> Result<(), SandboxError> {
    if !matches!(
        profile.kind,
        crate::profile::SandboxKind::GateBuild | crate::profile::SandboxKind::GateScenario
    ) {
        return Ok(());
    }
    for (idx, mount) in profile.mounts.iter().enumerate() {
        let (MountSpec::RoBind { src, dst }
        | MountSpec::RoBindTry { src, dst }
        | MountSpec::RwBind { src, dst }) = mount
        else {
            continue;
        };
        let src_norm = normalize_abs_path(src)?;
        let dst_norm = normalize_abs_path(dst)?;
        if fhs_canonical_same_path_exempt(mount, &src_norm, &dst_norm) {
            continue;
        }
        let shields: Vec<PathBuf> = profile.mounts[..idx]
            .iter()
            .filter_map(|earlier| match earlier {
                MountSpec::Tmpfs { dst, .. } => normalize_abs_path(dst).ok(),
                _ => None,
            })
            .collect();
        // Codex R6 P1-5: the `.cargo/bin` carve-out is available to
        // read-only binds only; a writable RwBind is audited with the strict
        // cargo policy even if its source spelling mentions `.cargo`.
        let allow_cargo_exception = matches!(
            mount,
            MountSpec::RoBind { .. } | MountSpec::RoBindTry { .. }
        );
        // Codex R7 P2-5: `RoBindTry` tolerates a DANGLING symlink source (the
        // bind is try-semantics and launch verification re-checks the pin); a
        // strict `RoBind` dangling symlink still fails closed.
        let is_try = matches!(mount, MountSpec::RoBindTry { .. });
        audit_gate_bind_source_with_mode(src, dst, &shields, allow_cargo_exception, is_try)?;
    }
    Ok(())
}

/// Whether the socket at `sandbox_socket` (as it would appear through the bind
/// at `bind_idx`) is hidden by a mount emitted LATER in the same stream: a
/// Tmpfs whose normalized destination equals the socket path or one of its
/// ancestor directories, or a MaskFile whose destination is exactly the socket
/// path (the empty file bind stacks over the socket node).
fn socket_covered_by_later_mount(
    profile: &SandboxProfile,
    bind_idx: usize,
    sandbox_socket: &Path,
) -> bool {
    for (idx, mount) in profile.mounts.iter().enumerate() {
        if idx <= bind_idx {
            continue;
        }
        match mount {
            MountSpec::Tmpfs { dst, .. } => {
                if let Ok(shield) = normalize_abs_path(dst)
                    && (sandbox_socket == shield || sandbox_socket.starts_with(&shield))
                {
                    return true;
                }
            }
            MountSpec::MaskFile { dst, .. } => {
                if let Ok(mask_dst) = normalize_abs_path(dst)
                    && mask_dst == sandbox_socket
                {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// One event of the explicit-stack socket walk (Codex R6 P1-3).
enum SocketWalkEvent {
    /// Enter a directory path: stat it, join the active-ancestor set, and
    /// enumerate its entries.
    Enter(PathBuf),
    /// Leave a directory whose kernel identity was inserted on enter; remove
    /// that identity from the active-ancestor set so a later NON-ancestor
    /// exposure of the same `(mnt_id, dev, ino)` (a sibling submount or a
    /// second bind of the same tree) is walked again under its own path.
    Exit(Option<(u64, u64, u64)>),
}

/// Recursively walk `root` with an explicit event stack (never following
/// symlink directories) and return the host paths of every Unix domain
/// socket inode.
///
/// `active` is the DFS active-ancestor identity set `(mnt_id, st_dev,
/// st_ino)`: a directory identity is inserted on Enter and removed on Exit,
/// so true ancestor cycles (a directory reached again through a submount loop)
/// are broken while distinct non-ancestor paths to the same identity within
/// one bind are ALL visited under every exposed sandbox path (Codex R6 P1-3).
/// The mount id disambiguates bind mounts that share `(dev, ino)` (Codex R7
/// P1-2, e.g. an ancestor bind of a directory onto its own descendant).
/// The returned list is sorted and de-duplicated by path.
///
/// Permission-denied handling (Codex R4 P1-3/P2-1):
/// - Inside an `/etc` subtree, a `read_dir` `PermissionDenied` is tolerated
///   ONLY when the dot probe `symlink_metadata(current.join("."))` also
///   returns `PermissionDenied` (the kernel cannot traverse the directory at
///   all, e.g. a root-owned `0o700` directory). If the dot probe succeeds —
///   the directory is searchable (`x`) but not readable (`r`), e.g. a
///   `0o701` agent-plugin directory — the audit FAILS CLOSED: such a
///   directory can hide socket entries from `read_dir` while remaining
///   traversable by the sandbox workload.
/// - Outside `/etc`, every `PermissionDenied` fails closed.
///
/// A missing root or directory is skipped; any other stat/read error fails.
fn audit_tree_sockets(
    root: &Path,
    etc_subtree: bool,
    active: &mut BTreeSet<(u64, u64, u64)>,
) -> Result<Vec<PathBuf>, SandboxError> {
    let mut found = Vec::new();
    let mut stack: Vec<SocketWalkEvent> = vec![SocketWalkEvent::Enter(root.to_path_buf())];
    while let Some(event) = stack.pop() {
        match event {
            SocketWalkEvent::Exit(identity) => {
                if let Some(identity) = identity {
                    active.remove(&identity);
                }
            }
            SocketWalkEvent::Enter(current) => {
                let identity = audit_directory_identity(&current)?;
                if let Some(identity) = identity {
                    if !active.insert(identity) {
                        // Same kernel identity is already an active ancestor: a
                        // real cycle (submount loop / directory hard-link loop);
                        // skip this branch. No Exit event is pushed because this
                        // Enter did not insert.
                        continue;
                    }
                    stack.push(SocketWalkEvent::Exit(Some(identity)));
                }
                let entries = match std::fs::read_dir(&current) {
                    Ok(entries) => entries,
                    Err(error) => {
                        // `Ok(())` means the directory must be skipped (missing or
                        // un-traversable /etc subtree); any other outcome is fatal.
                        // The pushed Exit event still fires and releases the
                        // active identity.
                        audit_read_dir_error(&current, &error, etc_subtree)?;
                        continue;
                    }
                };
                for entry in entries {
                    audit_socket_entry(entry, &current, &mut found, &mut stack)?;
                }
            }
        }
    }
    found.sort();
    found.dedup();
    Ok(found)
}

/// Read the Linux mount ID of the mount that backs `path` (Codex R7 P1-2).
///
/// The preferred path is `statx(STATX_MNT_ID)` (kernel >= 5.8); when the
/// kernel/`statx` mask does not report the mount id (for example kernel
/// 5.4.143 on the gate host, where `STATX_MNT_ID` is unknown), fall back to an
/// `O_PATH|O_NOFOLLOW` open and parse `mnt_id:` from `/proc/self/fdinfo/<fd>`.
/// The fallback uses only safe rustix wrappers (the crate forbids `unsafe`).
/// Returns `0` when neither source is available; callers still keep the
/// `(dev, ino)` pair so identity tracking degrades to the R6 behavior.
#[cfg(target_os = "linux")]
pub(crate) fn linux_directory_mount_id(path: &Path) -> u64 {
    if let Ok(stx) = rustix::fs::statx(
        rustix::fs::CWD,
        path,
        rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
        rustix::fs::StatxFlags::BASIC_STATS | rustix::fs::StatxFlags::MNT_ID,
    ) && stx.stx_mask & rustix::fs::StatxFlags::MNT_ID.bits() != 0
    {
        return stx.stx_mnt_id;
    }
    if let Ok(fd) = rustix::fs::open(
        path,
        rustix::fs::OFlags::PATH | rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    ) {
        use std::os::fd::AsRawFd;
        let raw_fd = fd.as_raw_fd();
        if let Ok(fdinfo) = std::fs::read_to_string(format!("/proc/self/fdinfo/{raw_fd}")) {
            for line in fdinfo.lines() {
                if let Some(value) = line.strip_prefix("mnt_id:")
                    && let Ok(mount_id) = value.trim().parse::<u64>()
                {
                    return mount_id;
                }
            }
        }
    }
    0
}

/// Non-Linux platforms have no mount-id source; the triple collapses to
/// `(0, dev, ino)`.
#[cfg(not(target_os = "linux"))]
pub(crate) fn linux_directory_mount_id(_path: &Path) -> u64 {
    0
}

/// Stat a walked directory and return its kernel identity triple
/// `(mnt_id, st_dev, st_ino)` (Codex R7 P1-2).
///
/// The mount id distinguishes bind mounts that share the same `(dev, ino)`
/// (an ancestor bind of a directory onto its own descendant, or a sibling
/// bind of one tree). Returns `None` when the path is missing, is not a
/// directory, or the platform has no kernel identity tracking (non-Unix); the
/// caller then walks the directory without active-cycle tracking.
pub(crate) fn audit_directory_identity(
    current: &Path,
) -> Result<Option<(u64, u64, u64)>, SandboxError> {
    match std::fs::symlink_metadata(current) {
        Ok(metadata) => {
            if !metadata.file_type().is_dir() {
                return Ok(None);
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let mount_id = linux_directory_mount_id(current);
                Ok(Some((mount_id, metadata.dev(), metadata.ino())))
            }
            #[cfg(not(unix))]
            {
                let _ = metadata;
                Ok(None)
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(SandboxError::InvalidPath {
            path: current.to_string_lossy().into_owned(),
            reason: format!("cannot stat audited directory for sockets: {error}"),
        }),
    }
}

/// Adjudicate a `read_dir` failure for the socket walk.
///
/// Returns `Ok(())` when the directory should be skipped (missing, or an
/// `/etc` subtree entry that is neither readable nor searchable); returns
/// `Err` for every fail-closed condition, including the searchable-but-
/// unreadable `/etc` probe mismatch.
fn audit_read_dir_error(
    current: &Path,
    error: &std::io::Error,
    etc_subtree: bool,
) -> Result<(), SandboxError> {
    if error.kind() == std::io::ErrorKind::NotFound {
        return Ok(());
    }
    if error.kind() != std::io::ErrorKind::PermissionDenied {
        return Err(SandboxError::InvalidPath {
            path: current.to_string_lossy().into_owned(),
            reason: format!("cannot audit mounted tree for Unix sockets: {error}"),
        });
    }
    if etc_subtree {
        match std::fs::symlink_metadata(current.join(".")) {
            Err(probe) if probe.kind() == std::io::ErrorKind::PermissionDenied => {
                // No search permission either: the directory can neither be
                // enumerated nor traversed; tolerate the defensive /etc audit.
                return Ok(());
            }
            Ok(_) => {
                return Err(SandboxError::BackendValidation(format!(
                    "directory `{}` is unreadable but searchable (read_dir denied, \
                     dot-stat succeeded) inside the audited /etc tree; a searchable \
                     non-readable directory can hide Unix sockets and must be made \
                     readable or explicitly shielded before planning",
                    current.display()
                )));
            }
            Err(probe) => {
                return Err(SandboxError::InvalidPath {
                    path: current.to_string_lossy().into_owned(),
                    reason: format!(
                        "permission-denied read_dir followed by an unexpected dot-probe \
                         error: {probe}"
                    ),
                });
            }
        }
    }
    Err(SandboxError::BackendValidation(format!(
        "cannot read directory `{}` while auditing a mounted tree for Unix sockets: \
         permission denied; make the tree readable or bind a narrower sub-path",
        current.display()
    )))
}

/// Classify one directory entry: record socket inodes (including best-effort
/// symlinks-to-sockets) and push real subdirectories onto the walk event
/// stack.
fn audit_socket_entry(
    entry: std::io::Result<std::fs::DirEntry>,
    current: &Path,
    found: &mut Vec<PathBuf>,
    stack: &mut Vec<SocketWalkEvent>,
) -> Result<(), SandboxError> {
    let entry = entry.map_err(|error| SandboxError::InvalidPath {
        path: current.to_string_lossy().into_owned(),
        reason: format!("cannot read a directory entry while auditing sockets: {error}"),
    })?;
    let path = entry.path();
    let file_type = entry
        .file_type()
        .map_err(|error| SandboxError::InvalidPath {
            path: path.to_string_lossy().into_owned(),
            reason: format!("cannot stat a directory entry while auditing sockets: {error}"),
        })?;
    if file_type_is_socket(file_type) {
        found.push(path);
        return Ok(());
    }
    if file_type.is_symlink() {
        // Best-effort detection of a symlink to a socket; never descend.
        if let Ok(metadata) = std::fs::metadata(&path)
            && file_type_is_socket(metadata.file_type())
        {
            found.push(path);
        }
        return Ok(());
    }
    if file_type.is_dir() {
        stack.push(SocketWalkEvent::Enter(path));
    }
    Ok(())
}

/// Whether a filesystem type is a Unix domain socket (false on non-Unix).
#[cfg(unix)]
fn file_type_is_socket(file_type: std::fs::FileType) -> bool {
    file_type.is_socket()
}

/// Whether a filesystem type is a Unix domain socket (false on non-Unix).
#[cfg(not(unix))]
fn file_type_is_socket(_file_type: std::fs::FileType) -> bool {
    false
}

/// Append the isolation flags this planner actually enforces, as native args.
fn append_isolation_args(profile: &SandboxProfile, args: &mut Vec<OsString>) {
    if profile.isolation.die_with_parent {
        args.push(OsString::from("--die-with-parent"));
    }
    if profile.isolation.unshare_pid {
        args.push(OsString::from("--unshare-pid"));
    }
    if profile.isolation.new_session {
        // `bwrap --new-session` calls setsid(2) and detaches the sandbox from
        // the controlling terminal, blocking the legacy TIOCSTI terminal
        // injection ioctl. Gate presets enable it; the interactive Herdr
        // engine view opts out to preserve foreground process-group parity.
        args.push(OsString::from("--new-session"));
    }
    match profile.isolation.network {
        NetworkPolicy::LoopbackOnly | NetworkPolicy::HostLoopbackRelayOnly => {
            args.push(OsString::from("--unshare-net"));
        }
        NetworkPolicy::Inherited => {}
    }
    if let crate::isolation::UserNamespacePolicy::UnprivilegedMap {
        inside_uid,
        inside_gid,
    } = profile.isolation.userns
    {
        args.extend([
            OsString::from("--unshare-user"),
            OsString::from("--uid"),
            OsString::from(inside_uid.to_string()),
            OsString::from("--gid"),
            OsString::from(inside_gid.to_string()),
        ]);
    }
}

/// Build the pure `systemd-run --user --scope` prefix for a compiled cgroup
/// plan (Codex R5 P1-6).
///
/// When `expand_environment` is `true` the prefix includes
/// `--expand-environment=no` immediately after `--scope`. That flag exists
/// only on systemd >= 254; older hosts (for example the n252 verification
/// host with systemd 241) reject the unknown option and every scoped launch
/// would fail. The caller decides the boolean via
/// [`systemd_expand_environment_supported`].
///
/// The returned vector ends with the literal `--` separator; the caller
/// appends the `bwrap` program and its argv.
fn systemd_scope_prefix(
    cg: &crate::limits::CgroupV2Plan,
    expand_environment: bool,
) -> Vec<OsString> {
    let mut prefix = vec![OsString::from("--user"), OsString::from("--scope")];
    if expand_environment {
        prefix.push(OsString::from("--expand-environment=no"));
    }
    prefix.push(OsString::from("--unit"));
    prefix.push(OsString::from(cg.scope_name.clone()));
    if let Some(slice) = &cg.slice {
        prefix.push(OsString::from(format!("--slice={slice}")));
    }
    for (k, v) in &cg.properties {
        // Always use the long `--property=KEY=VAL` form; the short `-p=`
        // spelling is accepted by systemd-run but is inconsistent and
        // was the source of a contract assertion mismatch.
        prefix.push(OsString::from(format!("--property={k}={v}")));
    }
    prefix.push(OsString::from("--"));
    prefix
}

/// Identity key for a probed launcher path (Codex R6 P2-1).
///
/// The probe cache must invalidate when the program at a path is replaced
/// (same path, new inode/mtime), so entries are keyed by the path plus its
/// `(dev, ino, mtime_nanos)` identity rather than the path spelling alone.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct ProbeCacheKey {
    /// Program path the probe ran against.
    path: PathBuf,
    /// `st_dev` of the program inode (zero when the path cannot be stat'd).
    dev: u64,
    /// `st_ino` of the program inode (zero when unstat-able).
    ino: u64,
    /// Modification time in nanoseconds since the Unix epoch.
    mtime_nanos: u128,
}

impl ProbeCacheKey {
    /// Build the identity key for an existing regular program using FOLLOWING
    /// metadata (Codex R7 P2-2).
    ///
    /// Returns `None` when the path cannot be stat'd or is not a regular
    /// file. Callers must never synthesize a zero-identity `(0, 0, 0)` key
    /// for a bare/unresolvable launcher: the old `for_path` did that for a
    /// relative word such as `"systemd-run"` (whose `symlink_metadata` is
    /// resolved against the test/process CWD and usually fails), after which
    /// the probe spawned the bare word through the AMBIENT `PATH` and cached
    /// a key that no real resolved program could share.
    fn try_for_path(path: &Path) -> Option<Self> {
        let meta = std::fs::metadata(path).ok()?;
        if !meta.is_file() {
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Some(Self {
                path: path.to_path_buf(),
                dev: meta.dev(),
                ino: meta.ino(),
                mtime_nanos: u128::try_from(meta.mtime().max(0)).unwrap_or(0) * 1_000_000_000
                    + u128::try_from(meta.mtime_nsec().max(0)).unwrap_or(0),
            })
        }
        #[cfg(not(unix))]
        {
            let mtime_nanos = meta
                .modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|duration| duration.as_nanos())
                .unwrap_or(0);
            Some(Self {
                path: path.to_path_buf(),
                dev: 0,
                ino: 0,
                mtime_nanos,
            })
        }
    }
}

/// Cache of `systemd-run` capability probes keyed by the program's kernel
/// identity. Each distinct program inode is probed at most once per process;
/// probe failures are cached as `false` so a missing/broken launcher does not
/// add a subprocess to every plan.
static SYSTEMD_EXPAND_PROBE_CACHE: OnceLock<Mutex<BTreeMap<ProbeCacheKey, bool>>> = OnceLock::new();

/// Probe whether `program`'s `systemd-run` supports
/// `--expand-environment=no` (systemd major version >= 254).
///
/// Runs `<program> --version` with a CLEARED process environment populated
/// only from the validated `plan_env` map (Codex R7 P2-2: the probe must use
/// the same allowlisted environment the launcher will receive, so a stub
/// discovered through a plan-provided `PATH` is exercised deterministically
/// and the ambient process environment never influences the result).
/// Parses the first line's leading integer (`systemd 255.4 ...` or
/// `systemd 241`), and returns `false` on ANY error (missing/non-file program,
/// spawn failure, non-zero exit, unparseable output, or major < 254).
/// Results are cached per program identity for the lifetime of the process.
///
/// A program word that cannot be resolved to an existing regular file via
/// [`ProbeCacheKey::try_for_path`] yields `false` immediately WITHOUT spawning
/// and WITHOUT inserting a cache entry: a bare unresolved word must never be
/// probed through the ambient `PATH` under a zero identity key.
pub(crate) fn systemd_expand_environment_supported(
    program: &Path,
    plan_env: &BTreeMap<String, OsString>,
) -> bool {
    let Some(key) = ProbeCacheKey::try_for_path(program) else {
        return false;
    };
    let cache = SYSTEMD_EXPAND_PROBE_CACHE.get_or_init(|| Mutex::new(BTreeMap::new()));
    if let Ok(known) = cache.lock()
        && let Some(supported) = known.get(&key)
    {
        return *supported;
    }
    let supported = probe_systemd_expand_environment(program, plan_env);
    if let Ok(mut known) = cache.lock() {
        known.insert(key, supported);
    }
    supported
}

/// Resolve a configured launcher name against the validated outer
/// environment's `PATH` (Codex R6 P2-1).
///
/// The planner never reads the process environment (the env-boundary guard
/// forbids production `std::env` lookups); the only `PATH` consulted is the
/// allowlisted [`BwrapBackend::systemd_user_env`] map that is handed to the
/// top-level launcher via [`ExecutionPlan::env`].
///
/// - A program word containing a path component separator is used as-is and
///   canonicalized when it exists (canonicalization failure keeps the raw
///   word).
/// - A bare name is looked up left-to-right in the byte-split `PATH`; the
///   first entry that is a regular file with any execute bit set wins and is
///   canonicalized so the [`std::process::Command`] and the version probe hit
///   the exact same inode.
///
/// Returns `None` when no usable executable is found; the caller then falls
/// back to the configured program word (preserving the R5 behavior).
pub(crate) fn resolve_program_in_env_path(
    program: &Path,
    plan_env: &BTreeMap<String, OsString>,
) -> Option<PathBuf> {
    if program.components().count() > 1 {
        return Some(std::fs::canonicalize(program).unwrap_or_else(|_| program.to_path_buf()));
    }
    let path_value = plan_env.get("PATH")?;
    #[cfg(unix)]
    {
        for dir_bytes in path_value.as_encoded_bytes().split(|&byte| byte == b':') {
            if dir_bytes.is_empty() {
                continue;
            }
            let dir = Path::new(OsStr::from_bytes(dir_bytes));
            let candidate = dir.join(program);
            if let Ok(metadata) = std::fs::metadata(&candidate)
                && metadata.is_file()
                && metadata.mode() & 0o111 != 0
            {
                return Some(std::fs::canonicalize(&candidate).unwrap_or(candidate));
            }
        }
    }
    #[cfg(not(unix))]
    {
        for dir in path_value.to_string_lossy().split(':') {
            if dir.is_empty() {
                continue;
            }
            let candidate = PathBuf::from(dir).join(program);
            if std::fs::metadata(&candidate).is_ok_and(|meta| meta.is_file()) {
                return Some(std::fs::canonicalize(&candidate).unwrap_or(candidate));
            }
        }
    }
    None
}

/// Uncached probe implementation for [`systemd_expand_environment_supported`].
fn probe_systemd_expand_environment(program: &Path, plan_env: &BTreeMap<String, OsString>) -> bool {
    let Ok(output) = std::process::Command::new(program)
        .arg("--version")
        .env_clear()
        .envs(plan_env.iter())
        .output()
    else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let first_line = text.lines().next().unwrap_or("");
    // First token is usually "systemd"; the major version is the next
    // whitespace-delimited token consisting of digits (optionally with a
    // `.minor` suffix).
    let mut tokens = first_line.split_whitespace();
    let _program_name = tokens.next();
    let Some(version_token) = tokens.next() else {
        return false;
    };
    let major_str = version_token.split('.').next().unwrap_or("");
    match major_str.parse::<u32>() {
        Ok(major) => major >= 254,
        Err(_) => false,
    }
}

/// Wrap a native bwrap argv stream in `systemd-run --user --scope` when a
/// cgroup plan is active.
///
/// The `--expand-environment=no` prefix flag is emitted only when the
/// resolved host `systemd-run` is probed to be systemd >= 254 (Codex R5
/// P1-6); on older systemd the flag is omitted so scoped launches keep
/// working. The configured launcher name is resolved through the validated
/// outer `PATH` first (Codex R6 P2-1); the returned program is the resolved
/// absolute path so the launch `Command` and the capability probe share one
/// inode.
///
/// Codex R7 P2-2: when the configured word cannot be resolved to an existing
/// regular file through `plan_env` (a bare `"systemd-run"` with no usable
/// `PATH`, or a missing explicit path), the function does NOT probe the raw
/// word through the ambient process environment and does NOT consult the
/// probe cache. It emits the scope prefix WITHOUT the expand flag and returns
/// the raw configured word; the subsequent spawn attempt reports the failure
/// through the normal launch error path.
///
/// Pin `argv_index` values recorded against the inner bwrap vector are
/// shifted by `prefix.len() + 1` (the prefix words plus the bwrap program
/// word) so [`crate::backend::ExecutionPlan::prepare_launch`] splices the
/// exact mask slot in the wrapped argv (Codex R6 P1-1).
fn wrap_with_systemd(
    backend: &BwrapBackend,
    cgroup: Option<&crate::limits::CgroupV2Plan>,
    plan_env: &BTreeMap<String, OsString>,
    bwrap_args: Vec<OsString>,
    pinned_mounts: &mut [PinnedMount],
) -> (PathBuf, Vec<OsString>) {
    let Some(cg) = cgroup else {
        return (backend.bwrap_program.clone(), bwrap_args);
    };
    let Some(resolved_program) =
        resolve_program_in_env_path(&backend.systemd_run_program, plan_env)
    else {
        let mut wrapped = systemd_scope_prefix(cg, false);
        let pin_offset = wrapped.len() + 1;
        for pin in pinned_mounts.iter_mut() {
            if let Some(index) = pin.argv_index.as_mut() {
                *index = index.saturating_add(pin_offset);
            }
        }
        wrapped.push(backend.bwrap_program.as_os_str().to_owned());
        wrapped.extend(bwrap_args);
        return (backend.systemd_run_program.clone(), wrapped);
    };
    let expand = systemd_expand_environment_supported(&resolved_program, plan_env);
    let mut wrapped = systemd_scope_prefix(cg, expand);
    let pin_offset = wrapped.len() + 1;
    for pin in pinned_mounts.iter_mut() {
        if let Some(index) = pin.argv_index.as_mut() {
            *index = index.saturating_add(pin_offset);
        }
    }
    wrapped.push(backend.bwrap_program.as_os_str().to_owned());
    wrapped.extend(bwrap_args);
    (resolved_program, wrapped)
}

#[cfg(all(test, unix))]
mod r4_bwrap_audit_tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::audit_tree_sockets;

    static R4_INLINE_NEXT: AtomicU64 = AtomicU64::new(0);

    fn r4_inline_scratch(label: &str) -> PathBuf {
        let ordinal = R4_INLINE_NEXT.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let root =
            std::env::temp_dir().join(format!("n252-pr410-r4-inline-{label}-{pid}-{ordinal}"));
        fs::create_dir_all(&root).expect("create inline audit scratch");
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).expect("chmod scratch 0700");
        root
    }

    /// Restore a fixture directory's mode before Drop removes the tree.
    struct R4ModeRestore {
        path: PathBuf,
        mode: u32,
    }

    impl Drop for R4ModeRestore {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(self.mode));
        }
    }

    #[test]
    fn etc_searchable_unreadable_dir_fails_closed() {
        // Codex R4 P1-3 strict /etc rule: a 0o111 directory is searchable
        // (the dot probe succeeds) but read_dir is denied; such a directory
        // can hide socket entries and must fail the audit.
        let root = r4_inline_scratch("etc-0111");
        let locked = root.join("locked");
        fs::create_dir_all(&locked).expect("locked fixture dir");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o111)).expect("chmod 0111");
        let restore = R4ModeRestore {
            path: locked.clone(),
            mode: 0o700,
        };

        let mut visited = BTreeSet::new();
        let err = audit_tree_sockets(&root, true, &mut visited)
            .expect_err("searchable-but-unreadable /etc subtree must fail closed");
        let message = err.to_string();
        assert!(message.contains("searchable"), "{message}");
        assert!(message.contains("locked"), "{message}");

        drop(restore);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn etc_unsearchable_dir_with_failed_dot_probe_is_tolerated() {
        // A 0o000 directory blocks both read_dir and the dot probe (no search
        // bit); the kernel cannot traverse it for anyone without CAP_DAC_OVERRIDE,
        // so the defensive /etc audit tolerates it and returns no sockets.
        let root = r4_inline_scratch("etc-000");
        let denied = root.join("denied");
        fs::create_dir_all(&denied).expect("denied fixture dir");
        fs::set_permissions(&denied, fs::Permissions::from_mode(0o000)).expect("chmod 000");
        let restore = R4ModeRestore {
            path: denied.clone(),
            mode: 0o700,
        };

        let mut visited = BTreeSet::new();
        let sockets = audit_tree_sockets(&root, true, &mut visited)
            .expect("a fully unsearchable /etc directory is tolerated");
        assert!(sockets.is_empty(), "{sockets:?}");

        drop(restore);
        let _ = fs::remove_dir_all(&root);
    }

    fn r5_cg_plan() -> crate::limits::CgroupV2Plan {
        crate::limits::CgroupV2Plan {
            scope_name: "r5-inline-scope-123".to_string(),
            properties: vec![
                ("MemoryMax".to_string(), "512M".to_string()),
                ("CPUQuota".to_string(), "200%".to_string()),
            ],
            delegated: false,
            slice: Some("spawn-r5.slice".to_string()),
        }
    }

    #[test]
    fn r5_p1_6_systemd_scope_prefix_ordering_both_expand_modes() {
        // Codex R5 P1-6: the pure prefix must place --expand-environment=no
        // immediately after --scope exactly when the host probe says the
        // systemd-run is >= 254; the flag is absent on older systemd.
        let cg = r5_cg_plan();

        let expanded = super::systemd_scope_prefix(&cg, true);
        let expanded_str: Vec<String> = expanded
            .iter()
            .map(|w| w.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            expanded_str,
            vec![
                "--user",
                "--scope",
                "--expand-environment=no",
                "--unit",
                "r5-inline-scope-123",
                "--slice=spawn-r5.slice",
                "--property=MemoryMax=512M",
                "--property=CPUQuota=200%",
                "--",
            ]
        );

        let legacy = super::systemd_scope_prefix(&cg, false);
        let legacy_str: Vec<String> = legacy
            .iter()
            .map(|w| w.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            legacy_str,
            vec![
                "--user",
                "--scope",
                "--unit",
                "r5-inline-scope-123",
                "--slice=spawn-r5.slice",
                "--property=MemoryMax=512M",
                "--property=CPUQuota=200%",
                "--",
            ]
        );
        assert!(
            !legacy_str.iter().any(|w| w.contains("expand-environment")),
            "legacy prefix must not carry the unknown flag: {legacy_str:?}"
        );
    }

    /// Write an executable fake `systemd-run` that prints the given version
    /// line and exits with `code`.
    fn r5_fake_systemd_run(label: &str, version_line: &str, code: i32) -> PathBuf {
        let root = r4_inline_scratch(&format!("p1-6-{label}"));
        let program = root.join("systemd-run");
        let script = format!("#!/bin/sh\nprintf '%s\\n' '{version_line}'\nexit {code}\n");
        fs::write(&program, script).expect("write fake systemd-run");
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).expect("chmod fake");
        program
    }

    #[test]
    fn r5_p1_6_expand_probe_parses_major_version_and_caches() {
        // Codex R5 P1-6: major >= 254 enables the flag; 253/241 and any
        // spawn/exit/parse failure disable it. Each fake program has a unique
        // path so the process-wide cache cannot cross cases.
        let empty_env = BTreeMap::new();
        let v255 = r5_fake_systemd_run("v255", "systemd 255.4-1", 0);
        assert!(super::systemd_expand_environment_supported(
            &v255, &empty_env
        ));
        // Cached result is stable on a second call.
        assert!(super::systemd_expand_environment_supported(
            &v255, &empty_env
        ));

        let v254 = r5_fake_systemd_run("v254", "systemd 254", 0);
        assert!(super::systemd_expand_environment_supported(
            &v254, &empty_env
        ));

        let v253 = r5_fake_systemd_run("v253", "systemd 253.7", 0);
        assert!(!super::systemd_expand_environment_supported(
            &v253, &empty_env
        ));

        let v241 = r5_fake_systemd_run("v241", "systemd 241 (241-1)", 0);
        assert!(!super::systemd_expand_environment_supported(
            &v241, &empty_env
        ));

        let bad_output = r5_fake_systemd_run("bad", "not-a-version-line", 0);
        assert!(!super::systemd_expand_environment_supported(
            &bad_output,
            &empty_env
        ));

        let failing = r5_fake_systemd_run("fail", "systemd 255", 1);
        assert!(!super::systemd_expand_environment_supported(
            &failing, &empty_env
        ));

        let missing = std::env::temp_dir().join(format!(
            "n252-pr410-r5-no-such-systemd-run-{}-{}",
            std::process::id(),
            R4_INLINE_NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        assert!(!super::systemd_expand_environment_supported(
            &missing, &empty_env
        ));

        for p in [v255, v254, v253, v241, bad_output, failing] {
            let _ = fs::remove_dir_all(p.parent().expect("fake parent"));
        }
    }
}

/// Codex R6 P2-1 inline coverage for the validated-`PATH` launcher resolver and
/// the same-path probe-cache re-keying that makes a replaced `systemd-run`
/// re-probe instead of reusing a stale capability verdict.
#[cfg(all(test, unix))]
mod r6_p2_1_resolution_tests {
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::{resolve_program_in_env_path, systemd_expand_environment_supported};

    static R6_RESOLVE_NEXT: AtomicU64 = AtomicU64::new(0);

    fn r6_resolve_scratch(label: &str) -> PathBuf {
        let ordinal = R6_RESOLVE_NEXT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "n252-pr410-r6-inline-resolve-{label}-{}-{ordinal}",
            std::process::id()
        ));
        fs::create_dir_all(&root).expect("create r6 resolution scratch");
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))
            .expect("chmod r6 resolution scratch 0700");
        root
    }

    /// Write a fake launcher script at `path` with the given permission mode.
    fn r6_write_stub(path: &Path, version_line: &str, mode: u32) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create stub parent");
        }
        let script = format!("#!/bin/sh\nprintf '%s\\n' '{version_line}'\n");
        fs::write(path, script).expect("write fake launcher stub");
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("chmod stub");
    }

    fn r6_path_env(entries: &[&Path]) -> BTreeMap<String, OsString> {
        let value = entries
            .iter()
            .map(|dir| dir.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(":");
        BTreeMap::from([("PATH".to_string(), OsString::from(value))])
    }

    #[test]
    fn r6_p2_1_resolve_bare_name_walks_path_left_to_right_and_skips_non_executable() {
        // Codex R6 P2-1: a bare `systemd-run` word is resolved ONLY against
        // the planner-provided allowlisted PATH (never the process env), in
        // left-to-right order; a regular file without any execute bit is
        // skipped and the first executable regular file wins, canonicalized.
        let root = r6_resolve_scratch("order");
        let dir_zero = root.join("dir-zero");
        let dir_a = root.join("dir-a");
        let dir_b = root.join("dir-b");
        fs::create_dir_all(&dir_zero).expect("dir zero");
        fs::create_dir_all(&dir_a).expect("dir a");
        fs::create_dir_all(&dir_b).expect("dir b");

        let non_exec = dir_zero.join("systemd-run");
        r6_write_stub(&non_exec, "systemd 241", 0o644);
        let winner_a = dir_a.join("systemd-run");
        r6_write_stub(&winner_a, "systemd 241 (241-1)", 0o755);
        let winner_b = dir_b.join("systemd-run");
        r6_write_stub(&winner_b, "systemd 255.4-1", 0o755);

        let env = r6_path_env(&[&dir_zero, &dir_a, &dir_b]);
        let resolved = resolve_program_in_env_path(Path::new("systemd-run"), &env);
        let expected_a = fs::canonicalize(&winner_a).expect("canonicalize winner a");
        let canonical_b = fs::canonicalize(&winner_b).expect("canonical winner b");
        assert_eq!(resolved, Some(expected_a.clone()));
        assert_ne!(resolved, Some(canonical_b));
        assert_ne!(
            resolved,
            Some(fs::canonicalize(&non_exec).expect("canonical non-exec"))
        );

        // Empty PATH components (leading / doubled / trailing colon) are
        // skipped rather than treated as the current directory.
        let env_empty_components = BTreeMap::from([(
            "PATH".to_string(),
            OsString::from(format!("::{}:{}:", dir_a.display(), dir_b.display())),
        )]);
        assert_eq!(
            resolve_program_in_env_path(Path::new("systemd-run"), &env_empty_components),
            Some(expected_a)
        );

        // A non-executable earlier entry is skipped even when followed by an
        // empty component and then the executable winner.
        let env_skip = BTreeMap::from([(
            "PATH".to_string(),
            OsString::from(format!("{}::{}", dir_zero.display(), dir_a.display())),
        )]);
        assert_eq!(
            resolve_program_in_env_path(Path::new("systemd-run"), &env_skip),
            Some(fs::canonicalize(&winner_a).expect("canonicalize winner a again"))
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn r6_p2_1_resolve_without_usable_path_returns_none() {
        // Codex R6 P2-1: missing PATH key, empty PATH, colon-only PATH, and
        // PATH entries that contain no executable launcher all yield None so
        // `wrap_with_systemd` falls back to the configured program word.
        let no_path = BTreeMap::new();
        assert_eq!(
            resolve_program_in_env_path(Path::new("systemd-run"), &no_path),
            None
        );

        let empty_path = BTreeMap::from([("PATH".to_string(), OsString::new())]);
        assert_eq!(
            resolve_program_in_env_path(Path::new("systemd-run"), &empty_path),
            None
        );

        let colon_only = BTreeMap::from([("PATH".to_string(), OsString::from(":::"))]);
        assert_eq!(
            resolve_program_in_env_path(Path::new("systemd-run"), &colon_only),
            None
        );

        let root = r6_resolve_scratch("none");
        let missing_dir = root.join("no-such-dir");
        let env_missing_dirs = r6_path_env(&[&missing_dir, &root.join("also-missing")]);
        assert_eq!(
            resolve_program_in_env_path(Path::new("systemd-run"), &env_missing_dirs),
            None
        );

        // A PATH directory that only holds a non-executable `systemd-run`.
        let locked_dir = root.join("non-exec-only");
        fs::create_dir_all(&locked_dir).expect("locked dir");
        let stub = locked_dir.join("systemd-run");
        r6_write_stub(&stub, "systemd 255", 0o600);
        let env_non_exec = r6_path_env(&[&locked_dir]);
        assert_eq!(
            resolve_program_in_env_path(Path::new("systemd-run"), &env_non_exec),
            None
        );

        // A bare name that does not exist anywhere on PATH.
        let env_one_dir = r6_path_env(&[&locked_dir]);
        assert_eq!(
            resolve_program_in_env_path(Path::new("totally-other-launcher"), &env_one_dir),
            None
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn r6_p2_1_resolve_multi_component_word_is_used_as_is_and_ignores_path() {
        // Codex R6 P2-1: any program word containing a path separator is not
        // looked up on PATH; an existing word is canonicalized so Command and
        // the probe share one inode, while a missing word keeps the raw input
        // for the caller's fallback/spawn error path.
        let root = r6_resolve_scratch("multi");
        let abs_dir = root.join("abs");
        let existing = abs_dir.join("systemd-run");
        r6_write_stub(&existing, "systemd 255", 0o755);

        // Even with a PATH that contains a same-named executable, the
        // multi-component word wins verbatim.
        let path_dir = root.join("path-entry");
        fs::create_dir_all(&path_dir).expect("path entry dir");
        let path_launcher = path_dir.join("systemd-run");
        r6_write_stub(&path_launcher, "systemd 241", 0o755);
        let env = r6_path_env(&[&path_dir]);

        let resolved = resolve_program_in_env_path(&existing, &env);
        assert_eq!(
            resolved,
            Some(fs::canonicalize(&existing).expect("canonical existing"))
        );
        assert_ne!(
            resolved,
            Some(fs::canonicalize(&path_launcher).expect("canonical path launcher"))
        );

        let missing = root.join("gone").join("systemd-run");
        let resolved_missing = resolve_program_in_env_path(&missing, &env);
        assert_eq!(resolved_missing, Some(missing.clone()));

        // A relative multi-component word (`.//systemd-run` style) is also
        // treated as a literal word rather than a bare PATH lookup.
        let relative = Path::new("./r6-p2-1-relative-systemd-run");
        let resolved_relative = resolve_program_in_env_path(relative, &env);
        assert_eq!(resolved_relative, Some(relative.to_path_buf()));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn r6_p2_1_probe_cache_rekeys_when_same_path_is_replaced() {
        // Codex R6 P2-1: the capability cache is keyed by (path, dev, ino,
        // mtime). A v241 stub at a stable path is cached as unsupported;
        // replacing the very same path with a v255 stub (new inode and a
        // later mtime) must re-probe and flip the verdict to supported,
        // instead of serving the stale cached `false`.
        let root = r6_resolve_scratch("rekey");
        let probe_dir = root.join("probe");
        fs::create_dir_all(&probe_dir).expect("probe dir");
        let program = probe_dir.join("systemd-run");

        r6_write_stub(&program, "systemd 241 (241-1)", 0o755);
        let empty_env = BTreeMap::new();
        assert!(
            !systemd_expand_environment_supported(&program, &empty_env),
            "v241 stub must probe as unsupported"
        );
        // Second call is served from the identity-keyed cache.
        assert!(!systemd_expand_environment_supported(&program, &empty_env));

        // Replace the file at the identical path with a newer capable stub.
        fs::remove_file(&program).expect("remove v241 stub");
        std::thread::sleep(std::time::Duration::from_millis(25));
        r6_write_stub(&program, "systemd 255.4-1", 0o755);

        assert!(
            systemd_expand_environment_supported(&program, &empty_env),
            "replaced same-path v255 stub must re-probe and be supported"
        );
        assert!(
            systemd_expand_environment_supported(&program, &empty_env),
            "new identity verdict must be cached and stable"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn r7_p2_2_bare_unresolvable_systemd_run_probes_nothing_and_keeps_raw_word() {
        // Codex R7 P2-2: a bare `"systemd-run"` with an EMPTY validated env
        // (no PATH key) cannot be resolved. The old code synthesized a zero
        // identity cache key from the failed `symlink_metadata` and then
        // spawned the bare word through the AMBIENT process PATH (which on a
        // developer/CI host often contains a real systemd-run), producing a
        // cached verdict under a bogus key and an expand flag the planner did
        // not earn from the validated env. The new contract:
        //   * the probe predicate returns false immediately;
        //   * the process-wide cache gains NO key whose path is the bare word;
        //   * `wrap_with_systemd` returns the raw bare word as program and
        //     emits the scope prefix WITHOUT `--expand-environment=no`.
        let backend = super::BwrapBackend {
            systemd_run_program: PathBuf::from("systemd-run"),
            ..super::BwrapBackend::default()
        };
        let cg = crate::limits::CgroupV2Plan {
            scope_name: "r7-bare-unresolvable".to_string(),
            properties: Vec::new(),
            delegated: false,
            slice: None,
        };
        let empty_env = BTreeMap::new();
        assert!(
            !systemd_expand_environment_supported(Path::new("systemd-run"), &empty_env),
            "bare unresolvable word must short-circuit to false"
        );

        let cache = super::SYSTEMD_EXPAND_PROBE_CACHE
            .get_or_init(|| std::sync::Mutex::new(BTreeMap::new()));
        let cache_guard = cache.lock().expect("probe cache lock");
        assert!(
            !cache_guard
                .keys()
                .any(|key| key.path == Path::new("systemd-run")),
            "no zero-identity cache key may be inserted for the bare word"
        );
        drop(cache_guard);

        let mut pins: Vec<super::PinnedMount> = Vec::new();
        let (program, wrapped) = super::wrap_with_systemd(
            &backend,
            Some(&cg),
            &empty_env,
            vec![OsString::from("--version")],
            &mut pins,
        );
        assert_eq!(program, PathBuf::from("systemd-run"));
        let words: Vec<String> = wrapped
            .iter()
            .map(|word| word.to_string_lossy().into_owned())
            .collect();
        assert!(
            !words.iter().any(|word| word.contains("expand-environment")),
            "unresolvable bare launcher must not carry the expand flag: {words:?}"
        );
        // The raw configured `systemd-run` word is the RETURNED OUTER PROGRAM
        // (asserted above), not an argv element. The wrapped stream is the
        // systemd scope prefix, its separator, the configured inner bwrap
        // program word (`BwrapBackend::default().bwrap_program` = `"bwrap"`),
        // and the caller's bwrap args.
        let first_dashdash = words
            .iter()
            .position(|word| word == "--")
            .expect("systemd prefix must end with `--`");
        assert_eq!(
            words[first_dashdash + 1],
            "bwrap",
            "the inner bwrap program word follows the systemd separator: {words:?}"
        );
        assert_eq!(
            words[first_dashdash + 2..],
            vec!["--version"],
            "caller bwrap args follow the inner program word: {words:?}"
        );
        assert!(
            !words.iter().any(|word| word == "systemd-run"),
            "the bare outer program word must not be duplicated inside argv: {words:?}"
        );
    }

    #[test]
    fn r7_p2_2_bare_name_resolves_through_plan_path_and_probes_with_plan_env() {
        // Codex R7 P2-2 positive counterpart: when the validated plan env
        // supplies a PATH whose first entry holds an executable v255 stub,
        // the bare configured word resolves to the canonical stub, the probe
        // runs with `env_clear()` + the plan env (the stub's `#!/bin/sh`
        // shebang needs no ambient PATH), and `wrap_with_systemd` returns
        // the canonical program with `--expand-environment=no` in the prefix.
        let root = r6_resolve_scratch("r7-bare-path");
        let bin_dir = root.join("bin");
        fs::create_dir_all(&bin_dir).expect("bin dir");
        let stub = bin_dir.join("systemd-run");
        r6_write_stub(&stub, "systemd 255.4-1", 0o755);
        let env = r6_path_env(&[&bin_dir]);

        let backend = super::BwrapBackend {
            systemd_run_program: PathBuf::from("systemd-run"),
            ..super::BwrapBackend::default()
        };
        let cg = crate::limits::CgroupV2Plan {
            scope_name: "r7-bare-resolved".to_string(),
            properties: Vec::new(),
            delegated: false,
            slice: None,
        };

        let resolved = resolve_program_in_env_path(Path::new("systemd-run"), &env)
            .expect("bare name must resolve through plan PATH");
        assert_eq!(resolved, fs::canonicalize(&stub).expect("canonical stub"));
        assert!(
            systemd_expand_environment_supported(&resolved, &env),
            "plan-env probe of v255 stub must be supported"
        );

        let mut pins: Vec<super::PinnedMount> = Vec::new();
        let (program, wrapped) = super::wrap_with_systemd(
            &backend,
            Some(&cg),
            &env,
            vec![
                OsString::from("--bind"),
                OsString::from("/a"),
                OsString::from("/b"),
            ],
            &mut pins,
        );
        assert_eq!(
            program,
            fs::canonicalize(&stub).expect("canonical stub program")
        );
        let words: Vec<String> = wrapped
            .iter()
            .map(|word| word.to_string_lossy().into_owned())
            .collect();
        assert!(
            words.iter().any(|word| word == "--expand-environment=no"),
            "resolved v255 launcher must emit the expand flag: {words:?}"
        );
        // The inner bwrap program word follows the systemd prefix.
        let bwrap_pos = words
            .iter()
            .position(|word| word == backend.bwrap_program.to_string_lossy().as_ref())
            .expect("bwrap program word present");
        assert!(
            words[bwrap_pos + 1..].iter().any(|word| word == "--bind"),
            "bwrap args must follow the bwrap program word: {words:?}"
        );

        let _ = fs::remove_dir_all(&root);
    }
}

/// Codex R7 P1-1 alias parent-anchoring and scoped cycle-guard coverage.
#[cfg(all(test, unix))]
mod r7_alias_scope_tests {
    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};

    use super::{
        LayoutAlias, alias_anchor_target_forms, check_alias_anchor,
        resolve_sandbox_path_through_aliases,
    };

    /// Build a layout alias with explicit precomputed fields.
    fn r7_alias(
        idx: usize,
        link: &str,
        raw_target: &str,
        target: &str,
        link_forms: &[&str],
    ) -> LayoutAlias {
        LayoutAlias {
            idx,
            link: PathBuf::from(link),
            link_forms: link_forms.iter().map(PathBuf::from).collect(),
            target: PathBuf::from(target),
            raw_target: PathBuf::from(raw_target),
        }
    }

    fn set_of(paths: &[&str]) -> BTreeSet<PathBuf> {
        paths.iter().map(PathBuf::from).collect()
    }

    #[test]
    fn r7_p1_1_relative_target_anchors_at_link_parent_only() {
        // Case 1: `/opt/app/current -> run`. The relative target `run` must
        // anchor at the LINK PARENT (`/opt/app/run`), never at the root
        // (`/run`). The old root-anchoring produced `/run`, which the
        // `/run` runtime-socket shield then falsely rejected as a protected
        // alias target.
        let alias = r7_alias(
            0,
            "/opt/app/current",
            "run",
            "/opt/app/run",
            &["/opt/app/current"],
        );
        let forms = alias_anchor_target_forms(&alias, std::slice::from_ref(&alias));
        assert_eq!(
            forms,
            set_of(&["/opt/app/run"]),
            "relative target must anchor at the link parent: {forms:?}"
        );
        assert!(
            !forms.contains(Path::new("/run")),
            "bare root-anchored `/run` must never be a target form: {forms:?}"
        );

        // The anchor gate must therefore accept a destination stacking over
        // the alias link (no protected target).
        check_alias_anchor(
            0,
            Path::new("/opt/app/current"),
            &[PathBuf::from("/opt/app/current")],
            std::slice::from_ref(&alias),
            &[],
        )
        .expect("`/opt/app/current -> run` must not be rejected as a /run shield alias");
    }

    #[test]
    fn r7_p1_1_parentdir_relative_target_resolves_under_var_run() {
        // Case 2: `/var/app/current -> ../run` folds (after anchoring at the
        // link parent `/var/app`) to `/var/run`, which IS a runtime socket
        // root and must be rejected by the anchor gate.
        let alias = r7_alias(
            0,
            "/var/app/current",
            "../run",
            "/var/run",
            &["/var/app/current"],
        );
        let forms = alias_anchor_target_forms(&alias, std::slice::from_ref(&alias));
        assert!(
            forms.contains(Path::new("/var/run")),
            "`../run` anchored at `/var/app` must fold to `/var/run`: {forms:?}"
        );
        assert_eq!(
            crate::profile::runtime_shield_covering(Path::new("/var/run")),
            Some("/var/run")
        );
        let err = check_alias_anchor(
            0,
            Path::new("/var/app/current"),
            &[PathBuf::from("/var/app/current")],
            std::slice::from_ref(&alias),
            &[],
        )
        .expect_err("alias reaching `/var/run` must fail the anchor gate");
        let message = err.to_string();
        assert!(
            message.contains("protected runtime/shield root") || message.contains("/var/run"),
            "unexpected anchor error: {message}"
        );
    }

    #[test]
    fn r7_p1_1_scoped_guard_releases_after_target_expansion() {
        // Case 3: `/sub -> /real` walked on `/sub/../sub/secret`. Both
        // `/sub` spellings must expand: the first expansion's scoped guard
        // is released by its PopActive marker before the outer `..` and the
        // second `/sub` are processed, so the clean terminal is
        // `/real/secret` (not the cycle-blocked literal `/sub/secret`).
        let alias = r7_alias(0, "/sub", "/real", "/real", &["/sub"]);
        let resolved = resolve_sandbox_path_through_aliases(
            Path::new("/sub/../sub/secret"),
            std::slice::from_ref(&alias),
        );
        assert_eq!(
            resolved,
            set_of(&["/real/secret"]),
            "both `/sub` occurrences expand with scoped guard release: {resolved:?}"
        );
        assert!(
            !resolved.contains(Path::new("/sub/secret")),
            "the second `/sub` must not be left literal: {resolved:?}"
        );
    }

    #[test]
    fn r7_p1_1_alias_chain_through_trailing_link_terminates_clean() {
        // Case 4: chain `/a -> /b/c` and `/b/c/d -> /a`, walked on `/a/d`.
        // The trailing `d` resolves through the second alias back to `/a`,
        // then through the first to the clean directory `/b/c`; the scoped
        // guards make the nested re-expansion terminate.
        let a = r7_alias(0, "/a", "/b/c", "/b/c", &["/a"]);
        let bcd = r7_alias(1, "/b/c/d", "/a", "/a", &["/b/c/d"]);
        let aliases = [a, bcd];
        let resolved = resolve_sandbox_path_through_aliases(Path::new("/a/d"), &aliases);
        assert_eq!(
            resolved,
            set_of(&["/b/c"]),
            "chain must settle at the clean `/b/c` target: {resolved:?}"
        );
    }

    #[test]
    fn r7_p1_1_true_alias_cycle_terminates() {
        // Case 5: a genuine cycle `/a -> /b`, `/b -> /a` must terminate via
        // the active-ancestor scoped guard (and the 40-hop bound). The
        // re-entered link is left literal and the walk yields `/a`.
        let a = r7_alias(0, "/a", "/b", "/b", &["/a"]);
        let b = r7_alias(1, "/b", "/a", "/a", &["/b"]);
        let aliases = [a, b];
        let resolved = resolve_sandbox_path_through_aliases(Path::new("/a"), &aliases);
        assert!(
            resolved.contains(Path::new("/a")),
            "cyclic walk must terminate and keep the blocked spelling: {resolved:?}"
        );
        assert!(
            resolved.len() <= 2,
            "cycle must not fan out into an explosion of forms: {resolved:?}"
        );
    }
}
