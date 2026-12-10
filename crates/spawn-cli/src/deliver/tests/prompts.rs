#![cfg(test)]

use super::super::prompts::{
    CREDENTIALS_LINE, PROCESSES_LINE, report_contract, task_prompt, typed,
};
use super::task;
use spawn_core::mission::TaskState;

#[test]
fn the_report_contract_says_to_draft_elsewhere_and_write_the_report_once_at_the_end() {
    let contract = report_contract();
    for words in [
        "Write it once, at the end, when everything",
        "draft anywhere else (`.spawn/draft.md` is never committed), never as a template in \
         `.spawn/report.md`",
        "an Outcome that says draft or in progress is not taken",
    ] {
        assert!(contract.contains(words), "{words:?} in {contract}");
    }
    assert!(task_prompt(&task(9, TaskState::Assigned, "ephemeral")).contains(&contract));
}

#[test]
fn every_new_task_names_the_test_database_and_forbids_credentials() {
    assert_eq!(
        CREDENTIALS_LINE,
        "Your test database is $SPAWN_TEST_DATABASE_URL; never read any credential file, \
         never put a URL on a command line, never print or echo it. A command that prints \
         the whole environment, lists processes with their arguments, reads a credential \
         file or holds a URL with its password is refused: the variable is already in your \
         environment; name it ($SPAWN_TEST_DATABASE_URL), never expand or print it; find a \
         process with `pgrep -f` (pids only) or `ps -p <pid>`, in a command of its own."
    );
    let resident = task(9, TaskState::Assigned, "resident");
    let mut ephemeral = task(10, TaskState::Assigned, "ephemeral");
    ephemeral.resident = None;
    ephemeral.charter = None;
    for prompt in [
        task_prompt(&resident),
        task_prompt(&ephemeral),
        typed(&resident),
    ] {
        assert!(prompt.contains(CREDENTIALS_LINE), "{prompt}");
        assert!(prompt.contains(PROCESSES_LINE), "{prompt}");
        // Before the report contract, after the brief.
        let line = prompt.find(CREDENTIALS_LINE).expect("the line");
        assert!(prompt.find("brief ").is_some_and(|brief| brief < line));
        assert!(
            prompt
                .find(&report_contract())
                .is_some_and(|contract| line < contract)
        );
    }
    // A revision continues a task whose prompt had it.
    assert!(!typed(&task(9, TaskState::Revise, "resident")).contains(CREDENTIALS_LINE));
    assert_eq!(
        PROCESSES_LINE,
        "Never kill a process you did not start; stop your own background jobs by their id."
    );
}

#[test]
fn an_ephemeral_prompt_has_no_charter() {
    let mut one = task(9, TaskState::Assigned, "ephemeral");
    one.resident = None;
    one.charter = None;
    assert!(task_prompt(&one).contains("started for one task"));
}

/// The five static prompt sources — the texts a worker, a recovered worker,
/// a remote agent and the frontier planner are given — carry no destructive
/// shell command literal: one in a prompt invites the upstream safety
/// classifier to stop the run before it commits anything (#679). Scanned
/// at the source, so a literal added to a constant or a format string in
/// any of them fails here.
#[test]
fn static_prompt_sources_carry_no_destructive_command_literal() {
    let sources = [
        ("deliver/prompts.rs", include_str!("../prompts.rs")),
        (
            "recover/prompts.rs",
            include_str!("../../recover/prompts.rs"),
        ),
        (
            "bridge/prompting.rs",
            include_str!("../../../../spawn-core/src/bridge/prompting.rs"),
        ),
        (
            "objectives/frontier.rs",
            include_str!("../../objectives/frontier.rs"),
        ),
        ("agent_jobs.rs", include_str!("../../agent_jobs.rs")),
    ];
    for (name, source) in sources {
        let lower = source.to_lowercase();
        for literal in [
            "rm -rf",
            "git reset --hard",
            "git push --force",
            "git push -f",
            "drop table",
        ] {
            assert!(
                !lower.contains(literal),
                "{name} holds the destructive command literal {literal:?}: a prompt must never \
                 name one"
            );
        }
        assert!(
            !downloads_into_a_shell(&lower),
            "{name} pipes a download into a shell: a prompt must never name one"
        );
    }
}

/// Whether `source` holds a `curl`/`wget` line whose pipe feeds a shell
/// (`sh`, `bash`, `sudo sh`): the other destructive literal no prompt may
/// name.
fn downloads_into_a_shell(source: &str) -> bool {
    source.lines().any(|line| {
        let download = line
            .split(|c: char| c.is_whitespace() || c == '|' || c == ';' || c == '&')
            .any(|word| word == "curl" || word == "wget");
        let shell = line
            .rsplit('|')
            .next()
            .and_then(|tail| tail.split_whitespace().next())
            .is_some_and(|word| matches!(word, "sh" | "bash" | "sudo" | "dash" | "zsh"));
        download && shell
    })
}
