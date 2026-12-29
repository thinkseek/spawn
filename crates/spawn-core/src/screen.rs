//! Reading the tail of a Claude Code pane.

use std::borrow::Cow;

use serde::{Deserialize, Serialize};

/// Lines kept from the bottom of the pane.
pub const TAIL_LINES: usize = 40;

const ACTIVITY_LINES: usize = 3;

const PROMPTS: [char; 2] = ['❯', '$'];

const SPINNERS: [char; 8] = ['✻', '✽', '✳', '✢', '✶', '✷', '✸', '✹'];

const FINISHED: &str = "· done";

const SCREEN_READER_BUSY: [&str; 4] = [
    "Running…",
    "Nucleating…",
    "ctrl+x ctrl+s to send now",
    "(ctrl+b ctrl+b",
];

const STATUS_HINTS: [&str; 3] = [
    "bypass permissions",
    "shift+tab to cycle",
    "? for shortcuts",
];

const SPEAKERS: [&str; 4] = ["you:", "claude:", "tool:", "tool error:"];

/// Claude Code renders dim placeholder hints inside an empty input box (e.g.
/// after an upstream 429/API error). They are not user drafts and must still
/// classify as `ScreenState::Ready` so input delivery does not stall forever.
const CLAUDE_PROMPT_PLACEHOLDERS: [&str; 1] = ["Send a message to try again"];

fn is_claude_prompt_placeholder(body: &str) -> bool {
    let trimmed = body.trim();
    CLAUDE_PROMPT_PLACEHOLDERS
        .iter()
        .any(|hint| trimmed.eq_ignore_ascii_case(hint))
}

/// What the pane shows right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScreenState {
    /// Input box is empty and no turn runs. Text can be typed safely.
    Ready,
    /// Input box holds text that was not submitted.
    Drafted,
    /// A turn is running. Text typed now would corrupt the prompt.
    Busy,
    /// A permission dialog waits for an answer.
    Permission,
    /// The engine printed an error at the tail.
    Error,
    /// The tail does not match a known layout.
    Unknown,
}

impl ScreenState {
    /// Whether the pane accepts typed text. A finished turn shows `Ready`;
    pub fn accepts_input(self) -> bool {
        matches!(self, Self::Ready | Self::Error)
    }
}

/// Parsed pane tail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenReading {
    /// Detected state.
    pub state: ScreenState,
    /// Trimmed line that decided the state.
    pub evidence: String,
}

impl ScreenReading {
    fn new(state: ScreenState, evidence: &str) -> Self {
        let text: String = evidence.trim().chars().take(200).collect();
        Self {
            state,
            evidence: text,
        }
    }

    /// Unknown with no evidence.
    pub fn unknown() -> Self {
        Self::new(ScreenState::Unknown, "")
    }
}

pub(crate) enum AnsiEvent<'a> {
    Sgr(&'a str),
    Char(char),
}

/// Whether every byte before the final `m` is a valid CSI parameter byte.
pub(crate) fn is_valid_sgr_params(params: &str) -> bool {
    params.bytes().all(|b| (0x30..=0x3f).contains(&b))
}

type CharCursor<'a> = std::iter::Peekable<std::str::CharIndices<'a>>;

const ESC: char = '\u{1b}';
const BEL: char = '\u{7}';
const C1_ST: char = '\u{9c}';
const C1_DCS: char = '\u{90}';
const C1_SOS: char = '\u{98}';
const C1_OSC: char = '\u{9d}';
const C1_PM: char = '\u{9e}';
const C1_APC: char = '\u{9f}';

fn consume_string_until_st(chars: &mut CharCursor<'_>) {
    while let Some((_, next)) = chars.next() {
        if next == C1_ST {
            return;
        }
        if next == ESC && chars.next_if(|&(_, n)| n == '\\').is_some() {
            return;
        }
    }
}

fn consume_osc(chars: &mut CharCursor<'_>) {
    while let Some((_, next)) = chars.next() {
        if next == BEL || next == C1_ST {
            return;
        }
        if next == ESC && chars.next_if(|&(_, n)| n == '\\').is_some() {
            return;
        }
    }
}

fn consume_csi<'a>(raw: &'a str, chars: &mut CharCursor<'a>) -> Option<&'a str> {
    let start = chars.peek().map_or(raw.len(), |&(at, _)| at);
    let mut valid = true;
    let mut intermediates = false;
    let mut end = start;
    let mut final_byte = None;
    for (at, ch) in chars.by_ref() {
        if ('\u{40}'..='\u{7e}').contains(&ch) {
            end = at;
            final_byte = Some(ch);
            break;
        }
        if ('\u{30}'..='\u{3f}').contains(&ch) {
            if intermediates {
                valid = false;
            }
        } else if ('\u{20}'..='\u{2f}').contains(&ch) {
            intermediates = true;
        } else {
            valid = false;
        }
    }
    (valid && !intermediates && final_byte == Some('m')).then(|| &raw[start..end])
}

/// Walk `raw`, reporting its characters and SGR parameters; other escapes are dropped.
pub(crate) fn scan_ansi<'a>(raw: &'a str, mut on_event: impl FnMut(AnsiEvent<'a>)) {
    let mut chars = raw.char_indices().peekable();
    while let Some((_, character)) = chars.next() {
        if character == ESC {
            match chars.peek().map(|&(_, next)| next) {
                Some('[') => {
                    chars.next();
                    if let Some(params) = consume_csi(raw, &mut chars) {
                        on_event(AnsiEvent::Sgr(params));
                    }
                }
                Some(']') => {
                    chars.next();
                    consume_osc(&mut chars);
                }
                Some('P' | 'X' | '^' | '_') => {
                    chars.next();
                    consume_string_until_st(&mut chars);
                }
                Some(ch) if ('\u{20}'..='\u{2f}').contains(&ch) => {
                    chars.next();
                    while chars
                        .next_if(|&(_, n)| ('\u{20}'..='\u{2f}').contains(&n))
                        .is_some()
                    {}
                    chars.next_if(|&(_, n)| ('\u{30}'..='\u{7e}').contains(&n));
                }
                Some(ch) if ('\u{30}'..='\u{7e}').contains(&ch) => {
                    chars.next();
                }
                _ => {}
            }
            continue;
        }
        if character == C1_ST {
            continue;
        }
        if matches!(character, C1_DCS | C1_SOS | C1_PM | C1_APC) {
            consume_string_until_st(&mut chars);
            continue;
        }
        if character == C1_OSC {
            consume_osc(&mut chars);
            continue;
        }
        on_event(AnsiEvent::Char(character));
    }
}

/// `text` without escape sequences; borrowed when it holds none.
pub(crate) fn strip_ansi(text: &str) -> Cow<'_, str> {
    if !text.contains(ESC) && !text.chars().any(|c| ('\u{80}'..='\u{9f}').contains(&c)) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    scan_ansi(text, |event| {
        if let AnsiEvent::Char(character) = event {
            out.push(character);
        }
    });
    Cow::Owned(out)
}

/// The last [`TAIL_LINES`] stripped rows `keep` accepts, ending at the last non-blank one.
fn tail_window(pane: &str, keep: impl Fn(&str) -> bool) -> Vec<Cow<'_, str>> {
    let mut tail: Vec<Cow<'_, str>> = pane
        .lines()
        .rev()
        .map(strip_ansi)
        .filter(|line| keep(line))
        .skip_while(|line| line.trim().is_empty())
        .take(TAIL_LINES)
        .collect();
    tail.reverse();
    tail
}

