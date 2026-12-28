//! `GET /api/approvals` and `POST /api/approvals/<session_id>/act`.

use serde_json::{Value, json};
use spawn_core::command::NamedKey;
use spawn_core::id::{IdempotencyKey, SessionId, TerminalName, WorkspaceId};
use spawn_core::port::TerminalHost;
use tiny_http::Request;

use super::lock::lock;
use super::{
    BAD_REQUEST, Shared, auth_token::AuthPrincipal, err, idempotency, now_ms, respond_post,
    session_id, typed_text, write_body,
};

pub(super) const TAIL_LINES: usize = 30;
const EXCERPT_LINES: usize = 12;
const EXCERPT_BYTES: usize = 1500;
pub(super) const MAX_KEYS: usize = 8;
const CURSOR_MARKS: [char; 7] = ['❯', '›', '>', '→', '▶', '●', '▌'];
const STRONG_MARKS: [char; 5] = ['❯', '›', '→', '▶', '▌'];
const BODY_ABOVE: usize = 8;
const FOOTER_LINES: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ChoiceAction {
    Allow,
    AllowAlways,
    Deny,
    Keys,
}

impl ChoiceAction {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::AllowAlways => "allow_always",
            Self::Deny => "deny",
            Self::Keys => "keys",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Choice {
    pub(crate) id: String,
    pub(crate) label: String,
    pub(crate) keys: Vec<NamedKey>,
    pub(crate) danger: bool,
    pub(crate) action: ChoiceAction,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Prompt {
    pub(crate) kind: &'static str,
    pub(crate) label: String,
    pub(crate) summary: Option<String>,
    pub(crate) choices: Vec<Choice>,
    pub(crate) cursor: Option<String>,
    pub(crate) body: Vec<String>,
}

impl Choice {
    fn new(
        id: impl Into<String>,
        label: impl Into<String>,
        keys: Vec<NamedKey>,
        danger: bool,
        action: ChoiceAction,
    ) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            keys,
            danger,
            action,
        }
    }

    fn json(&self) -> Value {
        json!({
            "id": self.id, "label": self.label,
            "keys": self.keys.iter().map(|key| key.name()).collect::<Vec<_>>(),
            "text": null, "danger": self.danger, "action": self.action,
        })
    }
}

pub(crate) fn fnv1a(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

pub(crate) fn normalized(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

impl Prompt {
    pub(crate) fn id(&self, session: &str) -> String {
        let mut basis = vec![
            self.kind.to_string(),
            normalized(self.summary.as_deref().unwrap_or(&self.label)),
            format!("body {}", self.body.len()),
        ];
        basis.extend(self.body.iter().cloned());
        basis.push(format!("answers {}", self.choices.len()));
        basis.extend(self.choices.iter().map(|choice| normalized(&choice.label)));
        format!("{session}:{:016x}", fnv1a(&basis.join("\n")))
    }
}

fn status_line(line: &str) -> bool {
    let lower = line.to_lowercase();
    has_word(&lower, "to interrupt")
        || bare(line).chars().next().is_some_and(|first| {
            "✻✶✳✢✽✺✹✷✸◐◓◑◒".contains(first) || ('\u{2800}'..='\u{28ff}').contains(&first)
        })
}

fn rule(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.chars().count() >= 3
        && trimmed
            .chars()
            .all(|c| matches!(c, '─' | '━' | '═' | '-' | '▔' | '▁' | '╌' | '┄'))
}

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

fn bare(line: &str) -> &str {
    line.trim_matches(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '│' | '┃' | '║' | '|' | '╭' | '╮' | '╰' | '╯' | '─' | '▐' | '█'
            )
    })
}

fn framed(line: &str) -> bool {
    line.chars()
        .any(|c| matches!(c, '│' | '┃' | '║' | '╭' | '╮' | '╰' | '╯'))
}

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

fn words(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split(|c: char| !(c.is_alphanumeric() || matches!(c, '\'' | '’')))
        .filter(|word| !word.is_empty())
        .map(|word| word.replace('’', "'"))
        .collect()
}

