//! Multi-project plugin registry and the stage execution seam.
//!
//! Plugins are loaded **at run time from a directory** — no recompilation and
//! no new crate dependencies. Three plugin kinds are supported:
//!
//! * [`PluginKind::Executable`] — a regular file with the Unix execute bit;
//!   its resolved path must stay inside the plugin directory (symlink escapes
//!   are resolved via `canonicalize` and rejected);
//! * [`PluginKind::GateSpec`] — a regular shell script interpreted by `sh`;
//! * [`PluginKind::HttpJudge`] — a typed HTTP(S) endpoint declaration,
//!   validated against scheme/SSRF rules at load time. The local kernel
//!   records such stages as [`super::policy::StageVerdict::CannotJudge`]
//!   rather than performing network judging itself.
//!
//! Optional SHA-256 pins are verified by streaming the entrypoint through
//! the workspace `sha2` crate. [`PluginRegistry::reload_if_changed`] provides
//! snapshot-based hot reload; the CLI additionally constructs a fresh
//! registry per `pipeline-run` invocation, so swapping a plugin file between
//! runs is reflected immediately.
//!
//! Execution goes through the clean [`StageExecutor`] trait.
//! [`SubprocessStageExecutor`] runs `sandbox: none` stages as a direct
//! confined `Command` in the per-stage temp work directory and routes
//! `build`/`strict` stages through the trusted `spawn-sandbox`
//! [`BwrapBackend`] profile planner.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::Serialize;
use sha2::{Digest, Sha256};
use spawn_sandbox::{BwrapBackend, MountSpec, SandboxBackend, SandboxProfile};
use thiserror::Error;

use super::ir::{PluginDefIr, PluginKind, SandboxLevel};

/// Default per-stream captured-output cap (256 KiB). Output beyond the cap
/// is drained and discarded so a chatty process can never block on a pipe.
pub const DEFAULT_CAPTURE_LIMIT_BYTES: usize = 256 * 1024;

/// Errors raised while loading or reloading the plugin registry.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PluginError {
    /// The plugin directory could not be read.
    #[error("plugin directory `{dir}` is not readable: {detail}")]
    DirectoryUnreadable {
        /// The requested plugin directory.
        dir: PathBuf,
        /// Underlying IO error text.
        detail: String,
    },
    /// A plugin entrypoint escapes the plugin directory via `..` or a
    /// symlink.
    #[error("plugin `{name}` entrypoint `{entrypoint}` escapes plugin directory `{dir}`")]
    Escape {
        /// Plugin name.
        name: String,
        /// Declared entrypoint.
        entrypoint: String,
        /// Canonical plugin directory.
        dir: PathBuf,
    },
    /// The entrypoint does not resolve to a regular file.
    #[error("plugin `{name}` entrypoint `{entrypoint}` is not a regular file")]
    NotFile {
        /// Plugin name.
        name: String,
        /// Declared entrypoint.
        entrypoint: String,
    },
    /// An `executable` plugin lacks any execute permission bit.
    #[error("plugin `{name}` entrypoint `{entrypoint}` is not executable (set an execute bit)")]
    NotExecutable {
        /// Plugin name.
        name: String,
        /// Declared entrypoint.
        entrypoint: String,
    },
    /// A pinned SHA-256 did not match the entrypoint contents.
    #[error(
        "plugin `{name}` sha256 mismatch for `{entrypoint}`: pinned {expected}, actual {actual}"
    )]
    ShaMismatch {
        /// Plugin name.
        name: String,
        /// Entrypoint display path.
        entrypoint: String,
        /// Pinned digest (lowercase hex).
        expected: String,
        /// Observed digest (lowercase hex).
        actual: String,
    },
    /// An `http_judge` endpoint failed scheme/SSRF validation.
    #[error("http_judge plugin `{name}` endpoint `{endpoint}` rejected: {reason}")]
    HttpEndpoint {
        /// Plugin name.
        name: String,
        /// Declared endpoint.
        endpoint: String,
        /// Rejection reason.
        reason: String,
    },
    /// A plugin name referenced by an action is not in the registry.
    #[error("plugin `{name}` is not loaded in registry `{dir}`")]
    NotFound {
        /// Missing plugin name.
        name: String,
        /// Registry directory.
        dir: PathBuf,
    },
    /// A hot reload failed after the registry was previously valid.
    #[error("hot reload of plugin registry `{dir}` failed: {detail}")]
    Reload {
        /// Registry directory.
        dir: PathBuf,
        /// Failure detail.
        detail: String,
    },
}

