//! Configuration read from the environment and flags, and the store it
//! points at.
//!
//! Configuration is environment first, so a terminal started by the Bridge
//! carries everything its hook and runner need.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use spawn_postgres::{ConnectOptions, LibpqDefaults, PostgresStore};

pub(crate) use crate::config_file::SecretString;
pub(crate) use spawn_host::WorkspaceBackend;

/// Process exit status (`EX_CONFIG` in `<sysexits.h>`) when a Keep-delivered
/// `$CREDENTIALS_DIRECTORY/<id>` credential file is unreadable, empty, malformed,
/// or a symlink so systemd `RestartPreventExitStatus=78` halts fail-closed.
pub(crate) const CREDENTIAL_EXIT_CODE: i32 = 78;

/// Validate a credential file inside `cred_dir` without reading or echoing its bytes.
///
/// Returns `Ok(None)` when `cred_dir` is `None` or `<cred_dir>/<id>` does not exist,
/// falling back cleanly to legacy configuration. Once `<cred_dir>/<id>` exists,
/// symlinks, non-regular files, empty files, and group/world permissions fail closed.
pub(crate) fn load_credential_file(
    cred_dir: Option<&Path>,
    id: &str,
) -> Result<Option<PathBuf>, String> {
    let Some(dir) = cred_dir else {
        return Ok(None);
    };
    let path = dir.join(id);
    let meta = match fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("credential {id}: {error}")),
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(format!("credential {id} must be a regular file"));
    }
    if meta.len() == 0 {
        return Err(format!("credential {id} is empty"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(format!(
                "credential {id} has mode {mode:o}: must be 0400 or 0600"
            ));
        }
    }
    Ok(Some(path))
}

/// Read a single-value UTF-8 credential from `cred_dir/<id>` into a [`SecretString`],
/// stripping at most one trailing newline while rejecting empty values, embedded
/// newlines/NULs, or symlinks.
pub(crate) fn load_credential_secret(
    cred_dir: Option<&Path>,
    id: &str,
) -> Result<Option<SecretString>, String> {
    let Some(path) = load_credential_file(cred_dir, id)? else {
        return Ok(None);
    };
    let bytes = fs::read(&path).map_err(|error| format!("credential {id}: {error}"))?;
    let raw =
        String::from_utf8(bytes).map_err(|_| format!("credential {id} is not valid UTF-8"))?;
    let trimmed = if let Some(rest) = raw.strip_suffix('\n') {
        rest.strip_suffix('\r').unwrap_or(rest)
    } else {
        &raw
    };
    if trimmed.is_empty() {
        return Err(format!("credential {id} is empty"));
    }
    if trimmed.contains(['\n', '\r', '\0']) {
        return Err(format!(
            "credential {id} contains embedded newline or NUL byte"
        ));
    }
    Ok(Some(SecretString::new(trimmed)))
}

/// Resolve `$CREDENTIALS_DIRECTORY/<id>` as a validated [`SecretString`].
/// Process environment boundary primitive: reads one UTF-8 env var at the CLI edge.
#[allow(clippy::disallowed_methods)]
pub(crate) fn process_var(name: &str) -> Result<String, std::env::VarError> {
    std::env::var(name)
}

/// Process environment boundary primitive: reads one raw `OsString` env var at the CLI edge.
#[allow(clippy::disallowed_methods)]
pub(crate) fn process_var_os(name: &str) -> Option<std::ffi::OsString> {
    std::env::var_os(name)
}

/// Process environment boundary primitive: collects all process env var keys at the CLI edge.
#[allow(clippy::disallowed_methods)]
pub(crate) fn process_var_keys() -> Vec<std::ffi::OsString> {
    std::env::vars_os().map(|(key, _)| key).collect()
}

/// Lookup adapter passed to `config_file` without introducing a crate dependency edge.
pub(crate) fn process_env_for_config(name: &str) -> Option<String> {
    process_var(name).ok()
}

/// Returns whether a process environment variable is present (including empty values).
pub(crate) fn has_env_var(name: &str) -> bool {
    process_var_os(name).is_some()
}

pub(crate) fn credential_secret(id: &str) -> Result<Option<SecretString>, String> {
    load_credential_secret(
        env_value("CREDENTIALS_DIRECTORY").as_deref().map(Path::new),
        id,
    )
}

pub(crate) fn env_value(name: &str) -> Option<String> {
    process_var(name).ok().filter(|value| !value.is_empty())
}

pub(crate) fn home_dir() -> Option<PathBuf> {
    process_var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

pub(crate) fn workspace_root_dir() -> Option<PathBuf> {
    process_var_os("SPAWN_WORKSPACE_ROOT")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

pub(crate) fn data_root_dir() -> Option<PathBuf> {
    process_var_os("SPAWN_DATA_ROOT")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

pub(crate) fn workspace_max_file_bytes() -> u64 {
    spawn_host::workspace_rules::max_file_bytes(process_var("SPAWN_MAX_FILE_MB").ok().as_deref())
}

pub(crate) fn collector_mask_config() -> spawn_host::CollectorMaskConfig {
    spawn_host::CollectorMaskConfig {
        tool: process_var_os("SPAWN_ARCHIVE_LOCATIONS_TOOL")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from),
        sandbox: process_var("SPAWN_GATE_SANDBOX").ok(),
    }
}

pub(crate) fn herdr_discovery_env() -> spawn_host::HerdrDiscoveryEnv {
    spawn_host::HerdrDiscoveryEnv {
        hc_socket: env_value("HC_SOCKET")
            .filter(|value| !value.trim().is_empty())
            .map(PathBuf::from),
        xdg_runtime_dir: process_var_os("XDG_RUNTIME_DIR")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from),
    }
}

/// Loopback-only connection details for reading remote node terminal state and
/// proxying passive observe streams via `spawn-node-gateway`'s admin bridge.
pub(crate) struct GatewayAdminBridgeConfig {
    pub(crate) url: String,
    pub(crate) token: SecretString,
}

const GATEWAY_ADMIN_URL_ENV: &str = "SPAWN_NODE_GATEWAY_ADMIN_URL";
const GATEWAY_ADMIN_TOKEN_FILE_ENV: &str = "SPAWN_NODE_GATEWAY_ADMIN_TOKEN_FILE";
const GATEWAY_ADMIN_MIN_TOKEN: usize = 16;
const GATEWAY_ADMIN_MAX_TOKEN_FILE: u64 = 4096;

/// Reads and validates `SPAWN_NODE_GATEWAY_ADMIN_URL` and
/// `SPAWN_NODE_GATEWAY_ADMIN_TOKEN_FILE` at the configuration boundary.
///
/// Both must be set together or neither; the URL must use `http://` targeting a
/// loopback IP:port (parsed at the attach transport boundary) and the token
/// file must be an absolute path to a non-symlink regular file with mode 0400
/// or 0600 containing a single visible-ASCII bearer token.
pub(crate) fn gateway_admin_bridge_config() -> Result<Option<GatewayAdminBridgeConfig>, String> {
    let url = env_value(GATEWAY_ADMIN_URL_ENV).filter(|v| !v.trim().is_empty());
    let token_file = env_value(GATEWAY_ADMIN_TOKEN_FILE_ENV).filter(|v| !v.trim().is_empty());
    match (url, token_file) {
        (None, None) => Ok(None),
        (Some(url), Some(token_path)) => {
            let trimmed_url = url.trim().to_string();
            if !trimmed_url.starts_with("http://") {
                return Err(format!(
                    "{GATEWAY_ADMIN_URL_ENV} must be http://<loopback ip>:<port>"
                ));
            }
            let path = PathBuf::from(token_path.trim());
            if !path.is_absolute() {
                return Err(format!(
                    "{GATEWAY_ADMIN_TOKEN_FILE_ENV} must be an absolute path"
                ));
            }
            let token = read_gateway_admin_token_file(&path)?;
            Ok(Some(GatewayAdminBridgeConfig {
                url: trimmed_url,
                token,
            }))
        }
        _ => Err(format!(
            "{GATEWAY_ADMIN_URL_ENV} and {GATEWAY_ADMIN_TOKEN_FILE_ENV} go together: set both or neither"
        )),
    }
}

fn read_gateway_admin_token_file(path: &Path) -> Result<SecretString, String> {
    use std::io::Read as _;
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};

    let shown = path.display();
    let fail = |error: std::io::Error| format!("{GATEWAY_ADMIN_TOKEN_FILE_ENV} {shown}: {error}");
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(
            (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK)
                .bits()
                .cast_signed(),
        )
        .open(path)
        .map_err(fail)?;
    let meta = file.metadata().map_err(fail)?;
    if !meta.file_type().is_file() {
        return Err(format!(
            "{GATEWAY_ADMIN_TOKEN_FILE_ENV} {shown} must be a regular file"
        ));
    }
    let mode = meta.mode() & 0o7777;
    if mode != 0o400 && mode != 0o600 {
        return Err(format!(
            "{GATEWAY_ADMIN_TOKEN_FILE_ENV} {shown} has mode {mode:o}: must be 0400 or 0600"
        ));
    }
    let mut bytes = Vec::new();
    file.take(GATEWAY_ADMIN_MAX_TOKEN_FILE + 1)
        .read_to_end(&mut bytes)
        .map_err(fail)?;
    if bytes.len() as u64 > GATEWAY_ADMIN_MAX_TOKEN_FILE {
        return Err(format!(
            "{GATEWAY_ADMIN_TOKEN_FILE_ENV} {shown} is over {GATEWAY_ADMIN_MAX_TOKEN_FILE} bytes"
        ));
    }
    let text = String::from_utf8(bytes)
        .map_err(|_| format!("{GATEWAY_ADMIN_TOKEN_FILE_ENV} {shown} is not UTF-8"))?;
    let trimmed = text.trim();
    if trimmed.len() < GATEWAY_ADMIN_MIN_TOKEN || !trimmed.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(format!(
            "{GATEWAY_ADMIN_TOKEN_FILE_ENV} {shown} must hold one token of at least {GATEWAY_ADMIN_MIN_TOKEN} visible ASCII bytes"
        ));
    }
    Ok(SecretString::new(trimmed))
}

pub(crate) fn terminal_host_env() -> spawn_host::TerminalHostEnv {
    spawn_host::TerminalHostEnv {
        home: home_dir(),
        xdg_state_home: env_value("XDG_STATE_HOME").map(PathBuf::from),
        xdg_config_home: env_value("XDG_CONFIG_HOME").map(PathBuf::from),
        xdg_runtime_dir: env_value("XDG_RUNTIME_DIR").map(PathBuf::from),
        // Production honors the XDG_RUNTIME_DIR/HOME defaults; short scratch
        // bases are supplied only by isolated test harnesses.
        runtime_base: None,
        scrubbed_env_keys: spawn_host::TerminalHostEnv::collect_scrubbed_keys(process_var_keys()),
    }
}

