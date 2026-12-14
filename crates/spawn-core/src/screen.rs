//! Reading the tail of a Claude Code pane.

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

pub(crate) fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(character) = chars.next() {
        if character != '\u{1b}' {
            out.push(character);
            continue;
        }
        match chars.peek().copied() {
            Some('[') => {
                chars.next();
                for next in chars.by_ref() {
                    if ('\u{40}'..='\u{7e}').contains(&next) {
                        break;
                    }
                }
            }
            Some(']') => {
                chars.next();
                while let Some(next) = chars.next() {
                    if next == '\u{7}' {
                        break;
                    }
                    if next == '\u{1b}' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            Some(ch) if ('\u{20}'..='\u{2f}').contains(&ch) => {
                chars.next();
                while chars
                    .peek()
                    .is_some_and(|next| ('\u{20}'..='\u{2f}').contains(next))
                {
                    chars.next();
                }
                if chars
                    .peek()
                    .is_some_and(|next| ('\u{30}'..='\u{7e}').contains(next))
                {
                    chars.next();
                }
            }
            Some(ch) if ('\u{30}'..='\u{7e}').contains(&ch) => {
                chars.next();
            }
            _ => {}
        }
    }
    out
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

/// Whether the pane ends with the workspace trust dialog.
pub fn is_trust_dialog(pane: &str) -> bool {
    let lines: Vec<String> = pane
        .lines()
        .map(|line| strip_ansi(line).trim().to_string())
        .filter(|line| !line.is_empty())
        .collect();
    lines.len() >= TRUST_FOOTER.len() && lines[lines.len() - TRUST_FOOTER.len()..] == TRUST_FOOTER
}

/// Keys that accept the trust dialog.
pub const TRUST_KEYS: [&str; 2] = ["y", "Enter"];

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

fn choice_footer<'a>(lines: &[&'a str]) -> Option<&'a str> {
    let mut rows = lines.iter().rev().filter(|line| !line.trim().is_empty());
    let last = rows.next()?;
    if choice_footer_line(last) {
        return Some(last);
    }
    let above = rows.next()?;
    let hint = last.trim();
    (hint.contains(CHOICE_CANCEL_HINT) && hint.len() <= 80 && choice_footer_line(above))
        .then_some(*above)
}

/// Whether the pane ends with the choice footer of a question or a
pub fn is_choice_footer(pane: &str) -> bool {
    let stripped: Vec<String> = pane.lines().map(strip_ansi).collect();
    let lines: Vec<&str> = stripped.iter().map(String::as_str).collect();
    choice_footer(&lines).is_some()
}

