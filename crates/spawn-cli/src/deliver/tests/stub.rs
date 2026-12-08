#![cfg(test)]

//! A contracted task's prompt is a stub of at most 2 KiB that names its
//! contract and keeps the credentials and processes lines inline; a task
//! without a contract keeps the prompt it always had. A stub's first line
//! is its binding, the one line a start's contract is read from.

use spawn_core::coord::{Canonical, Sha256, TaskContract, Text};
use spawn_core::mission::TaskState;
use spawn_postgres::HeldContract;

use spawn_core::command::CommandAction;

use super::super::before_send::prepare;
use super::super::mounts::Mount;
use super::super::prompts::{CREDENTIALS_LINE, PROCESSES_LINE, resume_prompt, task_prompt, typed};
use super::super::stub::{
    CONTRACT_FILE, HANDOFF, STUB_CAP, binding, claimed_binding, record_file, stub,
};
use super::{task, work};
use crate::dispatch::Order;

const CONTRACT: &[u8] =
    include_bytes!("../../../../spawn-core/testdata/context-v1/task-contract.ctx");

/// What follows a stub's binding line: its opening, first.
fn after_binding(prompt: &str) -> &str {
    let (line, rest) = prompt
        .split_once("\n\n")
        .expect("a binding line, then the rest");
    assert_eq!(claimed_binding(prompt), Some(line), "{prompt}");
    rest
}

/// The golden contract, rebound to `task` and held as its revision 1, with
/// the session's prior bundle `prior`.
pub(super) fn held(task: i64, prior: Option<Sha256>) -> HeldContract {
    let mut contract = TaskContract::decode(CONTRACT).expect("the golden contract");
    contract.task = task;
    HeldContract {
        revision: contract.revision,
        digest: contract.digest().expect("a digest"),
        contract,
        prior_bundle: prior,
    }
}

#[test]
fn the_stub_is_at_most_2_kib_even_at_the_longest_ids_and_goal() {
    let mut held = held(i64::MAX, Some(Sha256::of(b"another bundle")));
    held.contract.mission = i64::MIN;
    held.contract.context.through_event = i64::MIN;
    held.revision = u32::MAX;
    // 4096 bytes of a three-byte character: the cut lands mid-character.
    held.contract.goal = Text::new("€".repeat(1365)).expect("a goal");
    for role in [
        "",
        "New task.",
        "You are a Spawn worker started for one task. Work only on it.",
    ] {
        let stub = stub(role, i64::MAX, i64::MIN, &held, &[]);
        assert!(stub.len() <= STUB_CAP, "{} bytes: {stub}", stub.len());
        assert!(
            stub.contains("Goal (cut; the contract has it whole): €"),
            "{stub}"
        );
        assert!(stub.contains('…'), "the goal is cut: {stub}");
    }
}

#[test]
fn the_stub_names_the_task_the_contract_its_file_and_keeps_both_lines_inline() {
    let held = held(612, None);
    let stub = stub("", 612, 7, &held, &[]);
    for words in [
        "Task #612 (mission #7) has a contract, revision 1",
        &held.digest.to_string(),
        CONTRACT_FILE,
        HANDOFF,
        CREDENTIALS_LINE,
        PROCESSES_LINE,
        &format!(
            "{}, the first this session holds",
            held.contract.context.bundle
        ),
        "through event 918211",
        "Goal (cut; the contract has it whole): Shrink the start prompt",
    ] {
        assert!(stub.contains(words), "{words:?} in {stub}");
    }
}

#[test]
fn the_bundle_delta_says_what_the_session_held() {
    let bundle = held(612, None).contract.context.bundle;
    let same = stub("", 612, 7, &held(612, Some(bundle)), &[]);
    assert!(
        same.contains(&format!("{bundle}, unchanged since you held it")),
        "{same}"
    );
    let prior = Sha256::of(b"the bundle before");
    let moved = stub("", 612, 7, &held(612, Some(prior)), &[]);
    assert!(
        moved.contains(&format!(
            "{bundle}, new since {prior}, the one you held: read its record"
        )),
        "{moved}"
    );
    assert!(record_file(&bundle).starts_with(".spawn/context/"));
    assert!(!record_file(&bundle).contains("sha256:"));
}

