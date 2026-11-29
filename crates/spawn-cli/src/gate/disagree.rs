//! A base that disagreed with itself, as the gate's own pair of lines says
//! it ([`base_disagrees`]).

/// The gate's `| gate time:` line, one of the two it may end a
/// base-disagreement with.
const GATE_TIME_LINE: &str = "| gate time:";

/// The gate's `| base runs:` line (scripts/rsi/gate.sh's `phase_time`), the
/// other one: a gate run at 2026-11-08 05:02 printed it after the pair and
/// before the timing line, where the 2026-11-06 14:43 one printed none, so
/// both shapes are the gate's own.
const BASE_RUNS_LINE: &str = "| base runs:";

/// The tail of a base run's `exited` line
/// (`| <name> exited 1, then 0 on the base: …`).
const BASE_EXITED_TAIL: &str = " exited 1, then 0 on the base";

/// The rest of the gate's `exited` line, after the scenario's name.
const BASE_EXITED_SAID: &str = ": a harness error, not a verdict; the gate aborts";

/// The head of the stage line the gate closes a disagreeing base with.
const BASE_STAGE_HEAD: &str = "| stage gate aborted ";

/// The rest of that stage line, after its milliseconds and `base: <name>`.
const BASE_STAGE_SAID: &str = " again (unsolved needs two runs that agree)";

/// A base that disagreed with itself, as the gate's own pair of lines says
/// it: the scenario and, when the gate printed its `| gate time:` line, the
/// setup's seconds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BaseDisagrees {
    pub(crate) scenario: String,
    pub(crate) setup_s: Option<u64>,
}

/// Read the gate's own account of a base that disagreed with itself from
/// its stdout: the last two lines before the gate's own trailing ones are
/// its pair (`| <name> exited 1, then 0 on the base: …`, then `| stage gate
/// aborted <ms>ms base: <name> again (…)`), with the same `<name>` in both,
/// a scenario's file name (no space, no `|`), optionally followed by its
/// `| base runs:` line and its `| gate time:` line (the gate's own trailing
/// lines, the timing one read for the setup) and nothing else. Anywhere else
/// in the log, with another prefix (`| | …`: a nested gate's line, prefixed
/// again), with other exits, or with anything after the pair it says
/// nothing.
pub(super) fn base_disagrees(stdout: &str) -> Option<BaseDisagrees> {
    let mut lines: Vec<&str> = stdout.lines().collect();
    while lines.last().is_some_and(|line| line.trim().is_empty()) {
        lines.pop();
    }
    let mut setup_s = None;
    while let Some(line) = lines.last() {
        if line.starts_with(BASE_RUNS_LINE) {
            lines.pop();
        } else if let Some(times) = line.strip_prefix(GATE_TIME_LINE) {
            setup_s = setup_seconds(times);
            lines.pop();
        } else {
            break;
        }
    }
    let stage = lines.pop()?;
    let exited = lines.pop()?;
    let name = exited
        .strip_prefix("| ")?
        .strip_suffix(BASE_EXITED_SAID)?
        .strip_suffix(BASE_EXITED_TAIL)?;
    let scenario = name
        .chars()
        .all(|char| !char.is_whitespace() && char != '|')
        .then_some(name)?;
    if scenario.is_empty() {
        return None;
    }
    let (millis, rest) = stage.strip_prefix(BASE_STAGE_HEAD)?.split_once("ms ")?;
    if millis.is_empty() || !millis.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let staged = rest.strip_prefix("base: ")?.strip_suffix(BASE_STAGE_SAID)?;
    (staged == scenario).then(|| BaseDisagrees {
        scenario: scenario.to_string(),
        setup_s,
    })
}

/// The whole seconds of `setup <n> s` in the gate's `| gate time:` line.
fn setup_seconds(times: &str) -> Option<u64> {
    let (_, after) = times.split_once("setup ")?;
    let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}