/// The non-blank rows of [`tail_window`], right-trimmed.
pub(crate) fn tail_lines(pane: &str, keep: impl Fn(&str) -> bool) -> Vec<String> {
    tail_window(pane, keep)
        .iter()
        .map(|line| line.trim_end())
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

fn is_rule(line: &str) -> bool {
    let trimmed = line.trim();
    !trimmed.is_empty()
        && trimmed
            .chars()
            .all(|character| matches!(character, '─' | '━' | '═' | '╌' | '-' | '—' | '·' | ' '))
}

fn prompt_body(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    for marker in PROMPTS {
        let Some(rest) = trimmed.strip_prefix(marker) else {
            continue;
        };
        if rest.is_empty() || rest.starts_with(char::is_whitespace) {
            return Some(rest.trim());
        }
    }
    None
}

fn is_choice_line(text: &str) -> bool {
    let first = text.split('.').next().unwrap_or("");
    !first.is_empty() && first.chars().all(|character| character.is_ascii_digit())
}

fn is_status(line: &str) -> bool {
    let trimmed = line.trim();
    if STATUS_HINTS.iter().any(|hint| trimmed.contains(hint)) {
        return true;
    }
    trimmed
        .split_once(" · ")
        .is_some_and(|(model, _)| !model.is_empty() && !model.contains(char::is_whitespace))
}

fn is_mode_tag(line: &str) -> bool {
    let trimmed = line.trim();
    !trimmed.is_empty()
        && trimmed
            .chars()
            .all(|character| character.is_ascii_lowercase())
}

fn spinner_word(line: &str) -> bool {
    let Some((word, rest)) = line.split_once('…') else {
        return false;
    };
    let rest = rest.trim();
    word.starts_with(char::is_alphabetic)
        && word
            .chars()
            .all(|character| character.is_alphabetic() || matches!(character, '\'' | '’' | '-'))
        && (rest.is_empty() || rest.starts_with('('))
}

const INTERRUPT_HINT: &str = "esc to interrupt";

fn busy_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.contains(INTERRUPT_HINT)
        || SCREEN_READER_BUSY
            .iter()
            .any(|marker| trimmed.contains(marker))
        || spinner_word(trimmed)
    {
        return true;
    }
    let mut chars = trimmed.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    SPINNERS.contains(&first) && (trimmed.contains('…') || trimmed.contains(" for "))
}

fn error_line(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.starts_with("API Error") || (trimmed.starts_with('⎿') && trimmed.contains("hook error"))
}

fn activity_region<'a>(tail: &[&'a str], index: usize) -> Vec<&'a str> {
    let above: Vec<&str> = tail[..index]
        .iter()
        .copied()
        .filter(|line| !is_rule(line) && !line.trim().is_empty())
        .collect();
    let mut end = above.len();
    let mut region = Vec::new();
    let mut tags = true;
    while end > 0 {
        let line = above[end - 1];
        if tags && is_mode_tag(line) {
            end -= 1;
        } else if is_status(line) {
            if line.contains(INTERRUPT_HINT) {
                region.push(line);
            }
            tags = false;
            end -= 1;
        } else {
            break;
        }
    }
    let hints = region.len();
    for line in above[..end].iter().rev() {
        let trimmed = line.trim();
        if region.len() - hints == ACTIVITY_LINES
            || trimmed.contains(FINISHED)
            || SPEAKERS.iter().any(|speaker| trimmed.starts_with(speaker))
        {
            break;
        }
        region.push(*line);
    }
    region
}

fn finished_line<'a>(tail: &[&'a str], index: usize) -> Option<&'a str> {
    let line = tail[..index]
        .iter()
        .rev()
        .copied()
        .filter(|line| !is_rule(line) && !line.trim().is_empty())
        .find(|line| !is_status(line) && !is_mode_tag(line))?;
    let trimmed = line.trim();
    (trimmed.starts_with(SPINNERS) && trimmed.contains(FINISHED)).then_some(trimmed)
}

fn shows_background_shells(evidence: &str) -> bool {
    let trimmed = evidence.trim();
    trimmed.starts_with(SPINNERS)
        && trimmed.contains(FINISHED)
        && (trimmed.contains("shells still running") || trimmed.contains("shell still running"))
}

const TRUST_FOOTER: [&str; 4] = [
    "y. Yes, I trust this folder",
    "n. No, exit",
    "Enter y/n:",
    "Enter to confirm · Esc to cancel",
];

/// Keys that accept the legacy screen-reader trust dialog.
pub const TRUST_KEYS: [&str; 2] = ["y", "Enter"];

const NATIVE_TRUST_DOWN_KEYS: [&str; 2] = ["Down", "Enter"];
const NATIVE_TRUST_UP_KEYS: [&str; 2] = ["Up", "Enter"];
const NATIVE_TRUST_ENTER_KEYS: [&str; 1] = ["Enter"];

fn is_legacy_trust_dialog(lines: &[&str]) -> bool {
    lines.len() >= TRUST_FOOTER.len() && lines[lines.len() - TRUST_FOOTER.len()..] == TRUST_FOOTER
}

fn parse_trust_option(line: &str) -> (bool, String) {
    let trimmed = line.trim();
    let (selected, rest) = match trimmed.strip_prefix('❯') {
        Some(rest) if rest.is_empty() || rest.starts_with(char::is_whitespace) => {
            (true, rest.trim())
        }
        _ => (false, trimmed),
    };
    let label = match rest.split_once('.') {
        Some((num, after)) if !num.is_empty() && num.chars().all(|c| c.is_ascii_digit()) => {
            after.trim()
        }
        _ => rest,
    };
    (selected, label.to_lowercase())
}

fn tail_non_empty_with_footer<'a>(tail: &[&'a str]) -> Option<(Vec<(usize, &'a str)>, usize)> {
    let non_empty: Vec<(usize, &str)> = tail
        .iter()
        .enumerate()
        .filter_map(|(idx, line)| {
            let trimmed = line.trim();
            (!trimmed.is_empty()).then_some((idx, trimmed))
        })
        .collect();
    let footer_pos = match non_empty.last() {
        Some(&(_, last)) if is_rule(last) => non_empty.len().checked_sub(2)?,
        Some(_) => non_empty.len() - 1,
        None => return None,
    };
    Some((non_empty, footer_pos))
}

fn native_trust_dialog(tail: &[&str]) -> Option<(usize, &'static [&'static str])> {
    let (non_empty, footer_pos) = tail_non_empty_with_footer(tail)?;
    let footer = non_empty[footer_pos].1;
    let footer_lower = footer.to_lowercase();
    if footer.len() > 80
        || !footer_lower.contains("enter to confirm")
        || !footer_lower.contains("esc to cancel")
    {
        return None;
    }
    let options_start = footer_pos.saturating_sub(4);
    let mut yes_pos: Option<(usize, usize, bool)> = None;
    let mut no_pos: Option<(usize, usize, bool)> = None;
    for (rel, &(orig_idx, line)) in non_empty[options_start..footer_pos].iter().enumerate() {
        let (selected, label) = parse_trust_option(line);
        if label == "yes, i trust this folder" {
            yes_pos = Some((rel, orig_idx, selected));
        } else if label == "no, exit" {
            no_pos = Some((rel, orig_idx, selected));
        }
    }
    let (yes_rel, yes_orig, yes_selected) = yes_pos?;
    let (start_orig, keys) = match (yes_selected, no_pos) {
        (true, Some((_, no_orig, false))) => (yes_orig.min(no_orig), &NATIVE_TRUST_ENTER_KEYS[..]),
        (true, None) => (yes_orig, &NATIVE_TRUST_ENTER_KEYS[..]),
        (false, Some((no_rel, no_orig, true))) if yes_rel == no_rel + 1 => {
            (no_orig, &NATIVE_TRUST_DOWN_KEYS[..])
        }
        (false, Some((no_rel, _, true))) if no_rel == yes_rel + 1 => {
            (yes_orig, &NATIVE_TRUST_UP_KEYS[..])
        }
        _ => return None,
    };
    Some((start_orig, keys))
}

