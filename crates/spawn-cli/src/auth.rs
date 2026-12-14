//! Unified 3-layer decoupled authentication subsystem (`Engine != AuthProfile != ModelTier`).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Write as _};
use std::fs::{self, DirBuilder};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Deserializer, Serialize, de};
use serde_json::{Value, json};

use crate::config;
use crate::config_file::{SecretRef, SecretString, print_json};
use crate::feature_inventory::write_text_atomic;
use crate::toml_parser;

macro_rules! ensure {
    ($cond:expr, $($arg:tt)+) => {
        if !($cond) {
            return Err(format!($($arg)+));
        }
    };
}

pub(crate) const USAGE: &str = "\
usage: spawn auth list [--config <path>] [--json]
       spawn auth add-relay <name> --url <url> (--key-env <VAR> | --key-file <PATH>) [--engines claude,codex] [--tiers L1,L2,L3] [--config <path>] [--json]
       spawn auth login <agy|claude|codex> [--profile <name>] [--config <path>]
       spawn auth check [--config <path>] [--json]";

const PLAINTEXT_ERR: &str = "plaintext API keys/tokens are forbidden in auth configuration and CLI flags; \
     use SecretRef { from_env = \"VAR\" } or { from_file = \"/abs/path\" } \
     (CLI: --key-env <VAR> or --key-file <PATH>)";
const FORBIDDEN_FIELDS: &str = "key raw_key token access_token refresh_token bearer_token secret secret_key access_key client_secret password credentials_json";
const FORBIDDEN_FLAGS: &str = "key api-key apikey token secret password raw-key auth-token";
const FORBIDDEN_ROOTS: &str = "/ /bin /boot /dev /etc /home /lib /lib64 /opt /private /private/tmp /proc /root /run /sbin /srv /sys /tmp /usr /var /var/tmp";
const FORBIDDEN_HOME_SUBDIRS: &str =
    ".ssh .aws .config .gnupg .kube .azure .claude .gemini .codex .antigravity .agy";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Engine {
    Claude,
    Codex,
    Agy,
    OpenCode,
}

impl Engine {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Agy => "agy",
            Self::OpenCode => "opencode",
        }
    }
}
impl fmt::Display for Engine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum RelayEngine {
    Claude,
    Codex,
    OpenCode,
}