#[test]
fn a_contracted_tasks_prompts_are_stubs_and_its_revision_names_the_handoff() {
    let mut ephemeral = task(612, TaskState::Assigned, "ephemeral");
    ephemeral.resident = None;
    ephemeral.charter = None;
    ephemeral.contract = Some(held(612, None));
    let prompt = task_prompt(&ephemeral);
    assert!(prompt.len() <= STUB_CAP, "{} bytes", prompt.len());
    assert_eq!(
        claimed_binding(&prompt),
        Some(binding(612, ephemeral.mission_id, &held(612, None)).as_str()),
        "a stub opens with its binding, alone on its line"
    );
    assert!(after_binding(&prompt).starts_with("You are a Spawn worker started for one task."));
    assert!(
        !prompt.contains(&ephemeral.brief),
        "the brief is the contract's goal now"
    );
    assert!(!prompt.contains(&ephemeral.mission_text));
    let live = typed(&ephemeral);
    assert!(
        live.len() <= STUB_CAP && live.contains(CREDENTIALS_LINE),
        "{live}"
    );
    ephemeral.state = TaskState::Revise;
    let revision = typed(&ephemeral);
    assert!(
        revision.contains("tests fail") && revision.contains(HANDOFF),
        "{revision}"
    );
    assert!(
        revision.contains(&held(612, None).digest.to_string()),
        "{revision}"
    );
}

#[test]
fn a_task_without_a_contract_keeps_its_whole_prompt() {
    let one = task(9, TaskState::Assigned, "ephemeral");
    let prompt = task_prompt(&one);
    assert!(prompt.contains("brief 9") && prompt.contains("Make ingest robust"));
    assert!(!prompt.contains(CONTRACT_FILE));
}

/// Whether `text` is a whole contracted delivery: within the bound, both
/// inline lines whole.
fn bounded(text: &str) -> bool {
    text.len() <= STUB_CAP && text.contains(CREDENTIALS_LINE) && text.contains(PROCESSES_LINE)
}

/// A contracted revision of a resident with a long charter and a long
/// review note.
fn oversized() -> super::super::rows::TaskRow {
    let mut row = task(612, TaskState::Revise, "resident");
    row.charter = Some("Own spawn-core and keep it lean. ".repeat(150));
    row.review_note = Some("The tests fail on Linux: ".repeat(200));
    row.contract = Some(held(612, None));
    row
}

#[test]
fn a_long_charter_or_review_never_takes_a_delivery_past_its_bound_or_its_lines() {
    let row = oversized();
    for (what, text) in [
        ("a start", task_prompt(&row)),
        ("a resume", resume_prompt(&row)),
        ("typed", typed(&row)),
    ] {
        assert!(bounded(&text), "{what}: {} bytes: {text}", text.len());
        assert!(
            text.contains("was sent back by the supervisor"),
            "{what}: {text}"
        );
    }
    assert!(after_binding(&typed(&row)).starts_with("[Review of your report on task #612"));
    assert!(after_binding(&task_prompt(&row)).starts_with("You are `core`"));
}

/// An order of `action` delivering task 612.
fn order(action: CommandAction) -> Order {
    Order {
        agent_id: "agent_resident_core".to_string(),
        session_id: "session_resident_core".to_string(),
        key: "deliver-612-1".to_string(),
        action,
        task: Some(612),
    }
}

#[test]
fn a_merge_or_fork_note_appended_to_a_contracted_order_stays_within_the_bound() {
    let row = oversized();
    let tasks = work(vec![row.clone()]);
    let note =
        "Main was merged into your workspace: it changed ".to_string() + &"src/a.rs, ".repeat(300);
    let typed_text = typed(&row);
    let own = typed_text.len();
    let mut input = order(CommandAction::Input {
        text: format!("{typed_text}\n\n{note}"),
        tags: Vec::new(),
    });
    let line = prepare(
        None,
        &tasks,
        input.task,
        &mut input.action,
        own,
        &Mount::Unknown,
        || Err("not asked".to_string()),
    )
    .expect("rendered");
    assert_eq!(line, None, "no workspace here: nothing written");
    let CommandAction::Input { text, .. } = &input.action else {
        panic!("an input");
    };
    assert!(bounded(text), "{} bytes: {text}", text.len());
    assert!(
        text.contains("Main was merged into your workspace"),
        "{text}"
    );
    assert!(
        !text.contains("wait and read it again"),
        "no worker is told to wait for its context: it is written before it starts"
    );

    let start_text = task_prompt(&row);
    let own = start_text.len();
    let mut start = order(CommandAction::Start {
        engine: "claude".to_string(),
        prompt: format!("{start_text}\n\nTask #611's work is where you start. {note}"),
        parent_session_id: None,
        from: None,
        model: None,
        charter: None,
        model_label: None,
    });
    prepare(
        None,
        &tasks,
        start.task,
        &mut start.action,
        own,
        &Mount::Unknown,
        || Err("not asked".to_string()),
    )
    .expect("rendered");
    let CommandAction::Start { prompt, .. } = &start.action else {
        panic!("a start");
    };
    assert!(bounded(prompt), "{} bytes: {prompt}", prompt.len());
    assert!(
        prompt.contains("Task #611's work is where you start."),
        "{prompt}"
    );
    assert!(
        !prompt.contains("wait and read it again"),
        "the start hook writes a new workspace's context before the launch: {prompt}"
    );

    let mut resume = order(CommandAction::Resume {
        prompt: None,
        model: None,
    });
    prepare(
        None,
        &tasks,
        resume.task,
        &mut resume.action,
        0,
        &Mount::Unknown,
        || Err("not asked".to_string()),
    )
    .expect("rendered");
    let CommandAction::Resume {
        prompt: Some(prompt),
        ..
    } = &resume.action
    else {
        panic!("a resume with its prompt");
    };
    assert!(bounded(prompt), "{prompt}");
}