fn native_startup_modal(tail: &[&str]) -> Option<(usize, &'static [&'static str])> {
    let (non_empty, footer_pos) = tail_non_empty_with_footer(tail)?;
    let footer = non_empty[footer_pos].1;
    let footer_lower = footer.to_lowercase();
    if footer.len() > 80
        || !footer_lower.contains("enter to confirm")
        || !footer_lower.contains("esc to close")
    {
        return None;
    }
    let options_start = footer_pos.saturating_sub(6);
    let selected_orig =
        non_empty[options_start..footer_pos]
            .iter()
            .find_map(|&(orig_idx, line)| {
                let (selected, label) = parse_trust_option(line);
                (selected && !label.is_empty()).then_some(orig_idx)
            })?;
    let body_start = footer_pos.saturating_sub(14);
    let mentions_compact = non_empty[body_start..footer_pos].iter().any(|&(_, line)| {
        let lower = line.to_lowercase();
        lower.contains("compact") || lower.contains("apply (all models)")
    });
    mentions_compact.then_some((selected_orig, &NATIVE_TRUST_ENTER_KEYS[..]))
}

fn native_claude_startup_dialog(tail: &[&str]) -> Option<(usize, &'static [&'static str])> {
    native_trust_dialog(tail).or_else(|| native_startup_modal(tail))
}

/// Keys that accept Claude Code's startup workspace trust dialog or one-time
/// startup announcement modal (legacy screen-reader or native TUI), if shown.
pub fn claude_trust_answer(pane: &str) -> Option<&'static [&'static str]> {
    let mut lines: Vec<String> = pane
        .lines()
        .rev()
        .map(|line| strip_ansi(line).trim().to_string())
        .filter(|line| !line.is_empty())
        .take(TAIL_LINES)
        .collect();
    lines.reverse();
    let tail: Vec<&str> = lines.iter().map(String::as_str).collect();
    if is_legacy_trust_dialog(&tail) {
        return Some(&TRUST_KEYS);
    }
    native_claude_startup_dialog(&tail).map(|(_, keys)| keys)
}

/// Whether the pane ends with the workspace trust dialog.
pub fn is_trust_dialog(pane: &str) -> bool {
    claude_trust_answer(pane).is_some()
}

const CHOICE_FOOTER_START: &str = "Select with numbers [";

const CHOICE_FOOTER_END: &str = "]. Then Enter to submit or Escape to cancel:";

const CHOICE_CANCEL_HINT: &str = "Esc to cancel";

fn choice_footer_line(line: &str) -> bool {
    let Some(rest) = line.trim().strip_prefix(CHOICE_FOOTER_START) else {
        return false;
    };
    let Some((range, after)) = rest.split_once(CHOICE_FOOTER_END) else {
        return false;
    };
    let after = after.trim();
    !range.trim().is_empty()
        && !range.contains(']')
        && (after.is_empty() || after.contains(CHOICE_CANCEL_HINT))
}

fn choice_footer<S: AsRef<str>>(rows_up: impl Iterator<Item = S>) -> Option<S> {
    let mut rows = rows_up.filter(|line| !line.as_ref().trim().is_empty());
    let last = rows.next()?;
    if choice_footer_line(last.as_ref()) {
        return Some(last);
    }
    let above = rows.next()?;
    let hint = last.as_ref().trim();
    (hint.contains(CHOICE_CANCEL_HINT) && hint.len() <= 80 && choice_footer_line(above.as_ref()))
        .then_some(above)
}

/// Whether the pane ends with the choice footer of a question or a
pub fn is_choice_footer(pane: &str) -> bool {
    choice_footer(pane.lines().rev().map(strip_ansi)).is_some()
}

/// Parse the pane tail.
pub fn read_claude_screen(pane: &str) -> ScreenReading {
    let stripped = tail_window(pane, |_| true);
    let tail: Vec<&str> = stripped.iter().map(AsRef::as_ref).collect();
    if tail.is_empty() {
        return ScreenReading::unknown();
    }

    if let Some(footer) = choice_footer(tail.iter().rev().copied()) {
        return ScreenReading::new(ScreenState::Permission, footer);
    }

    let search_end = native_claude_startup_dialog(&tail).map_or(tail.len(), |(start, _)| start);
    let prompt_index = tail[..search_end]
        .iter()
        .rposition(|line| prompt_body(line).is_some());
    let Some(index) = prompt_index else {
        return ScreenReading::unknown();
    };
    let prompt = tail[index];

    if let Some(body) = prompt_body(prompt)
        && is_choice_line(body)
    {
        return ScreenReading::new(ScreenState::Permission, prompt);
    }

    let region = activity_region(&tail, index);
    if let Some(line) = region
        .iter()
        .find(|line| busy_line(line) || error_line(line))
    {
        return if busy_line(line) {
            ScreenReading::new(ScreenState::Busy, line)
        } else {
            ScreenReading::new(ScreenState::Error, line)
        };
    }

    match prompt_body(prompt) {
        Some(body) if body.is_empty() || is_claude_prompt_placeholder(body) => {
            match finished_line(&tail, index).filter(|line| shows_background_shells(line)) {
                Some(line) => ScreenReading::new(ScreenState::Ready, line),
                None => ScreenReading::new(ScreenState::Ready, prompt),
            }
        }
        Some(_) => ScreenReading::new(ScreenState::Drafted, prompt),
        None => ScreenReading::unknown(),
    }
}

const AGY_TRUST: [&str; 3] = [
    "do you trust the contents of this project?",
    "yes, i trust this folder",
    "enter confirm",
];

pub(crate) const AGY_TRUST_KEYS: [&str; 1] = ["Enter"];

pub(crate) fn holds_email(line: &str) -> bool {
    line.split(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | '<' | '>' | ',' | ';'))
        .any(|word| {
            let Some((user, host)) = word.split_once('@') else {
                return false;
            };
            !user.is_empty()
                && host.contains('.')
                && !host.starts_with('.')
                && !host.ends_with('.')
                && host
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
                && host.rsplit('.').next().is_some_and(|tld| {
                    tld.len() >= 2 && tld.chars().all(|c| c.is_ascii_alphabetic())
                })
        })
}

/// The pane without Claude Code's passive auto-updater toast lines
/// (e.g. `✔ Update installed · restart to apply`) which are informational
/// and sit above the ready prompt without blocking input.
pub fn drop_claude_passive_toasts(pane: &str) -> String {
    let mut kept = String::with_capacity(pane.len());
    for line in pane.lines() {
        let lower = strip_ansi(line).to_lowercase();
        if lower.contains("update installed") && lower.contains("restart to apply") {
            continue;
        }
        kept.push_str(line);
        kept.push('\n');
    }
    kept
}