/// Snapshot integrity fingerprint for one loaded plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginSnapshot {
    /// Canonical resolved entrypoint path (URL for HTTP judges).
    pub location: String,
    /// Observed SHA-256 of file contents (`None` for HTTP judges).
    pub sha256: Option<String>,
    /// Entrypoint length in bytes.
    pub len: u64,
    /// Last-modified time as nanoseconds since the Unix epoch when available.
    pub modified_ns: Option<i128>,
}

/// A plugin successfully loaded and verified from the registry directory.
#[derive(Debug, Clone)]
pub struct LoadedPlugin {
    /// The original IR declaration.
    pub def: PluginDefIr,
    /// Plugin name (mirrors `def.name` for convenient access).
    pub name: String,
    /// Plugin kind.
    pub kind: PluginKind,
    /// Resolved canonical entrypoint path for file plugins; `None` for
    /// `http_judge`.
    pub path: Option<PathBuf>,
    /// Observed content SHA-256 for file plugins.
    pub sha256: Option<String>,
    /// Integrity snapshot used by hot reload.
    pub snapshot: PluginSnapshot,
}

impl LoadedPlugin {
    /// Stable fingerprint line for change detection.
    #[must_use]
    pub fn fingerprint(&self) -> String {
        format!(
            "{}|{}|{}|{}|{}",
            self.name,
            self.snapshot.location,
            self.snapshot.sha256.clone().unwrap_or_default(),
            self.snapshot.len,
            self.snapshot
                .modified_ns
                .map_or_else(String::new, |v| v.to_string())
        )
    }
}

/// Runtime plugin registry: owns the resolved plugin directory and the
/// verified loaded plugins.
#[derive(Debug, Clone)]
pub struct PluginRegistry {
    plugin_dir: PathBuf,
    defs: Vec<PluginDefIr>,
    plugins: BTreeMap<String, LoadedPlugin>,
}

impl PluginRegistry {
    /// Load every declared plugin from `plugin_dir`, verifying confinement,
    /// execute bits, and SHA pins.
    ///
    /// # Errors
    ///
    /// Returns the first [`PluginError`] encountered; loading is all-or-nothing
    /// so a tampered or escaping plugin never yields a partial registry.
    pub fn load_from_dir(plugin_dir: &Path, defs: &[PluginDefIr]) -> Result<Self, PluginError> {
        let canonical_dir =
            fs::canonicalize(plugin_dir).map_err(|err| PluginError::DirectoryUnreadable {
                dir: plugin_dir.to_path_buf(),
                detail: err.to_string(),
            })?;
        if !canonical_dir.is_dir() {
            return Err(PluginError::DirectoryUnreadable {
                dir: plugin_dir.to_path_buf(),
                detail: "path is not a directory".to_string(),
            });
        }
        let mut plugins = BTreeMap::new();
        for def in defs {
            let loaded = load_one(&canonical_dir, def)?;
            plugins.insert(def.name.clone(), loaded);
        }
        Ok(Self {
            plugin_dir: canonical_dir,
            defs: defs.to_vec(),
            plugins,
        })
    }

