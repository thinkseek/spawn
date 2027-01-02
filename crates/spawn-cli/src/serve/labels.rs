//! Semantic labels (`mission_name`, `task_title`, `label`) derived on read from existing board records.

use std::collections::{BTreeMap, HashMap};

use serde_json::{Value, json};

use super::answers::items_mut;
use super::set_field;
use crate::supervise::SUPERVISOR_SESSION;

pub(super) const LABEL_MAX: usize = 200;
pub(super) const TITLE_MAX: usize = 120;
const HEAD_WORDS: usize = 4;
const HEAD_CJK_CHARS: usize = 20;
const JOIN: &str = " · ";

#[derive(Debug, Clone)]
struct Mission {
    name: String,
    gated: bool,
    review: bool,
}

#[derive(Debug, Clone)]
struct Task {
    id: i64,
    mission: i64,
    state: String,
    objective: Option<u64>,
    title: String,
}

#[derive(Debug, Clone)]
struct Resident {
    name: String,
}

#[derive(Debug, Clone)]
struct Input {
    principal: String,
    text: String,
}

#[derive(Debug, Clone, Default)]
pub(super) struct Context {
    missions: Vec<Mission>,
    mission_idx: HashMap<i64, usize>,
    tasks: Vec<Task>,
    task_idx: HashMap<i64, usize>,
    tasks_by_session: HashMap<String, Vec<usize>>,
    residents: Vec<Resident>,
    resident_by_session: HashMap<String, usize>,
    inputs: BTreeMap<String, Input>,
}

pub(super) type Titles = BTreeMap<(i64, u64), String>;

impl Context {
    pub(super) fn from_board(board: &Value, titles: &Titles) -> Context {
        let mut context = Context::default();
        for mission in rows(&board["missions"]) {
            let Some(id) = mission["id"].as_i64() else {
                continue;
            };
            let m_idx = context.missions.len();
            context.missions.push(Mission {
                name: mission_name(
                    id,
                    mission["text"].as_str().unwrap_or_default(),
                    &sources(mission),
                ),
                gated: !mission["gate"].is_null(),
                review: mission["accept"] == "review",
            });
            context.mission_idx.entry(id).or_insert(m_idx);
            for task in rows(&mission["tasks"]) {
                let Some(task_id) = task["id"].as_i64() else {
                    continue;
                };
                let objective = task["objective"].as_u64();
                let fallback = objective
                    .and_then(|n| titles.get(&(id, n)))
                    .map(String::as_str);
                let t_idx = context.tasks.len();
                if let Some(sid) = task["session_id"].as_str() {
                    context
                        .tasks_by_session
                        .entry(sid.to_string())
                        .or_default()
                        .push(t_idx);
                }
                context.tasks.push(Task {
                    id: task_id,
                    mission: id,
                    state: task["state"].as_str().unwrap_or("unknown").to_string(),
                    objective,
                    title: task_title(
                        task["brief"].as_str().unwrap_or_default(),
                        objective,
                        fallback,
                    ),
                });
                context.task_idx.entry(task_id).or_insert(t_idx);
            }
        }
        for indices in context.tasks_by_session.values_mut() {
            indices.sort_by_key(|&i| std::cmp::Reverse(context.tasks[i].id));
        }
        for resident in rows(&board["residents"]) {
            if let (Some(name), Some(session)) =
                (resident["name"].as_str(), resident["session_id"].as_str())
            {
                let r_idx = context.residents.len();
                context.residents.push(Resident {
                    name: name.to_string(),
                });
                context
                    .resident_by_session
                    .entry(session.to_string())
                    .or_insert(r_idx);
            }
        }
        for input in rows(&board["inputs"]) {
            if let (Some(session), Some(principal)) =
                (input["session_id"].as_str(), input["principal"].as_str())
            {
                context.inputs.insert(
                    session.to_string(),
                    Input {
                        principal: principal.to_string(),
                        text: input["text"].as_str().unwrap_or_default().to_string(),
                    },
                );
            }
        }
        context
    }