pub(crate) fn serve_local_open() -> bool {
    process_var("SPAWN_SERVE_LOCAL_OPEN").is_ok_and(|value| value == "1")
}

/// The listening sockets systemd passed this process (`LISTEN_FDS`, socket
/// activation: deploy/systemd/spawn-serve.socket, spawn-core.socket).
/// Taken once, first thing: reading them unsets `LISTEN_PID` and
/// `LISTEN_FDS`, so no thread may be running yet, and no child inherits
/// them.
pub(crate) fn systemd_sockets() -> listenfd::ListenFd {
    listenfd::ListenFd::from_env()
}

/// The service manager's notification socket (`NOTIFY_SOCKET`), if any.
pub(crate) fn notify_socket() -> Option<std::ffi::OsString> {
    process_var_os("NOTIFY_SOCKET")
}

/// The environment file a SIGHUP reload reads again (`SPAWN_RELOAD_FILE`:
/// the unit's `EnvironmentFile=`), if one is named.
pub(crate) fn reload_file() -> Option<PathBuf> {
    env_value("SPAWN_RELOAD_FILE").map(PathBuf::from)
}

/// Closed sum type selecting how `spawn serve` obtains feature-coverage data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FeatureCoverageSource {
    /// Walk the local source tree against its registry file.
    LiveRepo { root: PathBuf, registry: PathBuf },
    /// Serve an immutable precomputed snapshot JSON without walking any source tree.
    PrecomputedSnapshot { snapshot_path: PathBuf },
}

impl FeatureCoverageSource {
    /// Resolve the active coverage source from an environment lookup and working directory.
    pub(crate) fn resolve_with<F>(env: F, cwd: &Path) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        let non_empty = |name: &str| env(name).filter(|value| !value.trim().is_empty());
        if let Some(snapshot_path) = non_empty("SPAWN_FEATURE_COVERAGE_SNAPSHOT") {
            return Self::PrecomputedSnapshot {
                snapshot_path: PathBuf::from(snapshot_path),
            };
        }
        let root = non_empty("SPAWN_FEATURE_ROOT").map_or_else(|| cwd.to_path_buf(), PathBuf::from);
        let registry = non_empty("SPAWN_FEATURE_REGISTRY").map_or_else(
            || root.join(crate::feature_inventory::DEFAULT_REGISTRY_REL),
            PathBuf::from,
        );
        Self::LiveRepo { root, registry }
    }
}

/// Resolve `SPAWN_FEATURE_ROOT` override from the process environment boundary.
pub(crate) fn feature_root_override() -> Option<PathBuf> {
    env_value("SPAWN_FEATURE_ROOT")
        .filter(|value| !value.trim().is_empty())
        .map(PathBuf::from)
}

/// Resolve `SPAWN_FEATURE_REGISTRY` override from the process environment boundary.
pub(crate) fn feature_registry_override() -> Option<PathBuf> {
    env_value("SPAWN_FEATURE_REGISTRY")
        .filter(|value| !value.trim().is_empty())
        .map(PathBuf::from)
}

/// Resolve an alternate local `rsi/backlog` directory for Spawn-repo missions
/// when a migrated mission row stores a stale host backlog path.
pub(crate) fn spawn_backlog_fallback() -> Option<PathBuf> {
    spawn_backlog_fallback_with(env_value, Path::is_dir)
}

fn spawn_backlog_fallback_with<F, E>(env: F, is_dir: E) -> Option<PathBuf>
where
    F: Fn(&str) -> Option<String>,
    E: Fn(&Path) -> bool,
{
    let non_empty_abs = |name: &str| {
        env(name).and_then(|value| {
            let trimmed = value.trim();
            (!trimmed.is_empty() && Path::new(trimmed).is_absolute())
                .then(|| PathBuf::from(trimmed))
        })
    };
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(backlog) = non_empty_abs("SPAWN_FEATURE_BACKLOG") {
        candidates.push(backlog);
    }
    if let Some(feature_root) = non_empty_abs("SPAWN_FEATURE_ROOT") {
        candidates.push(feature_root.join("rsi").join("backlog"));
    }
    if let Some(rsi_dir) = non_empty_abs("SPAWN_RSI_DIR") {
        candidates.push(
            rsi_dir
                .join("controllers")
                .join("spawn")
                .join("rsi")
                .join("backlog"),
        );
    }
    if let Some(live) = non_empty_abs("SPAWN_LIVE") {
        candidates.push(
            live.join("controllers")
                .join("spawn")
                .join("rsi")
                .join("backlog"),
        );
    }
    if let Some(registry) = non_empty_abs("SPAWN_FEATURE_REGISTRY") {
        let is_docs_layout = registry.file_name().and_then(|s| s.to_str()) == Some("registry.json")
            && registry
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|s| s.to_str())
                == Some("feature-map")
            && registry
                .parent()
                .and_then(Path::parent)
                .and_then(|p| p.file_name())
                .and_then(|s| s.to_str())
                == Some("docs");
        if is_docs_layout {
            if let Some(repo_root) = registry
                .parent()
                .and_then(Path::parent)
                .and_then(Path::parent)
            {
                candidates.push(repo_root.join("rsi").join("backlog"));
            }
        } else {
            for ancestor in registry.ancestors().skip(1).take(3) {
                candidates.push(ancestor.join("rsi").join("backlog"));
            }
        }
    }
    if let Some(home) = non_empty_abs("HOME") {
        candidates.push(home.join(".local/share/spawn-rsi/controllers/spawn/rsi/backlog"));
    }
    candidates.into_iter().find(|candidate| is_dir(candidate))
}

/// Persistent Chinese translation cache file for `#/features` (`GET /api/features`).
///
/// Precedence: `SPAWN_FEATURE_TRANSLATE_CACHE` ->
/// `$XDG_CACHE_HOME/spawn/feature-map-zh-cache.json` ->
/// `$HOME/.cache/spawn/feature-map-zh-cache.json`.
pub(crate) fn feature_translate_cache_path() -> Option<PathBuf> {
    feature_translate_cache_path_with(env_value)
}

fn feature_translate_cache_path_with<F>(env: F) -> Option<PathBuf>
where
    F: Fn(&str) -> Option<String>,
{
    if let Some(explicit) = non_empty_env(&env, "SPAWN_FEATURE_TRANSLATE_CACHE") {
        return Some(PathBuf::from(explicit));
    }
    if let Some(xdg) = non_empty_env(&env, "XDG_CACHE_HOME") {
        return Some(
            PathBuf::from(xdg)
                .join("spawn")
                .join("feature-map-zh-cache.json"),
        );
    }
    non_empty_env(&env, "HOME").map(|home| {
        PathBuf::from(home)
            .join(".cache")
            .join("spawn")
            .join("feature-map-zh-cache.json")
    })
}

/// Wire protocol spoken by the background feature-map translation endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FeatureTranslateProtocol {
    /// OpenAI `/chat/completions` compatible JSON shape.
    OpenAiChat,
    /// Anthropic `/v1/messages` compatible JSON shape.
    AnthropicMessages,
}

/// Resolved small-model endpoint configuration read cleanly at the config boundary.
#[derive(Clone)]
pub(crate) struct FeatureTranslateLlmConfig {
    pub(crate) url: String,
    pub(crate) model: String,
    pub(crate) api_key: Option<SecretString>,
    pub(crate) protocol: FeatureTranslateProtocol,
}

impl std::fmt::Debug for FeatureTranslateLlmConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FeatureTranslateLlmConfig")
            .field("url", &self.url)
            .field("model", &self.model)
            .field("api_key_set", &self.api_key.is_some())
            .field("protocol", &self.protocol)
            .finish()
    }
}

fn is_truthy_flag(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn is_disabled_url(raw: &str) -> bool {
    let trimmed = raw.trim().to_ascii_lowercase();
    trimmed.is_empty()
        || matches!(
            trimmed.as_str(),
            "off" | "none" | "disabled" | "0" | "false"
        )
}

/// Resolve small-model endpoint configuration for non-blocking feature-map translation.
pub(crate) fn feature_translate_llm_config() -> Option<FeatureTranslateLlmConfig> {
    if env_value("SPAWN_FEATURE_TRANSLATE_DISABLED").is_some_and(|v| is_truthy_flag(&v)) {
        return None;
    }
    let deepseek_cred = credential_secret("deepseek.api-key").ok().flatten();
    feature_translate_llm_config_with(env_value, deepseek_cred)
}

fn feature_translate_llm_config_with<F>(
    env: F,
    deepseek_cred: Option<SecretString>,
) -> Option<FeatureTranslateLlmConfig>
where
    F: Fn(&str) -> Option<String>,
{
    if env("SPAWN_FEATURE_TRANSLATE_DISABLED").is_some_and(|v| is_truthy_flag(&v)) {
        return None;
    }
    let non_empty_secret = |name: &str| {
        env(name).and_then(|v| {
            let t = v.trim();
            (!t.is_empty()).then(|| SecretString::new(t))
        })
    };
    let explicit_model = non_empty_env(&env, "SPAWN_FEATURE_TRANSLATE_MODEL");

    if let Some(url) = non_empty_env(&env, "SPAWN_FEATURE_TRANSLATE_URL") {
        let protocol = match non_empty_env(&env, "SPAWN_FEATURE_TRANSLATE_PROTOCOL")
            .as_deref()
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("anthropic") => FeatureTranslateProtocol::AnthropicMessages,
            Some("openai") => FeatureTranslateProtocol::OpenAiChat,
            _ if url.contains("/messages") => FeatureTranslateProtocol::AnthropicMessages,
            _ => FeatureTranslateProtocol::OpenAiChat,
        };
        let default_model = match protocol {
            FeatureTranslateProtocol::AnthropicMessages => "claude-haiku-4-5-20251001",
            FeatureTranslateProtocol::OpenAiChat => "deepseek-chat",
        };
        return Some(FeatureTranslateLlmConfig {
            url,
            model: explicit_model.unwrap_or_else(|| default_model.to_string()),
            api_key: non_empty_secret("SPAWN_FEATURE_TRANSLATE_API_KEY"),
            protocol,
        });
    }

    if let Some(api_key) = deepseek_cred.or_else(|| non_empty_secret("DEEPSEEK_API_KEY")) {
        let base = non_empty_env(&env, "DEEPSEEK_BASE_URL")
            .unwrap_or_else(|| "https://api.deepseek.com".to_string());
        let trimmed = base.trim_end_matches('/');
        let url = if trimmed.ends_with("/chat/completions") {
            trimmed.to_string()
        } else {
            format!("{trimmed}/chat/completions")
        };
        return Some(FeatureTranslateLlmConfig {
            url,
            model: explicit_model.unwrap_or_else(|| "deepseek-chat".to_string()),
            api_key: Some(api_key),
            protocol: FeatureTranslateProtocol::OpenAiChat,
        });
    }

    if let Some(api_key) = non_empty_secret("OPENAI_API_KEY") {
        let base = non_empty_env(&env, "OPENAI_BASE_URL")
            .unwrap_or_else(|| "https://api.openai.com/v1".to_string());
        let trimmed = base.trim_end_matches('/');
        let url = if trimmed.ends_with("/chat/completions") {
            trimmed.to_string()
        } else {
            format!("{trimmed}/chat/completions")
        };
        return Some(FeatureTranslateLlmConfig {
            url,
            model: explicit_model.unwrap_or_else(|| "gpt-4o-mini".to_string()),
            api_key: Some(api_key),
            protocol: FeatureTranslateProtocol::OpenAiChat,
        });
    }

    if let Some(api_key) = non_empty_secret("ANTHROPIC_API_KEY") {
        let base = non_empty_env(&env, "ANTHROPIC_BASE_URL")
            .unwrap_or_else(|| "https://api.anthropic.com".to_string());
        let trimmed = base.trim_end_matches('/');
        let url = if trimmed.ends_with("/v1/messages") || trimmed.ends_with("/messages") {
            trimmed.to_string()
        } else if trimmed.ends_with("/v1") {
            format!("{trimmed}/messages")
        } else {
            format!("{trimmed}/v1/messages")
        };
        return Some(FeatureTranslateLlmConfig {
            url,
            model: explicit_model.unwrap_or_else(|| "claude-haiku-4-5-20251001".to_string()),
            api_key: Some(api_key),
            protocol: FeatureTranslateProtocol::AnthropicMessages,
        });
    }

    if let Some(relay) =
        non_empty_env(&env, "SPAWN_MODEL_RELAY").filter(|value| !is_disabled_url(value))
    {
        let trimmed = relay.trim_end_matches('/');
        return Some(FeatureTranslateLlmConfig {
            url: format!("{trimmed}/v1/messages"),
            model: explicit_model.unwrap_or_else(|| "deepseek-chat".to_string()),
            api_key: non_empty_secret("SPAWN_FEATURE_TRANSLATE_API_KEY"),
            protocol: FeatureTranslateProtocol::AnthropicMessages,
        });
    }

    None
}

