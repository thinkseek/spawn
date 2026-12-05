//! A coordinator view's bytes ([`render`]): a header, then each section
//! within its own byte budget, then the counts of what was left out. The
//! budgets and the frame sum to less than [`WAKE_CAP`] (checked at compile
//! time), and every line is cut to [`LINE`] bytes, so no input, however
//! large, renders past the cap. Within a section, items are ordered by a
//! key of their own (tasks that need the supervisor first, then by id), so
//! the bytes depend only on the inputs.

use std::fmt::Write as _;

use spawn_core::coord::{Outcome, WAKE_CAP};

use super::{DECISIONS, MISSIONS, OWNER_NOTES, ViewDecision, ViewInputs, ViewMission, ViewTask};

/// Most bytes of one line.
const LINE: usize = 320;

/// The sections' budgets, each heading included.
const TASKS: usize = 5200;
const GRAPH: usize = 800;
const REVIEWS: usize = 800;
const ESCALATIONS: usize = 500;
const DECISION_BYTES: usize = 2500;
const MISSION_BYTES: usize = 1000;
/// The `Already told the owner` section: the last [`OWNER_NOTES`] lines
/// the supervisor already told the owner, each cut to [`LINE`].
const OWNER_NOTE_BYTES: usize = 800;

/// What the header and the line of left-out counts may take.
const FRAME: usize = 600;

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

/// Room kept for a section's heading: its title and two counts.
const HEADING: usize = 64;

/// `text` on one line, cut to at most `room` bytes on a character
/// boundary (an ellipsis marking a cut).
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

/// A section: `title`, then as many of `lines` as fit in `budget` bytes
/// (each cut to [`LINE`]), and how many were left out.
fn section(title: &str, budget: usize, lines: &[String]) -> (String, usize) {
    let mut body = String::new();
    let mut used = HEADING;
    let mut shown = 0;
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

/// How much a task needs the supervisor, most first: a replan, another
/// drift, a blocked or failed handoff, a report waiting, then the rest.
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

/// A handoff's outcome in a word.
fn outcome_word(outcome: &Outcome) -> &'static str {
    match outcome {
        Outcome::Done {} => "done",
        Outcome::Blocked { .. } => "blocked",
        Outcome::Failed { .. } => "failed",
    }
}

/// One open task's line.
fn task_line(task: &ViewTask) -> String {
    let mut line = format!(
        "#{} m{} {} r{} {}",
        task.id, task.mission, task.state, task.revisions, task.session_id
    );
    match &task.contract {
        Some(contract) => {
            let _ = write!(
                line,
                " | contract r{} {}",
                contract.revision, contract.digest
            );
        }
        None => line.push_str(" | brief only"),
    }
    if !task.leases.is_empty() {
        let exclusive = task
            .leases
            .iter()
            .filter(|lease| lease.mode == "exclusive")
            .count();
        let first = &task.leases[0];
        let _ = write!(
            line,
            " | leases {} ({exclusive} excl; {} {})",
            task.leases.len(),
            first.kind,
            cut(&first.path, 60)
        );
    }
    if let Some(handoff) = &task.handoff {
        let _ = write!(
            line,
            " | handoff {} {}",
            outcome_word(&handoff.outcome),
            handoff.digest
        );
    }
    if let Some(drift) = task.pending_drift() {
        let _ = write!(line, " | drift {drift}");
    }
    line
}

/// The task graph's edges among open tasks: lineage, then dependencies, plus a
/// summary of the live DAG wave schedule and critical path when available.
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
        |handoff| {
            format!(
                "handoff {} {}",
                outcome_word(&handoff.outcome),
                handoff.digest
            )
        },
    );
    format!(
        "#{} revision {} (m{}): {body}",
        task.id, task.revisions, task.mission
    )
}

fn decision_line(decision: &ViewDecision) -> String {
    let about = decision.about_id.map_or_else(
        || decision.about.clone(),
        |id| format!("{}:{id}", decision.about),
    );
    format!("{} {about}: «{}»", decision.digest, cut(&decision.text, 60))
}

fn mission_line(mission: &ViewMission) -> String {
    format!(
        "#{} {}: «{}»",
        mission.id,
        mission.state,
        cut(&mission.text, 90)
    )
}

