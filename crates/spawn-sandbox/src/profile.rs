//! Sandbox profiles, mount specs, environment policies, and Spawn presets.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::backend::SandboxError;
use crate::isolation::{
    IsolationPolicy, LandlockPolicy, NetworkPolicy, SeccompProfile, SocketMaskPolicy,
    UserNamespacePolicy,
};
use crate::limits::ResourceLimits;

/// Workload category configured by a [`SandboxProfile`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SandboxKind {
    /// Interactive AI agent engine view (`agy`, `claude`, `codex`).
    Engine {
        /// Registered driver id.
        engine_id: String,
    },
    /// Gate build phase (`cargo build` / `vite build` of untrusted candidate).
    GateBuild,
    /// Gate black-box scenario execution.
    GateScenario,
    /// Deployment build sandbox (`scripts/sandbox.sh` replacement).
    DeployBuild,
}

/// One filesystem mount or masking entry inside the sandbox.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum MountSpec {
    /// Read-only bind mount (`--ro-bind src dst`).
    RoBind {
        /// Host path.
        src: PathBuf,
        /// Container path.
        dst: PathBuf,
    },
    /// Best-effort read-only bind mount (`--ro-bind-try src dst`).
    RoBindTry {
        /// Host path.
        src: PathBuf,
        /// Container path.
        dst: PathBuf,
    },
    /// Read-write bind mount (`--bind src dst`).
    RwBind {
        /// Host path.
        src: PathBuf,
        /// Container path.
        dst: PathBuf,
    },
    /// Ensure a directory exists inside the sandbox (`--dir dst`).
    Dir {
        /// Container directory path.
        dst: PathBuf,
    },
    /// Remount an existing sandbox mount read-only (`--remount-ro dst`).
    RemountRo {
        /// Container mount path to remount read-only.
        dst: PathBuf,
    },
    /// Empty private tmpfs (`--tmpfs dst`).
    Tmpfs {
        /// Container path.
        dst: PathBuf,
        /// Optional size cap in bytes (`--size`).
        size_bytes: Option<u64>,
    },
    /// Mask a host secret file with a private 0444 empty file (`--ro-bind empty_file dst`).
    MaskFile {
        /// Empty host regular file (never `/dev/null`).
        empty_file: PathBuf,
        /// Host secret file path to shadow.
        dst: PathBuf,
    },
    /// Private `/dev` (`--dev /dev`).
    Dev,
    /// Private `/proc` (`--proc /proc`).
    Proc,
    /// Symbolic link inside sandbox (`--symlink target link`).
    Symlink {
        /// Symlink target.
        target: String,
        /// Symlink destination inside sandbox.
        link: PathBuf,
    },
}

/// Environment whitelist and explicit overrides forwarded into the sandbox.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct EnvPolicy {
    /// Start from a cleared environment (`--clearenv`).
    pub clear_env: bool,
    /// Explicit key-value variables set inside the sandbox (`--setenv`).
    pub vars: BTreeMap<String, String>,
    /// Variables explicitly removed from the sandbox (`--unsetenv`).
    #[serde(default)]
    pub unset_vars: Vec<String>,
    /// Keys explicitly permitted even if they match the generic `*TOKEN*`
    /// pattern (for example a non-secret `BUILD_TRACE_TOKEN` used as a
    /// label). This override can NEVER bypass the mandatory secret rules
    /// (database URLs, provider API keys, `*_SECRET` / `*_SECRET_*` such as
    /// `AWS_SECRET_ACCESS_KEY`, `*_AUTH_TOKEN` such as
    /// `ANTHROPIC_AUTH_TOKEN`, `SPAWN_SERVE_TOKEN`, `*_PASSWORD`,
    /// `PGPASSWORD`); those are rejected before this set is consulted.
    pub explicit_safe_keys: BTreeSet<String>,
}

