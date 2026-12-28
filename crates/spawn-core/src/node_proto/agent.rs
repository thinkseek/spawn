//! `JobKind::Agent` on spawn-node v1 (AR-5B stage 1; the contract is

use super::grant::Grant;
use super::json;
use super::spec::NodeSpec;
use super::{Error, Limit};

/// The gates' capacity pool, which the Go node zeroes when it has no
pub const SANDBOX_POOL: &str = "gate_sandbox";

/// The label an operator gives a node whose sandbox is the namespace one
pub const SANDBOX_LABEL: &str = "sandbox:namespace";

/// The `versions` key a node writes once its `spawn-hc` probe passed.
pub const HERDR_VERSION: &str = "spawn-hc";

/// The `versions` key naming the agent runtime a node runs; agent jobs go
pub const AGENT_RUNTIME: &str = "agent-runtime";

/// The agent runtime this side grants to (AR-5C: `inputs.workspace`, the
pub const AGENT_RUNTIME_VERSION: &str = "2";

/// The `versions` key a node writes once it unpacks a task's context pack
pub const CONTEXT_PACK: &str = "context-pack";

/// The context pack this side grants to: the archive of
pub const CONTEXT_PACK_VERSION: &str = "1";

/// The `versions` key a Linux node writes once its jail probe passed (a
pub const AGENT_JAIL: &str = "agent-jail";

/// The capacity pool of `engine` (`agent_claude`), which every agent grant
pub fn engine_pool(engine: &str) -> String {
    format!("agent_{engine}")
}

/// Who watches an agent session (owner decision 5A): the job's
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Attendance<'a> {
    /// Nobody: the session runs on its own, so it needs the jail.
    Unattended,
    /// The operator of `node` watches and controls it (a Mac, or a node
    Attended {
        /// The node's name (`spec.name`).
        node: &'a str,
    },
}

/// How a node isolates what it runs, read from its spec.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Isolation {
    /// The jail: a Linux namespace (`bwrap`) sandbox whose probe passed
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
    #[error("the node runs no agent (no {HERDR_VERSION} in its versions)")]
    NoAgentSupport,
    /// The node runs another agent runtime than [`AGENT_RUNTIME_VERSION`]
    #[error("the node runs no agent runtime {AGENT_RUNTIME_VERSION}")]
    OldRuntime,
    /// The job carries a context pack and the node unpacks none: it is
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
pub fn supports_context_pack(spec: &NodeSpec) -> bool {
    version(spec, CONTEXT_PACK) == Some(CONTEXT_PACK_VERSION)
}

/// Whether the node `spec` describes may run `engine` with `attendance`
pub fn eligible(
    spec: &NodeSpec,
    engine: &str,
    attendance: Attendance<'_>,
) -> Result<(), Ineligible> {
    eligible_for_context(spec, engine, attendance, false)
}

/// Whether the node `spec` describes may run `engine` with `attendance`,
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

/// A grant's bytes read back, as a node that knows every [`JobKind`] does.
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
