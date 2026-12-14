//! `JobKind::Agent` on spawn-node v1 (AR-5B stage 1; the contract is
//! `docs/ar-5b-remote-agent-contract.md`).
//!
//! Three pure pieces, so the gateway, the integrator and their tests share
//! one copy:
//!
//! - **Who may run it** ([`eligible`]): a node that advertises agent
//!   support (`versions["spawn-hc"]`, which only `spawn-node@94e5bc16` and
//!   later write, so an older node that would refuse `kind: "agent"` is
//!   never granted one) at agent runtime 2 (`versions["agent-runtime"]`,
//!   AR-5C: it reads `inputs.workspace` and returns a bundle), a pool for
//!   the engine (`agent_<engine>`), and, for an unattended run, the jail
//!   ([`Isolation`]). A job that carries a task's context pack needs
//!   `versions["context-pack"]` as well ([`eligible_for_context`]), so a
//!   node older than Phase 2A runs only the jobs that carry none. A node
//!   without the jail, such as a Mac, runs only attended
//!   sessions its own operator watches (owner decision 5A). The ledger's
//!   `spawn_node_place` makes the same choice; `remote_agent.rs` holds the
//!   two to one table.
//! - **The grant** ([`agent_grant`]): an `agent` grant's exact fields,
//!   validated as the Go node checks them, within 32 KiB, its own bytes
//!   read back as a node reads them ([`read_grant`]).
//! - **What a session cost** ([`model_usage`]): an `agent.observed` entry
//!   of event kind [`MODEL_USAGE`] read as the [`EventKind::ModelUsage`]
//!   the cost step folds.

use serde::Deserialize;

use crate::event::EventKind;

use super::agent_events::NodeAgentEventsPush;
use super::grant::{AgentInputs, Grant, GrantInputs, JobKind};
use super::json::{self, OrderedMap};
use super::spec::NodeSpec;
use super::{Error, Limit, VERSION};

/// The gates' capacity pool, which the Go node zeroes when it has no
/// namespace sandbox (a non-Linux host on its default launcher). An agent
/// job's isolation does not read it: an operator may stop gates and keep
/// agents running.
pub const SANDBOX_POOL: &str = "gate_sandbox";

/// The label an operator gives a node whose sandbox is the namespace one
/// (`"sandbox": "namespace"` in its config, never `direct-unsafe`).
pub const SANDBOX_LABEL: &str = "sandbox:namespace";

/// The `versions` key a node writes once its `spawn-hc` probe passed.
pub const HERDR_VERSION: &str = "spawn-hc";

/// The `versions` key naming the agent runtime a node runs; agent jobs go
/// only to [`AGENT_RUNTIME_VERSION`].
pub const AGENT_RUNTIME: &str = "agent-runtime";

/// The agent runtime this side grants to (AR-5C: `inputs.workspace`, the
/// jail, the returned bundle).
pub const AGENT_RUNTIME_VERSION: &str = "2";

/// The `versions` key a node writes once it unpacks a task's context pack
/// into the workspace it runs an agent in (Phase 2A): a job carrying one
/// goes only to [`CONTEXT_PACK_VERSION`].
pub const CONTEXT_PACK: &str = "context-pack";

/// The context pack this side grants to: the archive of
/// `.spawn/context/`, unpacked under the agent's workspace.
pub const CONTEXT_PACK_VERSION: &str = "1";

/// The `versions` key a Linux node writes once its jail probe passed (a
/// tmpfs write works, `/` is read-only, `node.key` is unreadable):
/// `"bwrap <version>"`.
pub const AGENT_JAIL: &str = "agent-jail";

/// The `agent.observed` event kind that carries one model call's usage.
pub const MODEL_USAGE: &str = "model_usage";

/// The capacity pool of `engine` (`agent_claude`), which every agent grant
/// for it costs one slot of.
pub fn engine_pool(engine: &str) -> String {
    format!("agent_{engine}")
}

/// Who watches an agent session (owner decision 5A): the job's
/// `attended_on`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Attendance<'a> {
    /// Nobody: the session runs on its own, so it needs the jail.
    Unattended,
    /// The operator of `node` watches and controls it (a Mac, or a node
    /// being tried): it runs on that node only.
    Attended {
        /// The node's name (`spec.name`).
        node: &'a str,
    },
}

/// How a node isolates what it runs, read from its spec.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Isolation {
    /// The jail: a Linux namespace (`bwrap`) sandbox whose probe passed
    /// ([`AGENT_JAIL`] in its versions), on a node its operator labelled
    /// [`SANDBOX_LABEL`] (it is not `direct-unsafe`).
    Namespace,
    /// No sandbox this side can rely on.
    Unisolated,
}

