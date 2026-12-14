//! A pane's tail as evidence: the redacted excerpt ([`format_pane_tail_excerpt`])

use crate::driver::AgentDriver;
use crate::port::{AgentReading, AgentStatus};
use crate::screen::ScreenState;

const PANE_TAIL_EXCERPT_LINES: usize = 6;

pub(super) const PANE_TAIL_EXCERPT_MAX_BYTES: usize = 400;

const PANE_RULE_CHARS: [char; 23] = [
    '\u{2500}', '\u{2501}', '\u{2550}', '-', '_', '=', '*', '\u{b7}', '\u{2502}', '\u{2503}',
    '\u{2551}', '\u{256d}', '\u{256e}', '\u{2570}', '\u{256f}', '\u{250c}', '\u{2510}', '\u{2514}',
    '\u{2518}', '\u{2554}', '\u{2557}', '\u{255a}', '\u{255d}',
];

const PANE_SIDE_BORDERS: [char; 3] = ['\u{2502}', '\u{2503}', '\u{2551}'];

const PANE_RUN_CHARS: [char; 3] = ['\u{2500}', '\u{2501}', '\u{2550}'];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Merged {
    /// Both witnesses say this: a fact at once, without the second capture
    Agrees(ScreenState, String),
    /// They do not agree, or the host cannot tell: the screen goes by the
    Own,
    /// The host sees no agent in the pane: the engine may have exited (its
    Gone,
    /// The host sees another agent than the engine's in its pane: nothing
    Foreign,
}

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

fn is_pane_rule(line: &str) -> bool {
    let mut marks = line.chars().filter(|c| !c.is_whitespace());
    let mut count = 0;
    marks.all(|c| {
        count += 1;
        PANE_RULE_CHARS.contains(&c)
    }) && count >= 3
}