/// PR-2's follow-up: a contracted worker revived by the recovery or the
/// liveness loop, again and again, keeps one binding within the stub's
/// bound. The new session's note (the interruption, however long) goes
/// inside the stub, and the revival header never opens a text that
/// already claims a binding; a resume, which has none, is opened once.
#[test]
fn a_revived_stub_keeps_one_binding_within_its_bound_across_restarts() {
    use super::super::binding::{opened, revival_header};
    use super::super::prompts::task_prompt_with;

    let mut row = task(612, TaskState::Delivered, "resident");
    row.charter = Some("Keep the registry tidy. ".repeat(400));
    row.contract = Some(held(612, Some(Sha256::of(b"the bundle before"))));
    let held = row.contract.clone().expect("held");
    let interruption = format!(
        "\n\nYour previous native session could not go on: lost ({}). This is a new native \
         session in the same Spawn session, workspace and branch.",
        "exit_code 137, ".repeat(100)
    );
    let start_text = task_prompt_with(&row, &[&interruption]);
    assert!(start_text.len() <= STUB_CAP, "{} bytes", start_text.len());
    assert!(claimed_binding(&start_text).is_some());
    let header = revival_header(612, &held);
    let start = CommandAction::Start {
        engine: "claude".to_string(),
        prompt: start_text.clone(),
        parent_session_id: None,
        from: None,
        model: None,
        charter: None,
        model_label: None,
    };
    let mut revived = start;
    for _ in 0..3 {
        revived = opened(revived, &header);
    }
    let CommandAction::Start { prompt, .. } = &revived else {
        panic!("a start");
    };
    assert_eq!(prompt, &start_text, "the stub is never opened again");
    assert_eq!(
        prompt.matches(") has a contract, revision ").count(),
        1,
        "one binding: {prompt}"
    );
    let resume = CommandAction::Resume {
        prompt: Some("Spawn restarted your engine (execution exec_1 ended: lost).".to_string()),
        model: None,
    };
    let once = opened(resume, &header);
    assert_eq!(opened(once.clone(), &header), once, "opened once");
    let CommandAction::Resume {
        prompt: Some(prompt),
        ..
    } = &once
    else {
        panic!("a resume");
    };
    assert!(prompt.len() <= STUB_CAP, "{} bytes", prompt.len());
    assert_eq!(
        claimed_binding(prompt),
        Some(binding(612, held.contract.mission, &held).as_str())
    );
    // A brief-only task keeps its prompt, the note after it.
    let mut plain = task(613, TaskState::Delivered, "ephemeral");
    plain.contract = None;
    assert_eq!(
        task_prompt_with(&plain, &[&interruption]),
        format!("{}{interruption}", task_prompt(&plain))
    );
}

#[test]
fn the_stub_shows_the_tagged_handoff_evidence_schema_within_cap() {
    let text = stub("New task.", 612, 7, &held(612, None), &[]);
    assert!(text.len() <= STUB_CAP, "{} bytes: {text}", text.len());
    for expected in [
        "\"outcome\":{\"type\":\"done\"}",
        "\"type\":\"blob\"",
        "\"type\":\"test\"",
        "\"type\":\"check\"",
        "\"artifacts\":[\"<file>\"]",
        "\"open\":[]",
    ] {
        assert!(text.contains(expected), "missing {expected} in {text}");
    }
}