impl RelayEngine {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::OpenCode => "opencode",
        }
    }
    pub(crate) const fn into_engine(self) -> Engine {
        match self {
            Self::Claude => Engine::Claude,
            Self::Codex => Engine::Codex,
            Self::OpenCode => Engine::OpenCode,
        }
    }
    pub(crate) fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "claude" => Ok(Self::Claude),
            "codex" => Ok(Self::Codex),
            "opencode" => Ok(Self::OpenCode),
            "agy" | "antigravity" => Err("engine `agy` only supports `native_login` (not allowed in `relay`, `local`, or `cloud_iam`)".to_string()),
            other => Err(format!("unknown relay/local engine `{other}`: expected claude, codex, or opencode (`agy` only supports `native_login`)")),
        }
    }
}
impl<'de> Deserialize<'de> for RelayEngine {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Self::parse(&String::deserialize(d)?).map_err(de::Error::custom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum AzureEngine {
    Codex,
    OpenCode,
}

impl AzureEngine {
    pub(crate) const fn into_engine(self) -> Engine {
        match self {
            Self::Codex => Engine::Codex,
            Self::OpenCode => Engine::OpenCode,
        }
    }
    pub(crate) fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "codex" => Ok(Self::Codex),
            "opencode" => Ok(Self::OpenCode),
            "agy" | "antigravity" => {
                Err("engine `agy` only supports `native_login` (not `cloud_iam`)".to_string())
            }
            other => Err(format!(
                "cloud_iam provider `azure` only permits [codex,opencode], got `{other}`"
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub(crate) enum ModelTier {
    L1,
    L2,
    L3,
}

impl ModelTier {
    pub(crate) const ALL: [Self; 3] = [Self::L1, Self::L2, Self::L3];
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::L1 => "L1",
            Self::L2 => "L2",
            Self::L3 => "L3",
        }
    }
    pub(crate) fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_uppercase().as_str() {
            "L1" => Ok(Self::L1),
            "L2" => Ok(Self::L2),
            "L3" => Ok(Self::L3),
            other => Err(format!(
                "unknown model tier `{other}`: expected one of L1, L2, L3"
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ProfileReadiness {
    Ready,
    Missing,
    ReauthRequired,
}

impl ProfileReadiness {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Missing => "missing",
            Self::ReauthRequired => "reauth_required",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum NativeLoginProvider {
    Agy,
    ClaudeOauth,
    CodexOauth,
}

impl NativeLoginProvider {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Agy => "agy",
            Self::ClaudeOauth => "claude_oauth",
            Self::CodexOauth => "codex_oauth",
        }
    }
    pub(crate) const fn engine(self) -> Engine {
        match self {
            Self::Agy => Engine::Agy,
            Self::ClaudeOauth => Engine::Claude,
            Self::CodexOauth => Engine::Codex,
        }
    }
    pub(crate) const fn default_profile_name(self) -> &'static str {
        match self {
            Self::Agy => "agy-native",
            Self::ClaudeOauth => "claude-native",
            Self::CodexOauth => "codex-native",
        }
    }
    pub(crate) fn parse_provider(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "agy" | "antigravity" | "agy_oauth" => Ok(Self::Agy),
            "claude" | "claude_oauth" => Ok(Self::ClaudeOauth),
            "codex" | "codex_oauth" => Ok(Self::CodexOauth),
            other => Err(format!(
                "native_login supports `agy`, `claude` (`claude_oauth`), or `codex` (`codex_oauth`), got `{other}`"
            )),
        }
    }
    fn credential_candidates(self) -> &'static [&'static str] {
        match self {
            Self::ClaudeOauth => &[
                ".credentials.json",
                "credentials.json",
                "oauth_credentials.json",
                ".claude/.credentials.json",
            ],
            Self::CodexOauth => &["auth.json", "credentials.json", ".codex/auth.json"],
            Self::Agy => &[
                "oauth_creds.json",
                "credentials.json",
                "session.json",
                ".gemini/oauth_creds.json",
                ".agy/session.json",
            ],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LocalProvider {
    Ollama,
    Vllm,
    Sglang,
}

impl LocalProvider {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Ollama => "ollama",
            Self::Vllm => "vllm",
            Self::Sglang => "sglang",
        }
    }
    pub(crate) const fn default_base_url(self) -> &'static str {
        match self {
            Self::Ollama => "http://127.0.0.1:11434/v1",
            Self::Vllm => "http://127.0.0.1:8000/v1",
            Self::Sglang => "http://127.0.0.1:30000/v1",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RelayProfile {
    pub(crate) base_url: String,
    pub(crate) api_key: SecretRef,
    pub(crate) engines: BTreeSet<RelayEngine>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NativeLoginProfile {
    pub(crate) provider: NativeLoginProvider,
    pub(crate) profile_dir: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CloudIamProfile {
    Vertex {
        region: String,
        project: Option<String>,
        service_account: Option<String>,
        endpoint: Option<String>,
    },
    Bedrock {
        region: String,
        aws_profile: Option<String>,
        endpoint: Option<String>,
    },
    Azure {
        region: String,
        resource: Option<String>,
        tenant_id: Option<String>,
        endpoint: Option<String>,
        engines: BTreeSet<AzureEngine>,
    },
}

impl CloudIamProfile {
    pub(crate) const fn provider_str(&self) -> &'static str {
        match self {
            Self::Vertex { .. } => "vertex",
            Self::Bedrock { .. } => "bedrock",
            Self::Azure { .. } => "azure",
        }
    }
    pub(crate) const fn region(&self) -> &str {
        match self {
            Self::Vertex { region, .. }
            | Self::Bedrock { region, .. }
            | Self::Azure { region, .. } => region.as_str(),
        }
    }
    pub(crate) fn endpoint(&self) -> Option<&str> {
        match self {
            Self::Vertex { endpoint, .. }
            | Self::Bedrock { endpoint, .. }
            | Self::Azure { endpoint, .. } => endpoint.as_deref(),
        }
    }
    pub(crate) fn engines(&self) -> Vec<Engine> {
        match self {
            Self::Vertex { .. } | Self::Bedrock { .. } => vec![Engine::Claude],
            Self::Azure { engines, .. } => engines.iter().map(|e| e.into_engine()).collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LocalProfile {
    pub(crate) provider: LocalProvider,
    pub(crate) base_url: String,
    pub(crate) engines: BTreeSet<RelayEngine>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AuthProfile {
    Relay(RelayProfile),
    NativeLogin(NativeLoginProfile),
    CloudIam(CloudIamProfile),
    Local(LocalProfile),
}

impl AuthProfile {
    pub(crate) const fn mode_str(&self) -> &'static str {
        match self {
            Self::Relay(_) => "relay",
            Self::NativeLogin(_) => "native_login",
            Self::CloudIam(_) => "cloud_iam",
            Self::Local(_) => "local",
        }
    }
    pub(crate) fn engines(&self) -> Vec<Engine> {
        match self {
            Self::Relay(r) => r.engines.iter().map(|e| e.into_engine()).collect(),
            Self::NativeLogin(n) => vec![n.provider.engine()],
            Self::CloudIam(c) => c.engines(),
            Self::Local(l) => l.engines.iter().map(|e| e.into_engine()).collect(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ProfileSource {
    Configured,
    Default,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NamedAuthProfile {
    pub(crate) name: String,
    pub(crate) source: ProfileSource,
    pub(crate) tiers: Vec<ModelTier>,
    pub(crate) profile: AuthProfile,
}

#[derive(Clone, PartialEq, Eq, Default)]
pub(crate) struct EnvPlan {
    pub(crate) set: BTreeMap<String, String>,
    pub(crate) unset: Vec<String>,
    secret_keys: BTreeSet<String>,
}

impl EnvPlan {
    fn set_public(&mut self, k: impl Into<String>, v: impl Into<String>) {
        self.set.insert(k.into(), v.into());
    }
    fn set_secret(&mut self, k: impl Into<String>, v: impl Into<String>) {
        let k = k.into();
        self.secret_keys.insert(k.clone());
        self.set.insert(k, v.into());
    }
    fn unset_all(&mut self, keys: &[&str]) {
        for &k in keys {
            if !self.unset.iter().any(|x| x == k) {
                self.unset.push(k.to_string());
            }
        }
    }
    pub(crate) fn masked_summary(&self) -> BTreeMap<String, String> {
        self.set
            .iter()
            .map(|(k, v)| {
                let up = k.to_ascii_uppercase();
                let sens = self.secret_keys.contains(k)
                    || ["KEY", "TOKEN", "SECRET"].iter().any(|n| up.contains(n));
                (
                    k.clone(),
                    if sens && v != "not-required" {
                        "<redacted>".to_string()
                    } else {
                        v.clone()
                    },
                )
            })
            .collect()
    }
}
impl fmt::Debug for EnvPlan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EnvPlan")
            .field("set", &self.masked_summary())
            .field("unset", &self.unset)
            .field("secret_keys", &self.secret_keys)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LoginCommandPlan {
    pub(crate) profile: String,
    pub(crate) engine: Engine,
    pub(crate) profile_dir: PathBuf,
    pub(crate) program: String,
    pub(crate) args: Vec<String>,
    pub(crate) env: EnvPlan,
}

impl RelayProfile {
    pub(crate) fn translate_env(
        &self,
        engine: RelayEngine,
        secret: &str,
    ) -> Result<EnvPlan, String> {
        ensure!(
            self.engines.contains(&engine),
            "relay profile does not permit engine `{}`",
            engine.as_str()
        );
        ensure!(
            !secret.trim().is_empty(),
            "resolved relay secret must not be empty"
        );
        ensure!(
            !secret.contains(['\n', '\r', '\0']),
            "resolved relay secret contains invalid newline or NUL byte"
        );
        let mut plan = EnvPlan::default();
        if matches!(engine, RelayEngine::Claude | RelayEngine::OpenCode) {
            plan.set_public("ANTHROPIC_BASE_URL", &self.base_url);
            plan.set_secret("ANTHROPIC_API_KEY", secret);
        }
        if matches!(engine, RelayEngine::Codex | RelayEngine::OpenCode) {
            plan.set_public("OPENAI_BASE_URL", &self.base_url);
            plan.set_secret("OPENAI_API_KEY", secret);
        }
        if engine == RelayEngine::Claude {
            plan.unset_all(&[
                "CLAUDE_CODE_USE_BEDROCK",
                "CLAUDE_CODE_USE_VERTEX",
                "CLAUDE_CODE_USE_FOUNDRY",
                "ANTHROPIC_AUTH_TOKEN",
            ]);
        }
        Ok(plan)
    }
}

impl NativeLoginProfile {
    pub(crate) fn translate_env(&self, profile_name: &str) -> EnvPlan {
        let mut env = EnvPlan::default();
        let dir_str = self.profile_dir.display().to_string();
        env.set_public(
            "XDG_CONFIG_HOME",
            self.profile_dir.join("xdg-config").display().to_string(),
        );
        env.set_public(
            "XDG_DATA_HOME",
            self.profile_dir.join("xdg-data").display().to_string(),
        );
        env.set_public("SPAWN_AUTH_PROFILE", profile_name);
        env.set_public("SPAWN_AUTH_PROFILE_DIR", &dir_str);
        match self.provider {
            NativeLoginProvider::ClaudeOauth => {
                env.set_public("CLAUDE_CONFIG_DIR", dir_str);
                env.unset_all(&[
                    "ANTHROPIC_API_KEY",
                    "ANTHROPIC_BASE_URL",
                    "ANTHROPIC_AUTH_TOKEN",
                ]);
            }
            NativeLoginProvider::CodexOauth => {
                env.set_public("CODEX_HOME", dir_str);
                env.unset_all(&["OPENAI_API_KEY", "OPENAI_BASE_URL"]);
            }
            NativeLoginProvider::Agy => {
                env.set_public("AGY_HOME", &dir_str);
                env.set_public("GEMINI_CLI_HOME", dir_str);
                env.unset_all(&["GEMINI_API_KEY", "GOOGLE_API_KEY"]);
            }
        }
        env
    }
}

impl CloudIamProfile {
    pub(crate) fn translate_env(&self, engine: Engine) -> Result<EnvPlan, String> {
        ensure!(
            engine != Engine::Agy,
            "engine `agy` only supports `native_login` (not `cloud_iam`)"
        );
        ensure!(
            self.engines().contains(&engine),
            "cloud_iam provider `{}` does not permit engine `{engine}`",
            self.provider_str()
        );
        let mut plan = EnvPlan::default();
        match self {
            Self::Vertex {
                region,
                project,
                service_account,
                endpoint,
            } => {
                plan.set_public("CLAUDE_CODE_USE_VERTEX", "1");
                plan.set_public("CLOUD_ML_REGION", region);
                plan.set_public("GOOGLE_CLOUD_REGION", region);
                if let Some(p) = project {
                    plan.set_public("ANTHROPIC_VERTEX_PROJECT_ID", p);
                    plan.set_public("GOOGLE_CLOUD_PROJECT", p);
                }
                if let Some(sa) = service_account {
                    plan.set_public("GOOGLE_IMPERSONATE_SERVICE_ACCOUNT", sa);
                }
                if let Some(u) = endpoint {
                    plan.set_public("ANTHROPIC_VERTEX_BASE_URL", u);
                }
                plan.unset_all(&["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"]);
            }
            Self::Bedrock {
                region,
                aws_profile,
                endpoint,
            } => {
                plan.set_public("CLAUDE_CODE_USE_BEDROCK", "1");
                plan.set_public("AWS_REGION", region);
                plan.set_public("AWS_DEFAULT_REGION", region);
                if let Some(p) = aws_profile {
                    plan.set_public("AWS_PROFILE", p);
                }
                if let Some(u) = endpoint {
                    plan.set_public("ANTHROPIC_BEDROCK_BASE_URL", u);
                }
                plan.unset_all(&["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"]);
            }
            Self::Azure {
                region,
                resource,
                tenant_id,
                endpoint,
                ..
            } => {
                plan.set_public("AZURE_REGION", region);
                if let Some(r) = resource {
                    plan.set_public("AZURE_OPENAI_RESOURCE", r);
                }
                if let Some(t) = tenant_id {
                    plan.set_public("AZURE_TENANT_ID", t);
                }
                if let Some(u) = endpoint {
                    plan.set_public("AZURE_OPENAI_ENDPOINT", u);
                    plan.set_public("OPENAI_BASE_URL", u);
                }
                plan.unset_all(&["OPENAI_API_KEY", "ANTHROPIC_API_KEY"]);
            }
        }
        Ok(plan)
    }
}

impl LocalProfile {
    pub(crate) fn translate_env(&self, engine: RelayEngine) -> Result<EnvPlan, String> {
        ensure!(
            self.engines.contains(&engine),
            "local profile ({}) does not permit engine `{}`",
            self.provider.as_str(),
            engine.as_str()
        );
        let mut plan = EnvPlan::default();
        plan.set_public("SPAWN_LOCAL_PROVIDER", self.provider.as_str());
        if engine == RelayEngine::Claude {
            plan.set_public("ANTHROPIC_BASE_URL", &self.base_url);
            plan.set_public("ANTHROPIC_API_KEY", "not-required");
            plan.unset_all(&["CLAUDE_CODE_USE_BEDROCK", "CLAUDE_CODE_USE_VERTEX"]);
        } else {
            plan.set_public("OPENAI_BASE_URL", &self.base_url);
            plan.set_public("OPENAI_API_KEY", "not-required");
        }
        Ok(plan)
    }
}

pub(crate) fn validate_profile_name(name: &str) -> Result<String, String> {
    let t = name.trim();
    ensure!(
        !t.is_empty() && t.len() <= 64,
        "profile name `{t}` must be 1..=64 characters long"
    );
    let mut chars = t.chars();
    ensure!(
        chars.next().is_some_and(|c| c.is_ascii_alphanumeric()),
        "profile name `{t}` must start with an ASCII letter or digit"
    );
    ensure!(
        chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')),
        "profile name `{t}` may only contain ASCII letters, digits, `-`, and `_`"
    );
    Ok(t.to_string())
}

pub(crate) fn validate_env_var_name(name: &str) -> Result<String, String> {
    let t = name.trim();
    let mut chars = t.chars();
    let ok = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
    ensure!(
        ok,
        "invalid environment variable name: expected [A-Za-z_][A-Za-z0-9_]* (never pass a raw key to --key-env or from_env)"
    );
    Ok(t.to_string())
}

fn validate_safe_identifier(field: &str, raw: &str) -> Result<String, String> {
    let t = raw.trim();
    let ok = !t.is_empty()
        && t.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '@' | ':'));
    ensure!(ok, "`{field}` contains invalid characters or whitespace");
    Ok(t.to_string())
}

pub(crate) fn validate_endpoint_url(raw: &str) -> Result<String, String> {
    let t = raw.trim();
    ensure!(
        !t.is_empty() && t.bytes().all(|b| b.is_ascii_graphic()),
        "endpoint URL must be a single valid http:// or https:// URL"
    );
    let Some((raw_scheme, rest)) = t.split_once("://") else {
        return Err("endpoint URL must start with https:// or http://".to_string());
    };
    let scheme = raw_scheme.to_ascii_lowercase();
    ensure!(
        scheme == "http" || scheme == "https",
        "endpoint URL must use https:// or http:// scheme"
    );
    for (ch, msg) in [
        ('\\', "endpoint URL must not contain backslashes"),
        (
            '?',
            "endpoint URL must not contain query parameters (`?`); pass credentials via SecretRef",
        ),
        (
            '&',
            "endpoint URL must not contain query separators (`&`); pass credentials via SecretRef",
        ),
        (
            '#',
            "endpoint URL must not contain a fragment (`#`); pass credentials via SecretRef",
        ),
        (';', "endpoint URL must not contain path parameters (`;`)"),
    ] {
        ensure!(!rest.contains(ch), "{msg}");
    }
    let lo = rest.to_ascii_lowercase();
    ensure!(
        !"%3f %23 %40 %26 %3b %5c"
            .split_whitespace()
            .any(|e| lo.contains(e)),
        "endpoint URL must not contain percent-encoded query, fragment, separator, or userinfo characters; pass credentials via SecretRef"
    );
    let authority = rest.split('/').next().unwrap_or("");
    ensure!(!authority.is_empty(), "endpoint URL is missing a host");
    ensure!(
        !authority.contains('@'),
        "endpoint URL must not embed userinfo or credentials (`@`); use SecretRef"
    );
    Ok(format!("{scheme}://{}", rest.trim_end_matches('/')))
}

fn normalize_lexical(path: &Path) -> Result<PathBuf, String> {
    ensure!(path.is_absolute(), "path must be absolute");
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::RootDir => out.push(Component::RootDir),
            Component::CurDir => {}
            Component::Normal(p) => out.push(p),
            Component::ParentDir => return Err("path must not contain `..` traversal".to_string()),
            Component::Prefix(_) => return Err("unsupported path prefix".to_string()),
        }
    }
    Ok(out)
}

fn normalize_secret_file_path(path: &Path) -> Result<PathBuf, String> {
    normalize_lexical(path).map_err(|_| "secret file path must be an absolute path without `..` traversal (never pass a raw key to --key-file or from_file)".to_string())
}

fn resolve_through_existing_ancestor(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    let (mut cur, mut tail) = (path, Vec::new());
    while !cur.exists() {
        if let Some(n) = cur.file_name() {
            tail.push(n.to_os_string());
        }
        let Some(p) = cur.parent() else { break };
        cur = p;
    }
    let mut resolved = fs::canonicalize(cur).unwrap_or_else(|_| cur.to_path_buf());
    for part in tail.into_iter().rev() {
        resolved.push(part);
    }
    resolved
}

fn is_forbidden_dir(candidate: &Path, home: Option<&Path>) -> bool {
    if FORBIDDEN_ROOTS
        .split_whitespace()
        .any(|b| candidate == Path::new(b))
    {
        return true;
    }
    let Some(hd) = home else { return false };
    let mut roots = vec![hd.to_path_buf()];
    if let Ok(c) = fs::canonicalize(hd)
        && c != hd
    {
        roots.push(c);
    }
    roots.iter().any(|r| {
        candidate == r
            || FORBIDDEN_HOME_SUBDIRS.split_whitespace().any(|sub| {
                let b = r.join(sub);
                candidate == b || candidate.starts_with(&b)
            })
    })
}

pub(crate) fn validate_profiles_root_dir(
    root: &Path,
    home: Option<&Path>,
) -> Result<PathBuf, String> {
    let norm = normalize_lexical(root)?;
    let canon = resolve_through_existing_ancestor(&norm);
    ensure!(
        !fs::symlink_metadata(&norm)
            .ok()
            .is_some_and(|m| m.file_type().is_symlink()),
        "auth profiles root {} must not be a symlink",
        root.display()
    );
    ensure!(
        !is_forbidden_dir(&norm, home) && !is_forbidden_dir(&canon, home),
        "auth profiles root {} refuses shared/system/sensitive directory {}",
        root.display(),
        canon.display()
    );
    Ok(norm)
}

pub(crate) fn validate_isolated_profile_dir(
    dir: &Path,
    profiles_root: &Path,
    home: Option<&Path>,
) -> Result<PathBuf, String> {
    let root_norm = validate_profiles_root_dir(profiles_root, home)?;
    let dir_norm = normalize_lexical(dir)?;
    let rel = dir_norm
        .strip_prefix(&root_norm)
        .ok()
        .filter(|r| !r.as_os_str().is_empty())
        .ok_or_else(|| {
            format!(
                "native_login profile_dir {} must be a subdirectory strictly inside {}",
                dir.display(),
                root_norm.display()
            )
        })?;
    let mut cur = root_norm.clone();
    for c in rel.components() {
        cur.push(c);
        ensure!(
            !fs::symlink_metadata(&cur)
                .ok()
                .is_some_and(|m| m.file_type().is_symlink()),
            "native_login profile_dir {} contains symlink component {}",
            dir_norm.display(),
            cur.display()
        );
    }
    let (canon_root, canon_dir) = (
        resolve_through_existing_ancestor(&root_norm),
        resolve_through_existing_ancestor(&dir_norm),
    );
    ensure!(
        canon_dir != canon_root && canon_dir.starts_with(&canon_root),
        "native_login profile_dir {} escapes controlled profiles root {}",
        dir.display(),
        root_norm.display()
    );
    ensure!(
        !is_forbidden_dir(&dir_norm, home) && !is_forbidden_dir(&canon_dir, home),
        "native_login profile_dir {} refuses forbidden host directory",
        dir.display()
    );
    Ok(dir_norm)
}

fn current_unix_secs() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs()),
    )
    .unwrap_or(i64::MAX)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProbeOutcome {
    pub(crate) readiness: ProfileReadiness,
    pub(crate) detail: String,
    pub(crate) warnings: Vec<String>,
}

impl ProbeOutcome {
    fn of(readiness: ProfileReadiness, detail: impl Into<String>, warnings: Vec<String>) -> Self {
        Self {
            readiness,
            detail: detail.into(),
            warnings,
        }
    }
}

fn parse_expiry_timestamp(value: &Value) -> Option<i64> {
    let secs = match value {
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_u64().and_then(|u| i64::try_from(u).ok()))
            .or_else(|| {
                #[expect(clippy::cast_possible_truncation)]
                n.as_f64()
                    .filter(|f| f.is_finite() && *f >= 0.0)
                    .map(|f| f as i64)
            }),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }?;
    Some(if secs > 10_000_000_000 {
        secs / 1000
    } else {
        secs
    })
}

fn inspect_oauth_json(doc: &Value, now: i64) -> Result<(), String> {
    let obj = doc
        .as_object()
        .ok_or("OAuth credential artifact must be a JSON object")?;
    if obj
        .get("reauth_required")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || obj.get("expired").and_then(Value::as_bool).unwrap_or(false)
    {
        return Err("OAuth credential marker indicates reauth_required".to_string());
    }
    if let Some(st) = obj.get("status").and_then(Value::as_str)
        && matches!(
            st.trim().to_ascii_lowercase().as_str(),
            "expired" | "revoked" | "reauth_required"
        )
    {
        return Err(format!("OAuth session status is `{st}`"));
    }
    let containers = [
        Some(obj),
        obj.get("claudeAiOauth").and_then(Value::as_object),
        obj.get("oauth").and_then(Value::as_object),
        obj.get("tokens").and_then(Value::as_object),
    ];
    for map in containers.into_iter().flatten() {
        for field in ["expires_at", "expiresAt", "expiry_date", "expiry"] {
            if map
                .get(field)
                .and_then(parse_expiry_timestamp)
                .is_some_and(|exp| exp <= now)
            {
                return Err("OAuth session expired; run `spawn auth login`".to_string());
            }
        }
    }
    Ok(())
}

fn warn_if_permissive(path: &Path, meta: &fs::Metadata, label: &str, warnings: &mut Vec<String>) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            warnings.push(format!(
                "{label}{} has permissions {mode:04o}; consider 0600",
                path.display()
            ));
        }
    }
    #[cfg(not(unix))]
    let _ = (path, meta, label, warnings);
}

pub(crate) fn probe_native_login(
    dir: &Path,
    profiles_root: &Path,
    provider: NativeLoginProvider,
    home: Option<&Path>,
    now: i64,
) -> ProbeOutcome {
    if let Err(reason) = validate_isolated_profile_dir(dir, profiles_root, home) {
        return ProbeOutcome::of(ProfileReadiness::ReauthRequired, reason, Vec::new());
    }
    if !dir.is_dir() {
        return ProbeOutcome::of(
            ProfileReadiness::Missing,
            format!("isolated profile dir {} does not exist yet", dir.display()),
            Vec::new(),
        );
    }
    for rel in provider.credential_candidates() {
        let cand = dir.join(rel);
        let Ok(meta) = fs::symlink_metadata(&cand) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            return ProbeOutcome::of(
                ProfileReadiness::ReauthRequired,
                format!(
                    "credential artifact {rel} in {} must be a regular file",
                    dir.display()
                ),
                Vec::new(),
            );
        }
        let mut warnings = Vec::new();
        warn_if_permissive(&cand, &meta, "", &mut warnings);
        let check = (|| -> Result<(), String> {
            let raw = fs::read_to_string(&cand)
                .map_err(|_| format!("credential artifact {rel} is unreadable or non-UTF-8"))?;
            ensure!(!raw.trim().is_empty(), "credential artifact {rel} is empty");
            let parsed = serde_json::from_str::<Value>(&raw)
                .map_err(|_| format!("credential artifact {rel} is malformed JSON"))?;
            inspect_oauth_json(&parsed, now)
        })();
        return match check {
            Ok(()) => ProbeOutcome::of(
                ProfileReadiness::Ready,
                format!("verified isolated {} session ({rel})", provider.as_str()),
                warnings,
            ),
            Err(reason) => ProbeOutcome::of(ProfileReadiness::ReauthRequired, reason, warnings),
        };
    }
    ProbeOutcome::of(
        ProfileReadiness::Missing,
        format!(
            "no {} credentials found in isolated dir {}",
            provider.as_str(),
            dir.display()
        ),
        Vec::new(),
    )
}

fn probe_secret_ref_with(secret: &SecretRef, env: &dyn Fn(&str) -> Option<String>) -> ProbeOutcome {
    match secret {
        SecretRef::FromEnv { from_env } => {
            if let Err(e) = validate_env_var_name(from_env) {
                return ProbeOutcome::of(ProfileReadiness::ReauthRequired, e, Vec::new());
            }
            match secret
                .resolve_secret_with(env)
                .map(SecretString::into_inner)
            {
                Ok(_) => ProbeOutcome::of(
                    ProfileReadiness::Ready,
                    format!("from_env:{from_env} is set (non-empty)"),
                    Vec::new(),
                ),
                Err(_) => ProbeOutcome::of(
                    ProfileReadiness::Missing,
                    format!("environment variable `{from_env}` is unset or empty"),
                    Vec::new(),
                ),
            }
        }
        SecretRef::FromFile { from_file } => {
            let norm = match normalize_secret_file_path(from_file) {
                Ok(p) => p,
                Err(e) => return ProbeOutcome::of(ProfileReadiness::ReauthRequired, e, Vec::new()),
            };
            let meta = match fs::symlink_metadata(&norm) {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return ProbeOutcome::of(
                        ProfileReadiness::Missing,
                        format!("secret file {} does not exist", norm.display()),
                        Vec::new(),
                    );
                }
                Err(e) => {
                    return ProbeOutcome::of(
                        ProfileReadiness::ReauthRequired,
                        format!("cannot stat secret file {}: {e}", norm.display()),
                        Vec::new(),
                    );
                }
            };
            if meta.file_type().is_symlink() || !meta.is_file() {
                return ProbeOutcome::of(
                    ProfileReadiness::ReauthRequired,
                    format!(
                        "secret file {} must be a regular non-symlink file",
                        norm.display()
                    ),
                    Vec::new(),
                );
            }
            let mut warnings = Vec::new();
            warn_if_permissive(&norm, &meta, "secret file ", &mut warnings);
            match secret
                .resolve_secret_with(env)
                .map(SecretString::into_inner)
            {
                Ok(_) => ProbeOutcome::of(
                    ProfileReadiness::Ready,
                    format!("from_file:{} readable", from_file.display()),
                    warnings,
                ),
                Err(e) => ProbeOutcome::of(ProfileReadiness::ReauthRequired, e, Vec::new()),
            }
        }
    }
}

fn ini_has_section(contents: &str, expected: &str) -> bool {
    contents.lines().any(|l| {
        l.trim()
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .is_some_and(|h| h.trim() == expected)
    })
}

fn probe_bedrock_files(
    aws_profile: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
    file_exists: &dyn Fn(&Path) -> bool,
    file_reader: &dyn Fn(&Path) -> Option<String>,
    home: Option<&Path>,
) -> Option<&'static str> {
    let env_file = |n: &str| env(n).filter(|p| !p.trim().is_empty()).map(PathBuf::from);
    let cred = env_file("AWS_SHARED_CREDENTIALS_FILE")
        .or_else(|| home.map(|h| h.join(".aws/credentials")));
    let cfg = env_file("AWS_CONFIG_FILE").or_else(|| home.map(|h| h.join(".aws/config")));
    let prof = aws_profile
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| env("AWS_PROFILE").filter(|s| !s.trim().is_empty()));
    if let Some(p) = prof {
        let hdr = if p == "default" {
            "default".to_string()
        } else {
            format!("profile {p}")
        };
        if cred
            .as_ref()
            .is_some_and(|f| file_reader(f).is_some_and(|r| ini_has_section(&r, &p)))
        {
            Some("matching profile found in AWS credentials file")
        } else if cfg
            .as_ref()
            .is_some_and(|f| file_reader(f).is_some_and(|r| ini_has_section(&r, &hdr)))
        {
            Some("matching profile found in AWS config file")
        } else {
            None
        }
    } else if cred.is_some_and(|p| file_exists(&p)) || cfg.is_some_and(|p| file_exists(&p)) {
        Some("local AWS shared config/credentials file present")
    } else {
        None
    }
}

pub(crate) fn probe_cloud_iam_with(
    cloud: &CloudIamProfile,
    env: &dyn Fn(&str) -> Option<String>,
    file_exists: &dyn Fn(&Path) -> bool,
    file_reader: &dyn Fn(&Path) -> Option<String>,
    home: Option<&Path>,
) -> ProbeOutcome {
    let has_env = |n: &str| env(n).is_some_and(|v| !v.trim().is_empty());
    let env_exists = |n: &str| {
        env(n)
            .filter(|p| !p.trim().is_empty())
            .is_some_and(|p| file_exists(Path::new(&p)))
    };
    let detected = match cloud {
        CloudIamProfile::Vertex { .. } => {
            if env_exists("GOOGLE_APPLICATION_CREDENTIALS") {
                Some("GOOGLE_APPLICATION_CREDENTIALS file present")
            } else if has_env("CLOUDSDK_AUTH_ACCESS_TOKEN")
                || has_env("GCE_METADATA_HOST")
                || env_exists("GOOGLE_EXTERNAL_ACCOUNT_TOKEN_FILE")
            {
                Some("ambient GCP workload identity / metadata env detected")
            } else if home.is_some_and(|h| {
                file_exists(&h.join(".config/gcloud/application_default_credentials.json"))
            }) {
                Some("gcloud application_default_credentials.json present")
            } else {
                None
            }
        }
        CloudIamProfile::Bedrock { aws_profile, .. } => {
            if env_exists("AWS_WEB_IDENTITY_TOKEN_FILE") {
                Some("AWS_WEB_IDENTITY_TOKEN_FILE present")
            } else if has_env("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI")
                || has_env("AWS_CONTAINER_CREDENTIALS_FULL_URI")
            {
                Some("AWS container credentials endpoint detected")
            } else if has_env("AWS_ACCESS_KEY_ID") && has_env("AWS_SECRET_ACCESS_KEY") {
                Some("AWS access key env vars present")
            } else {
                probe_bedrock_files(aws_profile.as_deref(), env, file_exists, file_reader, home)
            }
        }
        CloudIamProfile::Azure { .. } => {
            if env_exists("AZURE_FEDERATED_TOKEN_FILE") {
                Some("AZURE_FEDERATED_TOKEN_FILE present")
            } else if has_env("IDENTITY_ENDPOINT") || has_env("MSI_ENDPOINT") {
                Some("Azure managed identity endpoint detected")
            } else if home.is_some_and(|h| {
                file_exists(&h.join(".azure/msal_token_cache.json"))
                    || file_exists(&h.join(".azure/azureProfile.json"))
            }) {
                Some("Azure CLI MSAL cache present")
            } else {
                None
            }
        }
    };
    match detected {
        Some(ev) => ProbeOutcome::of(
            ProfileReadiness::Ready,
            format!(
                "{} IAM chain ready (region={}, {ev})",
                cloud.provider_str(),
                cloud.region()
            ),
            Vec::new(),
        ),
        None => ProbeOutcome::of(
            ProfileReadiness::Missing,
            format!(
                "no ambient {} IAM credentials detected (region={})",
                cloud.provider_str(),
                cloud.region()
            ),
            Vec::new(),
        ),
    }
}

pub(crate) fn plan_login_command(
    provider: NativeLoginProvider,
    profile_name: &str,
    profile_dir: &Path,
    profiles_root: &Path,
    home: Option<&Path>,
    env_lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<LoginCommandPlan, String> {
    let profile = validate_profile_name(profile_name)?;
    let validated_dir = validate_isolated_profile_dir(profile_dir, profiles_root, home)?;
    let env = NativeLoginProfile {
        provider,
        profile_dir: validated_dir.clone(),
    }
    .translate_env(&profile);
    let (var, bin, args): (&str, &str, &[&str]) = match provider {
        NativeLoginProvider::ClaudeOauth => ("SPAWN_AUTH_CLAUDE_BIN", "claude", &["auth", "login"]),
        NativeLoginProvider::CodexOauth => ("SPAWN_AUTH_CODEX_BIN", "codex", &["login"]),
        NativeLoginProvider::Agy => ("SPAWN_AUTH_AGY_BIN", "agy", &["auth", "login"]),
    };
    let program = env_lookup(var)
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| bin.to_string());
    Ok(LoginCommandPlan {
        profile,
        engine: provider.engine(),
        profile_dir: validated_dir,
        program,
        args: args.iter().map(|s| (*s).to_string()).collect(),
        env,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRelay {
    mode: String,
    base_url: String,
    api_key: SecretRef,
    #[serde(default)]
    engines: Vec<RelayEngine>,
    #[serde(default)]
    tiers: Vec<ModelTier>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawNative {
    mode: String,
    provider: String,
    profile_dir: Option<PathBuf>,
    #[serde(default)]
    tiers: Vec<ModelTier>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCloudIam {
    mode: String,
    provider: String,
    region: String,
    project: Option<String>,
    service_account: Option<String>,
    aws_profile: Option<String>,
    resource: Option<String>,
    tenant_id: Option<String>,
    endpoint: Option<String>,
    engines: Option<Vec<String>>,
    #[serde(default)]
    tiers: Vec<ModelTier>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLocal {
    mode: String,
    provider: LocalProvider,
    base_url: Option<String>,
    auth: Option<String>,
    #[serde(default)]
    engines: Vec<RelayEngine>,
    #[serde(default)]
    tiers: Vec<ModelTier>,
}

fn reject_plaintext_fields_in_json(profile_name: &str, value: &Value) -> Result<(), String> {
    let map = value
        .as_object()
        .ok_or_else(|| format!("[auth.profiles.{profile_name}] must be a TOML table"))?;
    let is_forbidden = |k: &str| {
        FORBIDDEN_FIELDS
            .split_whitespace()
            .any(|w| w == k.to_ascii_lowercase())
    };
    for (k, v) in map {
        if is_forbidden(k) {
            return Err(format!(
                "[auth.profiles.{profile_name}]: field `{k}` looks like an inline credential; {PLAINTEXT_ERR}"
            ));
        }
        if k.eq_ignore_ascii_case("api_key") {
            let sub = v.as_object().ok_or_else(|| format!("[auth.profiles.{profile_name}]: `api_key` must be a SecretRef table; {PLAINTEXT_ERR}"))?;
            if let Some(Value::String(e)) = sub.get("from_env") {
                validate_env_var_name(e)
                    .map_err(|err| format!("[auth.profiles.{profile_name}]: {err}"))?;
            }
            if let Some(Value::String(p)) = sub.get("from_file") {
                normalize_secret_file_path(Path::new(p))
                    .map_err(|err| format!("[auth.profiles.{profile_name}]: {err}"))?;
            }
        }
        if let Some(sub) = v.as_object() {
            for sk in sub.keys() {
                if is_forbidden(sk) {
                    return Err(format!(
                        "[auth.profiles.{profile_name}.{k}]: field `{sk}` looks like an inline credential; {PLAINTEXT_ERR}"
                    ));
                }
            }
        }
    }
    Ok(())
}

fn normalize_tiers(tiers: Vec<ModelTier>) -> Vec<ModelTier> {
    let mut out = Vec::new();
    for t in tiers {
        if !out.contains(&t) {
            out.push(t);
        }
    }
    if out.is_empty() {
        ModelTier::ALL.to_vec()
    } else {
        out
    }
}

fn validate_claude_only(name: &str, provider: &str, list: Option<&[String]>) -> Result<(), String> {
    let Some(list) = list else {
        return Ok(());
    };
    if list.is_empty() {
        return Err(format!(
            "[auth.profiles.{name}]: `engines` must not be empty when specified"
        ));
    }
    for raw in list {
        match raw.trim().to_ascii_lowercase().as_str() {
            "claude" => {}
            "agy" | "antigravity" => {
                return Err(format!(
                    "[auth.profiles.{name}]: engine `agy` only supports `native_login` (not `cloud_iam`)"
                ));
            }
            _ => {
                return Err(format!(
                    "[auth.profiles.{name}]: cloud_iam provider `{provider}` only permits [claude], got `{raw}`"
                ));
            }
        }
    }
    Ok(())
}

fn parse_cloud_iam(name: &str, value: Value) -> Result<(Vec<ModelTier>, AuthProfile), String> {
    let ctx = |e: String| format!("[auth.profiles.{name}]: {e}");
    let opt_id = |f: &str, v: Option<&str>| {
        v.map(|s| validate_safe_identifier(f, s))
            .transpose()
            .map_err(ctx)
    };
    let provider = value
        .as_object()
        .and_then(|m| m.get("provider"))
        .and_then(Value::as_str)
        .ok_or_else(|| ctx("cloud_iam requires `provider` (vertex | bedrock | azure)".to_string()))?
        .trim()
        .to_ascii_lowercase();
    let extra = match provider.as_str() {
        "vertex" => "project service_account",
        "bedrock" => "aws_profile",
        "azure" => "resource tenant_id",
        o => {
            return Err(ctx(format!(
                "unknown cloud_iam provider `{o}`; expected vertex, bedrock, or azure"
            )));
        }
    };
    let ok_key = |k: &str| {
        "mode provider region endpoint engines tiers"
            .split_whitespace()
            .chain(extra.split_whitespace())
            .any(|w| w == k)
    };
    if let Some(bad) = value
        .as_object()
        .and_then(|m| m.keys().find(|k| !ok_key(k)))
    {
        return Err(ctx(format!(
            "unknown field `{bad}` for cloud_iam provider `{provider}`"
        )));
    }
    let r: RawCloudIam = serde_json::from_value(value).map_err(|e| ctx(e.to_string()))?;
    let _ = (r.mode, r.provider);
    let region = validate_safe_identifier("region", &r.region).map_err(ctx)?;
    let endpoint = r
        .endpoint
        .as_deref()
        .map(validate_endpoint_url)
        .transpose()
        .map_err(|e| format!("[auth.profiles.{name}]: endpoint: {e}"))?;
    let iam = match provider.as_str() {
        "vertex" => {
            validate_claude_only(name, "vertex", r.engines.as_deref())?;
            CloudIamProfile::Vertex {
                region,
                project: opt_id("project", r.project.as_deref())?,
                service_account: opt_id("service_account", r.service_account.as_deref())?,
                endpoint,
            }
        }
        "bedrock" => {
            validate_claude_only(name, "bedrock", r.engines.as_deref())?;
            CloudIamProfile::Bedrock {
                region,
                aws_profile: opt_id("aws_profile", r.aws_profile.as_deref())?,
                endpoint,
            }
        }
        _ => {
            let engines: BTreeSet<AzureEngine> = match r.engines {
                None => [AzureEngine::Codex, AzureEngine::OpenCode]
                    .into_iter()
                    .collect(),
                Some(list) if list.is_empty() => {
                    return Err(ctx("`engines` must not be empty when specified".to_string()));
                }
                Some(list) => list
                    .into_iter()
                    .map(|s| AzureEngine::parse(&s).map_err(ctx))
                    .collect::<Result<_, _>>()?,
            };
            CloudIamProfile::Azure {
                region,
                resource: opt_id("resource", r.resource.as_deref())?,
                tenant_id: opt_id("tenant_id", r.tenant_id.as_deref())?,
                endpoint,
                engines,
            }
        }
    };
    Ok((r.tiers, AuthProfile::CloudIam(iam)))
}

fn parse_single_profile(
    name: &str,
    value: Value,
    default_root: &Path,
    home: Option<&Path>,
) -> Result<NamedAuthProfile, String> {
    let name = validate_profile_name(name)?;
    reject_plaintext_fields_in_json(&name, &value)?;
    let ctx = |e: String| format!("[auth.profiles.{name}]: {e}");
    let mode = value
        .as_object()
        .and_then(|m| m.get("mode"))
        .and_then(Value::as_str)
        .ok_or_else(|| {
            ctx("`mode` is required (relay | native_login | cloud_iam | local)".to_string())
        })?
        .trim()
        .to_ascii_lowercase();
    let (tiers, profile) = match mode.as_str() {
        "relay" => {
            let r: RawRelay = serde_json::from_value(value).map_err(|e| ctx(e.to_string()))?;
            let _ = r.mode;
            let base_url = validate_endpoint_url(&r.base_url).map_err(ctx)?;
            match &r.api_key {
                SecretRef::FromEnv { from_env } => {
                    validate_env_var_name(from_env).map_err(ctx)?;
                }
                SecretRef::FromFile { from_file } => {
                    normalize_secret_file_path(from_file).map_err(ctx)?;
                }
            }
            let engines: BTreeSet<RelayEngine> = r.engines.into_iter().collect();
            ensure!(
                !engines.is_empty(),
                "{}",
                ctx(
                    "`engines` must list at least one engine (claude, codex, opencode)".to_string()
                )
            );
            (
                r.tiers,
                AuthProfile::Relay(RelayProfile {
                    base_url,
                    api_key: r.api_key,
                    engines,
                }),
            )
        }
        "native_login" => {
            let r: RawNative = serde_json::from_value(value).map_err(|e| ctx(e.to_string()))?;
            let _ = r.mode;
            let provider = NativeLoginProvider::parse_provider(&r.provider).map_err(ctx)?;
            let cand = r.profile_dir.unwrap_or_else(|| default_root.join(&name));
            let profile_dir =
                validate_isolated_profile_dir(&cand, default_root, home).map_err(ctx)?;
            (
                r.tiers,
                AuthProfile::NativeLogin(NativeLoginProfile {
                    provider,
                    profile_dir,
                }),
            )
        }
        "cloud_iam" => parse_cloud_iam(&name, value)?,
        "local" => {
            let r: RawLocal = serde_json::from_value(value).map_err(|e| ctx(e.to_string()))?;
            let _ = r.mode;
            ensure!(
                r.auth
                    .as_deref()
                    .is_none_or(|a| a.trim().eq_ignore_ascii_case("none")),
                "{}",
                ctx("local profile `auth` must be \"none\" (use `mode = \"relay\"` with SecretRef for keyed gateways)".to_string())
            );
            let base_url = validate_endpoint_url(
                r.base_url
                    .as_deref()
                    .unwrap_or_else(|| r.provider.default_base_url()),
            )
            .map_err(ctx)?;
            let mut engines: BTreeSet<RelayEngine> = r.engines.into_iter().collect();
            if engines.is_empty() {
                engines.extend([RelayEngine::Codex, RelayEngine::OpenCode]);
            }
            (
                r.tiers,
                AuthProfile::Local(LocalProfile {
                    provider: r.provider,
                    base_url,
                    engines,
                }),
            )
        }
        o => {
            return Err(ctx(format!(
                "unknown mode `{o}`; expected relay, native_login, cloud_iam, or local"
            )));
        }
    };
    Ok(NamedAuthProfile {
        name,
        source: ProfileSource::Configured,
        tiers: normalize_tiers(tiers),
        profile,
    })
}

pub(crate) fn parse_auth_profiles_toml(
    toml_str: &str,
    default_root: &Path,
    home: Option<&Path>,
) -> Result<BTreeMap<String, NamedAuthProfile>, String> {
    if toml_str.trim().is_empty() {
        return Ok(BTreeMap::new());
    }
    let doc = toml_parser::parse(toml_str).map_err(|e| format!("parse auth TOML failed: {e}"))?;
    let Some(auth_val) = doc.get("auth") else {
        return Ok(BTreeMap::new());
    };
    let auth_obj = auth_val.as_object().ok_or("[auth] must be a TOML table")?;
    let Some(prof_val) = auth_obj.get("profiles") else {
        return Ok(BTreeMap::new());
    };
    let prof_obj = prof_val
        .as_object()
        .ok_or("[auth.profiles] must be a TOML table")?;
    let mut out = BTreeMap::new();
    for (name, entry) in prof_obj {
        let p = parse_single_profile(name, entry.clone(), default_root, home)?;
        out.insert(p.name.clone(), p);
    }
    Ok(out)
}

pub(crate) fn merge_with_default_profiles(
    mut configured: BTreeMap<String, NamedAuthProfile>,
    default_root: &Path,
) -> Vec<NamedAuthProfile> {
    for provider in [
        NativeLoginProvider::Agy,
        NativeLoginProvider::ClaudeOauth,
        NativeLoginProvider::CodexOauth,
    ] {
        let name = provider.default_profile_name().to_string();
        configured
            .entry(name.clone())
            .or_insert_with(|| NamedAuthProfile {
                profile: AuthProfile::NativeLogin(NativeLoginProfile {
                    provider,
                    profile_dir: default_root.join(&name),
                }),
                name,
                source: ProfileSource::Default,
                tiers: ModelTier::ALL.to_vec(),
            });
    }
    configured.into_values().collect()
}

fn toml_basic_string(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('"');
    for ch in raw.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                let _ = write!(&mut out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn strip_toml_comment(line: &str) -> &str {
    let (mut double_q, mut esc, mut single_q) = (false, false, false);
    for (i, ch) in line.char_indices() {
        if double_q {
            if esc {
                esc = false;
            } else if ch == '\\' {
                esc = true;
            } else if ch == '"' {
                double_q = false;
            }
        } else if single_q {
            if ch == '\'' {
                single_q = false;
            }
        } else {
            match ch {
                '#' => return &line[..i],
                '"' => double_q = true,
                '\'' => single_q = true,
                _ => {}
            }
        }
    }
    line
}

enum TomlHeader<'a> {
    Table(&'a str),
    ArrayOfTables,
}

fn parse_toml_header(trimmed: &str) -> Option<TomlHeader<'_>> {
    if !trimmed.starts_with('[') {
        return None;
    }
    let code = strip_toml_comment(trimmed).trim_end();
    if code
        .strip_prefix("[[")
        .and_then(|s| s.strip_suffix("]]"))
        .is_some_and(|i| !i.trim().is_empty())
    {
        return Some(TomlHeader::ArrayOfTables);
    }
    code.strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(TomlHeader::Table)
}

fn flush_pending<'a>(kept: &mut Vec<&'a str>, pending: &mut Vec<&'a str>) {
    if kept.is_empty() {
        while pending.first().is_some_and(|l| l.trim().is_empty()) {
            pending.remove(0);
        }
    }
    kept.append(pending);
}

pub(crate) fn upsert_relay_profile_toml(
    existing: &str,
    name: &str,
    relay: &RelayProfile,
    tiers: &[ModelTier],
    profiles_root: &Path,
    home: Option<&Path>,
) -> Result<String, String> {
    let valid_name = validate_profile_name(name)?;
    let _ = validate_endpoint_url(&relay.base_url)?;
    ensure!(
        !relay.engines.is_empty(),
        "relay profile must target at least one engine"
    );
    let target = format!("auth.profiles.{valid_name}");
    let target_dot = format!("{target}.");
    let (mut kept, mut pending, mut skip): (Vec<&str>, Vec<&str>, bool) =
        (Vec::new(), Vec::new(), false);
    for line in existing.lines() {
        let tr = line.trim();
        if let Some(hdr) = parse_toml_header(tr) {
            if matches!(hdr, TomlHeader::Table(s) if s == target || s.starts_with(&target_dot)) {
                pending.clear();
                skip = true;
                continue;
            }
            if skip {
                skip = false;
                flush_pending(&mut kept, &mut pending);
            }
            kept.push(line);
        } else if skip && tr.starts_with('[') {
            skip = false;
            flush_pending(&mut kept, &mut pending);
            kept.push(line);
        } else if skip {
            if tr.is_empty() || tr.starts_with('#') {
                pending.push(line);
            } else {
                pending.clear();
            }
        } else {
            kept.push(line);
        }
    }
    if skip && pending.iter().any(|l| !l.trim().is_empty()) {
        flush_pending(&mut kept, &mut pending);
    }
    while kept.last().is_some_and(|l| l.trim().is_empty()) {
        kept.pop();
    }
    let engines = relay
        .engines
        .iter()
        .map(|e| toml_basic_string(e.as_str()))
        .collect::<Vec<_>>()
        .join(", ");
    let tier_list = tiers
        .iter()
        .map(|t| toml_basic_string(t.as_str()))
        .collect::<Vec<_>>()
        .join(", ");
    let secret_line = match &relay.api_key {
        SecretRef::FromEnv { from_env } => format!("from_env = {}", toml_basic_string(from_env)),
        SecretRef::FromFile { from_file } => format!(
            "from_file = {}",
            toml_basic_string(&from_file.display().to_string())
        ),
    };
    let mut out = if kept.is_empty() {
        String::new()
    } else {
        format!("{}\n\n", kept.join("\n"))
    };
    let _ = write!(
        &mut out,
        "[auth.profiles.{valid_name}]\nmode = \"relay\"\nbase_url = {}\nengines = [{engines}]\ntiers = [{tier_list}]\n\n[auth.profiles.{valid_name}.api_key]\n{secret_line}\n",
        toml_basic_string(&relay.base_url)
    );
    parse_auth_profiles_toml(&out, profiles_root, home).map_err(|e| {
        format!("upsert `{valid_name}` conflicts with existing TOML structure: {e}")
    })?;
    Ok(out)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct RedactedProfileView {
    pub(crate) name: String,
    pub(crate) source: ProfileSource,
    pub(crate) engines: Vec<Engine>,
    pub(crate) tiers: Vec<ModelTier>,
    pub(crate) readiness: ProfileReadiness,
    pub(crate) detail: String,
    pub(crate) warnings: Vec<String>,
    #[serde(flatten)]
    pub(crate) details: Value,
    pub(crate) env_preview: BTreeMap<&'static str, BTreeMap<String, String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct AuthSummary {
    pub(crate) total: usize,
    pub(crate) configured: usize,
    pub(crate) ready: usize,
    pub(crate) missing: usize,
    pub(crate) reauth_required: usize,
    pub(crate) configured_ready: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct AuthReport {
    pub(crate) schema_version: u32,
    pub(crate) config_path: String,
    pub(crate) config_exists: bool,
    pub(crate) profiles_root_dir: String,
    pub(crate) ok: bool,
    pub(crate) summary: AuthSummary,
    pub(crate) profiles: Vec<RedactedProfileView>,
}

fn secret_source_json(s: &SecretRef) -> Value {
    match s {
        SecretRef::FromEnv { from_env } => json!({ "kind": "from_env", "var": from_env }),
        SecretRef::FromFile { from_file } => {
            json!({ "kind": "from_file", "path": from_file.display().to_string() })
        }
    }
}

fn redact_profile_view(named: &NamedAuthProfile, probe: ProbeOutcome) -> RedactedProfileView {
    let mut env_preview = BTreeMap::new();
    let details = match &named.profile {
        AuthProfile::Relay(r) => {
            for &e in &r.engines {
                if let Ok(p) = r.translate_env(e, "<redacted>") {
                    env_preview.insert(e.as_str(), p.masked_summary());
                }
            }
            json!({ "mode": "relay", "base_url": r.base_url, "secret_source": secret_source_json(&r.api_key) })
        }
        AuthProfile::NativeLogin(n) => {
            env_preview.insert(
                n.provider.engine().as_str(),
                n.translate_env(&named.name).masked_summary(),
            );
            json!({ "mode": "native_login", "provider": n.provider, "isolated_dir": n.profile_dir.display().to_string() })
        }
        AuthProfile::CloudIam(c) => {
            for e in c.engines() {
                if let Ok(p) = c.translate_env(e) {
                    env_preview.insert(e.as_str(), p.masked_summary());
                }
            }
            let cloud = match c {
                CloudIamProfile::Vertex {
                    region,
                    project,
                    service_account,
                    ..
                } => {
                    json!({ "provider": "vertex", "region": region, "project": project, "service_account": service_account })
                }
                CloudIamProfile::Bedrock {
                    region,
                    aws_profile,
                    ..
                } => {
                    json!({ "provider": "bedrock", "region": region, "aws_profile": aws_profile })
                }
                CloudIamProfile::Azure {
                    region,
                    resource,
                    tenant_id,
                    ..
                } => {
                    json!({ "provider": "azure", "region": region, "resource": resource, "tenant_id": tenant_id })
                }
            };
            json!({ "mode": "cloud_iam", "base_url": c.endpoint(), "cloud": cloud })
        }
        AuthProfile::Local(l) => {
            for &e in &l.engines {
                if let Ok(p) = l.translate_env(e) {
                    env_preview.insert(e.as_str(), p.masked_summary());
                }
            }
            json!({ "mode": "local", "local_provider": l.provider, "base_url": l.base_url, "local_auth": "none" })
        }
    };
    RedactedProfileView {
        name: named.name.clone(),
        source: named.source,
        engines: named.profile.engines(),
        tiers: named.tiers.clone(),
        readiness: probe.readiness,
        detail: probe.detail,
        warnings: probe.warnings,
        details,
        env_preview,
    }
}

fn load_configured_profiles(
    config_path: &Path,
    profiles_root: &Path,
    home: Option<&Path>,
) -> Result<(bool, BTreeMap<String, NamedAuthProfile>), String> {
    if !config_path.is_file() {
        return Ok((false, BTreeMap::new()));
    }
    let raw = fs::read_to_string(config_path)
        .map_err(|e| format!("read auth config {}: {e}", config_path.display()))?;
    Ok((true, parse_auth_profiles_toml(&raw, profiles_root, home)?))
}

pub(crate) fn evaluate_profiles_report_with(
    config_path: &Path,
    profiles_root: &Path,
    env: &dyn Fn(&str) -> Option<String>,
    file_exists: &dyn Fn(&Path) -> bool,
    file_reader: &dyn Fn(&Path) -> Option<String>,
    home: Option<&Path>,
    now: i64,
) -> Result<AuthReport, String> {
    let validated_root = validate_profiles_root_dir(profiles_root, home)?;
    let (config_exists, configured) = load_configured_profiles(config_path, &validated_root, home)?;
    let all = merge_with_default_profiles(configured, &validated_root);
    let mut views = Vec::with_capacity(all.len());
    let (mut ready, mut missing, mut reauth, mut cfg_n, mut cfg_ready) = (0, 0, 0, 0, 0);
    for named in &all {
        let probe = match &named.profile {
            AuthProfile::Relay(r) => probe_secret_ref_with(&r.api_key, env),
            AuthProfile::NativeLogin(n) => {
                probe_native_login(&n.profile_dir, &validated_root, n.provider, home, now)
            }
            AuthProfile::CloudIam(c) => {
                probe_cloud_iam_with(c, env, file_exists, file_reader, home)
            }
            AuthProfile::Local(l) => ProbeOutcome::of(
                ProfileReadiness::Ready,
                format!(
                    "local {} endpoint {} (auth=none)",
                    l.provider.as_str(),
                    l.base_url
                ),
                Vec::new(),
            ),
        };
        if named.source == ProfileSource::Configured {
            cfg_n += 1;
        }
        match probe.readiness {
            ProfileReadiness::Ready => {
                ready += 1;
                if named.source == ProfileSource::Configured {
                    cfg_ready += 1;
                }
            }
            ProfileReadiness::Missing => missing += 1,
            ProfileReadiness::ReauthRequired => reauth += 1,
        }
        views.push(redact_profile_view(named, probe));
    }
    let ok = if cfg_n > 0 {
        cfg_ready == cfg_n && reauth == 0
    } else {
        ready > 0 && reauth == 0
    };
    Ok(AuthReport {
        schema_version: 1,
        config_path: config_path.display().to_string(),
        config_exists,
        profiles_root_dir: validated_root.display().to_string(),
        ok,
        summary: AuthSummary {
            total: views.len(),
            configured: cfg_n,
            ready,
            missing,
            reauth_required: reauth,
            configured_ready: cfg_ready,
        },
        profiles: views,
    })
}

fn format_report_text(report: &AuthReport, heading: &str) -> String {
    let mut out = String::new();
    let s = &report.summary;
    let _ = writeln!(
        &mut out,
        "{heading}: config={} (exists={}) profiles_root={}",
        report.config_path, report.config_exists, report.profiles_root_dir
    );
    let _ = writeln!(
        &mut out,
        "summary: total={} configured={} ready={} missing={} reauth_required={} ok={}",
        s.total, s.configured, s.ready, s.missing, s.reauth_required, report.ok
    );
    for p in &report.profiles {
        let engines = p
            .engines
            .iter()
            .map(|e| e.as_str())
            .collect::<Vec<_>>()
            .join(",");
        let tiers = p
            .tiers
            .iter()
            .map(|t| t.as_str())
            .collect::<Vec<_>>()
            .join(",");
        let mode = p.details["mode"].as_str().unwrap_or("-");
        let iso = p.details["isolated_dir"].as_str().unwrap_or("-");
        let src = if p.source == ProfileSource::Configured {
            "configured"
        } else {
            "default"
        };
        let _ = writeln!(
            &mut out,
            "- {} [{}|{src}] mode={mode} engines=[{engines}] tiers=[{tiers}] isolated_dir={iso} — {}",
            p.name,
            p.readiness.as_str(),
            p.detail
        );
        for w in &p.warnings {
            let _ = writeln!(&mut out, "  warning: {w}");
        }
    }
    out
}

#[derive(Default)]
struct ParsedAuthArgs {
    positional: Option<String>,
    values: BTreeMap<String, String>,
    switches: BTreeSet<String>,
}

fn parse_auth_args(
    args: &[String],
    pos_label: Option<&str>,
    values_ok: &[&str],
    switches_ok: &[&str],
) -> Result<ParsedAuthArgs, String> {
    let mut p = ParsedAuthArgs::default();
    let mut it = args.iter();
    while let Some(word) = it.next() {
        if let Some(body) = word.strip_prefix("--") {
            let (name, inline) = body
                .split_once('=')
                .map_or((body, None), |(n, v)| (n, Some(v)));
            if FORBIDDEN_FLAGS
                .split_whitespace()
                .any(|f| f == name.to_ascii_lowercase())
            {
                return Err(format!("flag `--{name}` is forbidden: {PLAINTEXT_ERR}"));
            }
            if switches_ok.contains(&name) {
                if inline.is_some() {
                    return Err(format!("--{name} takes no value"));
                }
                p.switches.insert(name.to_string());
                continue;
            }
            if !values_ok.contains(&name) {
                return Err(format!("unknown flag --{name}"));
            }
            let val = match inline {
                Some("") => return Err(format!("--{name} needs a value")),
                Some(v) => v.to_string(),
                None => {
                    let next = it.next().ok_or_else(|| format!("--{name} needs a value"))?;
                    if next.starts_with("--") {
                        return Err(format!("--{name} needs a value, found {next}"));
                    }
                    next.clone()
                }
            };
            if p.values.insert(name.to_string(), val).is_some() {
                return Err(format!("duplicate flag --{name}"));
            }
        } else if word.starts_with('-') {
            return Err(format!("unknown flag {word}"));
        } else if pos_label.is_some() {
            if p.positional.replace(word.clone()).is_some() {
                return Err(format!("unexpected extra argument `{word}`"));
            }
        } else {
            return Err(format!("unexpected argument `{word}`"));
        }
    }
    if let Some(label) = pos_label
        && p.positional.is_none()
    {
        return Err(format!("missing required positional argument {label}"));
    }
    Ok(p)
}

fn parse_comma_items<T>(
    raw: Option<&str>,
    f: impl Fn(&str) -> Result<T, String>,
) -> Result<Vec<T>, String> {
    let Some(text) = raw else {
        return Ok(Vec::new());
    };
    text.split(',')
        .map(|s| {
            let t = s.trim();
            if t.is_empty() {
                Err("empty item in comma-separated list".to_string())
            } else {
                f(t)
            }
        })
        .collect()
}

pub(crate) fn command(rest: &[String]) -> Result<i32, String> {
    command_with_config(None, rest)
}

pub(crate) fn command_with_config(
    cli_config: Option<&str>,
    rest: &[String],
) -> Result<i32, String> {
    let Some((verb, tail)) = rest.split_first() else {
        return Err(USAGE.to_string());
    };
    match verb.as_str() {
        "list" => run_list_or_check(cli_config, tail, false),
        "check" => run_list_or_check(cli_config, tail, true),
        "add-relay" => run_add_relay(cli_config, tail),
        "login" => run_login(cli_config, tail),
        o => Err(format!("unknown auth subcommand `{o}`\n{USAGE}")),
    }
}

fn explicit_cfg(p: &ParsedAuthArgs, cli_config: Option<&str>) -> Option<PathBuf> {
    p.values
        .get("config")
        .map(PathBuf::from)
        .or_else(|| cli_config.map(PathBuf::from))
}

fn run_list_or_check(
    cli_config: Option<&str>,
    args: &[String],
    fail_on_unready: bool,
) -> Result<i32, String> {
    let p = parse_auth_args(args, None, &["config"], &["json"])?;
    let home = config::env_value("HOME").map(PathBuf::from);
    let report = evaluate_profiles_report_with(
        &config::auth_config_read_path(explicit_cfg(&p, cli_config).as_deref()),
        &config::auth_profiles_root_dir()?,
        &|k| config::env_value(k),
        &Path::exists,
        &|path| fs::read_to_string(path).ok(),
        home.as_deref(),
        current_unix_secs(),
    )?;
    if p.switches.contains("json") {
        print_json("auth JSON report", &report)?;
    } else {
        print!(
            "{}",
            format_report_text(
                &report,
                if fail_on_unready {
                    "spawn auth check"
                } else {
                    "spawn auth list"
                }
            )
        );
    }
    Ok(i32::from(fail_on_unready && !report.ok))
}

fn run_add_relay(cli_config: Option<&str>, args: &[String]) -> Result<i32, String> {
    let p = parse_auth_args(
        args,
        Some("<name>"),
        &["url", "key-env", "key-file", "engines", "tiers", "config"],
        &["json"],
    )?;
    let name = validate_profile_name(p.positional.as_deref().unwrap_or_default())?;
    let base_url = validate_endpoint_url(p.values.get("url").ok_or("--url is required")?)?;
    let api_key = match (p.values.get("key-env"), p.values.get("key-file")) {
        (Some(_), Some(_)) => {
            return Err("specify either --key-env or --key-file, not both".to_string());
        }
        (Some(var), None) => SecretRef::FromEnv {
            from_env: validate_env_var_name(var)?,
        },
        (None, Some(path)) => SecretRef::FromFile {
            from_file: normalize_secret_file_path(Path::new(path))?,
        },
        (None, None) => {
            return Err(format!(
                "either --key-env or --key-file is required; {PLAINTEXT_ERR}"
            ));
        }
    };
    let pe = parse_comma_items(
        p.values.get("engines").map(String::as_str),
        RelayEngine::parse,
    )?;
    let engines: BTreeSet<RelayEngine> = if pe.is_empty() {
        [RelayEngine::Claude, RelayEngine::Codex]
            .into_iter()
            .collect()
    } else {
        pe.into_iter().collect()
    };
    let tiers = normalize_tiers(parse_comma_items(
        p.values.get("tiers").map(String::as_str),
        ModelTier::parse,
    )?);
    let relay = RelayProfile {
        base_url,
        api_key,
        engines,
    };
    let target = config::auth_config_write_path(explicit_cfg(&p, cli_config).as_deref());
    let existing = if target.exists() {
        fs::read_to_string(&target)
            .map_err(|e| format!("read existing auth config {}: {e}", target.display()))?
    } else {
        String::new()
    };
    let home = config::env_value("HOME").map(PathBuf::from);
    let updated = upsert_relay_profile_toml(
        &existing,
        &name,
        &relay,
        &tiers,
        &config::auth_profiles_root_dir()?,
        home.as_deref(),
    )?;
    write_text_atomic(&target, &updated, Some(0o600), "auth config")?;
    if p.switches.contains("json") {
        let payload = json!({
            "schema_version": 1, "action": "add-relay", "profile": name, "mode": "relay",
            "config_path": target.display().to_string(), "base_url": relay.base_url,
            "engines": relay.engines, "tiers": tiers, "secret_source": secret_source_json(&relay.api_key),
        });
        print_json("add-relay output", &payload)?;
    } else {
        let engs = relay
            .engines
            .iter()
            .map(|e| e.as_str())
            .collect::<Vec<_>>()
            .join(",");
        let src = match &relay.api_key {
            SecretRef::FromEnv { from_env } => format!("from_env:{from_env}"),
            SecretRef::FromFile { from_file } => format!("from_file:{}", from_file.display()),
        };
        println!(
            "saved relay auth profile `{name}` in {} (url={}, engines=[{engs}], secret={src})",
            target.display(),
            relay.base_url
        );
    }
    Ok(0)
}

fn create_private_dir_only_if_new(path: &Path) -> Result<(), String> {
    let check_existing = |m: fs::Metadata| {
        if m.file_type().is_symlink() || !m.is_dir() {
            Err(format!(
                "isolated auth path {} exists as symlink or non-directory",
                path.display()
            ))
        } else {
            Ok(())
        }
    };
    match fs::symlink_metadata(path) {
        Ok(m) => check_existing(m),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let mut b = DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                b.mode(0o700);
            }
            match b.create(path) {
                Ok(()) => Ok(()),
                Err(ce) if ce.kind() == std::io::ErrorKind::AlreadyExists => {
                    check_existing(fs::symlink_metadata(path).map_err(|e2| {
                        format!("inspect isolated auth path {}: {e2}", path.display())
                    })?)
                }
                Err(ce) => Err(format!("create isolated auth dir {}: {ce}", path.display())),
            }
        }
        Err(e) => Err(format!("stat isolated auth path {}: {e}", path.display())),
    }
}

pub(crate) fn ensure_isolated_dirs(
    dir: &Path,
    profiles_root: &Path,
    home: Option<&Path>,
) -> Result<(), String> {
    let valid_dir = validate_isolated_profile_dir(dir, profiles_root, home)?;
    let valid_root = validate_profiles_root_dir(profiles_root, home)?;
    if let Some(p) = valid_root
        .parent()
        .filter(|p| !p.as_os_str().is_empty() && !p.exists())
    {
        fs::create_dir_all(p)
            .map_err(|e| format!("create parent of auth profiles root {}: {e}", p.display()))?;
    }
    create_private_dir_only_if_new(&valid_root)?;
    let rel = valid_dir.strip_prefix(&valid_root).map_err(|_| {
        format!(
            "profile_dir {} escapes {}",
            valid_dir.display(),
            valid_root.display()
        )
    })?;
    let mut cur = valid_root;
    for c in rel.components() {
        cur.push(c);
        create_private_dir_only_if_new(&cur)?;
    }
    create_private_dir_only_if_new(&valid_dir.join("xdg-config"))?;
    create_private_dir_only_if_new(&valid_dir.join("xdg-data"))
}

fn run_login(cli_config: Option<&str>, args: &[String]) -> Result<i32, String> {
    let p = parse_auth_args(args, Some("<engine>"), &["profile", "config"], &[])?;
    let provider =
        NativeLoginProvider::parse_provider(p.positional.as_deref().unwrap_or_default())?;
    let config_path = config::auth_config_read_path(explicit_cfg(&p, cli_config).as_deref());
    let profiles_root = config::auth_profiles_root_dir()?;
    let home = config::env_value("HOME").map(PathBuf::from);
    let (_, configured) = load_configured_profiles(&config_path, &profiles_root, home.as_deref())?;
    let (profile_name, profile_dir) = if let Some(req) = p.values.get("profile") {
        let vname = validate_profile_name(req)?;
        if let Some(ex) = configured.get(&vname) {
            match &ex.profile {
                AuthProfile::NativeLogin(n) if n.provider == provider => {
                    (ex.name.clone(), n.profile_dir.clone())
                }
                AuthProfile::NativeLogin(n) => {
                    return Err(format!(
                        "profile `{vname}` is configured for `{}`, not `{}`",
                        n.provider.as_str(),
                        provider.as_str()
                    ));
                }
                other => {
                    return Err(format!(
                        "profile `{vname}` uses mode `{}`; `spawn auth login` requires `native_login`",
                        other.mode_str()
                    ));
                }
            }
        } else {
            (vname.clone(), profiles_root.join(&vname))
        }
    } else if let Some(m) = configured
        .values()
        .find(|e| matches!(&e.profile, AuthProfile::NativeLogin(n) if n.provider == provider))
        && let AuthProfile::NativeLogin(n) = &m.profile
    {
        (m.name.clone(), n.profile_dir.clone())
    } else {
        let def = provider.default_profile_name();
        (def.to_string(), profiles_root.join(def))
    };
    let plan = plan_login_command(
        provider,
        &profile_name,
        &profile_dir,
        &profiles_root,
        home.as_deref(),
        &|k| config::env_value(k),
    )?;
    ensure_isolated_dirs(&plan.profile_dir, &profiles_root, home.as_deref())?;
    println!(
        "launching isolated `{}` login for profile `{}` in {}",
        plan.engine,
        plan.profile,
        plan.profile_dir.display()
    );
    let mut cmd = Command::new(&plan.program);
    cmd.args(&plan.args);
    for k in &plan.env.unset {
        cmd.env_remove(k);
    }
    for (k, v) in &plan.env.set {
        cmd.env(k, v);
    }
    let status = cmd.status().map_err(|e| {
        format!(
            "failed to start `{}` for isolated login (`{}`): {e}",
            plan.program, plan.profile
        )
    })?;
    Ok(status.code().unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch_dir(label: &str) -> PathBuf {
        let ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir =
            std::env::temp_dir().join(format!("spawn-auth-{label}-{}-{ns}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn url_secret_redaction_adt_bounds_and_toml_upsert_matrix() {
        let canary = "sk-b1-canary-never-leak-7741";
        let args = |xs: &[&str]| xs.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
        for bad in [
            format!("https://gw.example/v1?api-key={canary}"),
            format!("https://gw.example/v1;key={canary}"),
            format!("https://gw.example/v1#token={canary}"),
            format!("HTTPS://user:{canary}@gw.example/v1"),
            format!("https://gw.example/v1%3Fapi-key={canary}"),
            format!("https://gw.example/v1\u{200b}{canary}"),
        ] {
            assert!(!validate_endpoint_url(&bad).unwrap_err().contains(canary));
            assert!(
                !command(&args(&[
                    "add-relay",
                    "leaky",
                    "--url",
                    &bad,
                    "--key-env",
                    "GW_KEY"
                ]))
                .unwrap_err()
                .contains(canary)
            );
        }
        assert_eq!(
            validate_endpoint_url("HTTPS://gw.example/v1/"),
            Ok("https://gw.example/v1".into())
        );

        // Never echo mispasted secrets in CLI or TOML errors; forbid agy/cross-cloud/credential_chain.
        let root = Path::new("/var/lib/spawn/auth-profiles");
        for cli in [
            args(&[
                "add-relay",
                "r",
                "--url",
                "https://gw.example",
                "--key-env",
                canary,
            ]),
            args(&[
                "add-relay",
                "r",
                "--url",
                "https://gw.example",
                "--key-file",
                canary,
            ]),
        ] {
            assert!(!command(&cli).unwrap_err().contains(canary));
        }
        assert!(
            command(&args(&[
                "add-relay",
                "bad",
                "--url",
                "https://gw.example",
                "--key-env",
                "K",
                "--engines",
                "claude,agy"
            ]))
            .unwrap_err()
            .contains("native_login")
        );
        for bad_toml in [
            format!("[auth.profiles.r]\nmode=\"relay\"\nbase_url=\"https://gw.example\"\nengines=[\"claude\"]\napi_key={{from_env=\"{canary}\"}}"),
            "[auth.profiles.p]\nmode=\"relay\"\nbase_url=\"https://gw.example\"\nengines=[\"agy\"]\napi_key={from_env=\"K\"}".into(),
            "[auth.profiles.p]\nmode=\"cloud_iam\"\nprovider=\"vertex\"\nregion=\"us-central1\"\naws_profile=\"p\"".into(),
            "[auth.profiles.p]\nmode=\"cloud_iam\"\nprovider=\"vertex\"\nregion=\"us-central1\"\ncredential_chain=[\"adc\"]".into(),
        ] {
            let err = parse_auth_profiles_toml(&bad_toml, root, None).unwrap_err();
            assert!(!err.contains(canary), "{err}");
        }

        // Upsert preserves arrays of tables, comments, quoted-hash headers; fails closed on malformed header or escaping profile_dir.
        let relay = RelayProfile {
            base_url: "https://new.example/v1".into(),
            api_key: SecretRef::FromEnv {
                from_env: "NEW_KEY".into(),
            },
            engines: [RelayEngine::Claude, RelayEngine::Codex]
                .into_iter()
                .collect(),
        };
        let initial = "# top\n[auth.profiles.x]\nmode = \"relay\"\nbase_url = \"https://old.example/v1\"\nengines = [\"claude\"]\n[auth.profiles.x.api_key]\nfrom_env = \"OLD_KEY\"\n\n# keep\n[[hooks]]\ncmd = \"keep\"\n[labels.\"a#b\"]\nk = 1\n[server]\nport = 8080\n";
        let upd =
            upsert_relay_profile_toml(initial, "x", &relay, &ModelTier::ALL, root, None).unwrap();
        let doc = toml_parser::parse(&upd).unwrap();
        assert!(
            upd.contains("# keep")
                && !upd.contains("OLD_KEY")
                && doc["hooks"][0]["cmd"] == json!("keep")
                && doc["labels"]["a#b"]["k"] == json!(1)
        );
        assert!(upsert_relay_profile_toml("[auth.profiles.x]\nmode=\"relay\"\nbase_url=\"https://a\"\nengines=[\"claude\"]\n[auth.profiles.x.api_key]\nfrom_env=\"K\"\n\n[unclosed\nk = 1\n", "x", &relay, &ModelTier::ALL, root, None).is_err());
    }

    fn verify_profile_report_and_env_translation(
        sc: &Path,
        root: &Path,
        home: &Path,
        iso: &Path,
        now: i64,
    ) {
        let cfg = sc.join("auth.toml");
        fs::write(&cfg, format!(
            "[auth.profiles.relay-env]\nmode=\"relay\"\nbase_url=\"https://gw.example/v1\"\nengines=[\"claude\"]\n[auth.profiles.relay-env.api_key]\nfrom_env=\"RELAY_KEY\"\n\n\
             [auth.profiles.claude-work]\nmode=\"native_login\"\nprovider=\"claude_oauth\"\nprofile_dir=\"{}\"\n\n\
             [auth.profiles.az]\nmode=\"cloud_iam\"\nprovider=\"azure\"\nregion=\"eastus\"\nresource=\"aoai\"\nengines=[\"codex\"]\n\n\
             [auth.profiles.aws]\nmode=\"cloud_iam\"\nprovider=\"bedrock\"\nregion=\"us-east-1\"\naws_profile=\"prod\"\n",
            iso.display()
        )).unwrap();
        let aws_cfg = home.join(".aws/config");
        let rep = evaluate_profiles_report_with(
            &cfg,
            root,
            &|k| (k == "RELAY_KEY").then(|| "sk-canary-val-5512".into()),
            &|p| p == aws_cfg,
            &|p| (p == aws_cfg).then(|| "[profile prod]\nregion = us-east-1\n".into()),
            Some(home),
            now,
        )
        .unwrap();
        let js = serde_json::to_value(&rep).unwrap();
        assert!(!js.to_string().contains("sk-canary-val-5512"));
        let r_obj = js["profiles"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["name"] == "relay-env")
            .unwrap()
            .as_object()
            .unwrap();
        assert!(!r_obj.contains_key("isolated_dir") && !r_obj.contains_key("cloud"));
        assert_eq!(
            rep.profiles
                .iter()
                .find(|p| p.name == "aws")
                .unwrap()
                .readiness,
            ProfileReadiness::Ready
        );
        assert_eq!(
            rep.profiles
                .iter()
                .find(|p| p.name == "az")
                .unwrap()
                .engines,
            vec![Engine::Codex]
        );
        let azure = CloudIamProfile::Azure {
            region: "eastus".into(),
            resource: None,
            tenant_id: None,
            endpoint: None,
            engines: [AzureEngine::Codex].into_iter().collect(),
        };
        assert!(
            azure.translate_env(Engine::Codex).is_ok()
                && azure.translate_env(Engine::OpenCode).is_err()
        );
    }

    #[test]
    fn containment_permissions_probes_tagged_json_and_env_translation_matrix() {
        use std::os::unix::fs::PermissionsExt;

        let sc = scratch_dir("all");
        let (home, root, ext) = (
            sc.join("home"),
            sc.join("controlled/auth-profiles"),
            sc.join("ext-0755"),
        );
        for d in [
            home.join(".ssh"),
            home.join(".claude"),
            root.clone(),
            ext.clone(),
        ] {
            fs::create_dir_all(&d).unwrap();
        }
        fs::set_permissions(&ext, fs::Permissions::from_mode(0o755)).unwrap();
        for blocked in [
            PathBuf::from("/etc"),
            ext.clone(),
            root.clone(),
            home.join(".ssh"),
            home.join(".claude"),
            root.join("../escape"),
        ] {
            assert!(validate_isolated_profile_dir(&blocked, &root, Some(&home)).is_err());
        }
        let esc = root.join("esc-ssh");
        std::os::unix::fs::symlink(home.join(".ssh"), &esc).unwrap();
        assert!(validate_isolated_profile_dir(&esc, &root, Some(&home)).is_err());
        assert!(ensure_isolated_dirs(&ext, &root, Some(&home)).is_err());
        assert_eq!(
            fs::metadata(&ext).unwrap().permissions().mode() & 0o777,
            0o755
        );
        let fresh = root.join("fresh");
        ensure_isolated_dirs(&fresh, &root, Some(&home)).unwrap();
        assert_eq!(
            fs::metadata(&fresh).unwrap().permissions().mode() & 0o777,
            0o700
        );

        let now = 1_750_000_000_i64;
        let iso = root.join("claude-work");
        let probe = || {
            probe_native_login(
                &iso,
                &root,
                NativeLoginProvider::ClaudeOauth,
                Some(&home),
                now,
            )
            .readiness
        };
        assert_eq!(probe(), ProfileReadiness::Missing);
        fs::create_dir_all(&iso).unwrap();
        for (delta, expected) in [
            (3600, ProfileReadiness::Ready),
            (-10, ProfileReadiness::ReauthRequired),
        ] {
            fs::write(
                iso.join(".credentials.json"),
                format!(
                    r#"{{"claudeAiOauth":{{"expiresAt":{}}}}}"#,
                    (now + delta) * 1000
                ),
            )
            .unwrap();
            assert_eq!(probe(), expected);
        }
        let plan = plan_login_command(
            NativeLoginProvider::Agy,
            "agy-work",
            &root.join("agy-work"),
            &root,
            Some(&home),
            &|_| None,
        )
        .unwrap();
        assert!(plan.engine == Engine::Agy && plan.env.set.contains_key("AGY_HOME"));
        verify_profile_report_and_env_translation(&sc, &root, &home, &iso, now);
        let _ = fs::remove_dir_all(&sc);
    }
}
