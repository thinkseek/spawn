//! Environment/flag configuration and PostgreSQL/host store resolution.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::io::{Read, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use spawn_node_proto::codec::EMPTY_SHA256;
use spawn_node_proto::sigv4::{SigV4, uri_encode};
use spawn_postgres::{ConnectOptions, LibpqDefaults, PostgresStore};
use zeroize::Zeroizing;

pub(crate) use crate::config_file::SecretString;
pub(crate) use spawn_host::WorkspaceBackend;

pub(crate) const CREDENTIAL_EXIT_CODE: i32 = 78;
/// Hard upper bound for credential and key material read by the CLI.
pub(crate) const MAX_CREDENTIAL_BYTES: usize = 64 * 1024;

/// Read at most [`MAX_CREDENTIAL_BYTES`] from `reader`, failing closed on overflow.
pub(crate) fn read_capped(mut reader: impl Read, what: &str) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    reader
        .by_ref()
        .take(MAX_CREDENTIAL_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("{what}: {e}"))?;
    if bytes.len() > MAX_CREDENTIAL_BYTES {
        return Err(format!("{what}: exceeds {MAX_CREDENTIAL_BYTES} bytes"));
    }
    Ok(bytes)
}

pub(crate) fn open_credential_file(
    cred_dir: Option<&Path>,
    id: &str,
) -> Result<Option<(PathBuf, fs::File)>, String> {
    let Some(dir) = cred_dir else { return Ok(None) };
    let path = dir.join(id);
    #[cfg(unix)]
    let file = match rustix::fs::open(
        &path,
        rustix::fs::OFlags::RDONLY
            | rustix::fs::OFlags::NOFOLLOW
            | rustix::fs::OFlags::NONBLOCK
            | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    ) {
        Ok(fd) => fs::File::from(fd),
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(rustix::io::Errno::LOOP) => {
            return Err(format!("credential {id} must be a regular file"));
        }
        Err(e) => return Err(format!("credential {id}: {e}")),
    };
    #[cfg(not(unix))]
    let file = match fs::File::open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("credential {id}: {e}")),
    };
    let meta = file
        .metadata()
        .map_err(|e| format!("credential {id}: {e}"))?;
    if !meta.file_type().is_file() {
        return Err(format!("credential {id} must be a regular file"));
    }
    if meta.len() == 0 {
        return Err(format!("credential {id} is empty"));
    }
    if meta.len() > MAX_CREDENTIAL_BYTES as u64 {
        return Err(format!(
            "credential {id} exceeds {MAX_CREDENTIAL_BYTES} bytes"
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode() & 0o777;
        if !matches!(mode, 0o400 | 0o600) {
            return Err(format!(
                "credential {id} has mode {mode:o}: must be 0400 or 0600"
            ));
        }
    }
    Ok(Some((path, file)))
}

pub(crate) fn load_credential_file(
    cred_dir: Option<&Path>,
    id: &str,
) -> Result<Option<PathBuf>, String> {
    Ok(open_credential_file(cred_dir, id)?.map(|(path, _)| path))
}

pub(crate) fn load_credential_secret(
    cred_dir: Option<&Path>,
    id: &str,
) -> Result<Option<SecretString>, String> {
    let Some((_, mut file)) = open_credential_file(cred_dir, id)? else {
        return Ok(None);
    };
    let bytes = read_capped(&mut file, &format!("credential {id}"))?;
    let raw =
        String::from_utf8(bytes).map_err(|_| format!("credential {id} is not valid UTF-8"))?;
    let trimmed = raw
        .strip_suffix('\n')
        .map_or(raw.as_str(), |r| r.strip_suffix('\r').unwrap_or(r));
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

#[allow(clippy::disallowed_methods)]
pub(crate) fn process_var(name: &str) -> Result<String, std::env::VarError> {
    std::env::var(name)
}

#[allow(clippy::disallowed_methods)]
pub(crate) fn process_var_os(name: &str) -> Option<std::ffi::OsString> {
    std::env::var_os(name)
}

#[allow(clippy::disallowed_methods)]
pub(crate) fn process_var_keys() -> Vec<std::ffi::OsString> {
    std::env::vars_os().map(|(k, _)| k).collect()
}

pub(crate) fn process_env_for_config(name: &str) -> Option<String> {
    process_var(name).ok()
}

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
    process_var(name).ok().filter(|v| !v.is_empty())
}

fn env_path_os(name: &str) -> Option<PathBuf> {
    process_var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn env_path_trimmed(name: &str) -> Option<PathBuf> {
    env_value(name)
        .filter(|v| !v.trim().is_empty())
        .map(PathBuf::from)
}

pub(crate) fn home_dir() -> Option<PathBuf> {
    env_path_os("HOME")
}
pub(crate) fn workspace_root_dir() -> Option<PathBuf> {
    env_path_os("SPAWN_WORKSPACE_ROOT")
}
pub(crate) fn data_root_dir() -> Option<PathBuf> {
    env_path_os("SPAWN_DATA_ROOT")
}

pub(crate) fn workspace_max_file_bytes() -> u64 {
    spawn_host::workspace_rules::max_file_bytes(process_var("SPAWN_MAX_FILE_MB").ok().as_deref())
}

pub(crate) fn collector_mask_config() -> spawn_host::CollectorMaskConfig {
    spawn_host::CollectorMaskConfig {
        tool: env_path_os("SPAWN_ARCHIVE_LOCATIONS_TOOL"),
        sandbox: process_var("SPAWN_GATE_SANDBOX").ok(),
    }
}

pub(crate) fn herdr_discovery_env() -> spawn_host::HerdrDiscoveryEnv {
    spawn_host::HerdrDiscoveryEnv {
        hc_socket: env_path_trimmed("HC_SOCKET"),
        xdg_runtime_dir: env_path_os("XDG_RUNTIME_DIR"),
    }
}

pub(crate) struct GatewayAdminBridgeConfig {
    pub(crate) url: String,
    pub(crate) token: SecretString,
}

const GATEWAY_ADMIN_URL_ENV: &str = "SPAWN_NODE_GATEWAY_ADMIN_URL";
const GATEWAY_ADMIN_TOKEN_FILE_ENV: &str = "SPAWN_NODE_GATEWAY_ADMIN_TOKEN_FILE";
const GATEWAY_ADMIN_MIN_TOKEN: usize = 16;
const GATEWAY_ADMIN_MAX_TOKEN_FILE: u64 = 4096;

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
            Ok(Some(GatewayAdminBridgeConfig {
                url: trimmed_url,
                token: SecretString::new(
                    read_token_file(GATEWAY_ADMIN_TOKEN_FILE_ENV, &path)?.as_str(),
                ),
            }))
        }
        _ => Err(format!(
            "{GATEWAY_ADMIN_URL_ENV} and {GATEWAY_ADMIN_TOKEN_FILE_ENV} go together: set both or neither"
        )),
    }
}

