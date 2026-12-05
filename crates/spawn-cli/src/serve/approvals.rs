//! `GET /api/approvals` and `POST /api/approvals/<session_id>/act` (issue
//! #91 P1a): the prompts a person must answer, found deterministically on
//! the live panes, and the one click that answers one.
//!
//! No agent protocol is spoken (no ACP): the engines (Claude Code, Codex
//! CLI, AGY CLI, OpenCode) run in Spawn's terminal host as ever (Herdr,
//! `config::terminal_host`), and what each shows is read from the
//! tail of its pane, as `/api/sessions/<id>/pane` reads it, by [`detect`]: a fixed
//! set of text rules, the same for every engine, no model involved. An
//! answer is the named keys (spawn-core `NamedKey`, the digits `digit1` to
//! `digit9` of a numbered choice included) or the text a person could
//! press or type from the agent page, submitted through `spawn_human_key`
//! and `spawn_human_input` as the `spawn_human` login, so every click is a
//! command on the record, `principal` `human`, which the Bridge sends into
//! the pane.
//!
//! The read:
//!
//! ```text
//! { "generated_at_ms": ..., "items": [{
//!     "id": "session_worker_a:3f2c...",   // see below
//!     "kind": "choice" | "permission" | "yes_no" | "confirm" | "attention" | "mission_halted",
//!     "session_id", "agent_id",           // null for a mission's item
//!     "backend": "herdr" | null,          // legacy records may carry "tmux"
//!     "label": "...",                     // what it asks, in a few words
//!     "summary": "...",                   // its question line, when one is read
//!     "excerpt": "...",                   // the pane's last lines (masked, bounded)
//!     "options": [{"id", "label", "keys": ["digit1"], "text": null, "danger": false,
//!                  "action": "allow" | "allow_always" | "deny" | "keys" | "resume"}],
//!     "judgement": {state, needs_human, attention, reason} | null,
//!     "ask": {"what": "question", "text": "..." | null} | {"what": "permission"}
//!          | {"what": "end_stalled"} | null,  // attention only: what it waits on
//!     "resume": {"endpoint": "/api/missions/<id>/resume", "halt": <event>},  // mission_halted only
//!     "detected_at_ms": ...
//! }], "warnings": [...] }
//! ```
//!
//! An item's `id` is `<session_id>:<16 hex>`, FNV-1a ([`fnv1a`]) over the
//! prompt's kind, its question, its body and its answers' labels,
//! normalized (whitespace collapsed, case kept: `git branch -D main` and
//! `git branch -d main` are two prompts). The body is what the
//! dialog asks to approve ([`dialog_body`]): in a drawn frame every line
//! from the frame's top to the first answer; without one the lines between
//! the question and the answers and the lines above the question up to a
//! rule, a frame, a spinner, two blank lines or [`BODY_ABOVE`] lines. So
//! the same question with the same answers over `rm -rf target` and over
//! `rm -rf /home/...` are two ids, and a click made for one presses nothing
//! on the other; the same prompt has the same id however its pane's other
//! lines (a spinner, a timer, output above the dialog) or its cursor move,
//! in every build.
//!
//! The prompts [`detect`] finds in the pane's last [`TAIL_LINES`] lines,
//! first found first: numbered choices (`1. Yes` / `❯ 2. Yes, and don't
//! ask again` / `3. No`, at least two, numbered from 1, each its digit key),
//! only as a dialog: the last thing on the pane (at most [`FOOTER_LINES`]
//! lines under it) with a cursor mark on one of them (`❯ › → ▶ ▌`; `●` and
//! `>` begin replies and quotes, so they count only with the next two),
//! inside a drawn frame, or above a key footer (a working spinner's `esc to
//! interrupt` is none); a numbered list an agent wrote is none; permission
//! buttons at the pane's bottom (`Allow once`, `Always
//! allow`/`Allow always`, `Deny`/`Reject`; Enter allows, Esc denies); a
//! yes/no question (`(y/N)`, `[Y/n]`, `(yes/no)`; `y` or `n`, then Enter);
//! a confirm (`Enter to confirm`, `Press Enter`, `Esc to cancel`). An
//! answer's action is read from its label by whole words. A live session
//! whose status waits on its owner (`needs_owner`, agent_status.rs: an open
//! question, a permission dialog, an end that keeps failing) with no prompt
//! found is an `attention` item without options (a person types); its `ask`
//! says what it waits on and its label the question, when one was read. The
//! judge's opinion alone (`needs_human`, `attention`) makes no item: an
//! agent idle at its prompt after naming things for its owner waits on
//! nobody, and the status never says it does. A halted mission is a
//! `mission_halted` item whose one option, `resume`, is done through its
//! `resume.endpoint` with its `resume.halt`.
//!
//! The engines' key maps (Claude Code's and Codex CLI's digits, OpenCode's
//! Enter / Right Enter / Esc) are checked against hand-written screens of
//! their dialogs (the tests), not yet against live panes of every engine
//! and version: a dialog drawn otherwise may be found as no prompt (then an
//! `attention` item) until a fixture of it is added.
//!
//! The act, `POST /api/approvals/<session_id>/act`: `{"action": "allow" |
//! "allow_always" | "deny" | "keys" | "text", "approval_id"?: "<item id>",
//! "choice_id"?: "<option id>", "keys"?: [...], "text"?: "...", "key":
//! "<idempotency key>"}` (the key
//! may come in an `Idempotency-Key` header), or `{"probe": true}`, with
//! every guard of `POST /api/sessions/<id>/input` in its order. `allow`,
//! `allow_always` and `deny` need `approval_id`, the `id` of the item the
//! page showed (400 without): the pane is read again now, and the keys of
//! the answer are pressed only when the prompt showing has that id; 409,
//! nothing pressed, when no prompt shows, another one does (a page not
//! refreshed), or it offers no such answer. `choice_id`, the option's `id`,
//! names the answer meant: that option is pressed, and it must be of the
//! action asked (409 otherwise); without it an action several options share
//! is ambiguous (409, nothing pressed). `keys` presses the named keys given
//! (1 to [`MAX_KEYS`]); with an `approval_id` (needed with a `choice_id`)
//! only while that prompt shows (409 otherwise), and with a `choice_id`
//! they are that option's keys (any `keys` given must be the same). `text`
//! types a text. Bare `keys` and `text` read no pane. Each key is its own command (idempotency key
//! `<key>:<n>`), a text one (`<key>`); a retried POST makes none again.
//! 202 `{session_id, action, command_ids, keys, text, principal}`; 404 for
//! a session no agent has used; 409 for one that runs no execution, or a
//! key another request used.

use serde_json::{Value, json};
use spawn_core::command::NamedKey;
use spawn_core::id::{IdempotencyKey, SessionId, TerminalName, WorkspaceId};
use spawn_core::port::TerminalHost;
use tiny_http::{Method, Request};

use super::{
    BAD_REQUEST, Shared, auth_token::AuthPrincipal, checkout_human, idempotency, json_response,
    not_allowed, now_ms, session_id, typed_text, write_body,
};

