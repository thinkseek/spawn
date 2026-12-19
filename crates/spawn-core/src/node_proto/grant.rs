//! Pure data model for job grants (`spawn-node-grant-v1`).

use serde::{Deserialize, Serialize};

use super::cas_sync::check_sha256_digest as check_digest_syntax;
use super::codec::{is_lower_hex, sha256_hex};
use super::json::{self, OrderedMap};
use super::spec::Holds;
use super::target::{check_target, is_job_id};
use super::{Error, VERSION};

/// The first line of the grant signing input.
pub const GRANT_PREFIX: &str = "spawn-node-grant-v1";

/// Protocol denylist shared by every job kind. The node supplies these values.
pub const NODE_OWNED_ENV: [&str; 8] = include!("node_owned_env.json");

/// The signed bytes of a grant.
pub fn grant_signing_input(grant: &[u8]) -> Vec<u8> {
    format!("{GRANT_PREFIX}\n{}\n", sha256_hex(grant)).into_bytes()
}

/// Variables a `JobKind::Agent` grant's `env` may name, and no others
pub const AGENT_GRANT_ENV: [&str; 11] = [
    "LANG",
    "TERM",
    "NO_COLOR",
    "SPAWN_AGENT_MODEL",
    "SPAWN_EXECUTION_ID",
    "SPAWN_SESSION_ID",
    "SPAWN_TASK_ID",
    "SPAWN_MISSION_ID",
    "CLAUDE_MODEL",
    "ANTHROPIC_MODEL",
    "OPENAI_MODEL",
];

/// What a job is. The wire tags are the Go node's `proto.JobKind*`
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobKind {
    /// Gate run.
    Gate,
    /// Build job.
    Build,
    /// De-batch job.
    DeBatch,
    /// An agent session the node runs through `spawn-hc`
    Agent,
}

/// A grant's `inputs`: a gate's commits, or an agent's session. Which one a
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum GrantInputs {
    /// The inputs of a `gate` job.
    Gate(GateInputs),
    /// The inputs of an `agent` job.
    Agent(AgentInputs),
}

impl GrantInputs {
    /// `value` read as the inputs of a job of `kind`: an agent's for
    pub fn of_kind(kind: JobKind, value: serde_json::Value) -> Result<Self, serde_json::Error> {
        Ok(match kind {
            JobKind::Agent => Self::Agent(serde_json::from_value(value)?),
            JobKind::Gate | JobKind::Build | JobKind::DeBatch => {
                Self::Gate(serde_json::from_value(value)?)
            }
        })
    }
}

/// How an agent session starts (Go `AgentGrantInputs.PromptMode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptMode {
    /// A long-lived interactive session.
    Interactive,
    /// One prompt, one answer, then the engine exits.
    Oneshot,
    /// Continue the native session `resume_native_session_id`.
    Resume,
}

/// The repository and commit an agent session works on (AR-5C, decision
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentWorkspace {
    /// Repository slug, as a gate's `inputs.repo` names it.
    pub repo: String,
    /// The commit to start from (40 lowercase hex).
    pub base: String,
}

impl AgentWorkspace {
    /// A slug `^A-Za-z0-9{0,63}$` with no `..` (as Go's
    pub fn validate(&self) -> Result<(), Error> {
        let repo = self.repo.as_bytes();
        if repo.is_empty()
            || repo.len() > 64
            || !repo[0].is_ascii_alphanumeric()
            || !repo
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
            || repo.windows(2).any(|pair| pair == b"..")
        {
            return Err(Error::Grant("agent workspace repo"));
        }
        if !is_lower_hex(&self.base, 40) {
            return Err(Error::Grant("agent workspace base"));
        }
        Ok(())
    }
}

/// The inputs of an agent job (Go `proto.AgentGrantInputs`, field for
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentInputs {
    /// Enable structured turns on capable nodes only.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub structured_driver: bool,
    /// Driver selected for the engine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver_kind: Option<String>,
    /// Managed session bound by the signed grant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Engine name, `^[a-z0-9][a-z0-9_-]{0,31}$` (`claude`, `codex`, ...).
    pub engine: String,
    /// Node-local terminal name; the node picks one from the job id when
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal: Option<String>,
    /// The repository and commit the session works on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<AgentWorkspace>,
    /// Working directory under the node's agent work root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_dir: Option<String>,
    /// How the session starts (interactive when absent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_mode: Option<PromptMode>,
    /// First prompt sent to the engine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_prompt: Option<String>,
    /// Native session to continue: non-empty when `prompt_mode` is
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_native_session_id: Option<String>,
    /// Model the engine is started with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Named per-node subscription / execution profile (`^[a-z0-9][a-z0-9_-]{0,63}$`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_profile: Option<String>,
    /// Per-turn timeout in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_timeout_s: Option<u64>,
    /// `spawn-hc` session the terminal joins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub herdr_session: Option<String>,
    /// The digest (`sha256:<64 lowercase hex>`) of the job's context pack
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_digest: Option<String>,
    /// An unattended session's native-session capture/restore (spawn-node
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_resume: Option<Box<NativeResumeSpec>>,
}

