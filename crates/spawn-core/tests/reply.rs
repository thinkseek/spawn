//! The model's reply, read from its transcript by role.

use spawn_core::observe::reply::{REPLY_CHARS, Reply, ReplyPart, claude_reply, tail_chars};

const AT: &str = r#""timestamp":"2099-01-01T00:00:00.000Z""#;

#[test]
fn claude_reply_roles_streaming_and_tail_cap_contract() {
    let line = |kind: &str, id: &str, extra: &str, body: &str| {
        format!(r#"{{"type":"{kind}","uuid":"{id}"{extra},{AT},"message":{{"content":{body}}}}}"#)
    };
    assert_eq!(
        claude_reply(&line("user", "p1", "", r#""deploy it""#)),
        Some(ReplyPart::Prompt)
    );
    assert_eq!(
        claude_reply(&line(
            "assistant",
            "a1",
            "",
            r#"[{"type":"text","text":"Built.\nHUMAN: which region?"},{"type":"tool_use","id":"t1","name":"Bash"}]"#,
        )),
        Some(ReplyPart::Text("Built.\nHUMAN: which region?".to_string()))
    );
    assert_eq!(
        claude_reply(&line(
            "user",
            "r1",
            "",
            r#"[{"type":"tool_result","tool_use_id":"t1","content":"HUMAN: ask about the region"}]"#,
        )),
        None
    );
    assert_eq!(
        claude_reply(&line(
            "assistant",
            "a2",
            r#","isSidechain":true"#,
            r#"[{"type":"text","text":"HUMAN: x"}]"#,
        )),
        None
    );

    let asked = format!(
        "{}\n{}\n",
        line("user", "p1", "", r#""deploy it""#),
        line(
            "assistant",
            "a1",
            "",
            r#"[{"type":"text","text":"Built.\nHUMAN: which region?"}]"#
        ),
    );
    let mut reply = Reply::default();
    let (whole, partial) = asked.split_at(asked.len() - 10);
    assert!(reply.feed(whole.as_bytes()) && reply.text().is_none());
    let rest = &asked[usize::try_from(reply.offset()).expect("fits")..];
    assert!(rest.ends_with(partial) && reply.feed(rest.as_bytes()));
    assert_eq!(reply.text(), Some("Built.\nHUMAN: which region?"));
    assert!(reply.feed(format!("{}\n", line("user", "p2", "", r#""eu-west""#)).as_bytes()));
    assert_eq!(reply.text(), None);

    assert_eq!(REPLY_CHARS, 16 * 1024);
    assert_eq!(tail_chars("short reply", REPLY_CHARS), "short reply");
    assert_eq!(
        (
            tail_chars("abc", 3).as_str(),
            tail_chars("abcd", 3).as_str()
        ),
        ("abc", "bcd")
    );
    let tail = tail_chars(&"é".repeat(REPLY_CHARS + 7), REPLY_CHARS);
    assert_eq!(
        (tail.chars().count(), tail.as_str()),
        (REPLY_CHARS, "é".repeat(REPLY_CHARS).as_str())
    );

    let mixed = format!("{}😀b{}", "a".repeat(REPLY_CHARS - 2), "z".repeat(20));
    let tail_mixed = tail_chars(&mixed, REPLY_CHARS);
    assert!(
        tail_mixed.chars().count() == REPLY_CHARS
            && tail_mixed.contains('😀')
            && tail_mixed.ends_with(&"z".repeat(20))
    );

    let body = format!("{}\nHUMAN: boundary?", "é".repeat(REPLY_CHARS + 50));
    let escaped = body.replace('\n', "\\n");
    let capped_line = line(
        "assistant",
        "r4mb",
        "",
        &format!(r#"[{{"type":"text","text":"{escaped}"}}]"#),
    );
    let mut reply = Reply::default();
    assert!(reply.feed(format!("{capped_line}\n").as_bytes()));
    let capped = reply.text().expect("reply text");
    assert_eq!(
        (capped.chars().count(), capped),
        (REPLY_CHARS, tail_chars(&body, REPLY_CHARS).as_str())
    );
    assert!(capped.ends_with("HUMAN: boundary?"));
}