fn has_word(text: &str, phrase: &str) -> bool {
    let (text, phrase) = (words(text), words(phrase));
    !phrase.is_empty() && text.windows(phrase.len()).any(|w| w == phrase.as_slice())
}

fn action_of(label: &str) -> ChoiceAction {
    let lower = label.to_lowercase();
    let first = words(&lower).into_iter().next().unwrap_or_default();
    if [
        "always",
        "don't ask again",
        "dont ask again",
        "do not ask again",
        "allow all",
        "for this session",
    ]
    .iter()
    .any(|phrase| has_word(&lower, phrase))
    {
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

fn dangerous(label: &str) -> bool {
    let lower = label.to_lowercase();
    action_of(label) == ChoiceAction::AllowAlways
        || ["bypass", "skip permissions", "dangerously"]
            .iter()
            .any(|p| has_word(&lower, p))
}

fn prompt_from_lines(
    lines: &[&str],
    at: usize,
    kind: &'static str,
    choices: Vec<Choice>,
    cursor: Option<String>,
    fallback: impl FnOnce() -> String,
) -> Prompt {
    let asked = question_at(lines, at);
    let summary = asked.map(|i| clip(bare(lines[i]), 200));
    Prompt {
        kind,
        label: summary.clone().unwrap_or_else(fallback),
        summary,
        choices,
        cursor,
        body: dialog_body(lines, asked, at),
    }
}

fn question_at(lines: &[&str], before: usize) -> Option<usize> {
    let above = &lines[..before.min(lines.len())];
    let back = |test: &dyn Fn(&str) -> bool| {
        above
            .iter()
            .rev()
            .take(8)
            .position(|line| test(line))
            .map(|from_end| above.len() - 1 - from_end)
    };
    back(&|line| bare(line).ends_with('?'))
        .or_else(|| {
            back(&|line| {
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
            })
        })
        .filter(|at| !bare(lines[*at]).is_empty())
}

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

fn below<'a>(lines: &[&'a str], at: usize) -> Vec<&'a str> {
    lines[at + 1..]
        .iter()
        .copied()
        .filter(|line| !line.trim().is_empty())
        .collect()
}

fn numbered_prompt(lines: &[&str]) -> Option<Prompt> {
    let found: Vec<(usize, u8, String, Option<char>)> = lines
        .iter()
        .enumerate()
        .filter_map(|(at, line)| numbered(line).map(|(d, l, c)| (at, d, l, c)))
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
    let evidence = run
        .iter()
        .any(|(_, _, _, mark)| mark.is_some_and(|m| STRONG_MARKS.contains(&m)))
        || lines[first..=last].iter().any(|line| framed(line))
        || after.iter().any(|line| key_footer(line));
    if after.len() > FOOTER_LINES || !evidence {
        return None;
    }
    let choices: Vec<Choice> = run
        .iter()
        .filter_map(|(_, digit, label, _)| {
            Some(Choice::new(
                format!("choice{digit}"),
                label.clone(),
                vec![NamedKey::digit(*digit)?],
                dangerous(label),
                action_of(label),
            ))
        })
        .collect();
    let cursor = run
        .iter()
        .find(|(_, _, _, mark)| mark.is_some())
        .map(|(_, digit, _, _)| format!("choice{digit}"));
    let kind = if choices.iter().any(|c| c.action != ChoiceAction::Keys) {
        "permission"
    } else {
        "choice"
    };
    let count = choices.len();
    Some(prompt_from_lines(
        lines,
        first,
        kind,
        choices,
        cursor,
        || format!("{count} numbered choices"),
    ))
}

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
    let mut choices = vec![Choice::new(
        "allow",
        "Allow once",
        vec![NamedKey::Enter],
        false,
        ChoiceAction::Allow,
    )];
    if window.contains("always allow") || window.contains("allow always") {
        choices.push(Choice::new(
            "allow_always",
            "Always allow",
            vec![NamedKey::Right, NamedKey::Enter],
            true,
            ChoiceAction::AllowAlways,
        ));
    }
    let deny = if window.contains("reject") {
        "Reject"
    } else {
        "Deny"
    };
    choices.push(Choice::new(
        "deny",
        deny,
        vec![NamedKey::Escape],
        false,
        ChoiceAction::Deny,
    ));
    Some(prompt_from_lines(
        lines,
        at,
        "permission",
        choices,
        None,
        || "a permission request".to_string(),
    ))
}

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
            Choice::new(
                "yes",
                "Yes",
                vec![NamedKey::Y, NamedKey::Enter],
                false,
                ChoiceAction::Allow,
            ),
            Choice::new(
                "no",
                "No",
                vec![NamedKey::N, NamedKey::Enter],
                false,
                ChoiceAction::Deny,
            ),
        ],
        cursor: None,
        body: dialog_body(lines, Some(at), at),
    })
}

