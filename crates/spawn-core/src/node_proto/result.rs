//! `POST /node/v1/jobs/<job_id>/result` (section 3.5): one line of metadata

use serde::{Deserialize, Serialize};

use super::codec::{EMPTY_SHA256, is_lower_hex, sha256_hex};
use super::json::{self, OrderedMap};
use super::result_outcome_verified::{
    SpawnResultOutcomeOutcomeKind, SpawnResultOutcomeProcessStatus,
    SpawnResultOutcomeResultWireInput, SpawnResultOutcomeWrapperDisposition,
    SpawnResultOutcomeWrapperField, SpawnResultOutcomeWrapperKind,
    spawn_result_outcome_classify_wire_outcome, spawn_result_outcome_classify_wrapper_disposition,
    spawn_result_outcome_is_post_run_handback_failure,
};
use super::target::is_job_id;
use super::{Error, Limit, VERSION};

/// Verified failure disposition for a node `wrapper_error` wire code.
pub use super::result_outcome_verified::SpawnResultOutcomeWrapperDisposition as WrapperDisposition;

/// The signal a gate died of: a number, or a name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Signal {
    /// Numeric signal.
    Number(u64),
    /// Symbolic signal name.
    Name(String),
}

/// The inputs the node judged, compared field by field with the ones the
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResultInputs {
    /// Base commit.
    pub base: Option<String>,
    /// Candidate commit.
    pub candidate: Option<String>,
    /// Controller commit.
    pub controller: Option<String>,
    /// Scenario tree digest.
    pub scenarios_sha256: Option<String>,
    /// Selected scenario name.
    pub scenario: Option<String>,
}

/// The `wrapper_error` of an agent session the node stopped for a
pub const AGENT_DRAINED: &str = "agent_drained";

/// The `wrapper_error` of an agent session whose pane ended on a `killed`
pub const PANE_KILLED: &str = "pane_killed";

/// The `wrapper_error` of a job the node's watchdog stopped because its
pub const TMPFS_BUDGET_EXCEEDED: &str = "tmpfs_budget_exceeded";

/// The `wrapper_error` of an L1 job the node's watchdog stopped because
pub const SCRATCH_BUDGET_EXCEEDED: &str = "scratch_budget_exceeded";

/// The `wrapper_error` of an agent session the engine refused because its
pub const QUOTA_EXHAUSTED: &str = "quota_exhausted";

/// The `wrapper_error` of an agent session throttled by a transient HTTP 429 /
pub const RATE_LIMITED: &str = "rate_limited";

/// The `wrapper_error` of an agent session rejected with HTTP 401 / invalid
pub const AUTH_FAILURE: &str = "auth_failure";

/// The `wrapper_error` of an agent session whose authorization/token was
pub const AUTH_REVOKED: &str = "auth_revoked";

/// The closed interpretation of a result's `wrapper_error` wire code. The
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WrapperErrorKind<'a> {
    /// The job exceeded its own RAM-tier budget.
    TmpfsBudgetExceeded {},
    /// The job exceeded its data-mount budget on the node's disk.
    ScratchBudgetExceeded {},
    /// A cooperative drain handed the agent session off.
    AgentDrained {},
    /// The agent's pane was externally killed before it handed work back.
    PaneKilled {},
    /// The wrapper could not fetch an input.
    FetchFailed {},
    /// An input digest did not match.
    DigestMismatch {},
    /// A required input was missing.
    InputsMissing {},
    /// The scenarios did not match the grant.
    ScenariosMismatch {},
    /// The node did not hold a required capability.
    RequiresNotHeld {},
    /// The requested free-space floor exceeded the job's cap.
    FloorOverCap {},
    /// A sandbox mount failed.
    MountFailed {},
    /// A forbidden path was readable inside the sandbox.
    ForbiddenPathReadable {},
    /// Dropping sandbox capabilities failed.
    CapDropFailed {},
    /// Populating the job's sandbox failed.
    PopulateFailed {},
    /// Generic sandbox setup failed.
    SandboxFailed {},
    /// The node does not support the job kind.
    UnsupportedKind {},
    /// The engine's account is out of quota (an external billing state).
    QuotaExhausted {},
    /// The engine hit a transient HTTP 429 rate limit.
    RateLimited {},
    /// The engine failed authentication (HTTP 401 / invalid credentials).
    AuthFailure {},
    /// The engine's account/token authorization was revoked.
    AuthRevoked {},
    /// A code this controller does not know, retained verbatim.
    Unknown {
        /// The unrecognized wire code.
        code: &'a str,
    },
}

