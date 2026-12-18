//! Consolidated contract matrix for approval prompt detection, excerpt masking, and key dispatch.

use super::{
    Act, ActRequest, Answer, ChoiceAction, KeysAct, Pane, Prompt, Send, action_of, detect, excerpt,
    fnv1a, items, what_to_send,
};
use serde_json::json;
use spawn_core::command::NamedKey;
use spawn_core::id::SessionId;

const CLAUDE: &str = "\
● Bash(cargo test)
╭──────────────────────────────────────────────────────────╮
│ Do you want to proceed?                                  │
│ ❯ 1. Yes                                                 │
│   2. Yes, and don't ask again for cargo commands         │
│   3. No, and tell Claude what to do differently (esc)    │
╰──────────────────────────────────────────────────────────╯
";

const CODEX: &str = "\
Allow command?
  $ git push origin main

▌ 1. Yes, allow once
  2. Yes, always allow this command for this session
  3. No, provide feedback

Press Enter to confirm or Esc to cancel
";

const OPENCODE: &str = "\
△ Permission required
  edit src/main.rs
  Allow once   Allow always   Reject
";

fn keys(prompt: &Prompt, action: ChoiceAction) -> Vec<NamedKey> {
    prompt
        .choices
        .iter()
        .find(|c| c.action == action)
        .map(|c| c.keys.clone())
        .unwrap_or_default()
}

#[test]
fn approval_prompt_detection_across_engines_and_negatives() {
    let cl = detect(CLAUDE).unwrap();
    assert_eq!(cl.kind, "permission");
    assert_eq!(keys(&cl, ChoiceAction::Allow), [NamedKey::Digit1]);
    assert_eq!(keys(&cl, ChoiceAction::AllowAlways), [NamedKey::Digit2]);
    assert_eq!(keys(&cl, ChoiceAction::Deny), [NamedKey::Digit3]);
    assert!(cl.choices[1].danger);

    let cx = detect(CODEX).unwrap();
    assert_eq!(cx.kind, "permission");
    assert_eq!(keys(&cx, ChoiceAction::Allow), [NamedKey::Digit1]);

    let oc = detect(OPENCODE).unwrap();
    assert_eq!(keys(&oc, ChoiceAction::Allow), [NamedKey::Enter]);
    assert_eq!(
        keys(&oc, ChoiceAction::AllowAlways),
        [NamedKey::Right, NamedKey::Enter]
    );
    assert_eq!(keys(&oc, ChoiceAction::Deny), [NamedKey::Escape]);

    let yn = detect("Continue? [y/N] ").unwrap();
    assert_eq!(yn.kind, "yes_no");
    assert_eq!(
        keys(&yn, ChoiceAction::Allow),
        [NamedKey::Y, NamedKey::Enter]
    );
    assert_eq!(
        keys(&yn, ChoiceAction::Deny),
        [NamedKey::N, NamedKey::Enter]
    );

    let cf = detect("Select model\nEnter to confirm · Esc to cancel").unwrap();
    assert_eq!(cf.kind, "confirm");
    assert_eq!(keys(&cf, ChoiceAction::Allow), [NamedKey::Enter]);

    for non in [
        "",
        "Compiling spawn-cli v0.1.0",
        "Steps:\n1. Build",
        "✻ Thinking… (esc to interrupt)",
        "❯ Explored 1 file (ops.txt)\n❯ Ran 2 commands (foo)\n",
        &format!("Continue? [y/N] y\n{}", "working...\n".repeat(12)),
    ] {
        assert_eq!(detect(non), None, "{non:?}");
    }

    assert_eq!(action_of("Yes, allow once"), ChoiceAction::Allow);
    assert_eq!(action_of("Always allow"), ChoiceAction::AllowAlways);
    assert_eq!(action_of("Reject"), ChoiceAction::Deny);
    assert_eq!(fnv1a("abc"), fnv1a("abc"));
}

#[test]
fn approval_excerpt_redaction_items_and_what_to_send() {
    let secret = "sk-ant-api03-1234567890abcdefghijklmnopqrstuvwxyzABCD";
    let ex = excerpt(&format!("line1\nkey={secret}\nline3"));
    assert!(!ex.contains(secret));

    let pane = Pane {
        session_id: "session_worker_1".into(),
        agent_id: "agent_worker_1".into(),
        backend: Some("claude"),
        text: CLAUDE.into(),
        ..Pane::default()
    };
    let list = items(
        &[pane],
        &json!({"missions": [{"id": 7, "title": "RSI", "state": "active", "halt": {"event": 1, "reason": "gate failed"}},
            {"id": 8, "state":"open", "paused":{"event_id":3}, "halt":{"event":2}},
            {"id": 9, "state":"done", "halt":{"event":4}},
            {"id": 10, "state":"dropped", "halt":{"event":5}},
            {"id": 11, "state":"active", "halt":{"reason":"unknown event"}}]}),
        2_000,
    );
    assert!(list.iter().any(|i| i["kind"] == "permission"));
    let halted: Vec<_> = list
        .iter()
        .filter(|i| i["kind"] == "mission_halted")
        .collect();
    assert_eq!(halted.len(), 1);
    assert_eq!(halted[0]["id"], "mission:7:1");

    let prompt = detect(CLAUDE).unwrap();
    let sid = SessionId::new("session_worker_1").unwrap();
    let act = Act::Keys(KeysAct::Bare {
        keys: vec![NamedKey::Digit1],
    });
    let send = what_to_send(act, &sid, &|_| Ok(Some(prompt.clone()))).unwrap();
    assert!(matches!(send, Send::Keys(_) | Send::Text(_)));
    let _ = (
        std::any::type_name::<ActRequest>(),
        std::any::type_name::<Answer>(),
    );
}