/// The pane lines a prompt is looked for in (the bottom of the screen).
pub(super) const TAIL_LINES: usize = 30;
/// The pane lines an item's excerpt keeps, and its bytes at most.
const EXCERPT_LINES: usize = 12;
const EXCERPT_BYTES: usize = 1500;
/// The most keys one act presses.
pub(super) const MAX_KEYS: usize = 8;

/// Closed action kind of a detected prompt [`Choice`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ChoiceAction {
    Allow,
    AllowAlways,
    Deny,
    Keys,
}

impl ChoiceAction {
    /// Canonical wire name of this action.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::AllowAlways => "allow_always",
            Self::Deny => "deny",
            Self::Keys => "keys",
        }
    }
}

/// One answer a prompt offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Choice {
    pub(crate) id: String,
    pub(crate) label: String,
    pub(crate) keys: Vec<NamedKey>,
    pub(crate) danger: bool,
    pub(crate) action: ChoiceAction,
}

/// A prompt found on a pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Prompt {
    pub(crate) kind: &'static str,
    pub(crate) label: String,
    pub(crate) summary: Option<String>,
    pub(crate) choices: Vec<Choice>,
    /// The choice the prompt's cursor stands on (its id), when one is drawn.
    pub(crate) cursor: Option<String>,
    /// The dialog's body, normalized, one entry a line ([`dialog_body`]):
    /// what it asks to approve (the command, the file, the tool's input),
    /// which its id holds.
    pub(crate) body: Vec<String>,
}

impl Choice {
    fn json(&self) -> Value {
        json!({
            "id": self.id, "label": self.label,
            "keys": self.keys.iter().map(|key| key.name()).collect::<Vec<_>>(),
            "text": null, "danger": self.danger, "action": self.action,
        })
    }
}

/// FNV-1a, 64 bits: a hash that is the same in every build and process
/// (`DefaultHasher` promises neither), for ids a page sends back.
pub(crate) fn fnv1a(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// Whitespace collapsed, case kept: what an id is computed over. Case is
/// kept because it can be the whole difference between two commands
/// (`git branch -D main` and `git branch -d main`), and a pane does not
/// change a line's case while the same prompt shows.
pub(crate) fn normalized(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

impl Prompt {
    /// The prompt's id on `session`: its kind, its question, its body (the
    /// command or input it asks to approve) and its answers' labels,
    /// normalized and hashed ([`fnv1a`]). The rest of the pane (a spinner, a
    /// timer, output above the dialog, where its cursor stands) does not
    /// move it; another prompt, or the same question over another command,
    /// has another.
    pub(crate) fn id(&self, session: &str) -> String {
        let mut basis = vec![self.kind.to_string()];
        basis.push(normalized(self.summary.as_deref().unwrap_or(&self.label)));
        basis.push(format!("body {}", self.body.len()));
        basis.extend(self.body.iter().cloned());
        basis.push(format!("answers {}", self.choices.len()));
        basis.extend(self.choices.iter().map(|choice| normalized(&choice.label)));
        format!("{session}:{:016x}", fnv1a(&basis.join("\n")))
    }
}

/// The selection marks an engine draws on its dialog's current choice.
const CURSOR_MARKS: [char; 7] = ['❯', '›', '>', '→', '▶', '●', '▌'];

/// The marks that are a dialog's cursor and nothing else. `>` (a quote, an
/// echoed message) and `●` (a reply's bullet) also begin lines an agent
/// wrote, so they are no evidence of a dialog on their own.
const STRONG_MARKS: [char; 5] = ['❯', '›', '→', '▶', '▌'];

/// The most non-blank lines of a dialog's body read above its question
/// when it has no frame.
const BODY_ABOVE: usize = 8;

/// Whether a line is a working engine's status (a spinner, a timer, `esc
/// to interrupt`): never part of a dialog, its body or its key footer.
fn status_line(line: &str) -> bool {
    let lower = line.to_lowercase();
    has_word(&lower, "to interrupt")
        || bare(line).chars().next().is_some_and(|first| {
            matches!(
                first,
                '✻' | '✶'
                    | '✳'
                    | '✢'
                    | '✽'
                    | '✺'
                    | '✹'
                    | '✷'
                    | '✸'
                    | '◐'
                    | '◓'
                    | '◑'
                    | '◒'
            ) || ('\u{2800}'..='\u{28ff}').contains(&first)
        })
}

/// Whether a line is a drawn rule (`────`, `━━━`): a dialog's top edge when
/// it has no box.
fn rule(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.chars().count() >= 3
        && trimmed
            .chars()
            .all(|character| matches!(character, '─' | '━' | '═' | '-' | '▔' | '▁' | '╌' | '┄'))
}

/// The lines a dialog shows before its first answer at `first`, normalized,
/// blank and status lines left out: in a frame, every line from the
/// frame's top; without one, the lines between its question (`question`)
/// and its answers and the lines above the question up to a rule, a frame,
/// a status line, two blank lines or [`BODY_ABOVE`] lines, whichever comes
/// first. What is above that (output, a spinner) is not the dialog's.
fn dialog_body(lines: &[&str], question: Option<usize>, first: usize) -> Vec<String> {
    let first = first.min(lines.len());
    let top = if lines.get(first).is_some_and(|line| framed(line)) {
        let mut top = first;
        while top > 0 && framed(lines[top - 1]) {
            top -= 1;
        }
        top
    } else {
        let mut top = question.unwrap_or(first).min(first);
        let (mut kept, mut blanks) = (0, 0);
        while top > 0 && kept < BODY_ABOVE {
            let line = lines[top - 1];
            if rule(line) || framed(line) || status_line(line) {
                break;
            }
            if bare(line).is_empty() {
                blanks += 1;
                if blanks == 2 {
                    break;
                }
            } else {
                (kept, blanks) = (kept + 1, 0);
            }
            top -= 1;
        }
        top
    };
    lines[top..first]
        .iter()
        .filter(|line| !status_line(line))
        .map(|line| normalized(bare(line)))
        .filter(|line| !line.is_empty())
        .collect()
}

/// A line without the box-drawing frame engines draw around a dialog
/// (`│ ❯ 1. Yes │`), trimmed; selection marks stay.
fn bare(line: &str) -> &str {
    line.trim_matches(|character: char| {
        character.is_whitespace()
            || matches!(
                character,
                '│' | '┃' | '║' | '|' | '╭' | '╮' | '╰' | '╯' | '─' | '▐' | '█'
            )
    })
}

/// Whether a line is part of a drawn dialog: a box-drawing frame.
fn framed(line: &str) -> bool {
    line.chars()
        .any(|character| matches!(character, '│' | '┃' | '║' | '╭' | '╮' | '╰' | '╯'))
}

/// Whether a line is a dialog's key footer (`Enter to confirm · Esc to
/// cancel`, `↑/↓ to select`).
fn key_footer(line: &str) -> bool {
    if status_line(line) {
        return false;
    }
    let lower = line.to_lowercase();
    lower.contains('↑')
        || lower.contains('↓')
        || [
            "esc",
            "enter",
            "to select",
            "to confirm",
            "to cancel",
            "to navigate",
        ]
        .iter()
        .any(|word| has_word(&lower, word))
}

/// A numbered choice's line: `1. Yes`, `❯ 2) No`, `> 3. Always` → its
/// digit, its label, and the mark before it, if any.
fn numbered(line: &str) -> Option<(u8, String, Option<char>)> {
    let line = bare(line);
    let unmarked = line.trim_start_matches(CURSOR_MARKS).trim_start();
    let cursor = line.chars().next().filter(|_| unmarked.len() < line.len());
    let unmarked = unmarked.trim_start_matches(['○', '*', '-']).trim_start();
    let mut characters = unmarked.chars();
    let digit = characters.next()?.to_digit(10)?;
    let rest = characters.as_str();
    let label = rest
        .strip_prefix('.')
        .or_else(|| rest.strip_prefix(')'))?
        .trim();
    (!label.is_empty() && (1..=9).contains(&digit))
        .then(|| (u8::try_from(digit).unwrap_or(0), clip(label, 120), cursor))
}

fn clip(text: &str, chars: usize) -> String {
    text.chars().take(chars).collect()
}

/// The words of a text, lowercase: letters, digits and apostrophes.
fn words(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split(|character: char| !(character.is_alphanumeric() || matches!(character, '\'' | '’')))
        .filter(|word| !word.is_empty())
        .map(|word| word.replace('’', "'"))
        .collect()
}

/// Whether `text` (lowercase) holds `phrase` as whole words.
fn has_word(text: &str, phrase: &str) -> bool {
    let text = words(text);
    let phrase = words(phrase);
    !phrase.is_empty()
        && text
            .windows(phrase.len())
            .any(|window| window == phrase.as_slice())
}

/// What an answer's label does, by whole words: `allow_always` (always,
/// don't ask again, allow all, for this session), `deny` (it begins with
/// no, deny, reject, cancel, decline or abort), `allow` (it begins with
/// yes, allow, approve, proceed, accept, ok or okay), else `keys`. "Node
/// 18", "Normal mode", "Okta login", "Runtime only" and "Continue without
/// saving" are none of them.
fn action_of(label: &str) -> ChoiceAction {
    let lower = label.to_lowercase();
    let first = words(&lower).into_iter().next().unwrap_or_default();
    let always = [
        "always",
        "don't ask again",
        "dont ask again",
        "do not ask again",
        "allow all",
        "for this session",
    ]
    .iter()
    .any(|phrase| has_word(&lower, phrase));
    if always {
        ChoiceAction::AllowAlways
    } else if ["no", "deny", "reject", "cancel", "decline", "abort"].contains(&first.as_str()) {
        ChoiceAction::Deny
    } else if ["yes", "allow", "approve", "proceed", "accept", "ok", "okay"]
        .contains(&first.as_str())
    {
        ChoiceAction::Allow
    } else {
        ChoiceAction::Keys
    }
}

/// Whether an answer grants more than this one step (always, every
/// command, bypassing permissions): the page asks again before it.
fn dangerous(label: &str) -> bool {
    let lower = label.to_lowercase();
    action_of(label) == ChoiceAction::AllowAlways
        || has_word(&lower, "bypass")
        || has_word(&lower, "skip permissions")
        || has_word(&lower, "dangerously")
}

/// The line that asks, above the prompt's first answer line: the nearest
/// one ending in `?`, else the nearest one naming a permission.
fn question(lines: &[&str], before: usize) -> Option<String> {
    question_at(lines, before).map(|at| clip(bare(lines[at]), 200))
}

/// Where [`question`]'s line is.
fn question_at(lines: &[&str], before: usize) -> Option<usize> {
    let above = &lines[..before.min(lines.len())];
    let asks = |line: &&&str| bare(line).ends_with('?');
    let names = |line: &&&str| {
        let lower = line.to_lowercase();
        [
            "permission",
            "allow",
            "approve",
            "proceed",
            "confirm",
            "want to",
        ]
        .iter()
        .any(|word| has_word(&lower, word))
    };
    let back = |test: &dyn Fn(&&&str) -> bool| {
        above
            .iter()
            .rev()
            .take(8)
            .position(|line| test(&line))
            .map(|from_end| above.len() - 1 - from_end)
    };
    back(&asks)
        .or_else(|| back(&names))
        .filter(|at| !bare(lines[*at]).is_empty())
}

/// The prompt a pane's text shows at its bottom, if any (module doc).
pub(crate) fn detect(text: &str) -> Option<Prompt> {
    let all: Vec<&str> = text.lines().collect();
    let mut end = all.len();
    while end > 0 && bare(all[end - 1]).is_empty() {
        end -= 1;
    }
    let lines = &all[end.saturating_sub(TAIL_LINES)..end];
    numbered_prompt(lines)
        .or_else(|| button_prompt(lines))
        .or_else(|| yes_no_prompt(lines))
        .or_else(|| confirm_prompt(lines))
}

/// The lines after `at` that show anything (a frame's edge, a rule and a
/// spinner included).
fn below<'a>(lines: &[&'a str], at: usize) -> Vec<&'a str> {
    lines[at + 1..]
        .iter()
        .copied()
        .filter(|line| !line.trim().is_empty())
        .collect()
}