impl<'a> WrapperErrorKind<'a> {
    /// Classify one wire code, preserving an unrecognized code verbatim.
    pub fn classify(code: &'a str) -> Self {
        match code {
            TMPFS_BUDGET_EXCEEDED => WrapperErrorKind::TmpfsBudgetExceeded {},
            SCRATCH_BUDGET_EXCEEDED => WrapperErrorKind::ScratchBudgetExceeded {},
            AGENT_DRAINED => WrapperErrorKind::AgentDrained {},
            PANE_KILLED => WrapperErrorKind::PaneKilled {},
            "fetch_failed" => WrapperErrorKind::FetchFailed {},
            "digest_mismatch" => WrapperErrorKind::DigestMismatch {},
            "inputs_missing" => WrapperErrorKind::InputsMissing {},
            "scenarios_mismatch" => WrapperErrorKind::ScenariosMismatch {},
            "requires_not_held" => WrapperErrorKind::RequiresNotHeld {},
            "floor_over_cap" => WrapperErrorKind::FloorOverCap {},
            "mount_failed" => WrapperErrorKind::MountFailed {},
            "forbidden_path_readable" => WrapperErrorKind::ForbiddenPathReadable {},
            "cap_drop_failed" => WrapperErrorKind::CapDropFailed {},
            "populate_failed" => WrapperErrorKind::PopulateFailed {},
            "sandbox_failed" => WrapperErrorKind::SandboxFailed {},
            "unsupported_kind" => WrapperErrorKind::UnsupportedKind {},
            QUOTA_EXHAUSTED => WrapperErrorKind::QuotaExhausted {},
            RATE_LIMITED => WrapperErrorKind::RateLimited {},
            AUTH_FAILURE => WrapperErrorKind::AuthFailure {},
            AUTH_REVOKED => WrapperErrorKind::AuthRevoked {},
            unknown => WrapperErrorKind::Unknown { code: unknown },
        }
    }

    /// Map this classified wire code onto its Cairn-verified closed enum discriminant.
    #[must_use]
    pub const fn as_verified_kind(self) -> SpawnResultOutcomeWrapperKind {
        match self {
            Self::TmpfsBudgetExceeded {} => SpawnResultOutcomeWrapperKind::TmpfsBudgetExceeded,
            Self::ScratchBudgetExceeded {} => SpawnResultOutcomeWrapperKind::ScratchBudgetExceeded,
            Self::AgentDrained {} => SpawnResultOutcomeWrapperKind::AgentDrained,
            Self::PaneKilled {} => SpawnResultOutcomeWrapperKind::PaneKilled,
            Self::FetchFailed {} => SpawnResultOutcomeWrapperKind::FetchFailed,
            Self::DigestMismatch {} => SpawnResultOutcomeWrapperKind::DigestMismatch,
            Self::InputsMissing {} => SpawnResultOutcomeWrapperKind::InputsMissing,
            Self::ScenariosMismatch {} => SpawnResultOutcomeWrapperKind::ScenariosMismatch,
            Self::RequiresNotHeld {} => SpawnResultOutcomeWrapperKind::RequiresNotHeld,
            Self::FloorOverCap {} => SpawnResultOutcomeWrapperKind::FloorOverCap,
            Self::MountFailed {} => SpawnResultOutcomeWrapperKind::MountFailed,
            Self::ForbiddenPathReadable {} => SpawnResultOutcomeWrapperKind::ForbiddenPathReadable,
            Self::CapDropFailed {} => SpawnResultOutcomeWrapperKind::CapDropFailed,
            Self::PopulateFailed {} => SpawnResultOutcomeWrapperKind::PopulateFailed,
            Self::SandboxFailed {} => SpawnResultOutcomeWrapperKind::SandboxFailed,
            Self::UnsupportedKind {} => SpawnResultOutcomeWrapperKind::UnsupportedKind,
            Self::QuotaExhausted {} => SpawnResultOutcomeWrapperKind::QuotaExhausted,
            Self::RateLimited {} => SpawnResultOutcomeWrapperKind::RateLimited,
            Self::AuthFailure {} => SpawnResultOutcomeWrapperKind::AuthFailure,
            Self::AuthRevoked {} => SpawnResultOutcomeWrapperKind::AuthRevoked,
            Self::Unknown { .. } => SpawnResultOutcomeWrapperKind::Unknown,
        }
    }

