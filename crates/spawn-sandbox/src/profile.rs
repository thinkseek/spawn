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
    /// pattern (for example a non-secret `GITHUB_TOKEN` used as a label).
    /// This override can NEVER bypass the mandatory secret rules
    /// (database URLs, provider API keys, `*_SECRET`, `*_PASSWORD`,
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
/// provider API keys, generic secret/password suffixes, and PostgreSQL's
/// password variable. Matching is case-insensitive on the upper-cased name.
pub fn is_mandatory_secret_env(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    upper.contains("DATABASE_URL")
        || upper.ends_with("_API_KEY")
        || upper.ends_with("_SECRET")
        || upper.ends_with("_PASSWORD")
        || upper.contains("PGPASSWORD")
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
        let tree = normalize_abs_path(tree_rw)?;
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
        let tree = normalize_abs_path(tree_rw)?;
        for path in approved_toolchain_paths {
            validate_approved_toolchain_path(path, &home)?;
        }
        let pg_socket = pg_socket.map(normalize_abs_path).transpose()?;

        let mut mounts = vec![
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
            MountSpec::Tmpfs {
                dst: PathBuf::from("/run"),
                size_bytes: None,
            },
            // Shield the real host home before any approved home restore.
            MountSpec::Tmpfs {
                dst: home,
                size_bytes: None,
            },
        ];
        for path in approved_toolchain_paths {
            let normalized = normalize_abs_path(path)?;
            mounts.push(MountSpec::RoBind {
                src: normalized.clone(),
                dst: normalized,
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

/// Path components that denote credential/secret stores which must never be
/// restored through the home-shield exception.
const SECRET_PATH_COMPONENTS: &[&str] = &[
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

/// File names that denote secret material even when the parent directory is a
/// generic toolchain location.
const SECRET_PATH_FILE_NAMES: &[&str] = &[
    "credentials",
    "credentials.toml",
    "auth.json",
    "id_rsa",
    "id_ed25519",
    "id_ecdsa",
    ".env",
    "netrc",
];

/// Validate an explicit toolchain/SDK path approved for a read-only bind
/// through the `host_home` tmpfs shield.
///
/// The path must be absolute and lexically normalized, must not be the shield
/// root itself (`host_home`), and must not point at a known credential store
/// or secret file. Approval is explicit per path; nothing under the real home
/// is restored implicitly.
pub fn validate_approved_toolchain_path(
    path: &Path,
    host_home: &Path,
) -> Result<PathBuf, SandboxError> {
    let normalized = normalize_abs_path(path)?;
    let home = normalize_abs_path(host_home)?;
    if normalized == home {
        return Err(SandboxError::InvalidPath {
            path: normalized.to_string_lossy().into_owned(),
            reason: "the host home shield root itself cannot be approved as a toolchain path"
                .to_string(),
        });
    }
    for component in normalized.components() {
        if let std::path::Component::Normal(part) = component {
            let name = part.to_string_lossy();
            if SECRET_PATH_COMPONENTS.contains(&name.as_ref()) {
                return Err(SandboxError::InvalidPath {
                    path: normalized.to_string_lossy().into_owned(),
                    reason: format!(
                        "approved toolchain path crosses secret-store component '{name}'"
                    ),
                });
            }
        }
    }
    if let Some(file_name) = normalized.file_name()
        && let Some(name) = file_name.to_str()
        && SECRET_PATH_FILE_NAMES.contains(&name)
    {
        return Err(SandboxError::InvalidPath {
            path: normalized.to_string_lossy().into_owned(),
            reason: format!("approved toolchain path names a secret file '{name}'"),
        });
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