/// The pane without agy's account lines: every line that holds an e-mail
pub fn drop_agy_account_lines(pane: &str) -> String {
    let mut kept = String::with_capacity(pane.len());
    for line in pane.lines() {
        if holds_email(&strip_ansi(line)) {
            continue;
        }
        kept.push_str(line);
        kept.push('\n');
    }
    kept
}

const AGY_UNKNOWN_MODEL: &str = "is not recognized as a known model";

/// agy's unknown-model warning line (`AGY_UNKNOWN_MODEL`), trimmed and
pub fn agy_unknown_model(pane: &str) -> Option<String> {
    pane.lines()
        .map(strip_ansi)
        .filter(|line| !holds_email(line))
        .find(|line| line.to_lowercase().contains(AGY_UNKNOWN_MODEL))
        .map(|line| line.trim().chars().take(200).collect())
}

/// Whether the pane shows agy's workspace trust dialog: its question, its
pub fn is_agy_trust_dialog(pane: &str) -> bool {
    agy_trust_shown(&tail_lines(pane, |_| true))
}

fn agy_trust_shown(lines: &[String]) -> bool {
    let text = lines[lines.len().saturating_sub(8)..]
        .join("\n")
        .to_lowercase();
    AGY_TRUST.iter().all(|part| text.contains(part)) && agy_prompt_box(lines).is_none()
}

fn agy_prompt(line: &str) -> Option<&str> {
    let rest = line.trim().strip_prefix('>')?;
    (rest.is_empty() || rest.starts_with(' ')).then(|| rest.trim())
}

fn agy_mode_placeholder(text: &str) -> bool {
    let Some(described) = text.trim().strip_suffix("(shift+tab to cycle)") else {
        return false;
    };
    let Some((head, description)) = described.split_once(':') else {
        return false;
    };
    let words: Vec<&str> = head.split_whitespace().collect();
    words.len() <= 3
        && words
            .last()
            .is_some_and(|word| word.eq_ignore_ascii_case("mode"))
        && words
            .iter()
            .all(|word| word.chars().all(char::is_alphabetic))
        && words
            .first()
            .is_some_and(|word| word.starts_with(char::is_uppercase))
        && !description.trim().is_empty()
}

const AGY_WRAPPED_LINES: usize = 8;

fn agy_prompt_box(lines: &[String]) -> Option<usize> {
    agy_prompt_span(lines).map(|(at, _)| at)
}

fn agy_prompt_span(lines: &[String]) -> Option<(usize, usize)> {
    (1..lines.len().saturating_sub(1)).rev().find_map(|at| {
        if agy_prompt(&lines[at]).is_none() || !is_rule(&lines[at - 1]) {
            return None;
        }
        let lower = (at + 1..lines.len().min(at + 2 + AGY_WRAPPED_LINES))
            .find(|&below| is_rule(&lines[below]))?;
        Some((at, lower))
    })
}

fn open_work_part(part: &str) -> bool {
    let mut words = part.split_whitespace();
    let (Some(count), Some(noun), None) = (words.next(), words.next(), words.next()) else {
        return false;
    };
    count.parse::<u32>().is_ok_and(|count| count > 0)
        && matches!(
            noun,
            "task" | "tasks" | "task(s)" | "subagent" | "subagents" | "subagent(s)"
        )
}

fn agy_panel_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    !trimmed.is_empty()
        && (trimmed.starts_with('●') || trimmed.starts_with('⎿') || line.starts_with(' '))
}

fn agy_footer_lines(lines: &[String], lower: usize) -> Option<&[String]> {
    let tail = lines.get(lower + 1..)?;
    let is_footer_start = |line: &str| {
        let trimmed = line.trim();
        trimmed.starts_with("esc to cancel") || trimmed.contains("? for shortcuts")
    };
    let start = tail
        .iter()
        .position(|line| !(is_rule(line) || (agy_panel_line(line) && !is_footer_start(line))))?;
    let rest = &tail[start..];
    if rest.is_empty() || rest.iter().any(|line| is_rule(line)) {
        return None;
    }
    if rest.len() == 1 {
        return Some(rest);
    }
    if rest.len() <= 3
        && is_footer_start(&rest[0])
        && rest[1..].iter().all(|line| {
            line.contains('·')
                || line.contains("/tasks")
                || line.split('·').any(|part| open_work_part(part.trim()))
        })
    {
        return Some(rest);
    }
    None
}

fn agy_spinner(line: &str) -> bool {
    let trimmed = line.trim_start();
    let mut chars = trimmed.chars();
    let mut spun = false;
    for character in chars.by_ref() {
        if ('\u{2801}'..='\u{28ff}').contains(&character) {
            spun = true;
        } else {
            return spun && character.is_whitespace() && !chars.as_str().trim().is_empty();
        }
    }
    false
}

/// Parse the tail of an Antigravity CLI (`agy`) pane. Only agy's own UI at
pub fn read_agy_screen(pane: &str) -> ScreenReading {
    let lines = tail_lines(pane, |line| !holds_email(line));
    let Some(last) = lines.last() else {
        return ScreenReading::unknown();
    };
    let bottom = lines[lines.len().saturating_sub(2)..]
        .join("\n")
        .to_lowercase();
    if bottom.contains("navigate") && (bottom.contains("tab amend") || bottom.contains("esc skip"))
    {
        let row = lines[lines.len().saturating_sub(2)..]
            .iter()
            .find(|line| line.to_lowercase().contains("navigate"))
            .unwrap_or(last);
        return ScreenReading::new(ScreenState::Permission, row);
    }
    if agy_trust_shown(&lines) {
        return ScreenReading::unknown();
    }
    let Some((at, lower)) = agy_prompt_span(&lines) else {
        return ScreenReading::unknown();
    };
    let footer_lines = agy_footer_lines(&lines, lower).unwrap_or(&[]);
    let first_footer = footer_lines.first().map(String::as_str).unwrap_or_default();
    if first_footer.trim().starts_with("esc to cancel") {
        return ScreenReading::new(ScreenState::Busy, first_footer);
    }
    if let Some(spinner) = lines[..at.saturating_sub(1)]
        .iter()
        .rev()
        .take(10)
        .find(|line| agy_spinner(line))
    {
        return ScreenReading::new(ScreenState::Busy, spinner);
    }
    if !first_footer.contains("? for shortcuts") {
        return ScreenReading::unknown();
    }
    if let Some(open_line) = footer_lines
        .iter()
        .find(|line| line.split('·').any(|part| open_work_part(part.trim())))
    {
        return ScreenReading::new(ScreenState::Busy, open_line);
    }
    let Some(first_prompt) = agy_prompt(&lines[at]) else {
        return ScreenReading::unknown();
    };
    let combined = std::iter::once(first_prompt.trim())
        .chain(lines[at + 1..lower].iter().map(|l| l.trim()))
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let state = if (lower == at + 1 && first_prompt.is_empty()) || agy_mode_placeholder(&combined) {
        ScreenState::Ready
    } else {
        ScreenState::Drafted
    };
    ScreenReading::new(state, &lines[at])
}

#[cfg(test)]
mod tests {
    use super::{
        AnsiEvent, ScreenState, activity_region, agy_unknown_model, claude_trust_answer,
        drop_agy_account_lines, is_agy_trust_dialog, is_choice_footer, is_trust_dialog,
        prompt_body, read_agy_screen, read_claude_screen, scan_ansi, shows_background_shells,
        spinner_word, strip_ansi,
    };