pub(crate) fn read_token_file(
    env_name: &str,
    path: &Path,
) -> Result<zeroize::Zeroizing<String>, String> {
    let text =
        crate::config_file::read_private_secret_file(env_name, path, GATEWAY_ADMIN_MAX_TOKEN_FILE)?;
    let trimmed = text.trim();
    if trimmed.len() < GATEWAY_ADMIN_MIN_TOKEN || !trimmed.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(format!(
            "{env_name} {} must hold one token of at least {GATEWAY_ADMIN_MIN_TOKEN} visible ASCII bytes",
            path.display()
        ));
    }
    Ok(zeroize::Zeroizing::new(trimmed.to_string()))
}

pub(crate) fn terminal_host_env() -> spawn_host::TerminalHostEnv {
    spawn_host::TerminalHostEnv {
        home: home_dir(),
        xdg_state_home: env_value("XDG_STATE_HOME").map(PathBuf::from),
        xdg_config_home: env_value("XDG_CONFIG_HOME").map(PathBuf::from),
        xdg_runtime_dir: env_value("XDG_RUNTIME_DIR").map(PathBuf::from),
        runtime_base: None,
        scrubbed_env_keys: spawn_host::TerminalHostEnv::collect_scrubbed_keys(process_var_keys()),
    }
}

pub(crate) fn serve_local_open() -> bool {
    process_var("SPAWN_SERVE_LOCAL_OPEN").is_ok_and(|v| v == "1")
}
pub(crate) fn systemd_sockets() -> listenfd::ListenFd {
    listenfd::ListenFd::from_env()
}
pub(crate) fn notify_socket() -> Option<std::ffi::OsString> {
    process_var_os("NOTIFY_SOCKET")
}
pub(crate) fn reload_file() -> Option<PathBuf> {
    env_value("SPAWN_RELOAD_FILE").map(PathBuf::from)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FeatureCoverageSource {
    LiveRepo { root: PathBuf, registry: PathBuf },
    PrecomputedSnapshot { snapshot_path: PathBuf },
}

impl FeatureCoverageSource {
    pub(crate) fn resolve_with<F: Fn(&str) -> Option<String>>(env: F, cwd: &Path) -> Self {
        if let Some(p) = non_empty_env(&env, "SPAWN_FEATURE_COVERAGE_SNAPSHOT") {
            return Self::PrecomputedSnapshot {
                snapshot_path: PathBuf::from(p),
            };
        }
        let root = non_empty_env(&env, "SPAWN_FEATURE_ROOT")
            .map_or_else(|| cwd.to_path_buf(), PathBuf::from);
        let registry = non_empty_env(&env, "SPAWN_FEATURE_REGISTRY").map_or_else(
            || root.join(crate::feature_inventory::DEFAULT_REGISTRY_REL),
            PathBuf::from,
        );
        Self::LiveRepo { root, registry }
    }
}

pub(crate) fn feature_root_override() -> Option<PathBuf> {
    env_path_trimmed("SPAWN_FEATURE_ROOT")
}
pub(crate) fn feature_registry_override() -> Option<PathBuf> {
    env_path_trimmed("SPAWN_FEATURE_REGISTRY")
}

fn non_empty_abs(env: &dyn Fn(&str) -> Option<String>, name: &str) -> Option<PathBuf> {
    env(name).and_then(|v| {
        let t = v.trim();
        (!t.is_empty() && Path::new(t).is_absolute()).then(|| PathBuf::from(t))
    })
}

fn first_env_path(
    env: &dyn Fn(&str) -> Option<String>,
    candidates: &[(&str, &str)],
) -> Option<PathBuf> {
    for &(var, suffix) in candidates {
        if let Some(base) = non_empty_env(env, var) {
            let p = PathBuf::from(base);
            return Some(if suffix.is_empty() { p } else { p.join(suffix) });
        }
    }
    None
}

pub(crate) fn spawn_backlog_fallback() -> Option<PathBuf> {
    spawn_backlog_fallback_with(env_value, Path::is_dir)
}

fn spawn_backlog_fallback_with<F: Fn(&str) -> Option<String>, E: Fn(&Path) -> bool>(
    env: F,
    is_dir: E,
) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    for (var, suffix) in [
        ("SPAWN_FEATURE_BACKLOG", ""),
        ("SPAWN_FEATURE_ROOT", "rsi/backlog"),
        ("SPAWN_RSI_DIR", "controllers/spawn/rsi/backlog"),
        ("SPAWN_LIVE", "controllers/spawn/rsi/backlog"),
    ] {
        if let Some(base) = non_empty_abs(&env, var) {
            candidates.push(if suffix.is_empty() {
                base
            } else {
                base.join(suffix)
            });
        }
    }
    if let Some(reg) = non_empty_abs(&env, "SPAWN_FEATURE_REGISTRY") {
        fn name(p: &Path) -> Option<&str> {
            p.file_name().and_then(|s| s.to_str())
        }
        let p1 = reg.parent();
        let p2 = p1.and_then(Path::parent);
        if name(&reg) == Some("registry.json")
            && p1.and_then(name) == Some("feature-map")
            && p2.and_then(name) == Some("docs")
        {
            if let Some(root) = p2.and_then(Path::parent) {
                candidates.push(root.join("rsi/backlog"));
            }
        } else {
            candidates.extend(
                reg.ancestors()
                    .skip(1)
                    .take(3)
                    .map(|a| a.join("rsi/backlog")),
            );
        }
    }
    if let Some(home) = non_empty_abs(&env, "HOME") {
        candidates.push(home.join(".local/share/spawn-rsi/controllers/spawn/rsi/backlog"));
    }
    candidates.into_iter().find(|c| is_dir(c))
}

