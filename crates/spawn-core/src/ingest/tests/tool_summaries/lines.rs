#![cfg(test)]
//! Each tool's summary, and whether a summary is the call's whole input.

use super::summary;
use crate::event::EventKind;
use crate::ingest::summary::tool_summary_whole;
use crate::ingest::{claude_line, tool_summary};
use serde_json::json;

/// A transcript line's tool call carries its key input as the
/// event's `summary`.
#[test]
fn a_tool_call_line_carries_its_summary() {
    let line = r#"{"type":"assistant","uuid":"a1","message":{"content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"cargo test -p spawn-cli\necho done","description":"run the tests"}}],"stop_reason":"tool_use"}}"#;
    let events = claude_line(line);
    let kinds: Vec<&EventKind> = events.iter().map(|normalized| &normalized.kind).collect();
    assert!(
        matches!(
            kinds.as_slice(),
            [EventKind::ToolStarted { tool_name, summary: Some(summary), .. }]
                if tool_name == "Bash" && summary == "cargo test …"
        ),
        "{kinds:?}"
    );
}

/// A fetched URL is kept as its host alone: a path, a query or a
/// userinfo can carry a credential.
#[test]
fn a_fetch_keeps_its_host_only() {
    assert_eq!(
        summary(
            "WebFetch",
            &json!({"url": "https://docs.rs/tokio/latest?token=abc#x"})
        )
        .as_deref(),
        Some("docs.rs"),
        "the host alone: no scheme, path, query or fragment"
    );
    assert_eq!(
        summary(
            "WebFetch",
            &json!({"url": "https://bot:hunter2@example.com/a@b/c"})
        )
        .as_deref(),
        Some("b"),
        "an @ in the path after a userinfo is read as the userinfo's end: a wrong host, never a password"
    );
    // rev-e's probe: tokens in a path, and a password holding `/`.
    for (url, host) in [
        (
            "https://api.telegram.org/bot123456:AAHdqTcvCH1vGWJxfSeofSAs0K5PALDsaw/getMe",
            "api.telegram.org",
        ),
        (
            "https://hooks.slack.com/services/T000/B000/XXXXXXXXXXXXXXXXXXXXXXXX",
            "hooks.slack.com",
        ),
        ("https://u:pa/ss@example.com/x", "example.com"),
        ("https://u:p@ss@example.com:8443/x", "example.com"),
        ("u:hunter2pass@example.com/x", "example.com"),
        ("https://example.com/a@b", "example.com"),
    ] {
        assert_eq!(
            summary("WebFetch", &json!({ "url": url })).as_deref(),
            Some(host),
            "{url}"
        );
    }
}

#[test]
fn each_tool_says_its_key_input() {
    assert_eq!(
        summary("Bash", &json!({"command": "  git status  "})).as_deref(),
        Some("git status")
    );
    assert_eq!(
        summary(
            "Edit",
            &json!({"file_path": "crates/spawn-cli/src/integrate.rs", "old_string": "a"})
        )
        .as_deref(),
        Some("crates/spawn-cli/src/integrate.rs")
    );
    assert_eq!(
        summary("Write", &json!({"file_path": ".spawn/report.md"})).as_deref(),
        Some(".spawn/report.md")
    );
    assert_eq!(
        summary(
            "Read",
            &json!({"file_path": "docs/protocol.md", "offset": 120, "limit": 61})
        )
        .as_deref(),
        Some("docs/protocol.md:120-180")
    );
    assert_eq!(
        summary(
            "read_file",
            &json!({"Path": "docs/protocol.md", "StartLine": 10, "EndLine": 40})
        )
        .as_deref(),
        Some("docs/protocol.md:10-40")
    );
    assert_eq!(
        summary("edit_file", &json!({"Path": "src/lib.rs"})).as_deref(),
        Some("src/lib.rs")
    );
    assert_eq!(
        summary("list_dir", &json!({"DirectoryPath": "crates/spawn-core"})).as_deref(),
        Some("crates/spawn-core")
    );
    assert_eq!(
        summary(
            "grep_search",
            &json!({"Query": "fn step", "SearchPath": "crates/spawn-cli"})
        )
        .as_deref(),
        Some("\"fn step\" in crates/spawn-cli")
    );
    assert_eq!(
        summary("Read", &json!({"file_path": "a.rs", "limit": 40})).as_deref(),
        Some("a.rs:1-40")
    );
    assert_eq!(
        summary("Read", &json!({"file_path": "a.rs"})).as_deref(),
        Some("a.rs")
    );
    assert_eq!(
        summary(
            "Grep",
            &json!({"pattern": "fn step", "path": "crates/spawn-cli"})
        )
        .as_deref(),
        Some("\"fn step\" in crates/spawn-cli")
    );
    assert_eq!(
        summary("Grep", &json!({"pattern": "x", "glob": "*.rs"})).as_deref(),
        Some("\"x\" in *.rs")
    );
    assert_eq!(
        summary("Glob", &json!({"pattern": "rsi/scenarios/0*.sh"})).as_deref(),
        Some("rsi/scenarios/0*.sh")
    );
    assert_eq!(
        summary("Task", &json!({"description": "find the retry path"})).as_deref(),
        Some("find the retry path")
    );
    assert_eq!(
        summary("TodoWrite", &json!({"todos": [{}, {}, {}]})).as_deref(),
        Some("3 items")
    );
    assert_eq!(
        summary("ScheduleWakeup", &json!({"delaySeconds": 60})),
        None,
        "a tool with no key input"
    );
    assert_eq!(summary("Bash", &json!({"description": "no command"})), None);
    assert_eq!(tool_summary("Bash", None), None);
}

