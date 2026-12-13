//! Pure data model for job grants (`spawn-node-grant-v1`).
//!
//! Cryptographic signing and opening (`SignedGrant` / `open_grant`) remain
//! in `spawn-node-proto` so `spawn-core` stays free of `ring` and `base64`.

use serde::{Deserialize, Serialize};

use super::codec::{is_lower_hex, sha256_hex};
use super::json::{self, OrderedMap};
use super::spec::Holds;
use super::target::{check_target, is_job_id};
use super::{Error, VERSION};

/// The first line of the grant signing input.
pub const GRANT_PREFIX: &str = "spawn-node-grant-v1";

/// Variables a grant's `env` may not name: the node sets them itself, and
/// it never receives a database URL.
pub const NODE_OWNED_ENV: [&str; 8] = [
    "PATH",
    "HOME",
    "TMPDIR",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "SPAWN_TEST_DATABASE_URL",
    "SPAWN_GATE_PG_IMAGE",
    "SPAWN_GATE_PG_BIN",
];

/// The signed bytes of a grant.
pub fn grant_signing_input(grant: &[u8]) -> Vec<u8> {
    format!("{GRANT_PREFIX}\n{}\n", sha256_hex(grant)).into_bytes()
}

/// Validates `sha256:<64 lowercase hex>` digest syntax without requiring
/// `spawn-cas` inside `spawn-core`.
fn check_digest_syntax(text: &str) -> Result<(), Error> {
    let hex = text.strip_prefix("sha256:").ok_or(Error::Digest)?;
    if !is_lower_hex(hex, 64) {
        return Err(Error::Digest);
    }
    Ok(())
}

/// Variables a `JobKind::Agent` grant's `env` may name, and no others
/// (Go `spawn-node` `proto.AllowedAgentGrantEnv` at `94e5bc16`). A name
/// outside this list makes the node refuse the grant.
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
/// constants. A node older than `spawn-node@94e5bc16` refuses a grant
/// whose kind it does not know (`grant: kind "agent"`) and never takes the
/// lease, so the control plane grants `agent` only to a node that
/// advertises agent support (`node_proto::agent::eligible`).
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
    /// ([`AgentInputs`]).
    Agent,
}

/// A grant's `inputs`: a gate's commits, or an agent's session. Which one a
/// grant carries is fixed by its [`JobKind`]: written untagged, and read by
/// the kind beside it ([`GrantInputs::of_kind`]), never by trying one
/// shape and then the other (an agent's inputs that also name a gate's
/// members are still an agent's).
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
    /// [`JobKind::Agent`], a gate's for any other kind.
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
/// D3): the node clones `base` from its mirror of `repo` (`git clone
/// --shared`) into the job's own tmpfs, and returns its commits on it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentWorkspace {
    /// Repository slug, as a gate's `inputs.repo` names it.
    pub repo: String,
    /// The commit to start from (40 lowercase hex).
    pub base: String,
}

impl AgentWorkspace {
    /// A slug `^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$` with no `..` (as Go's
    /// `workspaceRepoRE` and its `..` check) and a full commit id.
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
/// field; agent runtime 2, AR-5C). Every field but `engine` is written only
/// when set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentInputs {
    /// Engine name, `^[a-z0-9][a-z0-9_-]{0,31}$` (`claude`, `codex`, ...).
    pub engine: String,
    /// Node-local terminal name; the node picks one from the job id when
    /// absent. The control plane sends the job id: the ledger ties the
    /// terminal's events to the job's execution by it.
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
    /// `resume`, absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_native_session_id: Option<String>,
    /// Model the engine is started with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Per-turn timeout in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_timeout_s: Option<u64>,
    /// `spawn-hc` session the terminal joins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub herdr_session: Option<String>,
    /// The digest (`sha256:<64 lowercase hex>`) of the job's context pack
    /// (Go `AgentGrantInputs.ContextDigest`, Track 2B): the one
    /// [`ArtifactRole::ContextPack`] artifact of the grant, a plain ustar
    /// archive the node unpacks under the workspace's `.spawn/context/`
    /// before the session starts. Absent when the job carries no context,
    /// and then the grant carries no pack ([`Grant::validate`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_digest: Option<String>,
    /// An unattended session's native-session capture/restore (spawn-node
    /// `NativeResumeSpec`, the node capability
    /// [`NATIVE_RESUME_CLAUDE`]): only a `oneshot` job with a workspace and
    /// no `resume_native_session_id` carries one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_resume: Option<Box<NativeResumeSpec>>,
}

