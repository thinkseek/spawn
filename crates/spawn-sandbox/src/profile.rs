//! Sandbox profiles, mount specs, environment policies, and Spawn presets.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::backend::SandboxError;
use crate::isolation::{
    IsolationPolicy, NetworkPolicy, SeccompProfile, SocketMaskPolicy, UserNamespacePolicy,
};
use crate::limits::ResourceLimits;

/// Workload category configured by a [`SandboxProfile`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SandboxKind {
    /// Interactive AI agent engine view (`agy`, `claude`, `codex`, `gemini`).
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
    /// Keys explicitly permitted even if they match generic `*TOKEN*` patterns
    /// (never applies to database URLs or provider API keys).
    pub explicit_safe_keys: BTreeSet<String>,
}

impl EnvPolicy {
    /// Validate that no secret or control-character-injected environment variable passes.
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
            if is_forbidden_env_name(key) && !self.explicit_safe_keys.contains(key) {
                return Err(SandboxError::SecretEnvLeak { key: key.clone() });
            }
        }
        Ok(())
    }
}

fn is_forbidden_env_name(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    upper.contains("DATABASE_URL")
        || upper.ends_with("_API_KEY")
        || upper.ends_with("_SECRET")
        || upper == "SPAWN_SERVE_TOKEN"
        || upper == "SPAWN_VIEWER_SECRET"
        || upper.contains("PGPASSWORD")
}

