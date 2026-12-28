//! Structured `spawn.toml` configuration, secret resolution & redaction,
//! environment entry computation, and the `spawn config` / `spawn doctor` subcommands.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Display, Write as _};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use spawn_core::node_proto::lease_fence_verified::{
    SpawnLeaseFenceFailoverPolicyStatus, spawn_lease_fence_validate_failover_policy,
};
use zeroize::Zeroize as _;

use super::toml_parser;

/// Expected `schema_version` in `spawn.toml`.
pub const SCHEMA_VERSION: u32 = 1;
/// Minimum supported Git version (matches `config::MIN_GIT`).
pub const MIN_GIT: (u32, u32) = (2, 43);
/// Usage text for `spawn config` (referenced by `main.rs` help contract).
pub const CONFIG_USAGE: &str = "\
usage: spawn config check [--config <path>] [--json]
       spawn config effective [--config <path>] [--json]
       spawn config init --data-dir <dir> [--name <name>] [--output <file>] [--from-host]
       spawn config docker-plan [--config <path>] [--data-dir <dir>] [--image <image>] [--json]";
/// Usage text for `spawn doctor` (referenced by `main.rs` help contract).
pub const DOCTOR_USAGE: &str = "usage: spawn doctor [--config <path>] [--root <dir>] [--json]";

const PLAINTEXT_ERR: &str = "secrets must use { from_env = \"...\" } or { from_file = \"...\" }, never plaintext in spawn.toml";
const REDACTED: &str = "***";
const BARE_SYSTEM_DIRS: &str = "/ /bin /boot /dev /etc /home /lib /lib64 /media /mnt /opt /proc /root /run /sbin /srv /sys /tmp /usr /usr/local /var /var/cache /var/lib /var/run /var/tmp";
const HOST_SAFE_DIRS: &str =
    ".rustup .cargo/bin .nvm .pyenv .asdf .mise .local/opt .local/share/mise";
const HOST_SAFE_FILES: &str = ".cargo/config.toml .cargo/config";
const SHARED_CACHE_VARS: &[&str] = &[
    "ZIG_GLOBAL_CACHE_DIR",
    "CCACHE_DIR",
    "UV_CACHE_DIR",
    "SCCACHE_DIR",
    "PIP_CACHE_DIR",
    "NPM_CONFIG_CACHE",
    "GOMODCACHE",
    "GOCACHE",
];
const SENSITIVE_SUBTREES: &str = "/etc /proc /sys /dev /boot /bin /sbin /lib /lib64 /usr /run/keep /run/keep-test /var/run/keep /var/run/keep-test";

macro_rules! ensure {
    ($cond:expr, $($arg:tt)+) => {
        if !($cond) {
            return Err(format!($($arg)+));
        }
    };
}

/// Closed source tag describing where an effective configuration value originated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigOrigin {
    Default,
    File,
    Env,
    Credential,
    Flag,
}

impl ConfigOrigin {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::File => "file",
            Self::Env => "env",
            Self::Credential => "credential",
            Self::Flag => "flag",
        }
    }
}

/// Secret string wrapper: `Debug` renders `[REDACTED]`, omits `Display`/`Serialize`, zeroizes on drop.
#[derive(Clone)]
pub struct SecretString(String);

impl SecretString {
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }
    #[must_use]
    pub fn expose_secret(&self) -> &str {
        &self.0
    }
    #[must_use]
    pub fn into_inner(mut self) -> String {
        std::mem::take(&mut self.0)
    }
}
impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}
impl Drop for SecretString {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

/// Reference to a secret loaded either from an environment variable or a file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum SecretRef {
    FromEnv { from_env: String },
    FromFile { from_file: PathBuf },
}

/// Maximum size of a `SecretRef::FromFile` secret file.
const SECRET_FILE_MAX_BYTES: u64 = 4096;

/// Read a private secret file: O_NOFOLLOW, regular file, mode 0400/0600, bounded size.
pub(crate) fn read_private_secret_file(
    label: &str,
    path: &Path,
    max_bytes: u64,
) -> Result<String, String> {
    use std::io::Read as _;
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};

    let shown = path.display();
    let fail = |e: std::io::Error| format!("{label} {shown}: {e}");
    let flags = (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK)
        .bits()
        .cast_signed();
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(path)
        .map_err(fail)?;
    let meta = file.metadata().map_err(fail)?;
    if !meta.file_type().is_file() {
        return Err(format!("{label} {shown} must be a regular file"));
    }
    let mode = meta.mode() & 0o7777;
    if mode != 0o400 && mode != 0o600 {
        return Err(format!(
            "{label} {shown} has mode {mode:o}: must be 0400 or 0600"
        ));
    }
    let mut bytes = Vec::new();
    file.take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .map_err(fail)?;
    if bytes.len() as u64 > max_bytes {
        return Err(format!("{label} {shown} is over {max_bytes} bytes"));
    }
    String::from_utf8(bytes).map_err(|_| format!("{label} {shown} is not UTF-8"))
}

impl SecretRef {
    #[must_use]
    pub const fn origin(&self) -> ConfigOrigin {
        match self {
            Self::FromEnv { .. } => ConfigOrigin::Env,
            Self::FromFile { .. } => ConfigOrigin::Credential,
        }
    }

    pub fn resolve_secret_with(
        &self,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Result<SecretString, String> {
        match self {
            Self::FromEnv { from_env } => {
                let val = env(from_env)
                    .ok_or_else(|| format!("secret environment variable {from_env} is not set"))?;
                ensure!(
                    !val.is_empty(),
                    "secret environment variable {from_env} is empty"
                );
                Ok(SecretString::new(val))
            }
            Self::FromFile { from_file } => {
                ensure!(
                    from_file.is_absolute(),
                    "secret file path must be absolute: {}",
                    from_file.display()
                );
                let raw =
                    read_private_secret_file("secret file", from_file, SECRET_FILE_MAX_BYTES)?;
                let trimmed = raw.trim_end_matches(['\r', '\n']).to_string();
                ensure!(
                    !trimmed.is_empty(),
                    "secret file {} is empty",
                    from_file.display()
                );
                ensure!(
                    !trimmed.contains('\0'),
                    "secret file {} contains a NUL byte",
                    from_file.display()
                );
                Ok(SecretString::new(trimmed))
            }
        }
    }
}

impl<'de> Deserialize<'de> for SecretRef {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        macro_rules! reject_scalar {
            ($($m:ident($t:ty)),*) => {
                $(fn $m<E: de::Error>(self, _: $t) -> Result<Self::Value, E> { Err(E::custom(PLAINTEXT_ERR)) })*
            };
        }
        impl<'de> Visitor<'de> for V {
            type Value = SecretRef;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a table { from_env = \"VAR\" } or { from_file = \"/abs/path\" }")
            }
            reject_scalar!(
                visit_str(&str),
                visit_i64(i64),
                visit_u64(u64),
                visit_bool(bool)
            );
            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
                let (mut from_env, mut from_file): (Option<String>, Option<PathBuf>) = (None, None);
                while let Some(k) = map.next_key::<String>()? {
                    match k.as_str() {
                        "from_env" if from_env.is_some() => {
                            return Err(de::Error::duplicate_field("from_env"));
                        }
                        "from_env" => from_env = Some(map.next_value()?),
                        "from_file" if from_file.is_some() => {
                            return Err(de::Error::duplicate_field("from_file"));
                        }
                        "from_file" => from_file = Some(map.next_value()?),
                        o => {
                            return Err(de::Error::custom(format!(
                                "unknown field `{o}` in secret reference; {PLAINTEXT_ERR}"
                            )));
                        }
                    }
                }
                match (from_env, from_file) {
                    (Some(_), Some(_)) => Err(de::Error::custom(
                        "secret reference must specify either `from_env` or `from_file`, not both",
                    )),
                    (Some(v), None) if !v.trim().is_empty() => {
                        Ok(SecretRef::FromEnv { from_env: v })
                    }
                    (Some(_), None) => Err(de::Error::custom(
                        "secret reference `from_env` must not be empty",
                    )),
                    (None, Some(p)) if !p.as_os_str().is_empty() && p.is_absolute() => {
                        Ok(SecretRef::FromFile { from_file: p })
                    }
                    (None, Some(p)) => Err(de::Error::custom(format!(
                        "secret reference `from_file` must be an absolute path, got {:?}",
                        p.display()
                    ))),
                    (None, None) => Err(de::Error::custom(PLAINTEXT_ERR)),
                }
            }
        }
        deserializer.deserialize_any(V)
    }
}