    /// An empty registry for pipelines that declare no plugins.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            plugin_dir: PathBuf::from("."),
            defs: Vec::new(),
            plugins: BTreeMap::new(),
        }
    }

    /// The canonical plugin directory.
    #[must_use]
    pub fn plugin_dir(&self) -> &Path {
        &self.plugin_dir
    }

    /// Look up a loaded plugin by name.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&LoadedPlugin> {
        self.plugins.get(name)
    }

    /// All loaded plugins in name order.
    pub fn plugins(&self) -> impl Iterator<Item = &LoadedPlugin> {
        self.plugins.values()
    }

    /// Combined snapshot fingerprint of every loaded plugin.
    #[must_use]
    pub fn snapshot_fingerprint(&self) -> String {
        let mut lines: Vec<String> = self
            .plugins
            .values()
            .map(LoadedPlugin::fingerprint)
            .collect();
        lines.sort();
        lines.join("\n")
    }

    /// Re-scan the plugin directory and atomically replace the loaded set when
    /// any entrypoint content/metadata changed.
    ///
    /// Returns `Ok(true)` when the registry was refreshed, `Ok(false)` when
    /// the snapshot is unchanged.
    ///
    /// # Errors
    ///
    /// Returns [`PluginError::Reload`] if the fresh scan fails verification
    /// (the existing registry is left untouched in that case because the
    /// fresh registry is built before assignment).
    pub fn reload_if_changed(&mut self) -> Result<bool, PluginError> {
        let fresh = Self::load_from_dir(&self.plugin_dir, &self.defs).map_err(|source| {
            PluginError::Reload {
                dir: self.plugin_dir.clone(),
                detail: source.to_string(),
            }
        })?;
        if fresh.snapshot_fingerprint() == self.snapshot_fingerprint() {
            return Ok(false);
        }
        *self = fresh;
        Ok(true)
    }
}

/// Load and verify a single plugin declaration against the canonical dir.
fn load_one(plugin_dir: &Path, def: &PluginDefIr) -> Result<LoadedPlugin, PluginError> {
    match def.kind {
        PluginKind::HttpJudge => {
            validate_http_judge_endpoint(&def.name, &def.entrypoint)?;
            if def.sha256.is_some() {
                // A SHA pin for a remote endpoint cannot be verified from the
                // local directory; fail closed rather than silently ignoring.
                return Err(PluginError::HttpEndpoint {
                    name: def.name.clone(),
                    endpoint: def.entrypoint.clone(),
                    reason: "http_judge plugins cannot carry a local sha256 pin".to_string(),
                });
            }
            Ok(LoadedPlugin {
                def: def.clone(),
                name: def.name.clone(),
                kind: def.kind,
                path: None,
                sha256: None,
                snapshot: PluginSnapshot {
                    location: def.entrypoint.clone(),
                    sha256: None,
                    len: 0,
                    modified_ns: None,
                },
            })
        }
        PluginKind::Executable | PluginKind::GateSpec => {
            let joined = plugin_dir.join(&def.entrypoint);
            // Canonicalize resolves symlinks and `..`; the IR validator already
            // forbids literal traversal, but a symlink inside the dir may point
            // outside, which this check catches.
            let canonical = fs::canonicalize(&joined).map_err(|_| PluginError::NotFile {
                name: def.name.clone(),
                entrypoint: def.entrypoint.clone(),
            })?;
            if !canonical.starts_with(plugin_dir) {
                return Err(PluginError::Escape {
                    name: def.name.clone(),
                    entrypoint: def.entrypoint.clone(),
                    dir: plugin_dir.to_path_buf(),
                });
            }
            let metadata = fs::metadata(&canonical).map_err(|_| PluginError::NotFile {
                name: def.name.clone(),
                entrypoint: def.entrypoint.clone(),
            })?;
            if !metadata.is_file() {
                return Err(PluginError::NotFile {
                    name: def.name.clone(),
                    entrypoint: def.entrypoint.clone(),
                });
            }
            if def.kind == PluginKind::Executable {
                use std::os::unix::fs::PermissionsExt;
                let mode = metadata.permissions().mode();
                if mode & 0o111 == 0 {
                    return Err(PluginError::NotExecutable {
                        name: def.name.clone(),
                        entrypoint: def.entrypoint.clone(),
                    });
                }
            }
            let actual_sha =
                sha256_file(&canonical).map_err(|err| PluginError::DirectoryUnreadable {
                    dir: canonical.clone(),
                    detail: err.to_string(),
                })?;
            if let Some(pinned) = &def.sha256 {
                let expected = pinned.to_ascii_lowercase();
                if expected != actual_sha {
                    return Err(PluginError::ShaMismatch {
                        name: def.name.clone(),
                        entrypoint: def.entrypoint.clone(),
                        expected,
                        actual: actual_sha,
                    });
                }
            }
            let modified_ns = metadata
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos().cast_signed());
            Ok(LoadedPlugin {
                def: def.clone(),
                name: def.name.clone(),
                kind: def.kind,
                path: Some(canonical.clone()),
                sha256: Some(actual_sha.clone()),
                snapshot: PluginSnapshot {
                    location: canonical.display().to_string(),
                    sha256: Some(actual_sha),
                    len: metadata.len(),
                    modified_ns,
                },
            })
        }
    }
}

