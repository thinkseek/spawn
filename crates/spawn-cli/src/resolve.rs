//! The run-time resolver (issue #91, Herdr PR 3; design section 6.3): a
//! step of `spawn loop` that answers a dialog an engine shows at run time
//! from a fixed table, as `key` commands of its own principal
//! (`spawn-resolve`), which the Bridge presses as it presses a person's.
//!
//! - **Switch.** `SPAWN_AUTO_APPROVE = off | startup | all`, default
//!   `startup`: the step reads and submits nothing unless it is `all`.
//!   `startup` is today's behaviour, the Bridge's own answer to an engine's
//!   startup trust dialog (a `key` command of `spawn-resolve` since PR 3, so
//!   it is audited too). `off` is no automatic answer at all: the resolver
//!   submits nothing, and the Bridge does not answer the startup trust
//!   dialog either (`BridgeConfig::auto_trust`, set in `runtime.rs`). An
//!   unknown value is warned about and read as `startup`.
//! - **Table.** `spawn_core::driver::table_answer`, pure: only rows whose
//!   screen was seen working answer, each with one key (today agy's
//!   `trust_prompt` for its own workspace, probed). Every other row, and a
//!   hard block (`spawn_core::driver::hard_block`: a login, a quota, a needed
//!   update, exit-only choices), escalates: nothing is pressed, the item
//!   stays in `/api/approvals` for a person, and the loop says so once.
//! - **Guards, all of them, before a key is submitted:** two pane reads in a
//!   row give the same dialog id (the approvals page's, `serve/approvals.rs`);
//!   on a host with agent detection (Herdr), for an engine other than Claude
//!   Code, its reading is `blocked` by a named rule with the blocker visible;
//!   the driver's own reading of both panes shows the dialog (`Permission`,
//!   or its startup trust dialog for `trust_prompt`); the row's own guard
//!   holds; no command of the session is unfinished (a person's answer, or
//!   ours, still in flight); the breaker is closed. The Bridge checks again
//!   when it presses the key: only while the dialog still shows and nothing
//!   else went to the pane since the key was accepted.
//! - **Trigger.** The resolver reads the live panes itself, twice; it does
//!   not wait for the Bridge's `screen.observed permission`, which the
//!   Bridge records on its own pass (normally before the answer).
//! - **Breaker, folded from the log, never from memory.** Every count is
//!   read from the commands of `spawn-resolve` (`commands_by`), and the
//!   per-dialog count from the idempotency of `submit`: an answer is keyed
//!   `resolve:<execution>:<dialog id>:1:1`, and a key submitted again returns
//!   the command already there and writes nothing. So a restart re-reads the
//!   same counts.
//!   - one automatic answer per dialog id per execution, never a second; an
//!     answered dialog that still shows [`STILL_SHOWS_MS`] after its answer
//!     is escalated once ("still shows after its answer");
//!   - [`EXECUTION_ANSWERS`] answers in an execution within
//!     [`EXECUTION_WINDOW_MS`] open it for that execution;
//!   - [`FLEET_ANSWERS`] answers across the fleet within a minute open it
//!     for the host.
//!
//!   A new execution starts with none of its own; a person's answer moves
//!   the dialog on.

use std::collections::HashSet;

use serde_json::Value;
use spawn_core::command::{CommandAction, NamedKey, Submission};
use spawn_core::driver::{Answer, Dialog, driver_or_default, hard_block, table_answer};
use spawn_core::id::{
    AgentId, ExecutionId, IdempotencyKey, Principal, SessionId, TerminalName, WorkspaceId,
};
use spawn_core::port::{AgentStatus, TerminalHost};
use spawn_core::screen::ScreenState;
use spawn_core::tui::{
    KeyChord, KeyChordSequence, RawPlainSnapshot, TerminalLiveState, TuiSnapshot,
};

use crate::serve::approvals::{Prompt, detect, fnv1a, normalized};

/// The resolver's principal: the Bridge's ([`spawn_core::bridge::RESOLVE_PRINCIPAL`]).
pub(crate) const PRINCIPAL: &str = spawn_core::bridge::RESOLVE_PRINCIPAL;

/// An answered dialog still showing this long after its answer is
/// escalated (two reads of the loop's pass have seen it); it is never
/// answered again.
pub(crate) const STILL_SHOWS_MS: i64 = 5_000;
/// Answers in one execution within [`EXECUTION_WINDOW_MS`] that open the
/// breaker for it.
pub(crate) const EXECUTION_ANSWERS: usize = 5;
/// The window [`EXECUTION_ANSWERS`] counts in: 10 minutes.
pub(crate) const EXECUTION_WINDOW_MS: i64 = 600_000;
/// Answers across the fleet within a minute that open it for the host.
pub(crate) const FLEET_ANSWERS: usize = 20;
/// Keys of one answer are submitted together: commands of one session
/// closer than this are one answer when counted.
const ONE_ANSWER_MS: i64 = 1_000;

/// `SPAWN_AUTO_APPROVE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    /// Nothing automatic from the resolver.
    Off,
    /// The startup trust dialog only, which the Bridge answers (default).
    Startup,
    /// The run-time dialogs of the table too.
    All,
}

impl Mode {
    /// The mode `value` names: unset or empty is [`Mode::Startup`].
    pub(crate) fn parse(value: Option<&str>) -> Result<Self, String> {
        match value.map(str::trim) {
            None | Some("" | "startup") => Ok(Self::Startup),
            Some("off") => Ok(Self::Off),
            Some("all") => Ok(Self::All),
            Some(other) => Err(format!(
                "SPAWN_AUTO_APPROVE={other:?} is none of off, startup, all: read as startup"
            )),
        }
    }

    /// The mode the environment names, and a warning for a value it cannot
    /// read (then [`Mode::Startup`]: inert).
    pub(crate) fn from_env() -> (Self, Option<String>) {
        match Self::parse(crate::config::env_value("SPAWN_AUTO_APPROVE").as_deref()) {
            Ok(mode) => (mode, None),
            Err(warning) => (Self::Startup, Some(warning)),
        }
    }

    /// Its wire name.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Startup => "startup",
            Self::All => "all",
        }
    }
}

/// One command of the resolver's, as the log has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Answered {
    pub(crate) id: i64,
    pub(crate) session: String,
    pub(crate) created_at_ms: i64,
}

/// The resolver's commands, newest first: what every count is folded from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Ledger {
    pub(crate) answered: Vec<Answered>,
}

impl Ledger {
    /// From `commands_by`'s JSON.
    pub(crate) fn from_json(commands: &Value) -> Self {
        Self {
            answered: commands
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|command| {
                    Some(Answered {
                        id: command["id"].as_i64()?,
                        session: command["session_id"].as_str()?.to_string(),
                        created_at_ms: command["created_at_ms"].as_i64().unwrap_or(0),
                    })
                })
                .collect(),
        }
    }

    fn get(&self, id: i64) -> Option<&Answered> {
        self.answered.iter().find(|answered| answered.id == id)
    }

    /// Answers (keys of one answer counted once) of `session` (any when
    /// `None`) made at or after `since_ms`.
    pub(crate) fn answers(&self, session: Option<&str>, since_ms: i64) -> usize {
        let mut times: Vec<(&str, i64)> = self
            .answered
            .iter()
            .filter(|answered| session.is_none_or(|session| answered.session == session))
            .filter(|answered| answered.created_at_ms >= since_ms)
            .map(|answered| (answered.session.as_str(), answered.created_at_ms))
            .collect();
        times.sort_unstable();
        let mut count = 0;
        let mut last: Option<(&str, i64)> = None;
        for (session, at) in times {
            if last.is_none_or(|(before, then)| before != session || at - then >= ONE_ANSWER_MS) {
                count += 1;
            }
            last = Some((session, at));
        }
        count
    }

    /// Why the breaker is open for `session`'s execution started at
    /// `started_ms`, or for the whole host, at `now_ms`; `None` when closed.
    pub(crate) fn breaker(
        &self,
        session: &str,
        started_ms: i64,
        now_ms: i64,
    ) -> Option<&'static str> {
        if self.answers(None, now_ms - 60_000) >= FLEET_ANSWERS {
            return Some("20 automatic answers across the fleet within a minute");
        }
        let since = started_ms.max(now_ms - EXECUTION_WINDOW_MS);
        (self.answers(Some(session), since) >= EXECUTION_ANSWERS)
            .then_some("5 automatic answers in this execution within 10 minutes")
    }
}

/// Normalized identity of an interactive dialog anchored against outside
/// spinner/timer churn and cursor coordinate jitter while tracking choices and
/// active selection (including SGR reverse-video highlight).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DialogIdentity {
    pub(crate) dialog_id: String,
    pub(crate) choices: Vec<String>,
    pub(crate) selected: Option<String>,
}

/// Snapshot capture outcome carrying an optional non-fatal fallback diagnostic.
#[derive(Debug, Clone)]
pub(crate) struct CapturedSnapshot {
    pub(crate) snapshot: TuiSnapshot,
    pub(crate) fallback_warning: Option<String>,
}

impl CapturedSnapshot {
    pub(crate) fn ok(snapshot: TuiSnapshot) -> Self {
        Self {
            snapshot,
            fallback_warning: None,
        }
    }
}