impl Isolation {
    /// What `spec` says.
    pub fn of(spec: &NodeSpec) -> Self {
        let jail = version(spec, AGENT_JAIL).is_some_and(|version| !version.is_empty());
        if jail && spec.labels.iter().any(|label| label == SANDBOX_LABEL) {
            Self::Namespace
        } else {
            Self::Unisolated
        }
    }
}

/// The version `spec` reports for `key`, if any.
fn version<'a>(spec: &'a NodeSpec, key: &str) -> Option<&'a str> {
    spec.versions
        .as_ref()
        .and_then(|versions| versions.get(key))
        .map(String::as_str)
}

/// Why a node may not run an agent job.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Ineligible {
    /// The node advertises no `spawn-hc`: it is older than
    /// `spawn-node@94e5bc16` (and would refuse the kind) or its probe failed.
    #[error("the node runs no agent (no {HERDR_VERSION} in its versions)")]
    NoAgentSupport,
    /// The node runs another agent runtime than [`AGENT_RUNTIME_VERSION`]
    /// (an older node reads no `inputs.workspace` and returns no work).
    #[error("the node runs no agent runtime {AGENT_RUNTIME_VERSION}")]
    OldRuntime,
    /// The job carries a context pack and the node unpacks none: it is
    /// older than Phase 2A, so a contracted task's records would never
    /// reach the workspace its agent reads.
    #[error(
        "the node runs no context pack support (versions[{CONTEXT_PACK}] != {CONTEXT_PACK_VERSION})"
    )]
    NoContextPack,
    /// The engine's pool is absent or empty on the node.
    #[error("the node has no free pool for engine {0}")]
    NoEngine(String),
    /// An unattended session on a node without the namespace sandbox.
    #[error("an unattended agent needs the jail; this node runs attended ones only")]
    Unisolated,
    /// An attended session another node's operator watches.
    #[error("the session is attended on {0}, not this node")]
    AttendedElsewhere(String),
}

/// Whether the node `spec` describes unpacks a context pack
/// ([`CONTEXT_PACK_VERSION`]).
pub fn supports_context_pack(spec: &NodeSpec) -> bool {
    version(spec, CONTEXT_PACK) == Some(CONTEXT_PACK_VERSION)
}

/// Whether the node `spec` describes may run `engine` with `attendance`
/// for a job that carries no context pack
/// ([`eligible_for_context`] with none).
pub fn eligible(
    spec: &NodeSpec,
    engine: &str,
    attendance: Attendance<'_>,
) -> Result<(), Ineligible> {
    eligible_for_context(spec, engine, attendance, false)
}

/// Whether the node `spec` describes may run `engine` with `attendance`,
/// where `has_context_pack` says the job carries a task's context pack
/// (`inputs.context_digest`): such a job goes only to a node that unpacks
/// one ([`supports_context_pack`]), so a pre-Phase-2A node at agent
/// runtime 2 still runs every job that carries none. The ledger's
/// `spawn_node_place` decides the same.
pub fn eligible_for_context(
    spec: &NodeSpec,
    engine: &str,
    attendance: Attendance<'_>,
    has_context_pack: bool,
) -> Result<(), Ineligible> {
    if version(spec, HERDR_VERSION).is_none_or(str::is_empty) {
        return Err(Ineligible::NoAgentSupport);
    }
    if version(spec, AGENT_RUNTIME) != Some(AGENT_RUNTIME_VERSION) {
        return Err(Ineligible::OldRuntime);
    }
    if has_context_pack && !supports_context_pack(spec) {
        return Err(Ineligible::NoContextPack);
    }
    let slots = spec
        .capacities_total
        .get(&engine_pool(engine))
        .copied()
        .unwrap_or(0);
    if slots == 0 {
        return Err(Ineligible::NoEngine(engine.to_string()));
    }
    match attendance {
        Attendance::Unattended => match Isolation::of(spec) {
            Isolation::Namespace => Ok(()),
            Isolation::Unisolated => Err(Ineligible::Unisolated),
        },
        Attendance::Attended { node } if node == spec.name => Ok(()),
        Attendance::Attended { node } => Err(Ineligible::AttendedElsewhere(node.to_string())),
    }
}

/// The lease an agent grant is for, as the ledger gave it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentLease<'a> {
    /// Job identifier.
    pub job_id: &'a str,
    /// Lease epoch.
    pub lease_epoch: u64,
    /// Attempt counter.
    pub attempt: u64,
    /// The node it is for (64 lowercase hex).
    pub node_id: &'a str,
    /// When the grant lapses (Unix ms).
    pub expires_ms: u64,
}

