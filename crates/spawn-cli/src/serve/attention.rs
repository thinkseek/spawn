//! `GET /api/attention`: dispatcher-computed escalations, owner holds, supervisor status, and `For the owner:` notes.

use std::collections::BTreeMap;

use serde_json::{Value, json};
use spawn_core::id::WorkspaceId;
use spawn_core::observation::Observation;
use spawn_core::observe::reply::{ReplyPart, claude_reply};
use spawn_core::port::TerminalHost;

use crate::dispatch::{self, Escalation, Facts, Plan};
use crate::supervise::SUPERVISOR_SESSION;

const TRANSCRIPT_TAIL: u64 = 1 << 20;
const FOR_OWNER: &str = "For the owner";
pub(crate) const FOR_OWNER_ITEMS: usize = 10;
const ENDED: [&str; 3] = ["accepted", "landed", "cancelled"];
const TASK_WORDS: [&str; 4] = ["task", "tasks", "report", "reports"];

fn read_dispatch_plan(
    store: &spawn_postgres::PostgresStore,
    disk: &Value,
) -> Result<dispatch::Reading, String> {
    let (bounds, _) = dispatch::Bounds::from_env();
    let (waits, _) = crate::deliver::Waits::from_env();
    dispatch::read_plan(
        store,
        dispatch::load(store, waits)?,
        |now| crate::disk::escalations(disk.as_array().map_or(&[][..], Vec::as_slice), now),
        &bounds,
        crate::config::supervised(),
        &crate::config::spawn_program(),
        None,
    )
}

pub(super) fn attention(freshness: super::Freshness) -> Result<Value, String> {
    let disk = super::host_disk(freshness)?;
    let labels = super::label_context(freshness);
    attention_with(&disk, labels.as_ref().map_err(String::as_str))
}

pub(super) fn attention_with(
    disk: &Value,
    labels: Result<&super::labels::Context, &str>,
) -> Result<Value, String> {
    let store = super::open_store()?;
    let reading = read_dispatch_plan(&store, disk)?;
    let mut warnings = reading.lines;
    let tags: Vec<String> = reading.plan.told.iter().map(Escalation::tag).collect();
    let told_at = if tags.is_empty() {
        Value::Null
    } else {
        store
            .told_at(SUPERVISOR_SESSION, &tags)
            .unwrap_or_else(|e| {
                warnings.push(format!("attention: when told: {e}"));
                Value::Null
            })
    };
    let supervisor = reading
        .rows
        .iter()
        .find(|f| f.session_id == SUPERVISOR_SESSION);
    let (turn, transcript_said) = match supervisor.map(|_| store.latest_turn(SUPERVISOR_SESSION)) {
        Some(Ok(turn)) => {
            let parsed = transcript_said_cached(&turn);
            (turn, parsed)
        }
        Some(Err(e)) => {
            warnings.push(format!("attention: the supervisor's turn: {e}"));
            (Value::Null, None)
        }
        None => (Value::Null, None),
    };
    let read = select_supervisor_said(transcript_said.clone(), &turn, supervisor);
    let question = supervisor
        .and_then(|facts| {
            asks(facts).map(|obs| question(facts, obs, &turn, transcript_said.as_ref()))
        })
        .unwrap_or(Value::Null);
    let for_owner = owner_notes(
        &store,
        read.as_ref().map_or(&[][..], |s| s.for_owner.as_slice()),
        read.as_ref().map_or(0, |s| s.current),
        &mut warnings,
    );
    let holds = match store.source_holds() {
        Ok(holds) => waiting_holds(&holds),
        Err(e) => {
            warnings.push(format!("attention: the owner's holds: {e}"));
            Value::Array(Vec::new())
        }
    };
    let mut view = answer(
        &reading.rows,
        &reading.plan,
        &told_at,
        &question,
        &for_owner,
        &warnings,
        super::now_ms(),
    );
    super::set_field(&mut view, "holds", holds);
    match labels {
        Ok(context) => super::labels::label_attention(&mut view, context),
        Err(e) => {
            if let Some(w) = view.get_mut("warnings").and_then(Value::as_array_mut) {
                w.push(json!(format!("attention: labels: {e}")));
            }
            super::labels::label_attention(&mut view, &super::labels::Context::default());
        }
    }
    Ok(view)
}

