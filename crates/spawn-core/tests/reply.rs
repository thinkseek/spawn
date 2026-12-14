//! The model's reply, read from its transcript by role.

use spawn_core::observe::reply::{REPLY_CHARS, Reply, ReplyPart, claude_reply, tail_chars};

const AT: &str = r#""timestamp":"2099-01-01T00:00:00.000Z""#;

#[test]
fn the_reply_is_the_models_text_and_a_prompt_starts_a_new_one() {
    assert_eq!(
        claude_reply(&format!(
            r#"{{"type":"user","uuid":"p1",{AT},"message":{{"content":"deploy it"}}}}"#
        )),
        Some(ReplyPart::Prompt)
    );
    assert_eq!(
        claude_reply(&format!(
            r#"{{"type":"assistant","uuid":"a1",{AT},"message":{{"content":[{{"type":"text","text":"Built.\nHUMAN: which region?"}},{{"type":"tool_use","id":"t1","name":"Bash"}}]}}}}"#
        )),
        Some(ReplyPart::Text("Built.\nHUMAN: which region?".to_string()))
    );
    assert_eq!(
        claude_reply(&format!(
            r#"{{"type":"user","uuid":"r1",{AT},"message":{{"content":[{{"type":"tool_result","tool_use_id":"t1","content":"HUMAN: ask about the region"}}]}}}}"#
        )),
        None
    );
    assert_eq!(
        claude_reply(&format!(
            r#"{{"type":"assistant","uuid":"a2","isSidechain":true,{AT},"message":{{"content":[{{"type":"text","text":"HUMAN: x"}}]}}}}"#
        )),
        None
    );
}

#[test]
fn a_followed_reply_holds_the_text_since_the_last_prompt() {
    let line = |kind: &str, id: &str, body: &str| {
        format!(r#"{{"type":"{kind}","uuid":"{id}",{AT},"message":{{"content":{body}}}}}"#)
    };
    let asked = format!(
        "{}\n{}\n",
        line("user", "p1", r#""deploy it""#),
        line(
            "assistant",
            "a1",
            r#"[{"type":"text","text":"Built.\nHUMAN: which region?"}]"#
        ),
    );
    let mut reply = Reply::default();
    let (whole, partial) = asked.split_at(asked.len() - 10);
    assert!(reply.feed(whole.as_bytes()));
    assert_eq!(reply.text(), None);
    let rest = &asked[usize::try_from(reply.offset()).expect("fits")..];
    assert!(rest.ends_with(partial));
    assert!(reply.feed(rest.as_bytes()));
    assert_eq!(reply.text(), Some("Built.\nHUMAN: which region?"));
    assert!(reply.feed(format!("{}\n", line("user", "p2", r#""eu-west""#)).as_bytes()));
    assert_eq!(reply.text(), None);
}

#[test]
fn qa_r4_tail_chars_short_text_and_constant() {
    assert_eq!(REPLY_CHARS, 16 * 1024);
    assert_eq!(tail_chars("short reply", REPLY_CHARS), "short reply");
    assert_eq!(tail_chars("abc", 3), "abc");
    assert_eq!(tail_chars("abcd", 3), "bcd");
}

#[test]
fn qa_r4_tail_chars_multibyte_boundary() {
    let tail = tail_chars(&"é".repeat(REPLY_CHARS + 7), REPLY_CHARS);
    assert_eq!(tail.chars().count(), REPLY_CHARS);
    assert_eq!(tail, "é".repeat(REPLY_CHARS));

    let mixed = format!("{}😀b{}", "a".repeat(REPLY_CHARS - 2), "z".repeat(20));
    let tail_mixed = tail_chars(&mixed, REPLY_CHARS);
    assert_eq!(tail_mixed.chars().count(), REPLY_CHARS);
    assert!(tail_mixed.contains('😀') && tail_mixed.ends_with(&"z".repeat(20)));
}

#[test]
fn qa_r4_reply_feed_cap_matches_tail_chars() {
    let body = format!("{}\nHUMAN: boundary?", "é".repeat(REPLY_CHARS + 50));
    let escaped = body.replace('\n', "\\n");
    let line = format!(
        r#"{{"type":"assistant","uuid":"r4mb",{AT},"message":{{"content":[{{"type":"text","text":"{escaped}"}}]}}}}"#
    );
    let mut reply = Reply::default();
    assert!(reply.feed(format!("{line}\n").as_bytes()));
    let capped = reply.text().expect("reply text");
    assert_eq!(capped.chars().count(), REPLY_CHARS);
    assert_eq!(capped, tail_chars(&body, REPLY_CHARS));
    assert!(capped.ends_with("HUMAN: boundary?"));
}