/// The last run of numbered choices from 1 (at least two, each the next
/// number, other lines between allowed: a choice's second line) that is a
/// dialog, not prose. A dialog is the last thing on its pane: at most
/// [`FOOTER_LINES`] lines below its last choice (a frame's edge, a key
/// footer), and then a cursor mark ([`STRONG_MARKS`]) stands on one of its
/// choices, or the run is inside a drawn frame, or a key footer is below it
/// (a working spinner's `esc to interrupt` is none). A list an agent wrote
/// in its reply (`1. Build 2. Test`, `● 1. ...`, a quoted `> 1. ...`) and
/// left on screen, an idle input box or a spinner under it, is none. Each
/// choice is its digit (`digit1` to `digit9`), wherever the cursor stands.
fn numbered_prompt(lines: &[&str]) -> Option<Prompt> {
    let found: Vec<(usize, u8, String, Option<char>)> = lines
        .iter()
        .enumerate()
        .filter_map(|(at, line)| {
            numbered(line).map(|(digit, label, cursor)| (at, digit, label, cursor))
        })
        .collect();
    let start = found.iter().rposition(|(_, digit, _, _)| *digit == 1)?;
    let mut run = vec![found[start].clone()];
    for next in &found[start + 1..] {
        if next.1 == run.last().map_or(0, |last| last.1) + 1 {
            run.push(next.clone());
        } else {
            break;
        }
    }
    if run.len() < 2 {
        return None;
    }
    let (first, last) = (run[0].0, run[run.len() - 1].0);
    let after = below(lines, last);
    let marked = run
        .iter()
        .any(|(_, _, _, mark)| mark.is_some_and(|mark| STRONG_MARKS.contains(&mark)));
    let evidence = marked
        || lines[first..=last].iter().any(|line| framed(line))
        || after.iter().any(|line| key_footer(line));
    if after.len() > FOOTER_LINES || !evidence {
        return None;
    }
    let choices: Vec<Choice> = run
        .iter()
        .filter_map(|(_, digit, label, _)| {
            Some(Choice {
                id: format!("choice{digit}"),
                label: label.clone(),
                keys: vec![NamedKey::digit(*digit)?],
                danger: dangerous(label),
                action: action_of(label),
            })
        })
        .collect();
    let cursor = run
        .iter()
        .find(|(_, _, _, mark)| mark.is_some())
        .map(|(_, digit, _, _)| format!("choice{digit}"));
    let asked = question_at(lines, first);
    let summary = question(lines, first);
    let permission = choices
        .iter()
        .any(|choice| choice.action != ChoiceAction::Keys);
    Some(Prompt {
        kind: if permission { "permission" } else { "choice" },
        label: summary
            .clone()
            .unwrap_or_else(|| format!("{} numbered choices", choices.len())),
        summary,
        choices,
        cursor,
        body: dialog_body(lines, asked, first),
    })
}