    const RULE: &str = "────────────────────────────────────────────────────────";
    const BANNER: &str = "      ▄▀▀▄        Antigravity CLI 1.5.14\n     ▀▀▀▀▀▀       someone@example.invalid (Pro)\n    \
                          ▀▀▀▀▀▀▀▀      /tmp/ws/agent_a\n";
    const AGY_TRUST: &str = "Accessing workspace:\n\n/tmp/ws/agent_a\n\n\
                             Do you trust the contents of this project?\n\n\
                             Antigravity CLI requires permission to read, edit, and execute files here.\n\n\
                             > Yes, I trust this folder\n  No, exit\n\n  ↑/↓ Navigate · enter Confirm\n";
    const OPEN_WORK_FOOTER: &str = "? for shortcuts            auto · Gemini 3.8 Flash · low · \
                                    1 subagent(s) · 2 task(s) · /tasks";
    const PANEL: &str = "● Start job A (sleep 25; echo JOB_A_DONE)\n\
                         ● Start job B (sleep 40; echo JOB_B_DONE)\n\
                         ● SSH File Counter (subagent)\n  ⎿ running\n";

    fn idle_with(above: &str, prompt: &str, footer: &str, below: &str) -> String {
        format!("{BANNER}{above}{RULE}\n{prompt}\n{RULE}\n{footer}\n{below}")
    }

    fn with_panel(footer: &str, panel: &str) -> String {
        format!("{BANNER}{RULE}\n>\n{RULE}\n{panel}{RULE}\n{footer}\n")
    }

    #[test]
    fn agy_screen_trust_modes_open_work_dialogs_and_redaction_contract() {
        let pane = "▀▀▀▀▀▀ someone@example.invalid (Pro)\n\u{1b}[33mWarning: model \"gemini-9\" \
                    is not recognized as a known model; using the default\u{1b}[0m\n>\n";
        let warn = agy_unknown_model(pane).expect("warning");
        assert_eq!(
            warn,
            "Warning: model \"gemini-9\" is not recognized as a known model; using the default"
        );
        assert!(!warn.contains('@'));
        assert_eq!(agy_unknown_model("──\n>\n──\n? for shortcuts\n"), None);
        assert_eq!(agy_unknown_model(""), None);

        assert!(is_agy_trust_dialog(AGY_TRUST) && !is_trust_dialog(AGY_TRUST));
        assert_eq!(read_agy_screen(AGY_TRUST).state, ScreenState::Unknown);
        assert!(is_agy_trust_dialog(&format!(
            "{AGY_TRUST}{}",
            "\n".repeat(30)
        )));
        let after = format!("{AGY_TRUST}{}", idle_with("", ">", "? for shortcuts", ""));
        assert!(!is_agy_trust_dialog(&after));
        assert_eq!(read_agy_screen(&after).state, ScreenState::Ready);

        let footer = "? for shortcuts            auto · Gemini 3.8 Flash · low";
        let hint = "> Auto mode: edits & safe commands auto-approved (shift+tab to cycle)";
        let r = read_agy_screen(&idle_with("● Done: wrote the file.\n", hint, footer, ""));
        assert_eq!((r.state, r.evidence.as_str()), (ScreenState::Ready, hint));
        for ready in [
            "> Plan mode: read-only, nothing is changed (shift+tab to cycle)",
            "> Default mode: asks before edits (shift+tab to cycle)",
            "  >   Auto mode: edits & safe commands auto-approved (shift+tab to cycle)  ",
        ] {
            assert_eq!(
                read_agy_screen(&idle_with("", ready, footer, "")).state,
                ScreenState::Ready
            );
        }
        for draft in [
            "> fix the bug",
            "> fix the bug (shift+tab to cycle)",
            "> please explain: what does (shift+tab to cycle) do",
            "> Auto mode: (shift+tab to cycle)",
            "> rm -rf mode: x (shift+tab to cycle)",
            "> Auto mode: edits & safe commands auto-approved",
            &format!("{hint}\n  and more of what was typed"),
        ] {
            assert_eq!(
                read_agy_screen(&idle_with("", draft, footer, "")).state,
                ScreenState::Drafted
            );
        }
        assert_eq!(
            read_agy_screen(&idle_with("", hint, "esc to cancel", "")).state,
            ScreenState::Busy
        );
    }

    #[test]
    fn agy_screen_prompt_states_and_wrapped_draft_contract() {
        for (above, prompt, ftr, want) in [
            ("", ">", "? for shortcuts", ScreenState::Ready),
            (
                "╭──────────────────────────╮\n│ New: Gemini 4 is here    │\n╰──────────────────────────╯\n\
                 ⚠ Warning\n  ⎿  model x is not recognized as a known model. Ignoring the flag.\n",
                ">",
                "? for shortcuts",
                ScreenState::Ready,
            ),
            (
                "",
                "> half a thought",
                "? for shortcuts",
                ScreenState::Drafted,
            ),
            (
                "⠋ Thinking about the change\n",
                ">",
                "esc to cancel",
                ScreenState::Busy,
            ),
            (
                "⠹ Reading files\n",
                ">",
                "? for shortcuts",
                ScreenState::Busy,
            ),
            ("⠿\n", ">", "? for shortcuts", ScreenState::Ready),
            (
                "it said ↑/↓ Navigate · tab Amend\n",
                ">",
                "? for shortcuts",
                ScreenState::Ready,
            ),
            (
                "> do the thing\n  ⎿  Interrupted · What should Antigravity CLI do instead?\n",
                ">",
                "? for shortcuts",
                ScreenState::Ready,
            ),
            (
                "",
                ">\n  wrapped text",
                "? for shortcuts",
                ScreenState::Drafted,
            ),
            ("", "> short", "? for shortcuts", ScreenState::Drafted),
            ("", "> queued\n  more", "esc to cancel", ScreenState::Busy),
        ] {
            assert_eq!(
                read_agy_screen(&idle_with(above, prompt, ftr, "")).state,
                want
            );
        }
        assert_eq!(
            read_agy_screen(&idle_with(
                "⠋ Thinking about the change\n",
                ">",
                "esc to cancel",
                ""
            ))
            .evidence,
            "esc to cancel"
        );
        let wrapped = idle_with(
            "",
            "> a long draft that agy wrapped because it is wider than the\n  box it is typed in, onto a second line",
            "? for shortcuts",
            "",
        );
        let wr = read_agy_screen(&wrapped);
        assert!(wr.state == ScreenState::Drafted && wr.evidence.starts_with("> a long draft"));
    }