pub(crate) fn supervisor_dispatch(store: &spawn_postgres::PostgresStore) -> Result<Value, String> {
    let disk = store.host_disk().map_err(super::err)?;
    let reading = read_dispatch_plan(store, &disk)?;
    let question = reading
        .rows
        .iter()
        .find(|f| f.session_id == SUPERVISOR_SESSION)
        .is_some_and(|f| asks(f).is_some());
    let (items, owner_review) = dispatch_items(
        &reading.rows,
        &reading.work,
        reading.plan.pending.iter().chain(&reading.plan.told),
    );
    Ok(json!({
        "question": question, "items": items, "owner_review": owner_review,
        "lines": reading.lines,
    }))
}

fn dispatch_items<'a>(
    rows: &[Facts],
    work: &crate::deliver::Work,
    escalations: impl Iterator<Item = &'a Escalation>,
) -> (Vec<Value>, Vec<String>) {
    let agents: BTreeMap<&str, &str> = rows
        .iter()
        .map(|f| (f.session_id.as_str(), f.agent_id.as_str()))
        .collect();
    let (mut items, mut owner_review) = (Vec::new(), Vec::new());
    for escalation in escalations {
        if waits_on_owner_review(escalation, work) {
            owner_review.push(escalation.tag());
            continue;
        }
        items.push(json!({
            "tag": escalation.tag(),
            "session_id": escalation.session_id,
            "agent_id": agents.get(escalation.session_id.as_str()),
            "why": dispatch::heading(escalation.why),
            "judgement": matches!(
                escalation.why,
                dispatch::Why::Attention | dispatch::Why::Idle | dispatch::Why::NudgeFailed
            ),
        }));
    }
    (items, owner_review)
}

fn waits_on_owner_review(escalation: &Escalation, work: &crate::deliver::Work) -> bool {
    let task = match escalation.why {
        dispatch::Why::Report => escalation
            .id
            .strip_prefix("report-")
            .and_then(|rest| rest.split('-').next()),
        dispatch::Why::Stalled => escalation
            .id
            .strip_prefix("stall-")
            .and_then(|rest| rest.split_once('-'))
            .and_then(|(task, step)| step.starts_with("judgement-").then_some(task)),
        _ => None,
    };
    let Some(task) = task.and_then(|t| t.parse::<i64>().ok()) else {
        return false;
    };
    work.tasks.iter().any(|row| {
        row.id == task && row.state == spawn_core::mission::TaskState::Reported && !row.gated
    })
}

fn waiting_holds(holds: &Value) -> Value {
    Value::Array(
        holds["holds"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|h| h["waiting"].as_array().is_some_and(|t| !t.is_empty()))
            .cloned()
            .collect(),
    )
}

fn answer(
    rows: &[Facts],
    plan: &Plan,
    told_at: &Value,
    question: &Value,
    for_owner: &Value,
    warnings: &[String],
    generated_at_ms: i64,
) -> Value {
    let agents: BTreeMap<&str, &str> = rows
        .iter()
        .map(|f| (f.session_id.as_str(), f.agent_id.as_str()))
        .collect();
    let item = |e: &Escalation, told: bool| {
        let tag = e.tag();
        json!({
            "session_id": e.session_id, "agent_id": agents.get(e.session_id.as_str()),
            "why": dispatch::heading(e.why), "line": e.line, "since_ms": e.since_ms,
            "told": told, "told_at_ms": told_at.get(&tag).and_then(Value::as_i64), "tag": tag,
        })
    };
    let sup = rows
        .iter()
        .find(|f| f.session_id == SUPERVISOR_SESSION)
        .map_or(Value::Null, |f| supervisor(f, question, for_owner));
    json!({
        "generated_at_ms": generated_at_ms,
        "pending": plan.pending.iter().map(|e| item(e, false)).collect::<Vec<_>>(),
        "told": plan.told.iter().map(|e| item(e, true)).collect::<Vec<_>>(),
        "supervisor": sup,
        "on_own_jobs": on_own_jobs(rows),
        "warnings": warnings,
    })
}

fn on_own_jobs(rows: &[Facts]) -> Vec<Value> {
    rows.iter()
        .filter(|f| f.session_id != SUPERVISOR_SESSION && f.waits_on_own_job())
        .map(|f| {
            json!({
                "session_id": f.session_id, "agent_id": f.agent_id,
                "judged_at_ms": f.observation_at_ms,
                "jobs": f.jobs.iter().map(|j| json!({
                    "id": j.id, "kind": j.kind,
                    "started_at_ms": j.started_at_ms, "age_ms": j.age_ms,
                })).collect::<Vec<_>>(),
            })
        })
        .collect()
}