    fn mission(&self, id: i64) -> Option<&Mission> {
        self.mission_idx.get(&id).map(|&i| &self.missions[i])
    }

    fn task_fields(&self, id: i64) -> Option<Value> {
        let task = self.task_by_id(id)?;
        let mission = self.mission(task.mission)?;
        Some(json!({
            "label": task_label(mission, task),
            "task_title": task.title,
            "mission_name": mission.name,
        }))
    }

    pub(super) fn agent_fields(
        &self,
        session_id: &str,
        agent_id: Option<&str>,
        state: Option<&str>,
    ) -> Value {
        if session_id == SUPERVISOR_SESSION {
            return json!({
                "label": self.supervisor_label(state),
                "task_title": null,
                "mission_name": null,
            });
        }
        let mine = self.tasks_of(session_id);
        if let Some(resident) = self
            .resident_by_session
            .get(session_id)
            .map(|&i| &self.residents[i])
        {
            if let Some(task) = mine
                .iter()
                .find(|t| matches!(t.state.as_str(), "assigned" | "delivered" | "revise"))
            {
                return self.with_task(task);
            }
            let idle = format!("resident {}{JOIN}idle", resident.name);
            let cancelled = self
                .inputs
                .get(session_id)
                .and_then(|i| cancelled_task(&i.text));
            let last = mine.first();
            let label = match (cancelled, last) {
                (Some(id), _) => {
                    let what = self
                        .task_by_id(id)
                        .map(|t| format!(" · {}", t.title))
                        .unwrap_or_default();
                    format!("{idle}{JOIN}task {id} cancelled{what}")
                }
                (None, Some(last)) => format!("{idle}{JOIN}last: {}", self.task_phrase(last)),
                (None, None) => idle,
            };
            return json!({
                "label": clip(&label, LABEL_MAX),
                "task_title": last.map(|t| t.title.clone()),
                "mission_name": last.and_then(|t| self.mission(t.mission)).map(|m| m.name.clone()),
            });
        }
        if let Some(task) = mine.first() {
            return self.with_task(task);
        }
        let mut label = humanized(agent_id.unwrap_or(session_id));
        if let Some(state) = state {
            label = format!("{label}{JOIN}{}", state.to_lowercase());
        }
        json!({"label": clip(&label, LABEL_MAX), "task_title": null, "mission_name": null})
    }

    fn tasks_of(&self, session_id: &str) -> Vec<&Task> {
        self.tasks_by_session
            .get(session_id)
            .map(|indices| indices.iter().map(|&i| &self.tasks[i]).collect())
            .unwrap_or_default()
    }

    fn task_by_id(&self, id: i64) -> Option<&Task> {
        self.task_idx.get(&id).map(|&i| &self.tasks[i])
    }

    fn gated(&self, task: &Task) -> bool {
        self.mission(task.mission).is_some_and(|m| m.gated)
    }

    fn task_phrase(&self, task: &Task) -> String {
        let phrase = self
            .mission(task.mission)
            .map_or_else(|| task_words(task), |m| task_label(m, task));
        self.with_state(task, phrase)
    }

    fn with_state(&self, task: &Task, phrase: String) -> String {
        match state_phrase(&task.state, self.gated(task)) {
            "working" => phrase,
            state => format!("{phrase}{JOIN}{state}"),
        }
    }

    fn with_task(&self, task: &Task) -> Value {
        json!({
            "label": clip(&self.task_phrase(task), LABEL_MAX),
            "task_title": task.title,
            "mission_name": self.mission(task.mission).map(|m| m.name.clone()),
        })
    }

