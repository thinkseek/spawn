//! The verdict of a finished gate run ([`decide`]).

use super::bounded::Run;
use super::disagree::base_disagrees;
use super::facts::{host_fact, no_room};
use super::failing::extract_failing_tests;
use super::failure::{GateFailure, Verdict};
use super::names::{flakes, main_red_scenarios, script_names, verified_tests_of};
use super::{BASE_DISAGREES_EXIT, HOST_FAULT_EXIT, NO_ROOM_EXIT};
use std::fmt::Write as _;

/// The version of the facts gate.sh writes (`"v":1`, first in each), the one
/// [`decide`] reads; a fact with none is read as this one.
pub(crate) const FACT_VERSION: u64 = 1;

/// Why the verdict file's fact is one this integrator cannot read: its
/// version (gate.sh writes `"v":1` first) is another than [`FACT_VERSION`].
/// A gate may be read by a newer integrator than the one that started it,
/// never by one that does not know what it wrote; no version is the gate
/// before versions, read as v1.
fn unread_version(verdict: Option<&str>) -> Option<String> {
    let version = verdict
        .map(str::trim)
        .and_then(|line| serde_json::from_str::<serde_json::Value>(line).ok())?
        .get("v")
        .cloned()?;
    (version != serde_json::json!(FACT_VERSION)).then(|| {
        format!(
            "the gate wrote a fact of version {version}; this integrator reads version \
             {FACT_VERSION} (and facts with none)"
        )
    })
}

// Keep `integrate::host::CHECK_TESTS_REGRESSION` verbatim; host regression fault
// detection matches `verdict.reason` by exact equality against that sentinel.
const CHECK_TESTS_REGRESSION: &str = "regression: check-tests.sh fails on the candidate";

/// The verdict of a finished gate run: the verdict file's, only after a
/// clean exit.
///
/// Two failures are facts about the host rather than aborts, each an exit
/// status together with a fact the gate states: exit [`NO_ROOM_EXIT`] with
/// its no-room fact in the verdict file ([`no_room`]), and exit
/// [`BASE_DISAGREES_EXIT`] with its own pair of lines at the end of stdout
/// ([`base_disagrees`]: a scenario that exited 1 and then 0 on the base,
/// before any candidate code ran). Every other non-zero or signalled exit is
/// an abort with the whole record, the gate's stdout then its stderr marked
/// `! `: the pair with any other exit, a base run that exited 2 or `1, then
/// 2`, and a nested gate's line (`| | …`) in a scenario's log.
///
/// It reads only the run and the verdict file, so a run stored by a node
/// (spawn-node v1, `integrate/remote.rs`) is judged by this same reader:
/// nothing here measures the host it runs on.
#[allow(clippy::too_many_lines)] // one ordered list of the gate's outcomes
pub(crate) fn decide(run: &Run, verdict: Option<&str>) -> Result<Verdict, GateFailure> {
    // The record: stdout, then stderr marked `! ` so no line of it can pass
    // for a verdict or a section header. An abort keeps all of it.
    let record = |stdout: &str| {
        let mut output = stdout.to_string();
        for text in run.stderr.lines() {
            let _ = writeln!(output, "! {text}");
        }
        output
    };
    let aborted = |reason: String| GateFailure::Aborted {
        reason,
        log: record(&run.stdout),
    };
    if let Some(reason) = unread_version(verdict) {
        return Err(aborted(reason));
    }
    if run.status.code() == Some(NO_ROOM_EXIT)
        && let Some(short) = verdict.and_then(no_room)
    {
        return Err(GateFailure::NoRoom {
            short,
            log: record(&run.stdout),
        });
    }
    if run.status.code() == Some(BASE_DISAGREES_EXIT)
        && let Some(fact) = base_disagrees(&run.stdout)
    {
        return Err(GateFailure::BaseDisagrees {
            scenario: fact.scenario,
            setup_s: fact.setup_s,
            log: record(&run.stdout),
        });
    }
    if run.status.code() == Some(HOST_FAULT_EXIT)
        && let Some(fact) = verdict.and_then(|file| host_fact(file, record(&run.stdout)))
    {
        return Err(fact);
    }
    if !run.status.success() {
        return Err(aborted(format!("the gate ended with {}", run.status)));
    }
    let Some(line) = verdict
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.contains('\n'))
    else {
        return Err(aborted("the gate wrote no verdict".to_string()));
    };
    let value: serde_json::Value =
        serde_json::from_str(line).map_err(|error| aborted(format!("gate verdict: {error}")))?;
    let text = |name: &str| value.get(name).and_then(|v| v.as_str()).map(str::to_string);
    let accepted = match text("verdict").as_deref() {
        Some("accepted") => true,
        Some("rejected") => false,
        _ => return Err(aborted(format!("gate verdict: {line}"))),
    };
    // A believed verdict is recorded last, and once: stdout's copy goes.
    let stdout = run
        .stdout
        .trim_end()
        .strip_suffix(line)
        .filter(|head| head.is_empty() || head.ends_with('\n'))
        .unwrap_or(&run.stdout);
    let mut output = record(stdout);
    let _ = writeln!(output, "{line}");
    let mut reason = text("reason").unwrap_or_else(|| "gate rejected the candidate".to_string());
    if !accepted && reason.trim() != CHECK_TESTS_REGRESSION {
        let failing = extract_failing_tests(&output);
        if !failing.is_empty() && !failing.iter().any(|test| reason.contains(test)) {
            let _ = write!(reason, " (failing tests: {})", failing.join(", "));
        }
    }
    Ok(Verdict {
        accepted,
        reason,
        metric: text("metric"),
        flakes: flakes(&value),
        main_red_scenarios: main_red_scenarios(&value),
        validator_defects: script_names(&value, "validator_defects"),
        quarantined: script_names(&value, "quarantined"),
        passed: script_names(&value, "passed"),
        reused: script_names(&value, "reused"),
        verified_tests: verified_tests_of(&value, &output),
        output,
    })
}