impl EnvPolicy {
    /// Validate that no secret or control-character-injected environment variable passes.
    ///
    /// Secret detection is two-tier:
    /// 1. Mandatory credential names ([`is_mandatory_secret_env`]) are always
    ///    rejected, regardless of [`EnvPolicy::explicit_safe_keys`].
    /// 2. Generic token-shaped names ([`is_generic_token_env`]) are rejected
    ///    unless the key is explicitly allow-listed.
    pub fn validate(&self) -> Result<(), SandboxError> {
        for key in &self.unset_vars {
            if key.is_empty() || key.contains('\0') || key.contains('=') {
                return Err(SandboxError::SecretEnvLeak { key: key.clone() });
            }
        }
        for (key, value) in &self.vars {
            if key.is_empty() || key.contains('\0') || key.contains('=') || value.contains('\0') {
                return Err(SandboxError::SecretEnvLeak { key: key.clone() });
            }
            // Mandatory rules run first and are un-bypassable: an explicit
            // safe-key entry must never smuggle a database URL or API key.
            if is_mandatory_secret_env(key) {
                return Err(SandboxError::SecretEnvLeak { key: key.clone() });
            }
            if is_generic_token_env(key) && !self.explicit_safe_keys.contains(key) {
                return Err(SandboxError::SecretEnvLeak { key: key.clone() });
            }
        }
        Ok(())
    }
}

/// Mandatory secret environment-name rules that no caller may override.
///
/// Covers database connection URLs (including the Spawn test database URL),
/// provider API keys, generic secret/password suffixes and infixes (so
/// `AWS_SECRET_ACCESS_KEY` matches `*_SECRET_*` as well as `MY_APP_SECRET`
/// matching `*_SECRET`), auth-token credential names (`ANTHROPIC_AUTH_TOKEN`
/// and every `*_AUTH_TOKEN`), the Spawn control-plane serve token, and
/// PostgreSQL's password variable. Matching is case-insensitive on the
/// upper-cased name. Because [`EnvPolicy::validate`] evaluates this tier
/// before the generic `*TOKEN*` / `explicit_safe_keys` tier, an entry in
/// [`EnvPolicy::explicit_safe_keys`] can never smuggle any of these through.
pub fn is_mandatory_secret_env(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    upper.contains("DATABASE_URL")
        || upper.ends_with("_API_KEY")
        // `*_SECRET` (e.g. `MY_APP_SECRET`) and `*_SECRET_*`
        // (e.g. `AWS_SECRET_ACCESS_KEY`, `SPAWN_VIEWER_SECRET_KEY`).
        || upper.contains("_SECRET")
        || upper.ends_with("_PASSWORD")
        || upper.contains("PGPASSWORD")
        // Credential-bearing auth tokens are mandatory even though they are
        // also generic `*TOKEN*` names: `ANTHROPIC_AUTH_TOKEN`,
        // `OPENAI_AUTH_TOKEN`, ...
        || upper.contains("AUTH_TOKEN")
        // The Spawn serve/control-plane token is a mandatory credential name.
        || upper == "SPAWN_SERVE_TOKEN"
}

/// Generic token-shaped names that are denied by default but may be explicitly
/// allow-listed when the value is known to be non-secret (for example a
/// `GITHUB_TOKEN` used only as a feature flag or a public identifier).
pub fn is_generic_token_env(key: &str) -> bool {
    key.to_ascii_uppercase().contains("TOKEN")
}

/// Complete declarative sandbox profile compiled by any [`SandboxBackend`](crate::SandboxBackend).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxProfile {
    /// Workload category.
    pub kind: SandboxKind,
    /// Scope/profile label.
    pub name: String,
    /// Working directory inside the sandbox (`--chdir`).
    ///
    /// `None` means the backend must not emit `--chdir` at all (the bwrap
    /// default `/` is then used); this is required for the host health probe,
    /// whose pre-refactor argv never changed directory.
    pub workdir: Option<PathBuf>,
    /// Ordered mount and masking specifications.
    pub mounts: Vec<MountSpec>,
    /// Environment policy.
    pub env: EnvPolicy,
    /// Isolation policy.
    pub isolation: IsolationPolicy,
    /// Resource limits.
    pub limits: ResourceLimits,
    /// Executable + arguments run inside the sandbox.
    pub command: Vec<String>,
}