pub(crate) fn feature_translate_cache_path() -> Option<PathBuf> {
    feature_translate_cache_path_with(env_value)
}

fn feature_translate_cache_path_with<F: Fn(&str) -> Option<String>>(env: F) -> Option<PathBuf> {
    first_env_path(
        &env,
        &[
            ("SPAWN_FEATURE_TRANSLATE_CACHE", ""),
            ("XDG_CACHE_HOME", "spawn/feature-map-zh-cache.json"),
            ("HOME", ".cache/spawn/feature-map-zh-cache.json"),
        ],
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FeatureTranslateProtocol {
    OpenAiChat,
    AnthropicMessages,
}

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
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "" | "off" | "none" | "disabled" | "0" | "false"
    )
}

pub(crate) fn feature_translate_llm_config() -> Option<FeatureTranslateLlmConfig> {
    if env_value("SPAWN_FEATURE_TRANSLATE_DISABLED").is_some_and(|v| is_truthy_flag(&v)) {
        return None;
    }
    feature_translate_llm_config_with(
        env_value,
        credential_secret("deepseek.api-key").ok().flatten(),
    )
}

fn feature_translate_llm_config_with<F: Fn(&str) -> Option<String>>(
    env: F,
    deepseek_cred: Option<SecretString>,
) -> Option<FeatureTranslateLlmConfig> {
    use FeatureTranslateProtocol::{AnthropicMessages, OpenAiChat};
    if env("SPAWN_FEATURE_TRANSLATE_DISABLED").is_some_and(|v| is_truthy_flag(&v)) {
        return None;
    }
    let secret =
        |n: &str| env(n).and_then(|v| (!v.trim().is_empty()).then(|| SecretString::new(v.trim())));
    let explicit_model = non_empty_env(&env, "SPAWN_FEATURE_TRANSLATE_MODEL");
    if let Some(url) = non_empty_env(&env, "SPAWN_FEATURE_TRANSLATE_URL") {
        let protocol = match non_empty_env(&env, "SPAWN_FEATURE_TRANSLATE_PROTOCOL")
            .as_deref()
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("anthropic") => AnthropicMessages,
            Some("openai") => OpenAiChat,
            _ if url.contains("/messages") => AnthropicMessages,
            _ => OpenAiChat,
        };
        let def = if protocol == AnthropicMessages {
            "passthrough/deepseek-v4-1-flash-261214"
        } else {
            "deepseek-chat"
        };
        return Some(FeatureTranslateLlmConfig {
            url,
            model: explicit_model.unwrap_or_else(|| def.to_string()),
            api_key: secret("SPAWN_FEATURE_TRANSLATE_API_KEY"),
            protocol,
        });
    }
    let chat_url = |base_var: &str, default_base: &str| {
        let base = non_empty_env(&env, base_var).unwrap_or_else(|| default_base.to_string());
        let t = base.trim_end_matches('/');
        if t.ends_with("/chat/completions") {
            t.to_string()
        } else {
            format!("{t}/chat/completions")
        }
    };
    if let Some(api_key) = deepseek_cred.or_else(|| secret("DEEPSEEK_API_KEY")) {
        return Some(FeatureTranslateLlmConfig {
            url: chat_url("DEEPSEEK_BASE_URL", "https://api.deepseek.com"),
            model: explicit_model.unwrap_or_else(|| "deepseek-chat".to_string()),
            api_key: Some(api_key),
            protocol: OpenAiChat,
        });
    }
    if let Some(api_key) = secret("OPENAI_API_KEY") {
        return Some(FeatureTranslateLlmConfig {
            url: chat_url("OPENAI_BASE_URL", "https://api.openai.com/v1"),
            model: explicit_model.unwrap_or_else(|| "gpt-4o-mini".to_string()),
            api_key: Some(api_key),
            protocol: OpenAiChat,
        });
    }
    if let Some(api_key) = secret("ANTHROPIC_API_KEY") {
        let base = non_empty_env(&env, "ANTHROPIC_BASE_URL")
            .unwrap_or_else(|| "https://api.anthropic.com".to_string());
        let t = base.trim_end_matches('/');
        let url = if t.ends_with("/v1/messages") || t.ends_with("/messages") {
            t.to_string()
        } else if t.ends_with("/v1") {
            format!("{t}/messages")
        } else {
            format!("{t}/v1/messages")
        };
        return Some(FeatureTranslateLlmConfig {
            url,
            model: explicit_model
                .unwrap_or_else(|| "passthrough/deepseek-v4-1-flash-261214".to_string()),
            api_key: Some(api_key),
            protocol: AnthropicMessages,
        });
    }
    if let Some(relay) = non_empty_env(&env, "SPAWN_MODEL_RELAY").filter(|v| !is_disabled_url(v)) {
        return Some(FeatureTranslateLlmConfig {
            url: format!("{}/v1/messages", relay.trim_end_matches('/')),
            model: explicit_model.unwrap_or_else(|| "deepseek-chat".to_string()),
            api_key: secret("SPAWN_FEATURE_TRANSLATE_API_KEY"),
            protocol: AnthropicMessages,
        });
    }
    None
}

pub(crate) fn feature_coverage_source() -> FeatureCoverageSource {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    FeatureCoverageSource::resolve_with(env_value, &cwd)
}

pub(crate) fn upgrade_state_path() -> Option<PathBuf> {
    upgrade_state_path_with(env_value)
}

fn upgrade_state_path_with<F: Fn(&str) -> Option<String>>(env: F) -> Option<PathBuf> {
    env("SPAWN_RSI_DIR")
        .or_else(|| env("SPAWN_LIVE"))
        .map(PathBuf::from)
        .or_else(|| env("HOME").map(|h| PathBuf::from(h).join(".local/share/spawn-rsi")))
        .map(|d| d.join("upgrade-state.json"))
}