/// Encode a digest byte slice as 64 lowercase hex characters.
fn encode_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Compute the lowercase hex SHA-256 of a byte slice.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    encode_hex(&hasher.finalize())
}

/// Stream a file through SHA-256 and return the lowercase hex digest.
///
/// # Errors
///
/// Propagates filesystem read errors.
pub fn sha256_file(path: &Path) -> std::io::Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    // Heap-allocated 64 KiB streaming buffer (avoids a large stack array).
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(encode_hex(&hasher.finalize()))
}

/// Validate an `http_judge` endpoint: only `http`/`https` schemes and no
/// loopback/link-local/unspecified hosts (SSRF fail-closed). Private LAN
/// hosts (e.g. `http://10.0.0.5:9000/judge`) are permitted.
///
/// # Errors
///
/// Returns a human-readable reason when the endpoint is unsafe.
pub fn validate_http_judge_endpoint(name: &str, endpoint: &str) -> Result<(), PluginError> {
    let Some((scheme, rest)) = endpoint.split_once("://") else {
        return Err(PluginError::HttpEndpoint {
            name: name.to_string(),
            endpoint: endpoint.to_string(),
            reason: "missing `http://` or `https://` scheme".to_string(),
        });
    };
    if scheme != "http" && scheme != "https" {
        return Err(PluginError::HttpEndpoint {
            name: name.to_string(),
            endpoint: endpoint.to_string(),
            reason: format!("scheme `{scheme}` is not http or https"),
        });
    }
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() {
        return Err(PluginError::HttpEndpoint {
            name: name.to_string(),
            endpoint: endpoint.to_string(),
            reason: "missing host".to_string(),
        });
    }
    // Strip any userinfo (`user:pass@host`).
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    // Strip an IPv6 bracket or a trailing `:port`.
    let host = if let Some(rest) = host_port.strip_prefix('[') {
        rest.split(']').next().unwrap_or(rest)
    } else {
        host_port.split(':').next().unwrap_or(host_port)
    };
    let lower = host.to_ascii_lowercase();
    if lower.is_empty() {
        return Err(PluginError::HttpEndpoint {
            name: name.to_string(),
            endpoint: endpoint.to_string(),
            reason: "empty host".to_string(),
        });
    }
    let loopback = lower == "localhost"
        || lower.ends_with(".localhost")
        || lower == "::1"
        || lower == "0:0:0:0:0:0:0:1"
        || lower.starts_with("127.")
        || lower == "0.0.0.0"
        || lower.starts_with("::ffff:127.");
    if loopback {
        return Err(PluginError::HttpEndpoint {
            name: name.to_string(),
            endpoint: endpoint.to_string(),
            reason: "loopback/unspecified hosts are forbidden for http_judge".to_string(),
        });
    }
    // IPv4 link-local 169.254.0.0/16 (cloud metadata endpoints).
    if let Some(rest) = lower.strip_prefix("169.254.") {
        let second = rest.split('.').next().unwrap_or("");
        if second.parse::<u8>().is_ok() {
            return Err(PluginError::HttpEndpoint {
                name: name.to_string(),
                endpoint: endpoint.to_string(),
                reason: "link-local 169.254.0.0/16 hosts are forbidden".to_string(),
            });
        }
    }
    Ok(())
}