/// A summary is whole only when it is the call's entire input: two
/// calls with the same whole summary are the same call.
#[test]
fn a_summary_is_whole_only_when_it_is_the_entire_input() {
    let whole = |tool: &str, input: serde_json::Value| tool_summary_whole(tool, Some(&input));
    assert!(whole(
        "Bash",
        json!({"command": "git status", "description": "status"})
    ));
    assert!(whole(
        "Read",
        json!({"file_path": "a.rs", "offset": 10, "limit": 20})
    ));
    assert!(whole("Glob", json!({"pattern": "*.rs", "path": "crates"})));
    assert!(whole(
        "Grep",
        json!({"pattern": "fn step", "path": "crates"})
    ));
    assert!(whole("WebSearch", json!({"query": "tokio select"})));

    // rev-e's cases: two Edits of one file differ in what they
    // change; two heredocs with one first line differ below it.
    assert!(!whole(
        "Edit",
        json!({"file_path": "a.rs", "old_string": "x", "new_string": "y"})
    ));
    assert!(!whole(
        "Write",
        json!({"file_path": "a.rs", "content": "x"})
    ));
    assert!(!whole(
        "Bash",
        json!({"command": "python3 - <<'EOF'\nprint(1)\nEOF"})
    ));
    assert!(!whole("Bash", json!({"command": "cat <<EOF > a"})));
    assert!(!whole("Bash", json!({"command": "make \\"})));
    assert!(!whole("Bash", json!({"command": "echo a\necho b"})));
    // A field the summary leaves out, a cut, a redaction.
    assert!(!whole(
        "Grep",
        json!({"pattern": "x", "path": "p", "-i": true})
    ));
    assert!(!whole(
        "Grep",
        json!({"pattern": "x", "path": "p", "glob": "*.rs"})
    ));
    assert!(!whole("Read", json!({"file_path": "a.rs", "pages": "1-2"})));
    assert!(!whole(
        "Bash",
        json!({"command": "ls", "run_in_background": true})
    ));
    assert!(!whole(
        "Bash",
        json!({"command": format!("echo {}", "x".repeat(200))})
    ));
    assert!(!whole("Bash", json!({"command": "PGPASSWORD=a psql"})));
    // Plain words the redactor still rewrites: the summary is not
    // the input any more.
    assert!(!whole(
        "Bash",
        json!({"command": "cat sk-abcdefghijklmnopqrst"})
    ));
    assert!(!whole(
        "Task",
        json!({"description": "find it", "prompt": "p"})
    ));
    assert!(!whole("WebFetch", json!({"url": "https://docs.rs"})));
    assert!(!whole("TodoWrite", json!({"todos": []})));
    assert!(!tool_summary_whole("Bash", None));
}

/// The transcript line's call carries whether its summary is whole.
#[test]
fn a_tool_call_line_says_whether_its_summary_is_whole() {
    let line = |command: &str| {
        let input = json!({"command": command});
        format!(
            r#"{{"type":"assistant","uuid":"a1","message":{{"content":[{{"type":"tool_use","id":"toolu_1","name":"Bash","input":{input}}}],"stop_reason":"tool_use"}}}}"#
        )
    };
    for (command, expected) in [("git status", true), ("git status\ngit diff", false)] {
        let events = claude_line(&line(command));
        let started = events
            .iter()
            .find_map(|event| match &event.kind {
                EventKind::ToolStarted { summary_whole, .. } => Some(*summary_whole),
                _ => None,
            })
            .expect("a tool.started");
        assert_eq!(started, expected, "{command:?}");
    }
}