pub(crate) fn canonical_spawn_mission_repo() -> Option<PathBuf> {
    canonical_spawn_mission_repo_with(env_value)
}

fn canonical_spawn_mission_repo_with<F: Fn(&str) -> Option<String>>(env: F) -> Option<PathBuf> {
    for (var, suffix) in [
        ("SPAWN_MISSION_REPO", ""),
        ("SPAWN_LIVE", "missions/spawn.git"),
        ("SPAWN_RSI_DIR", "missions/spawn.git"),
    ] {
        if let Some(base) = non_empty_abs(&env, var) {
            return Some(if suffix.is_empty() {
                base
            } else {
                base.join(suffix)
            });
        }
    }
    if let Some(fr) = non_empty_abs(&env, "SPAWN_FEATURE_ROOT")
        && fr.file_name().and_then(|s| s.to_str()) == Some("spawn")
        && let Some(ctrl) = fr
            .parent()
            .filter(|p| p.file_name().and_then(|s| s.to_str()) == Some("controllers"))
        && let Some(live) = ctrl.parent()
    {
        return Some(live.join("missions/spawn.git"));
    }
    non_empty_abs(&env, "HOME").map(|h| h.join(".local/share/spawn-rsi/missions/spawn.git"))
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ServePoolEnv {
    pub(crate) reads: Option<String>,
    pub(crate) writes: Option<String>,
    pub(crate) node: Option<String>,
    pub(crate) events: Option<String>,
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

pub(crate) const MESSAGE_TAKEN_SECS: u64 = 120;

fn secs_to_ms(secs: u64) -> i64 {
    i64::try_from(secs.saturating_mul(1_000)).unwrap_or(i64::MAX)
}

pub(crate) fn message_taken_bound(text: Option<&str>) -> (i64, Option<String>) {
    let default = secs_to_ms(MESSAGE_TAKEN_SECS);
    let Some(text) = text else {
        return (default, None);
    };
    match text.trim().parse::<u64>() {
        Ok(secs) => (secs_to_ms(secs), None),
        Err(_) => (
            default,
            Some(format!(
                "SPAWN_MESSAGE_TAKEN_SECS: {text:?} is not a whole number of seconds; using {MESSAGE_TAKEN_SECS}"
            )),
        ),
    }
}

pub(crate) fn message_taken_ms() -> i64 {
    static BOUND: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    *BOUND.get_or_init(|| {
        let (bound, warning) =
            message_taken_bound(env_value("SPAWN_MESSAGE_TAKEN_SECS").as_deref());
        if let Some(w) = warning {
            eprintln!("spawn warning: {w}");
        }
        bound
    })
}

pub(crate) fn env_or(name: &str, fallback: &str) -> String {
    env_value(name).unwrap_or_else(|| fallback.to_string())
}

pub(crate) const DEFAULT_FEATURE_BASELINE_TTL_SECS: u64 = 7 * 24 * 3_600;
pub(crate) const DEFAULT_FEATURE_ROLLBACK_GRACE_SECS: u64 = 24 * 3_600;
pub(crate) const DEFAULT_FEATURE_RUNTIME_PROBE_TTL_SECS: u64 = 3_600;

pub(crate) fn feature_baseline_ttl_ms_from(text: Option<&str>) -> i64 {
    secs_to_ms(
        text.and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|&s| s > 0)
            .unwrap_or(DEFAULT_FEATURE_BASELINE_TTL_SECS),
    )
}

pub(crate) fn feature_rollback_grace_ms_from(text: Option<&str>) -> i64 {
    secs_to_ms(
        text.and_then(|v| v.trim().parse::<u64>().ok())
            .map_or(DEFAULT_FEATURE_ROLLBACK_GRACE_SECS, |s| {
                s.min(DEFAULT_FEATURE_BASELINE_TTL_SECS)
            }),
    )
}

pub(crate) fn feature_runtime_probe_ttl_ms_from(text: Option<&str>) -> i64 {
    secs_to_ms(
        text.and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|&s| s > 0)
            .map_or(DEFAULT_FEATURE_RUNTIME_PROBE_TTL_SECS, |s| {
                s.clamp(60, 86_400)
            }),
    )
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

pub(crate) const DATABASE_URL_SOURCE: &str = "spawn reads SPAWN_DATABASE_URL from its \
     environment only: on a fleet host it is in the loop's spawn.env (source that file \
     first); elsewhere export SPAWN_DATABASE_URL as a postgres:// connection string";

pub(crate) fn required_env(name: &str) -> Result<String, String> {
    env_value(name).ok_or_else(|| not_set(name))
}

fn not_set(name: &str) -> String {
    if name == "SPAWN_DATABASE_URL" {
        format!("{name} is not set; {DATABASE_URL_SOURCE}")
    } else {
        format!("{name} is not set")
    }
}

pub(crate) fn database_url_secret() -> Result<SecretString, String> {
    if let Some(url) = credential_secret("spawn.database-url")? {
        return Ok(url);
    }
    required_env("SPAWN_DATABASE_URL").map(SecretString::new)
}

pub(crate) fn pg_passfile() -> Option<PathBuf> {
    spawn_postgres::resolve_passfile_path(
        process_var_os("PGPASSFILE").as_deref(),
        process_var_os("HOME").as_deref(),
    )
}

pub(crate) fn pg_connect_options(statement_timeout: Option<std::time::Duration>) -> ConnectOptions {
    ConnectOptions {
        passfile: pg_passfile(),
        statement_timeout,
    }
}

pub(crate) fn libpq_defaults() -> LibpqDefaults {
    LibpqDefaults {
        port: env_value("PGPORT").and_then(|p| p.trim().parse().ok()),
        user: env_value("PGUSER").or_else(|| env_value("USER")),
        database: env_value("PGDATABASE"),
    }
}

pub(crate) fn open_store() -> Result<PostgresStore, String> {
    let url = database_url_secret()?;
    PostgresStore::connect_with_options(url.expose_secret(), &pg_connect_options(None))
        .map_err(|e| e.to_string())
}

pub(crate) fn supervised() -> bool {
    env_value("SPAWN_SUPERVISOR").is_some()
}

pub(crate) fn spawn_program() -> String {
    resolve_spawn_program(env_value("SPAWN_PROGRAM"), std::env::current_exe().ok())
}

fn resolve_spawn_program(configured: Option<String>, current: Option<PathBuf>) -> String {
    configured
        .unwrap_or_else(|| current.map_or_else(|| "spawn".to_string(), |p| p.display().to_string()))
}

pub(crate) fn workspace_root(flags: &Flags) -> Option<String> {
    resolve_workspace_root(flags.get("root"), env_value("SPAWN_WORKSPACE_ROOT"))
        .map(|r| canonical_workspace_root(&r))
}

fn canonical_workspace_root(root: &str) -> String {
    spawn_host::canonical_root(Path::new(root))
        .display()
        .to_string()
}

fn resolve_workspace_root(flag: Option<String>, environment: Option<String>) -> Option<String> {
    flag.or(environment)
}

pub(crate) const MIN_GIT: (u32, u32) = (2, 43);

fn git_version(answer: &str) -> Option<(u32, u32)> {
    let mut parts = answer
        .trim()
        .strip_prefix("git version ")?
        .split(['.', ' ']);
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

fn check_git_version(answer: &str) -> Result<(), String> {
    let (major, minor) = MIN_GIT;
    match git_version(answer) {
        Some(found) if found >= MIN_GIT => Ok(()),
        Some((fm, fn_)) => Err(format!(
            "git {fm}.{fn_} is too old: Spawn needs git {major}.{minor} or later \
             (merges take main's .gitattributes through `git --attr-source`, which \
             `git merge-tree` runs without crashing since {major}.{minor})"
        )),
        None => Err(format!(
            "cannot read the git version from {:?}; Spawn needs git {major}.{minor} or later",
            answer.trim()
        )),
    }
}

pub(crate) fn require_git() -> Result<(), String> {
    let out = crate::sources::controller_git()
        .arg("--version")
        .output()
        .map_err(|e| format!("run git --version: {e}"))?;
    check_git_version(&String::from_utf8_lossy(&out.stdout))
}

pub(crate) fn loop_interval() -> std::time::Duration {
    std::time::Duration::from_millis(
        env_value("SPAWN_LOOP_INTERVAL_MS")
            .and_then(|t| t.parse().ok())
            .unwrap_or(500),
    )
}

pub(crate) fn workspace_backend(value: Option<&str>) -> Result<WorkspaceBackend, String> {
    let Some(t) = value.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(WorkspaceBackend::D6);
    };
    match spawn_host::WorkspaceBackend::parse_strict(t) {
        Ok(spawn_host::WorkspaceBackend::D6) => Ok(WorkspaceBackend::D6),
        Err(spawn_host::BackendNameError::Retired(r)) => Err(format!(
            "SPAWN_WORKSPACE_BACKEND={r:?} names retired workspace backend {r}: only d6 (the default) is supported"
        )),
        Err(spawn_host::BackendNameError::Unsupported(n)) => Err(format!(
            "SPAWN_WORKSPACE_BACKEND={n:?} names no workspace backend: only d6 (the default) is supported"
        )),
    }
}

pub(crate) const DEFAULT_D6_TMPFS_BUDGET_MB: u64 = 2048;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct D6RuntimeConfig {
    pub(crate) cas_dir: Option<PathBuf>,
    pub(crate) tmpfs_root: Option<PathBuf>,
    pub(crate) tmpfs_budget_mb: Option<u64>,
}

fn parse_abs_dir(var: &str, raw: Option<&str>) -> Result<Option<PathBuf>, String> {
    let Some(t) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let p = Path::new(t);
    if !p.is_absolute() {
        return Err(format!("{var}={t:?} must be an absolute directory path"));
    }
    Ok(Some(spawn_host::canonical_root(p)))
}

fn parse_positive_u64(var: &str, raw: Option<&str>) -> Result<Option<u64>, String> {
    let Some(t) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    match t.parse::<u64>() {
        Ok(v) if v > 0 => Ok(Some(v)),
        _ => Err(format!(
            "{var}={t:?} must be a positive whole number of MiB"
        )),
    }
}

impl D6RuntimeConfig {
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

    pub(crate) fn from_env() -> Result<Self, String> {
        Self::parse(
            env_value("SPAWN_D6_CAS_DIR").as_deref(),
            env_value("SPAWN_D6_TMPFS_ROOT").as_deref(),
            env_value("SPAWN_D6_TMPFS_BUDGET_MB").as_deref(),
        )
    }

    pub(crate) fn effective_cas_dir(&self, root: &Path) -> PathBuf {
        self.cas_dir.clone().unwrap_or_else(|| root.join(".d6/cas"))
    }

    pub(crate) fn l1_policy(&self) -> Option<spawn_host::d6_workspace::L1TmpfsPolicy> {
        self.tmpfs_root.as_ref().map(|r| {
            spawn_host::d6_workspace::L1TmpfsPolicy::new(
                r,
                self.tmpfs_budget_mb.unwrap_or(DEFAULT_D6_TMPFS_BUDGET_MB),
            )
        })
    }
}

pub(crate) struct Probes<'a> {
    pub(crate) marked: &'a dyn Fn(&Path) -> Result<Option<spawn_host::WorkspaceBackend>, String>,
}

