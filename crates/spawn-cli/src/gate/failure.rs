//! What a gate run gives: a verdict ([`Verdict`]), or why there is none
//! ([`GateFailure`]).

use super::shortfall::Shortfall;

/// One gate verdict.
#[derive(Debug, Clone)]
pub(crate) struct Verdict {
    pub(crate) accepted: bool,
    pub(crate) reason: String,
    /// The candidate's task metric, from the verdict only.
    pub(crate) metric: Option<String>,
    /// The checks that failed once and passed again on the candidate (the
    /// verdict's `flakes`: a flake, not a regression), in the log's order;
    /// only names of checks (`check-*.sh`) are kept.
    pub(crate) flakes: Vec<String>,
    /// The scenarios main is red on (the verdict's `main_red_scenarios`):
    /// solved, as the same scenario, on an ancestor of the base and unsolved
    /// on it (scripts/rsi/gate.sh, "Main red on a scenario"), in the log's
    /// order; only scenario file names (`<name>.sh`, not a check) are kept.
    pub(crate) main_red_scenarios: Vec<String>,
    /// The validators that fail on the base too, run again in this gate
    /// (the verdict's `validator_defects`, scripts/rsi/gate.sh "Three
    /// classes of a failing regression"): an owner's candidate is judged
    /// without them, and they are named. Script file names only.
    pub(crate) validator_defects: Vec<String>,
    /// The regressions the owner's `quarantined` list kept from running
    /// (the verdict's `quarantined`). Script file names only.
    pub(crate) quarantined: Vec<String>,
    /// The regressions run on the candidate in this gate whose run passed
    /// (the verdict's `passed`, checks included, the task's own scenario
    /// not). Script file names only.
    pub(crate) passed: Vec<String>,
    /// The regressions not run, taken from the base's cache as solved (the
    /// verdict's `reused`). Script file names only.
    pub(crate) reused: Vec<String>,
    /// Named unit/integration test targets verified during this gate run
    /// (from `SPAWN_GATE_ACCEPTANCE_UNITS` / `verified-tests:`).
    pub(crate) verified_tests: Vec<String>,
    /// Everything the gate printed, stderr marked `! `, the verdict last.
    pub(crate) output: String,
}

/// One failing test of a red main, as the gate quotes it from the check's
/// `FAILED <test>: <message>` lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RedFailure {
    pub(crate) test: String,
    pub(crate) message: String,
}

/// Why the gate produced no verdict.
#[derive(Debug)]
pub(crate) enum GateFailure {
    /// The gate ran past its wall clock. Infrastructure, not the candidate.
    Timeout,
    /// The gate could not start.
    Failed(String),
    /// A trusted caller supplied an empty or whitespace-only revision.
    Parameter(String),
    /// The gate ran but gave no verdict to believe: a non-zero or signalled
    /// exit, or no verdict file. `log` is what it printed.
    Aborted { reason: String, log: String },
    /// The host was short of room, so the gate did not judge: TMPDIR under
    /// SPAWN_GATE_MIN_FREE_GB (the gate did not start), or a scenario run
    /// that waited for a host scenario slot past its bound (exit
    /// [`NO_ROOM_EXIT`](super::NO_ROOM_EXIT) with the slot fact). A fact about the host, not the
    /// work. `short` names the check, its measure and its threshold.
    NoRoom { short: Shortfall, log: String },
    /// The gate found a scenario failing where the candidate is not to
    /// blame (exit [`HOST_FAULT_EXIT`](super::HOST_FAULT_EXIT) with its fact): `scenario`, where it
    /// failed (`on`: `base`, or `candidate and base`), its runs' exits as
    /// the gate says them, and the gate's reason.
    HostFault {
        scenario: String,
        on: String,
        runs: String,
        reason: String,
        /// For `on` `sandbox`, which tree's sandbox never started; None for
        /// the other places.
        tree: Option<SandboxTree>,
        log: String,
    },
    /// A regression that fails on the candidate and on the base, run again
    /// in this gate after the candidate's runs (exit [`HOST_FAULT_EXIT`](super::HOST_FAULT_EXIT)
    /// with a host fault `on` `candidate and base`, evidence
    /// [`VALIDATOR_DEFECT`](super::facts::VALIDATOR_DEFECT)): the validator's defect, no evidence against
    /// the candidate and never a rejection; for a task's candidate, no
    /// verdict (scripts/rsi/gate.sh, "Three classes of a failing
    /// regression"). `defects` names the scenarios, `runs` their exits as
    /// the gate says them.
    ValidatorDefect {
        scenario: String,
        runs: String,
        reason: String,
        defects: Vec<String>,
        log: String,
    },
    /// An adopted gate whose directory went while it was waited for: the
    /// integrator that started it reaped it (gate v2 step 2, D4). Normally
    /// the store returns that integrator's outcome without appending another;
    /// if it left no outcome, a task judging records an abort to bound retries.
    Reaped,
    /// Main is red on a check (exit [`HOST_FAULT_EXIT`](super::HOST_FAULT_EXIT) with the gate's
    /// fact `on` `main`): it failed twice on the base with the same failing
    /// tests, after failing twice on the candidate, or as the red check run
    /// on the base before it (`SPAWN_GATE_BASE_CHECK`). A fact about the
    /// source's main, not the work: `scenario` the check, `runs` its exits
    /// as the gate says them, `failures` the tests both base runs failed.
    MainRed {
        scenario: String,
        runs: String,
        failures: Vec<RedFailure>,
        log: String,
    },
    /// The host cannot judge the objective's scenario at all (029's systemd
    /// user scopes): the task scenario exited [`HOST_FAULT_EXIT`](super::HOST_FAULT_EXIT) with its
    /// `cannot_judge` fact, the scenario's file name. A fact about the host,
    /// not the work.
    CannotJudge {
        scenario: String,
        log: String,
        /// The regressions the fact names `load_sensitive` (gate.sh's "Like
        /// for like before a rejection": failed at load, passed alone as the
        /// base does), by scenario file name; empty for any other reason.
        load_sensitive: Vec<String>,
    },
    /// The base disagreed with itself: one of its scenarios exited 1 and then
    /// 0, before any candidate code ran (exit [`BASE_DISAGREES_EXIT`](super::BASE_DISAGREES_EXIT) and the
    /// gate's own pair of lines). A fact about the host, not the work.
    BaseDisagrees {
        /// The scenario's file name, as the gate named it.
        scenario: String,
        /// The whole seconds of the gate's `setup <n> s`, when it printed
        /// its `| gate time:` line.
        setup_s: Option<u64>,
        log: String,
    },
}

/// Which tree a sandbox that never started was for (`tree` of the gate's
/// fact, `on` `sandbox`): the candidate's counts toward the host-fault cap;
/// the base's and the gate's own (the socket scan) come before any
/// candidate code ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SandboxTree {
    Candidate,
    Base,
    Gate,
}

impl SandboxTree {
    pub(super) fn parse(text: &str) -> Option<Self> {
        match text {
            "candidate" => Some(Self::Candidate),
            "base" => Some(Self::Base),
            "gate" => Some(Self::Gate),
            _ => None,
        }
    }

    /// As the gate's fact and the record name it.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Candidate => "candidate",
            Self::Base => "base",
            Self::Gate => "gate",
        }
    }
}

pub(super) fn failed(error: &std::io::Error) -> GateFailure {
    GateFailure::Failed(error.to_string())
}