/// What the resolver makes of one pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Decision {
    /// Press `keys` for `dialog`, verified pre-submit against `expected_dialog`
    /// (and requiring `StyledVt` fidelity if `require_styled` is true).
    Answer {
        dialog: String,
        keys: KeyChordSequence,
        expected_dialog: DialogIdentity,
        require_styled: bool,
    },
    /// A person decides `dialog`: why.
    Escalate { dialog: String, why: String },
    /// The dialog or selection shifted between reads; deferred and logged.
    Drifted { dialog: String, why: String },
    /// Nothing to do (no dialog, a guard does not hold): why.
    Nothing(&'static str),
}

fn snapshot_text(engine: &str, snapshot: &TuiSnapshot) -> String {
    spawn_core::driver::excerpt_for(Some(engine), &snapshot.plain_text())
}

fn anchored_bottom_lines<'a>(rule: &str, lines: &'a [String]) -> &'a [String] {
    if rule == "trust_prompt"
        && let Some(start) = lines.iter().position(|line| {
            let lower = line.to_ascii_lowercase();
            lower.starts_with("accessing workspace:")
                || lower.starts_with("do you trust")
                || lower.starts_with("quick safety check:")
        })
        && let Some(end_rel) = lines[start..].iter().rposition(|line| {
            let lower = line.to_ascii_lowercase();
            lower.contains("confirm")
                || lower.starts_with("no, exit")
                || lower.starts_with("yes, i trust")
        })
    {
        return &lines[start..=start + end_rel];
    }
    &lines[lines.len().saturating_sub(8)..]
}

/// The dialog id of a pane the approvals page reads no prompt on (agy's
/// trust dialog): its anchored dialog lines, normalized and hashed like an item id.
fn bottom_id(session: &str, rule: &str, pane: &str) -> String {
    let lines: Vec<String> = pane
        .lines()
        .map(normalized)
        .filter(|line| !line.is_empty())
        .collect();
    let bottom = anchored_bottom_lines(rule, &lines).join("\n");
    format!("{session}:{:016x}", fnv1a(&format!("{rule}\n{bottom}")))
}

fn strip_choice_prefix(raw: &str) -> String {
    let mut cur = raw.trim();
    while let Some(rest) = cur.strip_prefix(['>', '❯', '›', '→', '▶', '●', '▌']) {
        cur = rest.trim_start();
    }
    if let Some(sep) = cur.find(['.', ')'])
        && sep > 0
        && cur[..sep].bytes().all(|b| b.is_ascii_digit())
    {
        cur = cur[sep + 1..].trim_start();
    }
    normalized(cur)
}

fn selected_choice_label(
    prompt: Option<&Prompt>,
    snapshot: &TuiSnapshot,
    text: &str,
    choices: &[String],
) -> Option<String> {
    let highlighted = snapshot.highlighted_lines();
    let matched_hl: Vec<String> = highlighted
        .iter()
        .filter_map(|line| {
            let norm = strip_choice_prefix(line);
            choices
                .iter()
                .find(|choice| strip_choice_prefix(choice) == norm)
                .cloned()
        })
        .collect();
    if !matched_hl.is_empty() {
        return Some(matched_hl.join("\n"));
    }
    if choices.is_empty() && !highlighted.is_empty() {
        let dialog_lines: Vec<String> = snapshot
            .dialog_plain_lines()
            .into_iter()
            .map(normalized)
            .filter(|line| !line.is_empty())
            .collect();
        let fallback_lines: Vec<String> = text
            .lines()
            .map(normalized)
            .filter(|line| !line.is_empty() && !spawn_core::tui::is_status_chrome_line(line))
            .collect();
        let anchored: &[String] = if dialog_lines.is_empty() {
            anchored_bottom_lines("", &fallback_lines)
        } else {
            &dialog_lines
        };
        let filtered: Vec<String> = highlighted
            .into_iter()
            .filter(|line| {
                !spawn_core::tui::is_status_chrome_line(line)
                    && anchored.contains(&normalized(line))
            })
            .collect();
        if !filtered.is_empty() {
            return Some(normalized(&filtered.join("\n")));
        }
    }
    if let Some(selected) = snapshot.selected_choice() {
        let norm = strip_choice_prefix(&selected.label);
        if let Some(found) = choices
            .iter()
            .find(|choice| strip_choice_prefix(choice) == norm)
        {
            return Some(found.clone());
        }
        return Some(selected.label.clone());
    }
    if let Some(prompt) = prompt {
        return prompt.cursor.as_ref().and_then(|id| {
            prompt
                .choices
                .iter()
                .find(|choice| &choice.id == id)
                .map(|choice| choice.label.clone())
        });
    }
    text.lines().find_map(|line| {
        line.trim()
            .strip_prefix(['>', '❯'])
            .map(|rest| rest.trim().to_string())
    })
}

/// A dialog's choices, the label its cursor/highlight stands on, and its body:
/// from the approvals page's prompt, structured snapshot choices, or from the
/// pane itself for a dialog it reads no prompt on (agy's trust dialog).
fn dialog_parts(
    prompt: Option<&Prompt>,
    snapshot: &TuiSnapshot,
    text: &str,
) -> (Vec<String>, Option<String>, Vec<String>) {
    let choices: Vec<String> = prompt.map_or_else(
        || {
            let trust: Vec<String> = text
                .lines()
                .map(|line| {
                    line.trim()
                        .trim_start_matches(['>', '❯'])
                        .trim()
                        .to_string()
                })
                .filter(|line| line.starts_with("Yes, I trust") || line.starts_with("No, exit"))
                .collect();
            if trust.is_empty() {
                snapshot
                    .choices()
                    .iter()
                    .map(|choice| choice.label.clone())
                    .collect()
            } else {
                trust
            }
        },
        |prompt| {
            prompt
                .choices
                .iter()
                .map(|choice| choice.label.clone())
                .collect()
        },
    );
    let cursor = selected_choice_label(prompt, snapshot, text, &choices);
    let body: Vec<String> = prompt.map_or_else(
        || text.lines().map(|line| line.trim().to_string()).collect(),
        |prompt| prompt.body.clone(),
    );
    (choices, cursor, body)
}

/// Extracts normalized [`DialogIdentity`] for a snapshot (matching Read 1,
/// Read 2, and pre-submit live verification identically).
pub(crate) fn extract_dialog_identity(
    session: &str,
    engine: &str,
    snapshot: &TuiSnapshot,
) -> Option<DialogIdentity> {
    let text = snapshot_text(engine, snapshot);
    let driver = driver_or_default(engine);
    let herdr_rule = (!spawn_core::driver::runs_claude_code(driver.id()))
        .then(|| snapshot.rule())
        .flatten();
    let trust_rule = herdr_rule == Some("trust_prompt");
    let prompt = detect(&text);
    let dialog_id = match prompt.as_ref() {
        Some(p) => p.id(session),
        None if trust_rule && driver.startup_answer(&text).is_some() => {
            bottom_id(session, "trust_prompt", &text)
        }
        None if !trust_rule && driver.read_screen(&text).state == ScreenState::Permission => {
            bottom_id(session, "unread", &text)
        }
        _ => return None,
    };
    let (choices, selected, _) = dialog_parts(prompt.as_ref(), snapshot, &text);
    Some(DialogIdentity {
        dialog_id,
        choices,
        selected,
    })
}