impl Probes<'static> {
    pub(crate) fn host() -> Self {
        fn marked(root: &Path) -> Result<Option<spawn_host::WorkspaceBackend>, String> {
            spawn_host::root_backend(root).map_err(|e| e.to_string())
        }
        Self { marked: &marked }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkspaceSettings {
    pub(crate) configured: WorkspaceBackend,
    pub(crate) active: spawn_host::WorkspaceBackend,
    pub(crate) d6: D6RuntimeConfig,
    pub(crate) max_file_bytes: u64,
}

impl WorkspaceSettings {
    pub(crate) fn resolve(
        configured: WorkspaceBackend,
        root: &Path,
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

    #[must_use]
    pub(crate) fn with_d6(mut self, d6: D6RuntimeConfig) -> Self {
        self.d6 = d6;
        self
    }

    pub(crate) fn from_env(root: &Path) -> Result<Self, String> {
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
                let _ = settings.open_cas_store(root)?;
                settings.claim(root)?;
                Ok(settings)
            })
            .clone()
    }

    pub(crate) fn claim(&self, root: &Path) -> Result<(), String> {
        spawn_host::claim_root(root, self.active)
    }

    pub(crate) fn peek(root: &Path) -> serde_json::Value {
        if let Err(e) = D6RuntimeConfig::from_env() {
            return serde_json::json!({ "error": e });
        }
        Self::peek_with(
            workspace_backend(env_value("SPAWN_WORKSPACE_BACKEND").as_deref()),
            spawn_host::root_backend(root).map_err(|e| e.to_string()),
        )
    }

    pub(crate) fn peek_with(
        configured: Result<WorkspaceBackend, String>,
        marked: Result<Option<spawn_host::WorkspaceBackend>, String>,
    ) -> serde_json::Value {
        match (configured, marked) {
            (Ok(c), Ok(m)) => serde_json::json!({
                "configured": c.name(),
                "active": spawn_host::WorkspaceBackend::D6.name(),
                "root": m.map(spawn_host::WorkspaceBackend::name),
            }),
            (Err(e), _) | (_, Err(e)) => serde_json::json!({ "error": e }),
        }
    }

    fn open_cas_store(
        &self,
        root: &Path,
    ) -> Result<std::sync::Arc<spawn_host::CasMerkleStore>, String> {
        let cas_dir = self.d6.effective_cas_dir(root);
        let cas = spawn_host::CasMerkleStore::open(&cas_dir)
            .map_err(|e| format!("open D6 CAS store at {}: {e}", cas_dir.display()))?;
        Ok(std::sync::Arc::new(cas))
    }

    fn build_d6_store(
        &self,
        repo: &Path,
        root: &Path,
        cas: std::sync::Arc<spawn_host::CasMerkleStore>,
        ledger: spawn_host::workspace::DynRefLedger,
    ) -> spawn_host::LocalWorkspaceStore {
        let mut opts = spawn_host::workspace::D6StoreOptions::new(cas, ledger, self.max_file_bytes);
        if let Some(p) = self.d6.l1_policy() {
            opts = opts.with_l1_policy(p);
        }
        spawn_host::LocalWorkspaceStore::d6(repo.to_string_lossy().into_owned(), root, opts)
    }

    pub(crate) fn store_with_pg(
        &self,
        repo: &Path,
        root: &Path,
        pg: std::sync::Arc<PostgresStore>,
    ) -> Result<spawn_host::LocalWorkspaceStore, String> {
        let cas = self.open_cas_store(root)?;
        crate::storage::ensure_store_gc_fence_bound(&cas, &pg)?;
        let ledger: spawn_host::workspace::DynRefLedger =
            std::sync::Arc::new(crate::sources::PostgresRefLedger::new(pg));
        Ok(self.build_d6_store(repo, root, cas, ledger))
    }

    pub(crate) fn store(&self, repo: &Path, root: &Path) -> spawn_host::LocalWorkspaceStore {
        let cas = self.open_cas_store(root).unwrap_or_else(|e| panic!("{e}"));
        let ledger: spawn_host::workspace::DynRefLedger = std::sync::Arc::new(
            crate::sources::LazyPgRefLedger::new_for_cas(std::sync::Arc::clone(&cas)),
        );
        self.build_d6_store(repo, root, cas, ledger)
    }

    pub(crate) fn factory(&self, root: &Path) -> crate::sources::Factory {
        let (settings, root) = (self.clone(), root.to_path_buf());
        std::sync::Arc::new(move |repo: &Path| settings.store(repo, &root))
    }

    pub(crate) fn one_shot(
        &self,
        repo: &Path,
        root: &Path,
        store: std::sync::Arc<PostgresStore>,
    ) -> crate::sources::MissionWorkspaces {
        let default = self
            .store_with_pg(repo, root, std::sync::Arc::clone(&store))
            .unwrap_or_else(|e| panic!("{e}"));
        crate::sources::MissionWorkspaces::one_shot(&default, root, store, self.factory(root))
    }

    pub(crate) fn said(&self, root: &Path) -> String {
        format!(
            "workspace backend {} under {} (SPAWN_WORKSPACE_BACKEND={})",
            self.active.name(),
            root.display(),
            self.configured.name(),
        )
    }
}