/// An agent grant for `lease`: `inputs`, `env` (only names of
/// [`super::grant::AGENT_GRANT_ENV`]), a wall clock of `timeout_s`, and one
/// slot of the engine's pool. Refused unless its own bytes read back
/// ([`read_grant`]) as this very grant: strict JSON with every integer
/// below 2^53 (a `timeout_s`, `turn_timeout_s`, epoch or deadline past it
/// is refused here, never sent to a node that refuses it), the checks the
/// Go node makes, within 32 KiB.
pub fn agent_grant(
    lease: AgentLease<'_>,
    inputs: AgentInputs,
    env: OrderedMap<String>,
    timeout_s: u64,
) -> Result<Grant, Error> {
    let cost: OrderedMap<u64> = [(engine_pool(&inputs.engine), 1)].into_iter().collect();
    let grant = Grant {
        v: VERSION,
        job_id: lease.job_id.to_string(),
        lease_epoch: lease.lease_epoch,
        node_id: lease.node_id.to_string(),
        kind: JobKind::Agent,
        expires_ms: lease.expires_ms,
        attempt: Some(lease.attempt),
        cost: Some(cost),
        timeout_s: Some(timeout_s),
        inputs: Some(GrantInputs::Agent(inputs)),
        env: (!env.is_empty()).then_some(env),
        requires: None,
        artifact_urls: None,
    };
    if read_grant(&grant.to_bytes())? != grant {
        return Err(Error::Grant("agent grant read back"));
    }
    Ok(grant)
}

/// The metadata of a [`MODEL_USAGE`] entry: the members `spawn_cost_record`
/// reads from a `model.usage` event.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Usage {
    message_id: String,
    model: String,
    input_tokens: u64,
    output_tokens: u64,
    cache_write_tokens: u64,
    cache_read_tokens: u64,
}

/// The [`EventKind::ModelUsage`] an `agent.observed` entry of event kind
/// [`MODEL_USAGE`] stands for, at its `observed_at_ms`; None for any other
/// entry. A usage entry without its time, a message id or a model, or
/// with metadata of another shape, is refused, as is a message id or a
/// model past [`super::agent_events::MAX_EVENT_KEY_BYTES`] or holding a
/// control character (bounded as an entry's key: the ledger keeps the
/// message id, prefixed with its job, in a B-tree key).
pub fn model_usage(kind: &EventKind) -> Result<Option<EventKind>, Error> {
    let EventKind::AgentObserved {
        event_kind,
        observed_at_ms,
        metadata,
        ..
    } = kind
    else {
        return Ok(None);
    };
    if event_kind != MODEL_USAGE {
        return Ok(None);
    }
    let usage: Usage =
        serde_json::from_value(metadata.clone()).map_err(|_| Error::Body("model_usage"))?;
    let at_ms = observed_at_ms.ok_or(Error::Body("model_usage observed_at_ms"))?;
    if !super::agent_events::valid_bounded_key(&usage.message_id)
        || !super::agent_events::valid_bounded_key(&usage.model)
    {
        return Err(Error::Body("model_usage"));
    }
    Ok(Some(EventKind::ModelUsage {
        message_id: usage.message_id,
        model: usage.model,
        at_ms,
        input_tokens: usage.input_tokens,
        output_tokens: usage.output_tokens,
        cache_write_tokens: usage.cache_write_tokens,
        cache_read_tokens: usage.cache_read_tokens,
    }))
}

/// Every model call a pushed batch records ([`model_usage`]), in order.
pub fn usage_of(push: &NodeAgentEventsPush) -> Result<Vec<EventKind>, Error> {
    let mut usage = Vec::new();
    for entry in &push.events {
        usage.extend(model_usage(&entry.kind)?);
    }
    Ok(usage)
}

/// A grant's bytes read back, as a node that knows every [`JobKind`] does:
/// strict JSON, then [`Grant::validate`]. A kind this side does not know
/// (`gate_shadow`, which only the ledger names, or any newer one) is
/// refused here, as an older Go node refuses `agent`.
pub fn read_grant(bytes: &[u8]) -> Result<Grant, Error> {
    if bytes.len() > Limit::Grant.bytes() {
        return Err(Error::TooLarge {
            limit: Limit::Grant,
            size: bytes.len(),
        });
    }
    let grant: Grant = json::parse(bytes)?;
    grant.validate()?;
    Ok(grant)
}