/// The view of `inputs`, at most [`WAKE_CAP`] bytes.
pub(crate) fn render(inputs: &ViewInputs) -> String {
    let mut tasks: Vec<&ViewTask> = inputs.tasks.iter().collect();
    tasks.sort_by_key(|task| (urgency(task), task.id));
    let mut by_id = tasks.clone();
    by_id.sort_by_key(|task| task.id);
    let mut decisions: Vec<&ViewDecision> = inputs.decisions.iter().collect();
    decisions.sort_by_key(|decision| std::cmp::Reverse(decision.event));
    let mut missions: Vec<&ViewMission> = inputs.missions.iter().collect();
    missions.sort_by_key(|mission| std::cmp::Reverse(mission.id));
    let mut escalations = inputs.escalations.clone();
    escalations.sort();
    escalations.dedup();

    // The owner notes arrive newest-first from the attention extraction;
    // deduplicate in that order (a repeated telling keeps its newest
    // position, never an alphabetical sort) and keep the last N the
    // supervisor told. The render-level dedup also makes any JSON input
    // (a restarted or hand-written fold) obey the same contract.
    let mut owner_note_lines: Vec<String> = Vec::new();
    for note in &inputs.owner_notes {
        if !owner_note_lines.contains(note) {
            owner_note_lines.push(note.clone());
        }
    }
    let owner_notes_deduped = owner_note_lines.len();
    owner_note_lines.truncate(OWNER_NOTES);

    let task_lines: Vec<String> = tasks.iter().map(|task| task_line(task)).collect();
    let edge_lines = edges(&by_id, inputs);
    let review_lines: Vec<String> = by_id
        .iter()
        .filter(|task| task.state == "reported")
        .map(|task| review_line(task))
        .collect();
    let decision_lines: Vec<String> = decisions
        .iter()
        .take(DECISIONS)
        .map(|d| decision_line(d))
        .collect();
    let mission_lines: Vec<String> = missions
        .iter()
        .take(MISSIONS)
        .map(|m| mission_line(m))
        .collect();

    let (task_text, tasks_left) = section("Open tasks", TASKS, &task_lines);
    let (edge_text, edges_left) = section("Task graph", GRAPH, &edge_lines);
    let (review_text, reviews_left) = section("Reviews waiting", REVIEWS, &review_lines);
    let (escalation_text, escalations_left) =
        section("Escalations not acknowledged", ESCALATIONS, &escalations);
    let (decision_text, decisions_left) =
        section("Decisions in force", DECISION_BYTES, &decision_lines);
    let (mission_text, missions_left) = section("Missions", MISSION_BYTES, &mission_lines);
    let (owner_note_text, owner_notes_section_left) = section(
        "Already told the owner",
        OWNER_NOTE_BYTES,
        &owner_note_lines,
    );
    let decisions_left = decisions_left + decisions.len().saturating_sub(DECISIONS);
    let missions_left = missions_left + missions.len().saturating_sub(MISSIONS);
    // Left out: among the capped N the byte budget could not show (the
    // oldest of the newest N), plus every deduped note past the N cap.
    let owner_notes_left =
        owner_notes_section_left + owner_notes_deduped.saturating_sub(OWNER_NOTES);

    let header = format!(
        "Spawn coordinator view, rebuilt from the log: {} open task(s), {} open mission(s), {} \
         decision(s) in force. `spawn context show <digest>` prints any record a digest names.\n",
        tasks.len(),
        missions.len(),
        decisions.len()
    );
    let footer = format!(
        "Left out: {tasks_left} task(s), {edges_left} edge(s), {reviews_left} review(s), \
         {escalations_left} escalation(s), {decisions_left} decision(s), {missions_left} \
         mission(s), {owner_notes_left} owner note(s). `spawn mission list` and `spawn fleet` \
         show the rest.\n"
    );
    let mut out = cut(&header, FRAME / 2 - 1);
    out.push('\n');
    for part in [
        task_text,
        edge_text,
        review_text,
        escalation_text,
        decision_text,
        mission_text,
        owner_note_text,
    ] {
        out.push_str(&part);
    }
    out.push_str(&cut(&footer, FRAME / 2 - 1));
    out.push('\n');
    out
}