/// One stage attempt execution request.
#[derive(Debug, Clone)]
pub struct StageExecRequest {
    /// Fully resolved argv; `argv[0]` is absolute for sandboxed execution.
    pub argv: Vec<String>,
    /// Per-stage working directory (created by the scheduler).
    pub work_dir: PathBuf,
    /// Explicit environment overrides (stage `env` plus attempt markers).
    pub env: BTreeMap<String, String>,
    /// Timeout in seconds (positive).
    pub timeout_s: u64,
    /// Required sandbox level.
    pub sandbox: SandboxLevel,
    /// Extra read-only bind sources required inside the sandbox (plugin/IR
    /// directories). All paths must be absolute and exist.
    pub ro_binds: Vec<PathBuf>,
}

/// Captured result of one stage attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StageExecResult {
    /// Process exit code; `124`-style sentinel is not used for timeouts —
    /// [`Self::timed_out`] carries that signal and `exit_code` is `137`
    /// after the timeout kill.
    pub exit_code: i32,
    /// Bounded stdout (lossy UTF-8).
    pub stdout: String,
    /// Bounded stderr (lossy UTF-8).
    pub stderr: String,
    /// Wall-clock duration in milliseconds.
    pub duration_ms: u64,
    /// Whether the timeout fired and the child was killed.
    pub timed_out: bool,
    /// Whether either stream exceeded the capture cap and was truncated.
    pub truncated: bool,
}

/// Executor setup/host faults (distinct from a non-zero stage exit).
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum StageExecError {
    /// Spawning the direct child failed.
    #[error("failed to spawn stage process: {0}")]
    Spawn(String),
    /// The sandbox profile could not be planned/compiled.
    #[error("sandbox plan failed: {0}")]
    SandboxPlan(String),
    /// The sandboxed launch could not be spawned.
    #[error("sandbox launch failed: {0}")]
    SandboxLaunch(String),
    /// The action kind cannot be executed by this runtime.
    #[error("{0}")]
    Unsupported(String),
}

/// Seam for executing stage attempts. Implementations must be `Send + Sync`
/// so the DAG scheduler can run parallel waves on scoped threads.
pub trait StageExecutor: Send + Sync {
    /// Execute one attempt and capture its bounded output.
    ///
    /// A non-zero exit is an [`Ok`] result with the exit code; only
    /// setup/host failures return [`Err`].
    fn execute(&self, request: &StageExecRequest) -> Result<StageExecResult, StageExecError>;
}

/// Resolve a bare program name against `PATH` (and the fixed system
/// fallbacks) to an absolute path. Already-absolute names are returned
/// unchanged when they exist; otherwise the original name is returned so the
/// OS can produce the natural spawn error.
#[must_use]
pub fn resolve_program(program: &str, path_env: Option<&str>) -> String {
    let candidate = Path::new(program);
    if candidate.is_absolute() {
        return program.to_string();
    }
    let search = path_env.unwrap_or("");
    let mut dirs: Vec<&str> = search.split(':').filter(|d| !d.is_empty()).collect();
    for fallback in ["/usr/local/bin", "/usr/bin", "/bin"] {
        if !dirs.contains(&fallback) {
            dirs.push(fallback);
        }
    }
    for dir in dirs {
        let joined = Path::new(dir).join(program);
        if joined.is_file() {
            return joined.display().to_string();
        }
    }
    program.to_string()
}

/// Default subprocess executor: direct confined `Command` for
/// `sandbox: none`, `spawn-sandbox` bwrap profiles otherwise.
#[derive(Debug, Clone)]
pub struct SubprocessStageExecutor {
    /// bwrap program path (absolute preferred; `"bwrap"` uses PATH).
    pub bwrap_program: PathBuf,
    /// Per-stream capture cap in bytes.
    pub capture_limit_bytes: usize,
    /// Operator home used for sandbox path validation/shielding.
    pub host_home: PathBuf,
}

