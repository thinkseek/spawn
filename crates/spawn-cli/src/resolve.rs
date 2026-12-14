//! Run-time dialog resolver (`SPAWN_AUTO_APPROVE = off | startup | all`).
//! Answers proven dialogs from `spawn_core::driver::table_answer` under
//! principal `spawn-resolve`, gated by dual-read identity, breaker limits,
//! and pre-submit live verification.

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

pub(crate) const PRINCIPAL: &str = spawn_core::bridge::RESOLVE_PRINCIPAL;
pub(crate) const STILL_SHOWS_MS: i64 = 5_000;
pub(crate) const EXECUTION_ANSWERS: usize = 5;
pub(crate) const EXECUTION_WINDOW_MS: i64 = 600_000;
pub(crate) const FLEET_ANSWERS: usize = 20;
const ONE_ANSWER_MS: i64 = 1_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Off,
    Startup,
    All,
}

impl Mode {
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

    pub(crate) fn from_env() -> (Self, Option<String>) {
        match Self::parse(crate::config::env_value("SPAWN_AUTO_APPROVE").as_deref()) {
            Ok(mode) => (mode, None),
            Err(warning) => (Self::Startup, Some(warning)),
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Startup => "startup",
            Self::All => "all",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Answered {
    pub(crate) id: i64,
    pub(crate) session: String,
    pub(crate) created_at_ms: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Ledger {
    pub(crate) answered: Vec<Answered>,
}

impl Ledger {
    pub(crate) fn from_json(commands: &Value) -> Self {
        Self {
            answered: commands
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|cmd| {
                    Some(Answered {
                        id: cmd["id"].as_i64()?,
                        session: cmd["session_id"].as_str()?.to_string(),
                        created_at_ms: cmd["created_at_ms"].as_i64().unwrap_or(0),
                    })
                })
                .collect(),
        }
    }

    fn get(&self, id: i64) -> Option<&Answered> {
        self.answered.iter().find(|a| a.id == id)
    }

    pub(crate) fn answers(&self, session: Option<&str>, since_ms: i64) -> usize {
        let mut times: Vec<(&str, i64)> = self
            .answered
            .iter()
            .filter(|a| session.is_none_or(|s| a.session == s) && a.created_at_ms >= since_ms)
            .map(|a| (a.session.as_str(), a.created_at_ms))
            .collect();
        times.sort_unstable();
        let (mut count, mut last) = (0, None::<(&str, i64)>);
        for (s, at) in times {
            if last.is_none_or(|(prev, then)| prev != s || at - then >= ONE_ANSWER_MS) {
                count += 1;
            }
            last = Some((s, at));
        }
        count
    }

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DialogIdentity {
    pub(crate) dialog_id: String,
    pub(crate) choices: Vec<String>,
    pub(crate) selected: Option<String>,
}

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Decision {
    Answer {
        dialog: String,
        keys: KeyChordSequence,
        expected_dialog: DialogIdentity,
        require_styled: bool,
    },
    Escalate {
        dialog: String,
        why: String,
    },
    Drifted {
        dialog: String,
        why: String,
    },
    Nothing(&'static str),
}

fn snapshot_text(engine: &str, snapshot: &TuiSnapshot) -> String {
    spawn_core::driver::excerpt_for(Some(engine), &snapshot.plain_text())
}

fn anchored_bottom_lines<'a>(rule: &str, lines: &'a [String]) -> &'a [String] {
    if rule == "trust_prompt"
        && let Some(start) = lines.iter().position(|line| {
            let l = line.to_ascii_lowercase();
            l.starts_with("accessing workspace:")
                || l.starts_with("do you trust")
                || l.starts_with("quick safety check:")
        })
        && let Some(end_rel) = lines[start..].iter().rposition(|line| {
            let l = line.to_ascii_lowercase();
            l.contains("confirm") || l.starts_with("no, exit") || l.starts_with("yes, i trust")
        })
    {
        return &lines[start..=start + end_rel];
    }
    &lines[lines.len().saturating_sub(8)..]
}

fn bottom_id(session: &str, rule: &str, pane: &str) -> String {
    let lines: Vec<String> = pane
        .lines()
        .map(normalized)
        .filter(|l| !l.is_empty())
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
    let match_choice = |label: &str| {
        let norm = strip_choice_prefix(label);
        choices
            .iter()
            .find(|c| strip_choice_prefix(c) == norm)
            .cloned()
    };
    let highlighted = snapshot.highlighted_lines();
    let matched_hl: Vec<String> = highlighted.iter().filter_map(|l| match_choice(l)).collect();
    if !matched_hl.is_empty() {
        return Some(matched_hl.join("\n"));
    }
    if choices.is_empty() && !highlighted.is_empty() {
        let dialog_lines: Vec<String> = snapshot
            .dialog_plain_lines()
            .into_iter()
            .map(normalized)
            .filter(|l| !l.is_empty())
            .collect();
        let fallback_lines: Vec<String> = text
            .lines()
            .map(normalized)
            .filter(|l| !l.is_empty() && !spawn_core::tui::is_status_chrome_line(l))
            .collect();
        let anchored = if dialog_lines.is_empty() {
            anchored_bottom_lines("", &fallback_lines)
        } else {
            &dialog_lines
        };
        let filtered: Vec<String> = highlighted
            .into_iter()
            .filter(|l| {
                !spawn_core::tui::is_status_chrome_line(l) && anchored.contains(&normalized(l))
            })
            .collect();
        if !filtered.is_empty() {
            return Some(normalized(&filtered.join("\n")));
        }
    }
    if let Some(selected) = snapshot.selected_choice() {
        return Some(match_choice(&selected.label).unwrap_or_else(|| selected.label.clone()));
    }
    if let Some(prompt) = prompt {
        return prompt.cursor.as_ref().and_then(|id| {
            prompt
                .choices
                .iter()
                .find(|c| &c.id == id)
                .map(|c| c.label.clone())
        });
    }
    text.lines().find_map(|l| {
        l.trim()
            .strip_prefix(['>', '❯'])
            .map(|r| r.trim().to_string())
    })
}

fn dialog_parts(
    prompt: Option<&Prompt>,
    snapshot: &TuiSnapshot,
    text: &str,
) -> (Vec<String>, Option<String>, Vec<String>) {
    let choices: Vec<String> = prompt.map_or_else(
        || {
            let trust: Vec<String> = text
                .lines()
                .map(|l| l.trim().trim_start_matches(['>', '❯']).trim().to_string())
                .filter(|l| l.starts_with("Yes, I trust") || l.starts_with("No, exit"))
                .collect();
            if trust.is_empty() {
                snapshot.choices().iter().map(|c| c.label.clone()).collect()
            } else {
                trust
            }
        },
        |p| p.choices.iter().map(|c| c.label.clone()).collect(),
    );
    let cursor = selected_choice_label(prompt, snapshot, text, &choices);
    let body = prompt.map_or_else(
        || text.lines().map(|l| l.trim().to_string()).collect(),
        |p| p.body.clone(),
    );
    (choices, cursor, body)
}

pub(crate) fn extract_dialog_identity(
    session: &str,
    engine: &str,
    snapshot: &TuiSnapshot,
) -> Option<DialogIdentity> {
    let text = snapshot_text(engine, snapshot);
    let driver = driver_or_default(engine);
    let trust_rule =
        (driver.id() != "claude").then(|| snapshot.rule()).flatten() == Some("trust_prompt");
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

pub(crate) fn decide_snapshots(
    session: &str,
    engine: &str,
    workspace: &WorkspaceId,
    first: &TuiSnapshot,
    second: &TuiSnapshot,
) -> Decision {
    let (first_text, second_text) = (snapshot_text(engine, first), snapshot_text(engine, second));
    if first.selection_observable() != second.selection_observable() {
        let dialog = extract_dialog_identity(session, engine, first)
            .or_else(|| extract_dialog_identity(session, engine, second))
            .map_or_else(
                || bottom_id(session, "fidelity", &second_text),
                |id| id.dialog_id,
            );
        return Decision::Drifted {
            dialog,
            why: "snapshot fidelity changed between reads".into(),
        };
    }
    let driver = driver_or_default(engine);
    let herdr_rule = (driver.id() != "claude").then(|| second.rule()).flatten();
    let trust_rule = herdr_rule == Some("trust_prompt");
    if trust_rule {
        if driver.startup_answer(&first_text).is_none()
            || driver.startup_answer(&second_text).is_none()
        {
            return Decision::Nothing("the engine's own reading shows no trust dialog");
        }
    } else if driver.read_screen(&second_text).state != ScreenState::Permission {
        return Decision::Nothing("the engine's own reading shows no dialog");
    }
    let prompts = (detect(&first_text), detect(&second_text));
    let (dialog, prompt) = match &prompts {
        (Some(one), Some(two)) if one.id(session) == two.id(session) => {
            (two.id(session), Some(two.clone()))
        }
        (None, None) if trust_rule => {
            let id2 = bottom_id(session, "trust_prompt", &second_text);
            if bottom_id(session, "trust_prompt", &first_text) != id2 {
                return Decision::Drifted {
                    dialog: id2,
                    why: "trust dialog changed between reads".into(),
                };
            }
            (id2, None)
        }
        (None, None) => {
            return Decision::Escalate {
                dialog: bottom_id(session, "unread", &second_text),
                why: "a dialog Spawn reads no prompt on".into(),
            };
        }
        _ => return Decision::Nothing("two reads in a row show two dialogs"),
    };
    if driver.id() != "claude"
        && !(second.agent_status() == AgentStatus::Blocked
            && second.rule().is_some()
            && second.blocker_visible())
    {
        return Decision::Nothing("the host does not read the agent blocked by a named rule");
    }
    let (c1, s1, _) = dialog_parts(prompts.0.as_ref(), first, &first_text);
    let (c2, s2, body) = dialog_parts(prompt.as_ref(), second, &second_text);
    if (c1 != c2) || (s1 != s2) {
        let why = if s1 == s2 {
            "dialog choices changed between reads"
        } else {
            "dialog selection moved between reads"
        };
        return Decision::Drifted {
            dialog,
            why: why.into(),
        };
    }
    let expected = DialogIdentity {
        dialog_id: dialog.clone(),
        choices: c2,
        selected: s2,
    };
    if let Some(why) = hard_block(&second_text, &expected.choices) {
        return Decision::Escalate {
            dialog,
            why: format!("a hard block ({why})"),
        };
    }
    let kind = if trust_rule {
        "trust"
    } else {
        prompt.as_ref().map_or("unread", |p| p.kind)
    };
    let shown = Dialog {
        rule: herdr_rule,
        kind,
        cursor: expected.selected.as_deref(),
        choices: &expected.choices,
        body: &body,
    };
    answer_to_decision(
        table_answer(driver.id(), &shown, workspace),
        dialog,
        expected,
        second.selection_observable(),
    )
}

fn answer_to_decision(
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
                why: "an answer with an unsupported VT key chord".into(),
            },
        },
        Answer::Escalate(why) => Decision::Escalate {
            dialog,
            why: why.into(),
        },
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Live {
    pub(crate) session: String,
    pub(crate) agent: String,
    pub(crate) execution: String,
    pub(crate) engine: String,
    pub(crate) started_ms: i64,
    pub(crate) busy: bool,
}

struct AnswerPlan<'a> {
    dialog: &'a str,
    keys: &'a KeyChordSequence,
    named: &'a [NamedKey],
    expected_dialog: &'a DialogIdentity,
    require_styled: bool,
}

pub(crate) trait World {
    fn now_ms(&self) -> Result<i64, String>;
    fn ledger(&self) -> Result<Ledger, String>;
    fn live(&self) -> Result<Vec<Live>, String>;
    fn capture_snapshot(&self, live: &Live) -> Result<CapturedSnapshot, String>;
    fn pause(&self);
    fn workspace(&self, live: &Live) -> Result<WorkspaceId, String>;
    fn submit(&self, live: &Live, key: &str, named: NamedKey) -> Result<i64, String>;
}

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
                    self.say(
                        lines,
                        &format!("{}:capture_fallback", live.execution),
                        format!("resolve: {} {warn}", live.session),
                    );
                }
                Some(captured.snapshot)
            }
            Err(err) => {
                self.say(
                    lines,
                    err_subject,
                    format!("resolve: {} {err_prefix}: {err}", live.session),
                );
                None
            }
        }
    }

    pub(crate) fn step(&mut self, world: &dyn World) -> Result<Vec<String>, String> {
        let mut lines = Vec::new();
        if !self.runs() {
            return Ok(lines);
        }
        let (now, mut ledger) = (world.now_ms()?, world.ledger()?);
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
        let cap_subj = format!("{}:capture_err", live.execution);
        let Some(first) =
            self.capture_with_log(world, live, lines, &cap_subj, "could not capture screen")
        else {
            return Ok(());
        };
        let first_text = snapshot_text(&live.engine, &first);
        if driver_or_default(&live.engine)
            .read_screen(&first_text)
            .state
            != ScreenState::Permission
            && first.rule() != Some("trust_prompt")
        {
            return Ok(());
        }
        world.pause();
        let Some(second) =
            self.capture_with_log(world, live, lines, &cap_subj, "could not capture screen")
        else {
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
            Decision::Escalate { dialog, why } => self.say(
                lines,
                &format!("{}:{dialog}", live.execution),
                format!("resolve: {} escalated {dialog}: {why}", live.session),
            ),
            Decision::Drifted { dialog, why } => self.say(
                lines,
                &format!("{}:{dialog}:drift", live.execution),
                format!("resolve: {} deferred {dialog}: {why}", live.session),
            ),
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
                    self.say(
                        lines,
                        &format!("{}:{dialog}", live.execution),
                        format!(
                            "resolve: {} escalated {dialog}: an answer with a VT key chord outside the audited key command set",
                            live.session
                        ),
                    );
                    return Ok(());
                };
                if let Some(why) = ledger.breaker(&live.session, live.started_ms, now) {
                    self.say(
                        lines,
                        &format!("{}:open", live.execution),
                        format!(
                            "resolve: {} breaker open, escalated {dialog}: {why}",
                            live.session
                        ),
                    );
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
        let Some(live_snap) = self.capture_with_log(
            world,
            live,
            lines,
            &format!("{}:{}:presubmit_err", live.execution, plan.dialog),
            &format!("aborted {} before submit", plan.dialog),
        ) else {
            return false;
        };
        let abort = if plan.require_styled && !live_snap.selection_observable() {
            Some((
                "presubmit_fidelity",
                "snapshot fidelity downgraded before submission",
            ))
        } else if extract_dialog_identity(&live.session, &live.engine, &live_snap).as_ref()
            != Some(plan.expected_dialog)
        {
            Some((
                "presubmit_drift",
                "dialog or selection changed before submission",
            ))
        } else {
            None
        };
        if let Some((tag, why)) = abort {
            self.say(
                lines,
                &format!("{}:{}:{tag}", live.execution, plan.dialog),
                format!(
                    "resolve: {} aborted {} before submit: {why}",
                    live.session, plan.dialog
                ),
            );
            return false;
        }
        true
    }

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
        let known: HashSet<i64> = ledger.answered.iter().map(|a| a.id).collect();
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
            let pressed: Vec<_> = plan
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
        let age = now - ledger.get(first).map_or(now, |a| a.created_at_ms);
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

pub(crate) struct Fleet<'a> {
    pub(crate) store: &'a spawn_postgres::PostgresStore,
    pub(crate) host: &'a spawn_host::LocalTerminalHost,
}

