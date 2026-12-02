//! Bubblewrap (`bwrap`) backend planner with optional `systemd-run` cgroup v2 wrapper.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, MetadataExt};

use crate::backend::{
    AuditedDir, ExecutionPlan, PinnedMount, PinnedMountKind, SandboxBackend, SandboxError,
};
use crate::isolation::{NetworkPolicy, SeccompProfile};
use crate::profile::{
    MountSpec, SandboxProfile, audit_gate_bind_source, canonicalize_lenient, normalize_abs_path,
    resolve_link_target, validate_trusted_ancestor_chain, validate_unix_socket_source,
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

        // Native OsString argv end-to-end: paths with arbitrary (non-UTF-8)
        // bytes are never rounded through `to_string_lossy` in argv construction.
        // Emission also validates and records identity pins for MaskFile and
        // UnixSocketBind sources.
        let mut bwrap_args = Vec::new();
        let pinned_mounts = emit_mount_args_os(&profile.mounts, &mut bwrap_args)?;

        // Mount-order/layout contract evaluated as a sequential stream state
        // machine: non-root Tmpfs shields (lexical + canonical), earlier
        // Symlink aliases, and every later generic bind's src/dst forms.
        validate_final_mount_layout(&profile.mounts)?;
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
        // P2-2: when the outer systemd-run wrapper carries the user-bus
        // connection env but the inner profile does not clear the environment,
        // strip the two bus keys from the bwrap workload so the sandboxed
        // process cannot reach the host user D-Bus / runtime dir. An explicit
        // profile `vars` entry (emitted below as --setenv) or unset entry wins.
        if cgroup.is_some() && !profile.env.clear_env {
            for bus_key in ["XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"] {
                let already_unset = profile.env.unset_vars.iter().any(|key| key == bus_key);
                let explicitly_set = profile.env.vars.contains_key(bus_key);
                if !already_unset && !explicitly_set {
                    bwrap_args.push(OsString::from("--unsetenv"));
                    bwrap_args.push(OsString::from(bus_key));
                }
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

        let (program, argv) = wrap_with_systemd(self, cgroup.as_ref(), bwrap_args);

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
                args.push(OsString::from("--ro-bind"));
                args.push(empty.as_os_str().to_owned());
                args.push(d.as_os_str().to_owned());
                pins.push(pin_from_metadata(
                    PinnedMountKind::MaskFile,
                    &empty,
                    &d,
                    &metadata,
                ));
            }
            MountSpec::UnixSocketBind { src, dst } => {
                let (s, metadata) = validate_unix_socket_source(src)?;
                let d = normalize_abs_path(dst)?;
                args.push(OsString::from("--ro-bind"));
                args.push(s.as_os_str().to_owned());
                args.push(d.as_os_str().to_owned());
                pins.push(pin_from_metadata(
                    PinnedMountKind::UnixSocket,
                    &s,
                    &d,
                    &metadata,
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
fn pin_from_metadata(
    kind: PinnedMountKind,
    src: &Path,
    dst: &Path,
    metadata: &std::fs::Metadata,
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
        if mode & 0o777 != 0o444 {
            return Err(SandboxError::InvalidPath {
                path: rendered,
                reason: format!(
                    "mask empty file must have permission bits exactly 0o444, got {:04o}; \
                     modes such as 0o400/0o555 or any writable bit are rejected",
                    mode & 0o7777
                ),
            });
        }
    }
    validate_trusted_ancestor_chain(&normalized, &metadata)?;
    Ok((normalized, metadata))
}

/// One non-root `MountSpec::Tmpfs` shield recorded while walking the mount
/// stream in order, with both lexical and lenient-canonical destination forms.
struct LayoutShield {
    idx: usize,
    lex: PathBuf,
    canon: PathBuf,
}

/// One earlier `MountSpec::Symlink` alias: the normalized symlink path maps to
/// its lexically resolved target (relative targets resolve against the link's
/// parent).
struct LayoutAlias {
    idx: usize,
    link: PathBuf,
    target: PathBuf,
}

/// Whether `form` equals a shield root or is a component-wise ancestor of it
/// in either the lexical or canonical spelling.
fn form_covers_shield(form: &Path, shield: &LayoutShield) -> bool {
    form == shield.lex.as_path()
        || shield.lex.starts_with(form)
        || form == shield.canon.as_path()
        || shield.canon.starts_with(form)
}

/// Validate the mount ordering contract as a SEQUENTIAL stream state machine
/// (Codex R4 P1-1).
///
/// The stream is evaluated mount-by-mount so earlier `Symlink` aliases and
/// earlier Tmpfs shields are both visible to every later generic bind:
///
/// - Every non-root Tmpfs destination is recorded as a shield in lexical and
///   lenient-canonical form.
/// - Every earlier Symlink is recorded in an alias table
///   (`link_norm -> resolved target`).
/// - For each later generic bind (`RoBind`/`RoBindTry`/`RwBind`):
///   1. Its destination is checked lexically, canonically, and after rewriting
///      any prefix that traverses an earlier Symlink alias; every form must
///      not equal or be an ancestor of an earlier shield.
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
                let d = normalize_abs_path(dst)?;
                if d.as_os_str() != "/" {
                    let canon = canonicalize_lenient(&d).unwrap_or_else(|| d.clone());
                    shields.push(LayoutShield { idx, lex: d, canon });
                }
            }
            MountSpec::Symlink { target, link } => {
                let link_norm = normalize_abs_path(link)?;
                let target_resolved = resolve_link_target(&link_norm, target);
                aliases.push(LayoutAlias {
                    idx,
                    link: link_norm,
                    target: target_resolved,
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

/// Per-generic-bind step of the sequential layout state machine: normalize
/// spellings, build the alias-rewritten destination forms, then run the
/// destination-shield, source-shield, and alias-anchor predicates.
fn validate_generic_bind_layout(
    idx: usize,
    src: &Path,
    dst: &Path,
    shields: &[LayoutShield],
    aliases: &[LayoutAlias],
) -> Result<(), SandboxError> {
    let src_norm = normalize_abs_path(src)?;
    let dst_norm = normalize_abs_path(dst)?;
    let src_canon = canonicalize_lenient(&src_norm).unwrap_or_else(|| src_norm.clone());
    let dst_canon = canonicalize_lenient(&dst_norm).unwrap_or_else(|| dst_norm.clone());

    // Destination forms: lexical, canonical, and alias-rewritten.
    let mut dst_forms: Vec<PathBuf> = vec![dst_norm.clone(), dst_canon];
    dst_forms.extend(alias_rewritten_forms(&dst_norm, aliases));

    check_destination_against_shields(idx, &dst_norm, &dst_forms, shields)?;
    check_source_against_shields(idx, &src_norm, &src_canon, &dst_norm, shields)?;
    check_alias_anchor(idx, &dst_norm, aliases, shields)?;
    Ok(())
}

/// Rewrite `dst_norm` through every earlier Symlink alias whose link path it
/// equals or traverses, producing the additional destination spellings that
/// must be checked against earlier shields.
fn alias_rewritten_forms(dst_norm: &Path, aliases: &[LayoutAlias]) -> Vec<PathBuf> {
    let mut rewritten = Vec::new();
    for alias in aliases {
        if dst_norm == alias.link || dst_norm.starts_with(&alias.link) {
            let form = if dst_norm == alias.link {
                alias.target.clone()
            } else {
                let tail = dst_norm
                    .strip_prefix(&alias.link)
                    .expect("starts_with checked");
                alias.target.join(tail)
            };
            rewritten.push(form);
        }
    }
    rewritten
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
fn check_alias_anchor(
    idx: usize,
    dst_norm: &Path,
    aliases: &[LayoutAlias],
    shields: &[LayoutShield],
) -> Result<(), SandboxError> {
    for alias in aliases {
        let covers_alias_link = dst_norm == alias.link || alias.link.starts_with(dst_norm);
        if !covers_alias_link {
            continue;
        }
        let alias_protected = crate::profile::runtime_shield_covering(&alias.target).is_some()
            || shields.iter().any(|shield| {
                form_covers_shield(&alias.target, shield)
                    || form_covers_shield(
                        &shield.lex,
                        &LayoutShield {
                            idx: 0,
                            lex: alias.target.clone(),
                            canon: alias.target.clone(),
                        },
                    )
            });
        if alias_protected {
            return Err(SandboxError::InvalidPath {
                path: dst_norm.to_string_lossy().into_owned(),
                reason: format!(
                    "mount at index {idx} destination `{}` stacks over the earlier \
                     Symlink alias at index {} (`{}` -> `{}`) whose target reaches \
                     a protected runtime/shield root; reorder the bind before the \
                     symlink or point the alias at a non-protected path",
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
/// Contract (Codex R4 P1-3/P2-1):
/// - `mask_host_sockets = false` records nothing.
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
///   pass, and real directories (or symlinks to them) are recursively
///   audited with a shared `(dev, ino)` dedup set so aliased FHS trees are
///   walked once. All eight FHS roots are audited; `/etc` uses the strict
///   EACCES dot-probe rule implemented in [`audit_tree_sockets`].
fn enforce_socket_mask(profile: &SandboxProfile) -> Result<Vec<AuditedDir>, SandboxError> {
    let policy = &profile.isolation.socket_mask;
    if !policy.mask_host_sockets {
        return Ok(Vec::new());
    }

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
    for path in &policy.allow_sockets {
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

    let mut visited: BTreeSet<(u64, u64)> = BTreeSet::new();
    let mut audited_dirs = Vec::new();
    for bind in &dir_binds {
        if let Some(record) = audit_one_generic_bind(profile, bind, &mut visited)? {
            audited_dirs.push(record);
        }
    }
    Ok(audited_dirs)
}

/// Classify and audit one generic bind, adjudicate every socket found in its
/// tree, and return the [`AuditedDir`] record when the source is a real
/// non-FHS directory.
fn audit_one_generic_bind(
    profile: &SandboxProfile,
    bind: &DirBind,
    visited: &mut BTreeSet<(u64, u64)>,
) -> Result<Option<AuditedDir>, SandboxError> {
    // `walk_root` is the tree actually walked; `record_identity` is the
    // `(dev, ino)` of a REAL directory source to pin for launch re-check.
    let Some((walk_root, record_identity)) = resolve_generic_bind_walk_root(bind)? else {
        return Ok(None);
    };

    let sockets = audit_tree_sockets(&walk_root, is_etc_subtree(&bind.src), visited)?;

    let record = match record_identity {
        Some((dev, ino))
            if !FHS_AUDIT_ROOTS
                .iter()
                .any(|root| bind.src == Path::new(root)) =>
        {
            Some(AuditedDir {
                src: bind.src.clone(),
                dst: bind.dst.clone(),
                dev,
                ino,
                is_gate: matches!(
                    profile.kind,
                    crate::profile::SandboxKind::GateBuild
                        | crate::profile::SandboxKind::GateScenario
                ),
                known_sockets: sockets.clone(),
            })
        }
        _ => None,
    };

    for host_socket in &sockets {
        let relative = host_socket
            .strip_prefix(&walk_root)
            .unwrap_or_else(|_| Path::new(""));
        let sandbox_socket = bind.dst.join(relative);
        let sandbox_norm = normalize_abs_path(&sandbox_socket).unwrap_or(sandbox_socket.clone());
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

    Ok(record)
}

/// The resolved walk root for one generic bind plus the optional kernel
/// `(dev, ino)` identity of a real directory source to pin for launch
/// re-check.
type GenericBindWalk = (PathBuf, Option<(u64, u64)>);

/// Stat a generic bind source and resolve the tree to walk together with the
/// `(dev, ino)` identity of a REAL directory source (pinned for launch
/// re-check).
///
/// Returns `Ok(None)` when the source carries no directory tree to audit:
/// ordinary regular-file binds, non-directory symlink targets, dangling
/// symlinks, and FIFO/device nodes. Socket sources are rejected with the
/// typed-pin guidance instead.
fn resolve_generic_bind_walk_root(bind: &DirBind) -> Result<Option<GenericBindWalk>, SandboxError> {
    let lstat = match std::fs::symlink_metadata(&bind.src) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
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
        // Ordinary regular-file bind: no directory tree to audit.
        return Ok(None);
    }
    if lstat.file_type().is_symlink() {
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
                if target.file_type().is_file() {
                    return Ok(None);
                }
                if target.file_type().is_dir() {
                    let resolved =
                        canonicalize_lenient(&bind.src).unwrap_or_else(|| bind.src.clone());
                    Ok(Some((resolved, None)))
                } else {
                    // FIFO / device / other non-directory target.
                    Ok(None)
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(SandboxError::InvalidPath {
                path: bind.src.to_string_lossy().into_owned(),
                reason: format!("cannot follow generic bind symlink source: {error}"),
            }),
        };
    }
    if lstat.file_type().is_dir() {
        #[cfg(unix)]
        let identity = Some((lstat.dev(), lstat.ino()));
        #[cfg(not(unix))]
        let identity = None;
        return Ok(Some((bind.src.clone(), identity)));
    }
    // FIFO, block/char device, ...: not a socket tree.
    Ok(None)
}

/// Re-verify one [`AuditedDir`] immediately before launch (Codex R4
/// P1-2/P1-3).
///
/// The source must still be a directory with the same `(dev, ino)` identity
/// captured at planning (an inode swap or rename is rejected). Gate trees get
/// the full recursive credential re-scan via
/// [`crate::profile::rescan_directory_credentials`]. The socket walk is then
/// repeated with a fresh dedup set; every socket found now must be one of the
/// `known_sockets` recorded at plan time, so a socket created after planning
/// aborts the launch.
pub(crate) fn verify_audited_dir(dir: &AuditedDir) -> Result<(), SandboxError> {
    let metadata =
        std::fs::symlink_metadata(&dir.src).map_err(|error| SandboxError::InvalidPath {
            path: dir.src.to_string_lossy().into_owned(),
            reason: format!("audited mount source cannot be stat'd before launch: {error}"),
        })?;
    if !metadata.file_type().is_dir() {
        return Err(SandboxError::BackendValidation(format!(
            "audited mount source `{}` (destination `{}`) is no longer a directory; refusing \
             launch",
            dir.src.display(),
            dir.dst.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.dev() != dir.dev || metadata.ino() != dir.ino {
            return Err(SandboxError::BackendValidation(format!(
                "audited mount directory `{}` identity changed since planning (planned dev={} \
                 ino={}; now dev={} ino={}); refusing launch",
                dir.src.display(),
                dir.dev,
                dir.ino,
                metadata.dev(),
                metadata.ino()
            )));
        }
    }
    if dir.is_gate {
        crate::profile::rescan_directory_credentials(&dir.src)?;
    }
    let mut visited = BTreeSet::new();
    let current_sockets = audit_tree_sockets(&dir.src, is_etc_subtree(&dir.src), &mut visited)?;
    for socket in current_sockets {
        if !dir.known_sockets.iter().any(|known| known == &socket) {
            return Err(SandboxError::BackendValidation(format!(
                "new Unix socket `{}` appeared in audited mount tree `{}` after planning; \
                 refusing launch (re-plan the profile to audit, cover, or pin it)",
                socket.display(),
                dir.src.display()
            )));
        }
    }
    Ok(())
}

/// Repeat the full gate bind-source credential/symlink/source audit on the
/// FINAL mount stream (Codex R4 P1-2).
///
/// The gate preset constructors audit their own inputs, but callers may
/// mutate `profile.mounts` after construction or build a profile literal;
/// [`BwrapBackend::plan`] therefore runs
/// [`audit_gate_bind_source`](crate::profile::audit_gate_bind_source) for
/// every generic bind of `GateBuild`/`GateScenario` except the eight
/// immutable FHS root trees (OS package/configuration trees covered by the
/// socket pass and the layout state machine).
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
        if FHS_AUDIT_ROOTS
            .iter()
            .any(|root| src_norm == Path::new(root))
        {
            continue;
        }
        let shields: Vec<PathBuf> = profile.mounts[..idx]
            .iter()
            .filter_map(|earlier| match earlier {
                MountSpec::Tmpfs { dst, .. } => normalize_abs_path(dst).ok(),
                _ => None,
            })
            .collect();
        audit_gate_bind_source(src, dst, &shields, true)?;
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

/// Recursively walk `root` with an explicit stack (never following symlink
/// directories) and return the host paths of every Unix domain socket inode.
///
/// `visited` is a shared `(st_dev, st_ino)` directory-identity set: a
/// directory already walked through an aliased bind (for example `/usr/bin`
/// reached both via the `/usr` bind and via the `/bin` symlink) is skipped,
/// so every tree is audited once without double-reporting.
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
    visited: &mut BTreeSet<(u64, u64)>,
) -> Result<Vec<PathBuf>, SandboxError> {
    let mut found = Vec::new();
    let mut stack: Vec<PathBuf> = vec![root.to_path_buf()];
    while let Some(current) = stack.pop() {
        if !audit_directory_identity(&current, visited)? {
            continue;
        }

        let entries = match std::fs::read_dir(&current) {
            Ok(entries) => entries,
            Err(error) => {
                // `Ok(())` means the directory must be skipped (missing or
                // un-traversable /etc subtree); any other outcome is fatal.
                audit_read_dir_error(&current, &error, etc_subtree)?;
                continue;
            }
        };
        for entry in entries {
            audit_socket_entry(entry, &current, &mut found, &mut stack)?;
        }
    }
    Ok(found)
}

/// Dedup a walked directory by its kernel `(dev, ino)` identity. Returns
/// `false` when the path is missing, is not a directory, or was already walked
/// through an aliased bind (caller skips it).
fn audit_directory_identity(
    current: &Path,
    visited: &mut BTreeSet<(u64, u64)>,
) -> Result<bool, SandboxError> {
    match std::fs::symlink_metadata(current) {
        Ok(metadata) => {
            if !metadata.file_type().is_dir() {
                return Ok(false);
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if !visited.insert((metadata.dev(), metadata.ino())) {
                    return Ok(false);
                }
            }
            #[cfg(not(unix))]
            {
                let _ = metadata;
            }
            Ok(true)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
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
/// symlinks-to-sockets) and push real subdirectories onto the walk stack.
fn audit_socket_entry(
    entry: std::io::Result<std::fs::DirEntry>,
    current: &Path,
    found: &mut Vec<PathBuf>,
    stack: &mut Vec<PathBuf>,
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
        stack.push(path);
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

/// Wrap a native bwrap argv stream in `systemd-run --user --scope` when a
/// cgroup plan is active.
fn wrap_with_systemd(
    backend: &BwrapBackend,
    cgroup: Option<&crate::limits::CgroupV2Plan>,
    bwrap_args: Vec<OsString>,
) -> (PathBuf, Vec<OsString>) {
    if let Some(cg) = cgroup {
        let mut wrapped = vec![
            OsString::from("--user"),
            OsString::from("--scope"),
            OsString::from("--unit"),
            OsString::from(cg.scope_name.clone()),
        ];
        if let Some(slice) = &cg.slice {
            wrapped.push(OsString::from(format!("--slice={slice}")));
        }
        for (k, v) in &cg.properties {
            // Always use the long `--property=KEY=VAL` form; the short `-p=`
            // spelling is accepted by systemd-run but is inconsistent and
            // was the source of a contract assertion mismatch.
            wrapped.push(OsString::from(format!("--property={k}={v}")));
        }
        wrapped.push(OsString::from("--"));
        wrapped.push(backend.bwrap_program.as_os_str().to_owned());
        wrapped.extend(bwrap_args);
        (backend.systemd_run_program.clone(), wrapped)
    } else {
        (backend.bwrap_program.clone(), bwrap_args)
    }
}

#[cfg(all(test, unix))]
mod r4_bwrap_audit_tests {
    use std::collections::BTreeSet;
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
}
