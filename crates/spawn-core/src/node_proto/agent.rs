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

#[cfg(test)]
mod tests {
    use super::super::grant::{GateInputs, PromptMode};
    use super::super::result::{AGENT_DRAINED, AgentHandoff, ResultMeta, RunOutcome};
    use super::super::spec::{Holds, Resources};
    use super::*;

    /// `proto.AgentEventsPush.Marshal()` of `spawn-node@94e5bc16`, verbatim.
    const GO_PUSH: &str = r#"{"v":1,"cell_id":"c0","terminal":"t7","fidelity":"session_enriched","latest_key":"k-2","events":[{"source_event_id":"n252:t7:k-1","kind":{"name":"agent.observed","detail":{"terminal_address":"t7","engine":"claude","native_session_id":"nat-1","fidelity":"session_enriched","origins":["herdr_pty","native_session"],"event_kind":"tool_started","summary":"Bash: cargo test","observed_at_ms":1764400000000,"metadata":{"tool_name":"Bash"}}}},{"source_event_id":"n252:t7:k-2","kind":{"name":"agent.observed","detail":{"terminal_address":"t7","engine":"claude","native_session_id":"nat-1","fidelity":"session_enriched","origins":["native_session"],"event_kind":"model_usage","observed_at_ms":1764400000000,"metadata":{"message_id":"msg_01","model":"claude-opus-5-5","input_tokens":1200,"output_tokens":340,"cache_write_tokens":5000,"cache_read_tokens":80000}}}}]}"#;

    /// `result.Meta.Marshal()` of `spawn-node@94e5bc16` for a drained agent
    /// session, verbatim.
    const GO_DRAINED: &str = r#"{"v":1,"job_id":"agent-0123456789ab-k3x9q2ma","lease_epoch":3,"exit_code":null,"signal":null,"timed_out":false,"self_fenced":false,"seconds":42,"verdict_raw":null,"stdout_bytes":0,"log_bytes":0,"log_sha256":"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855","wrapper_error":"agent_drained","agent_handoff":{"handoff_reason":"drain","terminal":"t7","engine":"claude","native_session_id":"nat-1","workspace_snapshot_digest":"sha256:ab0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcd","latest_key":"k-2"}}"#;

    /// The agent grant this side writes for [`lease`] and [`inputs`]: the
    /// bytes `spawn-node@94e5bc16`'s `VerifyGrant` accepts and its parent
    /// refuses (`grant: kind "agent"`), checked on N252 (PR body).
    const AGENT_GRANT: &str = r#"{"v":1,"job_id":"agent-0123456789ab-k3x9q2ma","lease_epoch":1,"node_id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","kind":"agent","expires_ms":1764400090000,"attempt":1,"cost":{"agent_claude":1},"timeout_s":3600,"inputs":{"engine":"claude","terminal":"t7","working_dir":"spawn","prompt_mode":"oneshot","initial_prompt":"Fix the failing test","model":"claude-opus-5-5","turn_timeout_s":900},"env":{"LANG":"C.UTF-8","SPAWN_TASK_ID":"42"}}"#;