    fn supervisor_label(&self, state: Option<&str>) -> String {
        let busy = state.is_none_or(|s| s.eq_ignore_ascii_case("WORKING"));
        let doing = self
            .inputs
            .get(SUPERVISOR_SESSION)
            .map(|i| self.input_phrase(i));
        let label = match doing {
            Some(doing) if busy => format!("supervisor{JOIN}{doing}"),
            Some(doing) => format!("supervisor{JOIN}idle{JOIN}last: {doing}"),
            None => self.reviews_waiting().map_or_else(
                || {
                    format!(
                        "supervisor{JOIN}{}",
                        state.map_or_else(|| "idle".to_string(), str::to_lowercase)
                    )
                },
                |reviews| format!("supervisor{JOIN}{reviews}"),
            ),
        };
        clip(&label, LABEL_MAX)
    }

    fn reviews_waiting(&self) -> Option<String> {
        let waiting: Vec<&Task> = self
            .tasks
            .iter()
            .filter(|t| t.state == "reported" && self.mission(t.mission).is_some_and(|m| m.review))
            .collect();
        if waiting.is_empty() {
            return None;
        }
        let mut missions: Vec<i64> = waiting.iter().map(|t| t.mission).collect();
        missions.sort_unstable();
        missions.dedup();
        let names: Vec<String> = missions.iter().map(i64::to_string).collect();
        let noun = if waiting.len() == 1 {
            "report"
        } else {
            "reports"
        };
        let which = if names.len() == 1 {
            "mission"
        } else {
            "missions"
        };
        Some(format!(
            "reviewing {} {noun} ({which} {})",
            waiting.len(),
            names.join(", ")
        ))
    }

    fn input_phrase(&self, input: &Input) -> String {
        match input.principal.as_str() {
            "spawn-dispatch" => self.digest_phrase(&input.text),
            "human" => "answering an owner note".to_string(),
            "spawn-liveness" => "restarted, catching up on the fleet".to_string(),
            other => format!("working on {} input", humanized(other)),
        }
    }

    fn digest_phrase(&self, text: &str) -> String {
        let Some((session, kind)) = first_update(text) else {
            return "reading a dispatcher digest".to_string();
        };
        let reference = match self.tasks_of(&session).first() {
            Some(task) => {
                self.with_state(task, format!("task {}{JOIN}{}", task.id, task_words(task)))
            }
            None if session == "host" || session == "missions" => session.clone(),
            None => humanized(&session),
        };
        let (kind, repeats) = repeated(heading(kind.lines().next().unwrap_or("")));
        let kind = kind.to_lowercase();
        let counted = repeats.map_or_else(|| kind.clone(), |c| format!("{kind} ({c})"));
        let doing = if kind.starts_with("completed") || kind.starts_with("report") {
            let reference = reference.strip_suffix(" · reported").unwrap_or(&reference);
            format!("reviewing the report of {reference}")
        } else if kind.starts_with("idle") {
            format!("next step for {reference}")
        } else if kind.starts_with("human message") {
            format!("following up a human's message to {reference}")
        } else if kind.starts_with("attention") || kind.starts_with("stalled") {
            format!("checking {reference}{JOIN}{counted}")
        } else {
            format!("handling {reference}: {counted}")
        };
        match updates(text) {
            Some(count) if count > 1 => format!("{doing} (+{} more)", count - 1),
            _ => doing,
        }
    }
}

fn first_update(text: &str) -> Option<(String, String)> {
    let at = text.find("- session_").map(|at| at + 2).or_else(|| {
        ["- host — ", "- missions — "]
            .iter()
            .filter_map(|mark| text.find(mark).map(|at| at + 2))
            .min()
    })?;
    let (session, kind) = text[at..].split_once(" — ")?;
    let session = session.trim();
    (!session.is_empty() && !session.contains(char::is_whitespace))
        .then(|| (session.to_string(), kind.trim().to_string()))
}

fn heading(kind: &str) -> &str {
    let mut depth = 0usize;
    for (at, c) in kind.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ':' if depth == 0 => return kind[..at].trim(),
            _ => {}
        }
    }
    kind.trim()
}