    #[test]
    fn agy_screen_open_work_dialogs_and_redaction_contract() {
        for ftr in [
            OPEN_WORK_FOOTER,
            "? for shortcuts            auto · Gemini 3.8 Flash · low · 2 task(s) · /tasks",
            "? for shortcuts            auto · Gemini 3.8 Flash · low · 1 subagent(s) · /tasks",
            "? for shortcuts · 1 task · /tasks",
            "? for shortcuts · 3 subagents · 2 tasks · /tasks",
        ] {
            let r = read_agy_screen(&with_panel(ftr, PANEL));
            assert_eq!((r.state, r.evidence.as_str()), (ScreenState::Busy, ftr));
            assert_eq!(
                read_agy_screen(&idle_with("", ">", ftr, "")).state,
                ScreenState::Busy
            );
        }
        for ftr in [
            "? for shortcuts            auto · Gemini 3.8 Flash · low · 0 subagent(s) · 0 task(s) · /tasks",
            "? for shortcuts            auto · Gemini 3.8 Flash · low",
            "? for shortcuts",
        ] {
            let r = read_agy_screen(&with_panel(ftr, PANEL));
            assert_eq!((r.state, r.evidence.as_str()), (ScreenState::Ready, ">"));
            assert_eq!(
                read_agy_screen(&with_panel(ftr, "")).state,
                ScreenState::Ready
            );
        }
        for unknown in [
            "",
            "\n\n",
            "$ ls\nCargo.toml\n",
            "> no box around me\n",
            &format!("{RULE}\n>\n{RULE}\nplain text\n{OPEN_WORK_FOOTER}\n"),
            &format!("{RULE}\n>\n{RULE}\n● Start job A\n{RULE}\n"),
            &format!("{RULE}\n> text\n{}? for shortcuts\n", "  more\n".repeat(12)),
        ] {
            assert_eq!(read_agy_screen(unknown).state, ScreenState::Unknown);
        }

        let perm = format!(
            "{BANNER}Run command?\n  cargo test\n> 1. Yes\n  2. No\n\
             ↑/↓ Navigate · tab Amend · ctrl+g edit/expand command\nesc to cancel\n"
        );
        let pr = read_agy_screen(&perm);
        assert!(pr.state == ScreenState::Permission && pr.evidence.contains("tab Amend"));
        assert_eq!(
            read_agy_screen("Edit file?\n↑/↓ Navigate · tab Amend · f full diff\nesc to cancel\n")
                .state,
            ScreenState::Permission
        );
        assert_eq!(
            read_agy_screen("Which one?\n> 1. A\n  2. B\n↑/↓ Navigate · enter Select · esc Skip\nesc to cancel\n").state,
            ScreenState::Permission
        );

        let mail = read_agy_screen(&idle_with(
            "",
            "> mail someone@example.invalid",
            "? for shortcuts",
            "",
        ));
        assert!(!mail.evidence.contains("example.invalid"));
        let kept = drop_agy_account_lines(BANNER);
        assert!(
            !kept.contains('@')
                && kept.contains("Antigravity CLI 1.5.14")
                && kept.contains("/tmp/ws/agent_a")
        );
        assert_eq!(
            drop_agy_account_lines("cargo@1.95 a@b\n@scope/pkg\n"),
            "cargo@1.95 a@b\n@scope/pkg\n"
        );
    }

    #[test]
    fn agy_screen_two_line_footer_and_unknown_variants_contract() {
        let footer_2 = "? for shortcuts\nauto · Orchestrator · Gemini 4 Neon · high";
        let r2 = read_agy_screen(&idle_with(
            "",
            ">\nAuto mode: edits & safe commands auto-approved (shift+tab to cycle)",
            footer_2,
            "",
        ));
        assert_eq!((r2.state, r2.evidence.as_str()), (ScreenState::Ready, ">"));
        for prompt in [
            ">\nAuto mode: edits & safe commands\nauto-approved (shift+tab to cycle)",
            "> Auto mode: edits & safe commands\n  auto-approved (shift+tab to cycle)",
        ] {
            assert_eq!(
                read_agy_screen(&idle_with("", prompt, footer_2, "")).state,
                ScreenState::Ready
            );
        }
        let bc = read_agy_screen(&idle_with(
            "",
            ">\nAuto mode: edits & safe commands auto-approved (shift+tab to cycle)",
            "esc to cancel\nauto · Orchestrator · Gemini 4 Neon · high",
            "",
        ));
        assert_eq!(
            (bc.state, bc.evidence.as_str()),
            (ScreenState::Busy, "esc to cancel")
        );
        let open_line2 = "auto · 1 subagent(s) · 2 task(s) · /tasks";
        let open_f2 = format!("? for shortcuts\n{open_line2}");
        for pane in [
            idle_with("", ">", &open_f2, ""),
            with_panel(&open_f2, PANEL),
        ] {
            let r = read_agy_screen(&pane);
            assert_eq!(
                (r.state, r.evidence.as_str()),
                (ScreenState::Busy, open_line2)
            );
        }
        for draft in ["> fix bug", ">\n  typed text"] {
            assert_eq!(
                read_agy_screen(&idle_with("", draft, footer_2, "")).state,
                ScreenState::Drafted
            );
        }
        for bad in [
            format!("{RULE}\n>\n{RULE}\nplain text\n? for shortcuts\n"),
            format!("{RULE}\n>\n{RULE}\n? for shortcuts\nplain text without dot\n"),
            format!("{RULE}\n>\n{RULE}\n? for shortcuts\n{RULE}\n"),
            format!("{RULE}\n>\n{RULE}\n? for shortcuts\nauto · model\nextra · line\ntoo · many\n"),
        ] {
            assert_eq!(read_agy_screen(&bad).state, ScreenState::Unknown);
        }
    }

    const CLAUDE_STATUS: &str = "  deepseek-ai/DeepSeek-V4.1-Flash · 余量未知 · 249 tok/s";
    const CLAUDE_MODE: &str = "bypass permissions on (shift+tab to cycle)";