fn non_empty_env(env: &dyn Fn(&str) -> Option<String>, name: &str) -> Option<String> {
    env(name).filter(|v| !v.trim().is_empty())
}

pub(crate) fn hardware_telemetry_cache_path() -> PathBuf {
    hardware_telemetry_cache_path_with(&|n| env_value(n))
}

fn hardware_telemetry_cache_path_with(env: &dyn Fn(&str) -> Option<String>) -> PathBuf {
    first_env_path(
        env,
        &[
            ("SPAWN_HARDWARE_TELEMETRY_CACHE", ""),
            ("SPAWN_DATA_ROOT", "hardware-telemetry-history.json"),
            ("XDG_DATA_HOME", "spawn/hardware-telemetry-history.json"),
            ("XDG_CACHE_HOME", "spawn/hardware-telemetry-history.json"),
            ("HOME", ".local/share/spawn/hardware-telemetry-history.json"),
        ],
    )
    .unwrap_or_else(|| PathBuf::from(".spawn/hardware-telemetry-history.json"))
}

pub(crate) fn checkpoint_cas_dir() -> Option<PathBuf> {
    env_value("SPAWN_CAS_DIR").map(PathBuf::from)
}

#[derive(Debug, Default)]
pub(crate) struct Flags {
    values: HashMap<String, String>,
    switches: HashSet<String>,
}

impl Flags {
    pub(crate) fn parse(arguments: &[String]) -> Result<Self, String> {
        Self::parse_with_switches(arguments, &[])
    }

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