impl Default for SubprocessStageExecutor {
    fn default() -> Self {
        Self {
            bwrap_program: PathBuf::from("bwrap"),
            capture_limit_bytes: DEFAULT_CAPTURE_LIMIT_BYTES,
            host_home: PathBuf::from("/home/tiger"),
        }
    }
}

impl SubprocessStageExecutor {
    /// Construct with an explicit bwrap path and host home.
    #[must_use]
    pub fn new(bwrap_program: PathBuf, host_home: PathBuf) -> Self {
        Self {
            bwrap_program,
            capture_limit_bytes: DEFAULT_CAPTURE_LIMIT_BYTES,
            host_home,
        }
    }

    /// Run a child with piped bounded drains and a wall-clock timeout.
    fn capture_child(
        &self,
        mut child: Child,
        timeout: Duration,
    ) -> Result<StageExecResult, StageExecError> {
        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();
        let stdout_buf = Arc::new(Mutex::new(Vec::new()));
        let stderr_buf = Arc::new(Mutex::new(Vec::new()));
        let out_drain = spawn_capped_drain(
            stdout_pipe,
            Arc::clone(&stdout_buf),
            self.capture_limit_bytes,
        );
        let err_drain = spawn_capped_drain(
            stderr_pipe,
            Arc::clone(&stderr_buf),
            self.capture_limit_bytes,
        );

        let started = Instant::now();
        let mut timed_out = false;
        let exit_status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) => {
                    if started.elapsed() >= timeout {
                        timed_out = true;
                        let _ = child.kill();
                        let status = child.wait().ok();
                        break status;
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                Err(err) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(StageExecError::Spawn(format!("wait failed: {err}")));
                }
            }
        };

        let _ = out_drain.join();
        let _ = err_drain.join();
        let stdout_bytes = lock_buffer(&stdout_buf);
        let stderr_bytes = lock_buffer(&stderr_buf);
        let truncated = stdout_bytes.len() >= self.capture_limit_bytes
            || stderr_bytes.len() >= self.capture_limit_bytes;
        let exit_code = match exit_status {
            Some(status) => status.code().unwrap_or_else(|| {
                #[cfg(unix)]
                {
                    use std::os::unix::process::ExitStatusExt;
                    status.signal().map_or(1, |sig| 128 + sig)
                }
                #[cfg(not(unix))]
                {
                    1
                }
            }),
            None => 137,
        };
        Ok(StageExecResult {
            exit_code: if timed_out { 137 } else { exit_code },
            stdout: String::from_utf8_lossy(&stdout_bytes).into_owned(),
            stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
            duration_ms: started.elapsed().as_millis().try_into().unwrap_or(u64::MAX),
            timed_out,
            truncated,
        })
    }

    fn run_direct(&self, request: &StageExecRequest) -> Result<StageExecResult, StageExecError> {
        let mut command = Command::new(&request.argv[0]);
        command.args(&request.argv[1..]);
        command.current_dir(&request.work_dir);
        // Inherit the operator environment (PATH/HOME needed by shebangs and
        // `env`), then apply the stage's explicit overrides and attempt
        // markers.
        command.stdin(Stdio::null());
        command.stdout(Stdio::piped());
        command.stderr(Stdio::piped());
        for (key, value) in &request.env {
            command.env(key, value);
        }
        let child = command
            .spawn()
            .map_err(|err| StageExecError::Spawn(err.to_string()))?;
        self.capture_child(child, Duration::from_secs(request.timeout_s.max(1)))
    }

    fn run_sandboxed(&self, request: &StageExecRequest) -> Result<StageExecResult, StageExecError> {
        // The scenario profile supplies the FHS read-only binds, runtime
        // shields, home shield, and the work-tree read/write bind. We use the
        // per-stage work directory as the profile tree and append the plugin
        // / IR directories as additional read-only binds afterwards.
        let mut profile = SandboxProfile::gate_scenario(
            &request.work_dir,
            &self.host_home,
            &[],
            None,
            None,
            request.argv.clone(),
        )
        .map_err(|err| StageExecError::SandboxPlan(err.to_string()))?;

        // Deterministic PATH inside the cleared sandbox so absolute shebang
        // scripts that call bare tools still resolve against the FHS binds.
        profile.env.vars.insert(
            "PATH".to_string(),
            std::ffi::OsString::from("/usr/local/bin:/usr/bin:/bin"),
        );
        for (key, value) in &request.env {
            profile
                .env
                .vars
                .insert(key.clone(), std::ffi::OsString::from(value.clone()));
        }
        for bind in &request.ro_binds {
            if bind.is_absolute() && bind.exists() {
                profile.mounts.push(MountSpec::RoBind {
                    src: bind.clone(),
                    dst: bind.clone(),
                });
            }
        }

        let backend = BwrapBackend {
            bwrap_program: self.bwrap_program.clone(),
            systemd_run_program: PathBuf::from("systemd-run"),
            systemd_scope: false,
            systemd_user_env: BTreeMap::new(),
        };
        let plan = backend
            .plan(&profile)
            .map_err(|err| StageExecError::SandboxPlan(err.to_string()))?;
        let mut prepared = plan
            .prepare_launch()
            .map_err(|err| StageExecError::SandboxPlan(err.to_string()))?;
        prepared
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let child = prepared
            .spawn()
            .map_err(|err| StageExecError::SandboxLaunch(err.to_string()))?;
        self.capture_child(child, Duration::from_secs(request.timeout_s.max(1)))
    }
}