/// Resolve [`FeatureCoverageSource`] from the process environment boundary.
pub(crate) fn feature_coverage_source() -> FeatureCoverageSource {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    FeatureCoverageSource::resolve_with(env_value, &cwd)
}

/// The self-upgrade's `upgrade-state.json` (#623), in the RSI directory
/// `deploy/self-upgrade.sh` defaults to: `SPAWN_RSI_DIR`, else
/// `SPAWN_LIVE`, else `$HOME/.local/share/spawn-rsi`.
pub(crate) fn upgrade_state_path() -> Option<PathBuf> {
    upgrade_state_path_with(env_value)
}

fn upgrade_state_path_with<F>(env: F) -> Option<PathBuf>
where
    F: Fn(&str) -> Option<String>,
{
    env("SPAWN_RSI_DIR")
        .or_else(|| env("SPAWN_LIVE"))
        .map(PathBuf::from)
        .or_else(|| env("HOME").map(|home| PathBuf::from(home).join(".local/share/spawn-rsi")))
        .map(|dir| dir.join("upgrade-state.json"))
}

/// Resolve the canonical local bare Spawn mission repository path
/// (`<live>/missions/spawn.git`) from the process environment boundary.
pub(crate) fn canonical_spawn_mission_repo() -> Option<PathBuf> {
    canonical_spawn_mission_repo_with(env_value)
}