fn confirm_prompt(lines: &[&str]) -> Option<Prompt> {
    let at = lines.iter().rposition(|line| {
        let lower = line.to_ascii_lowercase();
        [
            "enter to confirm",
            "press enter",
            "[enter]",
            "enter to continue",
            "enter to select",
        ]
        .iter()
        .any(|needle| lower.contains(needle))
    })?;
    (lines.len() - at <= 4).then_some(())?;
    let lower = lines[at.saturating_sub(1)..].join(" ").to_ascii_lowercase();
    let mut choices = vec![Choice::new(
        "confirm",
        "Confirm (Enter)",
        vec![NamedKey::Enter],
        false,
        ChoiceAction::Allow,
    )];
    if has_word(&lower, "esc") {
        choices.push(Choice::new(
            "cancel",
            "Cancel (Esc)",
            vec![NamedKey::Escape],
            false,
            ChoiceAction::Deny,
        ));
    }
    Some(prompt_from_lines(
        lines,
        at,
        "confirm",
        choices,
        None,
        || clip(bare(lines[at]), 200),
    ))
}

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

#[derive(Debug, Clone, Default)]
pub(crate) struct Pane {
    pub(crate) session_id: String,
    pub(crate) agent_id: String,
    pub(crate) backend: Option<&'static str>,
    pub(crate) text: String,
    pub(crate) judgement: Value,
    pub(crate) status: Value,
}

fn attention_id(session: &str, reason: &str) -> String {
    format!(
        "{session}:{:016x}",
        fnv1a(&format!("attention\n{}", normalized(reason).to_lowercase()))
    )
}

fn owner_ask(status: &Value) -> Option<&Value> {
    (status["kind"] == "needs_owner")
        .then(|| &status["ask"])
        .filter(|ask| ask["what"].is_string())
}