pub use spawn_host::WorkspaceBackend;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpawnConfig {
    pub schema_version: u32,
    pub instance: InstanceConfig,
    #[serde(default)]
    pub database: Option<DatabaseConfig>,
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub storage: StorageConfig,
    #[serde(default)]
    pub terminal: TerminalConfig,
    #[serde(default)]
    pub network: NetworkConfig,
    #[serde(default)]
    pub sandbox: SandboxConfig,
    #[serde(default)]
    pub engines: EnginesConfig,
    #[serde(default)]
    pub advanced: AdvancedConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstanceConfig {
    #[serde(default = "default_instance_name")]
    pub name: String,
    pub data_dir: PathBuf,
    #[serde(default)]
    pub default_repo: Option<PathBuf>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DatabaseConfig {
    pub url: Option<SecretRef>,
    pub host: Option<String>,
    pub port: Option<u16>,
    pub name: Option<String>,
    pub user: Option<String>,
    pub password: Option<SecretRef>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ServerConfig {
    pub listen: Option<String>,
    pub auth: Option<String>,
    pub token: Option<SecretRef>,
    pub web_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StorageD6Config {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cas_dir: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tmpfs_root: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tmpfs_budget_mb: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StorageConfig {
    pub workspace_backend: Option<WorkspaceBackend>,
    pub canonical_mount: Option<String>,
    pub max_checkpoint_file_mb: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub d6: Option<StorageD6Config>,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            workspace_backend: None,
            canonical_mount: Some("/workspace".to_string()),
            max_checkpoint_file_mb: None,
            d6: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TerminalConfig {
    pub backend: Option<String>,
    pub session: Option<String>,
    pub shards: Option<usize>,
    pub toolchain_paths: Option<Vec<String>>,
}

impl Default for TerminalConfig {
    fn default() -> Self {
        Self {
            backend: Some("herdr".to_string()),
            session: None,
            shards: None,
            toolchain_paths: None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[allow(clippy::struct_field_names)]
pub struct NetworkConfig {
    pub http_proxy: Option<String>,
    pub https_proxy: Option<String>,
    pub no_proxy: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SandboxConfig {
    pub mode: Option<String>,
    pub home_isolation: Option<String>,
    pub auto_approve: Option<String>,
    pub writable_mounts: Option<Vec<MountSpec>>,
    pub inherit_host: Option<String>,
    pub inherit_host_paths: Option<Vec<PathBuf>>,
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            mode: Some("required".to_string()),
            home_isolation: Some("whitelist".to_string()),
            auto_approve: Some("startup".to_string()),
            writable_mounts: None,
            inherit_host: None,
            inherit_host_paths: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MountSpec {
    pub host: PathBuf,
    pub mode: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EnginesConfig {
    pub agy: Option<AgyConfig>,
    pub claude: Option<ClaudeConfig>,
}

/// Closed isolation switch serialized as TOML/JSON `bool`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "bool", into = "bool")]
pub enum IsolationToggle {
    Disabled,
    #[default]
    Enabled,
}
impl From<bool> for IsolationToggle {
    fn from(v: bool) -> Self {
        if v { Self::Enabled } else { Self::Disabled }
    }
}
impl From<IsolationToggle> for bool {
    fn from(v: IsolationToggle) -> Self {
        matches!(v, IsolationToggle::Enabled)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgyConfig {
    pub enabled: bool,
    pub default_model: Option<String>,
    pub auth_source: Option<PathBuf>,
    pub isolate_workers: Option<IsolationToggle>,
    pub isolate_brain: Option<IsolationToggle>,
}

impl Default for AgyConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            default_model: None,
            auth_source: None,
            isolate_workers: Some(IsolationToggle::Enabled),
            isolate_brain: Some(IsolationToggle::Enabled),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ClaudeConfig {
    pub enabled: bool,
    pub config_dir: Option<PathBuf>,
    pub sandbox: Option<bool>,
}

impl Default for ClaudeConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            config_dir: None,
            sandbox: None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AdvancedConfig {
    pub loop_interval_ms: Option<u64>,
    pub screen_quiet_ms: Option<u64>,
    pub message_taken_secs: Option<u64>,
    pub node_v1_lost_secs: Option<u64>,
    pub node_lease_ttl_secs: Option<u64>,
    pub node_lease_grace_secs: Option<u64>,
}

/// Directories derived from `[instance].data_dir`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DerivedPaths {
    pub workspaces: PathBuf,
    pub cas: PathBuf,
    pub transcripts: PathBuf,
    pub agy_data_dir: PathBuf,
    pub claude_data_dir: PathBuf,
    pub tmp: PathBuf,
    pub herdr: PathBuf,
    pub xdg_config: PathBuf,
    pub xdg_cache: PathBuf,
}

fn default_instance_name() -> String {
    "default".to_string()
}

fn check_allowed(val: Option<&String>, field: &str, allowed: &[&str]) -> Result<(), String> {
    if let Some(v) = val
        && !allowed.contains(&v.as_str())
    {
        let exp = allowed
            .iter()
            .map(|s| format!("{s:?}"))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!("{field} = {v:?} is invalid: expected one of {exp}"));
    }
    Ok(())
}

fn check_no_ws(val: &str, field: &str) -> Result<(), String> {
    let ok = !val.trim().is_empty() && !val.chars().any(|c| c.is_whitespace() || c.is_control());
    ensure!(ok, "{field} {val:?} must be non-empty without whitespace");
    Ok(())
}

fn valid_database_host(host: &str) -> bool {
    if host.is_empty()
        || host
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '@' | '?' | '#' | '\\'))
    {
        return false;
    }
    if host.starts_with('/') {
        return true;
    }
    if let Some(inner) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        return valid_ipv6(inner);
    }
    if host.contains(':') {
        return valid_ipv6(host);
    }
    host.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

fn valid_ipv6(addr: &str) -> bool {
    if addr.is_empty()
        || !addr
            .chars()
            .all(|c| c.is_ascii_hexdigit() || matches!(c, ':' | '.'))
    {
        return false;
    }
    let (left, right) = match addr.split_once("::") {
        Some((l, r)) if !r.contains("::") => (l, Some(r)),
        None => (addr, None),
        _ => return false,
    };
    let groups = |part: &str| -> Option<usize> {
        if part.is_empty() {
            return Some(0);
        }
        let xs: Vec<&str> = part.split(':').collect();
        let mut n = 0;
        for (i, g) in xs.iter().enumerate() {
            if g.contains('.') {
                let o: Vec<&str> = g.split('.').collect();
                if i + 1 != xs.len()
                    || o.len() != 4
                    || o.iter()
                        .any(|x| x.is_empty() || x.len() > 3 || x.parse::<u8>().is_err())
                {
                    return None;
                }
                n += 2;
            } else if g.is_empty() || g.len() > 4 {
                return None;
            } else {
                n += 1;
            }
        }
        Some(n)
    };
    let (Some(lg), Some(rg)) = (groups(left), groups(right.unwrap_or(""))) else {
        return false;
    };
    match right {
        Some(_) => lg + rg < 8,
        None => lg == 8,
    }
}

impl SpawnConfig {
    pub fn from_toml_str_with(
        input: &str,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Self, String> {
        let value = toml_parser::parse(input).map_err(|e| format!("parse TOML: {e}"))?;
        let config: Self =
            serde_json::from_value(value).map_err(|e| format!("invalid spawn.toml: {e}"))?;
        config.validate_with(env)?;
        Ok(config)
    }

    pub fn from_file_with(
        path: &Path,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Self, String> {
        let text =
            fs::read_to_string(path).map_err(|e| format!("read config {}: {e}", path.display()))?;
        Self::from_toml_str_with(&text, env)
    }

    pub fn derived_paths(&self) -> DerivedPaths {
        let b = normalize_lexically(&self.instance.data_dir);
        DerivedPaths {
            workspaces: b.join("workspaces"),
            cas: b.join("cas"),
            transcripts: b.join("transcripts"),
            agy_data_dir: b.join("engines/agy"),
            claude_data_dir: b.join("engines/claude"),
            tmp: b.join("tmp"),
            herdr: b.join("herdr"),
            xdg_config: b.join("xdg-config"),
            xdg_cache: b.join("xdg-cache"),
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        self.validate_with(&|_| None)
    }

    pub fn validate_with(&self, env: &dyn Fn(&str) -> Option<String>) -> Result<(), String> {
        ensure!(
            self.schema_version == SCHEMA_VERSION,
            "unsupported schema_version {}: expected {SCHEMA_VERSION}",
            self.schema_version
        );
        let name = &self.instance.name;
        let name_ok = !name.is_empty()
            && !matches!(name.as_str(), "." | "..")
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
        ensure!(
            name_ok,
            "[instance].name {name:?} must be non-empty and use only letters, digits, '-', '_', '.'"
        );
        validate_data_dir(&self.instance.data_dir, env("HOME").as_deref())?;
        if let Some(r) = &self.instance.default_repo {
            let ok = !r.as_os_str().is_empty() && r.is_absolute() && !has_parent_dir(r);
            ensure!(
                ok,
                "[instance].default_repo must be an absolute path without '..', got {:?}",
                r.display()
            );
        }
        self.validate_db_and_server()?;
        self.validate_storage_and_terminal()?;
        self.validate_net_and_sandbox()?;
        self.validate_engines_and_advanced()
    }

    fn validate_db_and_server(&self) -> Result<(), String> {
        if let Some(db) = &self.database {
            let structured = db.host.is_some()
                || db.port.is_some()
                || db.name.is_some()
                || db.user.is_some()
                || db.password.is_some();
            ensure!(
                !(db.url.is_some() && structured),
                "[database] must specify either `url` or structured fields (`host`, `port`, `name`, `user`, `password`), not both"
            );
            if db.url.is_none() {
                ensure!(
                    structured,
                    "[database] must specify either `url` or connection fields (`name`, `user`, etc.)"
                );
                for (f, v) in [("name", &db.name), ("user", &db.user)] {
                    ensure!(
                        v.as_deref().is_some_and(|s| !s.trim().is_empty()),
                        "[database].{f} is required when [database].url is unset"
                    );
                }
                ensure!(
                    !db.host.as_deref().is_some_and(|h| h.trim().is_empty()),
                    "[database].host must not be empty"
                );
                ensure!(
                    db.host.as_deref().is_none_or(valid_database_host),
                    "[database].host must be a hostname, IPv6 address, or Unix socket path without unsafe characters"
                );
                ensure!(db.port != Some(0), "[database].port must be > 0");
            }
        }
        if let Some(listen) = &self.server.listen {
            check_no_ws(listen, "[server].listen")?;
        }
        check_allowed(
            self.server.auth.as_ref(),
            "[server].auth",
            &["local-open", "token"],
        )?;
        ensure!(
            self.server.auth.as_deref() != Some("token") || self.server.token.is_some(),
            "[server].auth = \"token\" requires [server].token"
        );
        if let Some(w) = &self.server.web_dir {
            ensure!(
                !w.as_os_str().is_empty() && !has_parent_dir(w),
                "[server].web_dir {:?} must be non-empty without '..'",
                w.display()
            );
        }
        Ok(())
    }

    fn validate_storage_and_terminal(&self) -> Result<(), String> {
        if let Some(m) = &self.storage.canonical_mount
            && !m.is_empty()
            && m != "off"
        {
            let ok = m.starts_with('/')
                && m != "/"
                && !m.chars().any(char::is_whitespace)
                && !has_parent_dir(Path::new(m));
            ensure!(
                ok,
                "[storage].canonical_mount = {m:?} must be \"off\" or an absolute non-root path"
            );
        }
        ensure!(
            self.storage.max_checkpoint_file_mb != Some(0),
            "[storage].max_checkpoint_file_mb must be > 0"
        );
        if let Some(d6) = &self.storage.d6 {
            for (f, p) in [
                ("[storage.d6].cas_dir", &d6.cas_dir),
                ("[storage.d6].tmpfs_root", &d6.tmpfs_root),
            ] {
                if let Some(path) = p {
                    validate_abs_dir(path, f, true, None, "", false)?;
                }
            }
            ensure!(
                d6.tmpfs_budget_mb != Some(0),
                "[storage.d6].tmpfs_budget_mb must be > 0"
            );
        }
        match self.terminal.backend.as_deref().unwrap_or("herdr") {
            "herdr" => {}
            "tmux" => return Err("[terminal].backend = \"tmux\" is no longer supported: tmux has been removed; use \"herdr\"".to_string()),
            o => return Err(format!("[terminal].backend = {o:?} is invalid: expected \"herdr\"")),
        }
        if let Some(s) = &self.terminal.session {
            let ok = !s.is_empty()
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'));
            ensure!(
                ok,
                "[terminal].session {s:?} must use only letters, digits, '_' and '-'"
            );
            ensure!(
                s != "default",
                "[terminal].session cannot be \"default\" for herdr (reserved for user's own session)"
            );
        }
        if let Some(sh) = self.terminal.shards {
            ensure!(
                (1..=64).contains(&sh),
                "[terminal].shards = {sh} is out of range (expected 1..=64)"
            );
        }
        for e in self.terminal.toolchain_paths.iter().flatten() {
            let ok = !e.is_empty()
                && Path::new(e).is_absolute()
                && !e.contains(':')
                && !e.chars().any(char::is_control);
            ensure!(
                ok,
                "[terminal].toolchain_paths entry {e:?} must be an absolute path without ':'"
            );
        }
        Ok(())
    }

    fn validate_net_and_sandbox(&self) -> Result<(), String> {
        for (f, v) in [
            ("[network].http_proxy", &self.network.http_proxy),
            ("[network].https_proxy", &self.network.https_proxy),
        ] {
            if let Some(u) = v {
                check_no_ws(u, f)?;
                ensure!(
                    !url_has_userinfo(u),
                    "{f} must not embed credentials: {PLAINTEXT_ERR}"
                );
            }
        }
        for e in self.network.no_proxy.iter().flatten() {
            let ok = !e.trim().is_empty()
                && !e.contains(',')
                && !e.chars().any(|c| c.is_whitespace() || c.is_control());
            ensure!(
                ok,
                "[network].no_proxy entry {e:?} must be non-empty without commas or whitespace"
            );
        }
        for (val, field, allowed) in [
            (
                &self.sandbox.mode,
                "[sandbox].mode",
                &["required", "container", "off"][..],
            ),
            (
                &self.sandbox.home_isolation,
                "[sandbox].home_isolation",
                &["whitelist", "blacklist"][..],
            ),
            (
                &self.sandbox.auto_approve,
                "[sandbox].auto_approve",
                &["off", "startup", "all"][..],
            ),
            (
                &self.sandbox.inherit_host,
                "[sandbox].inherit_host",
                &["off", "auto"][..],
            ),
        ] {
            check_allowed(val.as_ref(), field, allowed)?;
        }
        for e in self.sandbox.inherit_host_paths.iter().flatten() {
            let raw = e.to_string_lossy();
            ensure!(
                !matches!(raw.as_ref(), "~" | "/") && !raw.contains([':', ',']),
                "[sandbox].inherit_host_paths entry {raw:?} cannot be '/', '~', or contain ':' or ','"
            );
            validate_tilde_or_abs(e, "[sandbox].inherit_host_paths")?;
            ensure!(
                !(e.is_absolute() && normalize_lexically(e) == Path::new("/")),
                "[sandbox].inherit_host_paths entry cannot resolve to '/'"
            );
        }
        for s in self.sandbox.writable_mounts.iter().flatten() {
            let hs = s.host.to_string_lossy();
            let ok = !s.host.as_os_str().is_empty()
                && s.host.is_absolute()
                && normalize_lexically(&s.host) != Path::new("/")
                && !has_parent_dir(&s.host)
                && !hs.contains([':', ',']);
            ensure!(
                ok,
                "[sandbox].writable_mounts host {:?} must be a valid absolute non-root path without ':' or ','",
                s.host.display()
            );
            ensure!(
                matches!(s.mode.as_str(), "rw" | "ro"),
                "[sandbox].writable_mounts mode {:?} for {:?} is invalid: expected \"rw\" or \"ro\"",
                s.mode,
                s.host.display()
            );
        }
        Ok(())
    }

    fn validate_engines_and_advanced(&self) -> Result<(), String> {
        ensure!(
            !self.enabled_engines().is_empty(),
            "[engines] must enable at least one engine (`claude` or `agy`)"
        );
        if let Some(agy) = &self.engines.agy {
            if let Some(m) = &agy.default_model {
                check_no_ws(m, "[engines.agy].default_model")?;
            }
            if let Some(a) = &agy.auth_source {
                validate_tilde_or_abs(a, "[engines.agy].auth_source")?;
            }
        }
        if let Some(d) = self
            .engines
            .claude
            .as_ref()
            .and_then(|c| c.config_dir.as_ref())
        {
            validate_tilde_or_abs(d, "[engines.claude].config_dir")?;
        }
        ensure!(
            self.advanced.loop_interval_ms != Some(0),
            "[advanced].loop_interval_ms must be > 0"
        );
        let to_ms = |opt: Option<u64>, def: i64| {
            opt.map_or(def, |s| {
                i64::try_from(s).unwrap_or(i64::MAX).saturating_mul(1_000)
            })
        };
        match spawn_lease_fence_validate_failover_policy(
            to_ms(self.advanced.node_v1_lost_secs, 30_000),
            to_ms(self.advanced.node_lease_ttl_secs, 30_000),
            to_ms(self.advanced.node_lease_grace_secs, 30_000),
        ) {
            SpawnLeaseFenceFailoverPolicyStatus::Valid => {}
            SpawnLeaseFenceFailoverPolicyStatus::InvalidLostMs => {
                return Err(format!(
                    "[advanced].node_v1_lost_secs ({}) must be within 10..=300",
                    self.advanced.node_v1_lost_secs.unwrap_or(0)
                ));
            }
            SpawnLeaseFenceFailoverPolicyStatus::InvalidLeaseTtlMs => {
                return Err(format!(
                    "[advanced].node_lease_ttl_secs ({}) must be within 15..=300",
                    self.advanced.node_lease_ttl_secs.unwrap_or(0)
                ));
            }
            SpawnLeaseFenceFailoverPolicyStatus::InvalidGraceMs => {
                return Err(format!(
                    "[advanced].node_lease_grace_secs ({}) must be within 5..=300",
                    self.advanced.node_lease_grace_secs.unwrap_or(0)
                ));
            }
        }
        Ok(())
    }

    fn herdr_session_name(&self) -> String {
        self.terminal
            .session
            .clone()
            .unwrap_or_else(|| format!("spawn-{}", self.instance.name))
    }

    #[must_use]
    pub fn field_origins(&self) -> BTreeMap<&'static str, ConfigOrigin> {
        let pick = |b| {
            if b {
                ConfigOrigin::File
            } else {
                ConfigOrigin::Default
            }
        };
        let mut out = BTreeMap::from([
            ("instance", ConfigOrigin::File),
            ("database", pick(self.database.is_some())),
            (
                "server.token",
                self.server
                    .token
                    .as_ref()
                    .map_or(ConfigOrigin::Default, SecretRef::origin),
            ),
            (
                "storage.workspace_backend",
                pick(self.storage.workspace_backend.is_some()),
            ),
            ("storage.d6", pick(self.storage.d6.is_some())),
        ]);
        if let Some(db) = &self.database {
            if let Some(u) = &db.url {
                out.insert("database.url", u.origin());
            }
            if let Some(p) = &db.password {
                out.insert("database.password", p.origin());
            }
        }
        out
    }

    fn enabled_engines(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if self.engines.claude.as_ref().is_none_or(|c| c.enabled) {
            out.push("claude");
        }
        if self.engines.agy.as_ref().is_some_and(|a| a.enabled) {
            out.push("agy");
        }
        out
    }
}

fn validate_tilde_or_abs(path: &Path, field: &str) -> Result<(), String> {
    let raw = path.to_string_lossy();
    ensure!(
        !raw.is_empty() && !has_parent_dir(path),
        "{field} must be non-empty without '..', got {raw:?}"
    );
    ensure!(
        raw != "~" && (raw.starts_with("~/") || path.is_absolute()),
        "{field} must be an absolute path or start with '~/', got {raw:?}"
    );
    Ok(())
}

fn expand_tilde(path: &Path, env: &dyn Fn(&str) -> Option<String>) -> Result<PathBuf, String> {
    let raw = path.to_string_lossy();
    match raw.strip_prefix("~/") {
        Some(rest) => {
            let home = env("HOME").filter(|h| !h.is_empty()).ok_or_else(|| {
                format!("cannot expand {raw:?}: HOME environment variable is not set")
            })?;
            Ok(PathBuf::from(home).join(rest))
        }
        None => Ok(path.to_path_buf()),
    }
}

fn has_parent_dir(path: &Path) -> bool {
    path.components().any(|c| matches!(c, Component::ParentDir))
}

pub(crate) fn normalize_lexically(path: &Path) -> PathBuf {
    let mut normal = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => match normal.components().next_back() {
                Some(Component::Normal(_)) => {
                    normal.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                _ => normal.push(".."),
            },
            other => normal.push(other),
        }
    }
    if normal.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        normal
    }
}

fn reject_system_path(
    path: &Path,
    field: &str,
    home: Option<&str>,
    sensitive: &str,
    suggest_subdir: bool,
    canon_home: bool,
) -> Result<(), String> {
    let text = path.to_string_lossy();
    if BARE_SYSTEM_DIRS
        .split_whitespace()
        .any(|d| d == text.as_ref())
    {
        return Err(if suggest_subdir {
            format!(
                "{field} {text:?} is a bare system directory; configure a dedicated subdirectory such as {}/spawn",
                text.trim_end_matches('/')
            )
        } else {
            format!("{field} cannot target bare system directory {text:?}")
        });
    }
    for prefix in sensitive.split_whitespace() {
        let p = Path::new(prefix);
        if path == p || path.starts_with(p) {
            return Err(format!(
                "{field} cannot target sensitive system directory {text:?}"
            ));
        }
    }
    if let Some(h) = home.map(str::trim).filter(|s| !s.is_empty()) {
        let hp = Path::new(h);
        if !canon_home || hp.is_absolute() {
            let hn = normalize_lexically(hp);
            if path == hn || (canon_home && fs::canonicalize(&hn).ok().is_some_and(|c| path == c)) {
                return Err(format!(
                    "{field} cannot target $HOME directly ({text:?}); use a dedicated subdirectory"
                ));
            }
        }
    }
    Ok(())
}

fn validate_abs_dir(
    path: &Path,
    field: &str,
    check_ctrl: bool,
    home: Option<&str>,
    sensitive: &str,
    suggest_subdir: bool,
) -> Result<PathBuf, String> {
    ensure!(!path.as_os_str().is_empty(), "{field} must not be empty");
    ensure!(
        !(check_ctrl && path.to_string_lossy().chars().any(char::is_control)),
        "{field} must not contain control characters"
    );
    ensure!(
        path.is_absolute(),
        "{field} must be an absolute path, not {:?}",
        path.display()
    );
    ensure!(
        !has_parent_dir(path),
        "{field} must not contain '..', got {:?}",
        path.display()
    );
    let norm = normalize_lexically(path);
    reject_system_path(&norm, field, home, sensitive, suggest_subdir, false)?;
    Ok(norm)
}

fn validate_data_dir(path: &Path, home: Option<&str>) -> Result<(), String> {
    validate_abs_dir(path, "[instance].data_dir", false, home, "", true).map(|_| ())
}

fn percent_encode_userinfo(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

fn resolve_database_url(
    db: &DatabaseConfig,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<SecretString, String> {
    if let Some(url_ref) = &db.url {
        let url = url_ref.resolve_secret_with(env)?;
        if !url.expose_secret().starts_with("postgres://")
            && !url.expose_secret().starts_with("postgresql://")
        {
            return Err(
                "[database].url must resolve to a postgres:// or postgresql:// URL".to_string(),
            );
        }
        return Ok(url);
    }
    let raw_host = db.host.as_deref().unwrap_or("127.0.0.1");
    let host = if raw_host.starts_with('/') {
        percent_encode_userinfo(raw_host)
    } else if raw_host.contains(':') && !raw_host.starts_with('[') {
        format!("[{raw_host}]")
    } else {
        raw_host.to_string()
    };
    let port = db.port.unwrap_or(5432);
    let name = percent_encode_userinfo(
        db.name
            .as_deref()
            .ok_or_else(|| "[database].name is required".to_string())?,
    );
    let user = percent_encode_userinfo(
        db.user
            .as_deref()
            .ok_or_else(|| "[database].user is required".to_string())?,
    );
    let auth = match &db.password {
        Some(pw) => format!(
            "{user}:{}",
            percent_encode_userinfo(pw.resolve_secret_with(env)?.expose_secret())
        ),
        None => user,
    };
    Ok(SecretString::new(format!(
        "postgres://{auth}@{host}:{port}/{name}"
    )))
}

fn find_program_in_paths(program: &str, dirs: &[String]) -> Option<PathBuf> {
    dirs.iter().map(|d| Path::new(d).join(program)).find(|p| {
        fs::metadata(p).is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
    })
}

#[derive(Default)]
struct EnvMap(BTreeMap<String, String>);
impl EnvMap {
    fn set(&mut self, k: &str, v: impl Into<String>) {
        self.0.insert(k.to_string(), v.into());
    }
    fn path(&mut self, k: &str, p: &Path) {
        self.set(k, p.display().to_string());
    }
    fn opt(&mut self, k: &str, v: Option<&str>) {
        if let Some(s) = v {
            self.set(k, s);
        }
    }
    fn opt_path(&mut self, k: &str, p: Option<&Path>) {
        if let Some(p) = p {
            self.path(k, p);
        }
    }
    fn opt_disp<T: Display>(&mut self, k: &str, v: Option<T>) {
        if let Some(v) = v {
            self.set(k, v.to_string());
        }
    }
}

pub fn resolve_env_entries_with(
    cfg: &SpawnConfig,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Vec<(String, String)>, String> {
    cfg.validate()?;
    let d = cfg.derived_paths();
    let (st, sv, tm, sb, ad) = (
        &cfg.storage,
        &cfg.server,
        &cfg.terminal,
        &cfg.sandbox,
        &cfg.advanced,
    );
    let mut m = EnvMap::default();
    if let Some(db) = &cfg.database {
        let url = resolve_database_url(db, env)?.into_inner();
        m.set("SPAWN_DATABASE_URL", url);
    }
    if let Some(tok) = &sv.token {
        let val = tok.resolve_secret_with(env)?.into_inner();
        m.set("SPAWN_SERVE_TOKEN", val);
    }
    if sv.auth.as_deref() == Some("local-open") {
        m.set("SPAWN_SERVE_LOCAL_OPEN", "1");
    }
    m.path("SPAWN_WORKSPACE_ROOT", &d.workspaces);
    m.path("TMPDIR", &d.tmp);
    m.path("XDG_CONFIG_HOME", &d.xdg_config);
    m.path("XDG_CACHE_HOME", &d.xdg_cache);
    m.opt_path("SPAWN_GIT_REPO", cfg.instance.default_repo.as_deref());
    m.opt_path("SPAWN_WEB_DIR", sv.web_dir.as_deref());
    m.opt("SPAWN_SERVE_ADDRESS", sv.listen.as_deref());
    let cm = st.canonical_mount.as_deref().filter(|s| !s.is_empty());
    m.opt("SPAWN_SANDBOX_CANONICAL_WORKSPACE", cm);
    m.opt("SPAWN_SANDBOX_INHERIT_HOST", sb.inherit_host.as_deref());
    let wb = st.workspace_backend.unwrap_or(WorkspaceBackend::D6).name();
    m.set("SPAWN_WORKSPACE_BACKEND", wb);
    m.set(
        "SPAWN_TERMINAL_BACKEND",
        tm.backend.as_deref().unwrap_or("herdr"),
    );
    m.set(
        "SPAWN_ENGINE_VIEW",
        sb.mode.as_deref().unwrap_or("required"),
    );
    let hi = sb.home_isolation.as_deref().unwrap_or("whitelist");
    m.set("SPAWN_SANDBOX_HOME_ISOLATION", hi);
    m.set(
        "SPAWN_AUTO_APPROVE",
        sb.auto_approve.as_deref().unwrap_or("startup"),
    );
    m.set("SPAWN_HERDR_SESSION", cfg.herdr_session_name());
    m.set("SPAWN_ENGINES", cfg.enabled_engines().join(","));
    m.opt_disp("SPAWN_HERDR_SHARDS", tm.shards);
    m.opt_disp("SPAWN_MAX_FILE_MB", st.max_checkpoint_file_mb);
    if let Some(d6) = &st.d6 {
        m.opt_path("SPAWN_D6_CAS_DIR", d6.cas_dir.as_deref());
        m.opt_path("SPAWN_D6_TMPFS_ROOT", d6.tmpfs_root.as_deref());
        m.opt_disp("SPAWN_D6_TMPFS_BUDGET_MB", d6.tmpfs_budget_mb);
    }
    m.opt_disp("SPAWN_LOOP_INTERVAL_MS", ad.loop_interval_ms);
    m.opt_disp("SPAWN_SCREEN_QUIET_MS", ad.screen_quiet_ms);
    m.opt_disp("SPAWN_MESSAGE_TAKEN_SECS", ad.message_taken_secs);
    m.opt_disp("SPAWN_NODE_V1_LOST_SECS", ad.node_v1_lost_secs);
    m.opt_disp("SPAWN_NODE_LEASE_TTL_SECS", ad.node_lease_ttl_secs);
    m.opt_disp("SPAWN_NODE_LEASE_GRACE_SECS", ad.node_lease_grace_secs);
    apply_runtime_env_extras(cfg, &d, env, &mut m)?;
    Ok(m.0.into_iter().collect())
}

fn apply_runtime_env_extras(
    cfg: &SpawnConfig,
    d: &DerivedPaths,
    env: &dyn Fn(&str) -> Option<String>,
    m: &mut EnvMap,
) -> Result<(), String> {
    if let Some(tc) = cfg
        .terminal
        .toolchain_paths
        .as_deref()
        .filter(|t| !t.is_empty())
    {
        m.opt_path(
            "SPAWN_HERDR_CORE_PROGRAM",
            find_program_in_paths("spawn-hc", tc).as_deref(),
        );
        let mut combined = tc.join(":");
        if let Some(ex) = env("PATH").filter(|s| !s.is_empty()) {
            combined.push(':');
            combined.push_str(&ex);
        }
        m.set("PATH", combined);
    }
    if cfg.engines.agy.as_ref().is_none_or(|a| a.enabled) {
        m.path("SPAWN_AGY_DATA_DIR", &d.agy_data_dir);
        let bit = |f: fn(&AgyConfig) -> Option<IsolationToggle>| {
            if cfg.engines.agy.as_ref().and_then(f).is_none_or(bool::from) {
                "1"
            } else {
                "0"
            }
        };
        m.set("SPAWN_AGY_ISOLATE_WORKERS", bit(|a| a.isolate_workers));
        m.set("SPAWN_AGY_ISOLATE_BRAIN", bit(|a| a.isolate_brain));
    }
    if let Some(agy) = cfg.engines.agy.as_ref().filter(|a| a.enabled) {
        if let Some(s) = &agy.auth_source {
            m.path("SPAWN_AGY_HOME", &expand_tilde(s, env)?);
        }
        m.opt("SPAWN_AGY_MODEL", agy.default_model.as_deref());
    }
    if let Some(cl) = cfg.engines.claude.as_ref().filter(|c| c.enabled) {
        if let Some(dir) = &cl.config_dir {
            m.path("SPAWN_CLAUDE_CONFIG_DIR", &expand_tilde(dir, env)?);
        }
        if cl.sandbox == Some(true) {
            m.set("SPAWN_CLAUDE_SANDBOX", "1");
            m.path("SPAWN_CLAUDE_DATA_DIR", &d.claude_data_dir);
        }
    }
    if let Some(ms) = cfg
        .sandbox
        .writable_mounts
        .as_deref()
        .filter(|s| !s.is_empty())
    {
        let j = ms
            .iter()
            .map(|x| {
                if x.mode == "ro" {
                    format!("{}:ro", x.host.display())
                } else {
                    x.host.display().to_string()
                }
            })
            .collect::<Vec<_>>()
            .join(",");
        m.set("SPAWN_ENGINE_VIEW_WRITABLE", j);
    }
    if let Some(ps) = cfg
        .sandbox
        .inherit_host_paths
        .as_deref()
        .filter(|p| !p.is_empty())
    {
        let exp = ps
            .iter()
            .map(|p| expand_tilde(p, env).map(|e| e.display().to_string()))
            .collect::<Result<Vec<_>, _>>()?;
        m.set("SPAWN_SANDBOX_INHERIT_HOST_PATHS", exp.join(","));
    }
    for (lo, hi, v) in [
        (
            "http_proxy",
            "HTTP_PROXY",
            cfg.network.http_proxy.as_deref(),
        ),
        (
            "https_proxy",
            "HTTPS_PROXY",
            cfg.network.https_proxy.as_deref(),
        ),
    ] {
        if let Some(p) = v.filter(|s| !s.is_empty()) {
            m.set(lo, p);
            m.set(hi, p);
        }
    }
    if let Some(l) = cfg.network.no_proxy.as_deref().filter(|l| !l.is_empty()) {
        let j = l.join(",");
        m.set("no_proxy", &j);
        m.set("NO_PROXY", j);
    }
    Ok(())
}

fn has_secret_marker(raw: &str) -> bool {
    let lo = raw.to_ascii_lowercase();
    raw.contains("://")
        || raw.contains('@')
        || ["token=", "api_key=", "apikey=", "secret=", "password="]
            .iter()
            .any(|n| lo.contains(n))
}

fn url_has_userinfo(url: &str) -> bool {
    let after = url.split_once("://").map_or(url, |(_, r)| r);
    after
        .split(['/', '?', '#'])
        .next()
        .is_some_and(|a| a.contains('@'))
}

fn redact_url_credentials(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let (bq, query) = rest
        .split_once('?')
        .map_or((rest, None), |(a, q)| (a, Some(q)));
    let (auth, path) = bq.split_once('/').map_or((bq, ""), |(a, p)| (a, p));
    let mut changed = false;
    let new_auth = match auth.rsplit_once('@') {
        Some((ui, hp)) if !ui.is_empty() => {
            changed = true;
            match ui.split_once(':') {
                Some((u, _)) => format!("{u}:{REDACTED}@{hp}"),
                None => format!("{REDACTED}@{hp}"),
            }
        }
        _ => auth.to_string(),
    };
    let sensitive = |k: &str| {
        let lo = k.to_ascii_lowercase();
        matches!(lo.as_str(), "options")
            || ["pass", "secret", "token", "key"]
                .iter()
                .any(|n| lo.contains(n))
    };
    let new_q = query.map(|q| {
        q.split('&')
            .map(|pair| match pair.split_once('=') {
                Some((k, _)) if sensitive(k) => {
                    changed = true;
                    format!("{k}={REDACTED}")
                }
                _ => pair.to_string(),
            })
            .collect::<Vec<_>>()
            .join("&")
    });
    if !changed {
        return None;
    }
    let mut out = format!("{scheme}://{new_auth}");
    if !path.is_empty() || bq.contains('/') {
        out.push('/');
        out.push_str(path);
    }
    if let Some(q) = new_q {
        out.push('?');
        out.push_str(&q);
    }
    Some(out)
}

pub fn redact_env_entries(
    cfg: &SpawnConfig,
    entries: Vec<(String, String)>,
) -> BTreeMap<String, String> {
    let db_sec = cfg
        .database
        .as_ref()
        .is_some_and(|d| d.url.is_some() || d.password.is_some());
    let srv_sec = cfg.server.token.is_some();
    entries
        .into_iter()
        .map(|(k, v)| {
            let up = k.to_ascii_uppercase();
            let is_sec = ["PASSWORD", "TOKEN", "SECRET", "KEY"]
                .iter()
                .any(|n| up.contains(n));
            let red = if k == "SPAWN_DATABASE_URL" {
                redact_url_credentials(&v)
                    .unwrap_or_else(|| if db_sec { REDACTED.to_string() } else { v })
            } else if is_sec || (srv_sec && k == "SPAWN_SERVE_TOKEN") {
                REDACTED.to_string()
            } else {
                redact_url_credentials(&v).unwrap_or(v)
            };
            (k, red)
        })
        .collect()
}

pub fn redacted_config_for_display(cfg: &SpawnConfig) -> SpawnConfig {
    let mut out = cfg.clone();
    for slot in [&mut out.network.http_proxy, &mut out.network.https_proxy] {
        if let Some(r) = slot.as_deref().and_then(redact_url_credentials) {
            *slot = Some(r);
        }
    }
    out
}

pub fn effective_json_with(
    cfg: &SpawnConfig,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Value, String> {
    let env_map = redact_env_entries(cfg, resolve_env_entries_with(cfg, env)?);
    let origins: BTreeMap<_, _> = cfg
        .field_origins()
        .into_iter()
        .map(|(f, o)| (f, o.as_str()))
        .collect();
    Ok(json!({
        "schema_version": cfg.schema_version,
        "instance": {
            "name": cfg.instance.name,
            "data_dir": cfg.instance.data_dir,
            "default_repo": cfg.instance.default_repo,
            "derived_paths": cfg.derived_paths(),
        },
        "config": redacted_config_for_display(cfg),
        "origins": origins,
        "env": env_map,
    }))
}

#[derive(Debug, Clone, Serialize)]
struct CheckReport {
    ok: bool,
    config_path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    schema_version: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    instance: Option<Value>,
    warnings: Vec<String>,
    errors: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
struct FilesystemInfo {
    path: PathBuf,
    probed_path: PathBuf,
    filesystem: String,
    fs_type: String,
    mount_point: String,
    total_bytes: u64,
    used_bytes: u64,
    available_bytes: u64,
    on_root_filesystem: bool,
}

/// `(device, mount point, fs type)` of each `/proc/self/mountinfo` line.
fn mount_table() -> Vec<(String, PathBuf, String)> {
    let unescape = |f: &str| {
        f.replace("\\040", " ")
            .replace("\\011", "\t")
            .replace("\\012", "\n")
            .replace("\\134", "\\")
    };
    let text = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    text.lines()
        .filter_map(|line| {
            let (head, tail) = line.split_once(" - ")?;
            let mut t = tail.split(' ');
            let (fs_type, device) = (t.next()?.to_string(), unescape(t.next()?));
            Some((
                device,
                PathBuf::from(unescape(head.split(' ').nth(4)?)),
                fs_type,
            ))
        })
        .collect()
}

/// `(total, used, available)` bytes as `df` counts them.
fn space_of(path: &Path) -> Result<(u64, u64, u64), String> {
    let st = rustix::fs::statvfs(path).map_err(|e| format!("statvfs {}: {e}", path.display()))?;
    let unit = if st.f_frsize > 0 {
        st.f_frsize
    } else {
        st.f_bsize
    };
    let total = st.f_blocks.saturating_mul(unit);
    let used = total.saturating_sub(st.f_bfree.saturating_mul(unit));
    Ok((total, used, st.f_bavail.saturating_mul(unit)))
}

fn filesystem_info(path: &Path) -> Result<FilesystemInfo, String> {
    let probed = nearest_existing_ancestor(path);
    let real = fs::canonicalize(&probed).unwrap_or_else(|_| probed.clone());
    let (device, point, fs_type) = mount_table()
        .into_iter()
        .filter(|(_, point, _)| real.starts_with(point))
        .max_by_key(|(_, point, _)| point.components().count())
        .ok_or_else(|| format!("no mount holds {}", probed.display()))?;
    let (total_bytes, used_bytes, available_bytes) = space_of(&probed)?;
    Ok(FilesystemInfo {
        path: path.to_path_buf(),
        probed_path: probed,
        filesystem: device,
        fs_type,
        on_root_filesystem: point == Path::new("/"),
        mount_point: point.display().to_string(),
        total_bytes,
        used_bytes,
        available_bytes,
    })
}

fn other_persistent_mounts() -> Vec<String> {
    let mut mounts = Vec::new();
    for (_, point, fs_type) in mount_table() {
        let skip = point == Path::new("/")
            || ["/boot", "/dev", "/proc", "/sys", "/run"]
                .iter()
                .any(|p| point.starts_with(p))
            || ["tmpfs", "devtmpfs", "squashfs", "overlay"].contains(&fs_type.as_str())
            || space_of(&point).is_ok_and(|(total, _, _)| total == 0);
        let line = format!("{} ({fs_type})", point.display());
        if !skip && !mounts.contains(&line) {
            mounts.push(line);
        }
    }
    mounts
}

fn nearest_existing_ancestor(path: &Path) -> PathBuf {
    let mut cur = normalize_lexically(path);
    while !cur.exists() {
        match cur.parent() {
            Some(p) if !p.as_os_str().is_empty() => cur = p.to_path_buf(),
            _ => return PathBuf::from("/"),
        }
    }
    cur
}

fn path_writable(path: &Path) -> bool {
    rustix::fs::access(path, rustix::fs::Access::WRITE_OK).is_ok()
}

fn collect_config_warnings(cfg: &SpawnConfig, warnings: &mut Vec<String>) {
    let d = &cfg.instance.data_dir;
    if !d.exists() || d.is_dir() {
        let anchor = nearest_existing_ancestor(d);
        if !path_writable(&anchor) {
            warnings.push(format!(
                "data_dir anchor {} does not appear writable by current user",
                anchor.display()
            ));
        }
        if filesystem_info(d).is_ok_and(|i| i.on_root_filesystem) {
            let others = other_persistent_mounts();
            if !others.is_empty() {
                warnings.push(format!(
                    "data_dir {} sits on the '/' filesystem while dedicated mounts exist ({})",
                    d.display(),
                    others.join(", ")
                ));
            }
        }
    }
    if let Some(r) = cfg.instance.default_repo.as_ref().filter(|r| !r.exists()) {
        warnings.push(format!("default_repo {} does not exist yet", r.display()));
    }
    for s in cfg
        .sandbox
        .writable_mounts
        .iter()
        .flatten()
        .filter(|s| !s.host.exists())
    {
        warnings.push(format!(
            "writable mount host path {} does not exist yet",
            s.host.display()
        ));
    }
    for sec in [
        cfg.database.as_ref().and_then(|db| db.url.as_ref()),
        cfg.database.as_ref().and_then(|db| db.password.as_ref()),
        cfg.server.token.as_ref(),
    ]
    .into_iter()
    .flatten()
    {
        if let SecretRef::FromFile { from_file } = sec
            && let Ok(meta) = fs::symlink_metadata(from_file)
        {
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                warnings.push(format!(
                    "secret file {} must be a regular file (not a symlink)",
                    from_file.display()
                ));
            } else {
                let mode = meta.permissions().mode() & 0o7777;
                if mode != 0o400 && mode != 0o600 {
                    warnings.push(format!(
                        "secret file {} has permissions {:04o}; must be 0400 or 0600",
                        from_file.display(),
                        mode
                    ));
                }
            }
        }
    }
}

fn evaluate_config_check(path: &Path, env: &dyn Fn(&str) -> Option<String>) -> CheckReport {
    let (mut warnings, mut errors) = (Vec::new(), Vec::new());
    let cfg = match SpawnConfig::from_file_with(path, env) {
        Ok(c) => c,
        Err(e) => {
            return CheckReport {
                ok: false,
                config_path: path.to_path_buf(),
                schema_version: None,
                instance: None,
                warnings,
                errors: vec![e],
            };
        }
    };
    if cfg.instance.data_dir.exists() && !cfg.instance.data_dir.is_dir() {
        errors.push(format!(
            "[instance].data_dir {} exists and is not a directory",
            cfg.instance.data_dir.display()
        ));
    } else {
        let a = nearest_existing_ancestor(&cfg.instance.data_dir);
        if !a.is_dir() {
            errors.push(format!(
                "nearest ancestor {} of data_dir {} is not a directory",
                a.display(),
                cfg.instance.data_dir.display()
            ));
        }
    }
    if let Err(e) = resolve_env_entries_with(&cfg, env) {
        errors.push(e);
    }
    collect_config_warnings(&cfg, &mut warnings);
    CheckReport {
        ok: errors.is_empty(),
        config_path: path.to_path_buf(),
        schema_version: Some(cfg.schema_version),
        instance: Some(
            json!({ "name": cfg.instance.name, "data_dir": cfg.instance.data_dir, "derived_paths": cfg.derived_paths() }),
        ),
        warnings,
        errors,
    }
}

pub fn ensure_data_dirs(cfg: &SpawnConfig) -> Result<(), String> {
    let d = cfg.derived_paths();
    fs::create_dir_all(&cfg.instance.data_dir)
        .map_err(|e| format!("create data_dir {}: {e}", cfg.instance.data_dir.display()))?;
    for dir in [
        &d.workspaces,
        &d.cas,
        &d.transcripts,
        &d.agy_data_dir,
        &d.claude_data_dir,
        &d.tmp,
        &d.herdr,
        &d.xdg_config,
        &d.xdg_cache,
    ] {
        fs::create_dir_all(dir)
            .map_err(|e| format!("create derived directory {}: {e}", dir.display()))?;
    }
    Ok(())
}

pub fn exec_with_config(
    config_path: &Path,
    command: &str,
    rest: &[String],
    applied_env_key: &str,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<i32, String> {
    let cfg = SpawnConfig::from_file_with(config_path, env)?;
    let env_entries = resolve_env_entries_with(&cfg, env)?;
    if matches!(command, "loop" | "tick" | "serve" | "integrate" | "init-db") {
        ensure_data_dirs(&cfg)?;
    }
    let exe = std::env::current_exe()
        .map_err(|e| format!("locate current executable for --config re-exec: {e}"))?;
    let err = Command::new(exe)
        .arg(command)
        .args(rest)
        .envs(env_entries)
        .env("SPAWN_CONFIG", config_path)
        .env(applied_env_key, config_path)
        .exec();
    Err(format!(
        "re-exec with config {}: {err}",
        config_path.display()
    ))
}

struct ParsedCliFlags {
    config: Option<(PathBuf, ConfigOrigin)>,
    switches: BTreeSet<String>,
    values: BTreeMap<String, String>,
}

fn parse_config_flag(
    args: &[String],
    global_config: Option<&str>,
    switches_ok: &[&str],
    values_ok: &[&str],
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<ParsedCliFlags, String> {
    let (mut switches, mut values) = (BTreeSet::new(), BTreeMap::new());
    let mut it = args.iter().peekable();
    while let Some(arg) = it.next() {
        if let Some((f, v)) = arg
            .strip_prefix("--config=")
            .map(|v| ("--config", v))
            .or_else(|| arg.strip_prefix("-c=").map(|v| ("-c", v)))
        {
            if v.is_empty() {
                return Err(format!("{f} needs a value"));
            }
            values.insert("config".to_string(), v.to_string());
        } else if arg == "--config" || arg == "-c" {
            let v = it.next().ok_or_else(|| format!("{arg} needs a value"))?;
            if v.starts_with("--") {
                return Err(format!("{arg} needs a value, found {v}"));
            }
            values.insert("config".to_string(), v.clone());
        } else if let Some(name) = arg.strip_prefix("--") {
            if switches_ok.contains(&name) {
                if let Some(n) = it.peek()
                    && !n.starts_with('-')
                {
                    return Err(format!("--{name} takes no value, found {n}"));
                }
                switches.insert(name.to_string());
            } else if values_ok.contains(&name) {
                let v = it.next().ok_or_else(|| format!("--{name} needs a value"))?;
                if v.starts_with("--") {
                    return Err(format!("--{name} needs a value, found {v}"));
                }
                values.insert(name.to_string(), v.clone());
            } else {
                return Err(format!("unknown flag --{name}"));
            }
        } else {
            return Err(format!("unexpected argument {arg}"));
        }
    }
    let config = values
        .get("config")
        .map(|v| (PathBuf::from(v), ConfigOrigin::Flag))
        .or_else(|| global_config.map(|v| (PathBuf::from(v), ConfigOrigin::Flag)))
        .or_else(|| {
            env("SPAWN_CONFIG")
                .filter(|v| !v.is_empty())
                .map(|v| (PathBuf::from(v), ConfigOrigin::Env))
        });
    Ok(ParsedCliFlags {
        config,
        switches,
        values,
    })
}

pub(crate) fn print_json(label: &str, v: &impl Serialize) -> Result<(), String> {
    println!(
        "{}",
        serde_json::to_string_pretty(v).map_err(|e| format!("serialize {label}: {e}"))?
    );
    Ok(())
}

fn req_cfg(p: &ParsedCliFlags) -> Result<&Path, String> {
    p.config
        .as_ref()
        .map(|(p, _)| p.as_path())
        .ok_or_else(|| "missing config path: pass --config <path> or set SPAWN_CONFIG".to_string())
}

pub fn config_command(
    global_config: Option<&str>,
    rest: &[String],
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<i32, String> {
    let Some((verb, args)) = rest.split_first() else {
        return Err(CONFIG_USAGE.to_string());
    };
    match verb.as_str() {
        "check" => {
            let p = parse_config_flag(args, global_config, &["json"], &[], env)?;
            let r = evaluate_config_check(req_cfg(&p)?, env);
            if p.switches.contains("json") {
                print_json("config check report", &r)?;
                return Ok(i32::from(!r.ok));
            }
            for w in &r.warnings {
                eprintln!("warning: {w}");
            }
            if r.ok {
                println!("spawn config check: OK ({})", r.config_path.display());
                Ok(0)
            } else {
                Err(r.errors.join("; "))
            }
        }
        "effective" => {
            let p = parse_config_flag(args, global_config, &["json"], &[], env)?;
            let cfg = SpawnConfig::from_file_with(req_cfg(&p)?, env)?;
            let eff = effective_json_with(&cfg, env)?;
            if p.switches.contains("json") {
                print_json("effective config", &eff)?;
            } else {
                println!(
                    "instance: {} ({})",
                    cfg.instance.name,
                    cfg.instance.data_dir.display()
                );
                for (k, v) in eff["env"].as_object().into_iter().flatten() {
                    println!("{k}={}", v.as_str().unwrap_or_default());
                }
            }
            Ok(0)
        }
        "init" => cmd_config_init(args, env),
        "docker-plan" => cmd_config_docker_plan(global_config, args, env),
        other => Err(format!(
            "unknown `spawn config` verb {other:?}\n{CONFIG_USAGE}"
        )),
    }
}

fn cmd_config_init(args: &[String], env: &dyn Fn(&str) -> Option<String>) -> Result<i32, String> {
    let p = parse_config_flag(
        args,
        None,
        &["from-host"],
        &["data-dir", "name", "output"],
        env,
    )?;
    let data_dir = PathBuf::from(
        p.values
            .get("data-dir")
            .ok_or_else(|| "--data-dir <dir> is required".to_string())?,
    );
    validate_data_dir(&data_dir, env("HOME").as_deref())?;
    let name = p
        .values
        .get("name")
        .cloned()
        .unwrap_or_else(default_instance_name);
    let toml_text = render_init_toml(&name, &data_dir, p.switches.contains("from-host"), env);
    SpawnConfig::from_toml_str_with(&toml_text, env)?;
    if let Some(output) = p.values.get("output") {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        let out = Path::new(output);
        if let Some(par) = out.parent().filter(|d| !d.as_os_str().is_empty()) {
            fs::create_dir_all(par).map_err(|e| format!("create parent {}: {e}", par.display()))?;
        }
        let flags = rustix::fs::OFlags::NOFOLLOW.bits().cast_signed();
        let mut file = match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(flags)
            .open(out)
        {
            Ok(f) => f,
            Err(e) => {
                if e.kind() == std::io::ErrorKind::AlreadyExists
                    || fs::symlink_metadata(out).is_ok()
                {
                    return Err(format!(
                        "refusing to overwrite existing config file {}",
                        out.display()
                    ));
                }
                return Err(format!("write {}: {e}", out.display()));
            }
        };
        file.write_all(toml_text.as_bytes())
            .map_err(|e| format!("write {}: {e}", out.display()))?;
        println!("wrote {}", out.display());
    } else {
        print!("{toml_text}");
    }
    Ok(0)
}

fn esc_toml(raw: &str) -> String {
    raw.replace('\\', "\\\\").replace('"', "\\\"")
}

fn find_program_common(name: &str, env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let mut dirs: Vec<String> = env("PATH")
        .map(|p| {
            p.split(':')
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let mut add = |d: String| {
        if !dirs.contains(&d) {
            dirs.push(d);
        }
    };
    add("/data00/spawn-toolchain/bin".to_string());
    if let Some(h) = env("HOME") {
        for rel in [".local/bin", ".cargo/bin"] {
            add(PathBuf::from(&h).join(rel).display().to_string());
        }
    }
    find_program_in_paths(name, &dirs)
}

fn render_init_toml(
    name: &str,
    data_dir: &Path,
    from_host: bool,
    env: &dyn Fn(&str) -> Option<String>,
) -> String {
    let (dir_e, name_e) = (esc_toml(&data_dir.display().to_string()), esc_toml(name));
    if !from_host {
        return format!(
            "schema_version = 1\n\n[instance]\nname = \"{name_e}\"\ndata_dir = \"{dir_e}\"\n# default_repo = \"/path/to/repo.git\"\n\n\
# [database]\n# host = \"127.0.0.1\"\n# port = 5432\n# name = \"spawn\"\n# user = \"spawn\"\n# password = {{ from_env = \"SPAWN_PG_PASSWORD\" }}\n\
# # Or full URL from secret ref (never plaintext):\n# # url = {{ from_file = \"/etc/spawn/database.url\" }}\n\n\
[server]\nlisten = \"127.0.0.1:8787\"\nauth = \"local-open\"\n# token = {{ from_file = \"/etc/spawn/serve.token\" }}\n\n\
[storage]\nworkspace_backend = \"d6\"\ncanonical_mount = \"/workspace\"\n\n\
[terminal]\nbackend = \"herdr\"\n# session = \"spawn-{name_e}\"\ntoolchain_paths = []\n\n\
[sandbox]\nmode = \"required\"\nhome_isolation = \"whitelist\"\nauto_approve = \"startup\"\nwritable_mounts = []\n\n\
[engines.claude]\nenabled = true\n\n\
# [engines.agy]\n# enabled = true\n# default_model = \"gemini-2.5-pro\"\n# auth_source = \"~/.gemini/antigravity-cli\"\n# isolate_workers = true\n# isolate_brain = true\n"
        );
    }
    let bwrap = spawn_host::probe_bwrap("bwrap", &spawn_host::ViewConfig::from_env(env));
    let mode = if matches!(bwrap, spawn_host::BwrapCapability::BlockedInContainer(_)) {
        "container"
    } else {
        "required"
    };
    let mut tc = Vec::new();
    for tool in ["git", "spawn-hc", "bwrap", "claude", "agy"] {
        if let Some(par) =
            find_program_common(tool, env).and_then(|f| f.parent().map(Path::to_path_buf))
        {
            let s = par.display().to_string();
            if !matches!(
                s.as_str(),
                "/usr/bin" | "/bin" | "/usr/local/bin" | "/usr/sbin" | "/sbin"
            ) && !tc.contains(&s)
            {
                tc.push(s);
            }
        }
    }
    let tc_toml = tc
        .iter()
        .map(|d| format!("\"{}\"", esc_toml(d)))
        .collect::<Vec<_>>()
        .join(", ");
    let has_agy = find_program_common("agy", env).is_some()
        || env("HOME").is_some_and(|h| Path::new(&h).join(".gemini/antigravity-cli").is_dir());
    let cl_sbx = matches!(bwrap, spawn_host::BwrapCapability::Ready) || mode == "container";
    let pfx = if has_agy { "" } else { "# " };
    format!(
        "schema_version = 1\n\n[instance]\nname = \"{name_e}\"\ndata_dir = \"{dir_e}\"\n\n\
[server]\nlisten = \"127.0.0.1:8787\"\nauth = \"local-open\"\n\n\
[storage]\nworkspace_backend = \"d6\"\ncanonical_mount = \"/workspace\"\n\n\
[terminal]\nbackend = \"herdr\"\ntoolchain_paths = [{tc_toml}]\n\n\
[sandbox]\nmode = \"{mode}\"\nhome_isolation = \"whitelist\"\ninherit_host = \"auto\"\nauto_approve = \"startup\"\nwritable_mounts = []\n\n\
[engines.claude]\nenabled = true\nsandbox = {cl_sbx}\n\n\
{pfx}[engines.agy]\n{pfx}enabled = true\n{pfx}auth_source = \"~/.gemini/antigravity-cli\"\n{pfx}isolate_workers = true\n{pfx}isolate_brain = true\n"
    )
}

struct HostInheritScan {
    home: Option<PathBuf>,
    safe_dirs: Vec<(String, PathBuf)>,
    safe_files: Vec<(String, PathBuf)>,
    gitconfig: Option<PathBuf>,
    skipped: Vec<Value>,
}

fn scan_host_inherit(env: &dyn Fn(&str) -> Option<String>) -> HostInheritScan {
    let home = env("HOME").map(PathBuf::from).filter(|p| p.is_absolute());
    let mut scan = HostInheritScan {
        home: home.clone(),
        safe_dirs: Vec::new(),
        safe_files: Vec::new(),
        gitconfig: None,
        skipped: Vec::new(),
    };
    let Some(hd) = home.as_deref().filter(|p| p.is_dir()) else {
        return scan;
    };
    for rel in HOST_SAFE_DIRS.split_whitespace() {
        let p = hd.join(rel);
        if p.is_dir() {
            scan.safe_dirs.push((rel.to_string(), p));
        }
    }
    for rel in HOST_SAFE_FILES.split_whitespace() {
        let p = hd.join(rel);
        if p.is_file() {
            scan.safe_files.push((rel.to_string(), p));
        }
    }
    let gc = hd.join(".gitconfig");
    if gc.is_file() {
        match fs::read_to_string(&gc) {
            Ok(t) if spawn_host::engine_view::gitconfig_has_no_inline_secrets(&t) => {
                scan.gitconfig = Some(gc);
            }
            Ok(_) => scan.skipped.push(
                json!({ "path": gc, "reason": "contains inline credentials or auth headers" }),
            ),
            Err(e) => scan
                .skipped
                .push(json!({ "path": gc, "reason": format!("unreadable: {e}") })),
        }
    }
    scan
}

fn shell_quote(arg: &str) -> String {
    if !arg.is_empty()
        && arg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:=,@+".contains(c))
    {
        arg.to_string()
    } else {
        format!("'{}'", arg.replace('\'', "'\"'\"'"))
    }
}

fn cmd_config_docker_plan(
    global_config: Option<&str>,
    rest: &[String],
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<i32, String> {
    let parsed = parse_config_flag(rest, global_config, &["json"], &["data-dir", "image"], env)?;
    let loaded = parsed
        .config
        .as_ref()
        .map(|(p, _)| SpawnConfig::from_file_with(p, env))
        .transpose()?;
    let data_dir = parsed
        .values
        .get("data-dir")
        .map(PathBuf::from)
        .or_else(|| loaded.as_ref().map(|c| c.instance.data_dir.clone()))
        .ok_or_else(|| "missing data_dir: pass --config <path> or --data-dir <dir>".to_string())?;
    validate_data_dir(&data_dir, env("HOME").as_deref())?;
    let image = parsed
        .values
        .get("image")
        .map_or("spawn:latest", String::as_str);
    let repo = loaded
        .as_ref()
        .and_then(|c| c.instance.default_repo.as_deref());
    let cfg_path = parsed.config.as_ref().map(|(p, _)| p.as_path());
    let (plan, cmd_str) = build_docker_plan(&data_dir, image, repo, cfg_path, env);
    if parsed.switches.contains("json") {
        print_json("docker plan", &plan)?;
    } else {
        println!("{cmd_str}");
    }
    Ok(0)
}

fn build_docker_plan(
    data_dir: &Path,
    image: &str,
    repo: Option<&Path>,
    cfg_path: Option<&Path>,
    env: &dyn Fn(&str) -> Option<String>,
) -> (Value, String) {
    let scan = scan_host_inherit(env);
    let chome = Path::new("/home/spawn");
    let mut ro: Vec<(String, String)> = scan
        .safe_dirs
        .iter()
        .chain(&scan.safe_files)
        .map(|(r, p)| (p.display().to_string(), chome.join(r).display().to_string()))
        .collect();
    if let Some(gc) = &scan.gitconfig {
        ro.push((
            gc.display().to_string(),
            chome.join(".gitconfig").display().to_string(),
        ));
    }
    if let Some(cp) = cfg_path {
        ro.push((
            cp.display().to_string(),
            "/etc/spawn/spawn.toml".to_string(),
        ));
    }
    let mut rw = vec![(data_dir.display().to_string(), "/var/lib/spawn".to_string())];
    if let Some(rp) = repo {
        rw.push((rp.display().to_string(), "/repo".to_string()));
    }
    let mut denv = BTreeMap::from([
        ("SPAWN_ENGINE_VIEW".to_string(), "container".to_string()),
        ("SPAWN_SANDBOX_INHERIT_HOST".to_string(), "auto".to_string()),
        ("SPAWN_TERMINAL_BACKEND".to_string(), "herdr".to_string()),
    ]);
    if cfg_path.is_some() {
        denv.insert(
            "SPAWN_CONFIG".to_string(),
            "/etc/spawn/spawn.toml".to_string(),
        );
    }
    if repo.is_some() {
        denv.insert("SPAWN_GIT_REPO".to_string(), "/repo".to_string());
    }
    for v in [
        "http_proxy",
        "https_proxy",
        "no_proxy",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "NO_PROXY",
    ] {
        if let Some(val) = env(v).filter(|s| !s.is_empty() && !url_has_userinfo(s)) {
            denv.insert(v.to_string(), val);
        }
    }
    let mut toks: Vec<String> = ["docker", "run", "--rm", "-i"].map(str::to_string).to_vec();
    for (k, v) in &denv {
        toks.extend(["-e".to_string(), format!("{k}={v}")]);
    }
    for (mode, ms) in [("rw", &rw), ("ro", &ro)] {
        for (s, d) in ms {
            toks.extend(["-v".to_string(), format!("{s}:{d}:{mode}")]);
        }
    }
    toks.extend([
        image.to_string(),
        "doctor".to_string(),
        "--json".to_string(),
    ]);
    let cmd_str = toks
        .iter()
        .map(|t| shell_quote(t))
        .collect::<Vec<_>>()
        .join(" ");
    let fmt_m = |ms: &[(String, String)], mode: &str| {
        ms.iter()
            .map(|(s, d)| json!({ "host": s, "container": d, "mode": mode }))
            .collect::<Vec<_>>()
    };
    let plan = json!({
        "ok": true, "image": image, "data_dir": data_dir, "repo": repo, "env": denv,
        "writable_mounts": fmt_m(&rw, "rw"), "readonly_mounts": fmt_m(&ro, "ro"),
        "skipped_host_paths": scan.skipped, "docker_command": cmd_str,
    });
    (plan, cmd_str)
}

pub fn doctor_command(
    global_config: Option<&str>,
    rest: &[String],
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<i32, String> {
    let parsed = parse_config_flag(rest, global_config, &["json"], &["root"], env)?;
    let loaded = parsed
        .config
        .as_ref()
        .map(|(p, _)| SpawnConfig::from_file_with(p, env))
        .transpose()?;
    let explicit_root = parsed.values.get("root").map(PathBuf::from);
    let (probe_root, probe_origin) = if let Some(r) = explicit_root.as_deref() {
        (nearest_existing_ancestor(r), ConfigOrigin::Flag)
    } else if let Some(c) = loaded.as_ref() {
        let ws = c.derived_paths().workspaces;
        (
            if ws.is_dir() {
                ws
            } else {
                nearest_existing_ancestor(&c.instance.data_dir)
            },
            ConfigOrigin::File,
        )
    } else if let Some(ws) = env("SPAWN_WORKSPACE_ROOT").filter(|s| !s.is_empty()) {
        (nearest_existing_ancestor(Path::new(&ws)), ConfigOrigin::Env)
    } else {
        (std::env::temp_dir(), ConfigOrigin::Default)
    };
    let report = build_doctor_report(
        parsed.config.as_ref().map(|(p, o)| (p.as_path(), *o)),
        (&probe_root, probe_origin),
        explicit_root.as_deref(),
        loaded.as_ref(),
        env,
    );
    if parsed.switches.contains("json") {
        print_json("doctor report", &report)?;
    } else {
        print_doctor_human(&report);
    }
    Ok(0)
}

fn find_archive_mask_tool() -> Option<PathBuf> {
    let mut cands = vec![PathBuf::from(
        "/usr/local/lib/spawn/redact/emit-locations.py",
    )];
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        cands.push(dir.join("../lib/spawn/redact/emit-locations.py"));
        cands.extend(
            dir.ancestors()
                .take(5)
                .map(|a| a.join("scripts/redact/emit-locations.py")),
        );
    }
    cands.into_iter().find(|p| p.is_file())
}

fn build_doctor_report(
    config: Option<(&Path, ConfigOrigin)>,
    (probe_root, probe_origin): (&Path, ConfigOrigin),
    explicit_root: Option<&Path>,
    loaded: Option<&SpawnConfig>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Value {
    let tc = loaded
        .and_then(|c| c.terminal.toolchain_paths.clone())
        .unwrap_or_default();
    let kernel = match fs::read_to_string("/proc/sys/kernel/osrelease") {
        Ok(t) => json!({ "ok": !t.trim().is_empty(), "release": t.trim() }),
        Err(e) => json!({ "ok": false, "error": format!("read /proc/sys/kernel/osrelease: {e}") }),
    };
    let (git, mut herdr, bwrap, zstd) = (
        probe_git(&tc),
        probe_tool("spawn-hc", &tc),
        probe_tool("bwrap", &tc),
        probe_tool("zstd", &tc),
    );
    herdr["expected_generation"] = json!(spawn_host::herdr_core::EXPECTED_GENERATION);
    let ctr = spawn_host::detect_container(env("container").as_deref());
    let bwrap_prog = bwrap["program"]
        .as_str()
        .filter(|_| jbool(&bwrap, "installed"))
        .unwrap_or("bwrap");
    let bwrap_cap =
        match spawn_host::probe_bwrap(bwrap_prog, &spawn_host::ViewConfig::from_env(env)) {
            spawn_host::BwrapCapability::Ready => json!({ "status": "ready" }),
            spawn_host::BwrapCapability::BlockedInContainer(r) => {
                json!({ "status": "blocked_in_container", "reason": r })
            }
            spawn_host::BwrapCapability::Unavailable(r) => {
                json!({ "status": "unavailable", "reason": r })
            }
        };
    let data_target = explicit_root
        .or_else(|| loaded.map(|c| c.instance.data_dir.as_path()))
        .unwrap_or_else(|| Path::new("/"));
    let (data_fs, other_mounts) = (filesystem_info(data_target).ok(), other_persistent_mounts());
    let mut warnings = Vec::new();
    if let Some(c) = loaded {
        collect_config_warnings(c, &mut warnings);
    } else if data_fs.as_ref().is_some_and(|i| i.on_root_filesystem) && !other_mounts.is_empty() {
        warnings.push(format!(
            "target path {} sits on the '/' filesystem while dedicated mounts exist ({})",
            data_target.display(),
            other_mounts.join(", ")
        ));
    }
    let ws_root = explicit_root
        .map(Path::to_path_buf)
        .or_else(|| loaded.map(|c| c.derived_paths().workspaces))
        .or_else(|| {
            env("SPAWN_WORKSPACE_ROOT")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
        });
    let (caches, w1) = probe_shared_build_caches_with(ws_root.as_deref(), env);
    let (endpoints, w2) = probe_model_endpoints_with(env, &spawn_jev::probe_http_endpoint);
    let (claude_cfg, w3) = probe_claude_config_with(env, loaded);
    warnings.extend(w1.into_iter().chain(w2).chain(w3));
    let scan = scan_host_inherit(env);
    let pairs = |v: &[(String, PathBuf)]| {
        v.iter()
            .map(|(r, p)| json!({ "rel": r, "path": p }))
            .collect::<Vec<_>>()
    };
    let mask_found = find_archive_mask_tool();
    let storage = if !probe_root.is_dir() {
        json!({ "probed": false, "path": probe_root, "reason": "probe directory does not exist" })
    } else if !path_writable(probe_root) {
        json!({ "probed": false, "path": probe_root, "reason": "probe directory is not writable by current user" })
    } else {
        json!({ "probed": true, "path": probe_root, "reflink_supported": spawn_host::reflink_supported(probe_root) })
    };
    json!({
        "ok": jbool(&git, "ok") && jbool(&kernel, "ok"),
        "config_path": config.map(|(p, _)| p),
        "config_path_origin": config.map(|(_, o)| o.as_str()),
        "probe_root": probe_root, "probe_root_origin": probe_origin.as_str(), "kernel": kernel,
        "tools": { "git": git, "herdr": herdr, "bwrap": bwrap, "zstd": zstd },
        "container": { "in_container": ctr.in_container, "runtime": ctr.runtime, "signals": ctr.signals },
        "bwrap_capability": bwrap_cap,
        "host_inherit": { "home": scan.home, "safe_dirs": pairs(&scan.safe_dirs), "safe_files": pairs(&scan.safe_files), "gitconfig": scan.gitconfig, "skipped": scan.skipped },
        "archive_mask_tool": { "available": mask_found.is_some(), "path": mask_found },
        "filesystems": { "root": filesystem_info(Path::new("/")).ok(), "target": data_fs, "other_mounts": other_mounts },
        "storage_probes": storage, "shared_build_caches": caches, "model_endpoints": endpoints, "claude_config": claude_cfg, "warnings": warnings,
    })
}

fn jstr<'a>(v: &'a Value, k: &str, d: &'a str) -> &'a str {
    v[k].as_str().unwrap_or(d)
}
fn jbool(v: &Value, k: &str) -> bool {
    v[k].as_bool().unwrap_or(false)
}

fn probe_tool(name: &str, tc: &[String]) -> Value {
    let prog = find_program_in_paths(name, tc).unwrap_or_else(|| PathBuf::from(name));
    let res = Command::new(&prog)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("{}: {e}", prog.display()))
        .and_then(|o| {
            let (so, se) = (
                String::from_utf8_lossy(&o.stdout).trim().to_string(),
                String::from_utf8_lossy(&o.stderr).trim().to_string(),
            );
            if o.status.success() {
                Ok(if so.is_empty() { se } else { so })
            } else {
                Err(format!(
                    "exit {}: {}",
                    o.status,
                    if se.is_empty() { so } else { se }
                ))
            }
        });
    match res {
        Ok(raw) => json!({ "installed": true, "ok": true, "program": prog, "version": raw }),
        Err(error) => json!({ "installed": false, "ok": false, "program": prog, "error": error }),
    }
}

fn probe_git(tc: &[String]) -> Value {
    let mut v = probe_tool("git", tc);
    if let Some(raw) = v["version"].as_str().map(str::to_string) {
        let ver = raw.trim().strip_prefix("git version ").and_then(|s| {
            let mut p = s.split(['.', ' ']);
            Some((
                p.next()?.parse::<u32>().ok()?,
                p.next()?.parse::<u32>().ok()?,
            ))
        });
        let ok = ver.is_some_and(|x| x >= MIN_GIT);
        v["ok"] = json!(ok);
        v["min_required"] = json!(format!("{}.{}", MIN_GIT.0, MIN_GIT.1));
        v["reason"] = json!((!ok).then(|| format!(
            "requires git {}.{} or later (for --attr-source)",
            MIN_GIT.0, MIN_GIT.1
        )));
    }
    v
}

fn validate_doctor_cache_dir(raw: &str, var: &str, home: Option<&str>) -> Result<PathBuf, String> {
    let t = raw.trim();
    if t.is_empty() || t.chars().any(char::is_control) {
        return Err(format!("{var} must be a non-empty clean path, not {raw:?}"));
    }
    let norm = validate_abs_dir(Path::new(t), var, false, home, SENSITIVE_SUBTREES, false)?;
    reject_system_path(&norm, var, home, SENSITIVE_SUBTREES, false, true)?;
    if let Ok(canon) = fs::canonicalize(&norm) {
        reject_system_path(&canon, var, home, SENSITIVE_SUBTREES, false, true)?;
    }
    Ok(norm)
}

fn resolve_doctor_shared_build_cache(
    lookup: &dyn Fn(&str) -> Option<String>,
    ws_root: Option<&Path>,
) -> Result<Option<PathBuf>, String> {
    let toggle = match lookup("SPAWN_SHARED_BUILD_CACHES")
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        None => None,
        Some(v) => match v.to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Some(true),
            "0" | "false" | "no" | "off" => Some(false),
            _ => {
                return Err(format!(
                    "SPAWN_SHARED_BUILD_CACHES={v:?} must be 1|true|yes|on or 0|false|no|off"
                ));
            }
        },
    };
    if toggle == Some(false) {
        return Ok(None);
    }
    let home = lookup("HOME");
    if let Some(dir) = lookup("SPAWN_SHARED_BUILD_CACHE_DIR")
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
    {
        return validate_doctor_cache_dir(&dir, "SPAWN_SHARED_BUILD_CACHE_DIR", home.as_deref())
            .map(Some);
    }
    if toggle == Some(true) {
        let ws = ws_root.ok_or_else(|| "SPAWN_SHARED_BUILD_CACHES=1 requires a workspace root (set --root / SPAWN_WORKSPACE_ROOT or SPAWN_SHARED_BUILD_CACHE_DIR)".to_string())?;
        let norm = normalize_lexically(ws);
        if !ws.is_absolute() || has_parent_dir(ws) || norm == Path::new("/") {
            return Err(format!(
                "SPAWN_SHARED_BUILD_CACHES requires a valid non-root workspace path, not {:?}",
                ws.display()
            ));
        }
        return validate_doctor_cache_dir(
            &norm.join(".caches").display().to_string(),
            "SPAWN_SHARED_BUILD_CACHES",
            home.as_deref(),
        )
        .map(Some);
    }
    Ok(None)
}

fn probe_shared_build_caches_with(
    ws_root: Option<&Path>,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> (Value, Vec<String>) {
    let mk = |en: bool, st: &str, p: Option<String>, ex: bool, wr: bool, err: Option<String>| json!({ "enabled": en, "status": st, "path": p, "exists": ex, "writable": wr, "managed_env_vars": SHARED_CACHE_VARS, "error": err });
    match resolve_doctor_shared_build_cache(lookup, ws_root) {
        Ok(None) => (mk(false, "disabled", None, false, false, None), Vec::new()),
        Ok(Some(path)) => {
            let (exists, is_dir) = (fs::symlink_metadata(&path).is_ok(), path.is_dir());
            let writable = if is_dir {
                path_writable(&path)
            } else if exists {
                false
            } else {
                let a = nearest_existing_ancestor(&path);
                a.is_dir() && path_writable(&a)
            };
            let mut w = Vec::new();
            let status = if exists && !is_dir {
                w.push(format!(
                    "shared build cache path {} exists and is not a directory",
                    path.display()
                ));
                "not_a_directory"
            } else if writable {
                "ok"
            } else {
                w.push(format!(
                    "shared build cache path {} is not writable by current user",
                    path.display()
                ));
                "not_writable"
            };
            (
                mk(
                    true,
                    status,
                    Some(path.display().to_string()),
                    exists,
                    writable,
                    None,
                ),
                w,
            )
        }
        Err(e) => {
            let red = spawn_core::redact::redact(&e);
            let san = if has_secret_marker(&red) {
                REDACTED.to_string()
            } else {
                red
            };
            let w = vec![format!("shared build caches configuration invalid: {san}")];
            (mk(false, "invalid", None, false, false, Some(san)), w)
        }
    }
}

fn print_doctor_human(r: &Value) {
    println!("kernel: {}", jstr(&r["kernel"], "release", "unknown"));
    for tool in ["git", "herdr", "bwrap", "zstd"] {
        let e = &r["tools"][tool];
        if jbool(e, "installed") {
            println!(
                "{tool}: {} ({})",
                if jbool(e, "ok") { "ok" } else { "warn" },
                jstr(e, "version", "")
            );
        } else {
            println!("{tool}: missing ({})", jstr(e, "error", ""));
        }
    }
    println!(
        "container: {} (runtime={})",
        jbool(&r["container"], "in_container"),
        jstr(&r["container"], "runtime", "none")
    );
    println!(
        "bwrap_capability: {}",
        jstr(&r["bwrap_capability"], "status", "unknown")
    );
    let dirs = r["host_inherit"]["safe_dirs"]
        .as_array()
        .map_or(0, Vec::len);
    println!(
        "host_inherit: safe_dirs={dirs}, gitconfig_safe={}",
        !r["host_inherit"]["gitconfig"].is_null()
    );
    println!(
        "archive_mask_tool: available={}",
        jbool(&r["archive_mask_tool"], "available")
    );
    println!(
        "storage ({}): reflink={}",
        jstr(&r["storage_probes"], "path", "unknown"),
        r["storage_probes"]["reflink_supported"]
    );
    let c = &r["shared_build_caches"];
    let cst = jstr(c, "status", "disabled");
    let vars = c["managed_env_vars"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(",")
        })
        .unwrap_or_default();
    if jbool(c, "enabled") {
        println!(
            "shared_build_caches: {cst} (path={}, exists={}, writable={}, vars={vars})",
            jstr(c, "path", "<none>"),
            jbool(c, "exists"),
            jbool(c, "writable")
        );
    } else if cst == "invalid" {
        println!(
            "shared_build_caches: invalid ({}, vars={vars})",
            jstr(c, "error", "invalid configuration")
        );
    } else {
        println!("shared_build_caches: disabled (vars={vars})");
    }
    print_doctor_endpoints(&r["model_endpoints"], &r["claude_config"]);
    for w in r["warnings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        eprintln!("warning: {w}");
    }
}

fn print_doctor_endpoints(eps: &Value, cc: &Value) {
    println!(
        "model_endpoints: preflight={}",
        jstr(eps, "preflight_mode", "warn")
    );
    for slot in ["model_relay", "judge"] {
        let e = &eps[slot];
        let st = jstr(e, "status", "not_configured");
        let lat = e["latency_ms"]
            .as_u64()
            .map_or_else(|| "unknown".to_string(), |ms| ms.to_string());
        match st {
            "not_configured" => println!("  {slot}: not_configured"),
            "ok" => println!(
                "  {slot}: ok (target={}, latency_ms={lat})",
                jstr(e, "target", "unknown")
            ),
            _ => {
                println!(
                    "  {slot}: {st} (target={}, latency_ms={lat}, detail={})",
                    jstr(e, "target", "<invalid-endpoint>"),
                    jstr(e, "detail", "unreachable")
                );
                if let Some(h) = e["remediation"].as_str() {
                    println!("    remediation: {h}");
                }
            }
        }
    }
    let sl = &eps["model_slots"];
    println!(
        "  model_slots: default={}, cheap={}, small={}",
        jstr(sl, "default", "<unset>"),
        jstr(sl, "cheap", "<unset>"),
        jstr(sl, "small", "<unset>")
    );
    let sj = if jbool(cc, "settings_json_present") {
        "present"
    } else {
        "missing"
    };
    println!(
        "claude_config: source={}, path={}, isolated={}, settings_json={sj}",
        jstr(cc, "source", "unknown"),
        jstr(cc, "path", "unknown"),
        jbool(cc, "isolated")
    );
}

fn is_disabled_ep(raw: &str) -> bool {
    let t = raw.trim();
    t.is_empty() || t.eq_ignore_ascii_case("off") || t.eq_ignore_ascii_case("stub")
}

fn probe_single_endpoint(
    slot: &str,
    env_var: &str,
    raw_url: Option<String>,
    probe: &dyn Fn(&str, std::time::Duration) -> spawn_jev::EndpointHealth,
) -> (Value, Option<String>) {
    let mk = |st: &str,
              tgt: Option<&str>,
              hs: Option<u16>,
              lat: Option<u64>,
              det: Option<&str>,
              rem: Option<&str>| {
        json!({ "env_var": env_var, "status": st, "target": tgt, "http_status": hs, "latency_ms": lat, "detail": det, "remediation": rem })
    };
    let Some(url) = raw_url
        .map(|s| s.trim().to_string())
        .filter(|s| !is_disabled_ep(s))
    else {
        return (mk("not_configured", None, None, None, None, None), None);
    };
    let h = probe(&url, spawn_jev::DEFAULT_PROBE_TIMEOUT);
    if h.status.is_ok() {
        return (
            mk(
                "ok",
                Some(&h.target),
                h.http_status,
                Some(h.latency_ms),
                None,
                None,
            ),
            None,
        );
    }
    let det = h.detail.as_deref().unwrap_or("endpoint unreachable");
    let rem = if slot == "model_relay" {
        format!(
            "Start spawn-model-relay on {} or set {env_var}=off if engines do not require the relay; if SPAWN_CHEAP_MODEL uses this relay, startup preflight falls back to the direct/default path unless SPAWN_MODEL_PREFLIGHT=strict.",
            h.target
        )
    } else {
        format!(
            "Start spawn-jev-relay on {} or set {env_var}=off to run the Observer with deterministic rules only.",
            h.target
        )
    };
    let w = format!(
        "model endpoint {slot} ({env_var}) at {} is unreachable: {det}",
        h.target
    );
    (
        mk(
            "unreachable",
            Some(&h.target),
            h.http_status,
            Some(h.latency_ms),
            Some(det),
            Some(&rem),
        ),
        Some(w),
    )
}

/// Trimmed absolute directory path without trailing slashes, or `None` when relative.
pub(crate) fn clean_abs_dir(raw: &str) -> Option<String> {
    let t = raw.trim();
    t.starts_with('/').then(|| {
        let c = t.trim_end_matches('/');
        if c.is_empty() {
            "/".to_string()
        } else {
            c.to_string()
        }
    })
}

fn probe_claude_config_with(
    lookup: &dyn Fn(&str) -> Option<String>,
    cfg: Option<&SpawnConfig>,
) -> (Value, Vec<String>) {
    let mut warnings = Vec::new();
    let cdir = |k: &str, no_root: bool| {
        lookup(k)
            .as_deref()
            .and_then(clean_abs_dir)
            .filter(|d| !no_root || d != "/")
    };
    let from_env = lookup("SPAWN_CLAUDE_CONFIG_DIR")
        .map(|d| d.trim().to_string())
        .filter(|d| !d.is_empty());
    let from_toml = cfg
        .and_then(|c| c.engines.claude.as_ref())
        .filter(|c| c.enabled)
        .and_then(|c| c.config_dir.as_ref());
    let (source, dir, isolated) = match from_env {
        Some(d) if d.eq_ignore_ascii_case("inherit") || d.eq_ignore_ascii_case("host") => {
            let hd =
                cdir("HOME", false).map(|h| PathBuf::from(h.trim_end_matches('/')).join(".claude"));
            warnings.push(format!("SPAWN_CLAUDE_CONFIG_DIR={d} disables default config isolation: engines use host {} and can drift with host settings.json edits", hd.as_deref().unwrap_or(Path::new("~/.claude")).display()));
            ("inherit", hd, false)
        }
        Some(d) if d.starts_with('/') => (
            "SPAWN_CLAUDE_CONFIG_DIR",
            Some(PathBuf::from(clean_abs_dir(&d).unwrap_or(d))),
            true,
        ),
        Some(d) => {
            warnings.push(format!("SPAWN_CLAUDE_CONFIG_DIR must be an absolute path (or inherit/host), not {d:?}: `spawn loop` refuses to start"));
            ("SPAWN_CLAUDE_CONFIG_DIR", None, false)
        }
        None => {
            if let Some(d) = from_toml {
                match expand_tilde(d, lookup) {
                    Ok(dir) => ("[engines.claude].config_dir", Some(dir), true),
                    Err(e) => {
                        warnings.push(format!("[engines.claude].config_dir: {e}"));
                        ("[engines.claude].config_dir", None, false)
                    }
                }
            } else {
                let managed = cdir("SPAWN_CLAUDE_DATA_DIR", true)
                    .map(|d| PathBuf::from(d).join("config"))
                    .or_else(|| {
                        cfg.filter(|c| {
                            c.engines
                                .claude
                                .as_ref()
                                .is_some_and(|cl| cl.enabled && cl.sandbox == Some(true))
                        })
                        .map(|c| c.derived_paths().claude_data_dir.join("config"))
                    })
                    .or_else(|| {
                        cdir("XDG_STATE_HOME", true)
                            .map(|d| PathBuf::from(d).join("spawn/claude-config"))
                    })
                    .or_else(|| {
                        cdir("HOME", false).map(|h| {
                            PathBuf::from(h.trim_end_matches('/'))
                                .join(".local/state/spawn/claude-config")
                        })
                    });
                let iso = managed.is_some();
                ("default-isolated", managed, iso)
            }
        }
    };
    let sj = dir
        .as_ref()
        .is_some_and(|d| d.join("settings.json").is_file());
    if isolated && !sj {
        warnings.push(format!("engine Claude Code directory {} has no settings.json: engines there get no gateway token", dir.as_deref().unwrap_or(Path::new("")).display()));
    }
    (
        json!({ "source": source, "path": dir, "isolated": isolated, "settings_json_present": sj }),
        warnings,
    )
}

fn probe_model_endpoints_with(
    lookup: &dyn Fn(&str) -> Option<String>,
    probe: &dyn Fn(&str, std::time::Duration) -> spawn_jev::EndpointHealth,
) -> (Value, Vec<String>) {
    let raw_relay = lookup("SPAWN_MODEL_RELAY");
    let relay_on = raw_relay.as_deref().is_some_and(|r| !is_disabled_ep(r));
    let (rr, rw) = probe_single_endpoint("model_relay", "SPAWN_MODEL_RELAY", raw_relay, probe);
    let (jr, jw) =
        probe_single_endpoint("judge", "SPAWN_JUDGE_URL", lookup("SPAWN_JUDGE_URL"), probe);
    let slot = |k: &str, fb: bool| {
        lookup(k)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(|s| {
                if has_secret_marker(&s) {
                    REDACTED.to_string()
                } else {
                    s
                }
            })
            .or_else(|| (fb && relay_on).then(|| "deepseek-flash".to_string()))
    };
    (
        json!({
            "preflight_mode": lookup("SPAWN_MODEL_PREFLIGHT").map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty()).unwrap_or_else(|| "warn".to_string()),
            "model_relay": rr,
            "judge": jr,
            "pinned_slots": if relay_on { spawn_core::bridge::MODEL_SLOTS.to_vec() } else { Vec::new() },
            "model_slots": {
                "default": slot("SPAWN_DEFAULT_MODEL", false),
                "cheap": slot("SPAWN_CHEAP_MODEL", true),
                "small": slot("SPAWN_SMALL_MODEL", true),
                "judge": slot("SPAWN_JUDGE_MODEL", false),
            },
        }),
        [rw, jw].into_iter().flatten().collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::{
        SpawnConfig, probe_claude_config_with, probe_model_endpoints_with,
        probe_shared_build_caches_with,
    };

    #[test]
    fn doctor_probes_claude_config_and_shared_caches_matrix() {
        let base = std::env::temp_dir().join(format!("spawn-doctor-cfg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let fleet = base.join("fleet-claude");
        std::fs::create_dir_all(&fleet).unwrap();
        std::fs::write(
            fleet.join("settings.json"),
            r#"{"env":{"ANTHROPIC_AUTH_TOKEN":"DoctorTok99"}}"#,
        )
        .unwrap();
        let fleet_s = fleet.display().to_string();
        let home = base.join("home").display().to_string();

        let (env_rep, w) = probe_claude_config_with(
            &|k| match k {
                "SPAWN_CLAUDE_CONFIG_DIR" => Some(format!("{fleet_s}/")),
                "HOME" => Some(home.clone()),
                _ => None,
            },
            None,
        );
        assert!(
            w.is_empty()
                && env_rep["isolated"] == true
                && !env_rep.to_string().contains("DoctorTok99")
        );
        let cfg = SpawnConfig::from_toml_str_with("schema_version = 1\n[instance]\ndata_dir = \"/srv/spawn\"\n[engines.claude]\nconfig_dir = \"~/fleet-claude\"\n", &|_| None).unwrap();
        let (toml_rep, w2) = probe_claude_config_with(
            &|k| (k == "HOME").then(|| base.display().to_string()),
            Some(&cfg),
        );
        assert!(w2.is_empty() && toml_rep["source"] == "[engines.claude].config_dir");
        let (inh, w3) = probe_claude_config_with(
            &|k| match k {
                "HOME" => Some(home.clone()),
                "SPAWN_CLAUDE_CONFIG_DIR" => Some("inherit".into()),
                _ => None,
            },
            None,
        );
        assert!(inh["isolated"] == false && w3[0].contains("drift"));
        assert_eq!(
            probe_claude_config_with(
                &|k| (k == "SPAWN_CLAUDE_CONFIG_DIR").then(|| "rel".into()),
                None
            )
            .1
            .len(),
            1
        );

        let ws = base.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        assert_eq!(
            probe_shared_build_caches_with(Some(&ws), &|_| None).0["status"],
            "disabled"
        );
        let (en, ew) = probe_shared_build_caches_with(Some(&ws), &|k| {
            (k == "SPAWN_SHARED_BUILD_CACHES").then(|| "1".into())
        });
        assert!(ew.is_empty() && en["status"] == "ok" && !ws.join(".caches").exists());
        let file = base.join("not-a-dir");
        std::fs::write(&file, "x").unwrap();
        assert_eq!(
            probe_shared_build_caches_with(Some(&ws), &|k| (k == "SPAWN_SHARED_BUILD_CACHE_DIR")
                .then(|| file.display().to_string()))
            .0["status"],
            "not_a_directory"
        );
        let (inv, iw) = probe_shared_build_caches_with(Some(&ws), &|k| {
            (k == "SPAWN_SHARED_BUILD_CACHE_DIR")
                .then(|| "http://u:CacheSecret99@127.0.0.1/c".into())
        });
        assert!(inv["status"] == "invalid" && !format!("{inv}{iw:?}").contains("CacheSecret99"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn doctor_probes_model_endpoints_and_redacts_secrets() {
        let ok = |u: &str, _| spawn_jev::EndpointHealth {
            status: spawn_jev::EndpointStatus::Ok,
            target: spawn_jev::sanitize_endpoint_target(u),
            http_status: Some(200),
            latency_ms: 3,
            detail: None,
        };
        let down = |u: &str, _| spawn_jev::EndpointHealth {
            status: spawn_jev::EndpointStatus::Unreachable,
            target: spawn_jev::sanitize_endpoint_target(u),
            http_status: None,
            latency_ms: 7,
            detail: Some("refused".into()),
        };
        assert_eq!(
            probe_model_endpoints_with(&|_| None, &ok).0["model_relay"]["status"],
            "not_configured"
        );
        let (h, hw) = probe_model_endpoints_with(
            &|k| match k {
                "SPAWN_MODEL_RELAY" => Some("http://127.0.0.1:8791".into()),
                "SPAWN_JUDGE_URL" => Some("http://127.0.0.1:8790".into()),
                _ => None,
            },
            &ok,
        );
        assert!(
            hw.is_empty() && h["model_relay"]["status"] == "ok" && h["judge"]["status"] == "ok"
        );
        let (u, uw) = probe_model_endpoints_with(
            &|k| match k {
                "SPAWN_MODEL_RELAY" => {
                    Some("http://u:RelayPass55@127.0.0.1:8791?api_key=Tok66".into())
                }
                _ => None,
            },
            &down,
        );
        assert!(
            uw.len() == 1
                && u["model_relay"]["status"] == "unreachable"
                && !format!("{u}{uw:?}").contains("RelayPass55")
        );
    }

    #[test]
    fn secret_ref_from_file_enforces_private_regular_file_policy() {
        use super::{SECRET_FILE_MAX_BYTES, SecretRef, read_private_secret_file};
        use std::os::unix::fs::PermissionsExt as _;

        let dir =
            std::env::temp_dir().join(format!("spawn-secret-ref-policy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let good = dir.join("good.secret");
        std::fs::write(&good, "s3cr3t-value\r\n").unwrap();
        std::fs::set_permissions(&good, std::fs::Permissions::from_mode(0o600)).unwrap();
        let sec = SecretRef::FromFile {
            from_file: good.clone(),
        };
        assert_eq!(
            sec.resolve_secret_with(&|_| None).unwrap().expose_secret(),
            "s3cr3t-value"
        );
        std::fs::set_permissions(&good, std::fs::Permissions::from_mode(0o400)).unwrap();
        assert!(sec.resolve_secret_with(&|_| None).is_ok());

        std::fs::set_permissions(&good, std::fs::Permissions::from_mode(0o644)).unwrap();
        let err = sec.resolve_secret_with(&|_| None).unwrap_err();
        assert!(err.contains("must be 0400 or 0600"), "{err}");

        std::fs::set_permissions(&good, std::fs::Permissions::from_mode(0o600)).unwrap();
        let link = dir.join("link.secret");
        std::os::unix::fs::symlink(&good, &link).unwrap();
        let down = SecretRef::FromFile { from_file: link };
        let err = down.resolve_secret_with(&|_| None).unwrap_err();
        assert!(err.contains("secret file"), "{err}");

        let huge = dir.join("huge.secret");
        std::fs::write(
            &huge,
            vec![b'x'; usize::try_from(SECRET_FILE_MAX_BYTES).unwrap() + 1],
        )
        .unwrap();
        std::fs::set_permissions(&huge, std::fs::Permissions::from_mode(0o600)).unwrap();
        let err =
            read_private_secret_file("secret file", &huge, SECRET_FILE_MAX_BYTES).unwrap_err();
        assert!(err.contains("over 4096 bytes"), "{err}");

        let rel = SecretRef::FromFile {
            from_file: std::path::PathBuf::from("relative.secret"),
        };
        assert!(rel.resolve_secret_with(&|_| None).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_init_refuses_symlink_output_without_touching_target() {
        use super::cmd_config_init;
        use std::os::unix::fs::PermissionsExt as _;

        let dir = std::env::temp_dir().join(format!("spawn-config-init-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let env = |k: &str| (k == "HOME").then(|| "/home/tester".to_string());
        let data = dir.join("data");
        let target = dir.join("target.toml");
        std::fs::write(&target, "KEEP\n").unwrap();
        let link = dir.join("link.toml");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let args = [
            "--data-dir".to_string(),
            data.display().to_string(),
            "--output".to_string(),
            link.display().to_string(),
        ];
        let err = cmd_config_init(&args, &env).unwrap_err();
        assert!(err.contains("refusing to overwrite"), "{err}");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "KEEP\n");

        let fresh = dir.join("fresh.toml");
        let args = [
            "--data-dir".to_string(),
            data.display().to_string(),
            "--output".to_string(),
            fresh.display().to_string(),
        ];
        assert_eq!(cmd_config_init(&args, &env).unwrap(), 0);
        let meta = std::fs::symlink_metadata(&fresh).unwrap();
        assert!(meta.is_file() && (meta.permissions().mode() & 0o777) == 0o600);
        assert!(
            std::fs::read_to_string(&fresh)
                .unwrap()
                .contains("schema_version = 1")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