impl SandboxProfile {
    /// Build a gate build profile (`scripts/rsi/gate.sh` & `scripts/sandbox.sh` unified).
    ///
    /// `host_home` is the operator's real `$HOME`. A private tmpfs is mounted
    /// over the lexically normalized home BEFORE any toolchain bind, so
    /// absolute-path reads of the real home (credentials, shell history,
    /// cloud/CLI config) cannot reach the candidate build. Only paths
    /// explicitly listed in `approved_toolchain_paths`, plus the pinned
    /// `rustup_home_ro` and `cargo_registry_ro` toolchain inputs, are
    /// restored as read-only binds AFTER the shield; every restored path is
    /// validated as an absolute lexical path that does not cross a known
    /// secret-store component.
    ///
    /// The preset only requests isolation flags the [`crate::bwrap::BwrapBackend`]
    /// actually compiles into argv (PID namespace, parent-death signal, user
    /// map, loopback net). Landlock, seccomp, host-socket masking, and
    /// non-dumpability are NOT silently claimed here: requesting them makes
    /// `BwrapBackend::plan` fail closed with
    /// [`SandboxError::UnsupportedOnHost`] until a backend enforces them.
    ///
    /// # Errors
    ///
    /// Returns [`SandboxError::InvalidPath`] when `host_home` or any approved
    /// toolchain path is not an absolute lexical path, is `/`, contains `..`,
    /// or names a known secret store/file.
    pub fn gate_build(
        tree_rw: &Path,
        host_home: &Path,
        approved_toolchain_paths: &[PathBuf],
        cargo_registry_ro: &Path,
        rustup_home_ro: &Path,
        command: Vec<String>,
    ) -> Result<Self, SandboxError> {
        let home = validate_host_home(host_home)?;
        let tree = validate_workspace_path(tree_rw, &home)?;
        let mut approved = Vec::with_capacity(approved_toolchain_paths.len());
        for path in approved_toolchain_paths {
            approved.push(validate_approved_toolchain_path(path, &home)?);
        }
        let rustup_home = validate_approved_toolchain_path(rustup_home_ro, &home)?;
        let cargo_registry = validate_approved_toolchain_path(cargo_registry_ro, &home)?;

        let mut vars = BTreeMap::new();
        // The sandbox HOME is a fresh private directory, never the shielded
        // host home; toolchain variables point at the approved read-only binds.
        vars.insert("HOME".to_string(), "/tmp/spawn-home".to_string());
        vars.insert("TMPDIR".to_string(), "/tmp".to_string());
        vars.insert("CARGO_HOME".to_string(), "/tmp/cargo-home".to_string());
        vars.insert("CARGO_NET_OFFLINE".to_string(), "true".to_string());
        vars.insert("RUSTUP_HOME".to_string(), rustup_home.display().to_string());
        vars.insert("LANG".to_string(), "C.UTF-8".to_string());

        let mut mounts = vec![
            MountSpec::RoBind {
                src: PathBuf::from("/"),
                dst: PathBuf::from("/"),
            },
            MountSpec::Dev,
            MountSpec::Proc,
            // Private tmpfs shields over every host runtime directory that
            // can carry pathname Unix sockets or stray temp files. All four
            // are emitted BEFORE the workspace, approved-toolchain, and
            // pg-socket binds; a later bind of a subdirectory (for example a
            // workspace under `/tmp` or the one PG socket file) stacks on the
            // empty shield and re-exposes only that path. `/var/run` is a
            // symlink to `/run` on typical Linux hosts and is shielded by
            // name as well.
            MountSpec::Tmpfs {
                dst: PathBuf::from("/tmp"),
                size_bytes: None,
            },
            MountSpec::Tmpfs {
                dst: PathBuf::from("/var/tmp"),
                size_bytes: None,
            },
            MountSpec::Tmpfs {
                dst: PathBuf::from("/run"),
                size_bytes: None,
            },
            MountSpec::Tmpfs {
                dst: PathBuf::from("/var/run"),
                size_bytes: None,
            },
            // Shield the real host home first; every home-restoring bind
            // below is stacked on top of this private tmpfs.
            MountSpec::Tmpfs {
                dst: home.clone(),
                size_bytes: None,
            },
        ];
        for path in &approved {
            mounts.push(MountSpec::RoBind {
                src: path.clone(),
                dst: path.clone(),
            });
        }
        mounts.push(MountSpec::RoBind {
            src: rustup_home.clone(),
            dst: rustup_home,
        });
        mounts.push(MountSpec::RoBind {
            src: cargo_registry,
            dst: PathBuf::from("/tmp/cargo-home/registry"),
        });
        mounts.push(MountSpec::RwBind {
            src: tree.clone(),
            dst: tree.clone(),
        });

        Ok(Self {
            kind: SandboxKind::GateBuild,
            name: "spawn-gate-build".to_string(),
            workdir: Some(tree),
            mounts,
            env: EnvPolicy {
                clear_env: true,
                vars,
                unset_vars: Vec::new(),
                explicit_safe_keys: BTreeSet::new(),
            },
            isolation: enforced_bwrap_isolation(NetworkPolicy::LoopbackOnly),
            limits: ResourceLimits::default(),
            command,
        })
    }