/// The node capability (`spec.versions`) an unattended native-session job
pub const NATIVE_RESUME_CLAUDE: &str = "native-resume-claude";
/// The version of [`NATIVE_RESUME_CLAUDE`] this control plane speaks.
pub const NATIVE_RESUME_VERSION: &str = "1";

/// An unattended session's native-session capture/restore (Go
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeResumeSpec {
    /// The stable topic the session belongs to
    pub scope: String,
    /// The session to restore: present with its transcript digest, or absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// The digest (`sha256:<64 lowercase hex>`) of the session's transcript,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_sha256: Option<String>,
    /// The job that captured the session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_job_id: Option<String>,
    /// That job's lease epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_lease_epoch: Option<u64>,
}

impl NativeResumeSpec {
    fn validate(&self) -> Result<(), Error> {
        let scope_char = |c: char| c.is_ascii_alphanumeric() || "._:/-".contains(c);
        if self.scope.is_empty() || self.scope.len() > 128 || !self.scope.chars().all(scope_char) {
            return Err(Error::Grant("agent native_resume scope"));
        }
        let name_char = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
        match (&self.session_id, &self.content_sha256) {
            (None, None) => {
                if self.source_job_id.is_some() || self.source_lease_epoch.is_some() {
                    return Err(Error::Grant("agent native_resume source"));
                }
                Ok(())
            }
            (Some(session), Some(digest)) => {
                if session.is_empty()
                    || session.len() > 128
                    || !session.starts_with(|c: char| c.is_ascii_alphanumeric())
                    || !session.chars().all(name_char)
                    || session.contains("..")
                {
                    return Err(Error::Grant("agent native_resume session_id"));
                }
                check_digest_syntax(digest)
                    .map_err(|_| Error::Grant("agent native_resume content_sha256"))?;
                if self
                    .source_job_id
                    .as_deref()
                    .is_some_and(|job| !is_job_id(job))
                {
                    return Err(Error::Grant("agent native_resume source_job_id"));
                }
                Ok(())
            }
            _ => Err(Error::Grant(
                "agent native_resume session_id/content_sha256",
            )),
        }
    }
}

/// The largest context pack a grant carries (Go `spawn-node`'s bound on a
pub const CONTEXT_PACK_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// The engines that run without an operator: an unattended oneshot job on a
pub const UNATTENDED_ENGINES: [&str; 3] = ["claude", "codex", "agy"];

/// An agent's L0 charge (tmpfs, MiB) in a grant's `cost`.
pub const TMPFS_MB: &str = "tmpfs_mb";
/// An agent's L1 charge (data disk, MiB) in a grant's `cost`.
pub const SCRATCH_MB: &str = "scratch_mb";

/// `^[a-z0-9][a-z0-9_-]{0,31}$` (Go `proto.ValidEngine`).
pub fn is_engine(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 32
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}

/// `^[a-z0-9][a-z0-9_-]{0,63}$` for optional per-node `execution_profile`.
pub fn is_execution_profile(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 64
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}

impl AgentInputs {
    /// The checks the Go node makes (`ParseAgentGrantInputs`), and one it
    pub fn validate(&self) -> Result<(), Error> {
        if self.structured_driver
            && (self.session_id.as_deref().is_none_or(|id| {
                id.trim().is_empty() || id.len() > 256 || id.chars().any(char::is_control)
            }) || !matches!(
                (self.engine.as_str(), self.driver_kind.as_deref()),
                ("claude", Some("claude_stream"))
                    | ("codex", Some("codex_appserver"))
                    | ("agy", Some("acp"))
            ))
        {
            return Err(Error::Grant("structured agent inputs"));
        }
        if !is_engine(&self.engine) {
            return Err(Error::Grant("agent engine"));
        }
        if let Some(profile) = self.execution_profile.as_deref()
            && !is_execution_profile(profile)
        {
            return Err(Error::Grant("agent execution_profile"));
        }
        if let Some(terminal) = self.terminal.as_deref() {
            super::agent_events::validate_node_local_terminal(terminal)
                .map_err(|_| Error::Grant("agent terminal"))?;
        }
        if let Some(workspace) = &self.workspace {
            workspace.validate()?;
            if self
                .working_dir
                .as_deref()
                .is_some_and(|dir| !dir.is_empty())
            {
                return Err(Error::Grant("agent workspace and working_dir"));
            }
        }
        if let Some(digest) = self.context_digest.as_deref() {
            check_digest_syntax(digest).map_err(|_| Error::Grant("agent context_digest"))?;
            if self.workspace.is_none() {
                return Err(Error::Grant("agent context_digest without workspace"));
            }
        }
        if let Some(native) = &self.native_resume {
            if self.prompt_mode != Some(PromptMode::Oneshot)
                || self.resume_native_session_id.is_some()
                || self.workspace.is_none()
            {
                return Err(Error::Grant("agent native_resume"));
            }
            native.validate()?;
        }
        let resumes = self.prompt_mode == Some(PromptMode::Resume);
        match (resumes, self.resume_native_session_id.as_deref()) {
            (true, Some(id)) if !id.is_empty() => Ok(()),
            (false, None) => Ok(()),
            _ => Err(Error::Grant("agent resume_native_session_id")),
        }
    }
}