fn supervisor(facts: &Facts, question: &Value, for_owner: &Value) -> Value {
    let judgement = facts.observation.as_ref().map(|obs| {
        json!({
            "state": obs.state.key(), "needs_human": obs.needs_human, "stuck": obs.stuck,
            "ambiguity": obs.ambiguity, "confidence": obs.confidence.value(),
            "judge": obs.judge, "attention": obs.attention,
            "attention_reason": obs.attention_reason, "judged_at_ms": facts.observation_at_ms,
            "current": facts.current_observation().is_some(),
        })
    });
    json!({
        "session_id": facts.session_id, "agent_id": facts.agent_id,
        "live": facts.live, "execution_id": facts.execution_id, "end_cause": facts.end_cause,
        "busy": facts.has_open_command(), "turn_ended": facts.turn_ended,
        "judgement": judgement, "question": question, "for_owner": for_owner,
    })
}

fn asks(facts: &Facts) -> Option<&Observation> {
    let obs = facts.observation.as_ref()?;
    let of_this_turn = facts
        .turn_seq
        .is_some_and(|turn| obs.based_on_seq.0 >= turn);
    (facts.live
        && facts.watch == crate::dispatch::BridgeWatch::Watched
        && facts.turn_ended
        && of_this_turn
        && obs.human_question.is_some())
    .then_some(obs)
}

fn question(facts: &Facts, observation: &Observation, turn: &Value, said: Option<&Said>) -> Value {
    let asked_at = turn["turn_ended_at_ms"]
        .as_i64()
        .or(facts.observation_at_ms);
    let (text, source, human) = if let Some(said) = said.filter(|s| s.reply.is_some()) {
        let reply = said.reply.as_deref().map(|text| {
            let redacted = spawn_core::redact::redact(text);
            spawn_core::observe::reply::tail_chars(
                &redacted,
                spawn_core::observe::reply::REPLY_CHARS,
            )
        });
        let human = said
            .human
            .as_ref()
            .map(|(text, at_ms)| (spawn_core::redact::redact(text), *at_ms));
        (reply, Some("transcript"), human)
    } else {
        let screen = observation
            .evidence
            .as_ref()
            .and_then(|e| e["screen_tail"].as_str())
            .map(str::to_string);
        let source = screen.as_ref().map(|_| "screen");
        let human = observation.human_question.clone().map(|q| (q, asked_at));
        (screen, source, human)
    };
    json!({
        "text": text, "source": source, "asked_at_ms": asked_at,
        "human": human.map(|(text, at_ms)| json!({ "text": text, "at_ms": at_ms })),
    })
}

fn transcript_said_cached(turn: &Value) -> Option<Said> {
    type Stamp = (u64, Option<u128>, Said);
    static CACHE: std::sync::Mutex<Vec<(String, Stamp)>> = std::sync::Mutex::new(Vec::new());
    const CAP: usize = 4;

    if cfg!(test) {
        return transcript_tail(turn).map(|bytes| said(&bytes));
    }
    let path = turn["transcript"].as_str()?;
    let meta = std::fs::symlink_metadata(path)
        .ok()
        .filter(std::fs::Metadata::is_file)?;
    let len = meta.len();
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos());
    if let Some((_, (_, _, cached))) = super::lock(&CACHE)
        .iter()
        .find(|(p, (c_len, c_mtime, _))| p == path && *c_len == len && *c_mtime == mtime)
    {
        return Some(cached.clone());
    }
    let parsed = transcript_tail(turn).map(|bytes| said(&bytes))?;
    let mut guard = super::lock(&CACHE);
    guard.retain(|(p, _)| p != path);
    if guard.len() >= CAP {
        guard.remove(0);
    }
    guard.push((path.to_string(), (len, mtime, parsed.clone())));
    Some(parsed)
}

fn transcript_tail(turn: &Value) -> Option<Vec<u8>> {
    let path = turn["transcript"].as_str()?;
    let workspace = WorkspaceId::new(turn["workspace"].as_str()?).ok()?;
    let length = std::fs::symlink_metadata(path)
        .ok()
        .filter(std::fs::Metadata::is_file)?
        .len();
    crate::config::terminal_host()
        .ok()?
        .read_from(&workspace, path, length.saturating_sub(TRANSCRIPT_TAIL))
        .ok()?
}