/// Parse the pane tail.
pub fn read_claude_screen(pane: &str) -> ScreenReading {
    let mut stripped: Vec<String> = pane.lines().map(strip_ansi).collect();
    while stripped.last().is_some_and(|line| line.trim().is_empty()) {
        stripped.pop();
    }
    let start = stripped.len().saturating_sub(TAIL_LINES);
    let tail: Vec<&str> = stripped[start..].iter().map(String::as_str).collect();
    if tail.is_empty() {
        return ScreenReading::unknown();
    }

    if let Some(footer) = choice_footer(&tail) {
        return ScreenReading::new(ScreenState::Permission, footer);
    }

    let prompt_index = tail.iter().rposition(|line| prompt_body(line).is_some());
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
        Some("") => {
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

fn tail_lines(pane: &str) -> Vec<String> {
    let lines: Vec<String> = pane
        .lines()
        .map(|line| strip_ansi(line).trim_end().to_string())
        .collect();
    let end = lines
        .iter()
        .rposition(|line| !line.trim().is_empty())
        .map_or(0, |at| at + 1);
    let start = end.saturating_sub(TAIL_LINES);
    lines[start..end].to_vec()
}

fn holds_email(line: &str) -> bool {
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
    drop_agy_account_lines(pane)
        .lines()
        .map(strip_ansi)
        .find(|line| line.to_lowercase().contains(AGY_UNKNOWN_MODEL))
        .map(|line| line.trim().chars().take(200).collect())
}

/// Whether the pane shows agy's workspace trust dialog: its question, its
pub fn is_agy_trust_dialog(pane: &str) -> bool {
    let lines: Vec<String> = tail_lines(pane)
        .into_iter()
        .filter(|line| !line.trim().is_empty())
        .collect();
    let bottom = &lines[lines.len().saturating_sub(8)..];
    let text = bottom.join("\n").to_lowercase();
    AGY_TRUST.iter().all(|part| text.contains(part)) && agy_prompt_box(&lines).is_none()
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
    let pane = drop_agy_account_lines(pane);
    let lines: Vec<String> = tail_lines(&pane)
        .into_iter()
        .filter(|line| !line.trim().is_empty())
        .collect();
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
    if is_agy_trust_dialog(&pane) {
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
mod agy_tests {
    use super::{
        ScreenState, agy_unknown_model, drop_agy_account_lines, is_agy_trust_dialog,
        is_trust_dialog, read_agy_screen,
    };

    #[test]
    fn agys_unknown_model_warning_is_found_and_names_no_account() {
        let pane = "▀▀▀▀▀▀ someone@example.invalid (Pro)\n\u{1b}[33mWarning: model \"gemini-9\" \
                    is not recognized as a known model; using the default\u{1b}[0m\n>\n";
        let line = agy_unknown_model(pane).expect("the warning");
        assert_eq!(
            line,
            "Warning: model \"gemini-9\" is not recognized as a known model; using the default"
        );
        assert!(!line.contains('@'));
        assert_eq!(agy_unknown_model("──\n>\n──\n? for shortcuts\n"), None);
        assert_eq!(agy_unknown_model(""), None);
    }

    const RULE: &str = "────────────────────────────────────────────────────────";

    const TRUST: &str = "Accessing workspace:\n\n/tmp/ws/agent_a\n\n\
                         Do you trust the contents of this project?\n\n\
                         Antigravity CLI requires permission to read, edit, and execute files here.\n\n\
                         > Yes, I trust this folder\n  No, exit\n\n  ↑/↓ Navigate · enter Confirm\n";

    fn banner() -> String {
        "      ▄▀▀▄        Antigravity CLI 1.5.14\n     ▀▀▀▀▀▀       someone@example.invalid (Pro)\n    \
         ▀▀▀▀▀▀▀▀      /tmp/ws/agent_a\n"
            .to_string()
    }

    fn idle_with(above: &str, prompt: &str, footer: &str, below: &str) -> String {
        format!(
            "{}{above}{RULE}\n{prompt}\n{RULE}\n{footer}\n{below}",
            banner()
        )
    }

    #[test]
    fn the_trust_dialog_is_recognized_and_reads_as_nothing_yet() {
        assert!(is_agy_trust_dialog(TRUST));
        assert!(!is_trust_dialog(TRUST), "not Claude Code's dialog");
        let reading = read_agy_screen(TRUST);
        assert_eq!(reading.state, ScreenState::Unknown);
        let padded = format!("{TRUST}{}", "\n".repeat(30));
        assert!(is_agy_trust_dialog(&padded));
        let after = format!("{TRUST}{}", idle_with("", ">", "? for shortcuts", ""));
        assert!(!is_agy_trust_dialog(&after));
        assert_eq!(read_agy_screen(&after).state, ScreenState::Ready);
    }

    #[test]
    fn agys_mode_hint_in_the_empty_prompt_is_ready() {
        let footer = "? for shortcuts            auto · Gemini 3.8 Flash · low";
        let hint = "> Auto mode: edits & safe commands auto-approved (shift+tab to cycle)";
        let pane = idle_with("● Done: wrote the file.\n", hint, footer, "");
        let reading = read_agy_screen(&pane);
        assert_eq!(reading.state, ScreenState::Ready, "{reading:?}");
        assert_eq!(reading.evidence, hint);
        for other in [
            "> Plan mode: read-only, nothing is changed (shift+tab to cycle)",
            "> Default mode: asks before edits (shift+tab to cycle)",
            "  >   Auto mode: edits & safe commands auto-approved (shift+tab to cycle)  ",
        ] {
            let pane = idle_with("", other, footer, "");
            assert_eq!(read_agy_screen(&pane).state, ScreenState::Ready, "{other}");
        }
        for draft in [
            "> fix the bug",
            "> fix the bug (shift+tab to cycle)",
            "> please explain: what does (shift+tab to cycle) do",
            "> Auto mode: (shift+tab to cycle)",
            "> rm -rf mode: x (shift+tab to cycle)",
            "> Auto mode: edits & safe commands auto-approved",
        ] {
            let pane = idle_with("", draft, footer, "");
            assert_eq!(
                read_agy_screen(&pane).state,
                ScreenState::Drafted,
                "{draft}"
            );
        }
        let wrapped = idle_with(
            "",
            &format!("{hint}\n  and more of what was typed"),
            footer,
            "",
        );
        assert_eq!(read_agy_screen(&wrapped).state, ScreenState::Drafted);
        let busy = idle_with("", hint, "esc to cancel", "");
        assert_eq!(read_agy_screen(&busy).state, ScreenState::Busy);
    }

    #[test]
    fn the_idle_prompt_box_is_ready_under_any_banner() {
        let plain = idle_with("", ">", "? for shortcuts", "");
        assert_eq!(read_agy_screen(&plain).state, ScreenState::Ready);
        let announced = idle_with(
            "╭──────────────────────────╮\n│ New: Gemini 4 is here    │\n╰──────────────────────────╯\n\
             ⚠ Warning\n  ⎿  model x is not recognized as a known model. Ignoring the flag.\n",
            ">",
            "? for shortcuts",
            "",
        );
        let reading = read_agy_screen(&announced);
        assert_eq!(reading.state, ScreenState::Ready, "{reading:?}");
        let drafted = idle_with("", "> half a thought", "? for shortcuts", "");
        assert_eq!(read_agy_screen(&drafted).state, ScreenState::Drafted);
    }

    const OPEN_WORK_FOOTER: &str = "? for shortcuts            auto · Gemini 3.8 Flash · low · \
                                    1 subagent(s) · 2 task(s) · /tasks";

    fn with_panel(footer: &str, panel: &str) -> String {
        format!("{}{RULE}\n>\n{RULE}\n{panel}{RULE}\n{footer}\n", banner())
    }

    const PANEL: &str = "● Start job A (sleep 25; echo JOB_A_DONE)\n\
                         ● Start job B (sleep 40; echo JOB_B_DONE)\n\
                         ● SSH File Counter (subagent)\n  ⎿ running\n";

    #[test]
    fn open_tasks_or_subagents_keep_the_turn_busy_at_the_prompt() {
        for footer in [
            OPEN_WORK_FOOTER,
            "? for shortcuts            auto · Gemini 3.8 Flash · low · 2 task(s) · /tasks",
            "? for shortcuts            auto · Gemini 3.8 Flash · low · 1 subagent(s) · /tasks",
            "? for shortcuts · 1 task · /tasks",
            "? for shortcuts · 3 subagents · 2 tasks · /tasks",
        ] {
            let pane = with_panel(footer, PANEL);
            let reading = read_agy_screen(&pane);
            assert_eq!(reading.state, ScreenState::Busy, "{footer}");
            assert_eq!(reading.evidence, footer);
            let bare = idle_with("", ">", footer, "");
            assert_eq!(read_agy_screen(&bare).state, ScreenState::Busy, "{footer}");
        }
        for footer in [
            "? for shortcuts            auto · Gemini 3.8 Flash · low · 0 subagent(s) · 0 task(s) · /tasks",
            "? for shortcuts            auto · Gemini 3.8 Flash · low",
            "? for shortcuts",
        ] {
            let pane = with_panel(footer, PANEL);
            let reading = read_agy_screen(&pane);
            assert_eq!(reading.state, ScreenState::Ready, "{footer}");
            assert_eq!(reading.evidence, ">");
            let empty = with_panel(footer, "");
            assert_eq!(
                read_agy_screen(&empty).state,
                ScreenState::Ready,
                "{footer}"
            );
        }
        let odd = format!("{RULE}\n>\n{RULE}\nplain text\n{OPEN_WORK_FOOTER}\n");
        assert_eq!(read_agy_screen(&odd).state, ScreenState::Unknown);
        let unfinished = format!("{RULE}\n>\n{RULE}\n● Start job A\n{RULE}\n");
        assert_eq!(read_agy_screen(&unfinished).state, ScreenState::Unknown);
    }

    #[test]
    fn a_running_turn_is_busy() {
        let footer = idle_with("⠋ Thinking about the change\n", ">", "esc to cancel", "");
        let reading = read_agy_screen(&footer);
        assert_eq!(reading.state, ScreenState::Busy);
        assert_eq!(reading.evidence, "esc to cancel");
        let spinner = idle_with("⠹ Reading files\n", ">", "? for shortcuts", "");
        assert_eq!(read_agy_screen(&spinner).state, ScreenState::Busy);
        let quoted = idle_with("⠿\n", ">", "? for shortcuts", "");
        assert_eq!(read_agy_screen(&quoted).state, ScreenState::Ready);
    }

    #[test]
    fn permission_and_question_dialogs_wait_for_an_answer() {
        let permission = format!(
            "{}Run command?\n  cargo test\n> 1. Yes\n  2. No\n\
             ↑/↓ Navigate · tab Amend · ctrl+g edit/expand command\nesc to cancel\n",
            banner()
        );
        let reading = read_agy_screen(&permission);
        assert_eq!(reading.state, ScreenState::Permission);
        assert!(reading.evidence.contains("tab Amend"), "{reading:?}");
        let diff = "Edit file?\n↑/↓ Navigate · tab Amend · f full diff\nesc to cancel\n";
        assert_eq!(read_agy_screen(diff).state, ScreenState::Permission);
        let question =
            "Which one?\n> 1. A\n  2. B\n↑/↓ Navigate · enter Select · esc Skip\nesc to cancel\n";
        assert_eq!(read_agy_screen(question).state, ScreenState::Permission);
        let quoted = idle_with(
            "it said ↑/↓ Navigate · tab Amend\n",
            ">",
            "? for shortcuts",
            "",
        );
        assert_eq!(read_agy_screen(&quoted).state, ScreenState::Ready);
    }

    #[test]
    fn an_interrupted_turn_is_back_at_the_prompt() {
        let pane = idle_with(
            "> do the thing\n  ⎿  Interrupted · What should Antigravity CLI do instead?\n",
            ">",
            "? for shortcuts",
            "",
        );
        assert_eq!(read_agy_screen(&pane).state, ScreenState::Ready);
    }

    #[test]
    fn nothing_known_is_unknown() {
        for pane in ["", "\n\n", "$ ls\nCargo.toml\n", "> no box around me\n"] {
            assert_eq!(
                read_agy_screen(pane).state,
                ScreenState::Unknown,
                "{pane:?}"
            );
        }
    }

    #[test]
    fn the_account_line_never_reaches_evidence_or_excerpts() {
        let pane = idle_with("", "> mail someone@example.invalid", "? for shortcuts", "");
        let reading = read_agy_screen(&pane);
        assert!(!reading.evidence.contains("example.invalid"), "{reading:?}");
        let kept = drop_agy_account_lines(&banner());
        assert!(!kept.contains('@'), "{kept}");
        assert!(kept.contains("Antigravity CLI 1.5.14"), "{kept}");
        assert!(kept.contains("/tmp/ws/agent_a"), "{kept}");
        let plain = drop_agy_account_lines("cargo@1.95 a@b\n@scope/pkg\n");
        assert_eq!(plain, "cargo@1.95 a@b\n@scope/pkg\n");
    }

    #[test]
    fn a_wrapped_draft_reads_drafted() {
        let wrapped = idle_with(
            "",
            "> a long draft that agy wrapped because it is wider than the\n  box it is typed in, onto a second line",
            "? for shortcuts",
            "",
        );
        let reading = read_agy_screen(&wrapped);
        assert_eq!(reading.state, ScreenState::Drafted, "{wrapped}");
        assert!(
            reading.evidence.starts_with("> a long draft"),
            "{reading:?}"
        );
        let first_empty = idle_with("", ">\n  wrapped text", "? for shortcuts", "");
        assert_eq!(read_agy_screen(&first_empty).state, ScreenState::Drafted);
        let one = idle_with("", "> short", "? for shortcuts", "");
        assert_eq!(read_agy_screen(&one).state, ScreenState::Drafted);
        let empty = idle_with("", ">", "? for shortcuts", "");
        assert_eq!(read_agy_screen(&empty).state, ScreenState::Ready);
        let busy = idle_with("", "> queued\n  more", "esc to cancel", "");
        assert_eq!(read_agy_screen(&busy).state, ScreenState::Busy);
        let unbounded = format!("{RULE}\n> text\n{}? for shortcuts\n", "  more\n".repeat(12));
        assert_eq!(read_agy_screen(&unbounded).state, ScreenState::Unknown);
    }

    #[test]
    fn agy_1_5_25_two_line_footer_and_wrapped_mode_placeholder_parse_cleanly() {
        let footer_2 = "? for shortcuts\nauto · Orchestrator · Gemini 4 Neon · high";
        let idle_capture = idle_with(
            "",
            ">\nAuto mode: edits & safe commands auto-approved (shift+tab to cycle)",
            footer_2,
            "",
        );
        let reading = read_agy_screen(&idle_capture);
        assert_eq!(reading.state, ScreenState::Ready, "{reading:?}");
        assert_eq!(reading.evidence, ">");

        for prompt in [
            ">\nAuto mode: edits & safe commands\nauto-approved (shift+tab to cycle)",
            "> Auto mode: edits & safe commands\n  auto-approved (shift+tab to cycle)",
        ] {
            let wrapped_hint = idle_with("", prompt, footer_2, "");
            let reading = read_agy_screen(&wrapped_hint);
            assert_eq!(reading.state, ScreenState::Ready, "{prompt}: {reading:?}");
        }

        let busy_cancel = idle_with(
            "",
            ">\nAuto mode: edits & safe commands auto-approved (shift+tab to cycle)",
            "esc to cancel\nauto · Orchestrator · Gemini 4 Neon · high",
            "",
        );
        let reading = read_agy_screen(&busy_cancel);
        assert_eq!(reading.state, ScreenState::Busy, "{reading:?}");
        assert_eq!(reading.evidence, "esc to cancel");

        let open_line2 = "auto · 1 subagent(s) · 2 task(s) · /tasks";
        let open_footer = format!("? for shortcuts\n{open_line2}");
        let bare_open = idle_with("", ">", &open_footer, "");
        let reading = read_agy_screen(&bare_open);
        assert_eq!(reading.state, ScreenState::Busy, "{reading:?}");
        assert_eq!(reading.evidence, open_line2);

        let panel_open = with_panel(&open_footer, PANEL);
        let reading = read_agy_screen(&panel_open);
        assert_eq!(reading.state, ScreenState::Busy, "{reading:?}");
        assert_eq!(reading.evidence, open_line2);

        for draft in ["> fix bug", ">\n  typed text"] {
            let pane = idle_with("", draft, footer_2, "");
            assert_eq!(
                read_agy_screen(&pane).state,
                ScreenState::Drafted,
                "{draft}"
            );
        }

        for malformed in [
            format!("{RULE}\n>\n{RULE}\nplain text\n? for shortcuts\n"),
            format!("{RULE}\n>\n{RULE}\n? for shortcuts\nplain text without dot\n"),
            format!("{RULE}\n>\n{RULE}\n? for shortcuts\n{RULE}\n"),
            format!("{RULE}\n>\n{RULE}\n? for shortcuts\nauto · model\nextra · line\ntoo · many\n"),
        ] {
            assert_eq!(
                read_agy_screen(&malformed).state,
                ScreenState::Unknown,
                "{malformed:?}"
            );
        }
    }
}

#[cfg(test)]
mod trust_tests {
    use super::{ScreenState, is_trust_dialog, read_claude_screen};

    const DIALOG: &str = "[Screen Reader Mode: on via flag]
Permission Required: Accessing workspace:
/tmp/ws/agent_rsi
Quick safety check: Is this a project you created or one you trust?
Claude Code'll be able to read, edit, and execute files here.
Security guide
y. Yes, I trust this folder
n. No, exit
Enter y/n:
Enter to confirm · Esc to cancel
";

    #[test]
    fn the_trust_dialog_is_recognized_and_not_ready() {
        assert!(is_trust_dialog(DIALOG));
        assert!(!read_claude_screen(DIALOG).state.accepts_input());
    }

    #[test]
    fn the_trust_dialog_is_found_above_blank_rows_of_a_tall_pane() {
        let pane = format!("{DIALOG}{}", "\n".repeat(40));
        assert!(is_trust_dialog(&pane));
    }

    #[test]
    fn a_ready_prompt_after_the_dialog_is_not_the_dialog() {
        let pane =
            format!("{DIALOG}Claude Code v2.1.317\n/tmp/ws/agent_rsi\n$ \nbypass permissions on\n");
        assert!(!is_trust_dialog(&pane));
        assert_eq!(read_claude_screen(&pane).state, ScreenState::Ready);
    }
}

#[cfg(test)]
mod tool_error_tests {
    use super::{ScreenState, read_claude_screen};

    const RESUMED_AFTER_TOOL_ERROR: &str =
        "tool error: Bash (rm -f .spawn/done; cat crates/spawn-core/src/ingest.rs)
Error: Exit code 2
//! Normalization of native engine events into [`EventKind`].
… +267 lines (ctrl+o to expand)
Listed 1 directory (ctrl+o to expand)
bypass permissions on (shift+tab to cycle)
$";

    #[test]
    fn a_failed_tool_call_in_the_transcript_does_not_block_input() {
        assert_eq!(
            read_claude_screen(RESUMED_AFTER_TOOL_ERROR).state,
            ScreenState::Ready
        );
    }

    #[test]
    fn an_api_error_still_reads_as_an_error() {
        let pane = "API Error: 529 overloaded_error\n$ \nbypass permissions on";
        assert_eq!(read_claude_screen(pane).state, ScreenState::Error);
    }

    #[test]
    fn the_line_nearest_the_prompt_decides_between_a_running_turn_and_a_failure() {
        let failed = "✻ Working… (esc to interrupt)\nAPI Error: 529 overloaded_error\n\n❯ ";
        assert_eq!(read_claude_screen(failed).state, ScreenState::Error);
        assert!(read_claude_screen(failed).state.accepts_input());
        let running = "API Error: 529 overloaded_error\n✻ Working… (esc to interrupt)\n\n❯ ";
        assert_eq!(read_claude_screen(running).state, ScreenState::Busy);
        assert!(!read_claude_screen(running).state.accepts_input());
    }
}

#[cfg(test)]
mod background_shell_tests {
    use super::{ScreenState, read_claude_screen, shows_background_shells};

    const STATUS: &str = "  deepseek-ai/DeepSeek-V4.1-Flash · 余量未知 · 249 tok/s";

    #[test]
    fn a_finished_turn_with_shells_running_is_ready_with_that_line_as_evidence() {
        for line in [
            "✻ Sautéed for 6s · done 11:27 PM · 5 shells still running",
            "✻ Baked for 2m 3s · done 9:01 AM · 1 shell still running",
        ] {
            let reading =
                read_claude_screen(&format!("claude: started them\n{line}\n❯ \n{STATUS}"));
            assert_eq!(reading.state, ScreenState::Ready);
            assert_eq!(reading.evidence, line);
            assert!(shows_background_shells(&reading.evidence));
        }
        let done = read_claude_screen(&format!("✻ Sautéed for 6s · done 11:27 PM\n❯ \n{STATUS}"));
        assert_eq!(done.state, ScreenState::Ready);
        assert!(!shows_background_shells(&done.evidence));
        assert!(!shows_background_shells("❯"));
    }

    #[test]
    fn a_quoted_shells_line_in_the_transcript_is_not_read() {
        let pane = format!(
            "claude: ✻ Sautéed for 6s · done 11:27 PM · 5 shells still running\n❯ \n{STATUS}"
        );
        let reading = read_claude_screen(&pane);
        assert_eq!(reading.state, ScreenState::Ready);
        assert!(!shows_background_shells(&reading.evidence));
    }
}

#[cfg(test)]
mod claude_2_1_330_tests {
    use super::{
        ScreenState, activity_region, is_choice_footer, is_trust_dialog, prompt_body,
        read_claude_screen, spinner_word,
    };

    const STATUS: &str = "deepseek-ai/DeepSeek-V4.1-Flash · 余量未知 · 318 tok/s";
    const MODE: &str = "bypass permissions on (shift+tab to cycle)";

    #[test]
    fn a_draft_after_a_no_break_space_reads_drafted() {
        assert_eq!(prompt_body("$\u{a0} fix the tests"), Some("fix the tests"));
        assert_eq!(prompt_body("❯\u{a0} fix the tests"), Some("fix the tests"));
        assert_eq!(prompt_body("$\u{a0}"), Some(""));
        assert_eq!(prompt_body("$HOME/bin"), None);
        for pane in [
            format!("{STATUS}\n{MODE}\n$\u{a0} fix the tests"),
            format!("you: hi\nclaude: hello\n{STATUS}\n$\u{a0} fix the tests\n{MODE}\n"),
        ] {
            let reading = read_claude_screen(&pane);
            assert_eq!(reading.state, ScreenState::Drafted, "{pane:?}");
            assert!(reading.evidence.ends_with("fix the tests"), "{reading:?}");
        }
        let empty = format!("{STATUS}\n{MODE}\n$\u{a0}");
        assert_eq!(read_claude_screen(&empty).state, ScreenState::Ready);
    }

    const QUESTION: &str = "claude: I need a choice.\n\
                            Which database should the service use?\n\
                            1. PostgreSQL\n\
                            2. SQLite\n\
                            3. Type something.\n\
                            Select with numbers [1-3]. Then Enter to submit or Escape to cancel:\n";

    const TOOL: &str = "Bash command\n\
                        rm -rf target/tmp\n\
                        Do you want to proceed?\n\
                        1. Yes\n\
                        2. Yes, and don't ask again for rm commands\n\
                        3. No, and tell Claude what to do differently\n\
                        Select with numbers [1-3]. Then Enter to submit or Escape to cancel:\n\
                        Esc to cancel\n";

    #[test]
    fn a_question_or_tool_dialog_footer_is_a_permission() {
        for pane in [
            QUESTION.to_string(),
            TOOL.to_string(),
            format!("{QUESTION}\n\n\n"),
            "Select with numbers [1-2]. Then Enter to submit or Escape to cancel: Esc to cancel\n"
                .to_string(),
        ] {
            assert!(is_choice_footer(&pane), "{pane:?}");
            assert!(!is_trust_dialog(&pane), "{pane:?}");
            let reading = read_claude_screen(&pane);
            assert_eq!(reading.state, ScreenState::Permission, "{pane:?}");
            assert!(
                reading.evidence.starts_with("Select with numbers ["),
                "{reading:?}"
            );
            assert!(!reading.state.accepts_input());
        }
    }

    #[test]
    fn the_footers_words_elsewhere_are_no_permission() {
        let quoted = format!(
            "claude: It ends with Select with numbers [1-3]. Then Enter to submit or Escape \
             to cancel:\nSelect with numbers [1-3]. Then Enter to submit or Escape to cancel:\n\
             {STATUS}\n{MODE}\n$ "
        );
        assert!(!is_choice_footer(&quoted));
        assert_eq!(read_claude_screen(&quoted).state, ScreenState::Ready);
        for prose in [
            "Select with numbers or letters, then press Enter.\n",
            "claude: Select with numbers [1-3]. Then Enter to submit or Escape to cancel:\n",
            "Select with numbers []. Then Enter to submit or Escape to cancel:\n",
            "Select with numbers [1-3]. Then Enter to submit or Escape to cancel: and more\n",
            "Select with numbers [1-3]. Then Enter to submit or Escape to cancel:\nplain text\n",
        ] {
            assert!(!is_choice_footer(prose), "{prose:?}");
            assert_ne!(
                read_claude_screen(prose).state,
                ScreenState::Permission,
                "{prose:?}"
            );
        }
        let trust = "Quick safety check: Is this a project you created or one you trust?\n\
                     y. Yes, I trust this folder\nn. No, exit\nEnter y/n:\n\
                     Enter to confirm · Esc to cancel\n";
        assert!(is_trust_dialog(trust));
        assert!(!is_choice_footer(trust));
        assert_eq!(read_claude_screen(trust).state, ScreenState::Unknown);
    }

    #[test]
    fn spinner_words_may_hold_an_apostrophe_or_a_hyphen() {
        for line in [
            "Beboppin'…",
            "Beboppin'… (12s)",
            "Beboppin’…",
            "Topsy-turvying…",
            "Nucleating…",
        ] {
            assert!(spinner_word(line), "{line}");
        }
        for line in ["'…", "-…", "…", "two words…", "Beboppin'… and more", "1st…"] {
            assert!(!spinner_word(line), "{line}");
        }
    }

    #[test]
    fn an_interrupt_hint_on_a_status_line_is_a_running_turn() {
        let herdr = format!(
            "you: run the tests\nBeboppin'… (12s)\n{STATUS}\n\
             bypass permissions on · esc to interrupt\n$ "
        );
        let tail: Vec<&str> = herdr.lines().collect();
        let region = activity_region(&tail, tail.len() - 1);
        assert_eq!(
            region.first(),
            Some(&"bypass permissions on · esc to interrupt")
        );
        assert_eq!(region.len(), 2, "{region:?}");
        let reading = read_claude_screen(&herdr);
        assert_eq!(reading.state, ScreenState::Busy, "{reading:?}");
        assert!(!reading.state.accepts_input());
        let hint =
            format!("you: run the tests\n{STATUS}\nbypass permissions on · esc to interrupt\n$ ");
        assert_eq!(read_claude_screen(&hint).state, ScreenState::Busy);
        let spinner = format!("you: run the tests\nBeboppin'…\n{STATUS}\n{MODE}\n$ ");
        assert_eq!(read_claude_screen(&spinner).state, ScreenState::Busy);
        let done =
            format!("you: run the tests\n✻ Bebopped for 12s · done 9:20 PM\n{STATUS}\n{MODE}\n$ ");
        assert_eq!(read_claude_screen(&done).state, ScreenState::Ready);
    }
}

#[cfg(test)]
mod strip_ansi_tests {
    use super::strip_ansi;

    #[test]
    fn strip_ansi_handles_multibyte_after_esc_and_three_byte_nf_sequences() {
        assert_eq!(strip_ansi("x\x1b❯ 1. Allow"), "x❯ 1. Allow");
        assert_eq!(strip_ansi("\x1b(Bhello\x1b(0world"), "helloworld");
        assert_eq!(
            strip_ansi("a\x1b7b\x1b]2;title\x1b\\c\x1b[36md\x1b[0m"),
            "abcd"
        );
        assert_eq!(strip_ansi("tail\x1b"), "tail");
    }
}