    /// Build a gate black-box scenario profile, optionally exposing only the
    /// test database Unix socket and delegating a cgroup subtree (objective 029).
    ///
    /// As with [`SandboxProfile::gate_build`], `host_home` is shielded by a
    /// private tmpfs before any explicitly approved toolchain read-only bind.
    /// The PostgreSQL socket (when provided) is bound afterwards as the sole
    /// host socket reachable from the scenario.
    ///
    /// # Errors
    ///
    /// Returns [`SandboxError::InvalidPath`] for an invalid `host_home`,
    /// approved path, workspace, or PG socket path.
    pub fn gate_scenario(
        tree_rw: &Path,
        host_home: &Path,
        approved_toolchain_paths: &[PathBuf],
        pg_socket: Option<&Path>,
        delegate_cgroup_subtree: Option<String>,
        command: Vec<String>,
    ) -> Result<Self, SandboxError> {
        let home = validate_host_home(host_home)?;
        let tree = validate_workspace_path(tree_rw, &home)?;
        let approved: Vec<PathBuf> = approved_toolchain_paths
            .iter()
            .map(|path| validate_approved_toolchain_path(path, &home))
            .collect::<Result<Vec<_>, _>>()?;
        let pg_socket = pg_socket.map(validate_pg_socket_path).transpose()?;

        let mut mounts = vec![
            MountSpec::RoBind {
                src: PathBuf::from("/"),
                dst: PathBuf::from("/"),
            },
            MountSpec::Dev,
            MountSpec::Proc,
            // Runtime-directory shields (see `gate_build`): hide every host
            // pathname Unix socket under `/tmp`, `/var/tmp`, `/run`, and
            // `/var/run` before any workspace/toolchain/PG bind restores a
            // single sub-path.
            MountSpec::Tmpfs {
                dst: PathBuf::from("/tmp"),
                size_bytes: None,
            },
            MountSpec::Tmpfs {
                dst: PathBuf::from("/var/tmp"),
                size_bytes: None,
            },
            MountSpec::Tmpfs {
                dst: PathBuf::from("/run"),
                size_bytes: None,
            },
            MountSpec::Tmpfs {
                dst: PathBuf::from("/var/run"),
                size_bytes: None,
            },
            // Shield the real host home before any approved home restore.
            MountSpec::Tmpfs {
                dst: home,
                size_bytes: None,
            },
        ];
        for normalized in &approved {
            mounts.push(MountSpec::RoBind {
                src: normalized.clone(),
                dst: normalized.clone(),
            });
        }
        mounts.push(MountSpec::RwBind {
            src: tree.clone(),
            dst: tree.clone(),
        });
        if let Some(sock) = &pg_socket {
            mounts.push(MountSpec::RoBind {
                src: sock.clone(),
                dst: sock.clone(),
            });
        }

        let mut vars = BTreeMap::new();
        vars.insert("HOME".to_string(), "/tmp/spawn-home".to_string());
        vars.insert("TMPDIR".to_string(), "/tmp".to_string());
        vars.insert("LC_ALL".to_string(), "C".to_string());

        Ok(Self {
            kind: SandboxKind::GateScenario,
            name: "spawn-gate-scenario".to_string(),
            workdir: Some(tree),
            mounts,
            env: EnvPolicy {
                clear_env: true,
                vars,
                unset_vars: Vec::new(),
                explicit_safe_keys: BTreeSet::new(),
            },
            isolation: enforced_bwrap_isolation(NetworkPolicy::LoopbackOnly),
            limits: ResourceLimits {
                delegate_cgroup_subtree,
                ..ResourceLimits::default()
            },
            command,
        })
    }