impl StageExecutor for SubprocessStageExecutor {
    fn execute(&self, request: &StageExecRequest) -> Result<StageExecResult, StageExecError> {
        match request.sandbox {
            SandboxLevel::None => self.run_direct(request),
            SandboxLevel::Build | SandboxLevel::Strict => self.run_sandboxed(request),
        }
    }
}

/// Spawn a reader thread that drains a pipe into a capped shared buffer.
fn spawn_capped_drain<R: Read + Send + 'static>(
    pipe: Option<R>,
    buffer: Arc<Mutex<Vec<u8>>>,
    cap: usize,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let Some(mut pipe) = pipe else {
            return;
        };
        let mut chunk = [0u8; 8192];
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    let mut guard = buffer
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let remaining = cap.saturating_sub(guard.len());
                    if remaining > 0 {
                        let take = read.min(remaining);
                        guard.extend_from_slice(&chunk[..take]);
                    }
                    // Beyond the cap we keep reading (and discarding) so the
                    // child never blocks on a full pipe.
                }
            }
        }
    })
}

/// Lock a capture buffer tolerating a poisoned mutex.
fn lock_buffer(buffer: &Arc<Mutex<Vec<u8>>>) -> Vec<u8> {
    buffer
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_endpoint_ssrf_rules() {
        assert!(validate_http_judge_endpoint("j", "https://judge.example.com/hook").is_ok());
        assert!(validate_http_judge_endpoint("j", "http://10.0.0.5:9000/j").is_ok());
        for bad in [
            "ftp://example.com/",
            "file:///etc/passwd",
            "http://127.0.0.1:8080/j",
            "http://localhost:8080/j",
            "http://[::1]/j",
            "http://169.254.169.254/latest/meta-data",
            "not-a-url",
        ] {
            assert!(
                validate_http_judge_endpoint("j", bad).is_err(),
                "expected rejection for {bad}"
            );
        }
    }

    #[test]
    fn sha_hex_known_vector() {
        // SHA-256 of empty string.
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn resolve_program_absolute_and_path() {
        assert_eq!(resolve_program("/bin/sh", Some("/usr/bin")), "/bin/sh");
        let resolved = resolve_program("sh", Some(""));
        assert!(
            resolved.starts_with('/'),
            "expected absolute sh, got {resolved}"
        );
    }
}