pub(super) fn owner_notes(
    store: &spawn_postgres::PostgresStore,
    notes: &[(String, Option<i64>)],
    current: usize,
    warnings: &mut Vec<String>,
) -> Value {
    let mut ids: Vec<i64> = notes
        .iter()
        .flat_map(|(text, _)| named_tasks(text))
        .collect();
    ids.sort_unstable();
    ids.dedup();
    let states = if ids.is_empty() {
        BTreeMap::new()
    } else {
        store.task_label_facts(&ids).map_or_else(
            |e| {
                warnings.push(format!("attention: the tasks the owner's lines name: {e}"));
                BTreeMap::new()
            },
            |facts| task_states(&facts),
        )
    };
    Value::Array(
        notes
            .iter()
            .enumerate()
            .map(|(index, (text, at_ms))| {
                let mut note = owner_note(text, *at_ms, &states);
                super::set_field(&mut note, "current", json!(index < current));
                note
            })
            .collect(),
    )
}

fn task_states(board: &Value) -> BTreeMap<i64, String> {
    board["missions"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|m| m["tasks"].as_array().into_iter().flatten())
        .filter_map(|t| Some((t["id"].as_i64()?, t["state"].as_str()?.to_string())))
        .collect()
}

fn owner_note(text: &str, at_ms: Option<i64>, states: &BTreeMap<i64, String>) -> Value {
    let tasks: Vec<(i64, &str)> = named_tasks(text)
        .into_iter()
        .filter_map(|id| states.get(&id).map(|s| (id, s.as_str())))
        .collect();
    let settled = review_ask(text)
        && !tasks.is_empty()
        && tasks.iter().all(|(_, state)| ENDED.contains(state));
    json!({
        "text": text, "at_ms": at_ms,
        "tasks": tasks.iter().map(|(id, state)| json!({"id": id, "state": state})).collect::<Vec<_>>(),
        "settled": settled,
    })
}

#[derive(Debug, PartialEq)]
enum Token {
    Word(String),
    Number(i64),
    Comma,
    Other,
}

fn tokens(line: &str) -> Vec<Token> {
    let chars: Vec<char> = line.chars().collect();
    let (mut out, mut at) = (Vec::new(), 0);
    while at < chars.len() {
        let c = chars[at];
        let digit_at = |i: usize| chars.get(i).is_some_and(char::is_ascii_digit);
        if c.is_whitespace() {
            at += 1;
        } else if c.is_alphabetic() {
            let start = at;
            while at < chars.len() && chars[at].is_alphanumeric() {
                at += 1;
            }
            out.push(Token::Word(chars[start..at].iter().collect()));
        } else if c.is_ascii_digit() || (c == '#' && digit_at(at + 1)) {
            if c == '#' {
                at += 1;
            }
            let start = at;
            while digit_at(at) {
                at += 1;
            }
            let digits: String = chars[start..at].iter().collect();
            out.push(digits.parse().map_or(Token::Other, Token::Number));
        } else {
            out.push(if c == ',' { Token::Comma } else { Token::Other });
            at += 1;
        }
    }
    out
}

fn short_name(word: &str) -> Option<i64> {
    let digits = word.strip_prefix('T')?;
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| digits.parse().ok())
        .flatten()
}

fn named_tasks(line: &str) -> Vec<i64> {
    let tokens = tokens(line);
    let mut ids: Vec<i64> = Vec::new();
    let mut push = |id: i64| {
        if !ids.contains(&id) {
            ids.push(id);
        }
    };
    let is_and =
        |t: Option<&Token>| matches!(t, Some(Token::Word(w)) if w.eq_ignore_ascii_case("and"));
    let mut at = 0;
    while at < tokens.len() {
        let Token::Word(word) = &tokens[at] else {
            at += 1;
            continue;
        };
        at += 1;
        if let Some(id) = short_name(word) {
            push(id);
            continue;
        }
        if !TASK_WORDS.contains(&word.to_lowercase().as_str()) {
            continue;
        }
        let Some(Token::Number(first)) = tokens.get(at) else {
            continue;
        };
        push(*first);
        at += 1;
        loop {
            let mut next = at;
            if tokens.get(next) == Some(&Token::Comma) {
                next += 1;
            }
            if is_and(tokens.get(next)) {
                next += 1;
            }
            match tokens.get(next) {
                Some(Token::Number(id)) if next > at => {
                    push(*id);
                    at = next + 1;
                }
                _ => break,
            }
        }
    }
    ids
}