fn repeated(heading: &str) -> (&str, Option<u64>) {
    if let Some(open) = heading.rfind(" (")
        && let Some(inner) = heading[open + 2..].strip_suffix(" of them, the latest)")
        && let Ok(count) = inner.parse()
    {
        return (heading[..open].trim_end(), Some(count));
    }
    (heading, None)
}

fn updates(text: &str) -> Option<usize> {
    text.strip_prefix("Spawn dispatcher: ")?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

fn cancelled_task(text: &str) -> Option<i64> {
    let (id, after) = text.strip_prefix("[Task #")?.split_once(' ')?;
    after
        .starts_with("was cancelled")
        .then(|| id.parse().ok())?
}

fn task_words(task: &Task) -> String {
    if task.title.is_empty() {
        format!("task {}", task.id)
    } else {
        task.title.clone()
    }
}

fn rows(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

fn sources(mission: &Value) -> Vec<String> {
    rows(&mission["sources"])
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect()
}

fn state_phrase(state: &str, gated: bool) -> &str {
    match state {
        "delivered" => "working",
        "revise" => "revising",
        "accepted" if gated => "gating",
        other => other,
    }
}

fn task_label(mission: &Mission, task: &Task) -> String {
    let title = without_place(&task.title, &mission.name);
    let mut parts = vec![
        mission.name.clone(),
        if title.is_empty() {
            format!("task {}", task.id)
        } else {
            title.to_string()
        },
    ];
    if let Some(objective) = task.objective {
        parts.push(format!("objective {objective}"));
    }
    parts.join(JOIN)
}

fn without_place<'a>(title: &'a str, mission: &str) -> &'a str {
    match title.rfind(" in ") {
        Some(at) if at > 0 && mentions(mission, &title[at + 4..]) => &title[..at],
        _ => title,
    }
}

fn whole_clause(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let inside: String = text.chars().take(max).collect();
    let boundary = [", ", "; ", " — "]
        .iter()
        .filter_map(|mark| inside.rfind(mark))
        .max()
        .filter(|at| *at >= inside.len() / 3);
    match boundary {
        Some(at) => inside[..at].trim_end().to_string(),
        None => clip(text, max),
    }
}

pub(super) fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let keep: String = text.chars().take(max.saturating_sub(1)).collect();
    let cut = match keep.rfind(' ') {
        Some(at) if at >= keep.len() / 2 => &keep[..at],
        _ => keep.as_str(),
    };
    format!("{}…", cut.trim_end_matches([' ', ',', ';', ':', '·']))
}

fn humanized(id: &str) -> String {
    let bare = id
        .strip_prefix("agent_")
        .or_else(|| id.strip_prefix("session_"))
        .unwrap_or(id);
    let words: Vec<&str> = bare
        .split(['_', '-'])
        .filter(|w| !w.is_empty() && !is_hex_run(w))
        .collect();
    if words.is_empty() {
        bare.replace('_', " ")
    } else {
        words.join(" ")
    }
}

fn is_hex_run(word: &str) -> bool {
    word.len() >= 8 && word.bytes().all(|b| b.is_ascii_hexdigit())
}

fn project(source: &str) -> Option<String> {
    let base = source.trim_end_matches('/').rsplit('/').next()?;
    let base = base.strip_suffix(".git").unwrap_or(base);
    if base.is_empty() {
        return None;
    }
    Some(
        base.split(['-', '_'])
            .filter(|w| !w.is_empty())
            .map(|w| {
                if w.chars().count() <= 2 {
                    w.to_uppercase()
                } else {
                    capitalized(w)
                }
            })
            .collect::<Vec<_>>()
            .join(" "),
    )
}