/// What one pane, read twice as structured snapshots (`first`, then `second`),
/// calls for: pure. Anchors on normalized [`DialogIdentity`] (immune to
/// spinners, timers, status lines, and cursor coordinates) while catching
/// fidelity downgrades, option text mutations, and reverse-video shifts.
pub(crate) fn decide_snapshots(
    session: &str,
    engine: &str,
    workspace: &WorkspaceId,
    first: &TuiSnapshot,
    second: &TuiSnapshot,
) -> Decision {
    let first_text = snapshot_text(engine, first);
    let second_text = snapshot_text(engine, second);
    if first.selection_observable() != second.selection_observable() {
        let dialog = extract_dialog_identity(session, engine, first)
            .or_else(|| extract_dialog_identity(session, engine, second))
            .map_or_else(
                || bottom_id(session, "fidelity", &second_text),
                |id| id.dialog_id,
            );
        return Decision::Drifted {
            dialog,
            why: "snapshot fidelity changed between reads".to_string(),
        };
    }
    let driver = driver_or_default(engine);
    let screen = driver.read_screen(&second_text);
    let herdr_rule = (!spawn_core::driver::runs_claude_code(driver.id()))
        .then(|| second.rule())
        .flatten();
    let trust_rule = herdr_rule == Some("trust_prompt");
    if trust_rule {
        // An independent reading of the trust dialog, on both reads: the
        // host's rule alone is never enough.
        if driver.startup_answer(&first_text).is_none()
            || driver.startup_answer(&second_text).is_none()
        {
            return Decision::Nothing("the engine's own reading shows no trust dialog");
        }
    } else if screen.state != ScreenState::Permission {
        return Decision::Nothing("the engine's own reading shows no dialog");
    }
    let prompts = (detect(&first_text), detect(&second_text));
    let (dialog, prompt) = match &prompts {
        (Some(one), Some(two)) if one.id(session) == two.id(session) => {
            (two.id(session), Some(two.clone()))
        }
        (None, None)
            if trust_rule
                && bottom_id(session, "trust_prompt", &first_text)
                    == bottom_id(session, "trust_prompt", &second_text) =>
        {
            (bottom_id(session, "trust_prompt", &second_text), None)
        }
        (None, None) if trust_rule => {
            return Decision::Drifted {
                dialog: bottom_id(session, "trust_prompt", &second_text),
                why: "trust dialog changed between reads".to_string(),
            };
        }
        (None, None) => {
            return Decision::Escalate {
                dialog: bottom_id(session, "unread", &second_text),
                why: "a dialog Spawn reads no prompt on".to_string(),
            };
        }
        _ => return Decision::Nothing("two reads in a row show two dialogs"),
    };
    if !spawn_core::driver::runs_claude_code(driver.id()) {
        let blocked = second.agent_status() == AgentStatus::Blocked
            && second.rule().is_some()
            && second.blocker_visible();
        if !blocked {
            return Decision::Nothing("the host does not read the agent blocked by a named rule");
        }
    }
    let (choices1, sel1, _) = dialog_parts(prompts.0.as_ref(), first, &first_text);
    let (choices2, sel2, body) = dialog_parts(prompt.as_ref(), second, &second_text);
    let expected_dialog = match check_identity_pair(dialog, (choices1, sel1), (choices2, sel2)) {
        Ok(id) => id,
        Err(drifted) => return drifted,
    };
    if let Some(why) = hard_block(&second_text, &expected_dialog.choices) {
        return Decision::Escalate {
            dialog: expected_dialog.dialog_id,
            why: format!("a hard block ({why})"),
        };
    }
    let kind = if trust_rule {
        "trust"
    } else {
        prompt.as_ref().map_or("unread", |prompt| prompt.kind)
    };
    let shown = Dialog {
        rule: herdr_rule,
        kind,
        cursor: expected_dialog.selected.as_deref(),
        choices: &expected_dialog.choices,
        body: &body,
    };
    let answer = table_answer(driver.id(), &shown, workspace);
    let dialog_id = expected_dialog.dialog_id.clone();
    resolve_table_answer(
        answer,
        dialog_id,
        expected_dialog,
        second.selection_observable(),
    )
}

fn check_identity_pair(
    dialog: String,
    first_parts: (Vec<String>, Option<String>),
    second_parts: (Vec<String>, Option<String>),
) -> Result<DialogIdentity, Decision> {
    let id1 = DialogIdentity {
        dialog_id: dialog.clone(),
        choices: first_parts.0,
        selected: first_parts.1,
    };
    let id2 = DialogIdentity {
        dialog_id: dialog.clone(),
        choices: second_parts.0,
        selected: second_parts.1,
    };
    if id1 == id2 {
        return Ok(id2);
    }
    let why = if id1.selected == id2.selected {
        "dialog choices changed between reads"
    } else {
        "dialog selection moved between reads"
    };
    Err(Decision::Drifted {
        dialog,
        why: why.to_string(),
    })
}

fn resolve_table_answer(
    answer: Answer,
    dialog: String,
    expected_dialog: DialogIdentity,
    require_styled: bool,
) -> Decision {
    match answer {
        Answer::Keys(keys) => match KeyChordSequence::from_legacy_keys(keys) {
            Ok(keys) => Decision::Answer {
                dialog,
                keys,
                expected_dialog,
                require_styled,
            },
            Err(_) => Decision::Escalate {
                dialog,
                why: "an answer with an unsupported VT key chord".to_string(),
            },
        },
        Answer::Escalate(why) => Decision::Escalate {
            dialog,
            why: why.to_string(),
        },
    }
}

/// One live execution, as the resolver sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Live {
    pub(crate) session: String,
    pub(crate) agent: String,
    pub(crate) execution: String,
    pub(crate) engine: String,
    pub(crate) started_ms: i64,
    /// A command of its session is unfinished (a person's key, ours).
    pub(crate) busy: bool,
}

/// Validated answer submission payload paired with expected live dialog identity.
struct AnswerPlan<'a> {
    dialog: &'a str,
    keys: &'a KeyChordSequence,
    named: &'a [NamedKey],
    expected_dialog: &'a DialogIdentity,
    require_styled: bool,
}

/// What the step reads and writes: the store and its terminal host in the loop,
/// a fake in the tests.
pub(crate) trait World {
    /// The store's clock.
    fn now_ms(&self) -> Result<i64, String>;
    /// The resolver's commands (`commands_by`).
    fn ledger(&self) -> Result<Ledger, String>;
    /// The live executions.
    fn live(&self) -> Result<Vec<Live>, String>;
    /// Captures a [`CapturedSnapshot`] through the scoped terminal host.
    fn capture_snapshot(&self, live: &Live) -> Result<CapturedSnapshot, String>;
    /// The pause between the two reads.
    fn pause(&self);
    /// The workspace the execution runs in.
    fn workspace(&self, live: &Live) -> Result<WorkspaceId, String>;
    /// Submit a key command; its id (the first one for a key used before).
    fn submit(&self, live: &Live, key: &str, named: NamedKey) -> Result<i64, String>;
}

/// The resolver: its mode, and the escalations already said (so each is
/// said once; no decision rests on this memory).
#[derive(Debug)]
pub(crate) struct Resolver {
    mode: Mode,
    said: HashSet<String>,
}

impl Resolver {
    pub(crate) fn new(mode: Mode) -> Self {
        Self {
            mode,
            said: HashSet::new(),
        }
    }

    /// Whether the step does anything at all: only under `all`.
    pub(crate) fn runs(&self) -> bool {
        self.mode == Mode::All
    }

    fn say(&mut self, lines: &mut Vec<String>, subject: &str, line: String) {
        if self.said.insert(subject.to_string()) {
            lines.push(line);
        }
    }

    fn capture_with_log(
        &mut self,
        world: &dyn World,
        live: &Live,
        lines: &mut Vec<String>,
        err_subject: &str,
        err_prefix: &str,
    ) -> Option<TuiSnapshot> {
        match world.capture_snapshot(live) {
            Ok(captured) => {
                if let Some(warn) = captured.fallback_warning {
                    let msg = format!("resolve: {} {warn}", live.session);
                    self.say(lines, &format!("{}:capture_fallback", live.execution), msg);
                }
                Some(captured.snapshot)
            }
            Err(err) => {
                let msg = format!("resolve: {} {err_prefix}: {err}", live.session);
                self.say(lines, err_subject, msg);
                None
            }
        }
    }

    /// One pass: every live pane read, every answer the table and the
    /// guards allow submitted. Under any mode but `all`, nothing is read and
    /// nothing is submitted.
    pub(crate) fn step(&mut self, world: &dyn World) -> Result<Vec<String>, String> {
        let mut lines = Vec::new();
        if !self.runs() {
            return Ok(lines);
        }
        let now = world.now_ms()?;
        let mut ledger = world.ledger()?;
        for live in world.live()? {
            self.process_live(world, &mut ledger, &live, now, &mut lines)?;
        }
        Ok(lines)
    }

    fn process_live(
        &mut self,
        world: &dyn World,
        ledger: &mut Ledger,
        live: &Live,
        now: i64,
        lines: &mut Vec<String>,
    ) -> Result<(), String> {
        if live.busy {
            return Ok(());
        }
        let driver = driver_or_default(&live.engine);
        let Some(first) = self.capture_with_log(
            world,
            live,
            lines,
            &format!("{}:capture_err", live.execution),
            "could not capture screen",
        ) else {
            return Ok(());
        };
        let first_text = snapshot_text(&live.engine, &first);
        let trust = first.rule() == Some("trust_prompt");
        if driver.read_screen(&first_text).state != ScreenState::Permission && !trust {
            return Ok(());
        }
        world.pause();
        let Some(second) = self.capture_with_log(
            world,
            live,
            lines,
            &format!("{}:capture_err", live.execution),
            "could not capture screen",
        ) else {
            return Ok(());
        };
        let workspace = match world.workspace(live) {
            Ok(ws) => ws,
            Err(err) => {
                self.say(
                    lines,
                    &format!("{}:workspace_err", live.execution),
                    format!("resolve: {} workspace error: {err}", live.session),
                );
                return Ok(());
            }
        };
        match decide_snapshots(&live.session, &live.engine, &workspace, &first, &second) {
            Decision::Nothing(_) => {}
            Decision::Escalate { dialog, why } => {
                let msg = format!("resolve: {} escalated {dialog}: {why}", live.session);
                self.say(lines, &format!("{}:{dialog}", live.execution), msg);
            }
            Decision::Drifted { dialog, why } => {
                let msg = format!("resolve: {} deferred {dialog}: {why}", live.session);
                self.say(lines, &format!("{}:{dialog}:drift", live.execution), msg);
            }
            Decision::Answer {
                dialog,
                keys,
                expected_dialog,
                require_styled,
            } => {
                let Some(named) = keys
                    .as_slice()
                    .iter()
                    .map(KeyChord::to_named_key)
                    .collect::<Option<Vec<_>>>()
                else {
                    let msg = format!(
                        "resolve: {} escalated {dialog}: an answer with a VT key chord outside the audited key command set",
                        live.session
                    );
                    self.say(lines, &format!("{}:{dialog}", live.execution), msg);
                    return Ok(());
                };
                if let Some(why) = ledger.breaker(&live.session, live.started_ms, now) {
                    let msg = format!(
                        "resolve: {} breaker open, escalated {dialog}: {why}",
                        live.session
                    );
                    self.say(lines, &format!("{}:open", live.execution), msg);
                    return Ok(());
                }
                let plan = AnswerPlan {
                    dialog: &dialog,
                    keys: &keys,
                    named: &named,
                    expected_dialog: &expected_dialog,
                    require_styled,
                };
                if let Some(msg) = self.answer(world, ledger, live, &plan, now, lines)? {
                    lines.push(msg);
                }
            }
        }
        Ok(())
    }