/// The most non-blank lines under a numbered dialog's last choice (its
/// frame's bottom, a key footer) for it to count as at the pane's bottom.
const FOOTER_LINES: usize = 3;

/// `Allow once` / `Always allow` / `Deny` buttons on one line or a few, at
/// the pane's bottom (at most [`FOOTER_LINES`] lines under them); a
/// numbered or quoted list line naming them is none.
fn button_prompt(lines: &[&str]) -> Option<Prompt> {
    let at = lines.iter().rposition(|line| {
        let lower = line.to_ascii_lowercase();
        lower.contains("allow once")
            || lower.contains("always allow")
            || lower.contains("allow always")
    })?;
    if numbered(lines[at]).is_some() || below(lines, at).len() > FOOTER_LINES {
        return None;
    }
    let window = lines[at.saturating_sub(2)..(at + 3).min(lines.len())]
        .join(" ")
        .to_ascii_lowercase();
    let mut choices = vec![Choice {
        id: "allow".to_string(),
        label: "Allow once".to_string(),
        keys: vec![NamedKey::Enter],
        danger: false,
        action: ChoiceAction::Allow,
    }];
    if window.contains("always allow") || window.contains("allow always") {
        choices.push(Choice {
            id: "allow_always".to_string(),
            label: "Always allow".to_string(),
            keys: vec![NamedKey::Right, NamedKey::Enter],
            danger: true,
            action: ChoiceAction::AllowAlways,
        });
    }
    choices.push(Choice {
        id: "deny".to_string(),
        label: if window.contains("reject") {
            "Reject"
        } else {
            "Deny"
        }
        .to_string(),
        keys: vec![NamedKey::Escape],
        danger: false,
        action: ChoiceAction::Deny,
    });
    let summary = question(lines, at);
    Some(Prompt {
        kind: "permission",
        label: summary
            .clone()
            .unwrap_or_else(|| "a permission request".to_string()),
        summary,
        choices,
        cursor: None,
        body: dialog_body(lines, question_at(lines, at), at),
    })
}

/// A yes/no question: `(y/N)`, `[Y/n]`, `(y/n)`, `(yes/no)` on one of the
/// last lines.
fn yes_no_prompt(lines: &[&str]) -> Option<Prompt> {
    let at = lines.iter().rposition(|line| {
        let lower = line.to_ascii_lowercase().replace(' ', "");
        ["(y/n)", "[y/n]", "(yes/no)", "[yes/no]"]
            .iter()
            .any(|mark| lower.contains(mark))
    })?;
    (lines.len() - at <= 3).then_some(())?;
    let line = clip(bare(lines[at]), 200);
    Some(Prompt {
        kind: "yes_no",
        label: line.clone(),
        summary: Some(line),
        choices: vec![
            Choice {
                id: "yes".to_string(),
                label: "Yes".to_string(),
                keys: vec![NamedKey::Y, NamedKey::Enter],
                danger: false,
                action: ChoiceAction::Allow,
            },
            Choice {
                id: "no".to_string(),
                label: "No".to_string(),
                keys: vec![NamedKey::N, NamedKey::Enter],
                danger: false,
                action: ChoiceAction::Deny,
            },
        ],
        cursor: None,
        body: dialog_body(lines, Some(at), at),
    })
}

/// A confirm: `Enter to confirm`, `Press Enter`, `[Enter]`, with `Esc to
/// cancel` or `[Esc]` for its cancel.
fn confirm_prompt(lines: &[&str]) -> Option<Prompt> {
    let at = lines.iter().rposition(|line| {
        let lower = line.to_ascii_lowercase();
        lower.contains("enter to confirm")
            || lower.contains("press enter")
            || lower.contains("[enter]")
            || lower.contains("enter to continue")
            || lower.contains("enter to select")
    })?;
    (lines.len() - at <= 4).then_some(())?;
    let lower = lines[at.saturating_sub(1)..lines.len()]
        .join(" ")
        .to_ascii_lowercase();
    let mut choices = vec![Choice {
        id: "confirm".to_string(),
        label: "Confirm (Enter)".to_string(),
        keys: vec![NamedKey::Enter],
        danger: false,
        action: ChoiceAction::Allow,
    }];
    if has_word(&lower, "esc") {
        choices.push(Choice {
            id: "cancel".to_string(),
            label: "Cancel (Esc)".to_string(),
            keys: vec![NamedKey::Escape],
            danger: false,
            action: ChoiceAction::Deny,
        });
    }
    let summary = question(lines, at);
    Some(Prompt {
        kind: "confirm",
        label: summary
            .clone()
            .unwrap_or_else(|| clip(bare(lines[at]), 200)),
        summary,
        choices,
        cursor: None,
        body: dialog_body(lines, question_at(lines, at), at),
    })
}

/// The last lines of a pane, masked, at most [`EXCERPT_LINES`] and
/// [`EXCERPT_BYTES`].
pub(super) fn excerpt(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut end = lines.len();
    while end > 0 && lines[end - 1].trim().is_empty() {
        end -= 1;
    }
    let kept: Vec<String> = lines[end.saturating_sub(EXCERPT_LINES)..end]
        .iter()
        .map(|line| clip(line.trim_end(), 200))
        .collect();
    let mut out = spawn_core::redact::redact(&kept.join("\n"));
    while out.len() > EXCERPT_BYTES {
        if let Some(cut) = out.find('\n') {
            out.drain(..=cut);
        } else {
            let mut cut = out.len() - EXCERPT_BYTES;
            while !out.is_char_boundary(cut) {
                cut += 1;
            }
            out.drain(..cut);
        }
    }
    out
}

/// What one live session shows, as [`items`] reads it.
#[derive(Debug, Clone, Default)]
pub(crate) struct Pane {
    pub(crate) session_id: String,
    pub(crate) agent_id: String,
    pub(crate) backend: Option<&'static str>,
    pub(crate) text: String,
    /// `{state, needs_human, attention, reason}` of its judgement, or null.
    pub(crate) judgement: Value,
    /// Its status on the fleet board (agent_status.rs), or null.
    pub(crate) status: Value,
}

/// An attention item's id: the session and a hash of the judge's reason.
fn attention_id(session: &str, reason: &str) -> String {
    format!(
        "{session}:{:016x}",
        fnv1a(&format!("attention\n{}", normalized(reason).to_lowercase()))
    )
}

/// What a session's status says it waits on its owner for (its `ask`,
/// agent_status.rs `needs_owner`), or none: only a fact of its records makes
/// an `attention` item, never the judge's opinion (module doc).
fn owner_ask(status: &Value) -> Option<&Value> {
    (status["kind"] == "needs_owner")
        .then(|| &status["ask"])
        .filter(|ask| ask["what"].is_string())
}