    #[test]
    fn claude_screen_trust_errors_shells_and_draft_contract() {
        const DIALOG: &str = "[Screen Reader Mode: on via flag]\n\
            Permission Required: Accessing workspace:\n/tmp/ws/agent_rsi\n\
            Quick safety check: Is this a project you created or one you trust?\n\
            Claude Code'll be able to read, edit, and execute files here.\nSecurity guide\n\
            y. Yes, I trust this folder\nn. No, exit\nEnter y/n:\nEnter to confirm · Esc to cancel\n";
        assert!(is_trust_dialog(DIALOG) && !read_claude_screen(DIALOG).state.accepts_input());
        assert!(is_trust_dialog(&format!("{DIALOG}{}", "\n".repeat(40))));
        let ready_after =
            format!("{DIALOG}Claude Code v2.1.317\n/tmp/ws/agent_rsi\n$ \nbypass permissions on\n");
        assert!(!is_trust_dialog(&ready_after));
        assert_eq!(read_claude_screen(&ready_after).state, ScreenState::Ready);

        let tool_err = "tool error: Bash (rm -f .spawn/done; cat crates/spawn-core/src/ingest.rs)\n\
            Error: Exit code 2\n//! Normalization of native engine events into [`EventKind`].\n\
            … +267 lines (ctrl+o to expand)\nListed 1 directory (ctrl+o to expand)\n\
            bypass permissions on (shift+tab to cycle)\n$";
        assert_eq!(read_claude_screen(tool_err).state, ScreenState::Ready);
        assert_eq!(
            read_claude_screen("API Error: 529 overloaded_error\n$ \nbypass permissions on").state,
            ScreenState::Error
        );
        let failed = read_claude_screen(
            "✻ Working… (esc to interrupt)\nAPI Error: 529 overloaded_error\n\n❯ ",
        )
        .state;
        let running = read_claude_screen(
            "API Error: 529 overloaded_error\n✻ Working… (esc to interrupt)\n\n❯ ",
        )
        .state;
        assert!(failed == ScreenState::Error && failed.accepts_input());
        assert!(running == ScreenState::Busy && !running.accepts_input());

        for line in [
            "✻ Sautéed for 6s · done 11:27 PM · 5 shells still running",
            "✻ Baked for 2m 3s · done 9:01 AM · 1 shell still running",
        ] {
            let r = read_claude_screen(&format!(
                "claude: started them\n{line}\n❯ \n{CLAUDE_STATUS}"
            ));
            assert_eq!((r.state, r.evidence.as_str()), (ScreenState::Ready, line));
            assert!(shows_background_shells(&r.evidence));
        }
        for pane in [
            format!("✻ Sautéed for 6s · done 11:27 PM\n❯ \n{CLAUDE_STATUS}"),
            format!(
                "claude: ✻ Sautéed for 6s · done 11:27 PM · 5 shells still running\n❯ \n{CLAUDE_STATUS}"
            ),
        ] {
            let r = read_claude_screen(&pane);
            assert!(r.state == ScreenState::Ready && !shows_background_shells(&r.evidence));
        }
        assert!(!shows_background_shells("❯"));

        assert_eq!(prompt_body("$\u{a0} fix the tests"), Some("fix the tests"));
        assert_eq!(prompt_body("❯\u{a0} fix the tests"), Some("fix the tests"));
        assert_eq!(prompt_body("$\u{a0}"), Some(""));
        assert_eq!(prompt_body("$HOME/bin"), None);
        for pane in [
            format!("{CLAUDE_STATUS}\n{CLAUDE_MODE}\n$\u{a0} fix the tests"),
            format!(
                "you: hi\nclaude: hello\n{CLAUDE_STATUS}\n$\u{a0} fix the tests\n{CLAUDE_MODE}\n"
            ),
        ] {
            let r = read_claude_screen(&pane);
            assert!(r.state == ScreenState::Drafted && r.evidence.ends_with("fix the tests"));
        }
        assert_eq!(
            read_claude_screen(&format!("{CLAUDE_STATUS}\n{CLAUDE_MODE}\n$\u{a0}")).state,
            ScreenState::Ready
        );

        // Claude Code renders a dim placeholder prompt after an upstream 429 error;
        // it must classify as Ready (accepting input), never Drafted.
        let retry_placeholder_pane = "\
            ────────────────────────────────────────────────────────────────────────────\n\
            ❯ Send a message to try again\n\
            ────────────────────────────────────────────────────────────────────────────\n\
              ⏵⏵ bypass permissions on (shift+tab to cycle)\n";
        let reading = read_claude_screen(retry_placeholder_pane);
        assert_eq!(reading.state, ScreenState::Ready);
        assert!(reading.state.accepts_input());

        // Real user drafts that merely share a prefix remain Drafted.
        let extended_draft = "\
            ────────────────────────────────────────────────────────────────────────────\n\
            ❯ Send a message to try again tomorrow\n\
            ────────────────────────────────────────────────────────────────────────────\n\
              ⏵⏵ bypass permissions on (shift+tab to cycle)\n";
        assert_eq!(
            read_claude_screen(extended_draft).state,
            ScreenState::Drafted
        );
    }

    #[test]
    fn claude_native_tui_trust_dialog_contract() {
        const NATIVE_NO_FIRST: &str = "\
            Claude Code'll be able to read, edit, and execute files here.\n\
            Files here can run code and change settings without asking. Security guide\n\
            ❯ No, exit\n\
              Yes, I trust this folder\n\
            enter to confirm · esc to cancel\n";
        const NATIVE_YES_FIRST: &str = "\
            Claude Code'll be able to read, edit, and execute files here.\n\
            Files here can run code and change settings without asking. Security guide\n\
            ❯ Yes, I trust this folder\n\
              No, exit\n\
            enter to confirm · esc to cancel\n";
        const NATIVE_NO_SECOND: &str = "\
            Claude Code'll be able to read, edit, and execute files here.\n\
              Yes, I trust this folder\n\
            ❯ No, exit\n\n\
            Enter to confirm · Esc to cancel\n";
        const NATIVE_NUMBERED: &str = "\
            Accessing workspace: /tmp/ws/agent_a\n\
            \x1b[36m❯ 1. Yes, I trust this folder\x1b[0m\n\
              2. No, exit\n\
            Enter to confirm · Esc to cancel\n";

        assert!(is_trust_dialog(NATIVE_NO_FIRST));
        assert_eq!(
            claude_trust_answer(NATIVE_NO_FIRST),
            Some(&["Down", "Enter"][..])
        );
        assert_eq!(
            read_claude_screen(NATIVE_NO_FIRST).state,
            ScreenState::Unknown
        );

        assert!(is_trust_dialog(NATIVE_YES_FIRST));
        assert_eq!(claude_trust_answer(NATIVE_YES_FIRST), Some(&["Enter"][..]));
        assert_eq!(
            read_claude_screen(NATIVE_YES_FIRST).state,
            ScreenState::Unknown
        );

        assert!(is_trust_dialog(NATIVE_NO_SECOND));
        assert_eq!(
            claude_trust_answer(NATIVE_NO_SECOND),
            Some(&["Up", "Enter"][..])
        );
        assert_eq!(
            read_claude_screen(NATIVE_NO_SECOND).state,
            ScreenState::Unknown
        );

        assert!(is_trust_dialog(NATIVE_NUMBERED));
        assert_eq!(claude_trust_answer(NATIVE_NUMBERED), Some(&["Enter"][..]));
        assert_eq!(
            read_claude_screen(NATIVE_NUMBERED).state,
            ScreenState::Unknown
        );

        let after_trust =
            format!("{NATIVE_NO_FIRST}Claude Code v2.1.335\n❯ \n{CLAUDE_STATUS}\n{CLAUDE_MODE}\n");
        assert!(!is_trust_dialog(&after_trust));
        assert_eq!(claude_trust_answer(&after_trust), None);
        assert_eq!(read_claude_screen(&after_trust).state, ScreenState::Ready);

        let regular_perm =
            "Do you want to proceed?\n❯ 1. Yes\n  2. No\nenter to confirm · esc to cancel\n";
        assert!(!is_trust_dialog(regular_perm));
        assert_eq!(claude_trust_answer(regular_perm), None);
        assert_eq!(
            read_claude_screen(regular_perm).state,
            ScreenState::Permission
        );
    }

    #[test]
    fn claude_native_tui_auto_compact_modal_contract() {
        const COMPACT_MODAL: &str = "\
            Auto will now compact near 400k tokens instead of 1M. Quality should stay the same for \
            most tasks at lower usage and cost, especially on long sessions. You can change your \
            model's compaction threshold at any time with /autocompact.\n\n\
            ❯ Apply (all models)\n\
              Apply (Opus 5.5 only)\n\
              Keep 500k\n\n\
            enter to confirm · esc to close\n";

        assert!(is_trust_dialog(COMPACT_MODAL));
        assert_eq!(claude_trust_answer(COMPACT_MODAL), Some(&["Enter"][..]));
        assert_eq!(
            crate::driver::CLAUDE_SPEC
                .screen
                .startup_answer(COMPACT_MODAL),
            Some(&["Enter"][..])
        );
        assert_eq!(
            read_claude_screen(COMPACT_MODAL).state,
            ScreenState::Unknown
        );

        // Security guard: an injected modal below a real prompt must still read
        // Ready from the prompt above the modal options (so launching.rs sets
        // prompt_seen = true and refuses to auto-press).
        let ready_then_compact = format!("{CLAUDE_STATUS}\n{CLAUDE_MODE}\n$ \n{COMPACT_MODAL}");
        assert_eq!(
            read_claude_screen(&ready_then_compact).state,
            ScreenState::Ready
        );

        let after_compact =
            format!("{COMPACT_MODAL}Claude Code v2.1.335\n❯ \n{CLAUDE_STATUS}\n{CLAUDE_MODE}\n");
        assert_eq!(claude_trust_answer(&after_compact), None);
        assert_eq!(read_claude_screen(&after_compact).state, ScreenState::Ready);

        let unrelated_modal = "\
            Choose a theme:\n\
            ❯ Dark mode\n\
              Light mode\n\
            enter to confirm · esc to close\n";
        assert_eq!(claude_trust_answer(unrelated_modal), None);
    }