    fn verify_presubmit_dialog(
        &mut self,
        world: &dyn World,
        live: &Live,
        plan: &AnswerPlan<'_>,
        lines: &mut Vec<String>,
    ) -> bool {
        let err_subject = format!("{}:{}:presubmit_err", live.execution, plan.dialog);
        let err_prefix = format!("aborted {} before submit", plan.dialog);
        let Some(live_snap) = self.capture_with_log(world, live, lines, &err_subject, &err_prefix)
        else {
            return false;
        };
        if plan.require_styled && !live_snap.selection_observable() {
            self.say(
                lines,
                &format!("{}:{}:presubmit_fidelity", live.execution, plan.dialog),
                format!(
                    "resolve: {} aborted {} before submit: snapshot fidelity downgraded before submission",
                    live.session, plan.dialog
                ),
            );
            return false;
        }
        let live_id = extract_dialog_identity(&live.session, &live.engine, &live_snap);
        if live_id.as_ref() != Some(plan.expected_dialog) {
            self.say(
                lines,
                &format!("{}:{}:presubmit_drift", live.execution, plan.dialog),
                format!(
                    "resolve: {} aborted {} before submit: dialog or selection changed before submission",
                    live.session, plan.dialog
                ),
            );
            return false;
        }
        true
    }

    /// Submit the one answer to `dialog` this execution may get, as the log
    /// allows ([`Ledger`], `submit`'s idempotency, and pre-submit
    /// [`DialogIdentity`] verification): the line to log, if any. Answered
    /// already: nothing, and once it still shows [`STILL_SHOWS_MS`] after, one escalation.
    fn answer(
        &mut self,
        world: &dyn World,
        ledger: &mut Ledger,
        live: &Live,
        plan: &AnswerPlan<'_>,
        now: i64,
        lines: &mut Vec<String>,
    ) -> Result<Option<String>, String> {
        if !self.verify_presubmit_dialog(world, live, plan, lines) {
            return Ok(None);
        }
        let known: HashSet<i64> = ledger.answered.iter().map(|answered| answered.id).collect();
        let key = |k: usize| format!("resolve:{}:{}:1:{k}", live.execution, plan.dialog);
        let first = world.submit(live, &key(1), plan.named[0])?;
        if !known.contains(&first) {
            for (at, named) in plan.named.iter().enumerate().skip(1) {
                world.submit(live, &key(at + 1), *named)?;
            }
            ledger.answered.insert(
                0,
                Answered {
                    id: first,
                    session: live.session.clone(),
                    created_at_ms: now,
                },
            );
            let pressed: Vec<String> = plan
                .keys
                .as_slice()
                .iter()
                .map(KeyChord::to_herdr_spec)
                .collect();
            return Ok(Some(format!(
                "resolve: {} answered {}: {}",
                live.session,
                plan.dialog,
                pressed.join(" ")
            )));
        }
        let age = now
            - ledger
                .get(first)
                .map_or(now, |answered| answered.created_at_ms);
        if age < STILL_SHOWS_MS {
            return Ok(None);
        }
        let message = format!(
            "resolve: {} escalated {}: it still shows after its answer ({} s); it is \
             never answered automatically again",
            live.session,
            plan.dialog,
            age / 1000
        );
        Ok(self
            .said
            .insert(format!("{}:{}:shows", live.execution, plan.dialog))
            .then_some(message))
    }
}

/// Captures a snapshot strictly through the provided owner-scoped [`TerminalHost`],
/// falling back cleanly to `fallback_capture` if the host has no snapshot
/// capability (`Ok(None)`) or snapshot capture fails (`Err`), surfacing a warning
/// on error fallback so dialogs are never dropped silently.
pub(crate) fn capture_host_snapshot<H: TerminalHost + ?Sized>(
    host: &H,
    terminal: &TerminalName,
    workspace: &WorkspaceId,
    fallback_capture: impl FnOnce() -> Result<String, String>,
) -> Result<CapturedSnapshot, String> {
    let fallback_snapshot = |warning: Option<String>| -> Result<CapturedSnapshot, String> {
        let raw_text = fallback_capture()?;
        let reading = host.agent(terminal, workspace).ok().flatten();
        let snapshot = TuiSnapshot::from_plain_text(RawPlainSnapshot {
            address: terminal.as_str(),
            cols: 0,
            rows: 0,
            live_state: TerminalLiveState::Live { pid: None },
            how: "screen",
            complete: true,
            why: None,
            title: None,
            raw_text: &raw_text,
            agent: reading.as_ref().and_then(|r| r.agent.as_deref()),
            agent_status: reading.as_ref().map_or(AgentStatus::Unknown, |r| r.status),
            rule: reading.as_ref().and_then(|r| r.rule.as_deref()),
            blocker_visible: reading.as_ref().is_some_and(|r| r.blocker_visible),
        });
        Ok(CapturedSnapshot {
            snapshot,
            fallback_warning: warning,
        })
    };
    match host.capture_snapshot(terminal, workspace) {
        Ok(Some(snapshot)) => Ok(CapturedSnapshot::ok(snapshot)),
        Ok(None) => fallback_snapshot(None),
        Err(snap_err) => fallback_snapshot(Some(format!(
            "snapshot capture fell back to plain capture: {snap_err}"
        )))
        .map_err(|fb_err| {
            format!("snapshot capture failed ({snap_err}); plain fallback failed ({fb_err})")
        }),
    }
}

/// The workspace an agent's executions run in (as the approvals page names
/// it).
fn workspace_of(agent: &str) -> Result<WorkspaceId, String> {
    let root = crate::env_or("SPAWN_WORKSPACE_ROOT", "/tmp");
    WorkspaceId::new(format!("{agent}:{root}/{agent}")).map_err(|error| error.to_string())
}

/// What `/api/approvals` shows of the resolver on an item of `session`:
/// `{state, answered, breaker}`. `state` is the switch, `answered` its
/// answers in the session within the execution window, `breaker` `open`
/// or `closed` (`off` unless the switch is `all`).
pub(crate) fn auto_for(mode: Mode, ledger: &Ledger, session: &str, now_ms: i64) -> Value {
    let breaker = if mode != Mode::All {
        "off"
    } else if ledger.breaker(session, 0, now_ms).is_some() {
        "open"
    } else {
        "closed"
    };
    serde_json::json!({
        "state": mode.name(),
        "answered": ledger.answers(Some(session), now_ms - EXECUTION_WINDOW_MS),
        "breaker": breaker,
    })
}

/// The loop's world: its store and its owner-scoped terminal host.
pub(crate) struct Fleet<'a> {
    pub(crate) store: &'a spawn_postgres::PostgresStore,
    pub(crate) host: &'a spawn_host::LocalTerminalHost,
}