impl World for Fleet<'_> {
    fn now_ms(&self) -> Result<i64, String> {
        self.store.now_ms().map_err(|e| e.to_string())
    }

    fn ledger(&self) -> Result<Ledger, String> {
        self.store
            .commands_by(PRINCIPAL, 500)
            .map(|cmds| Ledger::from_json(&cmds))
            .map_err(|e| e.to_string())
    }

    fn live(&self) -> Result<Vec<Live>, String> {
        let board = self.store.fleet_board().map_err(|e| e.to_string())?;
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
            let id = SessionId::new(session).map_err(|e| e.to_string())?;
            let latest = self
                .store
                .executions(&id)
                .map_err(|e| e.to_string())?
                .into_iter()
                .find(|r| r.execution_id.as_str() == execution);
            out.push(Live {
                session: session.to_string(),
                agent: agent.to_string(),
                execution: execution.to_string(),
                engine: latest
                    .as_ref()
                    .and_then(|r| r.engine.clone())
                    .unwrap_or_else(|| spawn_core::driver::DEFAULT.to_string()),
                started_ms: latest.as_ref().map_or(0, |r| r.started_at.0),
                busy: row["open_command"] == true,
            });
        }
        Ok(out)
    }

    fn capture_snapshot(&self, live: &Live) -> Result<CapturedSnapshot, String> {
        let execution = ExecutionId::new(&live.execution).map_err(|e| e.to_string())?;
        let session = SessionId::new(&live.session).map_err(|e| e.to_string())?;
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
        let root = crate::env_or("SPAWN_WORKSPACE_ROOT", "/tmp");
        WorkspaceId::new(format!("{}:{root}/{}", live.agent, live.agent)).map_err(|e| e.to_string())
    }

    fn submit(&self, live: &Live, key: &str, named: NamedKey) -> Result<i64, String> {
        use spawn_core::port::CommandQueue;
        let submission = Submission {
            agent_id: AgentId::new(&live.agent).map_err(|e| e.to_string())?,
            session_id: SessionId::new(&live.session).map_err(|e| e.to_string())?,
            idempotency_key: IdempotencyKey::new(key).map_err(|e| e.to_string())?,
            action: CommandAction::Key { key: named },
        };
        let principal = Principal::new(PRINCIPAL).map_err(|e| e.to_string())?;
        self.store
            .submit(&principal, &submission)
            .map(|id| i64::try_from(id.0).unwrap_or(i64::MAX))
            .map_err(|e| format!("{key}: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use spawn_core::port::{AgentReading, TerminalError};
    use spawn_core::tui::{RawStyledSnapshot, SnapshotObservation};
    use std::cell::{Cell, RefCell};
    use std::collections::{HashMap, VecDeque};

    const TRUST: &str = "Accessing workspace:\n\n/tmp/ws/agent_a\n\n\
                         Do you trust the contents of this project?\n\n\
                         Antigravity CLI requires permission to read, edit, and execute files here.\n\n\
                         > Yes, I trust this folder\n  No, exit\n\n  ↑/↓ Navigate · enter Confirm\n";
    const PERMISSION: &str = "Bash command\n  cargo test\nDo you want to proceed?\n\
                              ❯ 1. Yes\n  2. Yes, and don't ask again\n  3. No\n";

    fn ws() -> WorkspaceId {
        WorkspaceId::new("agent_a:/tmp/ws/agent_a").unwrap()
    }

    fn blocked(rule: &str) -> AgentReading {
        AgentReading {
            agent: Some("agy".into()),
            status: AgentStatus::Blocked,
            rule: Some(rule.into()),
            blocker_visible: true,
            session: None,
            seq: 1,
            manifest: Some("2026.10.05.1".into()),
        }
    }

    fn live(session: &str, busy: bool) -> Live {
        Live {
            session: session.into(),
            agent: "agent_a".into(),
            execution: format!("exec_{session}"),
            engine: "agy".into(),
            started_ms: 0,
            busy,
        }
    }

    fn plain_snap(pane: &str, reading: Option<&AgentReading>) -> TuiSnapshot {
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
        s: &str,
        engine: &str,
        workspace: &WorkspaceId,
        a: &str,
        b: &str,
        reading: Option<&AgentReading>,
    ) -> Decision {
        decide_snapshots(
            s,
            engine,
            workspace,
            &plain_snap(a, reading),
            &plain_snap(b, reading),
        )
    }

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
                pane: RefCell::new(pane.into()),
                scripted: RefCell::new(HashMap::new()),
                reading: Some(blocked("trust_prompt")),
                commands: RefCell::new(Vec::new()),
                reads: Cell::new(0),
            }
        }
        fn push_reads(&self, exec: &str, seq: Vec<Result<CapturedSnapshot, String>>) {
            self.scripted
                .borrow_mut()
                .insert(exec.into(), VecDeque::from(seq));
        }
        fn keys(&self) -> Vec<String> {
            self.commands
                .borrow()
                .iter()
                .map(|(k, ..)| k.clone())
                .collect()
        }
        fn bump(&self) {
            self.reads.set(self.reads.get() + 1);
        }
    }

    impl World for Fake {
        fn now_ms(&self) -> Result<i64, String> {
            self.bump();
            Ok(self.now.get())
        }
        fn ledger(&self) -> Result<Ledger, String> {
            self.bump();
            let cmds: Vec<_> = self
                .commands
                .borrow()
                .iter()
                .rev()
                .map(|(_, s, id, at)| json!({"id": id, "session_id": s, "created_at_ms": at}))
                .collect();
            Ok(Ledger::from_json(&json!(cmds)))
        }
        fn live(&self) -> Result<Vec<Live>, String> {
            self.bump();
            Ok(self.lives.clone())
        }
        fn capture_snapshot(&self, live: &Live) -> Result<CapturedSnapshot, String> {
            self.bump();
            if let Some(seq) = self.scripted.borrow_mut().get_mut(&live.execution)
                && let Some(item) = seq.pop_front()
            {
                return item;
            }
            Ok(CapturedSnapshot::ok(plain_snap(
                &self.pane.borrow(),
                self.reading.as_ref(),
            )))
        }
        fn pause(&self) {}
        fn workspace(&self, _: &Live) -> Result<WorkspaceId, String> {
            Ok(ws())
        }
        fn submit(&self, live: &Live, key: &str, _: NamedKey) -> Result<i64, String> {
            let mut cmds = self.commands.borrow_mut();
            if let Some((_, _, id, _)) = cmds.iter().find(|(k, ..)| k == key) {
                return Ok(*id);
            }
            let id = i64::try_from(cmds.len()).unwrap() + 1;
            cmds.push((key.into(), live.session.clone(), id, self.now.get()));
            Ok(id)
        }
    }

    fn styled_trust(
        select_yes: bool,
        cursor: &str,
        top: &str,
        bottom: &str,
        acct: &str,
    ) -> TuiSnapshot {
        let choices = if select_yes {
            "\x1b[0;7m> Yes, I trust this folder\x1b[0m\r\n  No, exit"
        } else {
            "> Yes, I trust this folder\r\n\x1b[0;7m  No, exit\x1b[0m"
        };
        let mut raw_vt = String::from("\x1b[H\x1b[2J");
        for line in [acct, top] {
            if !line.is_empty() {
                raw_vt.push_str(line);
                raw_vt.push_str("\r\n");
            }
        }
        raw_vt.push_str(
            "Accessing workspace:\r\n\r\n/tmp/ws/agent_a\r\n\r\n\
             Do you trust the contents of this project?\r\n\r\n\
             Antigravity CLI requires permission to read, edit, and execute files here.\r\n\r\n",
        );
        raw_vt.push_str(choices);
        raw_vt.push_str("\r\n\r\n  ↑/↓ Navigate · enter Confirm");
        if !bottom.is_empty() {
            raw_vt.push_str("\r\n");
            raw_vt.push_str(bottom);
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
                agent: Some("agy".into()),
                agent_status: AgentStatus::Blocked,
                rule: Some("trust_prompt".into()),
                blocker_visible: true,
            },
        )
    }

    #[test]
    fn mode_breaker_auto_for_and_lifecycle_contract() {
        for (raw, want) in [
            (None, Ok(Mode::Startup)),
            (Some(""), Ok(Mode::Startup)),
            (Some("startup"), Ok(Mode::Startup)),
            (Some("off"), Ok(Mode::Off)),
            (Some(" all "), Ok(Mode::All)),
        ] {
            assert_eq!(Mode::parse(raw), want);
        }
        assert!(Mode::parse(Some("yes")).is_err() && PRINCIPAL == "spawn-resolve");

        for value in [None, Some("off"), Some("startup")] {
            let world = Fake::new(vec![live("session_a", false)], TRUST);
            let mut r = Resolver::new(Mode::parse(value).unwrap());
            assert!(!r.runs() && r.step(&world).unwrap().is_empty());
            assert!(world.keys().is_empty() && world.reads.get() == 0);
        }

        let world = Fake::new(vec![live("session_a", false)], TRUST);
        let lines = Resolver::new(Mode::All).step(&world).unwrap();
        let keys = world.keys();
        assert_eq!(keys.len(), 1);
        assert!(
            keys[0].starts_with("resolve:exec_session_a:session_a:") && keys[0].ends_with(":1:1")
        );
        assert!(lines[0].contains("answered"));
        world.now.set(world.now.get() + 1_000);
        Resolver::new(Mode::All).step(&world).unwrap();
        assert_eq!(world.keys().len(), 1);
        world.now.set(1_000_000 + STILL_SHOWS_MS);
        let mut restarted = Resolver::new(Mode::All);
        let lines = restarted.step(&world).unwrap();
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("still shows") && world.keys().len() == 1);
        for later in [30_000, 300_000] {
            world.now.set(1_000_000 + later);
            assert!(restarted.step(&world).unwrap().is_empty() && world.keys().len() == 1);
        }
    }

    #[test]
    fn breaker_limits_auto_for_and_busy_idle_contract() {
        let now = 10_000_000;
        let mk_ledger = |sessions: &[&str], count: i64| {
            let rows: Vec<_> = sessions
                .iter()
                .flat_map(|s| {
                    (0..count).map(move |n| json!({"id": n, "session_id": s, "created_at_ms": now - 50_000 + n * 2_000}))
                })
                .collect();
            Ledger::from_json(&json!(rows))
        };
        assert_eq!(
            mk_ledger(&["session_a"], 4).breaker("session_a", 0, now),
            None
        );
        assert!(
            mk_ledger(&["session_a"], 5)
                .breaker("session_a", 0, now)
                .is_some()
        );
        assert_eq!(
            mk_ledger(&["session_a"], 5).breaker("session_a", now - 1, now),
            None
        );
        let fleet: Vec<_> = (0..10).map(|n| format!("session_{n}")).collect();
        let names: Vec<_> = fleet.iter().map(String::as_str).collect();
        assert!(mk_ledger(&names, 2).breaker("session_x", 0, now).is_some());
        assert_eq!(mk_ledger(&names[..9], 2).breaker("session_x", 0, now), None);
        let one = Ledger::from_json(&json!([
            {"id": 2, "session_id": "s", "created_at_ms": 1_100},
            {"id": 1, "session_id": "s", "created_at_ms": 1_000},
        ]));
        assert_eq!(one.answers(Some("s"), 0), 1);
        let l = Ledger::from_json(
            &json!([{"id": 1, "session_id": "session_a", "created_at_ms": 990_000}]),
        );
        assert_eq!(
            auto_for(Mode::Startup, &l, "session_a", 1_000_000),
            json!({"state": "startup", "answered": 1, "breaker": "off"})
        );
        assert_eq!(
            auto_for(Mode::All, &l, "session_b", 1_000_000),
            json!({"state": "all", "answered": 0, "breaker": "closed"})
        );

        let open = Fake::new(vec![live("session_a", false)], TRUST);
        for n in 0..5 {
            open.commands.borrow_mut().push((
                format!("earlier-{n}"),
                "session_a".into(),
                100 + n,
                open.now.get() - 60_000 + n * 2_000,
            ));
        }
        assert!(Resolver::new(Mode::All).step(&open).unwrap()[0].contains("breaker open"));
        assert!(open.keys().iter().all(|k| k.starts_with("earlier-")));
        let busy = Fake::new(vec![live("session_a", true)], TRUST);
        Resolver::new(Mode::All).step(&busy).unwrap();
        assert!(busy.keys().is_empty());
        let mut ready = Fake::new(
            vec![live("session_a", false)],
            "────\n>\n────\n? for shortcuts\n",
        );
        ready.reading = Some(AgentReading {
            status: AgentStatus::Idle,
            rule: None,
            blocker_visible: false,
            ..blocked("trust_prompt")
        });
        Resolver::new(Mode::All).step(&ready).unwrap();
        assert!(ready.keys().is_empty());
    }

    #[test]
    fn decide_guards_trust_workspace_and_escalation_contract() {
        let claude = WorkspaceId::new("agent_a:/tmp/agent_a").unwrap();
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

        let perm = "Run command?\n  cargo test\n> 1. Yes\n  2. No\n↑/↓ Navigate · tab Amend · ctrl+g edit/expand command\nesc to cancel\n";
        assert_eq!(
            decide("s", "agy", &ws(), perm, perm, None),
            Decision::Nothing("the host does not read the agent blocked by a named rule")
        );
        let perm_r = blocked("permission_prompt");
        assert!(matches!(
            decide("s", "agy", &ws(), perm, perm, Some(&perm_r)),
            Decision::Escalate { .. }
        ));

        let reading = blocked("trust_prompt");
        let enter = KeyChordSequence::single(KeyChord::from(NamedKey::Enter));
        assert!(matches!(
            decide("s", "agy", &ws(), TRUST, TRUST, Some(&reading)),
            Decision::Answer { keys, require_styled: false, .. } if keys == enter
        ));
        let elsewhere = WorkspaceId::new("agent_b:/tmp/ws/agent_b").unwrap();
        assert!(matches!(
            decide("s", "agy", &elsewhere, TRUST, TRUST, Some(&reading)),
            Decision::Escalate { .. }
        ));
        let hidden = AgentReading {
            blocker_visible: false,
            ..reading.clone()
        };
        assert!(matches!(
            decide("s", "agy", &ws(), TRUST, TRUST, Some(&hidden)),
            Decision::Nothing(_)
        ));

        let partial = "Accessing workspace:\n\n/tmp/ws/agent_a\n\n> Yes, I trust this folder\n  No, exit\n\n  ↑/↓ Navigate · enter Confirm\n";
        assert_eq!(
            decide("s", "agy", &ws(), partial, partial, Some(&reading)),
            Decision::Nothing("the engine's own reading shows no trust dialog")
        );
        assert!(!matches!(
            decide("s", "agy", &ws(), TRUST, partial, Some(&reading)),
            Decision::Answer { .. }
        ));
    }

    #[test]
    fn styled_vt_jitter_drift_account_masking_and_presubmit_errors() {
        let r1 = styled_trust(
            true,
            "\x1b[1;5H",
            "⠋ Thinking... 1.0s",
            "elapsed 1s · tokens 10",
            "",
        );
        let r2 = styled_trust(
            true,
            "\x1b[2;9H",
            "⠙ Thinking... 1.5s",
            "elapsed 2s · tokens 12",
            "",
        );
        let r3 = styled_trust(
            true,
            "\x1b[3;14H",
            "⠹ Thinking... 2.0s",
            "elapsed 3s · tokens 15",
            "",
        );
        assert!(r1.guard() != r2.guard() && r2.guard() != r3.guard());
        assert!(matches!(
            decide_snapshots("session_a", "agy", &ws(), &r1, &r2),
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
        assert!(Resolver::new(Mode::All).step(&world).unwrap()[0].contains("answered"));

        let snap_yes = styled_trust(true, "\x1b[9;3H", "", "", "");
        let snap_no = styled_trust(false, "\x1b[10;3H", "", "", "");
        assert_eq!(snap_yes.plain_lines(), snap_no.plain_lines());
        assert!(
            matches!(decide_snapshots("session_a", "agy", &ws(), &snap_yes, &snap_no), Decision::Drifted { ref why, .. } if why.contains("selection moved"))
        );
        let plain = plain_snap(TRUST, Some(&blocked("trust_prompt")));
        assert!(
            matches!(decide_snapshots("session_a", "agy", &ws(), &snap_yes, &plain), Decision::Drifted { ref why, .. } if why.contains("fidelity"))
        );
        let mutated = plain_snap(
            &TRUST.replace("/tmp/ws/agent_a", "/tmp/ws/other_dir"),
            Some(&blocked("trust_prompt")),
        );
        assert!(matches!(
            decide_snapshots("session_a", "agy", &ws(), &plain, &mutated),
            Decision::Drifted { .. }
        ));

        let drift_w = Fake::new(vec![live("session_a", false)], TRUST);
        drift_w.push_reads(
            "exec_session_a",
            vec![
                Ok(CapturedSnapshot::ok(snap_yes.clone())),
                Ok(CapturedSnapshot::ok(snap_yes)),
                Ok(CapturedSnapshot::ok(snap_no)),
            ],
        );
        assert!(
            Resolver::new(Mode::All).step(&drift_w).unwrap()[0].contains("aborted")
                && drift_w.keys().is_empty()
        );
    }

    #[test]
    fn account_masking_and_capture_presubmit_errors_contract() {
        let snap_yes = styled_trust(true, "\x1b[9;3H", "", "", "");
        let banner = "▀▀▀▀▀▀ alice@example.invalid (Pro)";
        let id_s = extract_dialog_identity(
            "session_a",
            "agy",
            &styled_trust(true, "\x1b[9;3H", "", "", banner),
        )
        .unwrap();
        let masked = spawn_core::driver::excerpt_for(Some("agy"), &format!("{banner}\n{TRUST}"));
        let id_p = extract_dialog_identity(
            "session_a",
            "agy",
            &plain_snap(&masked, Some(&blocked("trust_prompt"))),
        )
        .unwrap();
        assert_eq!(id_s, id_p);

        for (seq_a, needle) in [
            (
                vec![
                    Ok(CapturedSnapshot::ok(snap_yes.clone())),
                    Ok(CapturedSnapshot::ok(snap_yes.clone())),
                    Err("transient".into()),
                ],
                "aborted",
            ),
            (
                vec![Err("socket unreachable".into())],
                "could not capture screen",
            ),
        ] {
            let w = Fake::new(
                vec![live("session_a", false), live("session_b", false)],
                TRUST,
            );
            w.push_reads("exec_session_a", seq_a);
            w.push_reads(
                "exec_session_b",
                vec![Ok(CapturedSnapshot::ok(snap_yes.clone())); 3],
            );
            let lines = Resolver::new(Mode::All).step(&w).unwrap();
            assert_eq!(lines.len(), 2);
            assert!(
                lines[0].contains(needle) && lines[1].contains("answered") && w.keys().len() == 1
            );
        }
    }

    struct StubSnapshotHost {
        reading: AgentReading,
        snapshot_err: Option<&'static str>,
    }

    impl TerminalHost for StubSnapshotHost {
        fn start(&self, _: &spawn_core::port::Launch) -> Result<(), TerminalError> {
            Ok(())
        }
        fn stage_text(
            &self,
            _: &TerminalName,
            _: &WorkspaceId,
            _: &str,
        ) -> Result<(), TerminalError> {
            Ok(())
        }
        fn submit_staged(&self, _: &TerminalName, _: &WorkspaceId) -> Result<(), TerminalError> {
            Ok(())
        }
        fn send_keys(
            &self,
            _: &TerminalName,
            _: &WorkspaceId,
            _: &[&str],
        ) -> Result<(), TerminalError> {
            Ok(())
        }
        fn is_alive(&self, _: &TerminalName, _: &WorkspaceId) -> Result<bool, TerminalError> {
            Ok(true)
        }
        fn capture_tail(
            &self,
            _: &TerminalName,
            _: &WorkspaceId,
            _: usize,
        ) -> Result<String, TerminalError> {
            Ok(TRUST.into())
        }
        fn capture_snapshot(
            &self,
            _: &TerminalName,
            _: &WorkspaceId,
        ) -> Result<Option<TuiSnapshot>, TerminalError> {
            self.snapshot_err
                .map_or(Ok(None), |e| Err(TerminalError(e.into())))
        }
        fn read_from(
            &self,
            _: &WorkspaceId,
            _: &str,
            _: u64,
        ) -> Result<Option<Vec<u8>>, TerminalError> {
            Ok(None)
        }
        fn write_new(&self, _: &WorkspaceId, _: &str, _: &[u8]) -> Result<bool, TerminalError> {
            Ok(false)
        }
        fn terminate(&self, _: &TerminalName, _: &WorkspaceId) -> Result<(), TerminalError> {
            Ok(())
        }
        fn agent(
            &self,
            _: &TerminalName,
            _: &WorkspaceId,
        ) -> Result<Option<AgentReading>, TerminalError> {
            Ok(Some(self.reading.clone()))
        }
    }

    #[test]
    fn host_snapshot_fallback_and_empty_choices_highlight_contract() {
        let term = TerminalName::new("spawn-exec_1").unwrap();
        let none_host = StubSnapshotHost {
            reading: blocked("trust_prompt"),
            snapshot_err: None,
        };
        let cap = capture_host_snapshot(&none_host, &term, &ws(), || Ok(TRUST.into())).unwrap();
        assert!(
            cap.fallback_warning.is_none() && cap.snapshot.plain_text().contains("Do you trust")
        );

        let err_host = StubSnapshotHost {
            reading: blocked("trust_prompt"),
            snapshot_err: Some("herdr-core socket unreachable"),
        };
        let reads: Vec<_> = (0..3)
            .map(|_| {
                Ok(capture_host_snapshot(&err_host, &term, &ws(), || Ok(TRUST.into())).unwrap())
            })
            .collect();
        assert!(
            reads[0]
                .as_ref()
                .unwrap()
                .fallback_warning
                .as_deref()
                .is_some_and(|w| w.contains("unreachable"))
        );
        let world = Fake::new(vec![live("session_a", false)], TRUST);
        world.push_reads("exec_session_a", reads);
        let lines = Resolver::new(Mode::All).step(&world).unwrap();
        assert!(
            lines
                .iter()
                .any(|l| l.contains("fell back") && l.contains("unreachable"))
        );
        assert!(lines.iter().any(|l| l.contains("answered")) && world.keys().len() == 1);

        let safety_vt = |spin: &str, secs: &str, border: bool, hl_yes: bool| {
            let b = if border {
                "────────────────────\r\n"
            } else {
                ""
            };
            let yes = if hl_yes {
                "\x1b[0;7mYes, I trust this folder\x1b[0m"
            } else {
                "y. Yes, I trust this folder"
            };
            let no = if hl_yes { "No, exit" } else { "n. No, exit" };
            let raw = format!(
                "\x1b[H\x1b[2J\x1b[0;7m NORMAL | main \x1b[0m\r\n\x1b[0;7m {spin} Working (00:{secs}) \x1b[0m\r\n\
                 \r\n\r\n\r\n\r\n\r\n\r\n{b}Quick safety check: Is this a project you created or one you trust?\r\n\
                 {yes}\r\n{no}\r\nEnter y/n:\r\nEnter to confirm · Esc to cancel\r\n{b}\
                 \x1b[0;7m [status] elapsed 00:{secs} \x1b[0m\r\n\x1b[?9001l"
            );
            TuiSnapshot::from_styled_vt(
                RawStyledSnapshot {
                    address: "t1",
                    cols: 120,
                    rows: 24,
                    live_state: TerminalLiveState::Live { pid: Some(7) },
                    title: None,
                    raw_vt: &raw,
                },
                SnapshotObservation::default(),
            )
        };
        let (ext1, ext2) = (
            safety_vt("⠋", "01", false, false),
            safety_vt("⠹", "09", false, false),
        );
        assert!(
            ext1.choices().is_empty()
                && ext1.dialog_guard().is_none()
                && ext2.dialog_guard().is_none()
        );
        assert_eq!(
            selected_choice_label(None, &ext1, &ext1.plain_text(), &[]),
            None
        );
        assert_eq!(
            selected_choice_label(None, &ext2, &ext2.plain_text(), &[]),
            None
        );

        let hl = safety_vt("⠹", "09", false, true);
        assert_eq!(
            selected_choice_label(None, &hl, &hl.plain_text(), &[]),
            Some("Yes, I trust this folder".into())
        );

        let (b1, b2) = (
            safety_vt("⠋", "01", true, false),
            safety_vt("⠹", "09", true, false),
        );
        assert!(b1.dialog_guard().is_some() && b1.dialog_guard() == b2.dialog_guard());
    }
}