    #[test]
    fn claude_screen_choice_dialogs_spinners_and_ansi_contract() {
        const QUESTION: &str = "claude: I need a choice.\nWhich database should the service use?\n\
            1. PostgreSQL\n2. SQLite\n3. Type something.\n\
            Select with numbers [1-3]. Then Enter to submit or Escape to cancel:\n";
        const TOOL: &str = "Bash command\nrm -rf target/tmp\nDo you want to proceed?\n\
            1. Yes\n2. Yes, and don't ask again for rm commands\n\
            3. No, and tell Claude what to do differently\n\
            Select with numbers [1-3]. Then Enter to submit or Escape to cancel:\nEsc to cancel\n";
        for pane in [
            QUESTION.to_string(),
            TOOL.to_string(),
            format!("{QUESTION}\n\n\n"),
            "Select with numbers [1-2]. Then Enter to submit or Escape to cancel: Esc to cancel\n"
                .to_string(),
        ] {
            assert!(is_choice_footer(&pane) && !is_trust_dialog(&pane));
            let r = read_claude_screen(&pane);
            assert!(
                r.state == ScreenState::Permission
                    && !r.state.accepts_input()
                    && r.evidence.starts_with("Select with numbers [")
            );
        }
        let quoted = format!(
            "claude: It ends with Select with numbers [1-3]. Then Enter to submit or Escape to cancel:\n\
             Select with numbers [1-3]. Then Enter to submit or Escape to cancel:\n{CLAUDE_STATUS}\n{CLAUDE_MODE}\n$ "
        );
        assert!(
            !is_choice_footer(&quoted) && read_claude_screen(&quoted).state == ScreenState::Ready
        );
        for prose in [
            "Select with numbers or letters, then press Enter.\n",
            "claude: Select with numbers [1-3]. Then Enter to submit or Escape to cancel:\n",
            "Select with numbers []. Then Enter to submit or Escape to cancel:\n",
            "Select with numbers [1-3]. Then Enter to submit or Escape to cancel: and more\n",
            "Select with numbers [1-3]. Then Enter to submit or Escape to cancel:\nplain text\n",
        ] {
            assert!(
                !is_choice_footer(prose)
                    && read_claude_screen(prose).state != ScreenState::Permission
            );
        }
        let trust = "Quick safety check: Is this a project you created or one you trust?\n\
                     y. Yes, I trust this folder\nn. No, exit\nEnter y/n:\nEnter to confirm · Esc to cancel\n";
        assert!(
            is_trust_dialog(trust)
                && !is_choice_footer(trust)
                && read_claude_screen(trust).state == ScreenState::Unknown
        );
    }

    #[test]
    fn claude_screen_spinners_herdr_and_ansi_contract() {
        for good in [
            "Beboppin'…",
            "Beboppin'… (12s)",
            "Beboppin’…",
            "Topsy-turvying…",
            "Nucleating…",
        ] {
            assert!(spinner_word(good), "{good}");
        }
        for bad in ["'…", "-…", "…", "two words…", "Beboppin'… and more", "1st…"] {
            assert!(!spinner_word(bad), "{bad}");
        }

        let herdr = format!(
            "you: run the tests\nBeboppin'… (12s)\n{CLAUDE_STATUS}\nbypass permissions on · esc to interrupt\n$ "
        );
        let tail: Vec<&str> = herdr.lines().collect();
        let region = activity_region(&tail, tail.len() - 1);
        assert_eq!(
            (region.first(), region.len()),
            (Some(&"bypass permissions on · esc to interrupt"), 2)
        );
        assert!(
            read_claude_screen(&herdr).state == ScreenState::Busy
                && !read_claude_screen(&herdr).state.accepts_input()
        );
        assert_eq!(
            read_claude_screen(&format!(
                "you: run the tests\n{CLAUDE_STATUS}\nbypass permissions on · esc to interrupt\n$ "
            ))
            .state,
            ScreenState::Busy
        );
        assert_eq!(
            read_claude_screen(&format!(
                "you: run the tests\nBeboppin'…\n{CLAUDE_STATUS}\n{CLAUDE_MODE}\n$ "
            ))
            .state,
            ScreenState::Busy
        );
        assert_eq!(
            read_claude_screen(&format!(
                "you: run the tests\n✻ Bebopped for 12s · done 9:20 PM\n{CLAUDE_STATUS}\n{CLAUDE_MODE}\n$ "
            ))
            .state,
            ScreenState::Ready
        );

        assert_eq!(strip_ansi("x\x1b❯ 1. Allow"), "x❯ 1. Allow");
        assert_eq!(strip_ansi("\x1b(Bhello\x1b(0world"), "helloworld");
        assert_eq!(
            strip_ansi("a\x1b7b\x1b]2;title\x1b\\c\x1b[36md\x1b[0m"),
            "abcd"
        );
        assert_eq!(strip_ansi("tail\x1b"), "tail");

        let cleaned = crate::screen::drop_claude_passive_toasts(
            "● 结论：健康\n\x1b[32m✔ Update installed · restart to apply\x1b[0m\n❯ \n",
        );
        assert!(cleaned.contains("结论：健康"));
        assert!(cleaned.contains("❯"));
        assert!(!cleaned.contains("Update installed"));
        let kept_modal = crate::screen::drop_claude_passive_toasts(
            "Update available\nenter continue · esc skip\n",
        );
        assert!(kept_modal.contains("Update available"));
    }

    #[test]
    fn ansi_control_strings_c1_and_malformed_sgr_contract() {
        let intro = "Quick safety check: Is this a project you created or one you trust?\n";
        let footer = "y. Yes, I trust this folder\nn. No, exit\nEnter y/n:\n\
                      Enter to confirm · Esc to cancel\n";
        for opener in ["\x1bP", "\x1bX", "\x1b^", "\x1b_"] {
            let pane = format!("{intro}{opener}{footer}\x1b\\");
            assert!(!is_trust_dialog(&pane), "opener={opener:?}");
        }
        for opener in ["\u{90}", "\u{98}", "\u{9e}", "\u{9f}"] {
            let pane = format!("{intro}{opener}{footer}\u{9c}");
            assert!(!is_trust_dialog(&pane), "opener={opener:?}");
        }
        assert_eq!(strip_ansi("a\x1b]2;title\u{9c}b"), "ab");
        assert_eq!(strip_ansi("a\u{9d}2;title\u{9c}b"), "ab");
        assert_eq!(strip_ansi("a\x1bPhidden\u{9c}b"), "ab");
        assert_eq!(strip_ansi("a\u{9c}b"), "ab");

        let mut sgrs = Vec::new();
        scan_ansi("x\x1b[31\x1b\x07my\x1b[32mz", |ev| {
            if let AnsiEvent::Sgr(params) = ev {
                sgrs.push(params.to_string());
            }
        });
        assert_eq!(sgrs, vec!["32".to_string()]);
        assert_eq!(strip_ansi("x\x1b[31\x1b\x07my"), "xy");
    }
}