    /// Evaluate the Cairn-verified failure disposition for this wrapper error.
    #[must_use]
    pub fn disposition(
        self,
        exit_code: Option<i64>,
        seconds: u64,
    ) -> SpawnResultOutcomeWrapperDisposition {
        let secs = i64::try_from(seconds).unwrap_or(i64::MAX);
        spawn_result_outcome_classify_wrapper_disposition(
            self.as_verified_kind(),
            exit_code.is_some(),
            exit_code.unwrap_or(0),
            secs,
        )
    }
}

/// Where a drained agent session can resume (Go `result.AgentHandoff` at
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentHandoff {
    /// Why the node handed the session off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_reason: Option<String>,
    /// Node-local terminal the session ran in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal: Option<String>,
    /// Engine the session ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<String>,
    /// The engine's native session, to resume.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_session_id: Option<String>,
    /// The last `agent-events` cursor the node pushed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_key: Option<String>,
}

/// The largest report an agent returns: 64 KiB.
pub const MAX_AGENT_REPORT_BYTES: usize = 64 * 1024;

/// `spawn-node agent-wrap`'s `WrapFailedExit` status code.
pub const WRAP_FAILED_EXIT: i64 = 125;

/// Elapsed runtime floor (seconds) above which `exit_code = 125` with
/// `wrapper_error = "sandbox_failed"` indicates a post-run `agent-wrap`
/// hand-back failure rather than a sandbox startup failure.
pub const POST_RUN_HANDBACK_MIN_SECONDS: u64 = 60;

/// Upper bound on reported `tmpfs_peak_mb` (16 TiB in MiB; strictly below
pub const MAX_TMPFS_MB: u64 = 16 * 1024 * 1024;

/// What an agent job gives back (AR-5C, Go `result.AgentReturn`): the
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentReturn {
    /// The commit the session started from (40 lowercase hex).
    pub base: String,
    /// The commit its work ends at (40 lowercase hex).
    pub head: String,
    /// The bundle's length: at most [`Limit::ResultBundle`], 0 exactly
    pub bundle_bytes: u64,
    /// The bundle's SHA-256 (64 lowercase hex; [`EMPTY_SHA256`] for none).
    pub bundle_sha256: String,
    /// The agent's report, at most [`MAX_AGENT_REPORT_BYTES`].
    pub report: String,
}

impl AgentReturn {
    /// The commits, the bundle's bounds and digest, the report's size and
    pub fn validate(&self) -> Result<(), Error> {
        if !is_lower_hex(&self.base, 40) {
            return Err(Error::Body("agent_return.base"));
        }
        if !is_lower_hex(&self.head, 40) {
            return Err(Error::Body("agent_return.head"));
        }
        if self.bundle_bytes > Limit::ResultBundle.bytes() as u64 {
            return Err(Error::TooLarge {
                limit: Limit::ResultBundle,
                size: usize::try_from(self.bundle_bytes).unwrap_or(usize::MAX),
            });
        }
        if (self.head == self.base) != (self.bundle_bytes == 0) {
            return Err(Error::Body("agent_return.bundle_bytes"));
        }
        if !is_lower_hex(&self.bundle_sha256, 64)
            || (self.bundle_bytes == 0 && self.bundle_sha256 != EMPTY_SHA256)
        {
            return Err(Error::Body("agent_return.bundle_sha256"));
        }
        if self.report.len() > MAX_AGENT_REPORT_BYTES || self.report.contains('\0') {
            return Err(Error::Body("agent_return.report"));
        }
        Ok(())
    }