fn canonical_spawn_mission_repo_with<F>(env: F) -> Option<PathBuf>
where
    F: Fn(&str) -> Option<String>,
{
    let non_empty_abs = |name: &str| {
        env(name).and_then(|value| {
            let trimmed = value.trim();
            (!trimmed.is_empty() && Path::new(trimmed).is_absolute())
                .then(|| PathBuf::from(trimmed))
        })
    };
    if let Some(repo) = non_empty_abs("SPAWN_MISSION_REPO") {
        return Some(repo);
    }
    if let Some(live) = non_empty_abs("SPAWN_LIVE") {
        return Some(live.join("missions").join("spawn.git"));
    }
    if let Some(rsi_dir) = non_empty_abs("SPAWN_RSI_DIR") {
        return Some(rsi_dir.join("missions").join("spawn.git"));
    }
    if let Some(feature_root) = non_empty_abs("SPAWN_FEATURE_ROOT")
        && feature_root.file_name().and_then(|s| s.to_str()) == Some("spawn")
        && let Some(controllers_dir) = feature_root.parent()
        && controllers_dir.file_name().and_then(|s| s.to_str()) == Some("controllers")
        && let Some(live_base) = controllers_dir.parent()
    {
        return Some(live_base.join("missions").join("spawn.git"));
    }
    non_empty_abs("HOME").map(|home| home.join(".local/share/spawn-rsi/missions/spawn.git"))
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ServePoolEnv {
    pub(crate) reads: Option<String>,
    pub(crate) writes: Option<String>,
    pub(crate) node: Option<String>,
    pub(crate) events: Option<String>,
    /// `SPAWN_SERVE_POOL_WAIT_MS`: bounded wait for a pooled connection.
    pub(crate) wait_ms: Option<String>,
}

impl ServePoolEnv {
    pub(crate) fn get(&self, name: &str) -> Option<&str> {
        match name {
            "SPAWN_SERVE_READS_POOL" => self.reads.as_deref(),
            "SPAWN_SERVE_WRITES_POOL" => self.writes.as_deref(),
            "SPAWN_SERVE_NODE_POOL" => self.node.as_deref(),
            "SPAWN_SERVE_EVENTS_POOL" => self.events.as_deref(),
            "SPAWN_SERVE_POOL_WAIT_MS" => self.wait_ms.as_deref(),
            _ => None,
        }
    }
}

pub(crate) fn serve_pool_env() -> ServePoolEnv {
    ServePoolEnv {
        reads: process_var("SPAWN_SERVE_READS_POOL").ok(),
        writes: process_var("SPAWN_SERVE_WRITES_POOL").ok(),
        node: process_var("SPAWN_SERVE_NODE_POOL").ok(),
        events: process_var("SPAWN_SERVE_EVENTS_POOL").ok(),
        wait_ms: process_var("SPAWN_SERVE_POOL_WAIT_MS").ok(),
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct GateLoadEnv {
    pub(crate) max_load: Option<String>,
    pub(crate) max_load_per_core: Option<String>,
    pub(crate) load_backoff_ms: Option<String>,
    pub(crate) load_backoff_attempts: Option<String>,
    pub(crate) load_retries: Option<String>,
}

impl GateLoadEnv {
    pub(crate) fn get(&self, name: &str) -> Option<&str> {
        match name {
            "SPAWN_GATE_MAX_LOAD" => self.max_load.as_deref(),
            "SPAWN_GATE_MAX_LOAD_PER_CORE" => self.max_load_per_core.as_deref(),
            "SPAWN_GATE_LOAD_BACKOFF_MS" => self.load_backoff_ms.as_deref(),
            "SPAWN_GATE_LOAD_BACKOFF_ATTEMPTS" => self.load_backoff_attempts.as_deref(),
            "SPAWN_GATE_LOAD_RETRIES" => self.load_retries.as_deref(),
            _ => None,
        }
    }
}

pub(crate) fn gate_load_env() -> GateLoadEnv {
    GateLoadEnv {
        max_load: process_var("SPAWN_GATE_MAX_LOAD").ok(),
        max_load_per_core: process_var("SPAWN_GATE_MAX_LOAD_PER_CORE").ok(),
        load_backoff_ms: process_var("SPAWN_GATE_LOAD_BACKOFF_MS").ok(),
        load_backoff_attempts: process_var("SPAWN_GATE_LOAD_BACKOFF_ATTEMPTS").ok(),
        load_retries: process_var("SPAWN_GATE_LOAD_RETRIES").ok(),
    }
}

/// How long a message may go untaken before it is said not taken
/// (objective 045): `SPAWN_MESSAGE_TAKEN_SECS`, whole seconds, default
/// [`MESSAGE_TAKEN_SECS`].
pub(crate) const MESSAGE_TAKEN_SECS: u64 = 120;

/// The bound `text` (`SPAWN_MESSAGE_TAKEN_SECS`) sets, in milliseconds, and
/// the warning a value that is no whole number of seconds gets (the default
/// is used).
pub(crate) fn message_taken_bound(text: Option<&str>) -> (i64, Option<String>) {
    let default = MESSAGE_TAKEN_SECS.saturating_mul(1000).cast_signed();
    let Some(text) = text else {
        return (default, None);
    };
    match text.trim().parse::<u64>() {
        Ok(secs) => (
            i64::try_from(secs.saturating_mul(1000)).unwrap_or(i64::MAX),
            None,
        ),
        Err(_) => (
            default,
            Some(format!(
                "SPAWN_MESSAGE_TAKEN_SECS: {text:?} is not a whole number of seconds; using \
                 {MESSAGE_TAKEN_SECS}"
            )),
        ),
    }
}

/// The bound of a message not taken, from the environment, read once per
/// process: a bad value is warned of once.
pub(crate) fn message_taken_ms() -> i64 {
    static BOUND: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    *BOUND.get_or_init(|| {
        let (bound, warning) =
            message_taken_bound(env_value("SPAWN_MESSAGE_TAKEN_SECS").as_deref());
        if let Some(warning) = warning {
            eprintln!("spawn warning: {warning}");
        }
        bound
    })
}

pub(crate) fn env_or(name: &str, fallback: &str) -> String {
    env_value(name).unwrap_or_else(|| fallback.to_string())
}

/// Default TTL for a signed feature baseline attestation (7 days).
pub(crate) const DEFAULT_FEATURE_BASELINE_TTL_SECS: u64 = 7 * 24 * 3_600;
/// Default bounded rollback grace window for a valid-but-expired baseline
/// on the exact rolled-back commit (24 hours; `0` disables rollback grace).
pub(crate) const DEFAULT_FEATURE_ROLLBACK_GRACE_SECS: u64 = 24 * 3_600;
/// Maximum server-side TTL accepted for an online runtime probe observation (1 hour).
pub(crate) const DEFAULT_FEATURE_RUNTIME_PROBE_TTL_SECS: u64 = 3_600;

/// Parse `SPAWN_FEATURE_BASELINE_TTL_SECS` into milliseconds. Zero or invalid
/// values never disable TTL and fall back to [`DEFAULT_FEATURE_BASELINE_TTL_SECS`].
pub(crate) fn feature_baseline_ttl_ms_from(text: Option<&str>) -> i64 {
    let secs = text
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&s| s > 0)
        .unwrap_or(DEFAULT_FEATURE_BASELINE_TTL_SECS);
    i64::try_from(secs.saturating_mul(1_000)).unwrap_or(i64::MAX)
}

/// Parse `SPAWN_FEATURE_ROLLBACK_GRACE_SECS` into milliseconds (`0` disables grace,
/// capped at 7 days so rollback grace can never become permanent exemption).
pub(crate) fn feature_rollback_grace_ms_from(text: Option<&str>) -> i64 {
    let secs = text
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map_or(DEFAULT_FEATURE_ROLLBACK_GRACE_SECS, |s| {
            s.min(DEFAULT_FEATURE_BASELINE_TTL_SECS)
        });
    i64::try_from(secs.saturating_mul(1_000)).unwrap_or(i64::MAX)
}

/// Parse `SPAWN_FEATURE_RUNTIME_PROBE_TTL_SECS` into milliseconds (clamped to 60s..=24h).
pub(crate) fn feature_runtime_probe_ttl_ms_from(text: Option<&str>) -> i64 {
    let secs = text
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&s| s > 0)
        .map_or(DEFAULT_FEATURE_RUNTIME_PROBE_TTL_SECS, |s| {
            s.clamp(60, 86_400)
        });
    i64::try_from(secs.saturating_mul(1_000)).unwrap_or(i64::MAX)
}

pub(crate) fn feature_baseline_ttl_ms() -> i64 {
    feature_baseline_ttl_ms_from(env_value("SPAWN_FEATURE_BASELINE_TTL_SECS").as_deref())
}

pub(crate) fn feature_rollback_grace_ms() -> i64 {
    feature_rollback_grace_ms_from(env_value("SPAWN_FEATURE_ROLLBACK_GRACE_SECS").as_deref())
}

pub(crate) fn feature_runtime_probe_ttl_ms() -> i64 {
    feature_runtime_probe_ttl_ms_from(env_value("SPAWN_FEATURE_RUNTIME_PROBE_TTL_SECS").as_deref())
}

/// Where `SPAWN_DATABASE_URL` comes from, as the usage and the error of a
/// command run without it say (GitHub #63, part 3): spawn reads it from its
/// environment only, and a fleet host keeps it in the loop's `spawn.env`.
pub(crate) const DATABASE_URL_SOURCE: &str = "spawn reads SPAWN_DATABASE_URL from its \
     environment only: on a fleet host it is in the loop's spawn.env (source that file \
     first); elsewhere export SPAWN_DATABASE_URL as a postgres:// connection string";

pub(crate) fn required_env(name: &str) -> Result<String, String> {
    env_value(name).ok_or_else(|| not_set(name))
}

/// The error of a required variable that is not set; the database's says
/// where it comes from ([`DATABASE_URL_SOURCE`]).
fn not_set(name: &str) -> String {
    if name == "SPAWN_DATABASE_URL" {
        format!("{name} is not set; {DATABASE_URL_SOURCE}")
    } else {
        format!("{name} is not set")
    }
}

/// Resolve the controller's PostgreSQL URL as a [`SecretString`], preferring Keep's
/// `$CREDENTIALS_DIRECTORY/spawn.database-url` when present and falling back to
/// `SPAWN_DATABASE_URL`.
pub(crate) fn database_url_secret() -> Result<SecretString, String> {
    if let Some(url) = credential_secret("spawn.database-url")? {
        return Ok(url);
    }
    required_env("SPAWN_DATABASE_URL").map(SecretString::new)
}

/// Resolve libpq passfile location at the CLI boundary (`PGPASSFILE` else `$HOME/.pgpass`).
pub(crate) fn pg_passfile() -> Option<PathBuf> {
    spawn_postgres::resolve_passfile_path(
        process_var_os("PGPASSFILE").as_deref(),
        process_var_os("HOME").as_deref(),
    )
}

/// Explicit libpq connect options injected from the CLI environment boundary.
pub(crate) fn pg_connect_options(statement_timeout: Option<std::time::Duration>) -> ConnectOptions {
    ConnectOptions {
        passfile: pg_passfile(),
        statement_timeout,
    }
}

/// Explicit libpq default identity fields read at the CLI environment boundary.
pub(crate) fn libpq_defaults() -> LibpqDefaults {
    LibpqDefaults {
        port: env_value("PGPORT").and_then(|port| port.trim().parse().ok()),
        user: env_value("PGUSER").or_else(|| env_value("USER")),
        database: env_value("PGDATABASE"),
    }
}

pub(crate) fn open_store() -> Result<PostgresStore, String> {
    let url = database_url_secret()?;
    PostgresStore::connect_with_options(url.expose_secret(), &pg_connect_options(None))
        .map_err(|error| error.to_string())
}

/// Whether this host runs the supervisor (`SPAWN_SUPERVISOR` is set).
pub(crate) fn supervised() -> bool {
    env_value("SPAWN_SUPERVISOR").is_some()
}

/// The `spawn` program every caller names: in the terminals the Bridge
/// starts, in the commands the dispatcher submits, and in the supervisor's
/// charter. `SPAWN_PROGRAM`, else the current executable, else `spawn`.
pub(crate) fn spawn_program() -> String {
    resolve_spawn_program(env_value("SPAWN_PROGRAM"), std::env::current_exe().ok())
}

fn resolve_spawn_program(configured: Option<String>, current: Option<PathBuf>) -> String {
    match configured {
        Some(program) => program,
        None => current.map_or_else(|| "spawn".to_string(), |path| path.display().to_string()),
    }
}

/// `--root`, else `SPAWN_WORKSPACE_ROOT`, resolved through its symlinks,
/// once, here (`spawn_host::canonical_root`). An engine's process sees its
/// workspace under the resolved path, and files its transcript under it:
/// the mounts, the panes, the workspace ids and the transcript paths all
/// derive from this one root, so no two of them can name a workspace two
/// ways.
pub(crate) fn workspace_root(flags: &Flags) -> Option<String> {
    resolve_workspace_root(flags.get("root"), env_value("SPAWN_WORKSPACE_ROOT"))
        .map(|root| canonical_workspace_root(&root))
}

/// `root` resolved through its symlinks ([`workspace_root`]).
fn canonical_workspace_root(root: &str) -> String {
    spawn_host::canonical_root(std::path::Path::new(root))
        .display()
        .to_string()
}

fn resolve_workspace_root(flag: Option<String>, environment: Option<String>) -> Option<String> {
    flag.or(environment)
}

/// The oldest git Spawn runs on. Merges of main into a branch, the Bridge's
/// and the integrator's, take main's merge rules from its `.gitattributes`
/// with the global option `git --attr-source=<main>` (a bare repository
/// reads no in-tree attributes otherwise). Git 2.41 introduced that option,
/// and `git merge-tree` crashed when given it until Git 2.43 fixed that, so
/// 2.43 is the first git whose merges work.
pub(crate) const MIN_GIT: (u32, u32) = (2, 43);

/// Major and minor version of `git --version`'s answer (`git version
/// 2.56.0`, `git version 2.39.5 (Apple Git-154)`, `git version
/// 2.45.1.windows.1`).
fn git_version(answer: &str) -> Option<(u32, u32)> {
    let version = answer.trim().strip_prefix("git version ")?;
    let mut parts = version.split(['.', ' ']);
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    Some((major, minor))
}

/// `Ok` when `answer` (what `git --version` printed) names [`MIN_GIT`] or
/// newer; otherwise why not, in words that say what to install.
fn check_git_version(answer: &str) -> Result<(), String> {
    let (major, minor) = MIN_GIT;
    match git_version(answer) {
        Some(found) if found >= MIN_GIT => Ok(()),
        Some((found_major, found_minor)) => Err(format!(
            "git {found_major}.{found_minor} is too old: Spawn needs git {major}.{minor} or later \
             (merges take main's .gitattributes through `git --attr-source`, which \
             `git merge-tree` runs without crashing since {major}.{minor})"
        )),
        None => Err(format!(
            "cannot read the git version from {:?}; Spawn needs git {major}.{minor} or later",
            answer.trim()
        )),
    }
}

/// Check once, at start, that the `git` on `PATH` is [`MIN_GIT`] or newer,
/// so an old git fails with a clear error instead of an unknown option in
/// the middle of a merge.
pub(crate) fn require_git() -> Result<(), String> {
    let output = crate::sources::controller_git()
        .arg("--version")
        .output()
        .map_err(|error| format!("run git --version: {error}"))?;
    check_git_version(&String::from_utf8_lossy(&output.stdout))
}

/// Pause between loop passes: `SPAWN_LOOP_INTERVAL_MS`, 500 by default.
/// Each pass reads every live engine's transcript and screen, so a short
/// pause is how quickly the fleet notices anything; the cost is a few reads.
pub(crate) fn loop_interval() -> std::time::Duration {
    std::time::Duration::from_millis(
        env_value("SPAWN_LOOP_INTERVAL_MS")
            .and_then(|text| text.parse().ok())
            .unwrap_or(500),
    )
}

/// The backend `value` (`SPAWN_WORKSPACE_BACKEND`) names: `d6` when unset or empty;
/// any retired or unknown value fails closed via [`spawn_host::WorkspaceBackend::parse_strict`].
pub(crate) fn workspace_backend(value: Option<&str>) -> Result<WorkspaceBackend, String> {
    let Some(trimmed) = value.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(WorkspaceBackend::D6);
    };
    match spawn_host::WorkspaceBackend::parse_strict(trimmed) {
        Ok(spawn_host::WorkspaceBackend::D6) => Ok(WorkspaceBackend::D6),
        Err(spawn_host::BackendNameError::Retired(retired)) => Err(format!(
            "SPAWN_WORKSPACE_BACKEND={retired:?} names retired workspace backend \
             {retired}: only d6 (the default) is supported"
        )),
        Err(spawn_host::BackendNameError::Unsupported(name)) => Err(format!(
            "SPAWN_WORKSPACE_BACKEND={name:?} names no workspace backend: only d6 (the \
             default) is supported"
        )),
    }
}