pub(super) fn mission_name(id: i64, text: &str, sources: &[String]) -> String {
    let first = unmarked(text.lines().find(|l| !l.trim().is_empty()).unwrap_or(""));
    let head = first.split_once([':', '：']).and_then(|(head, _)| {
        let head = without_parentheses(head);
        let head = head.trim();
        let subject = strip_prefix_ci(head, "Owner work on ").unwrap_or(head);
        let short = if subject.is_ascii() {
            subject.split_whitespace().count() <= HEAD_WORDS
        } else {
            subject.chars().count() <= HEAD_CJK_CHARS
        };
        (!head.is_empty() && short).then(|| head.to_string())
    });
    let project = sources.first().and_then(|s| project(s));
    let Some(head) = head else {
        return project.map_or_else(|| format!("mission {id}"), |p| format!("{p} mission {id}"));
    };
    let name = match strip_prefix_ci(&head, "Owner work on ") {
        Some(subject) => format!("{subject}{JOIN}owner work"),
        None => head,
    };
    match project {
        Some(project) if !mentions(&name, &project) => format!("{project} {name}"),
        _ => name,
    }
}

fn mentions(text: &str, project: &str) -> bool {
    let fold = |s: &str| s.to_lowercase().replace('-', " ");
    fold(text).contains(&fold(project))
}

fn strip_prefix_ci<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    text.get(..prefix.len())?
        .eq_ignore_ascii_case(prefix)
        .then(|| &text[prefix.len()..])
}

pub(super) fn task_title(brief: &str, objective: Option<u64>, fallback: Option<&str>) -> String {
    let lines: Vec<&str> = brief.lines().filter(|l| !l.trim().is_empty()).collect();
    let mut rest = lines.as_slice();
    if let Some(n) = objective {
        let marker = format!("Objective {n}:");
        let carried = rest
            .first()
            .and_then(|l| {
                spawn_core::mission::WorkspaceKind::strip_workspace_tags(l.trim())
                    .trim()
                    .strip_prefix(&marker)
            })
            .map(str::trim);
        if carried.is_some() {
            rest = &rest[1..];
        }
        if let Some(title) = carried
            .filter(|t| !generic(t))
            .or(fallback.filter(|t| !generic(t)))
        {
            return whole_clause(&capitalized(&sentence(&unmarked(title))), TITLE_MAX);
        }
    }
    if let Some(line) = rest
        .iter()
        .take(8)
        .find(|l| strip_prefix_ci(unmarked(l).trim(), "Goal:").is_some())
    {
        let title = cleaned(line);
        if !title.is_empty() {
            return whole_clause(&title, TITLE_MAX);
        }
    }
    for line in rest {
        let title = cleaned(line);
        if !title.is_empty() {
            return whole_clause(&title, TITLE_MAX);
        }
    }
    String::new()
}

fn generic(title: &str) -> bool {
    let title = title.trim();
    title.is_empty()
        || ["Task ", "Objective "].iter().any(|word| {
            title
                .strip_prefix(word)
                .is_some_and(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit()))
        })
}

fn cleaned(line: &str) -> String {
    let mut text = without_parentheses(&unmarked(line)).trim().to_string();
    for prefix in ["Owner work on ", "Owner-protected work on ", "Owner work: "] {
        if let Some(after) = strip_prefix_ci(&text, prefix) {
            let end = [": ", ". "].iter().filter_map(|m| after.find(m)).min();
            text = match end {
                Some(at) => after[at + 2..].trim().to_string(),
                None => after.trim_end_matches(['.', ':']).trim().to_string(),
            };
            break;
        }
    }
    if let Some(after) = strip_prefix_ci(&text, "Goal: ") {
        text = after.trim().to_string();
    }
    if let Some(after) = strip_prefix_ci(&text, "Review only, change nothing.") {
        let after = after.trim();
        if !(after.starts_with("Review") || after.starts_with("Re-review")) {
            return format!("Review only: {}", sentence(after));
        }
        text = after.to_string();
    }
    capitalized(&sentence(&text))
}