fn names_database(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    upper.contains("DATABASE_URL") || upper == "PGPASSWORD" || upper == "PGPASSFILE"
}

/// The immutable inputs of a gate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateInputs {
    /// Repository slug.
    pub repo: String,
    /// Base commit.
    pub base: String,
    /// Candidate commit.
    pub candidate: String,
    /// Controller commit.
    pub controller: String,
    /// Scenarios tree digest.
    pub scenarios_sha256: String,
    /// Selected scenario name.
    pub scenario: Option<String>,
}

/// What an artifact is to the job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactRole {
    /// Delta pack over baseline.
    DeltaBundle,
    /// Full baseline pack.
    BaselineBundle,
    /// Controller pack.
    ControllerPack,
    /// An agent's context pack (`context_pack`): its contract, bundle,
    ContextPack,
}

/// One artifact to fetch: a gateway path (`/node/v1/…`, with the envelope)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactUrl {
    /// Purpose of the artifact.
    pub role: ArtifactRole,
    /// Content digest (`sha256:<64 hex>` or `blake3:<64 hex>`).
    pub digest: String,
    /// Byte length.
    pub size: u64,
    /// Gateway-relative path or HTTPS URL.
    pub url: String,
}

impl ArtifactUrl {
    /// True when the URL is fetched from the gateway with the envelope.
    pub fn is_gateway_path(&self) -> bool {
        self.url.starts_with('/')
    }
}

/// A grant's JSON. Fields after `expires_ms` are absent from a minimal
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "GrantWire")]
pub struct Grant {
    /// Protocol version.
    pub v: u64,
    /// Job identifier.
    pub job_id: String,
    /// Monotonic lease epoch.
    pub lease_epoch: u64,
    /// Assigned node identifier (64 lowercase hex).
    pub node_id: String,
    /// Job kind.
    pub kind: JobKind,
    /// Expiration timestamp (Unix ms).
    pub expires_ms: u64,
    /// Retry attempt counter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u64>,
    /// Capacity cost per pool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<OrderedMap<u64>>,
    /// Hard wall timeout in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_s: Option<u64>,
    /// The job's inputs, of the shape its `kind` fixes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inputs: Option<GrantInputs>,
    /// Extra environment variables.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<OrderedMap<String>>,
    /// Required node holds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires: Option<Holds>,
    /// Artifacts to fetch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_urls: Option<Vec<ArtifactUrl>>,
}

#[derive(Deserialize)]
struct GrantWire {
    v: u64,
    job_id: String,
    lease_epoch: u64,
    node_id: String,
    kind: JobKind,
    expires_ms: u64,
    #[serde(default)]
    attempt: Option<u64>,
    #[serde(default)]
    cost: Option<OrderedMap<u64>>,
    #[serde(default)]
    timeout_s: Option<u64>,
    #[serde(default)]
    inputs: Option<serde_json::Value>,
    #[serde(default)]
    env: Option<OrderedMap<String>>,
    #[serde(default)]
    requires: Option<Holds>,
    #[serde(default)]
    artifact_urls: Option<Vec<ArtifactUrl>>,
}

impl TryFrom<GrantWire> for Grant {
    type Error = serde_json::Error;

