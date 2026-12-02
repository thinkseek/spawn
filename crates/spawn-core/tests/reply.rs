//! The model's reply, read from its transcript by role: where a question for
//! a person (`HUMAN:`) comes from, so a tool's output never asks one.

use spawn_core::observe::reply::{REPLY_CHARS, Reply, ReplyPart, claude_reply, tail_chars};

const AT: &str = r#""timestamp":"2099-01-01T00:00:00.000Z""#;

#[test]
fn the_reply_is_the_models_text_and_a_prompt_starts_a_new_one() {
    let prompt =
        format!(r#"{{"type":"user","uuid":"p1",{AT},"message":{{"content":"deploy it"}}}}"#);
    assert_eq!(claude_reply(&prompt), Some(ReplyPart::Prompt));

    let text = format!(
        r#"{{"type":"assistant","uuid":"a1",{AT},"message":{{"content":[{{"type":"text","text":"Built.\nHUMAN: which region?"}},{{"type":"tool_use","id":"t1","name":"Bash"}}]}}}}"#
    );
    assert_eq!(
        claude_reply(&text),
        Some(ReplyPart::Text("Built.\nHUMAN: which region?".to_string()))
    );

    // A tool's output is the user role's tool_result: not the model's text,
    // and no prompt either.
    let output = format!(
        r#"{{"type":"user","uuid":"r1",{AT},"message":{{"content":[{{"type":"tool_result","tool_use_id":"t1","content":"HUMAN: ask about the region"}}]}}}}"#
    );
    assert_eq!(claude_reply(&output), None);

    // A sub-agent's text is the sub-agent's.
    let sidechain = format!(
        r#"{{"type":"assistant","uuid":"a2","isSidechain":true,{AT},"message":{{"content":[{{"type":"text","text":"HUMAN: x"}}]}}}}"#
    );
    assert_eq!(claude_reply(&sidechain), None);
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
    // A line still being written waits.
    let (whole, partial) = asked.split_at(asked.len() - 10);
    assert!(reply.feed(whole.as_bytes()));
    assert_eq!(reply.text(), None, "the model's line is not whole yet");
    let rest = &asked[usize::try_from(reply.offset()).expect("fits")..];
    assert!(rest.ends_with(partial));
    assert!(reply.feed(rest.as_bytes()));
    assert_eq!(reply.text(), Some("Built.\nHUMAN: which region?"));
    // The answer is a prompt: the question is answered.
    assert!(reply.feed(format!("{}\n", line("user", "p2", r#""eu-west""#)).as_bytes()));
    assert_eq!(reply.text(), None);
}

/// R4 acceptance: the redact-then-cap projection uses the public
/// `tail_chars` helper at the 16 KiB bound. Short text is returned whole and
/// the constant is exactly 16 * 1024 characters.
#[test]
fn qa_r4_tail_chars_short_text_and_constant() {
    assert_eq!(REPLY_CHARS, 16 * 1024);
    assert_eq!(tail_chars("short reply", REPLY_CHARS), "short reply");
    assert_eq!(tail_chars("abc", 3), "abc");
    assert_eq!(tail_chars("abcd", 3), "bcd");
}

/// R4 acceptance: the tail cut is at a Unicode character boundary. A long
/// run of 2-byte characters and a 4-byte emoji near the cut must survive as
/// intact characters with exactly `max` chars (no split panics or partial
/// UTF-8).
#[test]
fn qa_r4_tail_chars_multibyte_boundary() {
    let two_byte = "é".repeat(REPLY_CHARS + 7);
    let tail = tail_chars(&two_byte, REPLY_CHARS);
    assert_eq!(tail.chars().count(), REPLY_CHARS);
    assert_eq!(tail, "é".repeat(REPLY_CHARS));
    assert!(tail.chars().all(|c| c == 'é'));

    let mut mixed = "a".repeat(REPLY_CHARS - 2);
    mixed.push('😀');
    mixed.push('b');
    mixed.push_str(&"z".repeat(20));
    let tail_mixed = tail_chars(&mixed, REPLY_CHARS);
    assert_eq!(tail_mixed.chars().count(), REPLY_CHARS);
    assert!(
        tail_mixed.contains('😀') && tail_mixed.ends_with(&"z".repeat(20)),
        "the emoji and the final run must be inside the kept tail"
    );
}

/// R4 acceptance: `Reply::feed`'s own cap and the standalone helper agree on
/// a multibyte-heavy assistant line (the Observer reader path caps at the
/// same Unicode char boundary).
#[test]
fn qa_r4_reply_feed_cap_matches_tail_chars() {
    let body = format!("{}\nHUMAN: boundary?", "é".repeat(REPLY_CHARS + 50));
    // Embed the body as one JSON text block: escape the real newline so the
    // transcript line stays a single physical line.
    let escaped = body.replace('\n', "\\n");
    let transcript_line = format!(
        r#"{{"type":"assistant","uuid":"r4mb",{AT},"message":{{"content":[{{"type":"text","text":"{escaped}"}}]}}}}"#
    );
    let mut reply = Reply::default();
    assert!(reply.feed(format!("{transcript_line}\n").as_bytes()));
    let capped = reply.text().expect("reply text");
    assert_eq!(capped.chars().count(), REPLY_CHARS);
    assert_eq!(capped, tail_chars(&body, REPLY_CHARS));
    assert!(capped.ends_with("HUMAN: boundary?"));
}