impl World for Fleet<'_> {
    fn now_ms(&self) -> Result<i64, String> {
        self.store.now_ms().map_err(|error| error.to_string())
    }

    fn ledger(&self) -> Result<Ledger, String> {
        self.store
            .commands_by(PRINCIPAL, 500)
            .map(|commands| Ledger::from_json(&commands))
            .map_err(|error| error.to_string())
    }

    fn live(&self) -> Result<Vec<Live>, String> {
        let board = self
            .store
            .fleet_board()
            .map_err(|error| error.to_string())?;
        let mut out = Vec::new();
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
            let id = SessionId::new(session).map_err(|error| error.to_string())?;
            let latest = self
                .store
                .executions(&id)
                .map_err(|error| error.to_string())?
                .into_iter()
                .find(|row| row.execution_id.as_str() == execution);
            out.push(Live {
                session: session.to_string(),
                agent: agent.to_string(),
                execution: execution.to_string(),
                engine: latest
                    .as_ref()
                    .and_then(|row| row.engine.clone())
                    .unwrap_or_else(|| spawn_core::driver::DEFAULT.to_string()),
                started_ms: latest.as_ref().map_or(0, |row| row.started_at.0),
                busy: row["open_command"] == true,
            });
        }
        Ok(out)
    }

    fn capture_snapshot(&self, live: &Live) -> Result<CapturedSnapshot, String> {
        let execution = ExecutionId::new(&live.execution).map_err(|error| error.to_string())?;
        let session = SessionId::new(&live.session).map_err(|error| error.to_string())?;
        let terminal = TerminalName::for_execution(&execution);
        let workspace = self.workspace(live)?;
        capture_host_snapshot(self.host, &terminal, &workspace, || {
            crate::serve::approvals::capture(
                self.host,
                self.store,
                &session,
                &execution,
                &live.agent,
            )
        })
    }

    fn pause(&self) {
        std::thread::sleep(std::time::Duration::from_millis(250));
    }

    fn workspace(&self, live: &Live) -> Result<WorkspaceId, String> {
        workspace_of(&live.agent)
    }

    fn submit(&self, live: &Live, key: &str, named: NamedKey) -> Result<i64, String> {
        use spawn_core::port::CommandQueue;
        let submission = Submission {
            agent_id: AgentId::new(&live.agent).map_err(|error| error.to_string())?,
            session_id: SessionId::new(&live.session).map_err(|error| error.to_string())?,
            idempotency_key: IdempotencyKey::new(key).map_err(|error| error.to_string())?,
            action: CommandAction::Key { key: named },
        };
        let principal = Principal::new(PRINCIPAL).map_err(|error| error.to_string())?;
        self.store
            .submit(&principal, &submission)
            .map(|id| i64::try_from(id.0).unwrap_or(i64::MAX))
            .map_err(|error| format!("{key}: {error}"))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CapturedSnapshot, Decision, Ledger, Live, Mode, PRINCIPAL, Resolver, STILL_SHOWS_MS, World,
        auto_for, capture_host_snapshot, decide_snapshots, extract_dialog_identity,
    };
    use serde_json::json;
    use spawn_core::command::NamedKey;
    use spawn_core::id::{TerminalName, WorkspaceId};
    use spawn_core::port::{AgentReading, AgentStatus, TerminalError, TerminalHost};
    use spawn_core::tui::{
        KeyChord, KeyChordSequence, RawPlainSnapshot, RawStyledSnapshot, SnapshotObservation,
        TerminalLiveState, TuiSnapshot,
    };
    use std::cell::{Cell, RefCell};
    use std::collections::{HashMap, VecDeque};

    fn plain_snapshot(pane: &str, reading: Option<&AgentReading>) -> TuiSnapshot {
        TuiSnapshot::from_plain_text(RawPlainSnapshot {
            address: "t1",
            cols: 120,
            rows: 40,
            live_state: TerminalLiveState::Live { pid: Some(101) },
            how: "screen",
            complete: true,
            why: None,
            title: None,
            raw_text: pane,
            agent: reading.and_then(|r| r.agent.as_deref()),
            agent_status: reading.map_or(AgentStatus::Unknown, |r| r.status),
            rule: reading.and_then(|r| r.rule.as_deref()),
            blocker_visible: reading.is_some_and(|r| r.blocker_visible),
        })
    }

    fn decide(
        session: &str,
        engine: &str,
        workspace: &WorkspaceId,
        first: &str,
        second: &str,
        reading: Option<&AgentReading>,
    ) -> Decision {
        let first_snap = plain_snapshot(first, reading);
        let second_snap = plain_snapshot(second, reading);
        decide_snapshots(session, engine, workspace, &first_snap, &second_snap)
    }

    /// Thirty seconds: once a second answer was allowed from then (Rev 0);
    /// never now.
    const AGAIN_AFTER_MS: i64 = 30_000;

    /// agy 1.5.14's trust dialog (captured), for the workspace below.
    const TRUST: &str = "Accessing workspace:\n\n/tmp/ws/agent_a\n\n\
                         Do you trust the contents of this project?\n\n\
                         Antigravity CLI requires permission to read, edit, and execute files here.\n\n\
                         > Yes, I trust this folder\n  No, exit\n\n  ↑/↓ Navigate · enter Confirm\n";
    const RULE: &str = "──────────────────────────────";

    fn agy_idle() -> String {
        format!("{RULE}\n>\n{RULE}\n? for shortcuts\n")
    }

    /// Claude Code's numbered permission dialog at its prompt.
    const PERMISSION: &str = "Bash command\n  cargo test\nDo you want to proceed?\n\
                              ❯ 1. Yes\n  2. Yes, and don't ask again\n  3. No\n";

    fn workspace() -> WorkspaceId {
        WorkspaceId::new("agent_a:/tmp/ws/agent_a").expect("workspace")
    }

    fn blocked(rule: &str) -> AgentReading {
        AgentReading {
            agent: Some("agy".to_string()),
            status: AgentStatus::Blocked,
            rule: Some(rule.to_string()),
            blocker_visible: true,
            session: None,
            seq: 1,
            manifest: Some("2026.10.05.1".to_string()),
        }
    }

    fn live(session: &str, busy: bool) -> Live {
        Live {
            session: session.to_string(),
            agent: "agent_a".to_string(),
            execution: format!("exec_{session}"),
            engine: "agy".to_string(),
            started_ms: 0,
            busy,
        }
    }

    /// A world in memory: one agy pane (or structured [`TuiSnapshot`]) and Herdr's
    /// reading of it, a clock, a command table with `submit`'s idempotency, and every read counted.
    struct Fake {
        now: Cell<i64>,
        lives: Vec<Live>,
        pane: RefCell<String>,
        scripted: RefCell<HashMap<String, VecDeque<Result<CapturedSnapshot, String>>>>,
        reading: Option<AgentReading>,
        commands: RefCell<Vec<(String, String, i64, i64)>>,
        reads: Cell<usize>,
    }

    impl Fake {
        fn new(lives: Vec<Live>, pane: &str) -> Self {
            Self {
                now: Cell::new(1_000_000),
                lives,
                pane: RefCell::new(pane.to_string()),
                scripted: RefCell::new(HashMap::new()),
                reading: Some(blocked("trust_prompt")),
                commands: RefCell::new(Vec::new()),
                reads: Cell::new(0),
            }
        }

        fn push_reads(&self, execution: &str, seq: Vec<Result<CapturedSnapshot, String>>) {
            self.scripted
                .borrow_mut()
                .insert(execution.to_string(), VecDeque::from(seq));
        }

        fn keys(&self) -> Vec<String> {
            self.commands
                .borrow()
                .iter()
                .map(|(key, ..)| key.clone())
                .collect()
        }

        fn read(&self) {
            self.reads.set(self.reads.get() + 1);
        }
    }

    impl World for Fake {
        fn now_ms(&self) -> Result<i64, String> {
            self.read();
            Ok(self.now.get())
        }
        fn ledger(&self) -> Result<Ledger, String> {
            self.read();
            let commands: Vec<serde_json::Value> = self
                .commands
                .borrow()
                .iter()
                .rev()
                .map(|(_, session, id, at)| {
                    json!({"id": id, "session_id": session, "created_at_ms": at})
                })
                .collect();
            Ok(Ledger::from_json(&json!(commands)))
        }
        fn live(&self) -> Result<Vec<Live>, String> {
            self.read();
            Ok(self.lives.clone())
        }
        fn capture_snapshot(&self, live: &Live) -> Result<CapturedSnapshot, String> {
            self.read();
            if let Some(seq) = self.scripted.borrow_mut().get_mut(&live.execution)
                && let Some(item) = seq.pop_front()
            {
                return item;
            }
            Ok(CapturedSnapshot::ok(plain_snapshot(
                &self.pane.borrow(),
                self.reading.as_ref(),
            )))
        }
        fn pause(&self) {}
        fn workspace(&self, _live: &Live) -> Result<WorkspaceId, String> {
            Ok(workspace())
        }
        fn submit(&self, live: &Live, key: &str, _named: NamedKey) -> Result<i64, String> {
            let mut commands = self.commands.borrow_mut();
            if let Some((_, _, id, _)) = commands.iter().find(|(known, ..)| known == key) {
                return Ok(*id);
            }
            let id = i64::try_from(commands.len()).expect("small") + 1;
            commands.push((key.to_string(), live.session.clone(), id, self.now.get()));
            Ok(id)
        }
    }

    #[test]
    fn the_switch_defaults_to_startup_and_reads_three_words() {
        assert_eq!(Mode::parse(None), Ok(Mode::Startup));
        assert_eq!(Mode::parse(Some("")), Ok(Mode::Startup));
        assert_eq!(Mode::parse(Some("startup")), Ok(Mode::Startup));
        assert_eq!(Mode::parse(Some("off")), Ok(Mode::Off));
        assert_eq!(Mode::parse(Some(" all ")), Ok(Mode::All));
        assert!(Mode::parse(Some("yes")).is_err());
        assert_eq!(PRINCIPAL, "spawn-resolve");
    }

    /// Landing PR 3 changes nothing: with the switch unset (or `off`, or
    /// `startup`) the step reads nothing and submits nothing, even with a
    /// dialog the table would answer on every pane.
    #[test]
    fn with_the_switch_unset_the_resolver_submits_nothing() {
        for value in [None, Some("off"), Some("startup")] {
            let world = Fake::new(vec![live("session_a", false)], TRUST);
            let mut resolver = Resolver::new(Mode::parse(value).expect("mode"));
            assert!(!resolver.runs());
            assert!(resolver.step(&world).expect("step").is_empty());
            assert!(world.keys().is_empty(), "{value:?}");
            assert_eq!(world.reads.get(), 0, "nothing read either: {value:?}");
        }
    }

    #[test]
    fn under_all_a_table_row_is_answered_once_keyed_by_execution_and_dialog() {
        let world = Fake::new(vec![live("session_a", false)], TRUST);
        let mut resolver = Resolver::new(Mode::All);
        let lines = resolver.step(&world).expect("step");
        let keys = world.keys();
        assert_eq!(keys.len(), 1, "{keys:?}");
        assert!(
            keys[0].starts_with("resolve:exec_session_a:session_a:"),
            "{keys:?}"
        );
        assert!(keys[0].ends_with(":1:1"), "{keys:?}");
        assert!(lines[0].contains("answered"), "{lines:?}");
        // The next pass, moments later, with the dialog still there: no
        // second answer (the log says it was answered).
        world.now.set(world.now.get() + 1_000);
        resolver.step(&world).expect("step");
        assert_eq!(world.keys().len(), 1);
    }

    /// The breaker is folded from the log: a new resolver (a restarted
    /// loop) over the same command table reads the same answer. One answer
    /// per dialog per execution, never a second: still showing after it,
    /// the dialog is escalated once and never pressed again.
    #[test]
    fn the_breaker_counts_from_the_log_and_survives_a_restart() {
        let world = Fake::new(vec![live("session_a", false)], TRUST);
        Resolver::new(Mode::All).step(&world).expect("step");
        world.now.set(world.now.get() + STILL_SHOWS_MS);
        let mut restarted = Resolver::new(Mode::All);
        let lines = restarted.step(&world).expect("step");
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("still shows"), "{lines:?}");
        assert_eq!(world.keys().len(), 1);
        for later in [AGAIN_AFTER_MS, 10 * AGAIN_AFTER_MS] {
            world.now.set(1_000_000 + later);
            assert!(
                restarted.step(&world).expect("step").is_empty(),
                "said once"
            );
            assert_eq!(world.keys().len(), 1, "never a second answer");
        }
        // Another restart re-reads the same answer: still no second key.
        Resolver::new(Mode::All).step(&world).expect("step");
        assert_eq!(world.keys().len(), 1);
    }

    #[test]
    fn five_answers_in_an_execution_or_twenty_across_the_fleet_open_the_breaker() {
        let now = 10_000_000;
        let commands = |sessions: &[&str], count: i64| {
            let rows: Vec<serde_json::Value> = sessions
                .iter()
                .flat_map(|session| {
                    (0..count).map(move |n| {
                        json!({"id": n, "session_id": session, "created_at_ms": now - 50_000 + n * 2_000})
                    })
                })
                .collect();
            Ledger::from_json(&json!(rows))
        };
        assert_eq!(
            commands(&["session_a"], 4).breaker("session_a", 0, now),
            None
        );
        assert!(
            commands(&["session_a"], 5)
                .breaker("session_a", 0, now)
                .is_some()
        );
        // Only this execution's: one started after them counts none.
        assert_eq!(
            commands(&["session_a"], 5).breaker("session_a", now - 1, now),
            None
        );
        let fleet: Vec<String> = (0..10).map(|n| format!("session_{n}")).collect();
        let names: Vec<&str> = fleet.iter().map(String::as_str).collect();
        assert!(commands(&names, 2).breaker("session_x", 0, now).is_some());
        assert_eq!(commands(&names[..9], 2).breaker("session_x", 0, now), None);
        // Keys of one answer, submitted together, count once.
        let one = Ledger::from_json(&json!([
            {"id": 2, "session_id": "s", "created_at_ms": 1_100},
            {"id": 1, "session_id": "s", "created_at_ms": 1_000},
        ]));
        assert_eq!(one.answers(Some("s"), 0), 1);
    }

    /// An open breaker escalates the proven row too: nothing submitted.
    #[test]
    fn an_open_breaker_presses_nothing() {
        let world = Fake::new(vec![live("session_a", false)], TRUST);
        for n in 0..5 {
            world.commands.borrow_mut().push((
                format!("earlier-{n}"),
                "session_a".to_string(),
                100 + n,
                world.now.get() - 60_000 + n * 2_000,
            ));
        }
        let lines = Resolver::new(Mode::All).step(&world).expect("step");
        assert!(lines[0].contains("breaker open"), "{lines:?}");
        assert!(world.keys().iter().all(|key| key.starts_with("earlier-")));
    }

    /// A person's answer in flight (any unfinished command of the session)
    /// holds the resolver off; once the dialog is gone it presses nothing.
    #[test]
    fn a_session_with_a_command_in_flight_or_no_dialog_gets_nothing() {
        let busy = Fake::new(vec![live("session_a", true)], TRUST);
        Resolver::new(Mode::All).step(&busy).expect("step");
        assert!(busy.keys().is_empty());
        let mut ready = Fake::new(vec![live("session_a", false)], &agy_idle());
        ready.reading = Some(AgentReading {
            status: AgentStatus::Idle,
            rule: None,
            blocker_visible: false,
            ..blocked("trust_prompt")
        });
        Resolver::new(Mode::All).step(&ready).expect("step");
        assert!(ready.keys().is_empty());
    }

    #[test]
    fn decide_needs_two_equal_reads_and_escalates_rows_without_keys() {
        let claude = WorkspaceId::new("agent_a:/tmp/agent_a").expect("workspace");
        // Claude Code's numbered permission: not captured, escalated.
        assert!(matches!(
            decide("s", "claude", &claude, PERMISSION, PERMISSION, None),
            Decision::Escalate { .. }
        ));
        let other = PERMISSION.replace("cargo test", "rm -rf target");
        assert_eq!(
            decide("s", "claude", &claude, PERMISSION, &other, None),
            Decision::Nothing("two reads in a row show two dialogs")
        );
        let limited = format!("Claude usage limit reached\n{PERMISSION}");
        assert!(matches!(
            decide("s", "claude", &claude, &limited, &limited, None),
            Decision::Escalate { .. }
        ));
        // agy's permission prompt: blocked by its rule, still escalated
        // (manifest text only); without the host's blocked reading, nothing.
        let perm = "Run command?\n  cargo test\n> 1. Yes\n  2. No\n\
                    ↑/↓ Navigate · tab Amend · ctrl+g edit/expand command\nesc to cancel\n";
        assert_eq!(
            decide("s", "agy", &workspace(), perm, perm, None),
            Decision::Nothing("the host does not read the agent blocked by a named rule")
        );
        assert!(matches!(
            decide(
                "s",
                "agy",
                &workspace(),
                perm,
                perm,
                Some(&blocked("permission_prompt"))
            ),
            Decision::Escalate { .. }
        ));
    }

    #[test]
    fn decide_answers_agys_trust_dialog_for_its_workspace_only() {
        let reading = blocked("trust_prompt");
        assert!(matches!(
            decide("s", "agy", &workspace(), TRUST, TRUST, Some(&reading)),
            Decision::Answer {
                keys,
                require_styled: false,
                ..
            } if keys == KeyChordSequence::single(KeyChord::from(NamedKey::Enter))
        ));
        let elsewhere = WorkspaceId::new("agent_b:/tmp/ws/agent_b").expect("workspace");
        assert!(matches!(
            decide("s", "agy", &elsewhere, TRUST, TRUST, Some(&reading)),
            Decision::Escalate { .. }
        ));
        let mut hidden = reading.clone();
        hidden.blocker_visible = false;
        assert!(matches!(
            decide("s", "agy", &workspace(), TRUST, TRUST, Some(&hidden)),
            Decision::Nothing(_)
        ));
    }

    /// Guard 3 on agy's trust path (M6): Herdr's `trust_prompt` rule alone
    /// is not enough; the driver's own reading of the trust dialog must
    /// agree on both reads. A screen with the folder and the trusting
    /// choice but not the dialog's question gets no answer.
    #[test]
    fn a_trust_rule_without_the_drivers_own_trust_reading_gets_no_answer() {
        let reading = blocked("trust_prompt");
        let partial = "Accessing workspace:\n\n/tmp/ws/agent_a\n\n\
                       > Yes, I trust this folder\n  No, exit\n\n  ↑/↓ Navigate · enter Confirm\n";
        let decided = decide("s", "agy", &workspace(), partial, partial, Some(&reading));
        assert_eq!(
            decided,
            Decision::Nothing("the engine's own reading shows no trust dialog")
        );
        // One read of the dialog and one without it: nothing either.
        assert!(!matches!(
            decide("s", "agy", &workspace(), TRUST, partial, Some(&reading)),
            Decision::Answer { .. }
        ));
    }

    #[test]
    fn the_approvals_item_shows_the_switch_its_answers_and_the_breaker() {
        let ledger = Ledger::from_json(&json!([
            {"id": 1, "session_id": "session_a", "created_at_ms": 990_000},
        ]));
        assert_eq!(
            auto_for(Mode::Startup, &ledger, "session_a", 1_000_000),
            json!({"state": "startup", "answered": 1, "breaker": "off"})
        );
        assert_eq!(
            auto_for(Mode::All, &ledger, "session_b", 1_000_000),
            json!({"state": "all", "answered": 0, "breaker": "closed"})
        );
    }

    fn styled_trust_with_chrome(
        select_yes: bool,
        cursor: &str,
        top_chrome: &str,
        bottom_chrome: &str,
        account_line: &str,
    ) -> TuiSnapshot {
        let choice_lines = if select_yes {
            "\x1b[0;7m> Yes, I trust this folder\x1b[0m\r\n  No, exit"
        } else {
            "> Yes, I trust this folder\r\n\x1b[0;7m  No, exit\x1b[0m"
        };
        let mut raw_vt = String::from("\x1b[H\x1b[2J");
        if !account_line.is_empty() {
            raw_vt.push_str(account_line);
            raw_vt.push_str("\r\n");
        }
        if !top_chrome.is_empty() {
            raw_vt.push_str(top_chrome);
            raw_vt.push_str("\r\n");
        }
        raw_vt.push_str("Accessing workspace:\r\n\r\n/tmp/ws/agent_a\r\n\r\n");
        raw_vt.push_str("Do you trust the contents of this project?\r\n\r\n");
        raw_vt.push_str(
            "Antigravity CLI requires permission to read, edit, and execute files here.\r\n\r\n",
        );
        raw_vt.push_str(choice_lines);
        raw_vt.push_str("\r\n\r\n  ↑/↓ Navigate · enter Confirm");
        if !bottom_chrome.is_empty() {
            raw_vt.push_str("\r\n");
            raw_vt.push_str(bottom_chrome);
        }
        raw_vt.push_str(cursor);
        raw_vt.push_str("\x1b[?9001l");
        TuiSnapshot::from_styled_vt(
            RawStyledSnapshot {
                address: "t1",
                cols: 120,
                rows: 40,
                live_state: TerminalLiveState::Live { pid: Some(101) },
                title: None,
                raw_vt: &raw_vt,
            },
            SnapshotObservation {
                agent: Some("agy".to_string()),
                agent_status: AgentStatus::Blocked,
                rule: Some("trust_prompt".to_string()),
                blocker_visible: true,
            },
        )
    }

    fn styled_trust_snapshot(select_yes: bool) -> TuiSnapshot {
        let cursor = if select_yes {
            "\x1b[9;3H"
        } else {
            "\x1b[10;3H"
        };
        styled_trust_with_chrome(select_yes, cursor, "", "", "")
    }

    #[test]
    fn spinner_timer_and_cursor_jitter_still_answer_cleanly() {
        let r1 = styled_trust_with_chrome(
            true,
            "\x1b[1;5H",
            "⠋ Thinking... 1.0s",
            "elapsed 1s · tokens 10",
            "",
        );
        let r2 = styled_trust_with_chrome(
            true,
            "\x1b[2;9H",
            "⠙ Thinking... 1.5s",
            "elapsed 2s · tokens 12",
            "",
        );
        let r3 = styled_trust_with_chrome(
            true,
            "\x1b[3;14H",
            "⠹ Thinking... 2.0s",
            "elapsed 3s · tokens 15",
            "",
        );
        assert_ne!(r1.guard(), r2.guard());
        assert_ne!(r2.guard(), r3.guard());

        let decided = decide_snapshots("session_a", "agy", &workspace(), &r1, &r2);
        assert!(matches!(
            decided,
            Decision::Answer {
                require_styled: true,
                ..
            }
        ));

        let world = Fake::new(vec![live("session_a", false)], TRUST);
        world.push_reads(
            "exec_session_a",
            vec![
                Ok(CapturedSnapshot::ok(r1)),
                Ok(CapturedSnapshot::ok(r2)),
                Ok(CapturedSnapshot::ok(r3)),
            ],
        );
        let lines = Resolver::new(Mode::All).step(&world).expect("step");
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("answered"), "{lines:?}");
        assert_eq!(world.keys().len(), 1);
    }

    #[test]
    fn option_change_reverse_video_shift_and_fidelity_drop_are_intercepted_and_logged() {
        let snap_yes = styled_trust_snapshot(true);
        let snap_no_hl = styled_trust_snapshot(false);
        assert_eq!(snap_yes.plain_lines(), snap_no_hl.plain_lines());

        let drifted = decide_snapshots("session_a", "agy", &workspace(), &snap_yes, &snap_no_hl);
        assert!(
            matches!(drifted, Decision::Drifted { ref why, .. } if why.contains("selection moved")),
            "{drifted:?}"
        );

        let plain = plain_snapshot(TRUST, Some(&blocked("trust_prompt")));
        let downgraded = decide_snapshots("session_a", "agy", &workspace(), &snap_yes, &plain);
        assert!(
            matches!(downgraded, Decision::Drifted { ref why, .. } if why.contains("fidelity")),
            "{downgraded:?}"
        );

        // Option text mutation between reads is intercepted & logged cleanly.
        let mutated_text = TRUST.replace("/tmp/ws/agent_a", "/tmp/ws/other_dir");
        let mutated_snap = plain_snapshot(&mutated_text, Some(&blocked("trust_prompt")));
        let plain_yes = plain_snapshot(TRUST, Some(&blocked("trust_prompt")));
        assert!(matches!(
            decide_snapshots("session_a", "agy", &workspace(), &plain_yes, &mutated_snap),
            Decision::Drifted { .. }
        ));

        // Pre-submit SGR highlight shift between Read 2 and Read 3 aborts submit & logs once.
        let world = Fake::new(vec![live("session_a", false)], TRUST);
        world.push_reads(
            "exec_session_a",
            vec![
                Ok(CapturedSnapshot::ok(snap_yes.clone())),
                Ok(CapturedSnapshot::ok(snap_yes)),
                Ok(CapturedSnapshot::ok(snap_no_hl)),
            ],
        );
        let lines = Resolver::new(Mode::All).step(&world).expect("step");
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("aborted"), "{lines:?}");
        assert!(world.keys().is_empty());
    }

    #[test]
    fn agy_account_masking_matches_across_styled_vt_and_plain_text_fallback() {
        let banner = "▀▀▀▀▀▀ alice@example.invalid (Pro)";
        let styled = styled_trust_with_chrome(true, "\x1b[9;3H", "", "", banner);
        let masked_plain =
            spawn_core::driver::excerpt_for(Some("agy"), &format!("{banner}\n{TRUST}"));
        let plain = plain_snapshot(&masked_plain, Some(&blocked("trust_prompt")));

        let id_styled =
            extract_dialog_identity("session_a", "agy", &styled).expect("styled dialog identity");
        let id_plain =
            extract_dialog_identity("session_a", "agy", &plain).expect("plain dialog identity");
        assert_eq!(id_styled.dialog_id, id_plain.dialog_id);
        assert_eq!(id_styled.choices, id_plain.choices);
        assert_eq!(id_styled.selected, id_plain.selected);
    }

    #[test]
    fn capture_and_presubmit_errors_log_and_do_not_abort_remaining_executions() {
        let snap = styled_trust_snapshot(true);
        let live_a = live("session_a", false);
        let live_b = live("session_b", false);
        let world = Fake::new(vec![live_a.clone(), live_b.clone()], TRUST);
        world.push_reads(
            "exec_session_a",
            vec![
                Ok(CapturedSnapshot::ok(snap.clone())),
                Ok(CapturedSnapshot::ok(snap.clone())),
                Err("transient read failure".to_string()),
            ],
        );
        world.push_reads(
            "exec_session_b",
            vec![
                Ok(CapturedSnapshot::ok(snap.clone())),
                Ok(CapturedSnapshot::ok(snap.clone())),
                Ok(CapturedSnapshot::ok(snap.clone())),
            ],
        );

        let lines = Resolver::new(Mode::All)
            .step(&world)
            .expect("step must not abort");
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(
            lines[0].contains("session_a") && lines[0].contains("aborted"),
            "{lines:?}"
        );
        assert!(
            lines[1].contains("session_b") && lines[1].contains("answered"),
            "{lines:?}"
        );
        assert_eq!(world.keys().len(), 1);
        assert!(world.keys()[0].starts_with("resolve:exec_session_b:"));

        // Read-1 capture error logs once cleanly and still processes remaining executions.
        let read1_world = Fake::new(vec![live_a, live_b], TRUST);
        read1_world.push_reads(
            "exec_session_a",
            vec![Err("socket unreachable".to_string())],
        );
        read1_world.push_reads(
            "exec_session_b",
            vec![
                Ok(CapturedSnapshot::ok(snap.clone())),
                Ok(CapturedSnapshot::ok(snap.clone())),
                Ok(CapturedSnapshot::ok(snap)),
            ],
        );
        let r1_lines = Resolver::new(Mode::All)
            .step(&read1_world)
            .expect("read1 error must not abort");
        assert_eq!(r1_lines.len(), 2, "{r1_lines:?}");
        assert!(
            r1_lines[0].contains("could not capture screen"),
            "{r1_lines:?}"
        );
        assert!(r1_lines[1].contains("answered"), "{r1_lines:?}");
    }

    struct StubSnapshotHost {
        reading: AgentReading,
        snapshot_err: Option<&'static str>,
    }

    impl TerminalHost for StubSnapshotHost {
        fn start(&self, _launch: &spawn_core::port::Launch) -> Result<(), TerminalError> {
            Ok(())
        }
        fn stage_text(
            &self,
            _t: &TerminalName,
            _w: &WorkspaceId,
            _x: &str,
        ) -> Result<(), TerminalError> {
            Ok(())
        }
        fn submit_staged(&self, _t: &TerminalName, _w: &WorkspaceId) -> Result<(), TerminalError> {
            Ok(())
        }
        fn send_keys(
            &self,
            _t: &TerminalName,
            _w: &WorkspaceId,
            _k: &[&str],
        ) -> Result<(), TerminalError> {
            Ok(())
        }
        fn is_alive(&self, _t: &TerminalName, _w: &WorkspaceId) -> Result<bool, TerminalError> {
            Ok(true)
        }
        fn capture_tail(
            &self,
            _t: &TerminalName,
            _w: &WorkspaceId,
            _l: usize,
        ) -> Result<String, TerminalError> {
            Ok(TRUST.to_string())
        }
        fn capture_snapshot(
            &self,
            _t: &TerminalName,
            _w: &WorkspaceId,
        ) -> Result<Option<TuiSnapshot>, TerminalError> {
            if let Some(err) = self.snapshot_err {
                return Err(TerminalError(err.to_string()));
            }
            Ok(None)
        }
        fn read_from(
            &self,
            _w: &WorkspaceId,
            _p: &str,
            _o: u64,
        ) -> Result<Option<Vec<u8>>, TerminalError> {
            Ok(None)
        }
        fn write_new(&self, _w: &WorkspaceId, _p: &str, _b: &[u8]) -> Result<bool, TerminalError> {
            Ok(false)
        }
        fn terminate(&self, _t: &TerminalName, _w: &WorkspaceId) -> Result<(), TerminalError> {
            Ok(())
        }
        fn agent(
            &self,
            _t: &TerminalName,
            _w: &WorkspaceId,
        ) -> Result<Option<AgentReading>, TerminalError> {
            Ok(Some(self.reading.clone()))
        }
    }

    #[test]
    fn non_herdr_core_host_and_snapshot_error_fallback_behave_safely() {
        let term = TerminalName::new("spawn-exec_1").expect("terminal");
        let ws = workspace();

        // Host returning `Ok(None)` from `capture_snapshot` falls back to `capture_tail` cleanly.
        let none_host = StubSnapshotHost {
            reading: blocked("trust_prompt"),
            snapshot_err: None,
        };
        let cap = capture_host_snapshot(&none_host, &term, &ws, || Ok(TRUST.to_string()))
            .expect("none snapshot fallback");
        assert!(cap.fallback_warning.is_none());
        assert!(cap.snapshot.plain_text().contains("Do you trust"));

        // Snapshot error must fall back cleanly with warning and Resolver::step must log it + answer.
        let err_host = StubSnapshotHost {
            reading: blocked("trust_prompt"),
            snapshot_err: Some("herdr-core socket unreachable"),
        };
        let r1 = capture_host_snapshot(&err_host, &term, &ws, || Ok(TRUST.to_string()))
            .expect("fallback on err");
        let r2 = capture_host_snapshot(&err_host, &term, &ws, || Ok(TRUST.to_string()))
            .expect("fallback on err");
        let r3 = capture_host_snapshot(&err_host, &term, &ws, || Ok(TRUST.to_string()))
            .expect("fallback on err");
        assert!(
            r1.fallback_warning
                .as_deref()
                .is_some_and(|w| w.contains("unreachable"))
        );

        let world = Fake::new(vec![live("session_a", false)], TRUST);
        world.push_reads("exec_session_a", vec![Ok(r1), Ok(r2), Ok(r3)]);
        let lines = Resolver::new(Mode::All).step(&world).expect("step");
        assert!(
            lines
                .iter()
                .any(|l| l.contains("fell back") && l.contains("unreachable")),
            "{lines:?}"
        );
        assert!(lines.iter().any(|l| l.contains("answered")), "{lines:?}");
        assert_eq!(world.keys().len(), 1);
    }

    fn styled_test_snapshot(raw_vt: &str) -> TuiSnapshot {
        TuiSnapshot::from_styled_vt(
            spawn_core::tui::RawStyledSnapshot {
                address: "t1",
                cols: 120,
                rows: 24,
                live_state: spawn_core::tui::TerminalLiveState::Live { pid: Some(7) },
                title: None,
                raw_vt,
            },
            spawn_core::tui::SnapshotObservation::default(),
        )
    }

    #[test]
    fn empty_choices_ignores_external_reverse_video_status_bar_but_tracks_dialog_highlight() {
        // External reverse-video status bar + braille spinner must never masquerade as selection when choices is empty.
        let external_only = styled_test_snapshot(
            "\x1b[H\x1b[2J\x1b[0;7m NORMAL | main \x1b[0m\r\n\
             \x1b[0;7m ⠋ Working (00:01) \x1b[0m\r\n\
             \r\n\r\n\r\n\r\n\r\n\r\n\
             Quick safety check: Is this a project you created or one you trust?\r\n\
             y. Yes, I trust this folder\r\n\
             n. No, exit\r\n\
             Enter y/n:\r\n\
             Enter to confirm · Esc to cancel\r\n\
             \x1b[0;7m [status] elapsed 00:12 \x1b[0m\r\n\x1b[?9001l",
        );
        let external_only_tick = styled_test_snapshot(
            "\x1b[H\x1b[2J\x1b[0;7m NORMAL | main \x1b[0m\r\n\
             \x1b[0;7m ⠹ Working (00:09) \x1b[0m\r\n\
             \r\n\r\n\r\n\r\n\r\n\r\n\
             Quick safety check: Is this a project you created or one you trust?\r\n\
             y. Yes, I trust this folder\r\n\
             n. No, exit\r\n\
             Enter y/n:\r\n\
             Enter to confirm · Esc to cancel\r\n\
             \x1b[0;7m [status] elapsed 00:19 \x1b[0m\r\n\x1b[?9001l",
        );
        assert!(external_only.choices().is_empty());
        assert!(
            external_only.dialog_guard().is_none() && external_only_tick.dialog_guard().is_none(),
            "borderless snapshots must fail closed (dialog_guard() == None)"
        );
        assert_eq!(
            super::selected_choice_label(None, &external_only, &external_only.plain_text(), &[]),
            None
        );
        assert_eq!(
            super::selected_choice_label(
                None,
                &external_only_tick,
                &external_only_tick.plain_text(),
                &[]
            ),
            None
        );

        // When an unnumbered dialog line itself carries reverse-video highlight inside the dialog
        // window, keep that selection while still dropping outside reverse-video bars.
        let with_dialog_hl = styled_test_snapshot(
            "\x1b[H\x1b[2J\x1b[0;7m NORMAL | main \x1b[0m\r\n\
             \x1b[0;7m ⠹ Working (00:09) \x1b[0m\r\n\
             \r\n\r\n\r\n\r\n\r\n\r\n\
             Quick safety check: Is this a project you created or one you trust?\r\n\
             \x1b[0;7mYes, I trust this folder\x1b[0m\r\n\
             No, exit\r\n\
             Enter y/n:\r\n\
             Enter to confirm · Esc to cancel\r\n\
             \x1b[0;7m [status] elapsed 00:12 \x1b[0m\r\n\x1b[?9001l",
        );
        assert!(with_dialog_hl.choices().is_empty());
        assert_eq!(
            super::selected_choice_label(None, &with_dialog_hl, &with_dialog_hl.plain_text(), &[]),
            Some("Yes, I trust this folder".to_string())
        );
    }

    #[test]
    fn bordered_empty_choices_dialog_guard_ignores_external_reverse_video_spinner_ticks() {
        let bordered = styled_test_snapshot(
            "\x1b[H\x1b[2J\x1b[0;7m NORMAL | main \x1b[0m\r\n\
             \x1b[0;7m ⠋ Working (00:01) \x1b[0m\r\n\
             \r\n\r\n\r\n\r\n\r\n\r\n\
             ────────────────────\r\n\
             Quick safety check: Is this a project you created or one you trust?\r\n\
             y. Yes, I trust this folder\r\n\
             n. No, exit\r\n\
             Enter y/n:\r\n\
             Enter to confirm · Esc to cancel\r\n\
             ────────────────────\r\n\
             \x1b[0;7m [status] elapsed 00:12 \x1b[0m\r\n\x1b[?9001l",
        );
        let bordered_tick = styled_test_snapshot(
            "\x1b[H\x1b[2J\x1b[0;7m NORMAL | main \x1b[0m\r\n\
             \x1b[0;7m ⠹ Working (00:09) \x1b[0m\r\n\
             \r\n\r\n\r\n\r\n\r\n\r\n\
             ────────────────────\r\n\
             Quick safety check: Is this a project you created or one you trust?\r\n\
             y. Yes, I trust this folder\r\n\
             n. No, exit\r\n\
             Enter y/n:\r\n\
             Enter to confirm · Esc to cancel\r\n\
             ────────────────────\r\n\
             \x1b[0;7m [status] elapsed 00:19 \x1b[0m\r\n\x1b[?9001l",
        );
        assert!(bordered.dialog_guard().is_some());
        assert_eq!(
            bordered.dialog_guard(),
            bordered_tick.dialog_guard(),
            "external reverse-video spinner/timer tick must preserve bordered dialog_guard"
        );
    }
}