/// An `attention` item's label: the question it asked when one was read,
/// else what it waits on, in a few words.
fn ask_label(ask: &Value) -> String {
    match ask["what"].as_str() {
        Some("question") => ask["text"]
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map_or_else(|| "it asked a question".to_string(), |text| clip(text, 200)),
        Some("permission") => "a permission dialog is open".to_string(),
        Some("end_stalled") => "its end keeps failing: settle it".to_string(),
        _ => "it waits on its owner".to_string(),
    }
}

/// The items of the live `panes` and the `board`'s halted missions (the
/// store's mission board), each detected at `now`.
pub(super) fn items(panes: &[Pane], board: &Value, now: i64) -> Vec<Value> {
    let mut out = Vec::new();
    for pane in panes {
        let excerpt = excerpt(&pane.text);
        let item = |id: String,
                    kind: &str,
                    label: String,
                    summary: Option<String>,
                    options: Vec<Value>| {
            json!({
                "id": id,
                "kind": kind, "session_id": pane.session_id, "agent_id": pane.agent_id,
                "backend": pane.backend, "label": label, "summary": summary,
                "excerpt": excerpt, "options": options, "judgement": pane.judgement,
                "detected_at_ms": now,
            })
        };
        if let Some(prompt) = detect(&pane.text) {
            out.push(item(
                prompt.id(&pane.session_id),
                prompt.kind,
                prompt.label,
                prompt.summary,
                prompt.choices.iter().map(Choice::json).collect(),
            ));
        } else if let Some(ask) = owner_ask(&pane.status) {
            let label = ask_label(ask);
            let mut attention = item(
                attention_id(&pane.session_id, &label),
                "attention",
                label,
                None,
                Vec::new(),
            );
            attention["ask"] = ask.clone();
            out.push(attention);
        }
    }
    for mission in board["missions"].as_array().into_iter().flatten() {
        let (Some(id), Some(halt)) = (mission["id"].as_i64(), mission["halt"].as_object()) else {
            continue;
        };
        let event = halt.get("event").cloned().unwrap_or(Value::Null);
        let reason = halt
            .get("reason")
            .and_then(Value::as_str)
            .map(|reason| clip(reason, 300));
        out.push(json!({
            "id": format!("mission:{id}:{}", event),
            "kind": "mission_halted", "session_id": null, "agent_id": null, "backend": null,
            "label": format!("mission {id} is halted"),
            "summary": reason, "excerpt": reason.clone().unwrap_or_default(),
            "options": [{
                "id": "resume", "label": "Resume the mission", "keys": [], "text": null,
                "danger": false, "action": "resume",
            }],
            "resume": {"endpoint": format!("/api/missions/{id}/resume"), "halt": event},
            "judgement": null,
            "detected_at_ms": halt.get("at_ms").and_then(Value::as_i64).unwrap_or(now),
        }));
    }
    out
}

/// The backend of this process's terminal host.
fn backend(host: &spawn_host::LocalTerminalHost) -> &'static str {
    match host {
        spawn_host::LocalTerminalHost::HerdrCore(_)
        | spawn_host::LocalTerminalHost::HerdrPool(_) => "herdr",
    }
}

/// The pane tail of execution `execution` of `agent` in `session`, as
/// `/api/sessions/<id>/pane` reads it (nothing when it cannot be captured),
/// masked as that page masks it: as it is only when the session's newest
/// start is positively Claude Code's (decision C2, N4: a failed lookup
/// masks; `spawn_core::driver::excerpt_for`).
pub(crate) fn capture(
    host: &spawn_host::LocalTerminalHost,
    store: &spawn_postgres::PostgresStore,
    session: &SessionId,
    execution: &spawn_core::id::ExecutionId,
    agent: &str,
) -> Result<String, String> {
    let terminal = TerminalName::for_execution(execution);
    let root = crate::env_or("SPAWN_WORKSPACE_ROOT", "/tmp");
    let workspace =
        WorkspaceId::new(format!("{agent}:{root}/{agent}")).map_err(|error| error.to_string())?;
    let raw = host
        .capture_tail(&terminal, &workspace, TAIL_LINES + 10)
        .unwrap_or_default();
    let engine = store.latest_engine(session).ok().flatten();
    Ok(spawn_core::driver::excerpt_for(engine.as_deref(), &raw))
}

/// The tail of `session`'s live pane; `None` when it runs no execution.
fn live_tail(
    store: &spawn_postgres::PostgresStore,
    host: &spawn_host::LocalTerminalHost,
    session: &SessionId,
    agent: &str,
) -> Result<Option<String>, String> {
    let latest = store
        .executions(session)
        .map_err(|error| error.to_string())?
        .into_iter()
        .next();
    let Some(execution) = latest.filter(|execution| execution.ended_at.is_none()) else {
        return Ok(None);
    };
    capture(host, store, session, &execution.execution_id, agent).map(Some)
}

struct LivePaneTarget {
    session: String,
    agent: String,
    terminal: TerminalName,
    workspace: WorkspaceId,
    judgement: Value,
    status: Value,
}

fn collect_live_targets(
    board: &Value,
    warnings: &mut Vec<String>,
) -> (Vec<LivePaneTarget>, Vec<SessionId>) {
    let root = crate::env_or("SPAWN_WORKSPACE_ROOT", "/tmp");
    let mut targets = Vec::new();
    let mut session_ids = Vec::new();
    for row in board.as_array().into_iter().flatten() {
        let (Some(session), Some(agent), Some(execution)) = (
            row["session_id"].as_str(),
            row["agent_id"].as_str(),
            row["execution_id"].as_str(),
        ) else {
            continue;
        };
        if row["live"] != true {
            continue;
        }
        let parsed = SessionId::new(session)
            .map_err(|error| error.to_string())
            .and_then(|session_id| {
                let execution_id = spawn_core::id::ExecutionId::new(execution)
                    .map_err(|error| error.to_string())?;
                let workspace = WorkspaceId::new(format!("{agent}:{root}/{agent}"))
                    .map_err(|error| error.to_string())?;
                Ok((session_id, execution_id, workspace))
            });
        let (session_id, execution_id, workspace) = match parsed {
            Ok(parts) => parts,
            Err(error) => {
                warnings.push(format!("approvals: {session}: {error}"));
                continue;
            }
        };
        session_ids.push(session_id);
        let obs = &row["judgement"];
        let judgement = if obs.is_object() {
            json!({
                "state": obs["state"], "needs_human": obs["needs_human"],
                "attention": obs["attention"], "reason": obs["reason"],
            })
        } else {
            Value::Null
        };
        targets.push(LivePaneTarget {
            session: session.to_string(),
            agent: agent.to_string(),
            terminal: TerminalName::for_execution(&execution_id),
            workspace,
            judgement,
            status: row["status"].clone(),
        });
    }
    (targets, session_ids)
}