fn sentence(text: &str) -> String {
    let mut end = text.len();
    for mark in [". ", ": ", "; ", " — "] {
        let mut from = 0;
        while let Some(at) = text[from..].find(mark).map(|at| at + from) {
            let before = &text[..at];
            if mark == ". " && (before.ends_with("e.g") || before.ends_with("i.e")) {
                from = at + mark.len();
                continue;
            }
            end = end.min(at);
            break;
        }
    }
    let mut out = text[..end].trim();
    loop {
        let trimmed = out
            .trim_end_matches(['.', ',', ':', ';'])
            .trim_end()
            .trim_end_matches(" e.g")
            .trim_end_matches(" i.e")
            .trim_end();
        if trimmed == out {
            break;
        }
        out = trimmed;
    }
    out.to_string()
}

fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

fn without_parentheses(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut depth = 0usize;
    for c in text.chars() {
        match c {
            '(' | '（' => depth += 1,
            ')' | '）' if depth > 0 => depth -= 1,
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    let folded = out.split_whitespace().collect::<Vec<_>>().join(" ");
    let chars: Vec<char> = folded.chars().collect();
    let mut joined = String::with_capacity(folded.len());
    for (at, &c) in chars.iter().enumerate() {
        let ends_word = chars.get(at + 1).is_none_or(|n| n.is_whitespace());
        if matches!(c, '.' | ',' | ':' | ';') && ends_word && joined.ends_with(' ') {
            joined.pop();
        }
        joined.push(c);
    }
    joined
}

fn unmarked(line: &str) -> String {
    let mut text = spawn_core::mission::WorkspaceKind::strip_workspace_tags(line).trim();
    loop {
        let before = text;
        text = text.trim_start_matches('#').trim_start();
        text = text.strip_prefix("> ").unwrap_or(text);
        text = text
            .strip_prefix("- ")
            .or_else(|| text.strip_prefix("* "))
            .unwrap_or(text);
        if let Some((number, rest)) = text.split_once(". ")
            && !number.is_empty()
            && number.bytes().all(|b| b.is_ascii_digit())
        {
            text = rest;
        }
        if text == before {
            break;
        }
    }
    let text = text.replace("**", "").replace("__", "").replace('`', "");
    let mut out = String::with_capacity(text.len());
    let mut rest = text.as_str();
    while let Some(open) = rest.find('[') {
        let Some(close) = rest[open..].find("](").map(|at| at + open) else {
            break;
        };
        let Some(end) = rest[close..].find(')').map(|at| at + close) else {
            break;
        };
        out.push_str(&rest[..open]);
        out.push_str(&rest[open + 1..close]);
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    out
}

fn set(object: &mut Value, fields: &Value) {
    if let (Some(object), Some(fields)) = (object.as_object_mut(), fields.as_object()) {
        for (key, value) in fields {
            object.insert(key.clone(), value.clone());
        }
    }
}

pub(super) fn label_board(board: &mut Value) {
    let context = Context::from_board(board, &Titles::new());
    label_missions(board.get_mut("missions"), &context);
    for resident in items_mut(board, "residents") {
        let fields = resident_fields(&context, resident);
        set(resident, &fields);
    }
}

fn resident_fields(context: &Context, resident: &Value) -> Value {
    let session = resident["session_id"].as_str().unwrap_or_default();
    context.agent_fields(session, resident["agent_id"].as_str(), None)
}

fn label_missions(missions: Option<&mut Value>, context: &Context) {
    for mission in missions.and_then(Value::as_array_mut).into_iter().flatten() {
        let name = mission["id"]
            .as_i64()
            .and_then(|id| context.mission(id))
            .map(|m| m.name.clone());
        set_field(mission, "mission_name", json!(name));
        for task in items_mut(mission, "tasks") {
            if let Some(fields) = task["id"].as_i64().and_then(|id| context.task_fields(id)) {
                set(task, &fields);
            }
        }
    }
}

pub(super) fn label_cost(answer: &mut Value, context: &Context) {
    for row in items_mut(answer, "missions") {
        let name = row["mission"]
            .as_i64()
            .and_then(|id| context.mission(id))
            .map_or(Value::Null, |m| json!(m.name));
        set_field(row, "name", name);
    }
    for row in items_mut(answer, "tasks") {
        let label = row["task"]
            .as_i64()
            .and_then(|id| context.task_fields(id))
            .map_or(Value::Null, |f| f["label"].clone());
        set_field(row, "label", label);
    }
}

pub(super) fn label_rsi(missions: &mut [Value]) {
    let (mut titles, mut residents) = (Titles::new(), Vec::new());
    for mission in missions.iter() {
        let Some(id) = mission["id"].as_i64() else {
            continue;
        };
        for obj in rows(&mission["objectives"]) {
            if let (Some(n), Some(title)) = (obj["id"].as_u64(), obj["title"].as_str()) {
                titles.insert((id, n), title.to_string());
            }
        }
        if mission["resident"].is_object() {
            residents.push(mission["resident"].clone());
        }
    }
    let board = json!({"missions": missions, "residents": residents});
    let context = Context::from_board(&board, &titles);
    let mut list = Value::Array(missions.to_vec());
    label_missions(Some(&mut list), &context);
    if let Value::Array(labelled) = list {
        for (mission, mut done) in missions.iter_mut().zip(labelled) {
            if done["resident"].is_object() {
                let fields = resident_fields(&context, &done["resident"]);
                set(&mut done["resident"], &fields);
            }
            *mission = done;
        }
    }
}

pub(super) fn label_fleet(agents: &mut Value, context: &Context) {
    for agent in agents.as_array_mut().into_iter().flatten() {
        let session = agent["session_id"].as_str().unwrap_or_default().to_string();
        let fields = context.agent_fields(
            &session,
            agent["agent_id"].as_str(),
            agent["state"].as_str(),
        );
        set(agent, &fields);
    }
}

pub(super) fn label_attention(answer: &mut Value, context: &Context) {
    for list in ["pending", "told", "on_own_jobs"] {
        for item in items_mut(answer, list) {
            let session = item["session_id"].as_str().unwrap_or_default().to_string();
            let fields = match (session.as_str(), item["agent_id"].as_str()) {
                ("host" | "missions", None) => {
                    json!({"label": session, "task_title": null, "mission_name": null})
                }
                (_, agent) => context.agent_fields(&session, agent, None),
            };
            set(item, &fields);
        }
    }
    if answer["supervisor"].is_object() {
        let state = answer
            .pointer("/supervisor/judgement/state")
            .and_then(Value::as_str)
            .map(str::to_string);
        let fields = context.agent_fields(SUPERVISOR_SESSION, None, state.as_deref());
        set(&mut answer["supervisor"], &fields);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_mission_brief_clip_and_board_enrichment_matrix() {
        let spawn = vec!["/home/u/.local/share/spawn-rsi/missions/spawn.git".to_string()];
        assert_eq!(
            mission_name(7, "Owner work on Spawn: changes the owner reviews.", &spawn),
            "Spawn · owner work"
        );
        assert!(!mission_name(3, "核心目标：清理测试矩阵（首轮）", &spawn).is_empty());

        let t = task_title("Setup workspace.\nGoal: speed up gate by 2x.", None, None);
        assert!(!t.is_empty());
        assert_eq!(
            task_title("ignored", Some(1), Some("Backlog title")),
            "Backlog title"
        );
        assert!(clip("one two three four five", 10).chars().count() <= 13);

        let mut board = serde_json::json!({
            "missions": [{"id": 7, "text": "Owner work on Spawn: x", "sources": spawn, "tasks": [{"id": 1, "brief": "Fix bug"}]}]
        });
        label_board(&mut board);
        assert!(board["missions"][0]["mission_name"].as_str().is_some());
    }
}