/// Complete declarative sandbox profile compiled by any [`SandboxBackend`](crate::SandboxBackend).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxProfile {
    /// Workload category.
    pub kind: SandboxKind,
    /// Scope/profile label.
    pub name: String,
    /// Working directory inside the sandbox (`--chdir`).
    pub workdir: PathBuf,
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
    /// Build a strict gate build profile (`scripts/rsi/gate.sh` & `scripts/sandbox.sh` unified).
    pub fn gate_build(
        tree_rw: &Path,
        cargo_registry_ro: &Path,
        rustup_home_ro: &Path,
        command: Vec<String>,
    ) -> Self {
        let mut vars = BTreeMap::new();
        vars.insert("HOME".to_string(), "/tmp/spawn-home".to_string());
        vars.insert("TMPDIR".to_string(), "/tmp".to_string());
        vars.insert("CARGO_HOME".to_string(), "/tmp/cargo-home".to_string());
        vars.insert("CARGO_NET_OFFLINE".to_string(), "true".to_string());
        vars.insert(
            "RUSTUP_HOME".to_string(),
            rustup_home_ro.display().to_string(),
        );
        vars.insert("LANG".to_string(), "C.UTF-8".to_string());

        Self {
            kind: SandboxKind::GateBuild,
            name: "spawn-gate-build".to_string(),
            workdir: tree_rw.to_path_buf(),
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
                MountSpec::Tmpfs {
                    dst: PathBuf::from("/var/tmp"),
                    size_bytes: None,
                },
                MountSpec::Tmpfs {
                    dst: PathBuf::from("/run"),
                    size_bytes: None,
                },
                MountSpec::RoBind {
                    src: rustup_home_ro.to_path_buf(),
                    dst: rustup_home_ro.to_path_buf(),
                },
                MountSpec::RoBind {
                    src: cargo_registry_ro.to_path_buf(),
                    dst: PathBuf::from("/tmp/cargo-home/registry"),
                },
                MountSpec::RwBind {
                    src: tree_rw.to_path_buf(),
                    dst: tree_rw.to_path_buf(),
                },
            ],
            env: EnvPolicy {
                clear_env: true,
                vars,
                unset_vars: Vec::new(),
                explicit_safe_keys: BTreeSet::new(),
            },
            isolation: IsolationPolicy {
                unshare_pid: true,
                die_with_parent: true,
                userns: UserNamespacePolicy::UnprivilegedMap {
                    inside_uid: 1000,
                    inside_gid: 1000,
                },
                network: NetworkPolicy::LoopbackOnly,
                seccomp: SeccompProfile::DefaultBuild,
                socket_mask: SocketMaskPolicy {
                    mask_host_sockets: true,
                    allow_sockets: Vec::new(),
                },
                ..IsolationPolicy::default()
            },
            limits: ResourceLimits::default(),
            command,
        }
    }

    /// Build a gate black-box scenario profile, optionally exposing only the
    /// test database Unix socket and delegating a cgroup subtree (objective 029).
    pub fn gate_scenario(
        tree_rw: &Path,
        pg_socket: Option<&Path>,
        delegate_cgroup_subtree: Option<String>,
        command: Vec<String>,
    ) -> Self {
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
            MountSpec::RwBind {
                src: tree_rw.to_path_buf(),
                dst: tree_rw.to_path_buf(),
            },
        ];
        let mut allow_sockets = Vec::new();
        if let Some(sock) = pg_socket {
            mounts.push(MountSpec::RoBind {
                src: sock.to_path_buf(),
                dst: sock.to_path_buf(),
            });
            allow_sockets.push(sock.to_path_buf());
        }

        let mut vars = BTreeMap::new();
        vars.insert("HOME".to_string(), "/tmp/spawn-home".to_string());
        vars.insert("TMPDIR".to_string(), "/tmp".to_string());
        vars.insert("LC_ALL".to_string(), "C".to_string());

        Self {
            kind: SandboxKind::GateScenario,
            name: "spawn-gate-scenario".to_string(),
            workdir: tree_rw.to_path_buf(),
            mounts,
            env: EnvPolicy {
                clear_env: true,
                vars,
                unset_vars: Vec::new(),
                explicit_safe_keys: BTreeSet::new(),
            },
            isolation: IsolationPolicy {
                unshare_pid: true,
                die_with_parent: true,
                userns: UserNamespacePolicy::UnprivilegedMap {
                    inside_uid: 1000,
                    inside_gid: 1000,
                },
                network: NetworkPolicy::LoopbackOnly,
                seccomp: SeccompProfile::StrictScenario,
                socket_mask: SocketMaskPolicy {
                    mask_host_sockets: true,
                    allow_sockets,
                },
                ..IsolationPolicy::default()
            },
            limits: ResourceLimits {
                delegate_cgroup_subtree,
                ..ResourceLimits::default()
            },
            command,
        }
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
            workdir: workspace_rw.to_path_buf(),
            mounts,
            env: EnvPolicy {
                clear_env: true,
                vars,
                unset_vars: Vec::new(),
                explicit_safe_keys: BTreeSet::new(),
            },
            isolation: IsolationPolicy {
                unshare_pid: true,
                die_with_parent: true,
                userns: UserNamespacePolicy::Disabled,
                network: NetworkPolicy::Inherited,
                seccomp: SeccompProfile::StrictScenario,
                socket_mask: SocketMaskPolicy {
                    mask_host_sockets: true,
                    allow_sockets: Vec::new(),
                },
                ..IsolationPolicy::default()
            },
            limits: ResourceLimits::default(),
            command,
        }
    }

    /// Build the minimal `/bin/true` probe profile used by `BwrapView::new` to
    /// verify namespace, `/tmp` tmpfs, and writable bind health on the host.
    pub fn probe_profile(probe_dir_rw: &Path) -> Self {
        Self {
            kind: SandboxKind::DeployBuild,
            name: "spawn-bwrap-probe".to_string(),
            workdir: PathBuf::from("/"),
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
                ..IsolationPolicy::default()
            },
            limits: ResourceLimits::default(),
            command: vec!["/bin/true".to_string()],
        }
    }
}

/// Validate a path used in a sandbox mount or working directory.
pub(crate) fn validate_abs_path(path: &Path) -> Result<String, SandboxError> {
    let raw = path.to_string_lossy();
    if raw.is_empty() || raw.contains('\0') {
        return Err(SandboxError::InvalidPath {
            path: raw.into_owned(),
            reason: "empty or contains NUL".to_string(),
        });
    }
    if !path.is_absolute() {
        return Err(SandboxError::InvalidPath {
            path: raw.into_owned(),
            reason: "sandbox path must be absolute".to_string(),
        });
    }
    Ok(raw.into_owned())
}