fn capture_panes_with_engines(
    host: &spawn_host::LocalTerminalHost,
    targets: Vec<LivePaneTarget>,
    engines: &std::collections::HashMap<String, String>,
) -> Vec<Pane> {
    let backend_name = Some(backend(host));
    let capture_one = |target: LivePaneTarget| -> Pane {
        let raw = host
            .capture_tail(&target.terminal, &target.workspace, TAIL_LINES + 10)
            .unwrap_or_default();
        let engine = engines.get(&target.session).map(String::as_str);
        let text = spawn_core::driver::excerpt_for(engine, &raw);
        Pane {
            session_id: target.session,
            agent_id: target.agent,
            backend: backend_name,
            text,
            judgement: target.judgement,
            status: target.status,
        }
    };
    if targets.len() < 2 {
        return targets.into_iter().map(capture_one).collect();
    }
    let worker_count = targets.len().min(4);
    let slots: Vec<std::sync::Mutex<Option<LivePaneTarget>>> = targets
        .into_iter()
        .map(|t| std::sync::Mutex::new(Some(t)))
        .collect();
    let total = slots.len();
    let next_idx = std::sync::atomic::AtomicUsize::new(0);
    let mut out: Vec<Option<Pane>> = (0..total).map(|_| None).collect();
    let results = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(worker_count);
        for _ in 0..worker_count {
            let slots = &slots;
            let next_idx = &next_idx;
            handles.push(scope.spawn(move || {
                let mut local = Vec::new();
                loop {
                    let idx = next_idx.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(slot) = slots.get(idx) else {
                        break;
                    };
                    let Some(target) = slot
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .take()
                    else {
                        continue;
                    };
                    local.push((idx, capture_one(target)));
                }
                local
            }));
        }
        let mut merged = Vec::with_capacity(total);
        for handle in handles {
            if let Ok(local) = handle.join() {
                merged.extend(local);
            }
        }
        merged
    });
    for (idx, pane) in results {
        out[idx] = Some(pane);
    }
    out.into_iter().flatten().collect()
}

/// `GET /api/approvals` (module doc).
pub(super) fn approvals() -> Result<Value, String> {
    approvals_with(None, None)
}

/// [`approvals`], optionally reusing prefetched `fleet_board` and
/// `mission_board` JSON from callers like `/api/home`, and dropping the DB pool
/// slot before capturing live panes over Herdr UDS.
pub(super) fn approvals_with(
    prefetched_board: Option<&Value>,
    prefetched_missions: Option<&Value>,
) -> Result<Value, String> {
    let mut warnings = Vec::new();
    let (targets, engines, board, ledger, clock, now) = {
        let store = super::open_store()?;
        let board_owned;
        let fleet = if let Some(board) = prefetched_board {
            board
        } else {
            let mut loaded = store.fleet_board().map_err(|error| error.to_string())?;
            super::agent_status::with_status(&mut loaded);
            board_owned = loaded;
            &board_owned
        };
        let (targets, session_ids) = collect_live_targets(fleet, &mut warnings);
        let engines = store.latest_engines(&session_ids).unwrap_or_default();
        let board = match prefetched_missions {
            Some(board) => board.clone(),
            None => store.mission_board(50).unwrap_or_else(|error| {
                warnings.push(format!("approvals: the missions: {error}"));
                Value::Null
            }),
        };
        let now = now_ms();
        let ledger = store
            .commands_by(crate::resolve::PRINCIPAL, 500)
            .map_or_else(
                |error| {
                    warnings.push(format!("approvals: the resolver's commands: {error}"));
                    crate::resolve::Ledger::default()
                },
                |commands| crate::resolve::Ledger::from_json(&commands),
            );
        let clock = store.now_ms().unwrap_or(now);
        (targets, engines, board, ledger, clock, now)
    };
    let host = crate::config::terminal_host()?;
    let panes = capture_panes_with_engines(&host, targets, &engines);
    let mut listed = items(&panes, &board, now);
    // What the resolver did and may do on each session's item (additive):
    // `{state, answered, breaker}` (`crate::resolve::auto_for`).
    let (mode, _) = crate::resolve::Mode::from_env();
    for item in &mut listed {
        if let Some(session) = item["session_id"].as_str().map(str::to_string) {
            item["auto"] = crate::resolve::auto_for(mode, &ledger, &session, clock);
        }
    }
    Ok(json!({
        "items": listed,
        "generated_at_ms": now,
        "warnings": warnings,
    }))
}

/// The prompt `session` shows now, read again for an act.
fn prompt_now(session: &SessionId) -> Result<Option<Prompt>, String> {
    let store = super::open_store()?;
    let agent = store
        .state(session)
        .map_err(|error| error.to_string())?
        .map(|state| state.agent_id.to_string())
        .ok_or_else(|| format!("no agent has used {}", session.as_str()))?;
    let host = crate::config::terminal_host()?;
    Ok(live_tail(&store, &host, session, &agent)?.and_then(|tail| detect(&tail)))
}

/// Target prompt & optional button selection for `allow`, `allow_always`, or `deny`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Answer {
    pub(super) approval_id: String,
    #[serde(default)]
    pub(super) choice_id: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawKeysAct {
    #[serde(default)]
    approval_id: Option<String>,
    #[serde(default)]
    choice_id: Option<String>,
    #[serde(default)]
    keys: Option<Vec<String>>,
}

/// Closed 3-variant sub-state for `"action": "keys"` (`choice_id` without
/// `approval_id` and empty/missing bare `keys` are unrepresentable).
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(try_from = "RawKeysAct")]
pub(super) enum KeysAct {
    Bare {
        keys: Vec<NamedKey>,
    },
    ForApproval {
        approval_id: String,
        keys: Vec<NamedKey>,
    },
    ForChoice {
        approval_id: String,
        choice_id: String,
        expected_keys: Option<Vec<NamedKey>>,
    },
}

impl TryFrom<RawKeysAct> for KeysAct {
    type Error = String;

    fn try_from(raw: RawKeysAct) -> Result<Self, Self::Error> {
        let parsed = raw.keys.as_deref().map(validate_named_keys).transpose()?;
        match (raw.approval_id, raw.choice_id, parsed) {
            (None, None, Some(keys)) => Ok(Self::Bare { keys }),
            (Some(approval_id), None, Some(keys)) => Ok(Self::ForApproval { approval_id, keys }),
            (Some(approval_id), Some(choice_id), expected_keys) => Ok(Self::ForChoice {
                approval_id,
                choice_id,
                expected_keys,
            }),
            (None, Some(_), _) => Err(
                "a choice_id names an option of an approval: give its \"approval_id\" too"
                    .to_string(),
            ),
            (_, None, None) => Err(format!("keys names 1 to {MAX_KEYS} keys")),
        }
    }
}

fn validate_named_keys(names: &[String]) -> Result<Vec<NamedKey>, String> {
    if names.is_empty() || names.len() > MAX_KEYS {
        return Err(format!("keys names 1 to {MAX_KEYS} keys"));
    }
    names.iter().map(|name| NamedKey::from_name(name)).collect()
}

/// Parse a prompt option's wire `keys` array into typed [`NamedKey`] values.
pub(super) fn parse_option_keys(names: &[String]) -> Result<Vec<NamedKey>, (u16, String)> {
    names
        .iter()
        .map(|name| {
            NamedKey::from_name(name).map_err(|error| (400, format!("{BAD_REQUEST}{error}")))
        })
        .collect()
}