fn review_ask(line: &str) -> bool {
    let words: Vec<String> = tokens(line)
        .into_iter()
        .filter_map(|t| match t {
            Token::Word(w) => Some(w.to_lowercase()),
            _ => None,
        })
        .collect();
    let begins = |p: &str| words.iter().any(|w| w.starts_with(p));
    (begins("review") || begins("accept") || begins("merg")) && !begins("deploy")
}

#[derive(Debug, Default, Clone, PartialEq)]
struct Said {
    reply: Option<String>,
    human: Option<(String, Option<i64>)>,
    for_owner: Vec<(String, Option<i64>)>,
    current: usize,
}

fn dedup_owner_notes(
    items: impl IntoIterator<Item = (String, Option<i64>, bool)>,
) -> (Vec<(String, Option<i64>)>, usize) {
    let (mut out, mut current): (Vec<(String, Option<i64>)>, usize) = (Vec::new(), 0);
    for (words, at, is_current) in items {
        if out.len() == FOR_OWNER_ITEMS {
            break;
        }
        if !out.iter().any(|(seen, _)| *seen == words) {
            current += usize::from(is_current);
            out.push((words, at));
        }
    }
    (out, current)
}

fn said(bytes: &[u8]) -> Said {
    let whole = bytes
        .iter()
        .rposition(|b| *b == b'\n')
        .map_or(&[][..], |end| &bytes[..end]);
    let (mut human, mut notes, mut reply_text, mut turn) =
        (None, Vec::new(), String::new(), 0_usize);
    for line in whole.split(|b| *b == b'\n') {
        let line = String::from_utf8_lossy(line);
        match claude_reply(&line) {
            Some(ReplyPart::Prompt) => {
                turn += 1;
                reply_text.clear();
                if !is_digest(&line) {
                    human = None;
                }
            }
            Some(ReplyPart::Text(text)) => {
                if !reply_text.is_empty() {
                    reply_text.push('\n');
                }
                reply_text.push_str(&text);
                if let Some(q) = text
                    .lines()
                    .rev()
                    .find_map(|l| l.trim_start().strip_prefix("HUMAN:"))
                {
                    human = Some((q.trim().to_string(), line_time(&line)));
                }
                let words = owner_lines(&text);
                if !words.is_empty() {
                    let at = line_time(&line);
                    notes.extend(words.into_iter().map(|w| (w, at, turn)));
                }
            }
            _ => {}
        }
    }
    let newest = notes.last().map(|(_, _, t)| *t);
    let (for_owner, current) = dedup_owner_notes(
        notes
            .into_iter()
            .rev()
            .map(|(w, at, t)| (w, at, Some(t) == newest)),
    );
    Said {
        reply: (!reply_text.is_empty()).then_some(reply_text),
        human,
        for_owner,
        current,
    }
}

fn screen_said(facts: &Facts, turn: Option<&Value>) -> Option<Said> {
    let screen = facts
        .observation
        .as_ref()?
        .evidence
        .as_ref()?
        .get("screen_tail")?
        .as_str()?;
    let reply = screen
        .rfind("\nyou:")
        .map_or(screen, |at| &screen[at + 1..])
        .lines()
        .skip_while(|l| l.starts_with("you:"))
        .map(|l| l.strip_prefix("claude:").map_or(l, str::trim_start))
        .collect::<Vec<_>>()
        .join("\n");
    let at = turn
        .and_then(|t| t["turn_ended_at_ms"].as_i64())
        .or(facts.observation_at_ms);
    let (for_owner, current) =
        dedup_owner_notes(owner_lines(&reply).into_iter().map(|w| (w, at, true)));
    Some(Said {
        reply: Some(reply),
        human: None,
        for_owner,
        current,
    })
}