    /// Checks the received bundle against `bundle_bytes` and `bundle_sha256`.
    pub fn check_bundle(&self, bundle: &[u8]) -> Result<(), Error> {
        if bundle.len() as u64 == self.bundle_bytes && sha256_hex(bundle) == self.bundle_sha256 {
            Ok(())
        } else {
            Err(Error::DigestMismatch)
        }
    }
}

/// A result's metadata line. `exit_code`, `signal` and `verdict_raw` are
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResultMeta {
    /// Protocol version.
    pub v: u64,
    /// Job identifier.
    pub job_id: String,
    /// Monotonic lease epoch.
    pub lease_epoch: u64,
    /// The gate's own status; null when it died of a signal or never ran.
    pub exit_code: Option<i64>,
    /// Signal that terminated the job, if any.
    pub signal: Option<Signal>,
    /// How the node ended the job (wire: `timed_out` / `self_fenced`).
    #[serde(flatten)]
    pub termination: Termination,
    /// Elapsed runtime in whole seconds.
    pub seconds: u64,
    /// The verdict file's bytes (at most 64 KiB), or null.
    pub verdict_raw: Option<String>,
    /// Where stdout ends in the log (stderr follows).
    pub stdout_bytes: u64,
    /// Total log bytes.
    pub log_bytes: u64,
    /// Lowercase SHA-256 hex digest of the full log.
    pub log_sha256: String,
    /// Whether the log was truncated to fit [`Limit::ResultLog`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    /// Gate inputs recorded by the node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inputs: Option<ResultInputs>,
    /// Environment summary recorded by the node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<OrderedMap<String>>,
    /// Set when the gate never started, or the node stopped it for a reason
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wrapper_error: Option<String>,
    /// An agent job's work and report (AR-5C); its bundle follows the log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_return: Option<AgentReturn>,
    /// Peak tmpfs usage in MiB observed by the node watchdog (L0 gates).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tmpfs_peak_mb: Option<u64>,
}

/// Who ended a job besides the gate itself: closed over the wire's two
/// mutually exclusive flags `timed_out` and `self_fenced`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "TerminationWire", into = "TerminationWire")]
pub enum Termination {
    /// Neither flag: the gate ran to its own end (or never started).
    #[default]
    Ran,
    /// `timed_out`: the node stopped the gate at its wall clock.
    TimedOut,
    /// `self_fenced`: the node fenced itself before running or reporting.
    SelfFenced,
}

#[derive(Serialize, Deserialize)]
struct TerminationWire {
    timed_out: bool,
    self_fenced: bool,
}

impl TryFrom<TerminationWire> for Termination {
    type Error = &'static str;

    fn try_from(wire: TerminationWire) -> Result<Self, Self::Error> {
        match (wire.timed_out, wire.self_fenced) {
            (false, false) => Ok(Self::Ran),
            (true, false) => Ok(Self::TimedOut),
            (false, true) => Ok(Self::SelfFenced),
            (true, true) => Err("timed_out and self_fenced"),
        }
    }
}

impl From<Termination> for TerminationWire {
    fn from(t: Termination) -> Self {
        Self {
            timed_out: t == Termination::TimedOut,
            self_fenced: t == Termination::SelfFenced,
        }
    }
}