/// Default bounded L1 `tmpfs` budget in MiB when `SPAWN_D6_TMPFS_ROOT` is configured
/// without `SPAWN_D6_TMPFS_BUDGET_MB`.
pub(crate) const DEFAULT_D6_TMPFS_BUDGET_MB: u64 = 2048;

/// Optional runtime configuration for the opt-in `d6` workspace backend.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct D6RuntimeConfig {
    /// `SPAWN_D6_CAS_DIR`: override for the CAS Merkle + `refs.journal` directory.
    pub(crate) cas_dir: Option<PathBuf>,
    /// `SPAWN_D6_TMPFS_ROOT`: opt-in bounded L1 `tmpfs` upperdir directory.
    pub(crate) tmpfs_root: Option<PathBuf>,
    /// `SPAWN_D6_TMPFS_BUDGET_MB`: hard L1 memory budget in MiB (`2048` default when `tmpfs_root` set).
    pub(crate) tmpfs_budget_mb: Option<u64>,
}

fn parse_abs_dir(var_name: &str, raw: Option<&str>) -> Result<Option<PathBuf>, String> {
    let Some(text) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let path = std::path::Path::new(text);
    if !path.is_absolute() {
        return Err(format!(
            "{var_name}={text:?} must be an absolute directory path"
        ));
    }
    Ok(Some(spawn_host::canonical_root(path)))
}

fn parse_positive_u64(var_name: &str, raw: Option<&str>) -> Result<Option<u64>, String> {
    let Some(text) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    match text.parse::<u64>() {
        Ok(value) if value > 0 => Ok(Some(value)),
        _ => Err(format!(
            "{var_name}={text:?} must be a positive whole number of MiB"
        )),
    }
}

impl D6RuntimeConfig {
    /// Parse `SPAWN_D6_*` configuration values explicitly (unit-testable without mutating env).
    pub(crate) fn parse(
        cas_dir: Option<&str>,
        tmpfs_root: Option<&str>,
        tmpfs_budget_mb: Option<&str>,
    ) -> Result<Self, String> {
        Ok(Self {
            cas_dir: parse_abs_dir("SPAWN_D6_CAS_DIR", cas_dir)?,
            tmpfs_root: parse_abs_dir("SPAWN_D6_TMPFS_ROOT", tmpfs_root)?,
            tmpfs_budget_mb: parse_positive_u64("SPAWN_D6_TMPFS_BUDGET_MB", tmpfs_budget_mb)?,
        })
    }

    /// Read and validate `SPAWN_D6_*` settings from the process environment.
    pub(crate) fn from_env() -> Result<Self, String> {
        Self::parse(
            env_value("SPAWN_D6_CAS_DIR").as_deref(),
            env_value("SPAWN_D6_TMPFS_ROOT").as_deref(),
            env_value("SPAWN_D6_TMPFS_BUDGET_MB").as_deref(),
        )
    }

    /// Resolved CAS root under workspace `root`.
    pub(crate) fn effective_cas_dir(&self, root: &std::path::Path) -> PathBuf {
        if let Some(dir) = &self.cas_dir {
            return dir.clone();
        }
        root.join(".d6").join("cas")
    }

    /// Bounded L1 `tmpfs` policy when `SPAWN_D6_TMPFS_ROOT` is configured.
    pub(crate) fn l1_policy(&self) -> Option<spawn_host::d6_workspace::L1TmpfsPolicy> {
        self.tmpfs_root.as_ref().map(|tmpfs_root| {
            spawn_host::d6_workspace::L1TmpfsPolicy::new(
                tmpfs_root,
                self.tmpfs_budget_mb.unwrap_or(DEFAULT_D6_TMPFS_BUDGET_MB),
            )
        })
    }
}

/// How existing-root markers are inspected (in production via [`spawn_host::root_backend`],
/// or stubbed in unit tests).
pub(crate) struct Probes<'a> {
    /// Read the root marker/directory state ([`spawn_host::root_backend`])
    /// fail-closed before accepting a pure-D6 root.
    pub(crate) marked:
        &'a dyn Fn(&std::path::Path) -> Result<Option<spawn_host::WorkspaceBackend>, String>,
}

impl Probes<'static> {
    /// The host's own reader for an existing root marker ([`spawn_host::root_backend`]).
    pub(crate) fn host() -> Self {
        fn marked(root: &std::path::Path) -> Result<Option<spawn_host::WorkspaceBackend>, String> {
            spawn_host::root_backend(root).map_err(|error| error.to_string())
        }
        Self { marked: &marked }
    }
}

/// The backend the workspaces under one root run on ([`WorkspaceBackend::D6`]):
/// every store of the process is pure D6, and the root is claimed for D6
/// ([`spawn_host::claim_root`]), refusing legacy markers/directories fail-closed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkspaceSettings {
    /// `SPAWN_WORKSPACE_BACKEND` as given (`d6` when unset or `"d6"`).
    pub(crate) configured: WorkspaceBackend,
    /// The active concrete host workspace backend (`D6`).
    pub(crate) active: spawn_host::WorkspaceBackend,
    /// D6 runtime configuration (`SPAWN_D6_*`).
    pub(crate) d6: D6RuntimeConfig,
    /// File size cap (`SPAWN_MAX_FILE_MB`) applied to checkpoints in the opened store.
    pub(crate) max_file_bytes: u64,
}

impl WorkspaceSettings {
    /// Resolve `configured` under `root`, probing `root` fail-closed for retired backends.
    pub(crate) fn resolve(
        configured: WorkspaceBackend,
        root: &std::path::Path,
        probes: &Probes<'_>,
        max_file_bytes: u64,
    ) -> Result<Self, String> {
        let _ = (probes.marked)(root)?;
        Ok(Self {
            configured,
            active: configured,
            d6: D6RuntimeConfig::default(),
            max_file_bytes,
        })
    }

    /// Attach explicit [`D6RuntimeConfig`] settings (builder for tests and callers).
    #[must_use]
    pub(crate) fn with_d6(mut self, d6: D6RuntimeConfig) -> Self {
        self.d6 = d6;
        self
    }

    /// The settings the environment gives for `root`
    /// (`SPAWN_WORKSPACE_BACKEND`, `SPAWN_D6_*`), resolved on the host and
    /// the root claimed for `d6` ([`spawn_host::claim_root`]), once per root and
    /// process.
    pub(crate) fn from_env(root: &std::path::Path) -> Result<Self, String> {
        static RESOLVED: std::sync::OnceLock<
            std::sync::Mutex<HashMap<PathBuf, Result<WorkspaceSettings, String>>>,
        > = std::sync::OnceLock::new();
        let configured = workspace_backend(env_value("SPAWN_WORKSPACE_BACKEND").as_deref())?;
        let d6 = D6RuntimeConfig::from_env()?;
        let max_file_bytes = workspace_max_file_bytes();
        let mut resolved = RESOLVED
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        resolved
            .entry(root.to_path_buf())
            .or_insert_with(|| {
                let settings =
                    Self::resolve(configured, root, &Probes::host(), max_file_bytes)?.with_d6(d6);
                let cas_dir = settings.d6.effective_cas_dir(root);
                spawn_host::CasMerkleStore::open(cas_dir.clone()).map_err(|error| {
                    format!("open D6 CAS store at {}: {error}", cas_dir.display())
                })?;
                settings.claim(root)?;
                Ok(settings)
            })
            .clone()
    }

    /// Claim `root` for `d6` ([`spawn_host::claim_root`]).
    pub(crate) fn claim(&self, root: &std::path::Path) -> Result<(), String> {
        spawn_host::claim_root(root, self.active)
    }

    /// What `spawn mission show` says of the backend of `root`, read and
    /// never written: no root is made.
    pub(crate) fn peek(root: &std::path::Path) -> serde_json::Value {
        if let Err(error) = D6RuntimeConfig::from_env() {
            return serde_json::json!({ "error": error });
        }
        Self::peek_with(
            workspace_backend(env_value("SPAWN_WORKSPACE_BACKEND").as_deref()),
            spawn_host::root_backend(root).map_err(|error| error.to_string()),
        )
    }

    /// [`Self::peek`] of the environment's answers and the root's marker.
    pub(crate) fn peek_with(
        configured: Result<WorkspaceBackend, String>,
        marked: Result<Option<spawn_host::WorkspaceBackend>, String>,
    ) -> serde_json::Value {
        let (configured, marked) = match (configured, marked) {
            (Ok(configured), Ok(marked)) => (configured, marked),
            (Err(error), _) | (_, Err(error)) => {
                return serde_json::json!({ "error": error });
            }
        };
        serde_json::json!({
            "configured": configured.name(),
            "active": spawn_host::WorkspaceBackend::D6.name(),
            "root": marked.map(spawn_host::WorkspaceBackend::name),
        })
    }

    fn open_cas_store(
        &self,
        root: &std::path::Path,
    ) -> Result<std::sync::Arc<spawn_host::CasMerkleStore>, String> {
        let cas_dir = self.d6.effective_cas_dir(root);
        let cas = spawn_host::CasMerkleStore::open(&cas_dir)
            .map_err(|error| format!("open D6 CAS store at {}: {error}", cas_dir.display()))?;
        Ok(std::sync::Arc::new(cas))
    }

    fn build_d6_store(
        &self,
        repo: &std::path::Path,
        root: &std::path::Path,
        cas: std::sync::Arc<spawn_host::CasMerkleStore>,
        ledger: spawn_host::workspace::DynRefLedger,
    ) -> spawn_host::LocalWorkspaceStore {
        let mut opts = spawn_host::workspace::D6StoreOptions::new(cas, ledger, self.max_file_bytes);
        if let Some(policy) = self.d6.l1_policy() {
            opts = opts.with_l1_policy(policy);
        }
        spawn_host::LocalWorkspaceStore::d6(repo.to_string_lossy().into_owned(), root, opts)
    }

    /// Construct a store bound directly to `pg` for the D6 backend, automatically
    /// binding `<cas_root>/.gc-fence` on fresh roots and checking sequence alignment.
    pub(crate) fn store_with_pg(
        &self,
        repo: &std::path::Path,
        root: &std::path::Path,
        pg: std::sync::Arc<PostgresStore>,
    ) -> Result<spawn_host::LocalWorkspaceStore, String> {
        let cas = self.open_cas_store(root)?;
        crate::storage::ensure_store_gc_fence_bound(&cas, &pg)?;
        let ledger: spawn_host::workspace::DynRefLedger =
            std::sync::Arc::new(crate::sources::PostgresRefLedger::new(pg));
        Ok(self.build_d6_store(repo, root, cas, ledger))
    }