/// The node capability (`spec.versions`) an unattended native-session job
/// needs, and the version of it this control plane speaks.
pub const NATIVE_RESUME_CLAUDE: &str = "native-resume-claude";
/// The version of [`NATIVE_RESUME_CLAUDE`] this control plane speaks.
pub const NATIVE_RESUME_VERSION: &str = "1";

/// An unattended session's native-session capture/restore (Go
/// `proto.NativeResumeSpec`): `scope` alone starts a fresh session and asks
/// the node to hand back a session candidate on a clean exit; a session id
/// with its transcript digest and the job that captured it restores the
/// node's own cached session, and the node refuses any mismatch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeResumeSpec {
    /// The stable topic the session belongs to
    /// (`^[A-Za-z0-9._:/-]{1,128}$`).
    pub scope: String,
    /// The session to restore: present with its transcript digest, or absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// The digest (`sha256:<64 lowercase hex>`) of the session's transcript,
    /// which the node's cache is keyed by.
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
    /// The checks the node makes (Go `NativeResumeSpec.Validate`).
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
/// `context_pack` artifact): 64 MiB.
pub const CONTEXT_PACK_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// The engines that run without an operator: an unattended oneshot job on a
/// jailed node. A model is configuration (a model-relay route on the
/// engine), never an engine id.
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