    /// Build a live agent engine view profile (`engine_view` replacement / unification).
    pub fn engine_view(
        engine_id: impl Into<String>,
        workspace_rw: &Path,
        masked_dirs: &[PathBuf],
        masked_files: &[(PathBuf, PathBuf)],
        command: Vec<String>,
    ) -> Self {
        let mut mounts = vec![
            MountSpec::RoBind {
                src: PathBuf::from("/"),
                dst: PathBuf::from("/"),
            },
            MountSpec::Dev,
            MountSpec::Proc,
        ];
        for dir in masked_dirs {
            mounts.push(MountSpec::Tmpfs {
                dst: dir.clone(),
                size_bytes: None,
            });
        }
        for (empty_file, secret_file) in masked_files {
            mounts.push(MountSpec::MaskFile {
                empty_file: empty_file.clone(),
                dst: secret_file.clone(),
            });
        }
        mounts.push(MountSpec::RwBind {
            src: workspace_rw.to_path_buf(),
            dst: workspace_rw.to_path_buf(),
        });

        let mut vars = BTreeMap::new();
        vars.insert("TMPDIR".to_string(), "/tmp".to_string());
        vars.insert("TERM".to_string(), "xterm-256color".to_string());

        Self {
            kind: SandboxKind::Engine {
                engine_id: engine_id.into(),
            },
            name: "spawn-engine-view".to_string(),
            workdir: Some(workspace_rw.to_path_buf()),
            mounts,
            env: EnvPolicy {
                clear_env: true,
                vars,
                unset_vars: Vec::new(),
                explicit_safe_keys: BTreeSet::new(),
            },
            // The engine view's native planner (spawn-host `BwrapView`) emits
            // the actual mask/bind stream; this unified profile is planned by
            // `BwrapBackend` for tests and alternative backends, so only
            // argv-enforceable flags are requested here. Strict controls are
            // exercised through explicit profiles in regression tests and make
            // the backend fail closed when requested.
            isolation: enforced_bwrap_isolation(NetworkPolicy::Inherited),
            limits: ResourceLimits::default(),
            command,
        }
    }

    /// Build the minimal `/bin/true` probe profile used by `BwrapView::check`
    /// health checks.
    ///
    /// The probe carries **no working directory** (`workdir == None`) so the
    /// planner emits no `--chdir`; the restored native probe argv matches the
    /// pre-refactor host probe exactly (root bind, `/dev`, `/proc`, PID
    /// namespace flags, `/tmp` tmpfs, and a writable probe directory bind).
    pub fn probe_profile(probe_dir_rw: &Path) -> Self {
        Self {
            kind: SandboxKind::DeployBuild,
            name: "spawn-bwrap-probe".to_string(),
            workdir: None,
            mounts: vec![
                MountSpec::RoBind {
                    src: PathBuf::from("/"),
                    dst: PathBuf::from("/"),
                },
                MountSpec::Dev,
                MountSpec::Proc,
                MountSpec::Tmpfs {
                    dst: PathBuf::from("/tmp"),
                    size_bytes: None,
                },
                MountSpec::RwBind {
                    src: probe_dir_rw.to_path_buf(),
                    dst: probe_dir_rw.to_path_buf(),
                },
            ],
            env: EnvPolicy::default(),
            isolation: IsolationPolicy {
                unshare_pid: true,
                die_with_parent: true,
                userns: UserNamespacePolicy::Disabled,
                network: NetworkPolicy::Inherited,
                seccomp: SeccompProfile::Disabled,
                socket_mask: SocketMaskPolicy::default(),
                landlock: LandlockPolicy::default(),
                undumpable: false,
            },
            limits: ResourceLimits::default(),
            command: vec!["/bin/true".to_string()],
        }
    }
}

/// Isolation policy containing exactly the controls the current
/// [`crate::bwrap::BwrapBackend`] compiles into bwrap argv: PID namespace,
/// parent-death signal, and the chosen network namespace mode. Landlock,
/// seccomp, host-socket masking, and non-dumpability are left off because
/// the planner does not emit enforcement for them; requesting them on a
/// profile passed to `BwrapBackend::plan` is rejected fail-closed.
fn enforced_bwrap_isolation(network: NetworkPolicy) -> IsolationPolicy {
    IsolationPolicy {
        unshare_pid: true,
        die_with_parent: true,
        userns: UserNamespacePolicy::UnprivilegedMap {
            inside_uid: 1000,
            inside_gid: 1000,
        },
        network,
        seccomp: SeccompProfile::Disabled,
        socket_mask: SocketMaskPolicy::default(),
        landlock: LandlockPolicy::default(),
        undumpable: false,
    }
}

