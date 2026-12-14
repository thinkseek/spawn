//! `POST /node/v1/jobs/<job_id>/result` (section 3.5): one line of metadata
//! JSON, one `\n`, then the raw log bytes, then (an agent job's only, AR-5C)
//! its git bundle. The signed body is the metadata line without its
//! newline; the log is bound by `log_sha256` inside it, the bundle by
//! `agent_return.bundle_sha256`.

use serde::{Deserialize, Serialize};

use super::codec::{EMPTY_SHA256, is_lower_hex, sha256_hex};
use super::json::{self, OrderedMap};
use super::target::is_job_id;
use super::{Error, Limit, VERSION};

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
/// primary granted (`integrate/remote.rs`, `judge_stored`).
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
/// cooperative drain, its state handed off in [`AgentHandoff`] (Go
/// `result.WrapAgentDrained`).
pub const AGENT_DRAINED: &str = "agent_drained";

/// The `wrapper_error` of an agent session whose pane ended on a `killed`
/// termination (an external `terminal.kill`) without handing work back:
/// reported distinctly from a `sandbox_failed` ending so the ledger can
/// tell a killed pane from a sandbox setup failure.
pub const PANE_KILLED: &str = "pane_killed";

/// The `wrapper_error` of a job the node's watchdog stopped because its
/// L0 (the RAM tier) ran out (Go `result.WrapTmpfsBudgetExceeded`): the
/// job's own footprint, which the ledger requeues on the same node's L1
/// (W3, `spawn_remote_job_fault`).
pub const TMPFS_BUDGET_EXCEEDED: &str = "tmpfs_budget_exceeded";

/// The `wrapper_error` of an L1 job the node's watchdog stopped because
/// its data mount ran low (Go `result.WrapScratchBudgetExceeded`): the
/// node's disk, so the job goes to another node.
pub const SCRATCH_BUDGET_EXCEEDED: &str = "scratch_budget_exceeded";

/// The `wrapper_error` of an agent session the engine refused because its
/// account is out of quota: the account's billing state, never the node's
/// hardware, so the node is not struck and the task's preset is cooled
/// (`agent_jobs`' quota fallback).
pub const QUOTA_EXHAUSTED: &str = "quota_exhausted";

/// The `wrapper_error` of an agent session throttled by a transient HTTP 429 /
/// rate limit: respects `Retry-After`, cools the quota pool, never strikes the
/// node.
pub const RATE_LIMITED: &str = "rate_limited";

/// The `wrapper_error` of an agent session rejected with HTTP 401 / invalid
/// credentials: never strikes the node; consecutive 401s trigger re-auth once.
pub const AUTH_FAILURE: &str = "auth_failure";

/// The `wrapper_error` of an agent session whose authorization/token was
/// explicitly revoked: never strikes the node; triggers re-auth once.
pub const AUTH_REVOKED: &str = "auth_revoked";

/// The closed interpretation of a result's `wrapper_error` wire code. The
/// unknown variant retains a newer node's code so callers can fail closed
/// without discarding its diagnostic text.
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
}

/// Where a drained agent session can resume (Go `result.AgentHandoff` at
/// `spawn-node@94e5bc16`): only an agent job's metadata line carries it, so
/// [`ResultMeta`] does not; [`AgentHandoff::of_line`] reads it. Each field
/// is written only when set.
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

impl AgentHandoff {
    /// The `agent_handoff` of a metadata line ([`ResultMeta::parse`]'s
    /// rules first: size, strict JSON, valid fields), or None when the
    /// line carries none.
    pub fn of_line(line: &[u8]) -> Result<Option<Self>, Error> {
        /// The one member read here.
        #[derive(Deserialize)]
        struct Carrier {
            #[serde(default)]
            agent_handoff: Option<AgentHandoff>,
        }
        ResultMeta::parse(line)?;
        Ok(json::parse::<Carrier>(line)?.agent_handoff)
    }
}

/// The largest report an agent returns: 64 KiB.
pub const MAX_AGENT_REPORT_BYTES: usize = 64 * 1024;

/// Upper bound on reported `tmpfs_peak_mb` (16 TiB in MiB; strictly below
/// [`super::codec::MAX_SAFE`] and `i64::MAX`).
pub const MAX_TMPFS_MB: u64 = 16 * 1024 * 1024;

/// What an agent job gives back (AR-5C, Go `result.AgentReturn`): the
/// commits it made on `base`, as a git bundle of `base..head` that follows
/// the log in the result's body (`bundle_bytes` long, hashing to
/// `bundle_sha256`; none when `head == base`), and its report
/// (`.spawn/report.md`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentReturn {
    /// The commit the session started from (40 lowercase hex).
    pub base: String,
    /// The commit its work ends at (40 lowercase hex).
    pub head: String,
    /// The bundle's length: at most [`Limit::ResultBundle`], 0 exactly
    /// when `head == base`.
    pub bundle_bytes: u64,
    /// The bundle's SHA-256 (64 lowercase hex; [`EMPTY_SHA256`] for none).
    pub bundle_sha256: String,
    /// The agent's report, at most [`MAX_AGENT_REPORT_BYTES`].
    pub report: String,
}