    /// The D6 store for `repo`, workspaces under `root`.
    pub(crate) fn store(
        &self,
        repo: &std::path::Path,
        root: &std::path::Path,
    ) -> spawn_host::LocalWorkspaceStore {
        let cas = self
            .open_cas_store(root)
            .unwrap_or_else(|error| panic!("{error}"));
        let ledger: spawn_host::workspace::DynRefLedger = std::sync::Arc::new(
            crate::sources::LazyPgRefLedger::new_for_cas(std::sync::Arc::clone(&cas)),
        );
        self.build_d6_store(repo, root, cas, ledger)
    }

    /// Builds this backend's store for any repository, workspaces under
    /// `root` ([`crate::sources::Factory`]).
    pub(crate) fn factory(&self, root: &std::path::Path) -> crate::sources::Factory {
        let settings = self.clone();
        let root = root.to_path_buf();
        std::sync::Arc::new(move |repo: &std::path::Path| settings.store(repo, &root))
    }

    /// The D6 mission store over `repo` and `root`, for a
    /// one-shot change (a merge of main, a set-aside:
    /// [`crate::sources::MissionWorkspaces::one_shot`]).
    pub(crate) fn one_shot(
        &self,
        repo: &std::path::Path,
        root: &std::path::Path,
        store: std::sync::Arc<PostgresStore>,
    ) -> crate::sources::MissionWorkspaces {
        let default = self
            .store_with_pg(repo, root, std::sync::Arc::clone(&store))
            .unwrap_or_else(|error| panic!("{error}"));
        crate::sources::MissionWorkspaces::one_shot(&default, root, store, self.factory(root))
    }

    /// The line `spawn loop` says at start.
    pub(crate) fn said(&self, root: &std::path::Path) -> String {
        format!(
            "workspace backend {} under {} (SPAWN_WORKSPACE_BACKEND={})",
            self.active.name(),
            root.display(),
            self.configured.name(),
        )
    }
}

/// Environment variable overriding the TOML file searched for `[auth.profiles.<name>]`.
pub(crate) const AUTH_CONFIG_ENV: &str = "SPAWN_AUTH_CONFIG";

/// Environment variable overriding the root directory for isolated `native_login` profile dirs.
pub(crate) const AUTH_PROFILES_DIR_ENV: &str = "SPAWN_AUTH_PROFILES_DIR";

fn non_empty_env(env_lookup: &dyn Fn(&str) -> Option<String>, name: &str) -> Option<String> {
    env_lookup(name).filter(|value| !value.trim().is_empty())
}

fn default_auth_config_path_with(env_lookup: &dyn Fn(&str) -> Option<String>) -> PathBuf {
    if let Some(xdg) = non_empty_env(env_lookup, "XDG_CONFIG_HOME") {
        return PathBuf::from(xdg).join("spawn").join("auth.toml");
    }
    if let Some(home) = non_empty_env(env_lookup, "HOME") {
        return PathBuf::from(home)
            .join(".config")
            .join("spawn")
            .join("auth.toml");
    }
    PathBuf::from(".spawn").join("auth.toml")
}

fn default_spawn_toml_path_with(env_lookup: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    if let Some(xdg) = non_empty_env(env_lookup, "XDG_CONFIG_HOME") {
        return Some(PathBuf::from(xdg).join("spawn").join("spawn.toml"));
    }
    non_empty_env(env_lookup, "HOME").map(|home| {
        PathBuf::from(home)
            .join(".config")
            .join("spawn")
            .join("spawn.toml")
    })
}

/// Persistent rolling 7-day hardware telemetry ring cache file for `#/hardware`
/// (`GET /api/hardware`).
///
/// Precedence: `SPAWN_HARDWARE_TELEMETRY_CACHE` ->
/// `$SPAWN_DATA_ROOT/hardware-telemetry-history.json` ->
/// `$XDG_DATA_HOME/spawn/hardware-telemetry-history.json` ->
/// `$XDG_CACHE_HOME/spawn/hardware-telemetry-history.json` ->
/// `$HOME/.local/share/spawn/hardware-telemetry-history.json` ->
/// `.spawn/hardware-telemetry-history.json`.
pub(crate) fn hardware_telemetry_cache_path() -> PathBuf {
    hardware_telemetry_cache_path_with(&|name| env_value(name))
}

fn hardware_telemetry_cache_path_with(env_lookup: &dyn Fn(&str) -> Option<String>) -> PathBuf {
    if let Some(explicit) = non_empty_env(env_lookup, "SPAWN_HARDWARE_TELEMETRY_CACHE") {
        return PathBuf::from(explicit);
    }
    if let Some(data_root) = non_empty_env(env_lookup, "SPAWN_DATA_ROOT") {
        return PathBuf::from(data_root).join("hardware-telemetry-history.json");
    }
    if let Some(xdg_data) = non_empty_env(env_lookup, "XDG_DATA_HOME") {
        return PathBuf::from(xdg_data)
            .join("spawn")
            .join("hardware-telemetry-history.json");
    }
    if let Some(xdg_cache) = non_empty_env(env_lookup, "XDG_CACHE_HOME") {
        return PathBuf::from(xdg_cache)
            .join("spawn")
            .join("hardware-telemetry-history.json");
    }
    if let Some(home) = non_empty_env(env_lookup, "HOME") {
        return PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("spawn")
            .join("hardware-telemetry-history.json");
    }
    PathBuf::from(".spawn").join("hardware-telemetry-history.json")
}

/// Resolve the TOML file path used when writing `[auth.profiles.<name>]`.
///
/// Precedence: explicit `--config <path>` -> `SPAWN_AUTH_CONFIG` ->
/// `$XDG_CONFIG_HOME/spawn/auth.toml` -> `$HOME/.config/spawn/auth.toml` ->
/// `.spawn/auth.toml`.
pub(crate) fn auth_config_write_path_with(
    explicit: Option<&Path>,
    env_lookup: &dyn Fn(&str) -> Option<String>,
) -> PathBuf {
    if let Some(path) = explicit {
        return path.to_path_buf();
    }
    if let Some(path) = non_empty_env(env_lookup, AUTH_CONFIG_ENV) {
        return PathBuf::from(path);
    }
    default_auth_config_path_with(env_lookup)
}

/// Resolve the TOML file path used when reading `[auth.profiles.<name>]`.
///
/// Precedence: explicit `--config <path>` -> `SPAWN_AUTH_CONFIG` -> existing
/// default `auth.toml` -> existing `SPAWN_CONFIG` -> existing default `spawn.toml` ->
/// default `auth.toml`.
pub(crate) fn auth_config_read_path_with(
    explicit: Option<&Path>,
    env_lookup: &dyn Fn(&str) -> Option<String>,
    exists: &dyn Fn(&Path) -> bool,
) -> PathBuf {
    if let Some(path) = explicit {
        return path.to_path_buf();
    }
    if let Some(path) = non_empty_env(env_lookup, AUTH_CONFIG_ENV) {
        return PathBuf::from(path);
    }
    let default_auth = default_auth_config_path_with(env_lookup);
    if exists(&default_auth) {
        return default_auth;
    }
    if let Some(spawn_cfg) = non_empty_env(env_lookup, "SPAWN_CONFIG").map(PathBuf::from)
        && exists(&spawn_cfg)
    {
        return spawn_cfg;
    }
    if let Some(spawn_toml) = default_spawn_toml_path_with(env_lookup)
        && exists(&spawn_toml)
    {
        return spawn_toml;
    }
    default_auth
}