/// How a job ended, read from a [`ResultMeta`] in the order of section 6.2
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunOutcome<'a> {
    /// The node fenced itself (its lease epoch moved): nothing is judged.
    SelfFenced,
    /// The gate never started, or the node stopped it for a reason of its
    WrapperError(&'a str),
    /// The node stopped the gate at its wall clock.
    TimedOut,
    /// The gate died of a signal.
    Signalled(&'a Signal),
    /// The gate exited with this status, having written this verdict file
    Exited {
        /// The gate's exit status.
        code: u8,
        /// The verdict file's bytes, when it wrote one.
        verdict: Option<&'a str>,
    },
}

impl ResultMeta {
    /// A received metadata line: within 256 KiB, strict JSON, valid fields.
    pub fn parse(line: &[u8]) -> Result<Self, Error> {
        let meta: Self = super::cas_sync::parse_limited(line, Limit::ResultMeta)?;
        meta.validate()?;
        Ok(meta)
    }

    /// Validate version, identifiers, digests and size bounds.
    pub fn validate(&self) -> Result<(), Error> {
        if self.v != VERSION {
            return Err(Error::Body("v"));
        }
        if !is_job_id(&self.job_id) {
            return Err(Error::Body("job_id"));
        }
        if !is_lower_hex(&self.log_sha256, 64) {
            return Err(Error::Body("log_sha256"));
        }
        if self.stdout_bytes > self.log_bytes {
            return Err(Error::Body("stdout_bytes"));
        }
        if self.log_bytes > Limit::ResultLog.bytes() as u64 {
            return Err(Error::TooLarge {
                limit: Limit::ResultLog,
                size: usize::try_from(self.log_bytes).unwrap_or(usize::MAX),
            });
        }
        if self
            .verdict_raw
            .as_ref()
            .is_some_and(|raw| raw.len() > Limit::Verdict.bytes())
        {
            return Err(Error::TooLarge {
                limit: Limit::Verdict,
                size: self.verdict_raw.as_ref().map_or(0, String::len),
            });
        }
        if let Some(agent_return) = &self.agent_return {
            agent_return.validate()?;
        }
        if self.tmpfs_peak_mb.is_some_and(|mb| mb > MAX_TMPFS_MB) {
            return Err(Error::Body("tmpfs_peak_mb"));
        }
        self.outcome().map(|_| ())
    }

    /// True when `wrapper_error = "sandbox_failed"` happened after the agent
    /// already ran inside the sandbox (either `agent-wrap` exited 125 during
    /// post-run hand-back after running >= [`POST_RUN_HANDBACK_MIN_SECONDS`],
    /// or the engine exited 0 and post-run result/usage settlement failed).
    /// These are not host sandbox-startup failures and should not strike the
    /// compute node.
    pub fn is_post_run_handback_failure(&self) -> bool {
        let Some(wrapper) = self.wrapper_error.as_deref() else {
            return false;
        };
        let secs = i64::try_from(self.seconds).unwrap_or(i64::MAX);
        spawn_result_outcome_is_post_run_handback_failure(
            WrapperErrorKind::classify(wrapper).as_verified_kind(),
            self.exit_code.is_some(),
            self.exit_code.unwrap_or(0),
            secs,
        )
    }

    /// The length of the bundle that follows the log: an agent's return's,
    pub fn bundle_bytes(&self) -> u64 {
        self.agent_return
            .as_ref()
            .map_or(0, |agent_return| agent_return.bundle_bytes)
    }

    /// How the job ended ([`RunOutcome`]). Refuses a line whose ending
    pub fn outcome(&self) -> Result<RunOutcome<'_>, Error> {
        let wrapper = self.wrapper_error.as_deref();
        let wrapper_field = match wrapper {
            None => SpawnResultOutcomeWrapperField::Absent,
            Some("") => SpawnResultOutcomeWrapperField::Empty,
            Some(_) => SpawnResultOutcomeWrapperField::Present,
        };
        let process_status = match (self.exit_code.is_some(), self.signal.is_some()) {
            (false, false) => SpawnResultOutcomeProcessStatus::Neither,
            (true, false) => SpawnResultOutcomeProcessStatus::Exited,
            (false, true) => SpawnResultOutcomeProcessStatus::Signalled,
            (true, true) => SpawnResultOutcomeProcessStatus::Both,
        };
        let kind = spawn_result_outcome_classify_wire_outcome(SpawnResultOutcomeResultWireInput {
            timed_out: self.termination == Termination::TimedOut,
            self_fenced: self.termination == Termination::SelfFenced,
            wrapper_field,
            process_status,
            exit_code: self.exit_code.unwrap_or(0),
        });
        match kind {
            SpawnResultOutcomeOutcomeKind::InvalidTimedOutAndSelfFenced => {
                Err(Error::Body("timed_out and self_fenced"))
            }
            SpawnResultOutcomeOutcomeKind::InvalidExitAndSignal => {
                Err(Error::Body("exit_code and signal"))
            }
            SpawnResultOutcomeOutcomeKind::InvalidExitCode => Err(Error::Body("exit_code")),
            SpawnResultOutcomeOutcomeKind::InvalidWrapperError => Err(Error::Body("wrapper_error")),
            SpawnResultOutcomeOutcomeKind::InvalidNoOutcome => Err(Error::Body("no outcome")),
            SpawnResultOutcomeOutcomeKind::SelfFenced => Ok(RunOutcome::SelfFenced),
            SpawnResultOutcomeOutcomeKind::WrapperError => Ok(RunOutcome::WrapperError(
                wrapper.expect("checked non-empty wrapper_error"),
            )),
            SpawnResultOutcomeOutcomeKind::TimedOut => Ok(RunOutcome::TimedOut),
            SpawnResultOutcomeOutcomeKind::Signalled => Ok(RunOutcome::Signalled(
                self.signal.as_ref().expect("checked signal present"),
            )),
            SpawnResultOutcomeOutcomeKind::Exited => {
                let code = u8::try_from(self.exit_code.expect("checked exit_code present"))
                    .map_err(|_| Error::Body("exit_code"))?;
                Ok(RunOutcome::Exited {
                    code,
                    verdict: self.verdict_raw.as_deref(),
                })
            }
        }
    }

    /// The metadata line (without its newline): the signed body.
    pub fn to_bytes(&self) -> Vec<u8> {
        json::to_vec(self)
    }

    /// Checks the received log against `log_bytes` and `log_sha256`.
    pub fn check_log(&self, log: &[u8]) -> Result<(), Error> {
        if log.len() as u64 == self.log_bytes && sha256_hex(log) == self.log_sha256 {
            Ok(())
        } else {
            Err(Error::LogMismatch)
        }
    }

    /// The log split back into stdout and stderr.
    pub fn streams<'a>(&self, log: &'a [u8]) -> Result<(&'a [u8], &'a [u8]), Error> {
        let at = usize::try_from(self.stdout_bytes).map_err(|_| Error::LogMismatch)?;
        if at > log.len() {
            return Err(Error::LogMismatch);
        }
        Ok(log.split_at(at))
    }
}

/// A result's body: the metadata line, `\n`, the log.
pub fn build_body(meta_line: &[u8], log: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(meta_line.len() + 1 + log.len());
    body.extend_from_slice(meta_line);
    body.push(b'\n');
    body.extend_from_slice(log);
    body
}

/// Splits a result body into its metadata line (without the newline) and
pub fn split_body(body: &[u8]) -> Result<(&[u8], &[u8]), Error> {
    let meta_cap = Limit::ResultMeta.bytes();
    let window = &body[..body.len().min(meta_cap + 1)];
    let Some(newline) = window.iter().position(|&b| b == b'\n') else {
        return Err(if body.len() > meta_cap {
            Error::TooLarge {
                limit: Limit::ResultMeta,
                size: body.len(),
            }
        } else {
            Error::Body("result has no metadata line")
        });
    };
    let (meta, log) = (&body[..newline], &body[newline + 1..]);
    if log.len() > Limit::ResultLog.bytes() + Limit::ResultBundle.bytes() {
        return Err(Error::TooLarge {
            limit: Limit::ResultLog,
            size: log.len(),
        });
    }
    Ok((meta, log))
}