    const NODE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn lease() -> AgentLease<'static> {
        AgentLease {
            job_id: "agent-0123456789ab-k3x9q2ma",
            lease_epoch: 1,
            attempt: 1,
            node_id: NODE,
            expires_ms: 1_764_400_090_000,
        }
    }

    fn inputs() -> AgentInputs {
        AgentInputs {
            engine: "claude".into(),
            terminal: Some("t7".into()),
            workspace: None,
            working_dir: Some("spawn".into()),
            prompt_mode: Some(PromptMode::Oneshot),
            initial_prompt: Some("Fix the failing test".into()),
            resume_native_session_id: None,
            model: Some("claude-opus-5-5".into()),
            turn_timeout_s: Some(900),
            herdr_session: None,
            context_digest: None,
            native_resume: None,
        }
    }

    fn env() -> OrderedMap<String> {
        [
            ("LANG", "C.UTF-8".to_string()),
            ("SPAWN_TASK_ID", "42".to_string()),
        ]
        .into_iter()
        .collect()
    }

    /// The versions of a node whose agent probes all passed: spawn-hc,
    /// agent runtime 2 and the jail.
    const PROBED: [(&str, &str); 3] = [
        (HERDR_VERSION, "0.4.1"),
        (AGENT_RUNTIME, AGENT_RUNTIME_VERSION),
        (AGENT_JAIL, "bwrap 0.9.0"),
    ];

    /// A node as spawn-node describes itself after its probes, reporting
    /// `versions` (none when empty).
    fn spec(
        name: &str,
        sandbox_slots: u64,
        labels: &[&str],
        versions: &[(&str, &str)],
    ) -> NodeSpec {
        NodeSpec {
            v: VERSION,
            name: name.into(),
            cell_id: "c0".into(),
            labels: labels.iter().map(ToString::to_string).collect(),
            resources_total: Resources {
                cores: 192,
                mem_mb: 1_048_576,
                disk_mb: 4_000_000,
            },
            capacities_total: [(SANDBOX_POOL, sandbox_slots), ("agent_claude", 2)]
                .into_iter()
                .collect(),
            tmpfs_budget_mb: 262_144,
            holds: Holds::default(),
            versions: (!versions.is_empty()).then(|| {
                versions
                    .iter()
                    .map(|(key, value)| (*key, (*value).to_string()))
                    .collect()
            }),
        }
    }

    #[test]
    fn the_agent_grant_is_byte_for_byte_the_one_the_go_node_verifies() {
        let grant = agent_grant(lease(), inputs(), env(), 3600).expect("a valid agent grant");
        assert_eq!(String::from_utf8(grant.to_bytes()).unwrap(), AGENT_GRANT);
        assert_eq!(read_grant(AGENT_GRANT.as_bytes()), Ok(grant));
    }

    #[test]
    fn an_unknown_job_kind_is_refused_as_an_older_node_refuses_agent() {
        for kind in ["\"gate_shadow\"", "\"quantum\"", "\"Agent\"", "null", "7"] {
            let bytes = AGENT_GRANT.replace(
                "\"agent\",\"expires_ms\"",
                &format!("{kind},\"expires_ms\""),
            );
            assert!(
                matches!(read_grant(bytes.as_bytes()), Err(Error::Shape(_))),
                "{kind}"
            );
        }
    }

    /// A grant's `inputs` are read by its `kind`, never by trying one shape
    /// and then the other: an agent's inputs that also name a gate's
    /// members are still an agent's (the extra members ignored, as any
    /// unknown member), and the fixture reads back to its very bytes.
    #[test]
    fn an_agents_inputs_are_read_as_an_agents_whatever_else_they_name() {
        let grant = read_grant(AGENT_GRANT.as_bytes()).expect("the fixture");
        assert_eq!(grant.to_bytes(), AGENT_GRANT.as_bytes(), "byte for byte");
        let gate_members = format!(
            r#""inputs":{{"repo":"spawn","base":"{a}","candidate":"{b}","controller":"{c}","scenarios_sha256":"{d}","#,
            a = "a".repeat(40),
            b = "b".repeat(40),
            c = "c".repeat(40),
            d = "d".repeat(64)
        );
        let mixed = AGENT_GRANT.replace(r#""inputs":{"#, &gate_members);
        assert_ne!(mixed, AGENT_GRANT);
        let read = read_grant(mixed.as_bytes()).expect("an agent's grant");
        assert!(
            matches!(&read.inputs, Some(GrantInputs::Agent(inputs)) if inputs.engine == "claude"),
            "{:?}",
            read.inputs
        );
        assert_eq!(read, grant, "the gate's members ignored");
    }

    #[test]
    fn kind_and_inputs_agree_or_the_grant_is_refused() {
        let mut gate = agent_grant(lease(), inputs(), env(), 3600).unwrap();
        gate.kind = JobKind::Gate;
        gate.env = None;
        assert_eq!(gate.validate(), Err(Error::Grant("inputs")));

        let mut no_inputs = agent_grant(lease(), inputs(), env(), 3600).unwrap();
        no_inputs.inputs = None;
        assert_eq!(no_inputs.validate(), Err(Error::Grant("agent inputs")));

        let mut gate_inputs = no_inputs.clone();
        gate_inputs.inputs = Some(GrantInputs::Gate(GateInputs {
            repo: "spawn".into(),
            base: "a".repeat(40),
            candidate: "b".repeat(40),
            controller: "c".repeat(40),
            scenarios_sha256: "d".repeat(64),
            scenario: None,
        }));
        assert_eq!(gate_inputs.validate(), Err(Error::Grant("agent inputs")));
        // Read back from the wire, gate-shaped inputs under `agent` stay refused.
        assert_eq!(
            read_grant(&gate_inputs.to_bytes()),
            Err(Error::Grant("agent inputs"))
        );
    }

    #[test]
    fn an_agent_grant_names_only_agent_env_and_never_a_database() {
        for name in [
            "SPAWN_TEST_DATABASE_URL",
            "DATABASE_URL",
            "spawn_database_url",
            "PGPASSWORD",
            "PGPASSFILE",
            "SPAWN_GATE_JOBS",
            "ANTHROPIC_API_KEY",
        ] {
            let env: OrderedMap<String> = [(name, "x".to_string())].into_iter().collect();
            assert!(
                matches!(
                    agent_grant(lease(), inputs(), env, 3600),
                    Err(Error::AgentEnv(_) | Error::ForbiddenEnv(_))
                ),
                "{name}"
            );
        }
        for name in ["HOME", "PATH"] {
            let env: OrderedMap<String> = [(name, "x".to_string())].into_iter().collect();
            assert_eq!(
                agent_grant(lease(), inputs(), env, 3600),
                Err(Error::ForbiddenEnv(name.to_string()))
            );
        }
    }

    #[test]
    fn agent_inputs_follow_the_go_node_rules() {
        let bad = |change: fn(&mut AgentInputs)| {
            let mut inputs = inputs();
            change(&mut inputs);
            agent_grant(lease(), inputs, env(), 3600)
        };
        assert_eq!(
            bad(|i| i.engine = "Claude".into()),
            Err(Error::Grant("agent engine"))
        );
        assert_eq!(
            bad(|i| i.engine = String::new()),
            Err(Error::Grant("agent engine"))
        );
        assert_eq!(
            bad(|i| i.engine = "a".repeat(33)),
            Err(Error::Grant("agent engine"))
        );
        assert_eq!(
            bad(|i| i.terminal = Some("n252/t7".into())),
            Err(Error::Grant("agent terminal"))
        );
        assert_eq!(
            bad(|i| i.prompt_mode = Some(PromptMode::Resume)),
            Err(Error::Grant("agent resume_native_session_id"))
        );
        assert_eq!(
            bad(|i| i.resume_native_session_id = Some("nat-1".into())),
            Err(Error::Grant("agent resume_native_session_id"))
        );
        // Outside `resume` the member is absent, not even empty.
        for mode in [
            None,
            Some(PromptMode::Oneshot),
            Some(PromptMode::Interactive),
        ] {
            let mut empty = inputs();
            empty.prompt_mode = mode;
            empty.resume_native_session_id = Some(String::new());
            assert_eq!(
                agent_grant(lease(), empty, env(), 3600),
                Err(Error::Grant("agent resume_native_session_id")),
                "{mode:?}"
            );
        }
        assert_eq!(
            bad(|i| {
                i.prompt_mode = Some(PromptMode::Resume);
                i.resume_native_session_id = Some(String::new());
            }),
            Err(Error::Grant("agent resume_native_session_id"))
        );
        assert!(
            bad(|i| {
                i.prompt_mode = Some(PromptMode::Resume);
                i.resume_native_session_id = Some("nat-1".into());
            })
            .is_ok()
        );
        assert!(matches!(
            bad(|i| i.initial_prompt = Some("x".repeat(33_000))),
            Err(Error::TooLarge {
                limit: Limit::Grant,
                ..
            })
        ));
        // A prompt mode the Go node does not know is refused on the wire.
        let bytes = AGENT_GRANT.replace("\"oneshot\"", "\"batch\"");
        assert!(matches!(read_grant(bytes.as_bytes()), Err(Error::Shape(_))));
    }

    /// `oneshot` with `"resume_native_session_id":""` on the wire is
    /// refused as the struct is.
    #[test]
    fn an_empty_resume_session_outside_resume_is_refused_on_the_wire() {
        let bytes = AGENT_GRANT.replace(
            "\"turn_timeout_s\":900}",
            "\"resume_native_session_id\":\"\",\"turn_timeout_s\":900}",
        );
        assert_ne!(bytes, AGENT_GRANT);
        assert_eq!(
            read_grant(bytes.as_bytes()),
            Err(Error::Grant("agent resume_native_session_id"))
        );
    }

    /// Every integer of an agent grant is below 2^53, as a node reads it:
    /// `agent_grant` refuses one past it rather than emit a grant
    /// [`read_grant`] (or the Go node) refuses.
    #[test]
    fn an_agent_grant_past_the_wires_integers_is_refused_not_emitted() {
        use super::super::codec::MAX_SAFE;
        let inputs_at = |turn: u64| {
            let mut inputs = inputs();
            inputs.turn_timeout_s = Some(turn);
            agent_grant(lease(), inputs, env(), 3600)
        };
        assert!(matches!(inputs_at(MAX_SAFE), Err(Error::Json(_))));
        assert!(matches!(inputs_at(u64::MAX), Err(Error::Json(_))));
        let largest = inputs_at(MAX_SAFE - 1).expect("the largest safe turn timeout");
        assert_eq!(read_grant(&largest.to_bytes()), Ok(largest));
        assert!(matches!(
            agent_grant(lease(), inputs(), env(), MAX_SAFE),
            Err(Error::Json(_))
        ));
        let past = |change: fn(&mut AgentLease<'static>)| {
            let mut at = lease();
            change(&mut at);
            agent_grant(at, inputs(), env(), 3600)
        };
        assert!(matches!(
            past(|l| l.lease_epoch = MAX_SAFE),
            Err(Error::Json(_))
        ));
        assert!(matches!(
            past(|l| l.attempt = MAX_SAFE),
            Err(Error::Json(_))
        ));
        assert!(matches!(
            past(|l| l.expires_ms = MAX_SAFE),
            Err(Error::Json(_))
        ));
    }

    #[test]
    fn unattended_agents_run_only_on_namespace_sandboxed_nodes() {
        let n252 = spec("n252", 4, &[SANDBOX_LABEL], &PROBED);
        assert_eq!(Isolation::of(&n252), Isolation::Namespace);
        assert_eq!(eligible(&n252, "claude", Attendance::Unattended), Ok(()));
        assert_eq!(
            eligible(&n252, "claude", Attendance::Attended { node: "n252" }),
            Ok(())
        );

        // Mac24: no jail (never advertised off Linux), no gates.
        let mac24 = spec("mac24", 0, &[], &PROBED[..2]);
        assert_eq!(Isolation::of(&mac24), Isolation::Unisolated);
        assert_eq!(
            eligible(&mac24, "claude", Attendance::Unattended),
            Err(Ineligible::Unisolated)
        );
        assert_eq!(
            eligible(&mac24, "claude", Attendance::Attended { node: "mac24" }),
            Ok(())
        );
        // An attended session runs on the node its operator watches only.
        assert_eq!(
            eligible(&n252, "claude", Attendance::Attended { node: "mac24" }),
            Err(Ineligible::AttendedElsewhere("mac24".into()))
        );

        // A jail on a node nobody labels namespace-sandboxed
        // (`direct-unsafe`), or the label without a jail that probed, is
        // not believed.
        for unproven in [
            spec("mac-direct", 4, &[], &PROBED),
            spec("liar", 4, &[SANDBOX_LABEL], &PROBED[..2]),
        ] {
            assert_eq!(Isolation::of(&unproven), Isolation::Unisolated);
            assert_eq!(
                eligible(&unproven, "claude", Attendance::Unattended),
                Err(Ineligible::Unisolated),
                "{}",
                unproven.name
            );
        }
        // An operator who stops gates keeps agents: the jail is not the
        // gates' pool.
        let gates_off = spec("n252-agents", 0, &[SANDBOX_LABEL], &PROBED);
        assert_eq!(Isolation::of(&gates_off), Isolation::Namespace);
        assert_eq!(
            eligible(&gates_off, "claude", Attendance::Unattended),
            Ok(())
        );
    }

    #[test]
    fn an_older_or_unprobed_node_and_a_missing_engine_are_never_granted_agent() {
        let attended = Attendance::Attended { node: "n252-old" };
        let older = spec("n252-old", 4, &[SANDBOX_LABEL], &[]);
        for attendance in [Attendance::Unattended, attended] {
            assert_eq!(
                eligible(&older, "claude", attendance),
                Err(Ineligible::NoAgentSupport)
            );
        }
        // Stage 1 (`spawn-node@94e5bc16`): spawn-hc, but no runtime 2, so
        // it reads no workspace and returns no work.
        let mut stage1 = spec("n252-old", 4, &[SANDBOX_LABEL], &PROBED);
        stage1.versions = Some([(HERDR_VERSION, "0.4.1".to_string())].into_iter().collect());
        for runtime in [None, Some("1"), Some("3"), Some("")] {
            let mut node = stage1.clone();
            if let Some(runtime) = runtime {
                node.versions
                    .as_mut()
                    .unwrap()
                    .0
                    .push((AGENT_RUNTIME.to_string(), runtime.to_string()));
            }
            for attendance in [Attendance::Unattended, attended] {
                assert_eq!(
                    eligible(&node, "claude", attendance),
                    Err(Ineligible::OldRuntime),
                    "{runtime:?}"
                );
            }
        }
        let n252 = spec("n252", 4, &[SANDBOX_LABEL], &PROBED);
        assert_eq!(
            eligible(&n252, "codex", Attendance::Attended { node: "n252" }),
            Err(Ineligible::NoEngine("codex".into()))
        );
        let mut zeroed = n252;
        zeroed.capacities_total = [(SANDBOX_POOL, 4), ("agent_claude", 0)]
            .into_iter()
            .collect();
        assert_eq!(
            eligible(&zeroed, "claude", Attendance::Unattended),
            Err(Ineligible::NoEngine("claude".into()))
        );
    }

    #[test]
    fn a_go_push_parses_and_its_usage_is_the_model_usage_the_cost_step_folds() {
        let push = NodeAgentEventsPush::parse(GO_PUSH.as_bytes()).expect("the Go node's push");
        assert_eq!(push.events.len(), 2);
        let usage = usage_of(&push).expect("well-formed usage");
        assert_eq!(
            usage,
            [EventKind::ModelUsage {
                message_id: "msg_01".into(),
                model: "claude-opus-5-5".into(),
                at_ms: 1_764_400_000_000,
                input_tokens: 1200,
                output_tokens: 340,
                cache_write_tokens: 5000,
                cache_read_tokens: 80000,
            }]
        );
        // The members `spawn_cost_record` reads from `kind -> 'detail'`.
        let detail = serde_json::to_value(&usage[0]).unwrap()["detail"].clone();
        let mut keys: Vec<&str> = detail
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "at_ms",
                "cache_read_tokens",
                "cache_write_tokens",
                "input_tokens",
                "message_id",
                "model",
                "output_tokens"
            ]
        );
        assert_eq!(usage[0].name(), "model.usage");
    }

    #[test]
    fn malformed_usage_is_refused_not_dropped() {
        let push = NodeAgentEventsPush::parse(GO_PUSH.as_bytes()).unwrap();
        for broken in [
            GO_PUSH.replace("\"message_id\":\"msg_01\"", "\"message_id\":\"\""),
            GO_PUSH.replace("\"input_tokens\":1200", "\"input_tokens\":-1"),
            GO_PUSH.replace(",\"cache_read_tokens\":80000", ""),
            GO_PUSH.replace(
                "\"cache_read_tokens\":80000",
                "\"cache_read_tokens\":80000,\"usd\":3",
            ),
            GO_PUSH.replacen(
                "\"event_kind\":\"model_usage\",\"observed_at_ms\":1764400000000",
                "\"event_kind\":\"model_usage\"",
                1,
            ),
        ] {
            let broken = NodeAgentEventsPush::parse(broken.as_bytes()).expect("a valid push");
            assert!(usage_of(&broken).is_err(), "{broken:?}");
        }
        assert_eq!(model_usage(&push.events[0].kind), Ok(None));
        assert_eq!(model_usage(&EventKind::MessageReceived {}), Ok(None));
    }

    #[test]
    fn a_drained_agent_result_carries_its_handoff() {
        let meta = ResultMeta::parse(GO_DRAINED.as_bytes()).expect("the Go node's result line");
        assert_eq!(meta.outcome(), Ok(RunOutcome::WrapperError(AGENT_DRAINED)));
        let handoff = AgentHandoff::of_line(GO_DRAINED.as_bytes())
            .unwrap()
            .expect("a handoff");
        assert_eq!(handoff.engine.as_deref(), Some("claude"));
        assert_eq!(handoff.native_session_id.as_deref(), Some("nat-1"));
        // Stage 1's snapshot digest is read no more (decision D3): an
        // agent's work comes back as `agent_return`'s bundle.
        assert_eq!(handoff.latest_key.as_deref(), Some("k-2"));
        // A gate's line carries none; a malformed line is refused first.
        let gate = GO_DRAINED.replace(
            &GO_DRAINED[GO_DRAINED.find(",\"agent_handoff\"").unwrap()..GO_DRAINED.len() - 1],
            "",
        );
        assert_eq!(AgentHandoff::of_line(gate.as_bytes()), Ok(None));
        assert!(AgentHandoff::of_line(b"{\"v\":2}").is_err());
    }
}
