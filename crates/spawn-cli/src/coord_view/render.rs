//! Bounded, deterministic coordinator view renderer (<= [`WAKE_CAP`] bytes).

use std::fmt::Write as _;

use spawn_core::coord::{Outcome, WAKE_CAP};

use super::{DECISIONS, MISSIONS, OWNER_NOTES, ViewDecision, ViewInputs, ViewMission, ViewTask};

const LINE: usize = 320;
const TASKS: usize = 5200;
const GRAPH: usize = 800;
const REVIEWS: usize = 800;
const ESCALATIONS: usize = 500;
const DECISION_BYTES: usize = 2500;
const MISSION_BYTES: usize = 1000;
const OWNER_NOTE_BYTES: usize = 800;
const FRAME: usize = 600;
const HEADING: usize = 64;

const _: () = assert!(
    TASKS
        + GRAPH
        + REVIEWS
        + ESCALATIONS
        + DECISION_BYTES
        + MISSION_BYTES
        + OWNER_NOTE_BYTES
        + FRAME
        <= WAKE_CAP,
    "the sections and the frame fit in a wake"
);

fn cut(text: &str, room: usize) -> String {
    let flat = crate::text_util::one_line(text, usize::MAX);
    if flat.len() <= room {
        return flat;
    }
    let mut end = room.saturating_sub('…'.len_utf8());
    while !flat.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &flat[..end])
}

fn section(title: &str, budget: usize, lines: &[String]) -> (String, usize) {
    let (mut body, mut used, mut shown) = (String::new(), HEADING, 0);
    for line in lines {
        let line = cut(line, LINE);
        if used + line.len() + 1 > budget {
            break;
        }
        used += line.len() + 1;
        body.push_str(&line);
        body.push('\n');
        shown += 1;
    }
    let mut out = cut(
        &format!("{title} ({shown} of {}):", lines.len()),
        HEADING - 1,
    );
    out.push('\n');
    out.push_str(&body);
    (out, lines.len() - shown)
}

fn urgency(task: &ViewTask) -> u8 {
    match (
        task.pending_drift(),
        task.handoff.as_ref().map(|h| &h.outcome),
    ) {
        (Some("replan"), _) => 0,
        (Some(_), _) => 1,
        (_, Some(Outcome::Blocked { .. } | Outcome::Failed { .. })) => 2,
        _ if task.state == "reported" => 3,
        _ => 4,
    }
}

fn outcome_word(outcome: &Outcome) -> &'static str {
    match outcome {
        Outcome::Done {} => "done",
        Outcome::Blocked { .. } => "blocked",
        Outcome::Failed { .. } => "failed",
    }
}

fn task_line(task: &ViewTask) -> String {
    let mut line = format!(
        "#{} m{} {} r{} {}",
        task.id, task.mission, task.state, task.revisions, task.session_id
    );
    match &task.contract {
        Some(c) => {
            let _ = write!(line, " | contract r{} {}", c.revision, c.digest);
        }
        None => line.push_str(" | brief only"),
    }
    if let Some(first) = task.leases.first() {
        let excl = task.leases.iter().filter(|l| l.mode == "exclusive").count();
        let _ = write!(
            line,
            " | leases {} ({excl} excl; {} {})",
            task.leases.len(),
            first.kind,
            cut(&first.path, 60)
        );
    }
    if let Some(h) = &task.handoff {
        let _ = write!(line, " | handoff {} {}", outcome_word(&h.outcome), h.digest);
    }
    if let Some(drift) = task.pending_drift() {
        let _ = write!(line, " | drift {drift}");
    }
    line
}