/// Lexically normalize an absolute sandbox path without touching the filesystem.
///
/// The normalization is purely lexical and shared by every mount destination
/// and working-directory check so that spellings such as `//`, `/./`,
/// `/foo//bar`, and trailing slashes cannot smuggle a path past a comparison
/// against `/`. It rejects empty/NUL-containing paths, relative paths, and any
/// `..` component (lexical `..` would otherwise escape the intended root).
///
/// Returns the normalized absolute [`PathBuf`] (for `/` the result is `/`).
pub fn normalize_abs_path(path: &Path) -> Result<PathBuf, SandboxError> {
    let raw = path.as_os_str().as_encoded_bytes();
    if raw.is_empty() {
        return Err(SandboxError::InvalidPath {
            path: String::new(),
            reason: "path is empty".to_string(),
        });
    }
    if raw.contains(&0) {
        return Err(SandboxError::InvalidPath {
            path: path.to_string_lossy().into_owned(),
            reason: "path contains a NUL byte".to_string(),
        });
    }
    if !path.is_absolute() {
        return Err(SandboxError::InvalidPath {
            path: path.to_string_lossy().into_owned(),
            reason: "sandbox path must be absolute".to_string(),
        });
    }
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::RootDir => normalized.push(Path::new("/")),
            std::path::Component::CurDir => {
                // Collapse `.` components.
            }
            std::path::Component::ParentDir => {
                return Err(SandboxError::InvalidPath {
                    path: path.to_string_lossy().into_owned(),
                    reason: "sandbox path must not contain '..' components".to_string(),
                });
            }
            std::path::Component::Normal(part) => normalized.push(Path::new(part)),
            std::path::Component::Prefix(_) => {
                // Unix targets have no prefixes; on non-Unix the absolute
                // check above already accepted a Windows prefix, which this
                // crate does not support for sandbox paths.
                return Err(SandboxError::InvalidPath {
                    path: path.to_string_lossy().into_owned(),
                    reason: "unsupported path prefix".to_string(),
                });
            }
        }
    }
    if normalized.as_os_str().is_empty() {
        normalized.push(Path::new("/"));
    }
    Ok(normalized)
}

/// Path components that denote credential stores/directories which must never
/// be restored through a home-shield exception. Matching is component-wise and
/// case-sensitive (the conventional on-disk names are lower-case).
const SECRET_STORE_COMPONENTS: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".gpg",
    ".aws",
    ".kube",
    ".docker",
    ".password-store",
    ".1password",
    ".claude",
    ".codex",
    "keyrings",
    "gnupg",
];

/// Entry names that denote secret material even when the parent is a generic
/// location (for example `~/.cargo/credentials.toml`, `~/.claude.json`, or a
/// workspace directory that happens to contain `.pgpass`).
///
/// These are matched against EVERY path component, so a credential leaf nested
/// under a toolchain root (`.cargo/credentials`, `.cargo/credentials.toml`)
/// is caught without blanket-denying the non-secret `.cargo/registry` cache
/// that the gate build explicitly restores.
const SECRET_ENTRY_NAMES: &[&str] = &[
    ".claude.json",
    ".git-credentials",
    ".pgpass",
    ".netrc",
    "netrc",
    ".npmrc",
    ".pypirc",
    "credentials",
    "credentials.toml",
    "auth.json",
    "id_rsa",
    "id_ed25519",
    "id_ecdsa",
    ".env",
    "spawn.env",
];

/// Whole runtime directories that may carry pathname Unix sockets. A
/// `pg_socket` value must name the socket FILE inside one of these, never the
/// directory itself.
const RUNTIME_SOCKET_ROOTS: &[&str] = &["/run", "/var/run", "/tmp", "/var/tmp"];

/// Build an [`SandboxError::InvalidPath`] with a rendered (lossy) path; error
/// strings are the one place a String API is required.
fn invalid_path(path: &Path, reason: impl std::fmt::Display) -> SandboxError {
    SandboxError::InvalidPath {
        path: path.to_string_lossy().into_owned(),
        reason: reason.to_string(),
    }
}

/// Return the denied credential entry name found as any normal path component.
fn secret_entry_hit(path: &Path) -> Option<&'static str> {
    for component in path.components() {
        let std::path::Component::Normal(name) = component else {
            continue;
        };
        let name = name.to_string_lossy();
        if let Some(denied) = SECRET_STORE_COMPONENTS
            .iter()
            .chain(SECRET_ENTRY_NAMES.iter())
            .find(|denied| name.as_ref() == **denied)
        {
            return Some(*denied);
        }
    }
    None
}

/// `candidate` is the shield root itself or an ancestor of `host_home`
/// (component-wise lexical check: for `host_home = /home/u`, candidates
/// `/home/u`, `/home`, and `/` all match).
fn is_home_or_ancestor(candidate: &Path, host_home: &Path) -> bool {
    candidate == host_home || host_home.starts_with(candidate)
}