fn ask_label(ask: &Value) -> String {
    match ask["what"].as_str() {
        Some("question") => ask["text"]
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map_or_else(|| "it asked a question".to_string(), |text| clip(text, 200)),
        Some("permission") => "a permission dialog is open".to_string(),
        Some("end_stalled") => "its end keeps failing: settle it".to_string(),
        Some("blocked") => ask["reason"]
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map_or_else(
                || "blocked on an error or prompt".to_string(),
                |text| clip(text, 200),
            ),
        _ => "it waits on its owner".to_string(),
    }
}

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
                "id": id, "kind": kind, "session_id": pane.session_id,
                "agent_id": pane.agent_id, "backend": pane.backend, "label": label,
                "summary": summary, "excerpt": excerpt, "options": options,
                "judgement": pane.judgement, "detected_at_ms": now,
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
        if !super::home::can_decide_halt(mission) {
            continue;
        }
        let Some(event) = mission["halt"]["event"].as_i64() else {
            continue;
        };
        let reason = halt
            .get("reason")
            .and_then(Value::as_str)
            .map(|r| clip(r, 300));
        out.push(json!({
            "id": format!("mission:{id}:{event}"),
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

pub(crate) fn capture(
    host: &spawn_host::LocalTerminalHost,
    store: &spawn_postgres::PostgresStore,
    session: &SessionId,
    execution: &spawn_core::id::ExecutionId,
    agent: &str,
) -> Result<String, String> {
    let terminal = TerminalName::for_execution(execution);
    let root = crate::env_or("SPAWN_WORKSPACE_ROOT", "/tmp");
    let workspace = WorkspaceId::new(format!("{agent}:{root}/{agent}")).map_err(err)?;
    let raw = host
        .capture_tail(&terminal, &workspace, TAIL_LINES + 10)
        .unwrap_or_default();
    let engine = store.latest_engine(session).ok().flatten();
    Ok(spawn_core::driver::excerpt_for(engine.as_deref(), &raw))
}

fn live_tail(
    store: &spawn_postgres::PostgresStore,
    host: &spawn_host::LocalTerminalHost,
    session: &SessionId,
    agent: &str,
) -> Result<Option<String>, String> {
    let latest = store.executions(session).map_err(err)?.into_iter().next();
    let Some(execution) = latest.filter(|e| e.ended_at.is_none()) else {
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
    let (mut targets, mut session_ids) = (Vec::new(), Vec::new());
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
        let parsed = SessionId::new(session).map_err(err).and_then(|sid| {
            let eid = spawn_core::id::ExecutionId::new(execution).map_err(err)?;
            let ws = WorkspaceId::new(format!("{agent}:{root}/{agent}")).map_err(err)?;
            Ok((sid, eid, ws))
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
        targets.push(LivePaneTarget {
            session: session.to_string(),
            agent: agent.to_string(),
            terminal: TerminalName::for_execution(&execution_id),
            workspace,
            judgement: if obs.is_object() {
                json!({
                    "state": obs["state"], "needs_human": obs["needs_human"],
                    "attention": obs["attention"], "reason": obs["reason"],
                })
            } else {
                Value::Null
            },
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
    let capture_one = |target: LivePaneTarget| -> Pane {
        let raw = host
            .capture_tail(&target.terminal, &target.workspace, TAIL_LINES + 10)
            .unwrap_or_default();
        let text =
            spawn_core::driver::excerpt_for(engines.get(&target.session).map(String::as_str), &raw);
        Pane {
            session_id: target.session,
            agent_id: target.agent,
            backend: Some("herdr"),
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
    let next_idx = std::sync::atomic::AtomicUsize::new(0);
    let mut out: Vec<Option<Pane>> = (0..slots.len()).map(|_| None).collect();
    let results = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..worker_count)
            .map(|_| {
                let (slots, next_idx) = (&slots, &next_idx);
                scope.spawn(move || {
                    let mut local = Vec::new();
                    loop {
                        let idx = next_idx.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(slot) = slots.get(idx) else { break };
                        if let Some(target) = lock(slot).take() {
                            local.push((idx, capture_one(target)));
                        }
                    }
                    local
                })
            })
            .collect();
        handles
            .into_iter()
            .filter_map(|h| h.join().ok())
            .flatten()
            .collect::<Vec<_>>()
    });
    for (idx, pane) in results {
        out[idx] = Some(pane);
    }
    out.into_iter().flatten().collect()
}

pub(super) fn approvals() -> Result<Value, String> {
    approvals_with(None, None, None)
}

pub(super) fn approvals_with(
    prefetched_board: Option<&Value>,
    prefetched_missions: Option<&Value>,
    prefetched_now_ms: Option<i64>,
) -> Result<Value, String> {
    let mut warnings = Vec::new();
    let now = now_ms();
    let (targets, engines, loaded_board, ledger, clock) = {
        let mut store_slot = None;
        let board_owned;
        let fleet = if let Some(board) = prefetched_board {
            board
        } else {
            let store = store_slot.insert(super::open_store()?);
            let mut loaded = store.fleet_board().map_err(err)?;
            super::agent_status::with_status(&mut loaded);
            board_owned = loaded;
            &board_owned
        };
        let (targets, session_ids) = collect_live_targets(fleet, &mut warnings);
        let loaded_board = if prefetched_missions.is_some() {
            None
        } else {
            let store = match store_slot.as_ref() {
                Some(store) => store,
                None => store_slot.insert(super::open_store()?),
            };
            Some(store.halted_missions(50).unwrap_or_else(|error| {
                warnings.push(format!("approvals: the missions: {error}"));
                Value::Null
            }))
        };
        if targets.is_empty() {
            let board = prefetched_missions
                .or(loaded_board.as_ref())
                .unwrap_or(&Value::Null);
            return Ok(
                json!({ "items": items(&[], board, now), "generated_at_ms": now, "warnings": warnings }),
            );
        }
        let store = match store_slot.as_ref() {
            Some(store) => store,
            None => store_slot.insert(super::open_store()?),
        };
        let engines = store.latest_engines(&session_ids).unwrap_or_default();
        let ledger = store
            .commands_by(crate::resolve::PRINCIPAL, 500)
            .map_or_else(
                |error| {
                    warnings.push(format!("approvals: the resolver's commands: {error}"));
                    crate::resolve::Ledger::default()
                },
                |commands| crate::resolve::Ledger::from_json(&commands),
            );
        let clock = prefetched_now_ms.unwrap_or_else(|| store.now_ms().unwrap_or(now));
        (targets, engines, loaded_board, ledger, clock)
    };
    let board = prefetched_missions
        .or(loaded_board.as_ref())
        .unwrap_or(&Value::Null);
    let host = crate::config::terminal_host()?;
    let panes = capture_panes_with_engines(&host, targets, &engines);
    let mut listed = items(&panes, board, now);
    let (mode, _) = crate::resolve::Mode::from_env();
    for item in &mut listed {
        if let Some(session) = item["session_id"].as_str().map(str::to_string) {
            item["auto"] = crate::resolve::auto_for(mode, &ledger, &session, clock);
        }
    }
    Ok(json!({ "items": listed, "generated_at_ms": now, "warnings": warnings }))
}

fn prompt_now(session: &SessionId) -> Result<Option<Prompt>, String> {
    let store = super::open_store()?;
    let agent = store
        .state(session)
        .map_err(err)?
        .map(|s| s.agent_id.to_string())
        .ok_or_else(|| format!("no agent has used {}", session.as_str()))?;
    let host = crate::config::terminal_host()?;
    Ok(live_tail(&store, &host, session, &agent)?.and_then(|tail| detect(&tail)))
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Answer {
    pub(super) approval_id: String,
    #[serde(default)]
    pub(super) choice_id: Option<String>,
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawKeysAct {
    approval_id: Option<String>,
    choice_id: Option<String>,
    keys: Option<Vec<String>>,
}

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

pub(super) fn parse_option_keys(names: &[String]) -> Result<Vec<NamedKey>, (u16, String)> {
    names
        .iter()
        .map(|name| NamedKey::from_name(name).map_err(|e| (400, format!("{BAD_REQUEST}{e}"))))
        .collect()
}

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

pub(super) const PROBE_EXTRA_FIELDS: &str =
    "a probe carries no action, approval, choice, keys, text or key";

pub(super) fn probe_response(session: &SessionId, max_text_bytes: usize) -> Value {
    json!({
        "writable": true, "session_id": session.as_str(),
        "actions": ["allow", "allow_always", "deny", "keys", "text"],
        "keys": NamedKey::ALL.iter().map(|key| key.name()).collect::<Vec<_>>(),
        "max_keys": MAX_KEYS, "max_text_bytes": max_text_bytes,
    })
}

struct UniqueObject(serde_json::Map<String, Value>);

impl<'de> serde::Deserialize<'de> for UniqueObject {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MapVisitor;
        impl<'de> serde::de::Visitor<'de> for MapVisitor {
            type Value = UniqueObject;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a JSON object")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut access: A,
            ) -> Result<Self::Value, A::Error> {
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ActRequest {
    Probe,
    Perform { key: Option<String>, act: Act },
}

impl ActRequest {
    pub(super) fn parse(raw_body: &[u8]) -> Result<Self, (u16, String)> {
        let bad = |why: &dyn std::fmt::Display| (400, format!("{BAD_REQUEST}{why}"));
        let UniqueObject(mut map) = serde_json::from_slice(raw_body)
            .map_err(|e| bad(&format_args!("the body is not an act: {e}")))?;
        let probe = match map.remove("probe") {
            None => false,
            Some(Value::Bool(flag)) => flag,
            Some(_) => {
                return Err(bad(
                    &"the body is not an act: invalid type for `probe`, expected boolean",
                ));
            }
        };
        let key = match map.remove("key") {
            None | Some(Value::Null) => None,
            Some(Value::String(value)) => Some(value),
            Some(_) => {
                return Err(bad(
                    &"the body is not an act: invalid type for `key`, expected string",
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
                return Err(bad(&format_args!(
                    "the body is not an act: unknown field `{unknown}`"
                )));
            }
            if key.is_some() || map.values().any(|value| !value.is_null()) {
                return Err(bad(&PROBE_EXTRA_FIELDS));
            }
            return Ok(Self::Probe);
        }
        if map.get("action").is_none_or(Value::is_null) {
            return Err(bad(&"an act names its action"));
        }
        let act: Act = serde_json::from_value(Value::Object(map))
            .map_err(|e| bad(&format_args!("the body is not an act: {e}")))?;
        Ok(Self::Perform { key, act })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Send {
    Keys(Vec<NamedKey>),
    Text(String),
}

pub(super) fn act(
    request: Request,
    id: &str,
    access: &AuthPrincipal,
    shared: &Shared,
) -> Result<(), String> {
    respond_post(request, |req| acted(req, id, access, shared, &prompt_now))
}

fn showing(
    session: &SessionId,
    prompt: &dyn Fn(&SessionId) -> Result<Option<Prompt>, String>,
    wanted: &str,
    doing: &str,
) -> Result<Prompt, (u16, String)> {
    let shown = prompt(session).map_err(|e| (500, e))?.ok_or_else(|| {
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
            .find(|c| c.id == choice_id && c.action == action)
            .map(|c| c.keys.clone())
            .ok_or_else(|| no_choice(session, choice_id, doing));
    }
    let mut matching = choices.iter().filter(|c| c.action == action);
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

pub(super) fn choice_keys_checked(
    choices: &[Choice],
    session: &SessionId,
    choice_id: &str,
    expected_keys: Option<&[NamedKey]>,
) -> Result<Vec<NamedKey>, (u16, String)> {
    let choice = choices
        .iter()
        .find(|c| c.id == choice_id)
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

type ChoiceLoader<'a> = &'a dyn Fn(&SessionId, &str, &str) -> Result<Vec<Choice>, (u16, String)>;

fn keys_to_send(
    keys: KeysAct,
    session: &SessionId,
    load_choices: ChoiceLoader<'_>,
) -> Result<Send, (u16, String)> {
    match keys {
        KeysAct::Bare { keys } => Ok(Send::Keys(keys)),
        KeysAct::ForApproval { approval_id, keys } => {
            let _ = load_choices(session, &approval_id, "press")?;
            Ok(Send::Keys(keys))
        }
        KeysAct::ForChoice {
            approval_id,
            choice_id,
            expected_keys,
        } => {
            let choices = load_choices(session, &approval_id, "press")?;
            choice_keys_checked(&choices, session, &choice_id, expected_keys.as_deref())
                .map(Send::Keys)
        }
    }
}

pub(super) fn resolve_act(
    act: Act,
    session: &SessionId,
    load_choices: ChoiceLoader<'_>,
) -> Result<Send, (u16, String)> {
    let answer_prompt = |action: ChoiceAction, answer: Answer| {
        let choices = load_choices(session, &answer.approval_id, action.as_str())?;
        answer_keys(&choices, session, action, answer.choice_id.as_deref()).map(Send::Keys)
    };
    match act {
        Act::Allow(answer) => answer_prompt(ChoiceAction::Allow, answer),
        Act::AllowAlways(answer) => answer_prompt(ChoiceAction::AllowAlways, answer),
        Act::Deny(answer) => answer_prompt(ChoiceAction::Deny, answer),
        Act::Keys(keys) => keys_to_send(keys, session, load_choices),
        Act::Text { text } => typed_text(Some(text))
            .map(Send::Text)
            .map_err(|why| (400, format!("{BAD_REQUEST}{why}"))),
    }
}

#[cfg(test)]
pub(super) fn what_to_send(
    act: Act,
    session: &SessionId,
    prompt: &dyn Fn(&SessionId) -> Result<Option<Prompt>, String>,
) -> Result<Send, (u16, String)> {
    resolve_act(act, session, &|s, wanted, doing| {
        showing(s, prompt, wanted, doing).map(|shown| shown.choices)
    })
}

fn submit_sending_with_pool(
    human: &std::sync::Arc<super::ipc::RoleConnPool>,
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
    match sending {
        Send::Keys(keys) => super::ipc::with_write(human, |store| {
            let mut ids = Vec::with_capacity(keys.len());
            for (at, name) in keys.iter().enumerate() {
                let derived = match IdempotencyKey::new(format!("{}:{}", key.as_str(), at + 1)) {
                    Ok(k) => k,
                    Err(e) => return Ok(Err((400, format!("{BAD_REQUEST}the key: {e}")))),
                };
                match store.submit_human_key(session, &derived, *name)? {
                    spawn_postgres::HumanKey::Submitted(cmd) => ids.push(cmd.0),
                    spawn_postgres::HumanKey::NoAgent => return Ok(Err(no_agent())),
                    spawn_postgres::HumanKey::NotRunning(why)
                    | spawn_postgres::HumanKey::KeyUsed(why) => return Ok(Err((409, why))),
                }
            }
            Ok(Ok(ids))
        })?,
        Send::Text(text) => {
            match super::ipc::with_write(human, |store| {
                store.submit_human_input(session, key, text)
            })? {
                spawn_postgres::HumanInput::Submitted(cmd) => Ok(vec![cmd.0]),
                spawn_postgres::HumanInput::NoAgent => Err(no_agent()),
                spawn_postgres::HumanInput::NotRunning(why)
                | spawn_postgres::HumanInput::KeyUsed(why) => Err((409, why)),
            }
        }
    }
}

pub(super) fn apply_act_with_pool(
    raw_body: &[u8],
    id: &str,
    header_key: Option<String>,
    human: Result<&std::sync::Arc<super::ipc::RoleConnPool>, &(u16, String)>,
    load_choices: ChoiceLoader<'_>,
) -> Result<(u16, Value), (u16, String)> {
    let req = ActRequest::parse(raw_body)?;
    let session = session_id(id).map_err(|e| (400, e))?;
    let (body_key, act) = match req {
        ActRequest::Probe => {
            return super::run_write_probe(
                header_key.is_some(),
                PROBE_EXTRA_FIELDS,
                human,
                probe_response(&session, super::MAX_INPUT_TEXT),
            );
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
    let sending = resolve_act(act, &session, load_choices)?;
    let ids = submit_sending_with_pool(human.map_err(Clone::clone)?, &session, &key, &sending)?;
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

pub(super) fn acted(
    request: &mut Request,
    id: &str,
    access: &AuthPrincipal,
    shared: &Shared,
    prompt: &dyn Fn(&SessionId) -> Result<Option<Prompt>, String>,
) -> Result<(u16, Value), (u16, String)> {
    let (body, header_key) = write_body(request, access, shared, "an act")?;
    let pool = super::human_pool(shared);
    apply_act_with_pool(&body, id, header_key, pool.as_ref(), &|s, wanted, doing| {
        showing(s, prompt, wanted, doing).map(|shown| shown.choices)
    })
}

#[cfg(test)]
mod tests;