fn edges(tasks: &[&ViewTask], inputs: &ViewInputs) -> Vec<String> {
    let mut lines = Vec::new();
    for task in tasks {
        if let Some(from) = task.predecessor {
            lines.push(format!("#{from} -> #{} (lineage)", task.id));
        }
        for on in task
            .handoff
            .as_ref()
            .map(super::ViewHandoff::dependencies)
            .unwrap_or_default()
        {
            lines.push(format!("#{} waits on #{on} (dependency)", task.id));
        }
    }
    if let Some(dag) = super::dag_summary(inputs)
        && dag.wave_count > 0
    {
        let wave0 = dag
            .waves
            .first()
            .map(|ids| {
                ids.iter()
                    .take(6)
                    .map(|id| format!("#{id}"))
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .unwrap_or_default();
        let mut line = format!(
            "DAG: {} wave(s), max width {}, critical path {}, {} lease conflict(s)",
            dag.wave_count,
            dag.max_wave_width,
            dag.critical_path_len,
            dag.lease_conflicts.len()
        );
        if !wave0.is_empty() {
            let _ = write!(line, " (wave 0: {wave0})");
        }
        lines.push(line);
    }
    lines
}

fn review_line(task: &ViewTask) -> String {
    let body = task.handoff.as_ref().map_or_else(
        || "a prose report".to_string(),
        |h| format!("handoff {} {}", outcome_word(&h.outcome), h.digest),
    );
    format!(
        "#{} revision {} (m{}): {body}",
        task.id, task.revisions, task.mission
    )
}

fn decision_line(d: &ViewDecision) -> String {
    let about = d
        .about_id
        .map_or_else(|| d.about.clone(), |id| format!("{}:{id}", d.about));
    format!("{} {about}: «{}»", d.digest, cut(&d.text, 60))
}

fn mission_line(m: &ViewMission) -> String {
    format!("#{} {}: «{}»", m.id, m.state, cut(&m.text, 90))
}

pub(crate) fn render(inputs: &ViewInputs) -> String {
    let mut tasks: Vec<&ViewTask> = inputs.tasks.iter().collect();
    tasks.sort_by_key(|t| (urgency(t), t.id));
    let mut by_id = tasks.clone();
    by_id.sort_by_key(|t| t.id);
    let mut decisions: Vec<&ViewDecision> = inputs.decisions.iter().collect();
    decisions.sort_by_key(|d| std::cmp::Reverse(d.event));
    let mut missions: Vec<&ViewMission> = inputs.missions.iter().collect();
    missions.sort_by_key(|m| std::cmp::Reverse(m.id));
    let mut escalations = inputs.escalations.clone();
    escalations.sort();
    escalations.dedup();

    let mut owner_notes: Vec<String> = Vec::new();
    for note in &inputs.owner_notes {
        if !owner_notes.contains(note) {
            owner_notes.push(note.clone());
        }
    }
    let owner_deduped = owner_notes.len();
    owner_notes.truncate(OWNER_NOTES);

    let (task_text, tasks_left) = section(
        "Open tasks",
        TASKS,
        &tasks.iter().map(|t| task_line(t)).collect::<Vec<_>>(),
    );
    let (edge_text, edges_left) = section("Task graph", GRAPH, &edges(&by_id, inputs));
    let (review_text, reviews_left) = section(
        "Reviews waiting",
        REVIEWS,
        &by_id
            .iter()
            .filter(|t| t.state == "reported")
            .map(|t| review_line(t))
            .collect::<Vec<_>>(),
    );
    let (esc_text, escs_left) = section("Escalations not acknowledged", ESCALATIONS, &escalations);
    let (dec_text, decs_left) = section(
        "Decisions in force",
        DECISION_BYTES,
        &decisions
            .iter()
            .take(DECISIONS)
            .map(|d| decision_line(d))
            .collect::<Vec<_>>(),
    );
    let (mis_text, mis_left) = section(
        "Missions",
        MISSION_BYTES,
        &missions
            .iter()
            .take(MISSIONS)
            .map(|m| mission_line(m))
            .collect::<Vec<_>>(),
    );
    let (note_text, notes_sec_left) =
        section("Already told the owner", OWNER_NOTE_BYTES, &owner_notes);
    let decs_left = decs_left + decisions.len().saturating_sub(DECISIONS);
    let mis_left = mis_left + missions.len().saturating_sub(MISSIONS);
    let notes_left = notes_sec_left + owner_deduped.saturating_sub(OWNER_NOTES);

    let header = format!(
        "Spawn coordinator view, rebuilt from the log: {} open task(s), {} open mission(s), {} \
         decision(s) in force. `spawn context show <digest>` prints any record a digest names.\n",
        tasks.len(),
        missions.len(),
        decisions.len()
    );
    let footer = format!(
        "Left out: {tasks_left} task(s), {edges_left} edge(s), {reviews_left} review(s), \
         {escs_left} escalation(s), {decs_left} decision(s), {mis_left} \
         mission(s), {notes_left} owner note(s). `spawn mission list` and `spawn fleet` \
         show the rest.\n"
    );
    let mut out = cut(&header, FRAME / 2 - 1);
    out.push('\n');
    for part in [
        task_text,
        edge_text,
        review_text,
        esc_text,
        dec_text,
        mis_text,
        note_text,
    ] {
        out.push_str(&part);
    }
    out.push_str(&cut(&footer, FRAME / 2 - 1));
    out.push('\n');
    out
}