impl AgentReturn {
    /// The commits, the bundle's bounds and digest, the report's size and
    /// text (no NUL: the ledger keeps the line as `jsonb`, which refuses
    /// one).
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
/// always written (null when absent); the fields after `log_sha256` are
/// written only when set.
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
    /// Whether execution timed out.
    pub timed_out: bool,
    /// Whether the node fenced itself before running or reporting.
    pub self_fenced: bool,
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
    /// of its own (its watchdog): a node fault by definition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wrapper_error: Option<String>,
    /// An agent job's work and report (AR-5C); its bundle follows the log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_return: Option<AgentReturn>,
    /// Peak tmpfs usage in MiB observed by the node watchdog (L0 gates).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tmpfs_peak_mb: Option<u64>,
}

/// How a job ended, read from a [`ResultMeta`] in the order of section 6.2
/// (the order the primary judges a stored result in): the first that
/// applies.
///
/// The wire keeps five loose fields (`exit_code`, `signal`, `timed_out`,
/// `self_fenced`, `wrapper_error`) so the bytes stay the Go node's; this
/// is the one reading of them. A field a variant does not carry says
/// nothing more: a self-fenced or timed-out run's status, and the verdict
/// of a run that did not exit, are never judged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunOutcome<'a> {
    /// The node fenced itself (its lease epoch moved): nothing is judged.
    SelfFenced,
    /// The gate never started, or the node stopped it for a reason of its
    /// own: a node fault, with the node's reason.
    WrapperError(&'a str),
    /// The node stopped the gate at its wall clock.
    TimedOut,
    /// The gate died of a signal.
    Signalled(&'a Signal),
    /// The gate exited with this status, having written this verdict file
    /// (or none).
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
        if line.len() > Limit::ResultMeta.bytes() {
            return Err(Error::TooLarge {
                limit: Limit::ResultMeta,
                size: line.len(),
            });
        }
        let meta: Self = json::parse(line)?;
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

    /// The length of the bundle that follows the log: an agent's return's,
    /// or 0.
    pub fn bundle_bytes(&self) -> u64 {
        self.agent_return
            .as_ref()
            .map_or(0, |agent_return| agent_return.bundle_bytes)
    }

    /// How the job ended ([`RunOutcome`]). Refuses a line whose ending
    /// cannot be read, none of which the Go node writes: both an exit code
    /// and a signal, an exit code outside `0..=255`, both `timed_out` and
    /// `self_fenced`, an empty `wrapper_error`, or no ending at all (no
    /// status, no wrapper error, neither flag).
    pub fn outcome(&self) -> Result<RunOutcome<'_>, Error> {
        /// The gate's own ending, when it ran to one.
        enum Status<'a> {
            Exited(u8),
            Signalled(&'a Signal),
        }
        let status = match (self.exit_code, &self.signal) {
            (Some(_), Some(_)) => return Err(Error::Body("exit_code and signal")),
            (Some(code), None) => Some(Status::Exited(
                u8::try_from(code).map_err(|_| Error::Body("exit_code"))?,
            )),
            (None, Some(signal)) => Some(Status::Signalled(signal)),
            (None, None) => None,
        };
        if self.timed_out && self.self_fenced {
            return Err(Error::Body("timed_out and self_fenced"));
        }
        let wrapper = match self.wrapper_error.as_deref() {
            Some("") => return Err(Error::Body("wrapper_error")),
            wrapper => wrapper,
        };
        Ok(match (self.self_fenced, wrapper, self.timed_out, status) {
            (true, _, _, _) => RunOutcome::SelfFenced,
            (false, Some(error), _, _) => RunOutcome::WrapperError(error),
            (false, None, true, _) => RunOutcome::TimedOut,
            (false, None, false, Some(Status::Signalled(signal))) => RunOutcome::Signalled(signal),
            (false, None, false, Some(Status::Exited(code))) => RunOutcome::Exited {
                code,
                verdict: self.verdict_raw.as_deref(),
            },
            (false, None, false, None) => return Err(Error::Body("no outcome")),
        })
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

/// An agent's result body: the metadata line, `\n`, the log, the bundle.
pub fn build_agent_body(meta_line: &[u8], log: &[u8], bundle: &[u8]) -> Vec<u8> {
    let mut body = build_body(meta_line, log);
    body.extend_from_slice(bundle);
    body
}

/// Splits a result body into its metadata line (without the newline) and
/// the rest (the log, then an agent's bundle), refusing a metadata line
/// over 256 KiB or a rest over 32 MiB + 64 MiB (`413`), and a body with no
/// newline (`400`). [`ResultMeta::log_bytes`] says where the log ends.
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