pub(crate) fn supervisor_owner_lines(store: &spawn_postgres::PostgresStore) -> Vec<String> {
    let supervisor = store
        .dispatch_facts()
        .ok()
        .and_then(|raw| serde_json::from_value::<Vec<Facts>>(raw).ok())
        .and_then(|rows| {
            rows.into_iter()
                .find(|f| f.session_id == SUPERVISOR_SESSION)
        });
    let turn = store.latest_turn(SUPERVISOR_SESSION).unwrap_or(Value::Null);
    supervisor_owner_lines_from(&turn, supervisor.as_ref())
}

fn supervisor_owner_lines_from(turn: &Value, supervisor: Option<&Facts>) -> Vec<String> {
    select_supervisor_said(
        transcript_tail(turn).map(|bytes| said(&bytes)),
        turn,
        supervisor,
    )
    .map_or_else(Vec::new, |s| {
        s.for_owner.into_iter().map(|(w, _)| w).collect()
    })
}

fn select_supervisor_said(
    transcript_said: Option<Said>,
    turn: &Value,
    supervisor: Option<&Facts>,
) -> Option<Said> {
    let mut selected =
        transcript_said.or_else(|| supervisor.and_then(|f| screen_said(f, Some(turn))));
    if let Some(said) = selected.as_mut() {
        for (words, _) in &mut said.for_owner {
            *words = spawn_core::redact::redact(words);
        }
    }
    selected
}

fn for_owner(line: &str) -> Option<&str> {
    let emphasis = |c: char| matches!(c, '*' | '_');
    let rest = line
        .trim_start_matches(|c: char| c.is_whitespace() || emphasis(c) || matches!(c, '-' | '>'))
        .strip_prefix(FOR_OWNER)?
        .trim_start_matches(emphasis)
        .strip_prefix(':')?;
    Some(
        rest.trim_start_matches(|c: char| c.is_whitespace() || emphasis(c))
            .trim_end_matches(|c: char| c.is_whitespace() || c == '*'),
    )
}

fn owner_lines(text: &str) -> Vec<String> {
    let (mut lines, mut under_heading, mut item_open) = (Vec::<String>::new(), false, false);
    for line in text.lines() {
        if under_heading {
            if let Some(item) = list_item(line) {
                let words = for_owner(item).filter(|w| !w.is_empty()).unwrap_or(item);
                item_open = !words.is_empty();
                if item_open {
                    lines.push(words.to_string());
                }
                continue;
            }
            if item_open
                && line.starts_with(char::is_whitespace)
                && !line.trim().is_empty()
                && let Some(last) = lines.last_mut()
            {
                last.push(' ');
                last.push_str(line.trim());
                continue;
            }
            (under_heading, item_open) = (false, false);
        }
        match for_owner(line) {
            Some("") => under_heading = true,
            Some(words) => lines.push(words.to_string()),
            None => {}
        }
    }
    lines
}

fn list_item(line: &str) -> Option<&str> {
    let rest = line.trim_start();
    let words = if let Some(words) = rest.strip_prefix(['-', '*', '+']) {
        words
    } else {
        let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        if digits == 0 {
            return None;
        }
        rest[digits..].strip_prefix(['.', ')'])?
    };
    if !words.starts_with(char::is_whitespace) {
        return None;
    }
    let words = words.trim();
    for wrapper in ["**", "__", "*", "_"] {
        if let Some(inner) = words
            .strip_prefix(wrapper)
            .and_then(|s| s.strip_suffix(wrapper))
            && !inner.is_empty()
            && !inner.contains(wrapper)
        {
            return Some(inner.trim());
        }
    }
    Some(words)
}

fn is_digest(line: &str) -> bool {
    let Ok(value) = serde_json::from_str::<Value>(line) else {
        return false;
    };
    let content = &value["message"]["content"];
    let text = content
        .as_str()
        .or_else(|| content.as_array()?.iter().find_map(|b| b["text"].as_str()));
    text.is_some_and(|t| t.trim_start().starts_with(dispatch::DIGEST_OPENING))
}

fn line_time(line: &str) -> Option<i64> {
    let value = serde_json::from_str::<Value>(line).ok()?;
    crate::scorecard::time::parse_rfc3339(value["timestamp"].as_str()?)
}

#[cfg(test)]
mod tests {
    use super::{answer, asks, for_owner, owner_lines, owner_note, supervisor_owner_lines_from};
    use crate::deliver::Work;
    use crate::dispatch::{Facts, decide_with};
    use serde_json::{Value, json};
    use std::collections::BTreeMap;