    fn try_from(wire: GrantWire) -> Result<Self, Self::Error> {
        let inputs = match wire.inputs {
            None => None,
            Some(value) => match GrantInputs::of_kind(wire.kind, value.clone()) {
                Ok(inputs) => Some(inputs),
                Err(error) => Some(match wire.kind {
                    JobKind::Agent => GrantInputs::Gate(
                        serde_json::from_value::<GateInputs>(value).map_err(|_| error)?,
                    ),
                    JobKind::Gate | JobKind::Build | JobKind::DeBatch => GrantInputs::Agent(
                        serde_json::from_value::<AgentInputs>(value).map_err(|_| error)?,
                    ),
                }),
            },
        };
        Ok(Self {
            v: wire.v,
            job_id: wire.job_id,
            lease_epoch: wire.lease_epoch,
            node_id: wire.node_id,
            kind: wire.kind,
            expires_ms: wire.expires_ms,
            attempt: wire.attempt,
            cost: wire.cost,
            timeout_s: wire.timeout_s,
            inputs,
            env: wire.env,
            requires: wire.requires,
            artifact_urls: wire.artifact_urls,
        })
    }
}

impl Grant {
    /// The checks that do not depend on who reads the grant.
    pub fn validate(&self) -> Result<(), Error> {
        if self.v != VERSION {
            return Err(Error::Grant("v"));
        }
        if !is_job_id(&self.job_id) {
            return Err(Error::Grant("job_id"));
        }
        if !is_lower_hex(&self.node_id, 64) {
            return Err(Error::Grant("node_id"));
        }
        if let Some(name) = self
            .env
            .iter()
            .flat_map(OrderedMap::keys)
            .find(|name| NODE_OWNED_ENV.contains(name))
        {
            return Err(Error::ForbiddenEnv(name.to_string()));
        }
        match (self.kind, &self.inputs) {
            (JobKind::Agent, Some(GrantInputs::Agent(inputs))) => {
                inputs.validate()?;
                if inputs.workspace.is_some() {
                    self.check_runtime2_charge(inputs)?;
                }
                if let Some(name) = self
                    .env
                    .iter()
                    .flat_map(OrderedMap::keys)
                    .find(|name| names_database(name) || !AGENT_GRANT_ENV.contains(name))
                {
                    return Err(Error::AgentEnv(name.to_string()));
                }
            }
            (JobKind::Agent, _) => return Err(Error::Grant("agent inputs")),
            (_, Some(GrantInputs::Agent(_))) => return Err(Error::Grant("inputs")),
            (
                JobKind::Gate | JobKind::Build | JobKind::DeBatch,
                Some(GrantInputs::Gate(_)) | None,
            ) => {}
        }
        for artifact in self.artifact_urls.iter().flatten() {
            check_digest_syntax(&artifact.digest).map_err(|_| Error::Grant("artifact digest"))?;
            let url_ok = if artifact.is_gateway_path() {
                check_target(&artifact.url).is_ok()
            } else {
                artifact.url.starts_with("https://")
            };
            if !url_ok {
                return Err(Error::Grant("artifact url"));
            }
        }
        self.check_context_pack()
    }

    fn check_context_pack(&self) -> Result<(), Error> {
        if self.artifact_urls.iter().flatten().any(|artifact| {
            artifact.role == ArtifactRole::ContextPack
                && !(1..=CONTEXT_PACK_MAX_BYTES).contains(&artifact.size)
        }) {
            return Err(Error::Grant("context_pack size"));
        }
        let named = match (self.kind, &self.inputs) {
            (JobKind::Agent, Some(GrantInputs::Agent(inputs))) => inputs.context_digest.as_deref(),
            _ => None,
        };
        let mut packs = self
            .artifact_urls
            .iter()
            .flatten()
            .filter(|artifact| artifact.role == ArtifactRole::ContextPack);
        match (named, packs.next(), packs.next()) {
            (None, None, _) => Ok(()),
            (Some(digest), Some(pack), None) if pack.digest == digest => Ok(()),
            _ => Err(Error::Grant("context_pack")),
        }
    }

    fn check_runtime2_charge(&self, inputs: &AgentInputs) -> Result<(), Error> {
        let charge = |key: &str| {
            self.cost
                .as_ref()
                .and_then(|cost| cost.get(key))
                .is_some_and(|mb| *mb > 0)
        };
        let (l0, l1) = (charge(TMPFS_MB), charge(SCRATCH_MB));
        if l0 && l1 {
            return Err(Error::Grant("agent tier"));
        }
        let charged = l0 || l1;
        if inputs.prompt_mode == Some(PromptMode::Oneshot)
            && (!charged || !UNATTENDED_ENGINES.contains(&inputs.engine.as_str()))
        {
            return Err(Error::Grant("agent unattended"));
        }
        Ok(())
    }

    /// The exact bytes the gateway signs.
    pub fn to_bytes(&self) -> Vec<u8> {
        json::to_vec(self)
    }
}
