//! The facts an exit 5 or 6 states in the verdict file: no room, a host
//! fault, a validator's defect, a red main, a scenario this host cannot
//! judge.

use super::failure::{GateFailure, RedFailure, SandboxTree};
use super::names::{is_check_name, is_scenario_name, script_names};
use super::shortfall::Shortfall;

/// The verdict file's `base_check` (a check's name, `check-<name>.sh`),
/// whatever else it says: the gate writes it there first, and every fact
/// it writes after keeps it.
pub(crate) fn seen_base_check(file: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(file.trim()).ok()?;
    value
        .get("base_check")
        .and_then(serde_json::Value::as_str)
        .filter(|name| is_check_name(name))
        .map(str::to_string)
}

/// The no-room fact of a verdict file, `(free_kb, min_gb, tmpdir)`: one
/// JSON line with `no_room` true, whole numbers and a directory.
pub(super) fn no_room(file: &str) -> Option<Shortfall> {
    let line = file.trim();
    if line.contains('\n') {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(line).ok()?;
    if value.get("no_room")?.as_bool() != Some(true) || value.get("verdict").is_some() {
        return None;
    }
    // A scenario run that gave up waiting for one of the host's slots: its
    // own shape, so the record says `host scenario slot`, not `disk`.
    if value.get("check").and_then(serde_json::Value::as_str) == Some("host scenario slot") {
        return Some(Shortfall::Slot {
            waited_ms: value.get("waited_ms")?.as_u64()?,
            budget: value.get("budget")?.as_u64()?,
        });
    }
    let free_kb = value.get("free_kb")?.as_u64()?;
    let min_gb = value.get("min_gb")?.as_u64()?;
    let tmpdir = value.get("tmpdir")?.as_str()?;
    (!tmpdir.is_empty()).then(|| Shortfall::Disk {
        free_kb,
        min_gb,
        tmpdir: tmpdir.to_string(),
    })
}

/// The evidence of a gate's host fault whose sandbox never started its
/// command (`on` `sandbox`): bwrap failed before the command ran, so its
/// status was no answer of the scenario's (scripts/rsi/gate.sh).
pub(crate) const SANDBOX_NEVER_STARTED: &str = "sandbox_never_started";

/// The evidence of a gate's host fault whose own test server did not start
/// (`on` `test server`, its `tree` which start: `gate`, the first, or
/// `candidate`, the candidate phase's fresh one; gate.sh `start_server`):
/// the host's, never the candidate's, so it never counts toward the task.
pub(crate) const TEST_SERVER_NEVER_STARTED: &str = "test_server_never_started";

/// The fact an exit [`HOST_FAULT_EXIT`](super::HOST_FAULT_EXIT) states in its verdict file, as the
/// failure it is, with the gate's `log`: a validator's defect, a host fault,
/// a red main, a scenario this host cannot judge; None for no such fact.
pub(super) fn host_fact(file: &str, log: String) -> Option<GateFailure> {
    if let Some((scenario, runs, reason, defects)) = validator_defect(file) {
        return Some(GateFailure::ValidatorDefect {
            scenario,
            runs,
            reason,
            defects,
            log,
        });
    }
    if let Some(GateFailure::HostFault {
        scenario,
        on,
        runs,
        reason,
        tree,
        ..
    }) = host_fault(file)
    {
        return Some(GateFailure::HostFault {
            scenario,
            on,
            runs,
            reason,
            tree,
            log,
        });
    }
    if let Some((scenario, runs, failures)) = main_red(file) {
        return Some(GateFailure::MainRed {
            scenario,
            runs,
            failures,
            log,
        });
    }
    cannot_judge(file).map(|(scenario, load_sensitive)| GateFailure::CannotJudge {
        scenario,
        log,
        load_sensitive,
    })
}

/// The evidence of a gate's host fault that is a validator's defect: a
/// regression failing on the candidate and on the base, run again now
/// (scripts/rsi/gate.sh, "Three classes of a failing regression").
pub(crate) const VALIDATOR_DEFECT: &str = "validator_defect";

/// The validator-defect fact of a verdict file: a host fault `on`
/// `candidate and base` with the evidence [`VALIDATOR_DEFECT`] and at least
/// one scenario in `validator_defects`, no verdict: `(scenario, runs,
/// reason, defects)`. Without the list it is no validator defect, and is
/// read as the host fault it otherwise is.
fn validator_defect(file: &str) -> Option<(String, String, String, Vec<String>)> {
    let line = file.trim();
    if line.contains('\n') {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(line).ok()?;
    if value.get("host_fault")?.as_bool() != Some(true)
        || value.get("verdict").is_some()
        || value.get("on")?.as_str() != Some("candidate and base")
        || value.get("evidence")?.as_str() != Some(VALIDATOR_DEFECT)
    {
        return None;
    }
    let defects = script_names(&value, "validator_defects");
    if defects.is_empty() {
        return None;
    }
    let text = |name: &str| value.get(name)?.as_str().map(str::to_string);
    let scenario = text("scenario").filter(|scenario| !scenario.is_empty())?;
    Some((
        scenario,
        text("runs").unwrap_or_default(),
        text("reason").unwrap_or_default(),
        defects,
    ))
}

/// The host-fault fact of a verdict file: one JSON line with `host_fault`
/// true, a scenario, where it failed (`base`, `candidate and base`,
/// `sandbox` with the evidence [`SANDBOX_NEVER_STARTED`], or `test server`
/// with the evidence [`TEST_SERVER_NEVER_STARTED`] and a start of `gate` or
/// `candidate`), its runs and a reason, and no verdict. Its `log` is left
/// empty.
fn host_fault(file: &str) -> Option<GateFailure> {
    let line = file.trim();
    if line.contains('\n') {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(line).ok()?;
    if value.get("host_fault")?.as_bool() != Some(true) || value.get("verdict").is_some() {
        return None;
    }
    let text = |name: &str| value.get(name)?.as_str().map(str::to_string);
    let scenario = text("scenario").filter(|scenario| !scenario.is_empty())?;
    // `sandbox`: a sandbox that never started its command (gate.sh "A
    // sandbox that never started its command"), believed only with its
    // evidence and the tree it never started in.
    let tree = text("tree").as_deref().and_then(SandboxTree::parse);
    let on = text("on").filter(|on| {
        on == "base"
            || on == "candidate and base"
            || (on == "sandbox"
                && text("evidence").as_deref() == Some(SANDBOX_NEVER_STARTED)
                && tree.is_some())
            || (on == "test server"
                && text("evidence").as_deref() == Some(TEST_SERVER_NEVER_STARTED)
                && matches!(tree, Some(SandboxTree::Gate | SandboxTree::Candidate)))
    })?;
    let tree = tree.filter(|_| on == "sandbox" || on == "test server");
    Some(GateFailure::HostFault {
        scenario,
        on,
        runs: text("runs").unwrap_or_default(),
        reason: text("reason").unwrap_or_default(),
        tree,
        log: String::new(),
    })
}

/// The red-main fact of a verdict file: one JSON line with `host_fault`
/// true, `on` `main`, a check's name, its runs and at least one failure
/// (`{"test","message"}`, a test named), and no verdict: `(scenario, runs,
/// failures)`.
fn main_red(file: &str) -> Option<(String, String, Vec<RedFailure>)> {
    let line = file.trim();
    if line.contains('\n') {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(line).ok()?;
    if value.get("host_fault")?.as_bool() != Some(true)
        || value.get("verdict").is_some()
        || value.get("on")?.as_str() != Some("main")
    {
        return None;
    }
    let scenario = value
        .get("scenario")?
        .as_str()
        .filter(|name| is_check_name(name))?
        .to_string();
    let failures: Vec<RedFailure> = value
        .get("failures")?
        .as_array()?
        .iter()
        .filter_map(|failure| {
            let test = failure.get("test")?.as_str()?.trim();
            (!test.is_empty()).then(|| RedFailure {
                test: test.to_string(),
                message: failure
                    .get("message")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            })
        })
        .collect();
    if failures.is_empty() {
        return None;
    }
    let runs = value
        .get("runs")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_string();
    Some((scenario, runs, failures))
}

/// The cannot-judge fact of a verdict file: one JSON line with
/// `cannot_judge` true, a scenario, and no verdict. Exit 6 is the host-fault
/// exit too ([`host_fault`] above); the fact's key says which one this is.
fn cannot_judge(file: &str) -> Option<(String, Vec<String>)> {
    let line = file.trim();
    if line.contains('\n') {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(line).ok()?;
    if value.get("cannot_judge")?.as_bool() != Some(true) || value.get("verdict").is_some() {
        return None;
    }
    let scenario = value.get("scenario")?.as_str()?;
    (!scenario.is_empty() && !scenario.contains(|c: char| c.is_whitespace() || c == '|'))
        .then(|| (scenario.to_string(), load_sensitive(&value)))
}

/// The scenarios a cannot_judge fact names `load_sensitive` (each entry's
/// `scenario`, a scenario file name; anything else is dropped).
fn load_sensitive(value: &serde_json::Value) -> Vec<String> {
    value
        .get("load_sensitive")
        .and_then(serde_json::Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| entry.get("scenario")?.as_str())
                .filter(|name| is_scenario_name(name))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}