/// Resolve the isolated root directory for `native_login` auth profile directories.
///
/// Precedence: `SPAWN_AUTH_PROFILES_DIR` -> `$XDG_STATE_HOME/spawn/auth-profiles` ->
/// `$XDG_DATA_HOME/spawn/auth-profiles` -> `$HOME/.local/state/spawn/auth-profiles`.
/// Refuses to fall back to shared `/tmp` directories when none of these env vars exist.
pub(crate) fn auth_profiles_root_dir_with(
    env_lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<PathBuf, String> {
    if let Some(dir) = non_empty_env(env_lookup, AUTH_PROFILES_DIR_ENV) {
        return Ok(PathBuf::from(dir));
    }
    if let Some(xdg) = non_empty_env(env_lookup, "XDG_STATE_HOME") {
        return Ok(PathBuf::from(xdg).join("spawn").join("auth-profiles"));
    }
    if let Some(xdg) = non_empty_env(env_lookup, "XDG_DATA_HOME") {
        return Ok(PathBuf::from(xdg).join("spawn").join("auth-profiles"));
    }
    if let Some(home) = non_empty_env(env_lookup, "HOME") {
        return Ok(PathBuf::from(home)
            .join(".local")
            .join("state")
            .join("spawn")
            .join("auth-profiles"));
    }
    Err(
        "cannot resolve isolated auth profiles directory: set SPAWN_AUTH_PROFILES_DIR, \
         XDG_STATE_HOME, XDG_DATA_HOME, or HOME (shared temp fallback is refused)"
            .to_string(),
    )
}

/// Resolve [`auth_config_write_path_with`] against the process environment.
pub(crate) fn auth_config_write_path(explicit: Option<&Path>) -> PathBuf {
    auth_config_write_path_with(explicit, &|name| env_value(name))
}

/// Resolve [`auth_config_read_path_with`] against the process environment and filesystem.
pub(crate) fn auth_config_read_path(explicit: Option<&Path>) -> PathBuf {
    auth_config_read_path_with(explicit, &|name| env_value(name), &Path::exists)
}

/// Resolve [`auth_profiles_root_dir_with`] against the process environment.
pub(crate) fn auth_profiles_root_dir() -> Result<PathBuf, String> {
    auth_profiles_root_dir_with(&|name| env_value(name))
}

/// Optional local D6 CAS root configured for checkpoint integrity verification
/// and corruption fallback (`SPAWN_CAS_DIR`).
pub(crate) fn checkpoint_cas_dir() -> Option<PathBuf> {
    env_value("SPAWN_CAS_DIR").map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_git_and_backend_contract_matrix() {
        assert_eq!(message_taken_bound(None), (120_000, None));
        assert_eq!(message_taken_bound(Some(" 0 ")), (0, None));
        for bad in ["1.5", "-3", "two", "6s"] {
            let (b, w) = message_taken_bound(Some(bad));
            assert_eq!(b, 120_000);
            assert!(w.unwrap().contains("SPAWN_MESSAGE_TAKEN_SECS"));
        }
        assert_eq!(
            resolve_spawn_program(Some("/opt/spawn".into()), Some(PathBuf::from("/bin/x"))),
            "/opt/spawn"
        );
        assert_eq!(
            resolve_spawn_program(None, Some(PathBuf::from("/usr/local/bin/spawn"))),
            "/usr/local/bin/spawn"
        );
        assert_eq!(resolve_spawn_program(None, None), "spawn");
        assert_eq!(
            resolve_workspace_root(Some("/flag".into()), Some("/env".into())).as_deref(),
            Some("/flag")
        );
        assert_eq!(
            resolve_workspace_root(None, Some("/env".into())).as_deref(),
            Some("/env")
        );
        assert_eq!(resolve_workspace_root(None, None), None);
        assert_eq!(
            git_version("git version 2.39.5 (Apple Git-154)"),
            Some((2, 39))
        );
        assert_eq!(git_version("git version 3.0"), Some((3, 0)));
        assert_eq!(git_version("hub version 2.14.2"), None);
        assert!(check_git_version("git version 2.43.0").is_ok());
        assert!(check_git_version("git version 3.1.0").is_ok());
        let old = check_git_version("git version 2.42.0").unwrap_err();
        assert!(
            old.contains("2.43 or later") && old.contains("--attr-source"),
            "{old}"
        );
        assert!(check_git_version("not git").is_err());
        require_git().expect("host git new enough");
        assert!(not_set("SPAWN_DATABASE_URL").contains("spawn.env"));
        assert_eq!(not_set("SPAWN_OTHER"), "SPAWN_OTHER is not set");
        assert_eq!(check_terminal_backend(None), Ok(()));
        assert_eq!(check_terminal_backend(Some(" herdr ")), Ok(()));
        assert!(
            check_terminal_backend(Some("tmux"))
                .unwrap_err()
                .contains("removed")
        );
        assert!(
            check_terminal_backend(Some("screen"))
                .unwrap_err()
                .contains("herdr (the default)")
        );
        assert_eq!(herdr_mode(None), Ok(HerdrMode::Core));
        assert_eq!(herdr_mode(Some(" core ")), Ok(HerdrMode::Core));
        assert!(herdr_mode(Some("legacy")).unwrap_err().contains("retired"));
        assert!(herdr_mode(Some("tmux")).is_err());
    }

    #[test]
    fn workspace_root_resolves_symlinks_and_flags() {
        let base = std::env::temp_dir().join(format!("spawn-root-config-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("real/ws")).unwrap();
        std::os::unix::fs::symlink(base.join("real"), base.join("link")).unwrap();
        let real = std::fs::canonicalize(base.join("real/ws")).unwrap();
        let configured = base.join("link/ws").display().to_string();
        assert_eq!(
            canonical_workspace_root(&configured),
            real.display().to_string()
        );
        let flags = Flags::parse(&["--root".to_string(), configured]).unwrap();
        assert_eq!(
            workspace_root(&flags).as_deref(),
            Some(real.display().to_string().as_str())
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}

/// `--name value` arguments, as every subcommand takes them, and the
/// value-less switches a subcommand declares (`--no-gate`).
#[derive(Debug, Default)]
pub(crate) struct Flags {
    values: HashMap<String, String>,
    switches: HashSet<String>,
}

impl Flags {
    pub(crate) fn parse(arguments: &[String]) -> Result<Self, String> {
        Self::parse_with_switches(arguments, &[])
    }

    /// As [`Flags::parse`], except that the names in `switches` take no
    /// value: a switch followed by a word that is not a flag is refused
    /// (`--no-gate x`), and every other flag still needs its value.
    pub(crate) fn parse_with_switches(
        arguments: &[String],
        switches: &[&str],
    ) -> Result<Self, String> {
        let mut flags = Self::default();
        let mut rest = arguments.iter().peekable();
        while let Some(word) = rest.next() {
            let Some(name) = word.strip_prefix("--") else {
                return Err(format!("unexpected argument {word}"));
            };
            if switches.contains(&name) {
                if let Some(next) = rest.peek()
                    && !next.starts_with("--")
                {
                    return Err(format!("--{name} takes no value, found {next}"));
                }
                flags.switches.insert(name.to_string());
                continue;
            }
            let Some(next) = rest.next() else {
                return Err(format!("--{name} needs a value"));
            };
            if next.starts_with("--") {
                return Err(format!("--{name} needs a value, found {next}"));
            }
            flags.values.insert(name.to_string(), next.clone());
        }
        Ok(flags)
    }

    /// Whether the switch `name` was given.
    pub(crate) fn switch(&self, name: &str) -> bool {
        self.switches.contains(name)
    }

    pub(crate) fn get(&self, name: &str) -> Option<String> {
        self.values.get(name).cloned()
    }

    /// The names of the flags given (values only, not switches), in no
    /// order.
    pub(crate) fn names(&self) -> impl Iterator<Item = &str> {
        self.values.keys().map(String::as_str)
    }

    pub(crate) fn required(&self, name: &str) -> Result<String, String> {
        self.get(name)
            .ok_or_else(|| format!("--{name} is required"))
    }
}

/// Rejects removed (`tmux`) or unknown `SPAWN_TERMINAL_BACKEND` values; only
/// unset, empty, or `"herdr"` is accepted.
fn check_terminal_backend(value: Option<&str>) -> Result<(), String> {
    match value.map(str::trim) {
        None | Some("" | "herdr") => Ok(()),
        Some("tmux") => Err(
            "SPAWN_TERMINAL_BACKEND=\"tmux\" is no longer supported: tmux has been removed; \
             use herdr (the default)"
                .to_string(),
        ),
        Some(other) => Err(format!(
            "SPAWN_TERMINAL_BACKEND={other:?} names no terminal backend: only herdr (the default) \
             is supported"
        )),
    }
}

/// How many Herdr server shards `SPAWN_HERDR_SHARDS` configures (`1` when unset
/// or empty; `1..=spawn_host::MAX_SHARDS`).
pub(crate) fn herdr_shards(value: Option<&str>) -> Result<usize, String> {
    let Some(text) = value.map(str::trim).filter(|text| !text.is_empty()) else {
        return Ok(1);
    };
    match text.parse::<usize>() {
        Ok(shards) if (1..=spawn_host::MAX_SHARDS).contains(&shards) => Ok(shards),
        _ => Err(format!(
            "SPAWN_HERDR_SHARDS={text:?} must be a whole number from 1 to {}",
            spawn_host::MAX_SHARDS
        )),
    }
}

/// Which Herdr implementation backs `SPAWN_TERMINAL_BACKEND=herdr`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HerdrMode {
    /// Embedded `herdr-core` daemon via `spawn-hc` (the only supported engine).
    Core,
}

/// Selects [`HerdrMode`] from `SPAWN_HERDR_MODE` (`core` by default).
pub(crate) fn herdr_mode(value: Option<&str>) -> Result<HerdrMode, String> {
    match value.map(str::trim) {
        None | Some("" | "core") => Ok(HerdrMode::Core),
        Some("legacy") => Err(
            "SPAWN_HERDR_MODE=\"legacy\" is no longer supported: legacy external herdr has \
             been retired; use core (embedded spawn-hc, the default)"
                .to_string(),
        ),
        Some(other) => Err(format!(
            "SPAWN_HERDR_MODE={other:?} names no herdr engine: only core (the default) is supported"
        )),
    }
}

fn sibling_spawn_hc() -> String {
    if let Some(program) = env_value("SPAWN_HERDR_CORE_PROGRAM") {
        return program;
    }
    if let Ok(exe) = std::env::current_exe() {
        for dir in [exe.parent(), exe.parent().and_then(std::path::Path::parent)]
            .into_iter()
            .flatten()
        {
            let candidate = dir.join("spawn-hc");
            if candidate.is_file() {
                return candidate.display().to_string();
            }
        }
    }
    "spawn-hc".to_string()
}

/// The terminal host the environment describes: embedded `herdr-core` via
/// `spawn-hc` on the session `SPAWN_HERDR_SESSION` (`spawn` by default),
/// sharded across `SPAWN_HERDR_SHARDS` independent servers when greater than 1.
pub(crate) fn terminal_host() -> Result<spawn_host::LocalTerminalHost, String> {
    check_terminal_backend(env_value("SPAWN_TERMINAL_BACKEND").as_deref())?;
    let HerdrMode::Core = herdr_mode(env_value("SPAWN_HERDR_MODE").as_deref())?;
    let session = env_or("SPAWN_HERDR_SESSION", spawn_host::DEFAULT_SESSION);
    let shards = herdr_shards(env_value("SPAWN_HERDR_SHARDS").as_deref())?;
    let host_env = terminal_host_env();
    Ok(if shards == 1 {
        spawn_host::LocalTerminalHost::HerdrCore(
            spawn_host::HerdrCoreHost::on_session(&sibling_spawn_hc(), &session, host_env)
                .map_err(|error| format!("SPAWN_HERDR_SESSION: {}", error.0))?,
        )
    } else {
        spawn_host::LocalTerminalHost::HerdrPool(
            spawn_host::HerdrPool::on_core_session(
                &sibling_spawn_hc(),
                &session,
                shards,
                &host_env,
            )
            .map_err(|error| format!("SPAWN_HERDR_SESSION: {}", error.0))?,
        )
    })
}

#[cfg(test)]
mod workspace_tests {
    use super::*;
    use crate::config_file::{ConfigOrigin, SpawnConfig};
    use serde_json::json;
    use std::collections::{HashMap, HashSet};
    use std::path::{Path, PathBuf};

    #[allow(clippy::unnecessary_wraps)]
    fn unmarked(_: &Path) -> Result<Option<spawn_host::WorkspaceBackend>, String> {
        Ok(None)
    }

    fn probes<'a>() -> Probes<'a> {
        Probes { marked: &unmarked }
    }

    fn make_env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        move |name: &str| map.get(name).cloned()
    }

    #[test]
    fn d6_workspace_backend_settings_and_runtime_config_matrix() {
        assert_eq!(workspace_backend(None), Ok(WorkspaceBackend::D6));
        assert_eq!(workspace_backend(Some(" d6 ")), Ok(WorkspaceBackend::D6));
        for retired in ["git", "auto", "cow", "overlay", "d6-shadow", "btrfs"] {
            assert!(
                workspace_backend(Some(retired))
                    .unwrap_err()
                    .contains("only d6")
            );
        }
        assert_eq!(herdr_shards(None), Ok(1));
        assert_eq!(herdr_shards(Some(" 16 ")), Ok(16));
        assert!(herdr_shards(Some("0")).is_err() && herdr_shards(Some("65")).is_err());

        let def = D6RuntimeConfig::parse(None, None, None).unwrap();
        assert_eq!(
            def.effective_cas_dir(Path::new("/srv/work")),
            PathBuf::from("/srv/work/.d6/cas")
        );
        assert!(def.l1_policy().is_none());
        let cfg = D6RuntimeConfig::parse(
            Some(" /var/lib/d6-cas "),
            Some("/dev/shm/d6-l1"),
            Some("4096"),
        )
        .unwrap();
        assert_eq!(cfg.l1_policy().unwrap().tmpfs_budget_mb, 4096);
        assert!(D6RuntimeConfig::parse(Some("relative/cas"), None, None).is_err());
        assert!(D6RuntimeConfig::parse(None, Some("relative/tmpfs"), None).is_err());
        assert!(D6RuntimeConfig::parse(None, None, Some("0")).is_err());

        let peek = WorkspaceSettings::peek_with;
        assert_eq!(
            peek(Ok(WorkspaceBackend::D6), Ok(None)),
            json!({"configured": "d6", "active": "d6", "root": null})
        );
        assert!(
            peek(
                Ok(WorkspaceBackend::D6),
                Err("retired workspace backend \"git\"".into())
            )["error"]
                .is_string()
        );

        let base = crate::storage::tests::scratch("config-d6-roots");
        std::fs::create_dir_all(base.join("legacy-agent")).unwrap();
        std::fs::write(base.join("legacy-agent/.git"), "gitdir: /nowhere\n").unwrap();
        let host = Probes::host();
        assert!(
            WorkspaceSettings::resolve(
                WorkspaceBackend::D6,
                &base,
                &host,
                spawn_host::DEFAULT_MAX_FILE_BYTES
            )
            .is_err()
        );
        let d6_root = base.join("d6-root");
        spawn_host::claim_root(&d6_root, spawn_host::WorkspaceBackend::D6).unwrap();
        let resolved = WorkspaceSettings::resolve(
            WorkspaceBackend::D6,
            &d6_root,
            &host,
            spawn_host::DEFAULT_MAX_FILE_BYTES,
        )
        .unwrap();
        assert_eq!(resolved.active, spawn_host::WorkspaceBackend::D6);
        assert_eq!(
            resolved.store(Path::new("/r.git"), &d6_root).backend_name(),
            "d6"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn credential_secret_and_fail_closed_permission_matrix() {
        use std::os::unix::fs::PermissionsExt;
        let secret = SecretString::new("TopSecretValue_001");
        assert_eq!(format!("{secret:?}"), "[REDACTED]");
        assert_eq!(secret.expose_secret(), "TopSecretValue_001");

        let cfg = SpawnConfig::from_toml_str_with(
            "schema_version = 1\n[instance]\ndata_dir = \"/srv/spawn\"\n",
            &|_| None,
        )
        .unwrap();
        assert_eq!(
            cfg.field_origins().get("instance"),
            Some(&ConfigOrigin::File)
        );
        assert_eq!(
            cfg.field_origins().get("database"),
            Some(&ConfigOrigin::Default)
        );

        let dir = crate::storage::tests::scratch("config-load-credential");
        assert_eq!(load_credential_file(None, "spawn.database-url"), Ok(None));
        let canary = "canary-cred-val-8391";
        for (name, content, mode) in [
            ("spawn.database-url", format!("{canary}\n"), 0o400),
            ("backup.key.k1", format!("{canary}\r\n"), 0o600),
        ] {
            let p = dir.join(name);
            std::fs::write(&p, content).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
            assert_eq!(
                load_credential_secret(Some(&dir), name)
                    .unwrap()
                    .map(SecretString::into_inner),
                Some(canary.to_string())
            );
        }
        let mut errs = Vec::new();
        for (name, bytes, mode) in [
            ("empty.cred", b"".as_slice(), 0o600),
            ("multi.cred", b"a\nb\n", 0o600),
            ("badutf8.cred", &[0xff, 0xfe], 0o600),
            ("leaky.cred", format!("{canary}\n").as_bytes(), 0o640),
        ] {
            let p = dir.join(name);
            std::fs::write(&p, bytes).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
            errs.push(load_credential_secret(Some(&dir), name).unwrap_err());
        }
        std::os::unix::fs::symlink(dir.join("backup.key.k1"), dir.join("sym.cred")).unwrap();
        errs.push(load_credential_file(Some(&dir), "sym.cred").unwrap_err());
        errs.push(load_credential_secret(Some(&dir), "sym.cred").unwrap_err());
        for err in &errs {
            assert!(
                err.starts_with("credential ") && !err.contains(canary),
                "{err}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn path_precedence_matrix() {
        let full = make_env(&[
            (AUTH_CONFIG_ENV, "/srv/auth.toml"),
            ("HOME", "/home/u"),
            (AUTH_PROFILES_DIR_ENV, "/var/lib/spawn/auth-profiles"),
        ]);
        assert_eq!(
            auth_config_write_path_with(Some(Path::new("/etc/a.toml")), &full),
            PathBuf::from("/etc/a.toml")
        );
        assert_eq!(
            auth_config_write_path_with(None, &full),
            PathBuf::from("/srv/auth.toml")
        );
        assert_eq!(
            auth_profiles_root_dir_with(&full).unwrap(),
            PathBuf::from("/var/lib/spawn/auth-profiles")
        );
        assert!(
            auth_profiles_root_dir_with(&make_env(&[]))
                .unwrap_err()
                .contains("refused")
        );
        let home_cfg = make_env(&[
            ("HOME", "/home/u"),
            ("SPAWN_CONFIG", "/etc/spawn/spawn.toml"),
        ]);
        assert_eq!(
            auth_config_read_path_with(None, &home_cfg, &|p| p
                == Path::new("/etc/spawn/spawn.toml")),
            PathBuf::from("/etc/spawn/spawn.toml")
        );
        assert_eq!(
            FeatureCoverageSource::resolve_with(
                make_env(&[("SPAWN_FEATURE_COVERAGE_SNAPSHOT", "/var/cov.json")]),
                Path::new("/cwd")
            ),
            FeatureCoverageSource::PrecomputedSnapshot {
                snapshot_path: PathBuf::from("/var/cov.json")
            }
        );
        assert_eq!(
            FeatureCoverageSource::resolve_with(
                make_env(&[("SPAWN_FEATURE_ROOT", "/srv/repo")]),
                Path::new("/cwd")
            ),
            FeatureCoverageSource::LiveRepo {
                root: PathBuf::from("/srv/repo"),
                registry: PathBuf::from("/srv/repo/docs/feature-map/registry.json")
            }
        );
        assert_eq!(
            upgrade_state_path_with(make_env(&[
                ("SPAWN_RSI_DIR", "/rsi"),
                ("SPAWN_LIVE", "/live")
            ])),
            Some(PathBuf::from("/rsi/upgrade-state.json"))
        );
        assert_eq!(
            canonical_spawn_mission_repo_with(make_env(&[
                ("SPAWN_MISSION_REPO", "relative/x"),
                ("HOME", "/home/u")
            ])),
            Some(PathBuf::from(
                "/home/u/.local/share/spawn-rsi/missions/spawn.git"
            ))
        );
        let dirs: HashSet<PathBuf> = [PathBuf::from("/srv/root/rsi/backlog")]
            .into_iter()
            .collect();
        assert_eq!(
            spawn_backlog_fallback_with(
                make_env(&[
                    ("SPAWN_FEATURE_BACKLOG", "rel"),
                    ("SPAWN_FEATURE_ROOT", "/srv/root")
                ]),
                |p| dirs.contains(p)
            ),
            Some(PathBuf::from("/srv/root/rsi/backlog"))
        );
    }

    #[test]
    fn translate_cache_and_ttl_matrix() {
        assert_eq!(
            feature_translate_cache_path_with(make_env(&[("XDG_CACHE_HOME", "/xdg")])),
            Some(PathBuf::from("/xdg/spawn/feature-map-zh-cache.json"))
        );
        assert_eq!(
            feature_translate_llm_config_with(make_env(&[("DEEPSEEK_API_KEY", "sk")]), None)
                .unwrap()
                .protocol,
            FeatureTranslateProtocol::OpenAiChat
        );
        assert!(
            feature_translate_llm_config_with(
                make_env(&[
                    ("SPAWN_FEATURE_TRANSLATE_DISABLED", "true"),
                    ("DEEPSEEK_API_KEY", "sk")
                ]),
                None
            )
            .is_none()
        );
        assert_eq!(
            hardware_telemetry_cache_path_with(&make_env(&[("SPAWN_DATA_ROOT", "/srv/data")])),
            PathBuf::from("/srv/data/hardware-telemetry-history.json")
        );
        let default_ttl = DEFAULT_FEATURE_BASELINE_TTL_SECS
            .saturating_mul(1_000)
            .cast_signed();
        assert_eq!(feature_baseline_ttl_ms_from(Some("0")), default_ttl);
        assert_eq!(feature_baseline_ttl_ms_from(Some("3600")), 3_600_000);
        assert_eq!(
            feature_rollback_grace_ms_from(Some("999999999")),
            default_ttl
        );
        assert_eq!(feature_runtime_probe_ttl_ms_from(Some("10")), 60_000);
        assert_eq!(
            feature_runtime_probe_ttl_ms_from(Some("999999")),
            86_400_000
        );
    }

    #[test]
    fn pure_d6_settings_claim_and_store_with_pg_bind_gc_fence() {
        let schema_a = spawn_postgres::testing::TestSchema::new("cfg_bind_fence_a");
        let pg_a = std::sync::Arc::new(schema_a.store());
        let schema_b = spawn_postgres::testing::TestSchema::new("cfg_bind_fence_b");
        let pg_b = std::sync::Arc::new(schema_b.store());
        let root = crate::storage::tests::scratch("config-pg-bind-fence");
        let settings = WorkspaceSettings::resolve(
            WorkspaceBackend::D6,
            &root,
            &probes(),
            spawn_host::DEFAULT_MAX_FILE_BYTES,
        )
        .unwrap();
        settings.claim(&root).unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join(spawn_host::BACKEND_MARKER)).unwrap(),
            "d6\n"
        );
        assert!(!root.join(".d6/cas/.gc-fence").exists());
        let local = settings
            .store_with_pg(Path::new("proj-a"), &root, pg_a)
            .unwrap();
        assert_eq!(local.backend_name(), "d6");
        assert!(root.join(".d6/cas/.gc-fence").is_file());
        let err = settings
            .store_with_pg(Path::new("proj-a"), &root, pg_b)
            .unwrap_err();
        assert!(
            err.contains("GC fence") || err.contains("mismatch"),
            "{err}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