    pub(crate) fn reject_unknown(&self, allowed: &[&str]) -> Result<(), String> {
        for name in self.values.keys().chain(&self.switches) {
            if !allowed.contains(&name.as_str()) {
                return Err(format!("unknown flag --{name}"));
            }
        }
        Ok(())
    }
    pub(crate) fn switch(&self, name: &str) -> bool {
        self.switches.contains(name)
    }
    pub(crate) fn get(&self, name: &str) -> Option<String> {
        self.values.get(name).cloned()
    }
    pub(crate) fn names(&self) -> impl Iterator<Item = &str> {
        self.values.keys().map(String::as_str)
    }
    pub(crate) fn required(&self, name: &str) -> Result<String, String> {
        self.get(name)
            .ok_or_else(|| format!("--{name} is required"))
    }
}

pub(crate) fn print_pretty(value: &serde_json::Value) {
    println!(
        "{}",
        serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".to_string())
    );
}

fn check_terminal_backend(value: Option<&str>) -> Result<(), String> {
    match value.map(str::trim) {
        None | Some("" | "herdr") => Ok(()),
        Some("tmux") => Err(
            "SPAWN_TERMINAL_BACKEND=\"tmux\" is no longer supported: tmux has been removed; use herdr (the default)".to_string(),
        ),
        Some(other) => Err(format!(
            "SPAWN_TERMINAL_BACKEND={other:?} names no terminal backend: only herdr (the default) is supported"
        )),
    }
}

pub(crate) fn herdr_shards(value: Option<&str>) -> Result<usize, String> {
    let Some(t) = value.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(1);
    };
    match t.parse::<usize>() {
        Ok(s) if (1..=spawn_host::MAX_SHARDS).contains(&s) => Ok(s),
        _ => Err(format!(
            "SPAWN_HERDR_SHARDS={t:?} must be a whole number from 1 to {}",
            spawn_host::MAX_SHARDS
        )),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HerdrMode {
    Core,
}

pub(crate) fn herdr_mode(value: Option<&str>) -> Result<HerdrMode, String> {
    match value.map(str::trim) {
        None | Some("" | "core") => Ok(HerdrMode::Core),
        Some("legacy") => Err(
            "SPAWN_HERDR_MODE=\"legacy\" is no longer supported: legacy external herdr has been retired; use core (embedded spawn-hc, the default)".to_string(),
        ),
        Some(other) => Err(format!(
            "SPAWN_HERDR_MODE={other:?} names no herdr engine: only core (the default) is supported"
        )),
    }
}

fn sibling_spawn_hc() -> String {
    if let Some(p) = env_value("SPAWN_HERDR_CORE_PROGRAM") {
        return p;
    }
    if let Ok(exe) = std::env::current_exe() {
        for dir in [exe.parent(), exe.parent().and_then(Path::parent)]
            .into_iter()
            .flatten()
        {
            let c = dir.join("spawn-hc");
            if c.is_file() {
                return c.display().to_string();
            }
        }
    }
    "spawn-hc".to_string()
}

pub(crate) fn terminal_host() -> Result<spawn_host::LocalTerminalHost, String> {
    check_terminal_backend(env_value("SPAWN_TERMINAL_BACKEND").as_deref())?;
    let HerdrMode::Core = herdr_mode(env_value("SPAWN_HERDR_MODE").as_deref())?;
    let session = env_or("SPAWN_HERDR_SESSION", spawn_host::DEFAULT_SESSION);
    let shards = herdr_shards(env_value("SPAWN_HERDR_SHARDS").as_deref())?;
    let host_env = terminal_host_env();
    let hc = sibling_spawn_hc();
    Ok(if shards == 1 {
        spawn_host::LocalTerminalHost::HerdrCore(
            spawn_host::HerdrCoreHost::on_session(&hc, &session, host_env)
                .map_err(|e| format!("SPAWN_HERDR_SESSION: {}", e.0))?,
        )
    } else {
        spawn_host::LocalTerminalHost::HerdrPool(
            spawn_host::HerdrPool::on_core_session(&hc, &session, shards, &host_env)
                .map_err(|e| format!("SPAWN_HERDR_SESSION: {}", e.0))?,
        )
    })
}

/// S3 location and signing credentials for a signed object `GET`.
pub(crate) struct S3Get<'a> {
    /// Endpoint origin without a trailing slash.
    pub(crate) endpoint: &'a str,
    /// Lowercase `Host` header value.
    pub(crate) host: &'a str,
    /// Bucket name.
    pub(crate) bucket: &'a str,
    /// SigV4 signing region.
    pub(crate) region: &'a str,
    /// Access key id.
    pub(crate) access_key: &'a str,
    /// Secret access key.
    pub(crate) secret_key: &'a str,
}

/// Quote one value for a curl config line, rejecting line breaks and backslash ambiguity.
pub(crate) fn curl_config_quoted(label: &str, value: &str) -> Result<String, String> {
    if value.contains(['\r', '\n', '\0']) {
        return Err(format!("{label} must not contain CR, LF, or NUL"));
    }
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        if ch == '\\' || ch == '"' {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('"');
    Ok(out)
}

pub(crate) fn is_loopback_http(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let hostport = authority.rsplit('@').next().unwrap_or("");
    let host = if let Some(rest) = hostport.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        hostport.split(':').next().unwrap_or("")
    };
    matches!(
        host.to_ascii_lowercase().as_str(),
        "127.0.0.1" | "localhost" | "::1"
    )
}

/// Allowed initial protocol for a curl URL: https only, except loopback http.
pub(crate) fn curl_proto_for(url: &str) -> Result<&'static str, String> {
    if url.starts_with("https://") {
        return Ok("=https");
    }
    if url.starts_with("http://") && is_loopback_http(url) {
        return Ok("=https,http");
    }
    Err("curl URL must use https:// (plaintext http only on loopback)".to_string())
}

