//! A pane's tail as evidence: the redacted excerpt ([`format_pane_tail_excerpt`])
//! and the merge of two screen witnesses.

use crate::driver::AgentDriver;
use crate::port::{AgentReading, AgentStatus};
use crate::screen::ScreenState;

/// How many non-empty lines of the last pane a failed ready wait quotes.
const PANE_TAIL_EXCERPT_LINES: usize = 6;

/// The longest quote of that pane, in bytes, its `...` included.
pub(super) const PANE_TAIL_EXCERPT_MAX_BYTES: usize = 400;

/// What a TUI draws rules and boxes with. A line made only of these (at
/// least 3, spaces aside) is decoration, not text: a 120-column border of
/// `─` alone would cost 360 of the excerpt's bytes.
const PANE_RULE_CHARS: [char; 23] = [
    '\u{2500}', '\u{2501}', '\u{2550}', '-', '_', '=', '*', '\u{b7}', '\u{2502}', '\u{2503}',
    '\u{2551}', '\u{256d}', '\u{256e}', '\u{2570}', '\u{256f}', '\u{250c}', '\u{2510}', '\u{2514}',
    '\u{2518}', '\u{2554}', '\u{2557}', '\u{255a}', '\u{255d}',
];

/// A box's side borders (`│`, `┃`, `║`), trimmed from both ends of a line.
const PANE_SIDE_BORDERS: [char; 3] = ['\u{2502}', '\u{2503}', '\u{2551}'];

/// Horizontal box-drawing characters (`─`, `━`, `═`): a run of more than 3
/// of one inside a line is kept as 3.
const PANE_RUN_CHARS: [char; 3] = ['\u{2500}', '\u{2501}', '\u{2550}'];

/// What the host's agent reading ([`AgentReading`]) and the driver's own
/// reading of the pane make together ([`Bridge::follow_screen`](super::state::Bridge::follow_screen)).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Merged {
    /// Both witnesses say this: a fact at once, without the second capture
    /// a reading alone needs.
    Agrees(ScreenState, String),
    /// They do not agree, or the host cannot tell: the screen goes by the
    /// driver's readings alone, two in a row, as without a host reading.
    Own,
    /// The host sees no agent in the pane: the engine may have exited (its
    /// exit status says), and the screen goes by the driver's readings.
    Gone,
    /// The host sees another agent than the engine's in its pane: nothing
    /// is known, and nothing is recorded.
    Foreign,
}

/// The two witnesses of an engine's screen, merged. The host's reading
/// never decides alone what the driver reads otherwise, and a state is
/// taken at once only where both agree:
///
/// - `working` with the driver reading a running turn (or nothing it
///   knows): [`ScreenState::Busy`];
/// - `blocked` by a rule that saw a dialog on screen, with the driver
///   reading a dialog (or nothing it knows): [`ScreenState::Permission`];
/// - `idle` with the driver reading its prompt (a positive reading: the
///   host's idle is often its fallback, for any screen no rule matched, so
///   an unknown popup is never taken for a prompt): the driver's state;
/// - anything else, `unknown` included: the driver's own readings.
pub(super) fn merge_witness(
    driver: &dyn AgentDriver,
    witness: &AgentReading,
    reading: &crate::screen::ScreenReading,
) -> Merged {
    let Some(agent) = witness.agent.as_deref() else {
        return Merged::Gone;
    };
    if agent != driver.id() {
        return Merged::Foreign;
    }
    let said = |what: &str| {
        let rule = witness
            .rule
            .as_deref()
            .map_or_else(String::new, |rule| format!(" ({rule})"));
        format!("herdr {agent}: {what}{rule}")
    };
    match (witness.status, reading.state) {
        (AgentStatus::Working, ScreenState::Busy) => {
            Merged::Agrees(ScreenState::Busy, reading.evidence.clone())
        }
        (AgentStatus::Working, ScreenState::Unknown) => {
            Merged::Agrees(ScreenState::Busy, said("working"))
        }
        (AgentStatus::Blocked, ScreenState::Permission)
            if witness.rule.is_some() && witness.blocker_visible =>
        {
            Merged::Agrees(ScreenState::Permission, reading.evidence.clone())
        }
        (AgentStatus::Blocked, ScreenState::Unknown)
            if witness.rule.is_some() && witness.blocker_visible =>
        {
            Merged::Agrees(ScreenState::Permission, said("blocked"))
        }
        (AgentStatus::Idle, state) if state.accepts_input() => {
            Merged::Agrees(state, reading.evidence.clone())
        }
        _ => Merged::Own,
    }
}

/// The tail of `pane` as one bounded line for a failed ready wait's error,
/// or `None` when it holds no text. Credentials go first
/// ([`crate::redact::redact`]: Claude Code's API-key dialog prints part of
/// the key, and this text reaches the log). Each line then has its control
/// characters made spaces, its runs of whitespace made one space, its box
/// side borders trimmed and its runs of `─`, `━` or `═` kept to 3; a line
/// left empty, or made only of rule characters ([`PANE_RULE_CHARS`]), is
/// dropped. The last [`PANE_TAIL_EXCERPT_LINES`] lines left are joined with
/// ` | `. Past [`PANE_TAIL_EXCERPT_MAX_BYTES`] the front is cut, on a
/// character boundary and marked `...`: the bottom of the pane (a dialog's
/// question and its choices) is what the reader needs.
pub(super) fn format_pane_tail_excerpt(pane: &str) -> Option<String> {
    let clean = crate::redact::redact(pane);
    let lines: Vec<String> = clean
        .lines()
        .map(clean_pane_line)
        .filter(|line| !line.is_empty() && !is_pane_rule(line))
        .collect();
    if lines.is_empty() {
        return None;
    }
    let joined = lines[lines.len().saturating_sub(PANE_TAIL_EXCERPT_LINES)..].join(" | ");
    if joined.len() <= PANE_TAIL_EXCERPT_MAX_BYTES {
        return Some(joined);
    }
    let mut start = joined.len() - (PANE_TAIL_EXCERPT_MAX_BYTES - "...".len());
    while !joined.is_char_boundary(start) {
        start += 1;
    }
    Some(format!("...{}", &joined[start..]))
}

/// One pane line for [`format_pane_tail_excerpt`]: control characters
/// made spaces, runs of whitespace made one space, box side borders trimmed
/// from both ends, and a run of more than 3 of one of [`PANE_RUN_CHARS`]
/// kept as 3.
fn clean_pane_line(line: &str) -> String {
    let flat: String = line
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let words = flat.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = words.trim_matches(|c: char| c.is_whitespace() || PANE_SIDE_BORDERS.contains(&c));
    let mut out = String::with_capacity(trimmed.len());
    let mut previous = None;
    let mut run = 0;
    for c in trimmed.chars() {
        run = if previous == Some(c) { run + 1 } else { 1 };
        previous = Some(c);
        if run <= 3 || !PANE_RUN_CHARS.contains(&c) {
            out.push(c);
        }
    }
    out
}

/// Whether a cleaned pane line is a rule or a box border: at least 3
/// characters besides spaces, every one of them in [`PANE_RULE_CHARS`].
/// `--help`, `-1` or `2. No` hold other characters and stay.
fn is_pane_rule(line: &str) -> bool {
    let mut marks = line.chars().filter(|c| !c.is_whitespace());
    let mut count = 0;
    marks.all(|c| {
        count += 1;
        PANE_RULE_CHARS.contains(&c)
    }) && count >= 3
}