/// Closed 5-variant ADT for a non-probe approval act (`POST /api/approvals/<id>/act`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Act {
    Allow(Answer),
    AllowAlways(Answer),
    Deny(Answer),
    Keys(KeysAct),
    Text { text: String },
}

impl Act {
    /// Canonical wire name for the `202` response `"action"` field.
    pub(super) const fn action_name(&self) -> &'static str {
        match self {
            Self::Allow(_) => ChoiceAction::Allow.as_str(),
            Self::AllowAlways(_) => ChoiceAction::AllowAlways.as_str(),
            Self::Deny(_) => ChoiceAction::Deny.as_str(),
            Self::Keys(_) => ChoiceAction::Keys.as_str(),
            Self::Text { .. } => "text",
        }
    }
}

/// Probe extra-field rejection message shared with IPC handlers.
pub(super) const PROBE_EXTRA_FIELDS: &str =
    "a probe carries no action, approval, choice, keys, text or key";

/// JSON response payload returned for a valid writable probe.
pub(super) fn probe_response(session: &SessionId, max_text_bytes: usize) -> Value {
    json!({
        "writable": true,
        "session_id": session.as_str(),
        "actions": ["allow", "allow_always", "deny", "keys", "text"],
        "keys": NamedKey::ALL.iter().map(|key| key.name()).collect::<Vec<_>>(),
        "max_keys": MAX_KEYS,
        "max_text_bytes": max_text_bytes,
    })
}

struct UniqueObject(serde_json::Map<String, Value>);

impl<'de> serde::Deserialize<'de> for UniqueObject {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct MapVisitor;
        impl<'de> serde::de::Visitor<'de> for MapVisitor {
            type Value = UniqueObject;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a JSON object")
            }

            fn visit_map<A>(self, mut access: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut map = serde_json::Map::new();
                while let Some((key, value)) = access.next_entry::<String, Value>()? {
                    if map.contains_key(&key) {
                        return Err(serde::de::Error::custom(format_args!(
                            "duplicate field `{key}`"
                        )));
                    }
                    map.insert(key, value);
                }
                Ok(UniqueObject(map))
            }
        }
        deserializer.deserialize_map(MapVisitor)
    }
}

/// Closed top-level envelope ADT for `POST /api/approvals/<session_id>/act`:
/// either a permission probe or a typed [`Act`] with optional body idempotency `key`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ActRequest {
    Probe,
    Perform { key: Option<String>, act: Act },
}

impl ActRequest {
    /// Parse raw JSON into a closed [`ActRequest`], stripping envelope control
    /// fields (`probe`, `key`) first so `Act` can deserialize directly with
    /// `#[serde(tag = "action", deny_unknown_fields)]`.
    pub(super) fn parse(raw_body: &[u8]) -> Result<Self, (u16, String)> {
        let bad = |why: String| (400, format!("{BAD_REQUEST}{why}"));
        let UniqueObject(mut map) = serde_json::from_slice(raw_body)
            .map_err(|error| bad(format!("the body is not an act: {error}")))?;
        let probe = match map.remove("probe") {
            None => false,
            Some(Value::Bool(flag)) => flag,
            Some(_) => {
                return Err(bad(
                    "the body is not an act: invalid type for `probe`, expected boolean"
                        .to_string(),
                ));
            }
        };
        let key = match map.remove("key") {
            None | Some(Value::Null) => None,
            Some(Value::String(value)) => Some(value),
            Some(_) => {
                return Err(bad(
                    "the body is not an act: invalid type for `key`, expected string".to_string(),
                ));
            }
        };
        if probe {
            const ALLOWED_PROBE_NULLS: [&str; 5] =
                ["action", "approval_id", "choice_id", "keys", "text"];
            if let Some(unknown) = map
                .keys()
                .find(|name| !ALLOWED_PROBE_NULLS.contains(&name.as_str()))
            {
                return Err(bad(format!(
                    "the body is not an act: unknown field `{unknown}`"
                )));
            }
            if key.is_some() || map.values().any(|value| !value.is_null()) {
                return Err(bad(PROBE_EXTRA_FIELDS.to_string()));
            }
            return Ok(Self::Probe);
        }
        if map.get("action").is_none_or(Value::is_null) {
            return Err(bad("an act names its action".to_string()));
        }
        let act: Act = serde_json::from_value(Value::Object(map))
            .map_err(|error| bad(format!("the body is not an act: {error}")))?;
        Ok(Self::Perform { key, act })
    }
}

/// What an act sends: keys, or a text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Send {
    Keys(Vec<NamedKey>),
    Text(String),
}

/// `POST /api/approvals/<session_id>/act`, past the read guard.
pub(super) fn act(
    mut request: Request,
    id: &str,
    access: &AuthPrincipal,
    shared: &Shared,
) -> Result<(), String> {
    if *request.method() != Method::Post {
        return request
            .respond(not_allowed("POST"))
            .map_err(|error| error.to_string());
    }
    let (status, body) = match acted(&mut request, id, access, shared, &prompt_now) {
        Ok(answer) => answer,
        Err((status, error)) => (status, json!({ "error": error })),
    };
    request
        .respond(json_response(status, &body))
        .map_err(|error| error.to_string())
}

/// The prompt `session` shows now when it is approval `wanted`: 409,
/// nothing pressed, when none shows or another does (a page not refreshed).
fn showing(
    session: &SessionId,
    prompt: &dyn Fn(&SessionId) -> Result<Option<Prompt>, String>,
    wanted: &str,
    doing: &str,
) -> Result<Prompt, (u16, String)> {
    let shown = prompt(session)
        .map_err(|error| (500, error))?
        .ok_or_else(|| {
            (
                409,
                format!(
                    "no approval prompt shows on {} now: nothing to {doing}",
                    session.as_str()
                ),
            )
        })?;
    let now = shown.id(session.as_str());
    if now != wanted {
        return Err((
            409,
            format!(
                "the prompt on {} is not approval {wanted} any more (now {now}): \
                 nothing pressed; read GET /api/approvals again",
                session.as_str()
            ),
        ));
    }
    Ok(shown)
}

/// 409 for an option `choice` the prompt on `session` does not offer (as
/// `doing`, an action or `keys`).
fn no_choice(session: &SessionId, choice: &str, doing: &str) -> (u16, String) {
    (
        409,
        format!(
            "the prompt on {} offers no answer {choice:?} for {doing}: nothing pressed; read \
             GET /api/approvals again",
            session.as_str()
        ),
    )
}

/// Keys of `action` (`allow`, `allow_always`, `deny`) on `choices`: the option
/// `choice_id` names (which must match `action`), else the unique option of
/// that action (`409` when absent or ambiguous).
pub(super) fn answer_keys(
    choices: &[Choice],
    session: &SessionId,
    action: ChoiceAction,
    choice_id: Option<&str>,
) -> Result<Vec<NamedKey>, (u16, String)> {
    let doing = action.as_str();
    if let Some(choice_id) = choice_id {
        return choices
            .iter()
            .find(|choice| choice.id == choice_id && choice.action == action)
            .map(|choice| choice.keys.clone())
            .ok_or_else(|| no_choice(session, choice_id, doing));
    }
    let mut matching = choices.iter().filter(|choice| choice.action == action);
    let choice = matching.next().ok_or_else(|| {
        (
            409,
            format!(
                "the prompt on {} offers no {doing} answer",
                session.as_str()
            ),
        )
    })?;
    if matching.next().is_some() {
        return Err((
            409,
            format!(
                "the prompt on {} offers more than one {doing} answer: name the one meant \
                 (\"choice_id\", the option's id from GET /api/approvals); nothing pressed",
                session.as_str()
            ),
        ));
    }
    Ok(choice.keys.clone())
}