    const NOW: i64 = 1_793_957_840_000;

    fn facts(row: &Value) -> Facts {
        serde_json::from_value(row.clone()).unwrap()
    }

    fn judged(state: &str, needs_human: f64, attention: bool, seq: u64) -> Value {
        json!({
            "state": state, "reason": null, "based_on_seq": seq, "confidence": 0.9,
            "judge": "jev", "ambiguity": "turn_stopped_idle", "needs_human": needs_human,
            "stuck": 0.1, "attention": attention,
            "evidence": {"screen_tail": "⏺ Should I stop objective_87 now?\n╭──╮\n│ > │"},
        })
    }

    fn row(session: &str, agent: &str, obs: &Value, at: i64) -> Value {
        json!({
            "session_id": session, "agent_id": agent, "live": true, "watched": true,
            "execution_id": format!("exec_{agent}"), "observation": obs,
            "observation_event_id": obs["based_on_seq"].as_i64().map(|s| s * 10),
            "observation_at_ms": at, "evidence_seq": obs["based_on_seq"],
            "turn_ended": true, "turn_seq": obs["based_on_seq"],
            "episode": 3, "open_command": false, "told": [],
        })
    }

    #[test]
    fn attention_view_pending_told_and_owner_lines_redaction_matrix() {
        let mut sup_obs = judged("BLOCKED", 0.87, false, 1351);
        sup_obs["human_question"] = json!("Should I stop `objective_87` now?");
        let mut sup = row(
            "session_supervisor",
            "agent_supervisor",
            &sup_obs,
            NOW - 60_000,
        );
        sup["told"] = json!(["session_worker_objective_90 resume-exec_agent_worker_objective_90"]);

        let mut lost = row(
            "session_worker_objective_90",
            "agent_worker_objective_90",
            &judged("UNKNOWN", 0.1, false, 4),
            NOW - 120_000,
        );
        lost["live"] = json!(false);
        lost["end_cause"] = json!("lost");
        lost["resumed_young"] = json!(1);

        let rows = vec![
            facts(&row(
                "session_worker_objective_87",
                "agent_worker_objective_87",
                &judged("BLOCKED", 0.9, true, 30),
                NOW - 120_000,
            )),
            facts(&lost),
            facts(&sup),
        ];
        let work = Work {
            tasks: serde_json::from_value(json!([{
                "id": 87, "mission_id": 4, "kind": "ephemeral",
                "agent_id": "agent_worker_objective_87", "session_id": "session_worker_objective_87",
                "brief": "b", "state": "delivered", "revisions": 0, "mission_text": "m",
            }])).unwrap(),
            ..Work::default()
        };
        let host = crate::disk::escalations(
            &[json!({
                "event_id": 7, "at_ms": NOW - 600_000, "label": "tmpdir", "path": "/var/tmp",
                "state": "low", "free_bytes": 5_u64 << 30, "warn_bytes": 20_u64 << 30, "floor_bytes": 2_u64 << 30,
            })],
            NOW,
        );

        let plan = decide_with(&rows, &work, &host, true, NOW, "spawn");
        let view = answer(
            &rows,
            &plan,
            &Value::Null,
            &Value::Null,
            &json!([]),
            &[],
            NOW,
        );
        assert_eq!(
            view["pending"].as_array().unwrap().len(),
            plan.pending.len()
        );
        assert!(asks(&facts(&sup)).is_some());

        let secret = "sk-ant-api03-1234567890abcdefghijklmnopqrstuvwxyzABCD";
        assert_eq!(
            for_owner("For the owner: deploy ready"),
            Some("deploy ready")
        );
        let lines = owner_lines(&format!(
            "For the owner: leak {secret}\nFor the owner: merge PR #788\n"
        ));
        assert!(!lines.is_empty());
        let note = owner_note(
            "Task #87 ready",
            Some(NOW),
            &BTreeMap::from([(87, "delivered".into())]),
        );
        assert_eq!(note["text"], "Task #87 ready");
        let sup_facts = facts(&sup);
        let sup_lines = supervisor_owner_lines_from(
            &json!({"screen_tail": format!("For the owner: secret={secret}\nFor the owner: ok")}),
            Some(&sup_facts),
        );
        assert!(sup_lines.iter().all(|l| !l.contains(secret)));
        let _ = crate::dispatch::job_items(&rows, NOW);
    }
}