/// Canonicalize the longest existing prefix of `path` and re-append the
/// non-existent tail components lexically.
///
/// This resolves symlinked parents even when the final leaf is missing (for
/// example a workspace path beneath a symlink that aliases the host home, or
/// a synthetic `/home/owner/.cargo/registry` where `/home/owner` does not
/// exist). Returns `None` only when no absolute prefix can be resolved.
fn canonicalize_lenient(path: &Path) -> Option<PathBuf> {
    let mut existing = path.to_path_buf();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    loop {
        match std::fs::canonicalize(&existing) {
            Ok(canonical) => {
                let mut resolved = canonical;
                for part in tail.into_iter().rev() {
                    resolved.push(part);
                }
                return Some(resolved);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let name = existing.file_name()?;
                tail.push(name.to_owned());
                existing = existing.parent()?.to_path_buf();
            }
            Err(_) => return None,
        }
    }
}

/// Audit the immediate entries of an existing directory for known credential
/// store/file names. Returns the offending entry path when one is found.
fn scan_directory_for_secret_entries(dir: &Path) -> Result<Option<PathBuf>, SandboxError> {
    let entries = std::fs::read_dir(dir).map_err(|error| {
        invalid_path(
            dir,
            format!("cannot read host directory to audit credential entries: {error}"),
        )
    })?;
    for entry in entries {
        let entry = entry.map_err(|error| {
            invalid_path(
                dir,
                format!("cannot read a directory entry while auditing credentials: {error}"),
            )
        })?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let is_secret = SECRET_STORE_COMPONENTS
            .iter()
            .any(|denied| name.as_ref() == *denied)
            || SECRET_ENTRY_NAMES
                .iter()
                .any(|denied| name.as_ref() == *denied);
        if is_secret {
            return Ok(Some(entry.path()));
        }
    }
    Ok(None)
}

/// Shared fail-closed validation for every host path that is bind-mounted
/// after the home shield: the gate workspace and each explicitly approved
/// toolchain/SDK path.
///
/// Four layers are applied:
/// 1. Lexical normalization (absolute, no `..`/NUL) plus rejection of the
///    host home itself and any lexical ancestor of it (`/`, `/home`, ...).
/// 2. Lexical denial of every known credential-store component/file name
///    (works for synthetic paths that do not exist on disk).
/// 3. Real-path resolution via [`canonicalize_lenient`]: reject symlink aliases
///    whose canonical target equals the canonical host home, is an ancestor of
///    it, or traverses a denied credential entry.
/// 4. For an existing directory, scan its immediate entries for credential
///    stores/files that would be exposed by the bind.
///
/// `role` is the caller-facing noun used in error messages.
fn validate_host_mapped_path(
    path: &Path,
    host_home: &Path,
    role: &str,
) -> Result<PathBuf, SandboxError> {
    let normalized = normalize_abs_path(path)?;
    let home = normalize_abs_path(host_home)?;

    if is_home_or_ancestor(&normalized, &home) {
        return Err(invalid_path(
            &normalized,
            format!(
                "{role} must not be the host home itself or an ancestor of it \
                 (such as `/` or `/home`): mounting it would expose the whole \
                 home credential store through the sandbox"
            ),
        ));
    }
    if let Some(denied) = secret_entry_hit(&normalized) {
        return Err(invalid_path(
            &normalized,
            format!("{role} crosses denied credential entry '{denied}'"),
        ));
    }

    let home_resolved = canonicalize_lenient(&home).unwrap_or_else(|| home.clone());
    if let Some(candidate_resolved) = canonicalize_lenient(&normalized) {
        if candidate_resolved == home_resolved || home_resolved.starts_with(&candidate_resolved) {
            return Err(invalid_path(
                &normalized,
                format!(
                    "{role} resolves to the host home or an ancestor of it \
                     (symlink alias or bind mount?); canonical candidate `{}` \
                     vs canonical host home `{}`",
                    candidate_resolved.display(),
                    home_resolved.display()
                ),
            ));
        }
        if let Some(denied) = secret_entry_hit(&candidate_resolved) {
            return Err(invalid_path(
                &normalized,
                format!(
                    "{role} resolves through denied credential entry '{denied}' \
                     (canonical path `{}`)",
                    candidate_resolved.display()
                ),
            ));
        }
        if std::fs::metadata(&candidate_resolved).is_ok_and(|metadata| metadata.is_dir())
            && let Some(secret_entry) = scan_directory_for_secret_entries(&candidate_resolved)?
        {
            return Err(invalid_path(
                &normalized,
                format!(
                    "{role} directory directly contains a protected credential \
                     entry `{}`; move the credential store out of the mounted \
                     tree or choose a different {role} root",
                    secret_entry.display()
                ),
            ));
        }
    }
    Ok(normalized)
}