/// Resolve keys for an explicit `choice_id` under `"keys"`, enforcing option
/// existence and any caller-supplied `expected_keys`.
pub(super) fn choice_keys_checked(
    choices: &[Choice],
    session: &SessionId,
    choice_id: &str,
    expected_keys: Option<&[NamedKey]>,
) -> Result<Vec<NamedKey>, (u16, String)> {
    let choice = choices
        .iter()
        .find(|choice| choice.id == choice_id)
        .ok_or_else(|| no_choice(session, choice_id, ChoiceAction::Keys.as_str()))?;
    if expected_keys.is_some_and(|given| given != choice.keys) {
        return Err((
            409,
            format!(
                "answer {choice_id:?} on {} is not pressed with those keys any more: nothing \
                 pressed; read GET /api/approvals again",
                session.as_str()
            ),
        ));
    }
    Ok(choice.keys.clone())
}

fn keys_to_send(
    keys: KeysAct,
    session: &SessionId,
    prompt: &dyn Fn(&SessionId) -> Result<Option<Prompt>, String>,
) -> Result<Send, (u16, String)> {
    match keys {
        KeysAct::Bare { keys } => Ok(Send::Keys(keys)),
        KeysAct::ForApproval { approval_id, keys } => {
            let _ = showing(session, prompt, &approval_id, "press")?;
            Ok(Send::Keys(keys))
        }
        KeysAct::ForChoice {
            approval_id,
            choice_id,
            expected_keys,
        } => {
            let shown = showing(session, prompt, &approval_id, "press")?;
            choice_keys_checked(
                &shown.choices,
                session,
                &choice_id,
                expected_keys.as_deref(),
            )
            .map(Send::Keys)
        }
    }
}

/// What `act` sends, `prompt` reading the pane when the action names an
/// answer of its prompt: pressed only when the prompt showing now has that
/// `approval_id` (409 otherwise). Bare `keys` and `text` read no pane.
pub(super) fn what_to_send(
    act: Act,
    session: &SessionId,
    prompt: &dyn Fn(&SessionId) -> Result<Option<Prompt>, String>,
) -> Result<Send, (u16, String)> {
    let answer_prompt = |action: ChoiceAction, answer: Answer| {
        let shown = showing(session, prompt, &answer.approval_id, action.as_str())?;
        answer_keys(&shown.choices, session, action, answer.choice_id.as_deref()).map(Send::Keys)
    };
    match act {
        Act::Allow(answer) => answer_prompt(ChoiceAction::Allow, answer),
        Act::AllowAlways(answer) => answer_prompt(ChoiceAction::AllowAlways, answer),
        Act::Deny(answer) => answer_prompt(ChoiceAction::Deny, answer),
        Act::Keys(keys) => keys_to_send(keys, session, prompt),
        Act::Text { text } => typed_text(Some(text))
            .map(Send::Text)
            .map_err(|why| (400, format!("{BAD_REQUEST}{why}"))),
    }
}

fn submit_sending(
    shared: &Shared,
    session: &SessionId,
    key: &IdempotencyKey,
    sending: &Send,
) -> Result<Vec<u64>, (u16, String)> {
    let no_agent = || {
        (
            404,
            format!(
                "no agent has used {}: there is nothing to answer",
                session.as_str()
            ),
        )
    };
    let mut ids = Vec::new();
    match sending {
        Send::Keys(keys) => {
            let store = checkout_human(shared)?;
            for (at, name) in keys.iter().enumerate() {
                let derived = IdempotencyKey::new(format!("{}:{}", key.as_str(), at + 1))
                    .map_err(|error| (400, format!("{BAD_REQUEST}the key: {error}")))?;
                match store.submit_human_key(session, &derived, *name) {
                    Ok(spawn_postgres::HumanKey::Submitted(command)) => ids.push(command.0),
                    Ok(spawn_postgres::HumanKey::NoAgent) => return Err(no_agent()),
                    Ok(
                        spawn_postgres::HumanKey::NotRunning(why)
                        | spawn_postgres::HumanKey::KeyUsed(why),
                    ) => return Err((409, why)),
                    Err(error) => {
                        store.mark_broken();
                        return Err((500, error.to_string()));
                    }
                }
            }
        }
        Send::Text(text) => {
            let human = super::human_pool(shared)?;
            let outcome = super::ipc::with_write(&human, |store| {
                store.submit_human_input(session, key, text)
            })?;
            match outcome {
                spawn_postgres::HumanInput::Submitted(command) => ids.push(command.0),
                spawn_postgres::HumanInput::NoAgent => return Err(no_agent()),
                spawn_postgres::HumanInput::NotRunning(why)
                | spawn_postgres::HumanInput::KeyUsed(why) => return Err((409, why)),
            }
        }
    }
    Ok(ids)
}

/// The checks of an act after its method, then the commands.
pub(super) fn acted(
    request: &mut Request,
    id: &str,
    access: &AuthPrincipal,
    shared: &Shared,
    prompt: &dyn Fn(&SessionId) -> Result<Option<Prompt>, String>,
) -> Result<(u16, Value), (u16, String)> {
    let (body, header_key) = write_body(request, access, shared, "an act")?;
    let req = ActRequest::parse(&body)?;
    let session = session_id(id).map_err(|error| (400, error))?;
    let (body_key, act) = match req {
        ActRequest::Probe => {
            if header_key.is_some() {
                return Err((400, format!("{BAD_REQUEST}{PROBE_EXTRA_FIELDS}")));
            }
            checkout_human(shared)?;
            return Ok((200, probe_response(&session, super::MAX_INPUT_TEXT)));
        }
        ActRequest::Perform { key, act } => (key, act),
    };
    let key = idempotency(body_key, header_key, "an act")?;
    if key.as_str().len() > spawn_postgres::MAX_MASTER_KEY_BYTES {
        return Err((
            400,
            format!(
                "{BAD_REQUEST}an act's idempotency key is at most {} bytes",
                spawn_postgres::MAX_MASTER_KEY_BYTES
            ),
        ));
    }
    let action = act.action_name();
    let sending = what_to_send(act, &session, prompt)?;
    let ids = submit_sending(shared, &session, &key, &sending)?;
    let (keys, text) = match sending {
        Send::Keys(keys) => (
            json!(keys.iter().map(|key| key.name()).collect::<Vec<_>>()),
            Value::Null,
        ),
        Send::Text(text) => (json!([]), json!(text)),
    };
    Ok((
        202,
        json!({ "session_id": session.as_str(), "action": action, "command_ids": ids,
                "keys": keys, "text": text, "principal": "human" }),
    ))
}

#[cfg(test)]
mod tests;