impl AgentInputs {
    /// The checks the Go node makes (`ParseAgentGrantInputs`), and one it
    /// leaves to the engine: a resumed session names its native session (a
    /// non-empty one), and any other session names none, not even an empty
    /// one (the member is absent).
    pub fn validate(&self) -> Result<(), Error> {
        if !is_engine(&self.engine) {
            return Err(Error::Grant("agent engine"));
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
            // Go `ParseAgentGrantInputs`: the pack is unpacked under the
            // workspace's `.spawn/context/`; without one there is nowhere.
            if self.workspace.is_none() {
                return Err(Error::Grant("agent context_digest without workspace"));
            }
        }
        if let Some(native) = &self.native_resume {
            // Go `ParseAgentGrantInputs`: `native_resume` needs a seeded
            // workspace and a `oneshot` session of its own.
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

/// True when `name` is a database credential the node must never receive
/// (Go `CheckGrantEnvForKind`): any `*DATABASE_URL*`, `PGPASSWORD`,
/// `PGPASSFILE`, in any case.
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
    /// sealed records and portable memory, the one artifact whose digest
    /// the agent's inputs name as `context_digest`.
    ContextPack,
}

/// One artifact to fetch: a gateway path (`/node/v1/…`, with the envelope)
/// or an absolute `https://` URL (without it); believed only if the bytes
/// hash to `digest`.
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
/// grant and are not written when `None`. Read through the private
/// `GrantWire` representation, so its `inputs` are read by its `kind`.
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

/// A [`Grant`] as read, its `inputs` still JSON: [`Grant`]'s fields, with
/// the same defaults.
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
        // Read by the kind. Inputs that are not that kind's but read as the
        // other kind's are kept so (that grant [`Grant::validate`] refuses:
        // `agent inputs` or `inputs`); inputs that are neither (a
        // `prompt_mode` no agent has, say) are the kind's own error.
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

    /// A context pack and the digest an agent's inputs name come together
    /// (Go `spawn-node` Track 2B): an agent grant whose inputs name a
    /// `context_digest` carries exactly one [`ArtifactRole::ContextPack`]
    /// artifact, of that digest and of 1 to [`CONTEXT_PACK_MAX_BYTES`]
    /// bytes; a grant that carries one is an agent's whose inputs name it,
    /// and never carries two. A grant with neither is as it always was.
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

    /// Agent runtime 2 (a grant with a `workspace`) as Go's
    /// `startRuntime2` admits it: never both tiers charged; a `oneshot`
    /// session is unattended, so its engine is one of
    /// [`UNATTENDED_ENGINES`] and it charges exactly one tier.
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

#[cfg(test)]
mod tests {
    use super::*;

    const NODE: &str = "56475aa75463474c0285df5dbf2bcab73da651358839e9b77481b2eab107708c";

    fn digest(byte: char) -> String {
        format!("sha256:{}", byte.to_string().repeat(64))
    }

    fn artifact(role: ArtifactRole, digest: &str) -> ArtifactUrl {
        ArtifactUrl {
            role,
            digest: digest.to_string(),
            size: 512,
            url: format!("/node/v1/artifacts/{digest}"),
        }
    }

    /// An agent grant on a workspace (no prompt mode and no charge, so no
    /// tier rule applies) whose inputs name `context` and whose artifacts
    /// are `artifacts`.
    fn agent(context: Option<&str>, artifacts: Vec<ArtifactUrl>) -> Grant {
        Grant {
            v: VERSION,
            job_id: "agent-0123456789ab-k3x9q2ma".into(),
            lease_epoch: 1,
            node_id: NODE.into(),
            kind: JobKind::Agent,
            expires_ms: 1_000,
            attempt: Some(1),
            cost: None,
            timeout_s: Some(600),
            inputs: Some(GrantInputs::Agent(AgentInputs {
                engine: "claude".into(),
                terminal: None,
                workspace: Some(AgentWorkspace {
                    repo: "spawn".into(),
                    base: "a".repeat(40),
                }),
                working_dir: None,
                prompt_mode: None,
                initial_prompt: Some("Do the task.".into()),
                resume_native_session_id: None,
                model: None,
                turn_timeout_s: None,
                herdr_session: None,
                context_digest: context.map(str::to_string),
                native_resume: None,
            })),
            env: None,
            requires: None,
            artifact_urls: (!artifacts.is_empty()).then_some(artifacts),
        }
    }

    #[test]
    fn the_context_pack_role_and_digest_are_the_go_wire_names() {
        assert_eq!(
            serde_json::to_value(ArtifactRole::ContextPack).unwrap(),
            serde_json::json!("context_pack")
        );
        let pack = digest('c');
        let grant = agent(
            Some(pack.as_str()),
            vec![artifact(ArtifactRole::ContextPack, &pack)],
        );
        grant.validate().unwrap();
        let bytes = grant.to_bytes();
        let text = String::from_utf8(bytes.clone()).unwrap();
        assert!(
            text.contains(&format!(r#""context_digest":"{pack}""#)),
            "{text}"
        );
        assert!(text.contains(r#""role":"context_pack""#), "{text}");
        let parsed: Grant = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(parsed, grant);
        parsed.validate().unwrap();
    }

    #[test]
    fn a_grant_without_context_is_byte_for_byte_what_it_was() {
        let grant = agent(None, Vec::new());
        grant.validate().unwrap();
        let text = String::from_utf8(grant.to_bytes()).unwrap();
        assert!(!text.contains("context"), "{text}");
        // An old grant (no member at all) reads as one without context.
        let parsed: Grant = serde_json::from_str(&text).unwrap();
        let Some(GrantInputs::Agent(inputs)) = parsed.inputs else {
            panic!("an agent's inputs");
        };
        assert_eq!(inputs.context_digest, None);
    }

    #[test]
    fn a_context_digest_is_a_lowercase_sha256() {
        for bad in [
            "sha256:".to_string(),
            format!("sha256:{}", "C".repeat(64)),
            format!("blake3:{}", "c".repeat(64)),
            format!("sha256:{}", "c".repeat(63)),
            "c".repeat(64),
        ] {
            let grant = agent(
                Some(bad.as_str()),
                vec![artifact(ArtifactRole::ContextPack, &digest('c'))],
            );
            assert_eq!(
                grant.validate(),
                Err(Error::Grant("agent context_digest")),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_context_pack_and_its_digest_come_together_exactly_once() {
        let pack = digest('c');
        let other = digest('d');
        let baseline = artifact(ArtifactRole::BaselineBundle, &digest('b'));
        let refused = [
            // A digest named, no pack carried.
            agent(Some(pack.as_str()), Vec::new()),
            agent(Some(pack.as_str()), vec![baseline.clone()]),
            // A pack of another digest.
            agent(
                Some(pack.as_str()),
                vec![artifact(ArtifactRole::ContextPack, &other)],
            ),
            // Two packs, even of the named digest.
            agent(
                Some(pack.as_str()),
                vec![
                    artifact(ArtifactRole::ContextPack, &pack),
                    artifact(ArtifactRole::ContextPack, &pack),
                ],
            ),
            // A pack no digest names.
            agent(None, vec![artifact(ArtifactRole::ContextPack, &pack)]),
        ];
        for grant in refused {
            assert_eq!(
                grant.validate(),
                Err(Error::Grant("context_pack")),
                "{:?}",
                grant.artifact_urls
            );
        }
        // A pack of no bytes, or past 64 MiB, is refused; 64 MiB is taken.
        for (size, taken) in [
            (0, false),
            (CONTEXT_PACK_MAX_BYTES + 1, false),
            (CONTEXT_PACK_MAX_BYTES, true),
            (1, true),
        ] {
            let mut sized = artifact(ArtifactRole::ContextPack, &pack);
            sized.size = size;
            let result = agent(Some(pack.as_str()), vec![sized]).validate();
            if taken {
                result.unwrap();
            } else {
                assert_eq!(result, Err(Error::Grant("context_pack size")), "{size}");
            }
        }
        // Nowhere to unpack it: a context with no workspace is refused.
        let mut nowhere = agent(
            Some(pack.as_str()),
            vec![artifact(ArtifactRole::ContextPack, &pack)],
        );
        if let Some(GrantInputs::Agent(inputs)) = nowhere.inputs.as_mut() {
            inputs.workspace = None;
        }
        assert_eq!(
            nowhere.validate(),
            Err(Error::Grant("agent context_digest without workspace"))
        );
        // A gate never carries one.
        let mut gate = agent(None, vec![artifact(ArtifactRole::ContextPack, &pack)]);
        gate.kind = JobKind::Gate;
        gate.inputs = None;
        assert_eq!(gate.validate(), Err(Error::Grant("context_pack")));
        // Beside the other artifacts, in any order: taken.
        agent(
            Some(pack.as_str()),
            vec![artifact(ArtifactRole::ContextPack, &pack), baseline.clone()],
        )
        .validate()
        .unwrap();
        agent(
            Some(pack.as_str()),
            vec![baseline, artifact(ArtifactRole::ContextPack, &pack)],
        )
        .validate()
        .unwrap();
    }

    /// An unattended oneshot workspace grant carrying exactly one L0 tier
    /// charge, for the engine named `engine`.
    fn unattended_oneshot_grant(engine: &str) -> Grant {
        let mut grant = agent(None, Vec::new());
        if let Some(GrantInputs::Agent(inputs)) = grant.inputs.as_mut() {
            inputs.engine = engine.to_string();
            inputs.prompt_mode = Some(PromptMode::Oneshot);
        }
        grant.cost = Some(OrderedMap(vec![(TMPFS_MB.to_string(), 32_768u64)]));
        grant
    }

    #[test]
    fn every_unattended_engine_accepts_oneshot_with_one_tier() {
        for engine in UNATTENDED_ENGINES {
            unattended_oneshot_grant(engine)
                .validate()
                .unwrap_or_else(|error| panic!("{engine} must run unattended oneshot: {error:?}"));
        }
        // The const stays the exact closed set the node and the CLI share.
        assert_eq!(UNATTENDED_ENGINES, ["claude", "codex", "agy"]);
    }

    #[test]
    fn agy_oneshot_is_unattended_only_with_a_tier_charge() {
        let agy = unattended_oneshot_grant("agy");
        agy.validate().expect("agy oneshot with L0 is valid");
        // L1 is the same single-tier shape the SQL placer may spill to.
        let mut l1 = agy.clone();
        l1.cost = Some(OrderedMap(vec![(SCRATCH_MB.to_string(), 32_768u64)]));
        l1.validate().expect("agy oneshot with L1 is valid");
        // No tier charge at all fails the runtime-2 rule.
        let mut no_tier = agy.clone();
        no_tier.cost = None;
        assert_eq!(no_tier.validate(), Err(Error::Grant("agent unattended")));
        // Both tiers are never charged together.
        let mut both = agy;
        both.cost = Some(OrderedMap(vec![
            (TMPFS_MB.to_string(), 1u64),
            (SCRATCH_MB.to_string(), 1u64),
        ]));
        assert_eq!(both.validate(), Err(Error::Grant("agent tier")));
    }

    #[test]
    fn attended_only_and_unknown_engines_stay_out_of_unattended_oneshot() {
        for engine in ["gemini", "opencode", "frobnicate"] {
            assert_eq!(
                unattended_oneshot_grant(engine).validate(),
                Err(Error::Grant("agent unattended")),
                "{engine} must not run an unattended oneshot"
            );
        }
    }
}