/// Validate the gate workspace (the read-write candidate tree) before it is
/// bind-mounted after the home and runtime shields.
///
/// See the private `validate_host_mapped_path` helper for the full
/// lexical/real-path/entry checks.
pub fn validate_workspace_path(
    workspace: &Path,
    host_home: &Path,
) -> Result<PathBuf, SandboxError> {
    validate_host_mapped_path(workspace, host_home, "workspace")
}

/// Validate an explicit toolchain/SDK path approved for a read-only bind
/// through the `host_home` tmpfs shield.
///
/// The path must be absolute and lexically normalized, must not be the shield
/// root itself or an ancestor of it, must not lexically or canonically point
/// at a known credential store/secret file (including symlink aliases), and
/// an existing directory must not directly contain credential entries.
/// Approval is explicit per path; nothing under the real home is restored
/// implicitly.
pub fn validate_approved_toolchain_path(
    path: &Path,
    host_home: &Path,
) -> Result<PathBuf, SandboxError> {
    validate_host_mapped_path(path, host_home, "approved toolchain path")
}

/// Validate the optional PostgreSQL Unix-domain socket path exposed after the
/// `/run`, `/var/run`, `/tmp`, and `/var/tmp` tmpfs shields.
///
/// The path must be absolute and normalized. Naming a whole runtime root
/// (`/run`, `/var/run`, `/tmp`, `/var/tmp`, including canonical symlink
/// spellings such as `/var/run -> /run`) is rejected: the shields hide those
/// directories and only the single socket file may be re-exposed. When the
/// path exists, `symlink_metadata` must identify a real Unix socket
/// (`FileTypeExt::is_socket`); symlinks, regular files, directories, and
/// FIFOs fail closed. A synthetic path that does not exist yet is accepted at
/// abstract plan time (the launcher fails when the bind source is missing).
pub fn validate_pg_socket_path(pg_socket: &Path) -> Result<PathBuf, SandboxError> {
    let normalized = normalize_abs_path(pg_socket)?;
    for root in RUNTIME_SOCKET_ROOTS {
        let root_path = normalize_abs_path(Path::new(root))?;
        if normalized == root_path {
            return Err(invalid_path(
                &normalized,
                format!(
                    "pg_socket must name the PostgreSQL socket file, not the whole runtime directory `{root}`"
                ),
            ));
        }
    }
    if let Some(resolved) = canonicalize_lenient(&normalized) {
        for root in RUNTIME_SOCKET_ROOTS {
            if let Ok(root_canonical) = std::fs::canonicalize(Path::new(root))
                && resolved == root_canonical
            {
                return Err(invalid_path(
                    &normalized,
                    format!("pg_socket resolves to the whole runtime directory `{root}`"),
                ));
            }
        }
    }
    match std::fs::symlink_metadata(&normalized) {
        Ok(metadata) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::FileTypeExt;
                if !metadata.file_type().is_socket() {
                    return Err(invalid_path(
                        &normalized,
                        "pg_socket exists but is not a Unix domain socket (symlinks, \
                         regular files, directories and FIFOs are rejected)"
                            .to_string(),
                    ));
                }
            }
            #[cfg(not(unix))]
            {
                let _ = metadata;
                return Err(invalid_path(
                    &normalized,
                    "pg_socket validation of Unix domain sockets is only supported on Unix hosts"
                        .to_string(),
                ));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // Abstract plan construction with a socket path that does not
            // exist yet; the real launch binds it once PostgreSQL creates it.
        }
        Err(error) => {
            return Err(invalid_path(
                &normalized,
                format!("pg_socket cannot be stat'd with symlink_metadata: {error}"),
            ));
        }
    }
    Ok(normalized)
}

/// Validate the explicit host home that is shielded with a private tmpfs.
///
/// The home must be an absolute, lexically normalized path other than `/`
/// (shielding `/` would hide the entire host root from the sandbox).
pub fn validate_host_home(host_home: &Path) -> Result<PathBuf, SandboxError> {
    let normalized = normalize_abs_path(host_home)?;
    if normalized.as_os_str() == "/" {
        return Err(SandboxError::InvalidPath {
            path: "/".to_string(),
            reason: "host_home must not be the filesystem root".to_string(),
        });
    }
    Ok(normalized)
}