/// Fetch `key` from S3 with a SigV4-signed `GET` passed to `curl` on stdin.
pub(crate) fn s3_get_object(
    target: &S3Get<'_>,
    key: &str,
    connect_timeout_s: u64,
    max_time_s: u64,
) -> Result<Vec<u8>, String> {
    let raw_path = format!("/{}/{}", target.bucket, key);
    let url = format!("{}{}", target.endpoint, uri_encode(&raw_path, false));
    let proto = curl_proto_for(target.endpoint)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let headers = SigV4 {
        host: target.host,
        region: target.region,
        service: "s3",
        access_key_id: target.access_key,
        secret_access_key: target.secret_key,
    }
    .sign_headers("GET", &raw_path, &[], &[], EMPTY_SHA256, now);
    let noproxy = if is_loopback_http(target.endpoint) {
        "noproxy = \"*\"\n"
    } else {
        ""
    };
    let mut cfg = Zeroizing::new(format!(
        "silent\nshow-error\nfail\nconnect-timeout = {connect_timeout_s}\nmax-time = {max_time_s}\n{noproxy}url = {}\nheader = {}\n",
        curl_config_quoted("S3 url", &url)?,
        curl_config_quoted("S3 Host header", &format!("Host: {}", target.host))?,
    ));
    for (k, v) in headers {
        let _ = writeln!(
            cfg,
            "header = {}",
            curl_config_quoted("S3 header", &format!("{k}: {v}"))?
        );
    }
    let mut child = Command::new("curl")
        .args([
            "-q",
            "--proto",
            proto,
            "--proto-redir",
            "=https",
            "--max-redirs",
            "0",
            "--config",
            "-",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn curl: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(cfg.as_bytes())
            .map_err(|e| format!("curl stdin: {e}"))?;
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("wait curl: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "S3 GET {key} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(out.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config_file::{ConfigOrigin, SpawnConfig};
    use crate::test_scratch::TestScratch;
    use serde_json::json;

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
    fn cli_git_backend_and_root_symlink_matrix() {
        assert_eq!(
            (message_taken_bound(None), message_taken_bound(Some(" 0 "))),
            ((120_000, None), (0, None))
        );
        for bad in ["1.5", "-3", "two", "6s"] {
            let (b, w) = message_taken_bound(Some(bad));
            assert!(b == 120_000 && w.unwrap().contains("SPAWN_MESSAGE_TAKEN_SECS"));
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
        for (raw, expected) in [
            ("git version 2.39.5 (Apple Git-154)", Some((2, 39))),
            ("git version 3.0", Some((3, 0))),
            ("hub version 2.14.2", None),
        ] {
            assert_eq!(git_version(raw), expected);
        }
        assert!(
            check_git_version("git version 2.43.0").is_ok()
                && check_git_version("git version 3.1.0").is_ok()
        );
        let old = check_git_version("git version 2.42.0").unwrap_err();
        assert!(
            old.contains("2.43 or later") && old.contains("--attr-source"),
            "{old}"
        );
        assert!(check_git_version("not git").is_err());
        require_git().expect("host git new enough");
        assert!(not_set("SPAWN_DATABASE_URL").contains("spawn.env"));
        assert_eq!(not_set("SPAWN_OTHER"), "SPAWN_OTHER is not set");
        assert_eq!(
            (
                check_terminal_backend(None),
                check_terminal_backend(Some(" herdr "))
            ),
            (Ok(()), Ok(()))
        );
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
        assert_eq!(
            (herdr_mode(None), herdr_mode(Some(" core "))),
            (Ok(HerdrMode::Core), Ok(HerdrMode::Core))
        );
        assert!(
            herdr_mode(Some("legacy")).unwrap_err().contains("retired")
                && herdr_mode(Some("tmux")).is_err()
        );

        let base = TestScratch::new("config", "root-config");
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

        let base = TestScratch::new("config", "d6-roots");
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
            resolved
                .store(Path::new("/r.git"), &d6_root)
                .backend()
                .name(),
            "d6"
        );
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

        let dir = TestScratch::new("config", "load-credential");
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
    }

    #[test]
    fn path_precedence_matrix() {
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
        let deepseek =
            feature_translate_llm_config_with(make_env(&[("DEEPSEEK_API_KEY", "sk")]), None)
                .unwrap();
        assert_eq!(deepseek.protocol, FeatureTranslateProtocol::OpenAiChat);
        let anthropic =
            feature_translate_llm_config_with(make_env(&[("ANTHROPIC_API_KEY", "sk")]), None)
                .unwrap();
        let anthropic_url = feature_translate_llm_config_with(
            make_env(&[
                (
                    "SPAWN_FEATURE_TRANSLATE_URL",
                    "https://relay.example/v1/messages",
                ),
                ("SPAWN_FEATURE_TRANSLATE_API_KEY", "sk"),
            ]),
            None,
        )
        .unwrap();
        for cfg in [&anthropic, &anthropic_url] {
            assert_eq!(cfg.protocol, FeatureTranslateProtocol::AnthropicMessages);
            assert_eq!(cfg.model, "passthrough/deepseek-v4-1-flash-261214");
        }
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
        let root = TestScratch::new("config", "pg-bind-fence");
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
        assert_eq!(local.backend().name(), "d6");
        assert!(root.join(".d6/cas/.gc-fence").is_file());
        let err = settings
            .store_with_pg(Path::new("proj-a"), &root, pg_b)
            .unwrap_err();
        assert!(
            err.contains("GC fence") || err.contains("mismatch"),
            "{err}"
        );
    }

    #[test]
    fn curl_config_escaping_and_protocol_guards() {
        assert_eq!(
            curl_config_quoted("x", "a\"b\\c").unwrap(),
            "\"a\\\"b\\\\c\""
        );
        for bad in ["a\nb", "a\rb", "a\0b"] {
            assert!(curl_config_quoted("x", bad).is_err());
        }
        assert_eq!(curl_proto_for("https://r2.example/x").unwrap(), "=https");
        for ok in [
            "http://127.0.0.1:9000/x",
            "http://localhost/x",
            "http://[::1]:9/x",
        ] {
            assert_eq!(curl_proto_for(ok).unwrap(), "=https,http", "{ok}");
        }
        for bad in ["http://r2.example/x", "http://127.0.0.1.evil/x", "ftp://x"] {
            assert!(curl_proto_for(bad).is_err(), "{bad}");
        }
        let target = S3Get {
            endpoint: "http://169.254.169.254",
            host: "169.254.169.254",
            bucket: "b",
            region: "auto",
            access_key: "a",
            secret_key: "s",
        };
        assert!(s3_get_object(&target, "k", 1, 1).is_err());
    }
}

#[cfg(test)]
#[path = "config_audit_tests.rs"]
mod audit_tests;
